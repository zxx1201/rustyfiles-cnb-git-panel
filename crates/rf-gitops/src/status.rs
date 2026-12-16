//! `git status --porcelain=v2 -z` 的解析与"是否显示"的过滤模型。
//!
//! 上游 `rf_win::git` 已经有一套 `FileState` / `GitStatus`（含文件夹折叠），主文件列表直接用它。
//! 这里再解析一次的目的只有两个：
//! 1. 把 `untracked` 与 `ignored` 严格分开并给出**数量**（白名单仓库里 ignored 是天文数字，
//!    必须能显示"本目录 3,241 个被忽略"而不是把它们混进未跟踪）；
//! 2. 为筛选开关提供与 UI 无关的判定函数，便于单元测试。

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;

use crate::run::Git;

/// 单个路径的状态。一个路径可能同时"已暂存 + 又改了"，这里按最强语义归一类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EntryKind {
    Conflicted,
    Renamed,
    Deleted,
    Modified,
    Staged,
    Untracked,
    Ignored,
}

impl EntryKind {
    pub fn is_uncommitted(self) -> bool {
        matches!(self, EntryKind::Untracked | EntryKind::Ignored)
    }

    /// 界面文案（与上游 i18n 的键对齐时由 UI 层再翻译一遍）。
    pub fn label(self) -> &'static str {
        match self {
            EntryKind::Conflicted => "冲突",
            EntryKind::Renamed => "重命名",
            EntryKind::Deleted => "已删除",
            EntryKind::Modified => "已修改",
            EntryKind::Staged => "已暂存",
            EntryKind::Untracked => "未跟踪",
            EntryKind::Ignored => "已忽略",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// 仓库相对路径，`/` 分隔。
    pub path: String,
    pub kind: EntryKind,
}

/// 各状态计数；文件夹行上的"12 未入库 · 3 已修改"就来自这里。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub staged: u32,
    pub modified: u32,
    pub deleted: u32,
    pub renamed: u32,
    pub untracked: u32,
    pub ignored: u32,
    pub conflicted: u32,
}

impl Counts {
    pub fn add(&mut self, kind: EntryKind) {
        match kind {
            EntryKind::Staged => self.staged += 1,
            EntryKind::Modified => self.modified += 1,
            EntryKind::Deleted => self.deleted += 1,
            EntryKind::Renamed => self.renamed += 1,
            EntryKind::Untracked => self.untracked += 1,
            EntryKind::Ignored => self.ignored += 1,
            EntryKind::Conflicted => self.conflicted += 1,
        }
    }

    pub fn merge(&mut self, other: Counts) {
        self.staged += other.staged;
        self.modified += other.modified;
        self.deleted += other.deleted;
        self.renamed += other.renamed;
        self.untracked += other.untracked;
        self.ignored += other.ignored;
        self.conflicted += other.conflicted;
    }

    pub fn total(&self) -> u32 {
        self.staged
            + self.modified
            + self.deleted
            + self.renamed
            + self.untracked
            + self.ignored
            + self.conflicted
    }

    pub fn uncommitted(&self) -> u32 {
        self.untracked + self.ignored
    }

    pub fn has_work(&self) -> bool {
        self.conflicted + self.modified + self.deleted + self.renamed + self.staged > 0
    }
}

/// 顶部筛选开关。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Filter {
    /// 全部显示。
    #[default]
    All,
    /// 隐藏未入库（untracked + ignored）。本仓库默认。
    HideUncommitted,
    /// 只显示有改动（暂存/修改/删除/重命名/冲突），即"仅看已修改"。
    ChangedOnly,
    /// 只显示冲突。
    ConflictsOnly,
}

impl Filter {
    pub fn allows(self, kind: EntryKind) -> bool {
        match self {
            Filter::All => true,
            Filter::HideUncommitted => !kind.is_uncommitted(),
            Filter::ChangedOnly => kind != EntryKind::Untracked
                && kind != EntryKind::Ignored
                && kind != EntryKind::Staged,
            Filter::ConflictsOnly => kind == EntryKind::Conflicted,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Filter::All => "全部",
            Filter::HideUncommitted => "隐藏未入库",
            Filter::ChangedOnly => "仅看修改",
            Filter::ConflictsOnly => "仅看冲突",
        }
    }
}

/// 读取并解析状态。
///
/// `include_ignored = true` 时追加 `--ignored=traditional`（忽略目录按目录折叠，代价可控）；
/// 白名单仓库里 ignored 动辄数万，默认不要打开。
pub fn status(git: &Git, repo: &Path, include_ignored: bool) -> Result<Vec<Entry>> {
    let mut args = vec!["status", "--porcelain=v2", "-z", "--untracked-files=all"];
    if include_ignored {
        args.push("--ignored=traditional");
    }
    let raw = git.bytes(repo, &args)?;
    Ok(parse(&raw))
}

/// 解析 `-z` 输出。单独暴露以便用固定样本做单测。
pub fn parse(raw: &[u8]) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut fields = raw.split(|b| *b == 0);
    while let Some(field) = fields.next() {
        if field.is_empty() {
            continue;
        }
        let text = String::from_utf8_lossy(field);
        match text.as_bytes()[0] {
            b'#' => continue, // 头信息：branch.oid / branch.head / branch.upstream ...
            b'?' => {
                if let Some(p) = text.strip_prefix("? ") {
                    out.push(Entry {
                        path: p.to_string(),
                        kind: EntryKind::Untracked,
                    });
                }
            }
            b'!' => {
                if let Some(p) = text.strip_prefix("! ") {
                    out.push(Entry {
                        path: p.to_string(),
                        kind: EntryKind::Ignored,
                    });
                }
            }
            b'1' => {
                // 1 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <path>
                if let Some(rest) = text.strip_prefix("1 ")
                    && let Some((xy, path)) = split_xy_path(rest, 6)
                {
                    out.push(Entry {
                        path,
                        kind: kind_from_xy(xy, false),
                    });
                }
            }
            b'2' => {
                // 2 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <X><score> <path>
                if let Some(rest) = text.strip_prefix("2 ")
                    && let Some((xy, path)) = split_xy_path(rest, 7)
                {
                    out.push(Entry {
                        path,
                        kind: kind_from_xy(xy, true),
                    });
                }
                // 重命名记录在 -z 下紧跟一个额外的原路径字段，丢弃。
                let _ = fields.next();
            }
            b'u' => {
                // u <XY> <sub> <m1> <m2> <m3> <mW> <h1> <h2> <h3> <path>
                if let Some(rest) = text.strip_prefix("u ")
                    && let Some((_, path)) = split_xy_path(rest, 8)
                {
                    out.push(Entry {
                        path,
                        kind: EntryKind::Conflicted,
                    });
                }
            }
            _ => {}
        }
    }
    out
}

/// 从 `XY sub ... path` 中取出 XY 与 path：跳过 `skip` 个空格分隔字段。
fn split_xy_path(rest: &str, skip: usize) -> Option<(&str, String)> {
    let mut it = rest.splitn(skip + 2, ' ');
    let xy = it.next()?;
    for _ in 0..skip {
        it.next()?;
    }
    let path = it.next()?;
    Some((xy, path.to_string()))
}

fn kind_from_xy(xy: &str, renamed: bool) -> EntryKind {
    let mut chars = xy.chars();
    let x = chars.next().unwrap_or('.');
    let y = chars.next().unwrap_or('.');
    if renamed || x == 'R' || y == 'R' {
        return EntryKind::Renamed;
    }
    if x == 'D' || y == 'D' {
        return EntryKind::Deleted;
    }
    if x != '.' && y == '.' {
        return EntryKind::Staged;
    }
    if x == '.' && y != '.' {
        return EntryKind::Modified;
    }
    if x != '.' {
        return EntryKind::Staged;
    }
    EntryKind::Modified
}

/// 把每个条目计入其所有父目录（不含根）。用于文件夹行聚合。
pub fn counts_by_dir(entries: &[Entry]) -> BTreeMap<String, Counts> {
    let mut map: BTreeMap<String, Counts> = BTreeMap::new();
    for e in entries {
        let mut idx = 0;
        while let Some(pos) = e.path[idx..].find('/') {
            let dir = &e.path[..idx + pos];
            map.entry(dir.to_string()).or_default().add(e.kind);
            idx += pos + 1;
        }
    }
    map
}

/// 全仓库计数。
pub fn total_counts(entries: &[Entry]) -> Counts {
    let mut c = Counts::default();
    for e in entries {
        c.add(e.kind);
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    fn z(records: &[&str]) -> Vec<u8> {
        let mut v = Vec::new();
        for r in records {
            v.extend_from_slice(r.as_bytes());
            v.push(0);
        }
        v
    }

    #[test]
    fn parses_all_record_types() {
        let raw = z(&[
            "# branch.oid 1234",
            "# branch.head main",
            "1 .M N... 100644 100644 100644 aaa bbb src/top.v",
            "1 M. N... 100644 100644 100644 aaa bbb doc/readme.docx",
            "2 R. N... 100644 100644 100644 aaa bbb R100 new/name.v",
            "old/name.v",
            "u UU N... 100644 100644 100644 100644 aaa bbb ccc con/x.v",
            "? build/out.bin",
            "! proj.runs/top.log",
        ]);
        let e = parse(&raw);
        assert_eq!(e.len(), 6);
        assert_eq!(e[0].path, "src/top.v");
        assert_eq!(e[0].kind, EntryKind::Modified);
        assert_eq!(e[1].kind, EntryKind::Staged);
        assert_eq!(e[2].kind, EntryKind::Renamed);
        assert_eq!(e[3].kind, EntryKind::Conflicted);
        assert_eq!(e[4].kind, EntryKind::Untracked);
        assert_eq!(e[5].kind, EntryKind::Ignored);
    }

    #[test]
    fn filters_behave() {
        assert!(!Filter::HideUncommitted.allows(EntryKind::Ignored));
        assert!(Filter::HideUncommitted.allows(EntryKind::Modified));
        assert!(Filter::ChangedOnly.allows(EntryKind::Modified));
        assert!(!Filter::ChangedOnly.allows(EntryKind::Staged));
        assert!(Filter::ConflictsOnly.allows(EntryKind::Conflicted));
        assert!(!Filter::ConflictsOnly.allows(EntryKind::Modified));
    }

    #[test]
    fn aggregates_to_parent_dirs() {
        let e = vec![
            Entry {
                path: "a/b/c.v".into(),
                kind: EntryKind::Modified,
            },
            Entry {
                path: "a/b/d.v".into(),
                kind: EntryKind::Untracked,
            },
            Entry {
                path: "a/e.v".into(),
                kind: EntryKind::Ignored,
            },
        ];
        let m = counts_by_dir(&e);
        assert_eq!(m["a"].modified, 1);
        assert_eq!(m["a"].untracked, 1);
        assert_eq!(m["a"].ignored, 1);
        assert_eq!(m["a/b"].modified, 1);
        assert_eq!(m["a/b"].untracked, 1);
        assert_eq!(m["a/b"].ignored, 0);
    }
}
