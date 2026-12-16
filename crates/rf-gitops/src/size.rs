//! 目录体积：两列口径，都可与命令行对账。
//!
//! | 列 | 口径 | 命令 | 复杂度 |
//! |----|------|------|--------|
//! | 快照体积 | 当前 `<ref>` 下该目录**被跟踪文件**的 blob 字节和 | `git ls-tree -r -l -z <ref>` | 秒级，13k 文件约 0.2–0.5 s |
//! | 历史占用 | 该路径在**全部历史**中出现过的 blob 去重后累计（含已删除文件） | `git rev-list --objects --all` + `git cat-file --batch-all-objects` | 首次数十秒至数分钟 |
//!
//! 两条口径都不是 Git 直接提供的"目录大小"，必须说清近似在哪：
//! - 历史占用按 `rev-list --objects` 给出的路径归属聚合；**同一个 blob 被多个目录复用时只算给首次出现的路径**，
//!   所以各目录之和 ≤ 仓库 blob 总量。
//! - 历史占用默认给**未压缩** blob 字节和；同时在 `packed` 列给出每个对象的**磁盘占用**
//!   （`cat-file --batch-check=%(objectsize:disk)`，等价于 pack 压缩/增量后的字节），
//!   它才接近"CNB 上仓库显示的大小"，字段名是"本地对象库 = 已推送历史"，不能写成"远程仓库大小"。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::run::Git;

/// 单个目录的三列数值；`""` 键代表仓库根（总计）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DirSize {
    pub snapshot: u64,
    /// 历史 blob 未压缩字节和；`u64::MAX` 表示"尚未扫描"。
    pub history: u64,
    /// 历史 blob 在对象库里的实际字节（pack 压缩/增量之后）；`u64::MAX` 表示尚未扫描。
    ///
    /// 这是"仓库压缩后大小"的近似值：CNB/GitHub 网页上的仓库大小与 `git count-objects -v`
    /// 的 `size-pack` 基本一致，而本列是把每个 blob 的磁盘字节按目录归集，因此略小于整个 `.git`
    /// （不含 commit/tree、且同一 blob 只算首次出现的路径）。
    pub packed: u64,
}

impl DirSize {
    pub const UNKNOWN: u64 = u64::MAX;

    pub fn history_known(&self) -> bool {
        self.history != Self::UNKNOWN
    }

    pub fn packed_known(&self) -> bool {
        self.packed != Self::UNKNOWN
    }
}

#[derive(Debug, Clone, Default)]
pub struct SizeReport {
    /// 目录（仓库相对、`/` 分隔、不含结尾斜杠）→ 两列数值。`""` 为总计。
    pub dirs: BTreeMap<String, DirSize>,
    pub head: Option<String>,
    pub objects_scanned: u64,
    pub snapshot_from_cache: bool,
    pub history_from_cache: bool,
    /// 历史列是否真的扫描过（false 时所有历史值为 `UNKNOWN`）。
    pub history_scanned: bool,
    /// 历史列失败/被取消时的原因；历史列此时保持 `UNKNOWN`。
    pub history_error: Option<String>,
}

impl SizeReport {
    pub fn get(&self, dir: &str) -> DirSize {
        self.dirs.get(dir).copied().unwrap_or(DirSize {
            snapshot: 0,
            history: DirSize::UNKNOWN,
            packed: DirSize::UNKNOWN,
        })
    }

    /// 按历史占用降序的目录列表（跳过总计）。未扫描的排在最后，不能因为 `u64::MAX` 冒到最前。
    pub fn ranked(&self) -> Vec<(&str, DirSize)> {
        let key = |d: &DirSize| if d.history_known() { d.history } else { 0 };
        let mut v: Vec<(&str, DirSize)> = self
            .dirs
            .iter()
            .filter(|(k, _)| !k.is_empty())
            .map(|(k, d)| (k.as_str(), *d))
            .collect();
        v.sort_by(|a, b| {
            b.1.history_known()
                .cmp(&a.1.history_known())
                .then(key(&b.1).cmp(&key(&a.1)))
                .then(b.1.snapshot.cmp(&a.1.snapshot))
        });
        v
    }

    /// "已从工作区删除但仍占空间"的目录：历史占用明显大于快照体积。
    pub fn deleted_but_kept(&self) -> Vec<(&str, u64)> {
        let mut v: Vec<(&str, u64)> = self
            .dirs
            .iter()
            .filter(|(_, d)| d.history_known() && d.history > d.snapshot)
            .map(|(k, d)| (k.as_str(), d.history - d.snapshot))
            .collect();
        v.sort_by(|a, b| b.1.cmp(&a.1));
        v
    }

    /// 仓库总压缩后占用（近似）：所有历史 blob 磁盘字节之和。
    pub fn packed_total(&self) -> u64 {
        let d = self.get("");
        if d.packed_known() { d.packed } else { 0 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Snapshot,
    History,
}

#[derive(Debug, Clone)]
pub struct SizeOptions {
    /// 统计哪个提交/分支，默认 `HEAD`。
    pub refish: String,
    pub use_cache: bool,
    /// 历史扫描的硬超时；None 表示不限制（仍可用 cancel 中断）。
    pub history_timeout: Option<Duration>,
}

impl Default for SizeOptions {
    fn default() -> Self {
        Self {
            refish: "HEAD".to_string(),
            use_cache: true,
            history_timeout: None,
        }
    }
}

/// 一次算完两列。快照失败即整体失败；历史失败只让历史列保持 UNKNOWN。
pub fn measure(
    git: &Git,
    repo: &Path,
    opts: &SizeOptions,
    cancel: Option<&Arc<AtomicBool>>,
    progress: &mut dyn FnMut(Stage, u64),
) -> Result<SizeReport> {
    let head = git.head(repo);
    let mut report = SizeReport {
        head: head.clone(),
        ..Default::default()
    };

    let mut cache = if opts.use_cache {
        Cache::load(repo).unwrap_or_default()
    } else {
        Cache::default()
    };

    // ---- 快照列 ----
    let snap_key = format!("{}:{}", opts.refish, head.clone().unwrap_or_default());
    if opts.use_cache
        && let Some(hit) = cache.snapshot.get(&snap_key).cloned()
    {
        report.dirs = hit
            .into_iter()
            .map(|(k, v)| {
                (
                    k,
                    DirSize {
                        snapshot: v,
                        history: DirSize::UNKNOWN,
                        packed: DirSize::UNKNOWN,
                    },
                )
            })
            .collect();
        report.snapshot_from_cache = true;
    } else {
        let snap = snapshot(git, repo, &opts.refish)?;
        report.dirs = snap
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    DirSize {
                        snapshot: *v,
                        history: DirSize::UNKNOWN,
                        packed: DirSize::UNKNOWN,
                    },
                )
            })
            .collect();
        if opts.use_cache {
            cache.snapshot.insert(snap_key, snap);
            // HEAD 频繁变化时避免缓存文件无限增长：只保留键序最后 8 份。
            if cache.snapshot.len() > 8 {
                let mut keys: Vec<String> = cache.snapshot.keys().cloned().collect();
                keys.sort();
                for k in &keys[..keys.len() - 8] {
                    cache.snapshot.remove(k);
                }
            }
        }
    }
    progress(Stage::Snapshot, report.dirs.len() as u64);

    // ---- 历史列 ----
    let hist_key = history_key(git, repo, head.as_deref());
    if opts.use_cache && cache.history_key.as_deref() == Some(hist_key.as_str()) {
        apply_history(&mut report.dirs, &cache.history);
        report.history_scanned = true;
        report.history_from_cache = true;
    } else {
        match history_full(git, repo, cancel, opts.history_timeout, &mut |done| {
            progress(Stage::History, done)
        }) {
            Ok((hist, objects)) => {
                report.objects_scanned = objects;
                apply_history(&mut report.dirs, &hist);
                report.history_scanned = true;
                if opts.use_cache {
                    cache.history_key = Some(hist_key);
                    cache.history = hist;
                    let _ = cache.save(repo);
                }
            }
            Err(e) => {
                // 历史列失败不拖垮整个视图：保持 UNKNOWN，由 UI 显示"未扫描/已取消"。
                report.history_error = Some(format!("{e:#}"));
            }
        }
    }
    Ok(report)
}

/// 把历史结果合进表里。
///
/// 扫描成功后，**快照里有、历史里没有的目录必须填 0 而不是留 UNKNOWN**：
/// 那表示它的内容在历史中被"首次出现路径"归到了别的目录（重复文件），不是"没扫到"。
fn apply_history(dirs: &mut BTreeMap<String, DirSize>, hist: &BTreeMap<String, Hist>) {
    for d in dirs.values_mut() {
        if !d.history_known() {
            d.history = 0;
        }
        if !d.packed_known() {
            d.packed = 0;
        }
    }
    for (dir, h) in hist {
        let e = dirs.entry(dir.clone()).or_insert(DirSize {
            snapshot: 0,
            history: 0,
            packed: 0,
        });
        e.history = h.bytes;
        e.packed = h.packed;
    }
}

/// 快照体积（`ls-tree -r -l`）。
pub fn snapshot(git: &Git, repo: &Path, refish: &str) -> Result<BTreeMap<String, u64>> {
    let raw = git.bytes(repo, &["ls-tree", "-r", "-l", "-z", refish])?;
    Ok(parse_ls_tree(&raw))
}

/// 一个被跟踪文件（现有文件清单的一行）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackedFile {
    pub path: String,
    /// blob 未压缩字节。
    pub bytes: u64,
}

/// `<ref>` 下被跟踪的文件，按大小降序（同样大小按路径）。
pub fn tracked_files(git: &Git, repo: &Path, refish: &str) -> Result<Vec<TrackedFile>> {
    let raw = git.bytes(repo, &["ls-tree", "-r", "-l", "-z", refish])?;
    let mut out: Vec<TrackedFile> = parse_ls_tree_files(&raw)
        .into_iter()
        .map(|(path, bytes)| TrackedFile { path, bytes })
        .collect();
    out.sort_by(|a, b| b.bytes.cmp(&a.bytes).then(a.path.cmp(&b.path)));
    Ok(out)
}

/// 历史里出现过、但当前 `HEAD` 已经没有的文件（历史残留）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResidueFile {
    pub path: String,
    /// 该路径在历史中出现的最大 blob 字节（未压缩）。
    pub bytes: u64,
    /// 上面那个 blob 在对象库里的磁盘字节（真正能回收的量级）。
    pub disk: u64,
    /// 该路径历史上出现过的不同 blob 数（改过几次）。
    pub versions: u64,
}

/// 历史残留清单：`rev-list --objects --all` 里出现、但不在 `HEAD` 快照里的路径。
///
/// 与 [`history_full`] 同一口径：同一个 blob 只算给首次出现的路径，
/// 因此各文件之和 ≤ 仓库历史总量。按最大版本字节降序。
pub fn residue_files(
    git: &Git,
    repo: &Path,
    cancel: Option<&Arc<AtomicBool>>,
    timeout: Option<Duration>,
) -> Result<Vec<ResidueFile>> {
    let mut in_head: HashSet<String> = HashSet::new();
    let raw = git.bytes(repo, &["ls-tree", "-r", "-l", "-z", "HEAD"])?;
    for (path, _) in parse_ls_tree_files(&raw) {
        in_head.insert(path);
    }

    let sizes = object_sizes(git, repo, cancel, timeout)?;
    let mut map: HashMap<String, ResidueFile> = HashMap::new();
    let mut seen: HashSet<String> = HashSet::new();
    git.stream(
        repo,
        &["rev-list", "--objects", "--all"],
        cancel,
        timeout,
        |line| {
            let Some((sha, path)) = line.split_once(' ') else {
                return;
            };
            if path.is_empty() || in_head.contains(path) {
                return;
            }
            let Some(size) = sizes.get(sha) else {
                return;
            };
            if !seen.insert(sha.to_string()) {
                return;
            }
            let e = map.entry(path.to_string()).or_insert_with(|| ResidueFile {
                path: path.to_string(),
                bytes: 0,
                disk: 0,
                versions: 0,
            });
            e.versions += 1;
            if size.bytes > e.bytes {
                e.bytes = size.bytes;
                e.disk = size.disk;
            }
        },
    )?;

    let mut out: Vec<ResidueFile> = map.into_values().collect();
    out.sort_by(|a, b| b.bytes.cmp(&a.bytes).then(a.path.cmp(&b.path)));
    Ok(out)
}

/// `ls-tree -r -l -z` 里的 blob 文件（跳过子模块等非 blob 条目）。
fn parse_ls_tree_files(raw: &[u8]) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    for rec in raw.split(|b| *b == 0) {
        if rec.is_empty() {
            continue;
        }
        // <mode> SP <type> SP <object> SP+ <size> TAB <path>
        let Some(tab) = rec.iter().position(|b| *b == b'\t') else {
            continue;
        };
        let (meta, path) = (&rec[..tab], &rec[tab + 1..]);
        let meta = String::from_utf8_lossy(meta);
        let mut fields = meta.split_whitespace();
        let (_mode, Some(kind), Some(_object), Some(size)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if kind != "blob" {
            continue;
        }
        let Ok(size) = size.parse::<u64>() else {
            continue;
        };
        out.push((
            String::from_utf8_lossy(path).replace('\\', "/"),
            size,
        ));
    }
    out
}

fn parse_ls_tree(raw: &[u8]) -> BTreeMap<String, u64> {
    let mut out: BTreeMap<String, u64> = BTreeMap::new();
    out.insert(String::new(), 0);
    for rec in raw.split(|b| *b == 0) {
        if rec.is_empty() {
            continue;
        }
        // <mode> SP <type> SP <object> SP+ <size> TAB <path>
        let Some(tab) = rec.iter().position(|b| *b == b'\t') else {
            continue;
        };
        let (meta, path) = (&rec[..tab], &rec[tab + 1..]);
        let meta = String::from_utf8_lossy(meta);
        let size: u64 = meta
            .rsplit(' ')
            .next()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        let path = String::from_utf8_lossy(path).replace('\\', "/");
        add_to_ancestors(&mut out, &path, size);
    }
    out
}

/// 把字节数计入 `path` 的所有祖先目录（含根 `""`）。
fn add_to_ancestors(out: &mut BTreeMap<String, u64>, path: &str, size: u64) {
    *out.entry(String::new()).or_insert(0) += size;
    let bytes = path.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'/' {
            let dir = &path[..i];
            *out.entry(dir.to_string()).or_insert(0) += size;
        }
    }
}

/// 一个对象在对象库里的两种大小。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ObjSize {
    /// 未压缩字节（`cat-file %(objectsize)`）。
    pub bytes: u64,
    /// 磁盘字节（`cat-file %(objectsize:disk)`，含 pack 压缩/增量）。
    pub disk: u64,
}

/// 目录的历史聚合值。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Hist {
    pub bytes: u64,
    pub packed: u64,
}

/// 历史占用（未压缩列）。返回（目录 → 字节, 扫描到的 blob 数）。
pub fn history(
    git: &Git,
    repo: &Path,
    cancel: Option<&Arc<AtomicBool>>,
    timeout: Option<Duration>,
    progress: &mut dyn FnMut(u64),
) -> Result<(BTreeMap<String, u64>, u64)> {
    let (full, n) = history_full(git, repo, cancel, timeout, progress)?;
    Ok((full.into_iter().map(|(k, v)| (k, v.bytes)).collect(), n))
}

/// 历史占用（两列：未压缩 + 磁盘）。`progress` 每处理 5,000 个对象回调一次。
pub fn history_full(
    git: &Git,
    repo: &Path,
    cancel: Option<&Arc<AtomicBool>>,
    timeout: Option<Duration>,
    progress: &mut dyn FnMut(u64),
) -> Result<(BTreeMap<String, Hist>, u64)> {
    // 第一步：所有 blob 的 sha → 两种大小（一次进程，避免逐对象起进程）。
    let sizes = object_sizes(git, repo, cancel, timeout)?;

    // 第二步：rev-list --objects 给出 sha → 首个出现路径；按路径去重聚合。
    let mut out: BTreeMap<String, Hist> = BTreeMap::new();
    out.insert(String::new(), Hist::default());
    let mut seen: HashSet<String> = HashSet::new();
    let mut lines: u64 = 0;
    let mut attributed: u64 = 0;

    git.stream(
        repo,
        &["rev-list", "--objects", "--all"],
        cancel,
        timeout,
        |line| {
            lines += 1;
            if lines % 5_000 == 0 {
                progress(lines);
            }
            if let Some((sha, path)) = line.split_once(' ') {
                if path.is_empty() {
                    return;
                }
                let Some(size) = sizes.get(sha) else {
                    return;
                };
                if !seen.insert(sha.to_string()) {
                    return;
                }
                add_to_ancestors_hist(&mut out, path, *size);
                attributed += 1;
            }
        },
    )?;

    progress(lines);
    Ok((out, attributed))
}

/// 把两种字节数计入 `path` 的所有祖先目录（含根 `""`）。
fn add_to_ancestors_hist(out: &mut BTreeMap<String, Hist>, path: &str, size: ObjSize) {
    let mut add = |key: &str| {
        let e = out.entry(key.to_string()).or_default();
        e.bytes += size.bytes;
        e.packed += size.disk;
    };
    add("");
    for (i, b) in path.as_bytes().iter().enumerate() {
        if *b == b'/' {
            add(&path[..i]);
        }
    }
}

/// 全部 blob 的 sha → 两种大小（一次 `cat-file --batch-all-objects`，毫秒级）。
///
/// 供 [`history_full`] 与预检估算共用；`packed` 列就是这里 `disk` 的聚合。
pub fn object_sizes(
    git: &Git,
    repo: &Path,
    cancel: Option<&Arc<AtomicBool>>,
    timeout: Option<Duration>,
) -> Result<HashMap<String, ObjSize>> {
    let mut map: HashMap<String, ObjSize> = HashMap::new();
    let mut n: u64 = 0;
    git.stream(
        repo,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname) %(objecttype) %(objectsize) %(objectsize:disk)",
            "--unordered",
        ],
        cancel,
        timeout,
        |line| {
            n += 1;
            let mut it = line.split(' ');
            let (Some(sha), Some(kind), Some(size), Some(disk)) =
                (it.next(), it.next(), it.next(), it.next())
            else {
                return;
            };
            if kind != "blob" {
                return;
            }
            let (Ok(bytes), Ok(disk)) = (size.parse::<u64>(), disk.parse::<u64>()) else {
                return;
            };
            map.insert(
                sha.to_string(),
                ObjSize { bytes, disk },
            );
        },
    )?;
    if n == 0 {
        anyhow::bail!("对象库为空或 cat-file 无输出");
    }
    Ok(map)
}

/// 自检：用**另一条**命令路径重算某个目录的历史占用，用于界面上的「自检」按钮。
///
/// 与 [`history`] 的区别：这里用 `rev-list --objects --all -- <dir>` 让 Git 自己按路径过滤，
/// 再去重求和；如果两者不一致，说明去重/路径归属出了错（而不是大小查错）。
pub fn self_check_dir(
    git: &Git,
    repo: &Path,
    dir: &str,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<u64> {
    let sizes = object_sizes(git, repo, cancel, None)?;
    let spec = if dir.is_empty() {
        "--all".to_string()
    } else {
        format!("--all -- {}", normalize_dir(dir))
    };
    let mut args: Vec<&str> = vec!["rev-list", "--objects"];
    args.extend(spec.split(' '));
    let mut shas: HashSet<String> = HashSet::new();
    git.stream(repo, &args, cancel, None, |line| {
        if let Some((sha, path)) = line.split_once(' ') {
            if path.is_empty() {
                return;
            }
            if !dir.is_empty() && !path.starts_with(&format!("{}/", normalize_dir(dir))) {
                return;
            }
            if sizes.contains_key(sha) {
                shas.insert(sha.to_string());
            }
        }
    })?;
    Ok(shas.iter().filter_map(|s| sizes.get(s)).map(|o| o.bytes).sum())
}

fn normalize_dir(dir: &str) -> String {
    dir.replace('\\', "/").trim_end_matches('/').to_string()
}

/// HEAD + 对象库签名：任一变化就让历史缓存失效（`git gc` 会改变 pack 统计）。
fn history_key(git: &Git, repo: &Path, head: Option<&str>) -> String {
    let stats = git
        .text(repo, &["count-objects", "-v"])
        .unwrap_or_default()
        .lines()
        .filter(|l| l.starts_with("count:") || l.starts_with("size-pack:") || l.starts_with("in-pack:"))
        .map(|l| l.replace(' ', ""))
        .collect::<Vec<_>>()
        .join(";");
    format!("{}|{}", head.unwrap_or("-"), stats)
}

/// 从缓存读最近一次扫描的总计（快照, 历史未压缩, 压缩后），供其它页面显示一行体积摘要。
pub fn cached_summary(repo: &Path) -> Option<(u64, u64, u64)> {
    let cache = Cache::load(repo).ok()?;
    let snap = cache
        .snapshot
        .iter()
        .max_by(|a, b| a.0.cmp(b.0))
        .map(|(_, v)| v)?;
    let snapshot = snap.get("").copied()?;
    let hist = cache.history.get("");
    Some((
        snapshot,
        hist.map(|h| h.bytes).unwrap_or(DirSize::UNKNOWN),
        hist.map(|h| h.packed).unwrap_or(DirSize::UNKNOWN),
    ))
}

/// 从缓存读按压缩后占用降序的目录（目录, 快照, 历史未压缩, 压缩后），供历史页的体积列表。
pub fn cached_ranked(repo: &Path, limit: usize) -> Vec<(String, u64, u64, u64)> {
    let Ok(cache) = Cache::load(repo) else {
        return Vec::new();
    };
    let Some(snap) = cache
        .snapshot
        .iter()
        .max_by(|a, b| a.0.cmp(b.0))
        .map(|(_, v)| v)
    else {
        return Vec::new();
    };
    let mut rows: Vec<(String, u64, u64, u64)> = cache
        .history
        .iter()
        .filter(|(d, _)| !d.is_empty())
        .map(|(d, h)| {
            (
                d.clone(),
                snap.get(d).copied().unwrap_or(0),
                h.bytes,
                h.packed,
            )
        })
        .collect();
    rows.sort_by(|a, b| b.3.cmp(&a.3));
    rows.truncate(limit);
    rows
}

/// 缓存文件位置：Windows 用 `%LOCALAPPDATA%\rf-gitops`，其它平台用 `~/.cache/rf-gitops`。
pub fn cache_dir() -> Option<PathBuf> {
    if let Ok(v) = std::env::var("LOCALAPPDATA") {
        return Some(PathBuf::from(v).join("rf-gitops"));
    }
    if let Ok(v) = std::env::var("XDG_CACHE_HOME") {
        return Some(PathBuf::from(v).join("rf-gitops"));
    }
    std::env::var("HOME")
        .ok()
        .map(|h| PathBuf::from(h).join(".cache/rf-gitops"))
}

fn repo_cache_file(repo: &Path) -> Option<PathBuf> {
    let dir = cache_dir()?.join("size");
    let key = fnv1a(&repo.to_string_lossy().to_lowercase());
    Some(dir.join(format!("{key:016x}.tsv")))
}

fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    h
}

#[derive(Debug, Default)]
struct Cache {
    snapshot: HashMap<String, BTreeMap<String, u64>>,
    history_key: Option<String>,
    history: BTreeMap<String, Hist>,
}

impl Cache {
    fn load(repo: &Path) -> Result<Self> {
        let path = repo_cache_file(repo).context("无法确定缓存目录")?;
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(_) => return Ok(Self::default()),
        };
        // 旧版本（v1 只有两列）直接丢弃，避免把缺失的压缩列误读成 0。
        if !text.starts_with("v2\n") {
            return Ok(Self::default());
        }
        let mut cache = Self::default();
        let mut section = String::new();
        let mut snap_key = String::new();
        for line in text.lines().skip(1) {
            if let Some(rest) = line.strip_prefix("snapshot-key\t") {
                snap_key = rest.to_string();
                section = "snapshot".into();
                cache.snapshot.entry(snap_key.clone()).or_default();
                continue;
            }
            if let Some(rest) = line.strip_prefix("history-key\t") {
                section = "history".into();
                cache.history_key = Some(rest.to_string());
                continue;
            }
            let mut it = line.splitn(3, '\t');
            let Some(dir) = it.next() else { continue };
            match section.as_str() {
                "snapshot" => {
                    let Some(bytes) = it.next().and_then(|s| s.parse::<u64>().ok()) else {
                        continue;
                    };
                    cache
                        .snapshot
                        .entry(snap_key.clone())
                        .or_default()
                        .insert(dir.to_string(), bytes);
                }
                "history" => {
                    let (Some(bytes), Some(packed)) = (
                        it.next().and_then(|s| s.parse::<u64>().ok()),
                        it.next().and_then(|s| s.parse::<u64>().ok()),
                    ) else {
                        continue;
                    };
                    cache
                        .history
                        .insert(dir.to_string(), Hist { bytes, packed });
                }
                _ => {}
            }
        }
        Ok(cache)
    }

    fn save(&self, repo: &Path) -> Result<()> {
        let Some(path) = repo_cache_file(repo) else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out = String::from("v2\n");
        for (key, dirs) in &self.snapshot {
            out.push_str(&format!("snapshot-key\t{key}\n"));
            for (dir, bytes) in dirs {
                out.push_str(&format!("{dir}\t{bytes}\n"));
            }
        }
        if let Some(key) = &self.history_key {
            out.push_str(&format!("history-key\t{key}\n"));
            for (dir, h) in &self.history {
                out.push_str(&format!("{dir}\t{}\t{}\n", h.bytes, h.packed));
            }
        }
        std::fs::write(path, out)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregates_ls_tree_paths() {
        let raw = b"100644 blob aaa 100\tsrc/top.v\0\
100644 blob bbb 50\tsrc/sub/clk.v\0\
100644 blob ccc 7\tREADME.md\0";
        let m = parse_ls_tree(raw);
        assert_eq!(m[""], 157);
        assert_eq!(m["src"], 150);
        assert_eq!(m["src/sub"], 50);
        assert_eq!(m.get("README.md"), None);
    }

    #[test]
    fn ancestors_include_every_level() {
        let mut m = BTreeMap::new();
        add_to_ancestors(&mut m, "a/b/c/d.v", 10);
        assert_eq!(m[""], 10);
        assert_eq!(m["a"], 10);
        assert_eq!(m["a/b"], 10);
        assert_eq!(m["a/b/c"], 10);
        assert_eq!(m.get("a/b/c/d.v"), None);
    }

    #[test]
    fn ls_tree_files_skip_submodules() {
        let raw = b"100644 blob aaa 100\tsrc/top.v\0\
100644 blob bbb 50\tsrc/sub/clk.v\0\
160000 commit ccc -\tvendor/lib\0";
        let files = parse_ls_tree_files(raw);
        assert_eq!(
            files,
            vec![
                ("src/top.v".to_string(), 100),
                ("src/sub/clk.v".to_string(), 50),
            ]
        );
    }
}
