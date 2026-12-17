//! Git 操作面板：一个窗口覆盖规格 §3（操作）、§4.1（状态）、§4.3（规则）、§5（备份引导）
//! 与历史清理。
//!
//! 分工：
//! - 本文件只做「取数据 → 画界面 → 把用户选择交给 `rf_gitops::ops`」；
//! - 所有写操作都先经 [`GitPanel::confirm_plan`] 展示完整命令与影响范围，确认后才执行；
//! - 执行输出原样进下方的输出面板，失败时追加 [`rf_gitops::ops::explain`] 的人话建议。
//!
//! 文案暂时中文直写（未走 `t!()`），与体积窗口保持一致；已知偏差。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use futures::StreamExt;
use futures::channel::mpsc;
use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rf_gitops::ops::{self, Danger, Plan, RunResult};
use rf_gitops::rules::{self, Audit, RulesSource};
use rf_gitops::status::{self, Counts, Entry, EntryKind, Filter};
use rf_gitops::Git;

use crate::git_size_view::GitSizeView;
use crate::prompt::{self, Button, Kind};
use crate::theme::Palette;
use crate::{t, tf};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Status,
    Residue,
    Volume,
    Rules,
    Backup,
    Cleanup,
}

impl Tab {
    const ALL: [Tab; 6] = [
        Tab::Status,
        Tab::Residue,
        Tab::Volume,
        Tab::Rules,
        Tab::Backup,
        Tab::Cleanup,
    ];

    fn label(self) -> &'static str {
        match self {
            Tab::Status => t!("Status"),
            Tab::Residue => t!("History leftovers"),
            Tab::Volume => t!("Size"),
            Tab::Rules => t!("Rules"),
            Tab::Backup => t!("Backup upload"),
            Tab::Cleanup => t!("History cleanup"),
        }
    }
}

/// 历史残留页的两个列表。
#[derive(Clone, Copy, PartialEq, Eq)]
enum ResidueView {
    /// 现有文件（HEAD 里被跟踪的文件），按大小降序。
    Existing,
    /// 已删除文件（历史里出现、HEAD 已没有），按大小降序。
    Deleted,
}

/// 规则页可编辑的仓库内文件（别名在 `~/.gitconfig`，见别名类型集区）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum RuleKind {
    Ignore,
    Hook,
}

impl RuleKind {
    fn id(self) -> &'static str {
        match self {
            RuleKind::Ignore => "ignore",
            RuleKind::Hook => "hook",
        }
    }

    fn title(self) -> &'static str {
        match self {
            RuleKind::Ignore => t!(".gitignore · allowlist"),
            RuleKind::Hook => t!("pre-commit · hook"),
        }
    }

    fn desc(self) -> &'static str {
        match self {
            RuleKind::Ignore => t!("Ignore everything (*), then allow types one by one — this decides what Git can see"),
            RuleKind::Hook => t!("Checks the staged file extensions before a commit and blocks anything not on the allowlist"),
        }
    }
}

/// 一个被解压的压缩包的预检信息（卡片第 3 项）。
#[derive(Clone)]
struct ArchiveInfo {
    name: String,
    original: u64,
    files: u64,
    bytes: u64,
    elapsed_ms: u128,
}

/// 状态页的一行：目录聚合行或文件行。
#[derive(Clone)]
enum Row {
    Dir {
        path: String,
        depth: usize,
        counts: Counts,
    },
    File {
        path: String,
        depth: usize,
        kind: EntryKind,
    },
}

struct Snapshot {
    branch: String,
    ahead: u32,
    behind: u32,
    remote: Option<String>,
    entries: Vec<Entry>,
    counts: Counts,
    gitignore: String,
    precommit: String,
    aliases: String,
    audit: Option<Audit>,
    rule_ignore: BTreeSet<String>,
    rule_ignore_dirs: BTreeSet<String>,
    rule_hook: BTreeSet<String>,
    /// `~/.gitconfig` 里实际存在的别名类型集（`addv` 排最前）。
    rule_alias_sets: Vec<(String, BTreeSet<String>)>,
}

enum Msg {
    Line(String),
    Done(RunResult),
    CopyFailed(String),
}

pub struct GitPanel {
    repo: PathBuf,
    /// 打开面板时所在的文件夹（`repo` 之内）；提交默认只作用于它及其子目录。
    base: PathBuf,
    tab: Tab,
    busy: bool,
    loaded: bool,
    load_error: Option<String>,

    branch: String,
    ahead: u32,
    behind: u32,
    remote: Option<String>,

    entries: Vec<Entry>,
    counts: Counts,
    visible: Vec<Row>,
    filter: Filter,
    include_ignored: bool,
    checked: BTreeSet<String>,
    selected_file: Option<String>,

    status_scroll: UniformListScrollHandle,

    diff: String,
    diff_title: String,

    output: String,
    output_title: String,

    gitignore: String,
    precommit: String,
    aliases: String,
    audit: Option<Audit>,
    /// 规则页可编辑的类型集与忽略文件夹名（添加/删除后立即写回对应文件）。
    rule_ignore: BTreeSet<String>,
    rule_ignore_dirs: BTreeSet<String>,
    rule_hook: BTreeSet<String>,
    rule_alias_sets: Vec<(String, BTreeSet<String>)>,
    rule_note: Option<String>,

    /// 历史残留页：两个列表 + 勾选 + 扫描状态。
    residue_view: ResidueView,
    residue_tracked: Vec<rf_gitops::size::TrackedFile>,
    residue_deleted: Vec<rf_gitops::size::ResidueFile>,
    residue_checked: BTreeSet<String>,
    residue_note: Option<String>,
    residue_scanning: bool,
    residue_scroll: UniformListScrollHandle,
    _residue_task: Option<Task<()>>,

    backup_dirs: Vec<PathBuf>,
    backup_archives: Vec<PathBuf>,
    backup_extracted: Vec<ArchiveInfo>,
    backup_temp: Option<PathBuf>,
    /// 预检时实际参与统计的源（目录或临时解压目录 + 目标子目录名）。
    backup_sources: Vec<(PathBuf, String)>,
    /// 执行备份前的复制任务（仓库、源、目标子目录、只复制这些仓库相对路径），由 execute_plan 消费。
    pending_copy: Option<(PathBuf, Vec<(PathBuf, String)>, String, BTreeSet<String>)>,
    backup_target: String,
    /// 备份页的临时白名单规则（不写入 `.gitignore`）；`custom == false` 时跟随仓库 `.gitignore`。
    backup_filter_types: BTreeSet<String>,
    backup_filter_dirs: BTreeSet<String>,
    backup_filter_custom: bool,
    backup_precheck: Option<ops::BackupPrecheck>,
    backup_note: Option<String>,
    /// 预检阈值（大文件 / 强确认文件数 / 强确认总量），持久化到 %LOCALAPPDATA%。
    backup_limits: ops::Limits,

    purge_path: String,
    purge_sim: Option<ops::PurgeSim>,
    purge_note: Option<String>,

    /// 冲突视图：待解决的冲突文件、当前选中的文件、逐块取哪一侧。
    conflict_files: Vec<String>,
    conflict_sel: usize,
    conflict_hunks: Vec<ops::ConflictHunk>,
    conflict_takes: Vec<ops::Take>,
    conflict_note: Option<String>,

    size_view: Option<Entity<GitSizeView>>,
    _task: Option<Task<()>>,
}

impl GitPanel {
    pub fn new(repo: PathBuf, base: PathBuf, cx: &mut Context<Self>) -> Self {
        // 打开位置不在仓库里（或就是仓库根）时，按仓库根处理。
        let base = if base.starts_with(&repo) { base } else { repo.clone() };
        let mut this = Self {
            repo: repo.clone(),
            base,
            tab: Tab::Status,
            busy: false,
            loaded: false,
            load_error: None,
            branch: String::new(),
            ahead: 0,
            behind: 0,
            remote: None,
            entries: Vec::new(),
            counts: Counts::default(),
            visible: Vec::new(),
            filter: Filter::All,
            include_ignored: false,
            checked: BTreeSet::new(),
            selected_file: None,
            status_scroll: UniformListScrollHandle::new(),
            diff: String::new(),
            diff_title: String::new(),
            output: String::new(),
            output_title: String::new(),
            gitignore: String::new(),
            precommit: String::new(),
            aliases: String::new(),
            audit: None,
            rule_ignore: BTreeSet::new(),
            rule_ignore_dirs: BTreeSet::new(),
            rule_hook: BTreeSet::new(),
            rule_alias_sets: Vec::new(),
            rule_note: None,
            residue_view: ResidueView::Deleted,
            residue_tracked: Vec::new(),
            residue_deleted: Vec::new(),
            residue_checked: BTreeSet::new(),
            residue_note: None,
            residue_scanning: false,
            residue_scroll: UniformListScrollHandle::new(),
            _residue_task: None,
            backup_dirs: Vec::new(),
            backup_archives: Vec::new(),
            backup_extracted: Vec::new(),
            backup_temp: None,
            backup_sources: Vec::new(),
            pending_copy: None,
            backup_target: String::new(),
            backup_filter_types: BTreeSet::new(),
            backup_filter_dirs: BTreeSet::new(),
            backup_filter_custom: false,
            backup_precheck: None,
            backup_note: None,
            backup_limits: load_limits(),
            purge_path: String::new(),
            purge_sim: None,
            purge_note: None,
            conflict_files: Vec::new(),
            conflict_sel: 0,
            conflict_hunks: Vec::new(),
            conflict_takes: Vec::new(),
            conflict_note: None,
            size_view: None,
            _task: None,
        };
        this.reload(cx);
        this
    }

    fn size_view(&mut self, cx: &mut Context<Self>) -> Entity<GitSizeView> {
        self.size_view
            .get_or_insert_with(|| {
                let repo = self.repo.clone();
                cx.new(move |cx| GitSizeView::new(repo, cx))
            })
            .clone()
    }

    /// 一次后台读取所有只读数据（status / 规则审计），完成后一次性替换。
    fn reload(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let repo = self.repo.clone();
        let include_ignored = self.include_ignored;
        let (tx, mut rx) = mpsc::unbounded::<Result<Snapshot, String>>();
        std::thread::Builder::new()
            .name("rf-git-panel".into())
            .spawn(move || {
                let _ = tx.unbounded_send(read_snapshot(&repo, include_ignored));
            })
            .ok();
        self._task = Some(cx.spawn(async move |this, cx| {
            if let Some(r) = rx.next().await {
                let _ = this.update(cx, |v, cx| {
                    match r {
                        Ok(s) => v.apply(s),
                        Err(e) => v.load_error = Some(e),
                    }
                    v.loaded = true;
                    cx.notify();
                });
            }
        }));
    }

    fn apply(&mut self, s: Snapshot) {
        self.branch = s.branch;
        self.ahead = s.ahead;
        self.behind = s.behind;
        self.remote = s.remote;
        self.entries = s.entries;
        self.counts = s.counts;
        self.gitignore = s.gitignore;
        self.precommit = s.precommit;
        self.aliases = s.aliases;
        self.audit = s.audit;
        self.rule_ignore = s.rule_ignore;
        self.rule_ignore_dirs = s.rule_ignore_dirs;
        self.rule_hook = s.rule_hook;
        self.rule_alias_sets = s.rule_alias_sets;
        if !self.backup_filter_custom {
            let wl = rules::parse_gitignore(&self.gitignore);
            self.backup_filter_types = wl.types;
            self.backup_filter_dirs = wl.ignored_dirs;
        }
        self.load_error = None;
        self.rebuild_visible();
        self.refresh_conflicts();
    }

    /// 重新读取冲突文件与逐块内容（冲突视图的数据源）。
    fn refresh_conflicts(&mut self) {
        self.conflict_files = self
            .entries
            .iter()
            .filter(|e| e.kind == EntryKind::Conflicted)
            .map(|e| e.path.clone())
            .collect();
        if self.conflict_sel >= self.conflict_files.len() {
            self.conflict_sel = 0;
        }
        self.conflict_hunks.clear();
        self.conflict_takes.clear();
        self.conflict_note = None;
        if let Some(path) = self.conflict_files.get(self.conflict_sel) {
            let text = std::fs::read_to_string(self.repo.join(path)).unwrap_or_default();
            self.conflict_hunks = ops::parse_conflicts(&text);
            self.conflict_takes = vec![ops::Take::Ours; self.conflict_hunks.len()];
            if self.conflict_hunks.is_empty() {
                self.conflict_note = Some(tf!(
                    "No standard conflict markers in {} (a binary conflict, or it was already edited by hand): use whole file as ours/theirs below.",
                    path
                ));
            }
        }
    }

    fn write_conflict_file(&mut self) -> Option<String> {
        let path = self.conflict_files.get(self.conflict_sel)?.clone();
        let text = std::fs::read_to_string(self.repo.join(&path)).ok()?;
        let resolved = ops::resolve_conflicts_take(&text, &self.conflict_takes);
        std::fs::write(self.repo.join(&path), resolved).ok()?;
        Some(path)
    }

    /// 按筛选与文件夹聚合重建状态页的行模型。
    fn rebuild_visible(&mut self) {
        let mut rows = Vec::new();
        build_rows(&self.entries, self.filter, &mut rows);
        self.visible = rows;
        let existing: BTreeSet<String> = self.entries.iter().map(|e| e.path.clone()).collect();
        self.checked.retain(|p| existing.contains(p));
    }

    fn execute_plan(&mut self, plan: Plan, cx: &mut Context<Self>) {
        self.busy = true;
        let is_backup = plan.title.contains("备份");
        let copy = if is_backup {
            self.pending_copy.take()
        } else {
            // 取消掉的强确认会留下复制任务；非备份操作绝不消费它
            self.pending_copy = None;
            None
        };
        self.output_title = plan.title.clone();
        let is_purge = plan.title.contains("彻底删除");
        self.output = tf!(
            "Scope: {}\n\nCommands:\n{}\n\nRunning…\n",
            plan.affects_text(),
            plan.commands_text()
        );
        cx.notify();

        let repo = self.repo.clone();
        let (tx, mut rx) = mpsc::unbounded::<Msg>();
        let tx_line = tx.clone();
        std::thread::Builder::new()
            .name("rf-git-op".into())
            .spawn(move || {
                if let Some((repo_copy, sources, target, allowed)) = copy {
                    match ops::copy_sources_filtered(&repo_copy, &sources, &target, Some(&allowed)) {
                        Ok(dirs) => {
                            let _ = tx_line.unbounded_send(Msg::Line(tf!(
                                "Copied {} source folders to {}/ (copy done, running the git commands)",
                                dirs.len(),
                                target
                            )));
                        }
                        Err(e) => {
                            let _ = tx.unbounded_send(Msg::CopyFailed(format!("{e:#}")));
                            return;
                        }
                    }
                }
                let git = Git::new();
                let r = ops::execute(&git, &repo, &plan, &mut |line| {
                    if is_backup {
                        append_backup_log(&format!(
                            "{{\"ts\":\"{}\",\"event\":\"cmd\",\"cmd\":\"{}\"}}",
                            stamp_now(),
                            json_escape(line)
                        ));
                    }
                    let _ = tx_line.unbounded_send(Msg::Line(line.to_string()));
                });
                let _ = tx.unbounded_send(Msg::Done(r));
            })
            .ok();

        self._task = Some(cx.spawn(async move |this, cx| {
            while let Some(msg) = rx.next().await {
                match msg {
                    Msg::Line(l) => {
                        let _ = this.update(cx, |v, cx| {
                            v.output.push_str(&l);
                            v.output.push('\n');
                            cx.notify();
                        });
                    }
                    Msg::CopyFailed(e) => {
                        let _ = this.update(cx, |v, cx| {
                            v.busy = false;
                            v.output.push_str(&tf!(
                                "\nCopy failed: {}\nNo git command was run (the repository is unchanged, the temporary folder stays).\n",
                                e
                            ));
                            if is_backup {
                                append_backup_log(&format!(
                                    "{{\"ts\":\"{}\",\"event\":\"copy_failed\",\"error\":\"{}\"}}",
                                    stamp_now(),
                                    json_escape(&e)
                                ));
                            }
                            cx.notify();
                        });
                        break;
                    }
                    Msg::Done(r) => {
                        let _ = this.update(cx, |v, cx| {
                            v.busy = false;
                            v.output = r.report();
                            if let Some(step) = r.failed_command() {
                                v.output.push_str(&tf!("Failed command: {}\n", step.command));
                                if let Some(a) = ops::explain(&step.stderr, &step.stdout) {
                                    v.output.push_str(&format!("\n{}\n", a.headline));
                                    for n in a.next {
                                        v.output.push_str(&format!("→ {n}\n"));
                                    }
                                }
                            }
                            if is_backup {
                                let failed = r.failed_at.map(|i| i + 1);
                                append_backup_log(&format!(
                                    "{{\"ts\":\"{}\",\"event\":\"result\",\"ok\":{},\"failed_step\":{},\"title\":\"{}\"}}",
                                    stamp_now(),
                                    r.ok(),
                                    failed.map(|n| n.to_string()).unwrap_or_else(|| "null".into()),
                                    json_escape(&v.output_title)
                                ));
                                // 备份跑完（成功或失败）就删临时解压目录，只留日志
                                if let Some(temp) = v.backup_temp.take() {
                                    std::thread::spawn(move || {
                                        let _ = std::fs::remove_dir_all(temp);
                                    });
                                    v.backup_note = Some(
                                        t!("The temporary extract folder is deleted (the log stays; use \"Export backup log…\")")
                                            .to_string(),
                                    );
                                }
                            }
                            v.reload(cx);
                            if is_purge {
                                // 历史被重写：勾选作废，清单重扫
                                v.residue_checked.clear();
                                v.residue_tracked.clear();
                                v.scan_residue(cx);
                            }
                            cx.notify();
                        });
                        break;
                    }
                }
            }
        }));
    }

    /// 确认卡片：完整命令 + 影响范围。
    fn confirm_plan(&mut self, plan: Plan, window: &mut Window, cx: &mut Context<Self>) {
        let message = tf!(
            "Scope: {}\n\nThe exact commands:\n{}\n\nThe output is shown unchanged below (stdout / stderr are not rewritten).",
            if plan.affects.is_empty() {
                t!("(not declared)").to_string()
            } else {
                plan.affects_text()
            },
            plan.commands_text()
        );
        let label = if plan.danger == Danger::Destructive {
            t!("Run (cannot be undone)")
        } else {
            t!("Run")
        };
        let this = cx.entity().downgrade();
        let p = plan.clone();
        let run = Button::new(
            label,
            if plan.danger == Danger::Destructive {
                Kind::Danger
            } else {
                Kind::Primary
            },
            move |_, window, cx| {
                let (p, this) = (p.clone(), this.clone());
                let _ = window;
                let _ = this.update(cx, |v, cx| v.execute_plan(p, cx));
                Ok(())
            },
        );
        prompt::show(
            plan.title.clone(),
            Some(message),
            None,
            vec![run, Button::cancel()],
            window,
            cx,
        );
    }

    /// 写操作前的统一入口：确认后执行。
    fn run(&mut self, plan: Plan, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_plan(plan, window, cx);
    }

    fn selected_paths(&self) -> Vec<String> {
        self.checked.iter().cloned().collect()
    }

    /// 打开位置相对仓库根的路径（`/` 分隔）；面板开在仓库根时返回 `None`。
    fn base_rel(&self) -> Option<String> {
        let rel = self.base.strip_prefix(&self.repo).ok()?;
        let s = rel.to_string_lossy().replace('\\', "/");
        (!s.is_empty()).then_some(s)
    }

    /// 提交/批量加入的默认范围：只算当前文件夹及其子目录。
    fn in_base(&self, path: &str) -> bool {
        match self.base_rel() {
            Some(rel) => path == rel || path.starts_with(&format!("{rel}/")),
            None => true,
        }
    }

    /// 当前文件夹里的状态条目（提交与白名单批量 add 用）。
    fn entries_in_base(&self) -> Vec<Entry> {
        self.entries.iter().filter(|e| self.in_base(&e.path)).cloned().collect()
    }
}

/// 递归构建「目录聚合 + 文件」行模型（目录行在前，按名字排序）。
fn build_rows(entries: &[Entry], filter: Filter, out: &mut Vec<Row>) {
    struct Node {
        dirs: std::collections::BTreeMap<String, Node>,
        files: Vec<(String, EntryKind)>,
        counts: Counts,
    }
    let mut root = Node {
        dirs: Default::default(),
        files: Vec::new(),
        counts: Counts::default(),
    };
    for e in entries {
        if !filter.allows(e.kind) {
            continue;
        }
        let mut node = &mut root;
        node.counts.add(e.kind);
        let parts: Vec<&str> = e.path.split('/').collect();
        for (i, part) in parts.iter().enumerate() {
            if i + 1 == parts.len() {
                node.files.push((part.to_string(), e.kind));
            } else {
                node = node.dirs.entry(part.to_string()).or_insert_with(|| Node {
                    dirs: Default::default(),
                    files: Vec::new(),
                    counts: Counts::default(),
                });
                node.counts.add(e.kind);
            }
        }
    }
    fn walk(node: &Node, prefix: &str, depth: usize, out: &mut Vec<Row>) {
        for (name, child) in &node.dirs {
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            out.push(Row::Dir {
                path: path.clone(),
                depth,
                counts: child.counts,
            });
            walk(child, &path, depth + 1, out);
        }
        for (name, kind) in &node.files {
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            out.push(Row::File {
                path,
                depth,
                kind: *kind,
            });
        }
    }
    walk(&root, "", 0, out);
}

fn read_snapshot(repo: &Path, include_ignored: bool) -> Result<Snapshot, String> {
    let git = Git::new();
    let entries = status::status(&git, repo, include_ignored).map_err(|e| format!("{e:#}"))?;
    let counts = status::total_counts(&entries);
    let branch = ops::current_branch(&git, repo).unwrap_or_default();
    let (mut ahead, mut behind) = (0, 0);
    if let Ok(list) = ops::branches(&git, repo)
        && let Some(b) = list.iter().find(|b| b.is_head)
    {
        ahead = b.ahead;
        behind = b.behind;
    }
    let remote = git
        .text(repo, &["remote", "get-url", "origin"])
        .ok()
        .filter(|s| !s.trim().is_empty());
    let src = RulesSource {
        gitignore: ops::read_gitignore(repo),
        pre_commit: ops::read_precommit(&git, repo),
        gitconfig: ops::read_gitconfig_alias(),
    };
    let rule_alias_sets = rules::list_alias_sets(&src.gitconfig);
    let alias_names: Vec<&str> = rule_alias_sets.iter().map(|(n, _)| n.as_str()).collect();
    let audit = Some(rules::audit(&src, &alias_names));
    let wl = rules::parse_gitignore(&src.gitignore);
    let rule_ignore = wl.types;
    let rule_ignore_dirs = wl.ignored_dirs;
    let rule_hook = rules::parse_precommit(&src.pre_commit);
    Ok(Snapshot {
        branch,
        ahead,
        behind,
        remote,
        entries,
        counts,
        gitignore: src.gitignore,
        precommit: src.pre_commit,
        aliases: src.gitconfig,
        audit,
        rule_ignore,
        rule_ignore_dirs,
        rule_hook,
        rule_alias_sets,
    })
}

impl Render for GitPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);

        let mut tabs = h_flex().gap_1();
        for t in Tab::ALL {
            let on = self.tab == t;
            tabs = tabs.child(
                div()
                    .id(("gp-tab", t as usize))
                    .px_3()
                    .py_1()
                    .rounded(px(6.))
                    .text_sm()
                    .cursor_pointer()
                    .when(on, |d| d.bg(p.accent).text_color(p.accent_text))
                    .when(!on, |d| {
                        d.text_color(p.text_secondary).hover(|s| s.bg(p.hover))
                    })
                    .child(t.label())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.tab = t;
                        if t == Tab::Volume {
                            this.size_view(cx);
                        }
                        if t == Tab::Residue && this.residue_tracked.is_empty() {
                            this.scan_residue(cx);
                        }
                        cx.notify();
                    })),
            );
        }

        let head = h_flex()
            .gap_3()
            .items_center()
            .child(
                div().text_sm().text_color(p.text).child(tf!(
                    "{}  ·  branch {}  ↑{} ↓{}",
                    self.repo.display(),
                    if self.branch.is_empty() {
                        t!("(none)")
                    } else {
                        &self.branch
                    },
                    self.ahead,
                    self.behind
                )),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .child(match &self.remote {
                        Some(r) => format!("origin: {r}"),
                        None => t!("No remote repository").to_string(),
                    }),
            )
            .children(self.base_rel().map(|rel| {
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .child(tf!("Scope: {}", format!("{rel}/")))
            }));

        let body = match self.tab {
            Tab::Status => self.render_status(&p, cx).into_any_element(),
            Tab::Residue => self.render_residue(&p, cx).into_any_element(),
            Tab::Volume => {
                let view = self.size_view(cx);
                v_flex().size_full().min_h_0().child(view).into_any_element()
            }
            Tab::Rules => self.render_rules(&p, cx).into_any_element(),
            Tab::Backup => self.render_backup(&p, cx).into_any_element(),
            Tab::Cleanup => self.render_cleanup(&p, cx).into_any_element(),
        };

        v_flex()
            .p_4()
            .gap_2()
            .size_full()
            .child(head)
            .child(tabs)
            // 必须是 flex 容器：否则子页签的 flex_1 不生效，体积页会塌成 0 高度且无法滚动
            .child(v_flex().flex_1().min_h_0().child(body))
            .child(
                v_flex()
                    .h(px(150.))
                    .gap_1()
                    .border_t_1()
                    .border_color(p.border)
                    .pt_2()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.text_secondary)
                                    .child(if self.output_title.is_empty() {
                                        t!("Command output").to_string()
                                    } else {
                                        tf!("Command output · {}", self.output_title)
                                    }),
                            )
                            .when(!self.output.is_empty(), |d| {
                                d.child(div().ml_auto().text_xs().text_color(p.text_secondary).child(if self.busy {
                                    t!("Running…")
                                } else {
                                    t!("Done")
                                }))
                            }),
                    )
                    .child(
                        div()
                            .id("gp-output")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .scrollbar_width(px(10.))
                            .text_xs()
                            .text_color(p.text)
                            .whitespace_normal()
                            .child(if self.output.is_empty() {
                                t!("Every write operation's stdout / stderr appears here unchanged; on failure it adds \"what went wrong + what to do next\".").to_string()
                            } else {
                                self.output.clone()
                            }),
                    ),
            )
    }
}

impl GitPanel {
    fn render_status(&mut self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let chips = {
            let mut row = h_flex().gap_1().items_center();
            for f in [
                Filter::All,
                Filter::HideUncommitted,
                Filter::ChangedOnly,
                Filter::ConflictsOnly,
            ] {
                let on = self.filter == f;
                row = row.child(
                    div()
                        .id(("gp-filter", f as usize))
                        .px_2()
                        .py_0p5()
                        .rounded(px(4.))
                        .text_xs()
                        .cursor_pointer()
                        .border_1()
                        .border_color(p.border)
                        .when(on, |d| d.bg(p.accent).text_color(p.accent_text))
                        .when(!on, |d| {
                            d.text_color(p.text_secondary).hover(|s| s.bg(p.hover))
                        })
                        .child(f.label())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.filter = f;
                            this.rebuild_visible();
                            cx.notify();
                        })),
                );
            }
            let ignored_on = self.include_ignored;
            row = row.child(
                div()
                    .id("gp-ignored-toggle")
                    .px_2()
                    .py_0p5()
                    .rounded(px(4.))
                    .text_xs()
                    .cursor_pointer()
                    .border_1()
                    .border_color(p.border)
                    .when(ignored_on, |d| d.bg(p.accent).text_color(p.accent_text))
                    .when(!ignored_on, |d| {
                        d.text_color(p.text_secondary).hover(|s| s.bg(p.hover))
                    })
                    .child(if ignored_on {
                        t!("ignored files listed").to_string()
                    } else {
                        tf!("ignored files are hidden by default ({}; click to list)", self.counts.ignored)
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.include_ignored = !this.include_ignored;
                        this.loaded = false;
                        this.reload(cx);
                    })),
            );
            row
        };

        let counts = div().text_xs().text_color(p.text_secondary).child(tf!(
            "Staged {} · Modified {} · Deleted {} · Renamed {} · Conflicted {} · Untracked {} · Ignored {}",
            self.counts.staged,
            self.counts.modified,
            self.counts.deleted,
            self.counts.renamed,
            self.counts.conflicted,
            self.counts.untracked,
            self.counts.ignored
        ));

        let actions = h_flex()
            .gap_2()
            .items_center()
            .child(btn(p, t!("Refresh"), "gp-refresh", cx, |v, _, cx| {
                v.loaded = false;
                v.reload(cx);
            }))
            .child(btn(p, t!("Select all"), "gp-sel-all", cx, |v, _, cx| {
                v.checked = v
                    .visible
                    .iter()
                    .filter_map(|r| match r {
                        Row::File { path, .. } => Some(path.clone()),
                        Row::Dir { .. } => None,
                    })
                    .collect();
                cx.notify();
            }))
            .child(btn(p, t!("Clear"), "gp-sel-none", cx, |v, _, cx| {
                v.checked.clear();
                cx.notify();
            }))
            .child(btn(p, t!("Stage"), "gp-add", cx, |v, window, cx| {
                let mut paths = v.selected_paths();
                if paths.is_empty() {
                    paths = v
                        .entries
                        .iter()
                        .filter(|e| v.in_base(&e.path))
                        .filter(|e| e.kind == EntryKind::Untracked || e.kind == EntryKind::Modified)
                        .map(|e| e.path.clone())
                        .collect();
                }
                if paths.is_empty() {
                    v.output = t!("No files to stage").into();
                    cx.notify();
                    return;
                }
                let plan = ops::plan_add(&paths);
                v.run(plan, window, cx);
            }))
            .child(btn(p, t!("Unstage"), "gp-unstage", cx, |v, window, cx| {
                let paths: Vec<String> = if v.checked.is_empty() {
                    v.entries
                        .iter()
                        .filter(|e| e.kind == EntryKind::Staged)
                        .map(|e| e.path.clone())
                        .collect()
                } else {
                    v.selected_paths()
                };
                if paths.is_empty() {
                    v.output = t!("No staged files").into();
                    cx.notify();
                    return;
                }
                let plan = ops::plan_unstage(&paths);
                v.run(plan, window, cx);
            }))
            .child(btn(p, t!("Allowlist add"), "gp-addv", cx, |v, window, cx| {
                let types = v
                    .audit
                    .as_ref()
                    .and_then(|a| a.alias_types.get("addv").cloned())
                    .or_else(|| v.audit.as_ref().map(|a| a.gitignore_types.clone()))
                    .unwrap_or_default();
                if types.is_empty() {
                    v.output = t!("Cannot read the allowlist types: check .gitignore / addv on the Rules page").into();
                    cx.notify();
                    return;
                }
                // 按清单挑出真正有改动的文件：`git add -- "*.v" "*.sv" …` 只要有一个扩展名
                // 没有文件就会整体失败（pathspec did not match any files）。
                let paths = ops::paths_of_types(&v.entries_in_base(), &types);
                if paths.is_empty() {
                    v.output = t!("No changed files of these allowlist types").into();
                    cx.notify();
                    return;
                }
                let plan = ops::plan_add(&paths);
                v.run(plan, window, cx);
            }))
            .child(btn(p, t!("Discard selected…"), "gp-discard", cx, |v, window, cx| {
                let mut tracked = Vec::new();
                let mut untracked = Vec::new();
                for path in v.checked.iter() {
                    if let Some(e) = v.entries.iter().find(|e| &e.path == path) {
                        if e.kind == EntryKind::Untracked {
                            untracked.push(path.clone());
                        } else {
                            tracked.push(path.clone());
                        }
                    }
                }
                if tracked.is_empty() && untracked.is_empty() {
                    v.output = t!("Pick the files to discard in the list above first").into();
                    cx.notify();
                    return;
                }
                let plan = ops::plan_discard(&tracked, &untracked);
                v.run(plan, window, cx);
            }))
            .child(btn(p, t!("Discard all…"), "gp-discard-all", cx, |v, window, cx| {
                let plan = ops::plan_discard_all(true);
                v.run(plan, window, cx);
            }))
            .child(btn(p, t!("Commit changes…"), "gp-commit", cx, |v, window, cx| {
                v.commit_dialog(window, cx);
            }));

        // 第二行：stash / tag / merge —— P0 里剩下的三个入口。
        let extras = h_flex()
            .gap_2()
            .items_center()
            .child(btn(p, t!("Stash…"), "gp-stash", cx, |v, window, cx| {
                v.stash_dialog(window, cx);
            }))
            .child(btn(p, t!("Tags…"), "gp-tags", cx, |v, window, cx| {
                v.tags_dialog(window, cx);
            }))
            .child(btn(p, t!("Merge…"), "gp-merge", cx, |v, window, cx| {
                v.merge_dialog(window, cx);
            }))
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .child(t!("Merge conflicts show up in the \"Conflicts\" area below (pick ours/theirs/both per block).")),
            );

        let conflict = (self.counts.conflicted > 0).then(|| self.render_conflict(p, cx));

        let n = self.visible.len();
        let list = uniform_list(
            "gp-status-list",
            n,
            cx.processor(|this, range: std::ops::Range<usize>, window, cx| {
                this.render_status_rows(range, window, cx)
            }),
        )
        .track_scroll(&self.status_scroll)
        .scrollbar_width(px(10.))
        .flex_1()
        .min_h_0();

        let diff = self.render_diff(p);
        let empty = (n == 0).then(|| {
            div()
                .p_2()
                .text_xs()
                .text_color(p.text_secondary)
                .child(t!("No files under the current filter. Ignored files are hidden; click \"ignored hidden by default\" above when you need them."))
        });

        v_flex()
            .gap_2()
            .size_full()
            .child(counts)
            .child(chips)
            .child(actions)
            .child(extras)
            .children(conflict)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .gap_3()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .h_full()
                            .child(list)
                            .children(empty),
                    )
                    .child(div().w(px(1.)).h_full().bg(p.border))
                    .child(v_flex().w(px(460.)).h_full().min_h_0().child(diff)),
            )
    }

    fn render_status_rows(
        &mut self,
        range: std::ops::Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let p = Palette::for_window(window);
        let mut out = Vec::with_capacity(range.len());
        for ix in range {
            let Some(row) = self.visible.get(ix).cloned() else {
                break;
            };
            match row {
                Row::Dir { path, depth, counts } => {
                    let id = format!("gp-dir-{ix}");
                    out.push(
                        h_flex()
                            .id(id)
                            .h(px(24.))
                            .gap_2()
                            .items_center()
                            .px_1()
                            .text_xs()
                            .text_color(p.text)
                            .child(div().w(px(14. * depth as f32)).flex_shrink_0())
                            .child(Icon::new(L::Folder).size(px(13.)).text_color(p.text_secondary))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(path),
                            )
                            .child(
                                div()
                                    .text_color(p.text_secondary)
                                    .child(folder_note(&counts)),
                            )
                            .into_any_element(),
                    );
                }
                Row::File { path, depth, kind } => {
                    let checked = self.checked.contains(&path);
                    let selected = self.selected_file.as_deref() == Some(path.as_str());
                    let id = format!("gp-file-{ix}");
                    out.push(
                        h_flex()
                            .id(id)
                            .h(px(24.))
                            .gap_2()
                            .items_center()
                            .px_1()
                            .rounded(px(4.))
                            .text_xs()
                            .text_color(p.text)
                            .when(selected, |d| d.bg(p.hover))
                            .child(div().w(px(14. * depth as f32)).flex_shrink_0())
                            .child(
                                div()
                                    .size(px(13.))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(3.))
                                    .border_1()
                                    .border_color(p.text_tertiary)
                                    .when(checked, |d| d.bg(p.accent).border_color(p.accent))
                                    .when(checked, |d| {
                                        d.child(Icon::new(L::Check).size(px(10.)).text_color(p.accent_text))
                                    }),
                            )
                            .child(
                                div()
                                    .w(px(64.))
                                    .flex_shrink_0()
                                    .text_color(kind_color(&p, kind))
                                    .child(kind.label()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(path.clone()),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.checked.contains(&path) {
                                    this.checked.remove(&path);
                                } else {
                                    this.checked.insert(path.clone());
                                }
                                this.selected_file = Some(path.clone());
                                this.diff_title = tf!("Workspace diff · {}", path);
                                this.load_diff(&path, cx);
                                cx.notify();
                            }))
                            .into_any_element(),
                    );
                }
            }
        }
        out
    }

    fn load_diff(&mut self, path: &str, cx: &mut Context<Self>) {
        let repo = self.repo.clone();
        let path = path.to_string();
        let (tx, mut rx) = mpsc::unbounded::<String>();
        std::thread::spawn(move || {
            let git = Git::new();
            let text = ops::diff_file(&git, &repo, &path, false)
                .or_else(|_| ops::diff_file(&git, &repo, &path, true))
                .unwrap_or_else(|e| tf!("Cannot read the diff: {}", format!("{e:#}")));
            let _ = tx.unbounded_send(text);
        });
        self._task = Some(cx.spawn(async move |this, cx| {
            if let Some(t) = rx.next().await {
                let _ = this.update(cx, |v, cx| {
                    v.diff = if t.trim().is_empty() {
                        t!("(no text diff: it may be binary, or the change is on the other side)").to_string()
                    } else {
                        t
                    };
                    cx.notify();
                });
            }
        }));
    }

    fn render_diff(&self, p: &Palette) -> impl IntoElement {
        let mut body = v_flex().gap_0p5();
        for line in self.diff.lines().take(4000) {
            let color = if line.starts_with("+++") || line.starts_with("---") {
                p.text_secondary
            } else if line.starts_with('+') {
                hsla(0.33, 0.6, 0.42, 1.)
            } else if line.starts_with('-') {
                hsla(0., 0.65, 0.52, 1.)
            } else if line.starts_with("@@") {
                p.accent
            } else if line.starts_with("diff --git") || line.starts_with("index ") {
                p.text_secondary
            } else {
                p.text
            };
            body = body.child(
                div()
                    .text_xs()
                    .text_color(color)
                    .whitespace_nowrap()
                    .child(line.to_string()),
            );
        }
        if self.diff.is_empty() {
            body = body.child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .child(t!("Select a file row on the left to see its diff here (+ green / - red).")),
            );
        }
        v_flex()
            .gap_1()
            .size_full()
            .child(div().text_xs().text_color(p.text_secondary).child(self.diff_title.clone()))
            .child(
                v_flex()
                    .id("gp-diff")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .scrollbar_width(px(10.))
                    .child(body),
            )
    }

    // ---- 历史残留（按文件大小排序：现有文件 / 已删除文件）----

    /// 扫描两个清单：现有文件（HEAD 快照）与历史残留（历史有、HEAD 已没有）。
    fn scan_residue(&mut self, cx: &mut Context<Self>) {
        if self.residue_scanning {
            return;
        }
        self.residue_scanning = true;
        self.residue_note =
            Some(t!("Scanning… (rev-list --objects --all; a large repository takes a while)").into());
        cx.notify();
        let repo = self.repo.clone();
        let (tx, mut rx) = mpsc::unbounded::<Result<
            (
                Vec<rf_gitops::size::TrackedFile>,
                Vec<rf_gitops::size::ResidueFile>,
            ),
            String,
        >>();
        std::thread::Builder::new()
            .name("rf-residue".into())
            .spawn(move || {
                let git = Git::new();
                let r = rf_gitops::size::tracked_files(&git, &repo, "HEAD")
                    .and_then(|tracked| {
                        rf_gitops::size::residue_files(&git, &repo, None, None)
                            .map(|deleted| (tracked, deleted))
                    })
                    .map_err(|e| format!("{e:#}"));
                let _ = tx.unbounded_send(r);
            })
            .ok();
        self._residue_task = Some(cx.spawn(async move |this, cx| {
            if let Some(r) = rx.next().await {
                let _ = this.update(cx, |v, cx| {
                    v.residue_scanning = false;
                    match r {
                        Ok((tracked, deleted)) => {
                            v.residue_tracked = tracked;
                            v.residue_deleted = deleted;
                            v.residue_note = None;
                            v.prune_residue_checked();
                        }
                        Err(e) => v.residue_note = Some(tf!("Scan failed: {}", e)),
                    }
                    cx.notify();
                });
            }
        }));
    }

    /// 勾选只对『已删除文件』有效；重新扫描后丢掉已经不存在的路径。
    fn prune_residue_checked(&mut self) {
        let keep: BTreeSet<String> = self.residue_deleted.iter().map(|f| f.path.clone()).collect();
        self.residue_checked.retain(|p| keep.contains(p));
    }

    fn render_residue(&mut self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let n_tracked = self.residue_tracked.len();
        let n_deleted = self.residue_deleted.len();
        let tracked_bytes: u64 = self.residue_tracked.iter().map(|f| f.bytes).sum();
        let deleted_bytes: u64 = self.residue_deleted.iter().map(|f| f.bytes).sum();
        let deleted_disk: u64 = self.residue_deleted.iter().map(|f| f.disk).sum();
        let view = self.residue_view;

        let subtab = |label: String, on: bool, id: &'static str| {
            div()
                .id(id)
                .px_2()
                .py_1()
                .rounded(px(5.))
                .border_1()
                .border_color(p.border)
                .text_xs()
                .cursor_pointer()
                .when(on, |d| d.bg(p.accent).text_color(p.accent_text))
                .when(!on, |d| {
                    d.text_color(p.text).hover(|s| s.bg(p.hover))
                })
                .child(label)
        };
        let existing_tab = subtab(
            tf!(
                "Existing files {} ({})",
                n_tracked,
                rf_gitops::human_bytes(tracked_bytes)
            ),
            view == ResidueView::Existing,
            "gp-res-existing",
        )
        .on_click(cx.listener(|this, _, _, cx| {
            this.residue_view = ResidueView::Existing;
            cx.notify();
        }));
        let deleted_tab = subtab(
            tf!(
                "Deleted files {} ({})",
                n_deleted,
                rf_gitops::human_bytes(deleted_bytes)
            ),
            view == ResidueView::Deleted,
            "gp-res-deleted",
        )
        .on_click(cx.listener(|this, _, _, cx| {
            this.residue_view = ResidueView::Deleted;
            cx.notify();
        }));

        let mut tools = h_flex()
            .gap_2()
            .items_center()
            .child(btn(p, t!("Rescan"), "gp-res-refresh", cx, |v, _, cx| {
                v.scan_residue(cx);
            }));
        if view == ResidueView::Deleted {
            tools = tools
                .child(btn(p, t!("Select all"), "gp-res-all", cx, |v, _, cx| {
                    v.residue_checked = v.residue_deleted.iter().map(|f| f.path.clone()).collect();
                    cx.notify();
                }))
                .child(btn(p, t!("Clear"), "gp-res-none", cx, |v, _, cx| {
                    v.residue_checked.clear();
                    cx.notify();
                }))
                .child(btn(
                    p,
                    t!("Delete selected (rewrite history)…"),
                    "gp-res-purge",
                    cx,
                    |v, window, cx| {
                        v.residue_purge_dialog(window, cx);
                    },
                ));
        }
        tools = tools.child(btn(p, t!("Size window"), "gp-res-size", cx, |v, _, cx| {
            crate::git_size_view::open(v.repo.clone(), cx);
        }));

        let hint = match view {
            ResidueView::Existing => tf!(
                "Files tracked in HEAD, largest first; {} in total. These stay in the repository; use the Size page or Git LFS to shrink them.",
                rf_gitops::human_bytes(tracked_bytes)
            ),
            ResidueView::Deleted => tf!(
                "Files that appeared in history but are gone from HEAD, by largest version; {} in total (about {} packed). Tick them to delete them for good and free history space.",
                rf_gitops::human_bytes(deleted_bytes),
                rf_gitops::human_bytes(deleted_disk)
            ),
        };

        let selected: Vec<&rf_gitops::size::ResidueFile> = self
            .residue_deleted
            .iter()
            .filter(|f| self.residue_checked.contains(&f.path))
            .collect();
        let sel_bytes: u64 = selected.iter().map(|f| f.bytes).sum();
        let sel_disk: u64 = selected.iter().map(|f| f.disk).sum();
        let selection_line = (view == ResidueView::Deleted).then(|| {
            tf!(
                "{} selected · largest versions {} · about {} packed · {} historical versions",
                selected.len(),
                rf_gitops::human_bytes(sel_bytes),
                rf_gitops::human_bytes(sel_disk),
                selected.iter().map(|f| f.versions).sum::<u64>()
            )
        });

        let n = match view {
            ResidueView::Existing => n_tracked,
            ResidueView::Deleted => n_deleted,
        };
        let list = uniform_list(
            "gp-residue-list",
            n,
            cx.processor(|this, range: std::ops::Range<usize>, window, cx| {
                this.render_residue_rows(range, window, cx)
            }),
        )
        .track_scroll(&self.residue_scroll)
        .scrollbar_width(px(10.))
        .flex_1()
        .min_h_0();

        let header = h_flex()
            .gap_2()
            .px_1()
            .text_xs()
            .text_color(p.text_secondary)
            .child(div().w(px(16.)).flex_shrink_0().child(t!("Pick")))
            .child(div().flex_1().min_w_0().child(t!("Path (largest first)")))
            .child(div().w(px(90.)).flex_shrink_0().child(t!("Size")))
            .child(div().w(px(170.)).flex_shrink_0().child(t!("Details")));

        let empty = (n == 0).then(|| {
            div()
                .p_2()
                .text_xs()
                .text_color(p.text_secondary)
                .child(match view {
                    ResidueView::Existing => t!("No files in HEAD (empty repository?)").to_string(),
                    ResidueView::Deleted => {
                        t!("No history leftovers: every file that ever appeared is still in HEAD.").to_string()
                    }
                })
        });

        v_flex()
            .gap_2()
            .size_full()
            .child(
                div()
                    .text_sm()
                    .text_color(p.text)
                    .child(t!("History leftovers (sorted by size)")),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .whitespace_normal()
                    .child(t!("\"Existing files\" are tracked in HEAD; \"Deleted files\" appeared in history and are gone from HEAD. Deleting leftovers rewrites all history (filter-repo / filter-branch) and changes every commit hash; you run the force push yourself.")),
            )
            .child(h_flex().gap_2().items_center().child(existing_tab).child(deleted_tab))
            .child(tools)
            .child(div().text_xs().text_color(p.text_secondary).whitespace_normal().child(hint))
            .children(selection_line.map(|line| {
                div()
                    .text_xs()
                    .text_color(p.text)
                    .child(line)
            }))
            .children(self.residue_note.clone().map(|note| {
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .whitespace_normal()
                    .child(note)
            }))
            .child(header)
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .child(list)
                    .children(empty),
            )
    }

    fn render_residue_rows(
        &mut self,
        range: std::ops::Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let p = Palette::for_window(window);
        let view = self.residue_view;
        let mut out = Vec::with_capacity(range.len());
        for ix in range {
            let (path, bytes, detail, checked) = match view {
                ResidueView::Existing => {
                    let Some(f) = self.residue_tracked.get(ix) else {
                        break;
                    };
                    (f.path.clone(), f.bytes, String::new(), false)
                }
                ResidueView::Deleted => {
                    let Some(f) = self.residue_deleted.get(ix) else {
                        break;
                    };
                    (
                        f.path.clone(),
                        f.bytes,
                        tf!(
                            "{} versions · {} on disk",
                            f.versions,
                            rf_gitops::human_bytes(f.disk)
                        ),
                        self.residue_checked.contains(&f.path),
                    )
                }
            };
            let id = format!("gp-res-row-{ix}");
            let click_path = path.clone();
            out.push(
                h_flex()
                    .id(id)
                    .h(px(26.))
                    .gap_2()
                    .items_center()
                    .px_1()
                    .rounded(px(4.))
                    .text_xs()
                    .text_color(p.text)
                    .when(checked, |d| d.bg(p.hover))
                    .child(
                        div()
                            .w(px(16.))
                            .flex_shrink_0()
                            .text_color(if checked { p.accent } else { p.text_secondary })
                            .child(match (view, checked) {
                                (ResidueView::Deleted, true) => "✔",
                                (ResidueView::Deleted, false) => "○",
                                (ResidueView::Existing, _) => "·",
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(path),
                    )
                    .child(
                        div()
                            .w(px(90.))
                            .flex_shrink_0()
                            .text_color(p.text_secondary)
                            .child(rf_gitops::human_bytes(bytes)),
                    )
                    .child(
                        div()
                            .w(px(170.))
                            .flex_shrink_0()
                            .text_color(p.text_secondary)
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(detail),
                    )
                    .when(view == ResidueView::Deleted, |d| {
                        d.cursor_pointer().on_click(cx.listener(
                            move |this, _, _, cx| {
                                if !this.residue_checked.remove(&click_path) {
                                    this.residue_checked.insert(click_path.clone());
                                }
                                cx.notify();
                            },
                        ))
                    })
                    .into_any_element(),
            );
        }
        out
    }

    /// 删除所选历史残留：先备份再重写全部历史（与『历史清理』页同一套命令）。
    fn residue_purge_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths: Vec<String> = self.residue_checked.iter().cloned().collect();
        if paths.is_empty() {
            self.residue_note = Some(t!("Tick the paths to delete in the \"Deleted files\" list first").into());
            cx.notify();
            return;
        }
        let (mut bytes, mut disk, mut versions) = (0u64, 0u64, 0u64);
        for path in &paths {
            if let Some(f) = self.residue_deleted.iter().find(|f| &f.path == path) {
                bytes += f.bytes;
                disk += f.disk;
                versions += f.versions;
            }
        }
        let mut preview = paths.iter().take(40).cloned().collect::<Vec<_>>().join("\n");
        if paths.len() > 40 {
            preview.push_str(&format!("\n…（共 {} 个）", paths.len()));
        }
        let backup = std::env::temp_dir().join(format!(
            "rf-purge-backup-{}.bundle",
            std::process::id()
        ));
        let git = Git::new();
        let plan = ops::plan_purge_paths(&git, &paths, &backup);
        let commands = plan.commands_text();
        let guide = ops::purge_push_guide().join("\n");
        let this = cx.entity().downgrade();
        let go = Button::new(
            t!("I understand the risk, run it (type DELETE)"),
            Kind::Danger,
            move |value, window, cx| {
                if value.unwrap_or_default().trim() != "DELETE" {
                    return Err(t!("Type DELETE in capitals to continue").into());
                }
                let plan = plan.clone();
                let _ = window;
                let _ = this.update(cx, |v, cx| v.execute_plan(plan, cx));
                Ok(())
            },
        );
        prompt::show(
            t!("Delete history leftovers (rewrites every commit hash)"),
            Some(tf!(
                "{} paths will be deleted (largest versions {}, about {} packed, {} historical versions):\n{}\n\nCommands:\n{}\n\nEvery colleague's old clone must be fetched again.\nRun the force push yourself (this tool does not):\n{}\n\nType DELETE above to confirm.",
                paths.len(),
                rf_gitops::human_bytes(bytes),
                rf_gitops::human_bytes(disk),
                versions,
                preview,
                commands,
                guide
            )),
            Some((String::new(), "DELETE".into())),
            vec![go, Button::cancel()],
            window,
            cx,
        );
    }

    fn rule_set(&self, kind: RuleKind) -> BTreeSet<String> {
        match kind {
            RuleKind::Ignore => self.rule_ignore.clone(),
            RuleKind::Hook => self.rule_hook.clone(),
        }
    }

    fn set_rule_set(&mut self, kind: RuleKind, set: BTreeSet<String>) {
        match kind {
            RuleKind::Ignore => self.rule_ignore = set,
            RuleKind::Hook => self.rule_hook = set,
        }
    }

    fn rule_file_path(&self, kind: RuleKind) -> PathBuf {
        match kind {
            RuleKind::Ignore => self.repo.join(".gitignore"),
            RuleKind::Hook => ops::precommit_path(&Git::new(), &self.repo),
        }
    }

    /// 计算写回后的文件内容（不落盘）。`None` 表示缺少钩子模板。
    fn rule_after(
        &self,
        kind: RuleKind,
        set: &BTreeSet<String>,
    ) -> Option<(PathBuf, String, String)> {
        let path = self.rule_file_path(kind);
        let mut text = std::fs::read_to_string(&path).unwrap_or_default();
        if kind == RuleKind::Hook && !path.exists() {
            let tpl = std::fs::read_to_string(self.repo.join("myhooks/pre-commit")).unwrap_or_default();
            if tpl.is_empty() {
                return None;
            }
            text = tpl;
        }
        let new_text = match kind {
            RuleKind::Ignore => rules::write_gitignore(&text, set, &self.rule_ignore_dirs),
            RuleKind::Hook => rules::write_precommit_types(&text, set),
        };
        Some((path, text, new_text))
    }

    fn alias_set(&self, alias: &str) -> BTreeSet<String> {
        self.rule_alias_sets
            .iter()
            .find(|(n, _)| n == alias)
            .map(|(_, s)| s.clone())
            .unwrap_or_default()
    }

    fn set_alias_set_local(&mut self, alias: &str, set: BTreeSet<String>) {
        if let Some((_, s)) = self.rule_alias_sets.iter_mut().find(|(n, _)| n == alias) {
            *s = set;
        }
    }

    /// 把某个别名类型集写回 `~/.gitconfig`（`.rf-bak` 由 `apply_rule_write` 处理）。
    fn write_alias_set(&mut self, alias: &str, types: &BTreeSet<String>, cx: &mut Context<Self>) {
        let path = ops::gitconfig_path();
        let old = std::fs::read_to_string(&path).unwrap_or_default();
        let new = rules::write_alias_types(&old, alias, types);
        self.apply_rule_write(path, &old, &new, cx);
    }

    /// 落盘：改前备份 `<文件>.rf-bak`，写入后把差异写进提示并重新审计。
    fn apply_rule_write(
        &mut self,
        path: PathBuf,
        old: &str,
        new: &str,
        cx: &mut Context<Self>,
    ) {
        if old == new {
            self.rule_note = Some(t!("Nothing changed, not written").into());
            cx.notify();
            return;
        }
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let backup = PathBuf::from(format!("{}.rf-bak", path.display()));
        if path.exists() {
            let _ = std::fs::copy(&path, &backup);
        }
        match std::fs::write(&path, new) {
            Ok(()) => {
                self.rule_note = Some(tf!(
                    "Written to {}\n{}\n(backup of the old text: {})",
                    path.display(),
                    diff_summary(old, new),
                    backup.display()
                ));
                self.loaded = false;
                self.reload(cx);
            }
            Err(e) => {
                self.rule_note = Some(tf!("Cannot write {}: {}", path.display(), e));
                cx.notify();
            }
        }
    }

    /// 把当前类型集写回对应文件。
    fn write_rule(&mut self, kind: RuleKind, cx: &mut Context<Self>) {
        let set = self.rule_set(kind);
        match self.rule_after(kind, &set) {
            Some((path, old, new)) => self.apply_rule_write(path, &old, &new, cx),
            None => {
                self.rule_note = Some(tf!(
                    "{} does not exist and the repository has no myhooks/pre-commit template: copy the template there first",
                    self.rule_file_path(kind).display()
                ));
                cx.notify();
            }
        }
    }

    /// 一次生成 5 套平台别名（addxilinx / addgaoyun / addjingwei / addother / adddoc）。
    fn generate_all_aliases(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = ops::gitconfig_path();
        let old = std::fs::read_to_string(&path).unwrap_or_default();
        let mut new = old.clone();
        let mut names = Vec::new();
        for p in rules::PRESETS.iter().skip(1) {
            let types: BTreeSet<String> = p.types.iter().map(|s| s.to_string()).collect();
            new = rules::write_alias_types(&new, p.alias, &types);
            names.push(p.alias);
        }
        let diff = diff_summary(&old, &new);
        let this = cx.entity().downgrade();
        let path_for_msg = path.clone();
        let go = Button::new(t!("Write ~/.gitconfig"), Kind::Primary, move |_, _, cx| {
            let (path, old, new) = (path.clone(), old.clone(), new.clone());
            let _ = this.update(cx, |v, cx| v.apply_rule_write(path, &old, &new, cx));
            Ok(())
        });
        prompt::show(
            t!("Generate 5 platform alias sets (preview before writing)"),
            Some(tf!(
                "File: {}\nWill be written: {}\n\nDiff preview:\n{}\n\nOnly these alias lines are replaced or added; everything else stays. A .rf-bak backup is written first.",
                path_for_msg.display(),
                names.join(" / "),
                diff
            )),
            None,
            vec![go, Button::cancel()],
            window,
            cx,
        );
    }

    fn add_type_dialog(&mut self, kind: RuleKind, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        let file = self.rule_file_path(kind).display().to_string();
        let go = Button::new(t!("Add and write"), Kind::Primary, move |value, _, cx| {
            let types = parse_exts(&value.unwrap_or_default())?;
            let _ = this.update(cx, |v, cx| {
                let mut set = v.rule_set(kind);
                for t in types {
                    set.insert(t);
                }
                v.set_rule_set(kind, set);
                v.write_rule(kind, cx);
            });
            Ok(())
        });
        prompt::show(
            tf!("Add type · {}", kind.title()),
            Some(tf!(
                "File to write: {}\n\nEnter the extensions to allow (no dot; commas or spaces, several at once). They are written back as soon as you save, with a .rf-bak backup of the old text.",
                file
            )),
            Some((String::new(), t!("e.g. v,xdc,bit").into())),
            vec![go, Button::cancel()],
            window,
            cx,
        );
    }

    fn add_ignored_dir_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        let go = Button::new(t!("Add and write"), Kind::Primary, move |value, _, cx| {
            let name = normalize_dir_name(&value.unwrap_or_default())?;
            let r = this.update(cx, |v, cx| -> Result<(), String> {
                if v.rule_ignore_dirs.contains(&name) {
                    return Err(tf!("This folder name is already in the list: {}", name));
                }
                v.rule_ignore_dirs.insert(name);
                v.write_rule(RuleKind::Ignore, cx);
                Ok(())
            });
            match r {
                Ok(Err(e)) => Err(e.into()),
                _ => Ok(()),
            }
        });
        prompt::show(
            t!("Add ignored folder"),
            Some(t!("Enter the folder name to ignore (no dot or stars; every folder whose name contains .<name> is ignored recursively). Written back to .gitignore as **/*.<name>*/ immediately.").to_string()),
            Some((String::new(), t!("e.g. cache, Xil, runs").into())),
            vec![go, Button::cancel()],
            window,
            cx,
        );
    }

    fn add_alias_type_dialog(&mut self, alias: &str, window: &mut Window, cx: &mut Context<Self>) {
        let alias = alias.to_string();
        let path = ops::gitconfig_path();
        let this = cx.entity().downgrade();
        let alias2 = alias.clone();
        let go = Button::new(t!("Add and write"), Kind::Primary, move |value, _, cx| {
            let types = parse_exts(&value.unwrap_or_default())?;
            let _ = this.update(cx, |v, cx| {
                let mut set = v.alias_set(&alias2);
                for ty in types {
                    set.insert(ty);
                }
                v.set_alias_set_local(&alias2, set.clone());
                v.write_alias_set(&alias2, &set, cx);
            });
            Ok(())
        });
        prompt::show(
            tf!("Add type · {}", alias),
            Some(tf!(
                "File to write: {}\n\nEnter the extensions to allow (no dot; commas or spaces, several at once). They are written back to the alias \"{}\" in ~/.gitconfig as soon as you save, with a .rf-bak backup of the old text.",
                path.display(),
                alias
            )),
            Some((String::new(), t!("e.g. v,xdc,bit").into())),
            vec![go, Button::cancel()],
            window,
            cx,
        );
    }

    fn new_alias_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = ops::gitconfig_path();
        let this = cx.entity().downgrade();
        let go = Button::new(t!("Create and write"), Kind::Primary, move |value, _, cx| {
            let raw = value.unwrap_or_default();
            let (name, rest) = parse_alias_input(&raw)?;
            let exts = parse_exts(rest)?;
            let r = this.update(cx, |v, cx| -> Result<(), String> {
                let path = ops::gitconfig_path();
                let old = std::fs::read_to_string(&path).unwrap_or_default();
                if rules::alias_exists(&old, &name) {
                    return Err(tf!("Alias {} already exists; add types to it in the list below", name));
                }
                let set: BTreeSet<String> = exts.into_iter().collect();
                let new = rules::write_alias_types(&old, &name, &set);
                v.rule_alias_sets.push((name.clone(), set));
                v.apply_rule_write(path, &old, &new, cx);
                Ok(())
            });
            match r {
                Ok(Err(e)) => Err(e.into()),
                _ => Ok(()),
            }
        });
        prompt::show(
            t!("New alias type set"),
            Some(tf!(
                "File to write: {}\n\nOne line: <alias name> <extensions>, e.g. addmyplat v,sv,xdc (or addmyplat=v,sv,xdc). It is written to the [alias] section of ~/.gitconfig as a single-line find/add alias; the old file is kept as .rf-bak.",
                path.display()
            )),
            Some((String::new(), t!("e.g. addmyplat v,sv,xdc").into())),
            vec![go, Button::cancel()],
            window,
            cx,
        );
    }

    fn ignore_dirs_block(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let mut chips = h_flex().gap_1().flex_wrap();
        for (ix, d) in self.rule_ignore_dirs.iter().enumerate() {
            let d2 = d.clone();
            chips = chips.child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .px_2()
                    .py_0p5()
                    .rounded(px(4.))
                    .border_1()
                    .border_color(p.border)
                    .child(div().text_xs().text_color(p.text).child(format!("**/*.{d}*/")))
                    .child(
                        div()
                            .id(("gp-rule-dir", ix))
                            .text_xs()
                            .text_color(p.text_secondary)
                            .cursor_pointer()
                            .child("×")
                            .on_click(cx.listener(move |v, _, _, cx| {
                                v.rule_ignore_dirs.remove(&d2);
                                v.write_rule(RuleKind::Ignore, cx);
                            })),
                    ),
            );
        }
        let chips = if self.rule_ignore_dirs.is_empty() {
            chips.child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .child(t!("No ignored folders yet")),
            )
        } else {
            chips
        };
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.text_secondary)
                            .whitespace_normal()
                            .child(t!("Folders ignored recursively (any folder whose name contains .<name>)")),
                    )
                    .child(
                        div()
                            .id("gp-rule-dir-add")
                            .ml_auto()
                            .px_2()
                            .py_0p5()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(p.border)
                            .text_xs()
                            .text_color(p.accent)
                            .cursor_pointer()
                            .child(t!("+ Add ignored folder"))
                            .on_click(cx.listener(|v, _, window, cx| {
                                v.add_ignored_dir_dialog(window, cx);
                            })),
                    ),
            )
            .child(chips)
            .into_any_element()
    }

    fn alias_block(
        &self,
        p: &Palette,
        alias: &str,
        types: &BTreeSet<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let alias_id = alias.to_string();
        let mut chips = h_flex().gap_1().flex_wrap();
        for (ix, t) in types.iter().enumerate() {
            let t2 = t.clone();
            let alias2 = alias_id.clone();
            chips = chips.child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .px_2()
                    .py_0p5()
                    .rounded(px(4.))
                    .border_1()
                    .border_color(p.border)
                    .child(div().text_xs().text_color(p.text).child(t.clone()))
                    .child(
                        div()
                            .id((SharedString::from(format!("gp-alias-x-{alias_id}")), ix))
                            .text_xs()
                            .text_color(p.text_secondary)
                            .cursor_pointer()
                            .child("×")
                            .on_click(cx.listener(move |v, _, _, cx| {
                                let mut set = v.alias_set(&alias2);
                                if set.len() <= 1 {
                                    v.rule_note = Some(t!("A type set must keep at least one type; add another type first").into());
                                    cx.notify();
                                    return;
                                }
                                set.remove(&t2);
                                v.set_alias_set_local(&alias2, set.clone());
                                v.write_alias_set(&alias2, &set, cx);
                            })),
                    ),
            );
        }
        if types.is_empty() {
            chips = chips.child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .child(t!("(no types yet; click \"Add type\" on the right)")),
            );
        }
        let alias_for_add = alias_id.clone();
        v_flex()
            .gap_1()
            .p_2()
            .rounded(px(6.))
            .border_1()
            .border_color(p.border)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().text_sm().text_color(p.text).child(alias_id.clone()))
                    .child(
                        div()
                            .id((SharedString::from(format!("gp-alias-add-{alias_id}")), 0usize))
                            .ml_auto()
                            .px_2()
                            .py_0p5()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(p.border)
                            .text_xs()
                            .text_color(p.accent)
                            .cursor_pointer()
                            .child(t!("+ Add type"))
                            .on_click(cx.listener(move |v, _, window, cx| {
                                v.add_alias_type_dialog(&alias_for_add, window, cx);
                            })),
                    )
                    .child(
                        div()
                            .id((SharedString::from(format!("gp-alias-open-{alias_id}")), 1usize))
                            .text_xs()
                            .text_color(p.text_secondary)
                            .cursor_pointer()
                            .child(t!("Open in Notepad"))
                            .on_click(cx.listener(move |v, _, _, cx| {
                                let path = ops::gitconfig_path();
                                if !path.exists() {
                                    if let Some(parent) = path.parent() {
                                        let _ = rf_win::shell::open(parent);
                                    }
                                    v.rule_note = Some(tf!(
                                        "{} does not exist; opened its folder",
                                        path.display()
                                    ));
                                } else if rf_win::shell::run_program(
                                    Path::new("notepad.exe"),
                                    &format!("\"{}\"", path.display()),
                                    None,
                                )
                                .is_err()
                                {
                                    let _ = rf_win::shell::open(&path);
                                }
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .child(tf!("{} types · {}", types.len(), ops::gitconfig_path().display())),
            )
            .child(chips)
            .into_any_element()
    }

    fn rule_block(
        &self,
        p: &Palette,
        kind: RuleKind,
        types: &BTreeSet<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let path = self.rule_file_path(kind);
        let path_text = path.display().to_string();

        let mut chips = h_flex().gap_1().flex_wrap();
        for (ix, t) in types.iter().enumerate() {
            let t2 = t.clone();
            chips = chips.child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .px_2()
                    .py_0p5()
                    .rounded(px(4.))
                    .border_1()
                    .border_color(p.border)
                    .child(div().text_xs().text_color(p.text).child(t.clone()))
                    .child(
                        div()
                            .id((kind.id(), ix))
                            .text_xs()
                            .text_color(p.text_secondary)
                            .cursor_pointer()
                            .child("×")
                            .on_click(cx.listener(move |v, _, _, cx| {
                                let mut set = v.rule_set(kind);
                                set.remove(&t2);
                                v.set_rule_set(kind, set);
                                v.write_rule(kind, cx);
                            })),
                    ),
            );
        }
        if types.is_empty() {
            chips = chips.child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .child(t!("(no types yet; click \"Add type\" on the right)")),
            );
        }

        v_flex()
            .gap_1()
            .p_2()
            .rounded(px(6.))
            .border_1()
            .border_color(p.border)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().text_sm().text_color(p.text).child(kind.title()))
                    .child(div().text_xs().text_color(p.text_secondary).child(kind.desc()))
                    .child(
                        div()
                            .id(("gp-rule-add", kind as usize))
                            .ml_auto()
                            .px_2()
                            .py_0p5()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(p.border)
                            .text_xs()
                            .text_color(p.accent)
                            .cursor_pointer()
                            .child(t!("+ Add type"))
                            .on_click(cx.listener(move |v, _, window, cx| {
                                v.add_type_dialog(kind, window, cx);
                            })),
                    )
                    .child(
                        div()
                            .id(("gp-rule-open", kind as usize))
                            .text_xs()
                            .text_color(p.text_secondary)
                            .cursor_pointer()
                            .child(t!("Open in Notepad"))
                            .on_click(cx.listener(move |v, _, _, cx| {
                                let path = v.rule_file_path(kind);
                                if !path.exists() {
                                    if let Some(parent) = path.parent() {
                                        let _ = rf_win::shell::open(parent);
                                    }
                                    v.rule_note = Some(tf!(
                                        "{} does not exist; opened its folder",
                                        path.display()
                                    ));
                                } else if rf_win::shell::run_program(
                                    Path::new("notepad.exe"),
                                    &format!("\"{}\"", path.display()),
                                    None,
                                )
                                .is_err()
                                {
                                    let _ = rf_win::shell::open(&path);
                                }
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .child(tf!("{} types · {}", types.len(), path_text)),
            )
            .child(chips)
            .when(kind == RuleKind::Ignore, |d| d.child(self.ignore_dirs_block(p, cx)))
            .into_any_element()
    }

    fn render_rules(&mut self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let summary = self
            .audit
            .as_ref()
            .map(|a| a.summary())
            .unwrap_or_else(|| t!("Rules not read yet").to_string());
        let consistent = self.audit.as_ref().is_some_and(|a| a.is_consistent());
        let summary_color = if consistent { hsla(0.33, 0.6, 0.42, 1.) } else { p.accent };

        let blocks = vec![
            self.rule_block(p, RuleKind::Ignore, &self.rule_ignore, cx),
            self.rule_block(p, RuleKind::Hook, &self.rule_hook, cx),
        ];
        let mut alias_blocks: Vec<AnyElement> = Vec::new();
        for (alias, types) in &self.rule_alias_sets {
            alias_blocks.push(self.alias_block(p, alias, types, cx));
        }
        if alias_blocks.is_empty() {
            alias_blocks.push(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .child(t!("No alias type sets in ~/.gitconfig yet: click \"New type set…\" to create one."))
                    .into_any_element(),
            );
        }

        let mut view = v_flex()
            .gap_2()
            .size_full()
            .child(div().text_sm().text_color(summary_color).child(summary))
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .whitespace_normal()
                    .child(t!("The three are layers of defence, not a choice: .gitignore makes files invisible; addv adds them quickly; pre-commit refuses a wrong extension even if it was added. Any one alone leaks; all three must use the same type set.")),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .whitespace_normal()
                    .child(t!("Add or remove types in each block below: the file is written back immediately and a .rf-bak backup of the old text is kept. When pre-commit is not installed, the repository's myhooks/pre-commit is used as the template; a missing ~/.gitconfig gets a new [alias] section.")),
            );
        if let Some(note) = &self.rule_note {
            view = view.child(div().text_xs().text_color(p.accent).whitespace_normal().child(note.clone()));
        }
        view.child(
            h_flex()
                .gap_2()
                .items_center()
                .flex_wrap()
                .child(div().text_sm().text_color(p.text).child(t!("Alias type sets in ~/.gitconfig")))
                .child(btn(p, t!("+ New type set…"), "gp-rule-new-alias", cx, |v, window, cx| {
                    v.new_alias_dialog(window, cx);
                }))
                .child(btn(p, t!("Generate all 5 platform alias sets…"), "gp-rule-aliases", cx, |v, window, cx| {
                    v.generate_all_aliases(window, cx);
                }))
                .child(
                    div()
                        .text_xs()
                        .text_color(p.text_secondary)
                        .child(t!("Write addxilinx / addgaoyun / addjingwei / addother / adddoc from the preset type sets (preview the diff first)")),
                ),
        )
        .child(
            div()
                .text_xs()
                .text_color(p.text_secondary)
                .whitespace_normal()
                .child(t!("Each type set is one git alias in ~/.gitconfig (addv, addxilinx, addgaoyun, …). The commit dialog lists exactly these alias names; add or remove types here and the alias line is rewritten (a .rf-bak backup is kept).")),
        )
        .child(
            v_flex()
                .id("gp-rules")
                .flex_1()
                .min_h_0()
                .gap_2()
                .overflow_y_scroll()
                .scrollbar_width(px(10.))
                .children(blocks)
                .children(alias_blocks),
        )
    }

    fn render_backup(&mut self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let dirs = if self.backup_dirs.is_empty() {
            t!("(not selected)").to_string()
        } else {
            self.backup_dirs
                .iter()
                .map(|d| d.display().to_string())
                .collect::<Vec<_>>()
                .join("；")
        };
        let archives = if self.backup_archives.is_empty() {
            t!("(not selected)").to_string()
        } else {
            self.backup_archives
                .iter()
                .map(|a| a.display().to_string())
                .collect::<Vec<_>>()
                .join("；")
        };
        let temp_bytes: u64 = self.backup_extracted.iter().map(|a| a.bytes).sum();
        let extracted = self.backup_extracted.clone();
        let temp = self.backup_temp.clone();
        let custom_filter = self.backup_filter_custom;
        let card = self.backup_precheck.as_ref().map(|pc| {
            let mut lines = Vec::new();
            lines.push(tf!(
                "1. Files to upload: {} / {} ({} bytes)",
                pc.files,
                rf_gitops::human_bytes(pc.bytes),
                pc.bytes
            ));
            lines.push(tf!(
                "2. Allowlist filter: {} to upload, {} ignored",
                pc.upload, pc.ignored
            ));
            lines.push(tf!(
                "   Only these {} files ({} bytes) are copied into the repository under {}/",
                pc.upload,
                rf_gitops::human_bytes(pc.upload_bytes),
                pc.target
            ));
            if custom_filter {
                lines.push(t!("Filter mode: temporary rules (the repository .gitignore is not changed)").to_string());
            }
            for (why, n) in &pc.ignored_top {
                lines.push(tf!("   · {} → {} files", why, n));
            }
            if extracted.is_empty() {
                lines.push(t!("3. Archives: none selected (zip / 7z / rar / tar / tar.gz)").to_string());
            } else {
                lines.push(t!("3. Extracted archives:").to_string());
                for a in &extracted {
                    lines.push(tf!(
                        "   · {} {} → {} extracted ({} files, {} ms)",
                        a.name,
                        rf_gitops::human_bytes(a.original),
                        rf_gitops::human_bytes(a.bytes),
                        a.files,
                        a.elapsed_ms
                    ));
                }
            }
            lines.push(if pc.big.is_empty() {
                t!("4. Large files: none over 50 MB").to_string()
            } else {
                tf!(
                    "4. Large files: {} over 50 MB; use Git LFS or keep them out",
                    pc.big.len()
                )
            });
            for (path, size) in pc.big.iter().take(10) {
                lines.push(format!("   · {path}  {}", rf_gitops::human_bytes(*size)));
            }
            lines.push(tf!(
                "5. Estimated new history: {} ~ {} (from this repository's measured compression ratio; an estimate)",
                rf_gitops::human_bytes(pc.estimate.0),
                rf_gitops::human_bytes(pc.estimate.1)
            ));
            lines.push(tf!(
                "6. Target {} · branch {} · tag {} · commands:",
                pc.target, pc.branch, pc.tag
            ));
            lines.push(tf!(
                "   · Sources are copied to {}/ first (nothing runs if the copy fails)",
                pc.target
            ));
            for c in &pc.commands {
                lines.push(format!("   $ {c}"));
            }
            lines.push(match &temp {
                Some(t) => tf!(
                    "7. Temporary folder: {} ({} extracted) — deleted when the run ends or the next precheck starts; the log stays",
                    t.display(),
                    rf_gitops::human_bytes(temp_bytes)
                ),
                None => t!("7. Temporary folder: not created (not needed without archives)").to_string(),
            });
            if !pc.strong.is_empty() {
                lines.push(tf!("⚠ Strong confirmation: {}", pc.strong.join("；")));
            }
            lines.join("\n")
        });

        let tools = h_flex()
            .gap_2()
            .items_center()
            .child(btn(p, t!("Choose source folders…"), "gp-bk-pick", cx, |v, _, cx| {
                v.pick_backup_dir(cx);
            }))
            .child(btn(p, t!("Choose archives…"), "gp-bk-archive", cx, |v, _, cx| {
                v.pick_backup_archive(cx);
            }))
            .child(btn(p, t!("Precheck"), "gp-bk-precheck", cx, |v, window, cx| {
                v.run_backup_precheck(window, cx);
            }))
            .child(btn(p, t!("Run backup"), "gp-bk-run", cx, |v, window, cx| {
                v.run_backup(window, cx);
            }));

        let tools2 = h_flex()
            .gap_2()
            .items_center()
            .child(btn(p, t!("Undo the last local commit (keep it staged)"), "gp-undo-commit", cx, |v, window, cx| {
                let plan = ops::plan_reset_soft();
                v.run(plan, window, cx);
            }))
            .child(btn(p, t!("Export backup log…"), "gp-bk-log-export", cx, |v, _, cx| {
                v.export_backup_log(cx);
            }))
            .child(btn(p, t!("Open log folder"), "gp-bk-log-open", cx, |_, _, _| {
                if let Some(dir) = backup_log_path().parent() {
                    let _ = std::fs::create_dir_all(dir);
                    let _ = rf_win::shell::open(dir);
                }
            }));

        let tools3 = h_flex()
            .gap_2()
            .items_center()
            .child(btn(p, t!("View recent log"), "gp-bk-log-view", cx, |v, _, cx| {
                v.view_backup_log(false, cx);
            }))
            .child(btn(p, t!("Failures only"), "gp-bk-log-fail", cx, |v, _, cx| {
                v.view_backup_log(true, cx);
            }))
            .child(btn(p, t!("Clean the temporary folder now"), "gp-bk-clean", cx, |v, _, cx| {
                v.cleanup_temp(cx);
            }))
            .child(btn(p, t!("Thresholds…"), "gp-bk-limits", cx, |v, window, cx| {
                v.limits_dialog(window, cx);
            }))
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .child(tf!(
                        "Current thresholds: single file >{} MB · files >{} · total >{} MB",
                        self.backup_limits.big_file / (1024 * 1024),
                        self.backup_limits.strong_files,
                        self.backup_limits.strong_bytes / (1024 * 1024)
                    )),
            );

        let filter_status = if custom_filter {
            t!("Temporary rules — only for this backup; .gitignore is not changed")
        } else {
            t!("Following the repository .gitignore")
        };
        let mut type_chips = h_flex().gap_1().flex_wrap();
        for (ix, ty) in self.backup_filter_types.iter().enumerate() {
            let ty2 = ty.clone();
            type_chips = type_chips.child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .px_2()
                    .py_0p5()
                    .rounded(px(4.))
                    .border_1()
                    .border_color(p.border)
                    .child(div().text_xs().text_color(p.text).child(ty.clone()))
                    .child(
                        div()
                            .id(("gp-bk-type-x", ix))
                            .text_xs()
                            .text_color(p.text_secondary)
                            .cursor_pointer()
                            .child("×")
                            .on_click(cx.listener(move |v, _, _, cx| {
                                v.backup_filter_types.remove(&ty2);
                                v.backup_filter_custom = true;
                                v.backup_precheck = None;
                                v.backup_note =
                                    Some(t!("Filter changed: precheck again before running the backup").into());
                                cx.notify();
                            })),
                    ),
            );
        }
        if self.backup_filter_types.is_empty() {
            type_chips = type_chips.child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .child(t!("No types yet — nothing can be uploaded")),
            );
        }
        let mut dir_chips = h_flex().gap_1().flex_wrap();
        for (ix, d) in self.backup_filter_dirs.iter().enumerate() {
            let d2 = d.clone();
            dir_chips = dir_chips.child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .px_2()
                    .py_0p5()
                    .rounded(px(4.))
                    .border_1()
                    .border_color(p.border)
                    .child(div().text_xs().text_color(p.text).child(format!("**/*.{d}*/")))
                    .child(
                        div()
                            .id(("gp-bk-dir-x", ix))
                            .text_xs()
                            .text_color(p.text_secondary)
                            .cursor_pointer()
                            .child("×")
                            .on_click(cx.listener(move |v, _, _, cx| {
                                v.backup_filter_dirs.remove(&d2);
                                v.backup_filter_custom = true;
                                v.backup_precheck = None;
                                v.backup_note =
                                    Some(t!("Filter changed: precheck again before running the backup").into());
                                cx.notify();
                            })),
                    ),
            );
        }
        if self.backup_filter_dirs.is_empty() {
            dir_chips = dir_chips.child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .child(t!("No ignored folders")),
            );
        }
        let filter_block = v_flex()
            .gap_1()
            .p_2()
            .rounded(px(6.))
            .border_1()
            .border_color(p.border)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .child(div().text_sm().text_color(p.text).child(t!("Allowlist filter (this backup only)")))
                    .child(div().text_xs().text_color(p.text_secondary).child(filter_status))
                    .child(
                        div()
                            .id("gp-bk-filter-reset")
                            .ml_auto()
                            .px_2()
                            .py_0p5()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(p.border)
                            .text_xs()
                            .text_color(p.accent)
                            .cursor_pointer()
                            .child(t!("Reset to repository .gitignore"))
                            .on_click(cx.listener(|v, _, _, cx| {
                                let wl = rules::parse_gitignore(&v.gitignore);
                                v.backup_filter_types = wl.types;
                                v.backup_filter_dirs = wl.ignored_dirs;
                                v.backup_filter_custom = false;
                                v.backup_precheck = None;
                                v.backup_note =
                                    Some(t!("Filter reset to the repository .gitignore").into());
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .whitespace_normal()
                    .child(t!("Temporary rules only affect the precheck counts and which files are copied; the actual add/commit is still subject to the repository .gitignore and pre-commit hook.")),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.text_secondary)
                            .child(tf!("Allowed types ({}):", self.backup_filter_types.len())),
                    )
                    .child(type_chips)
                    .child(btn(p, t!("+ Type"), "gp-bk-type-add", cx, |v, window, cx| {
                        v.add_backup_filter_type_dialog(window, cx);
                    })),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.text_secondary)
                            .child(t!("Folders ignored in this backup (any folder name containing .<name>):")),
                    )
                    .child(dir_chips)
                    .child(btn(p, t!("+ Ignored folder"), "gp-bk-dir-add", cx, |v, window, cx| {
                        v.add_backup_filter_dir_dialog(window, cx);
                    })),
            );

        let mut view = v_flex()
            .gap_2()
            .size_full()
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .child(tf!("Source folders: {}", dirs)),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .whitespace_normal()
                    .child(tf!(
                        "Archives: {} (zip / 7z / rar / tar / tar.gz; extracted to a temporary folder at precheck)",
                        archives
                    )),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.text_secondary)
                            .child(tf!(
                                "Target folder: {} · commit message \"backup: <project> <date>\" · tag \"bak-YYYYMMDD-HHmm-<project>\"",
                                if self.backup_target.is_empty() {
                                    t!("(not set)").to_string()
                                } else {
                                    self.backup_target.clone()
                                }
                            )),
                    )
                    .child(btn(p, t!("Change target folder…"), "gp-bk-target", cx, |v, window, cx| {
                        v.change_backup_target_dialog(window, cx);
                    })),
            )
            .child(filter_block)
            .child(tools)
            .child(tools2)
            .child(tools3);
        if let Some(note) = &self.backup_note {
            view = view.child(div().text_xs().text_color(p.accent).whitespace_normal().child(note.clone()));
        }
        let body = match card {
            Some(text) => div()
                .id("gp-bk-card")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .scrollbar_width(px(10.))
                .p_2()
                .rounded(px(6.))
                .border_1()
                .border_color(p.border)
                .text_xs()
                .text_color(p.text)
                .whitespace_normal()
                .child(text),
            None => div()
                .id("gp-bk-empty")
                .flex_1()
                .min_h_0()
                .text_xs()
                .text_color(p.text_secondary)
                .whitespace_normal()
                .child(t!("The precheck shows a fixed 7-item card (file count and bytes, allowlist filter with the top 10 ignore reasons, extracted archives, large files, estimated history, target/branch/tag/commands, temporary folder). It does not change the repository. A strong confirmation asks you to type UPLOAD.")),
        };
        view.child(body)
    }

    fn render_cleanup(&mut self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let sim_text = self.purge_sim.as_ref().map(|s| {
            tf!(
                "Path: {}\nCommits touched: {}\nUnique blobs: {}\nUncompressed content: {} ({} bytes)\nOn disk after packing: {} (what can be reclaimed)",
                if s.path.is_empty() { t!("(the whole repository)") } else { &s.path },
                s.commits,
                s.blobs,
                rf_gitops::human_bytes(s.bytes),
                s.bytes,
                rf_gitops::human_bytes(s.packed),
            )
        });

        v_flex()
            .gap_2()
            .size_full()
            .child(
                div()
                    .text_sm()
                    .text_color(p.text)
                    .child(t!("Delete commits by their history footprint")),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .whitespace_normal()
                    .child(t!("Git has no command that deletes one folder's history; all history is rewritten (filter-repo / filter-branch), so every commit hash changes. This page simulates first (no change), then runs: full bundle backup → rewrite → reflog expire → gc. The force push is only given as commands.")),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(btn(p, t!("Choose a path…"), "gp-purge-pick", cx, |v, _, cx| {
                        v.pick_purge_path(cx);
                    }))
                    .child(btn(p, t!("Simulate (no change)"), "gp-purge-sim", cx, |v, window, cx| {
                        v.simulate_purge(window, cx);
                    }))
                    .child(btn(p, t!("Run cleanup…"), "gp-purge-run", cx, |v, window, cx| {
                        v.purge_dialog(window, cx);
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(p.text)
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(if self.purge_path.is_empty() {
                                t!("(no path chosen)").to_string()
                            } else {
                                self.purge_path.clone()
                            }),
                    ),
            )
            .child(
                div()
                    .id("gp-purge-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .scrollbar_width(px(10.))
                    .text_xs()
                    .text_color(p.text)
                    .whitespace_normal()
                    .child(sim_text.unwrap_or_else(|| {
                        self.purge_note.clone().unwrap_or_else(|| {
                            t!("Choose a path, then click \"Simulate\": it shows the commits touched, the unique blobs and the bytes that can be reclaimed.").to_string()
                        })
                    })),
            )
    }

    // ---- 冲突视图（逐块 ours / theirs / both）----

    fn render_conflict(&mut self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let files = self.conflict_files.clone();
        let sel = self.conflict_sel;

        let mut head = h_flex()
            .gap_2()
            .items_center()
            .child(
                div()
                    .text_sm()
                    .text_color(hsla(0., 0.8, 0.5, 1.))
                    .child(tf!("Conflicts: {} files", files.len())),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .child(t!("Pick ours / theirs / both per block; saving stages the file; commit once every conflict is resolved.")),
            );
        for (i, f) in files.iter().enumerate().take(8) {
            let on = i == sel;
            head = head.child(
                div()
                    .id(("gp-cf-file", i))
                    .px_2()
                    .py_0p5()
                    .rounded(px(4.))
                    .text_xs()
                    .cursor_pointer()
                    .border_1()
                    .border_color(p.border)
                    .when(on, |d| d.bg(p.accent).text_color(p.accent_text))
                    .when(!on, |d| {
                        d.text_color(p.text_secondary).hover(|s| s.bg(p.hover))
                    })
                    .child(f.clone())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.conflict_sel = i;
                        this.refresh_conflicts();
                        cx.notify();
                    })),
            );
        }

        let mut body = v_flex().gap_1().px_1();
        if let Some(note) = &self.conflict_note {
            body = body.child(div().text_xs().text_color(p.text_secondary).child(note.clone()));
        }
        for (i, h) in self.conflict_hunks.iter().enumerate().take(30) {
            let take = self.conflict_takes.get(i).copied().unwrap_or_default();
            let ours_prev = h.ours.first().cloned().unwrap_or_default();
            let theirs_prev = h.theirs.first().cloned().unwrap_or_default();
            let mut row = h_flex()
                .gap_2()
                .items_center()
                .text_xs()
                .child(
                    div()
                        .w(px(36.))
                        .text_color(p.text_secondary)
                        .child(format!("#{}", i + 1)),
                );
            for (label, which, tag) in [
                ("ours", ops::Take::Ours, 0usize),
                ("theirs", ops::Take::Theirs, 1),
                ("both", ops::Take::Both, 2),
            ] {
                let on = take == which;
                row = row.child(
                    div()
                        .id(("gp-cf-take", i * 3 + tag))
                        .px_2()
                        .py_0p5()
                        .rounded(px(4.))
                        .cursor_pointer()
                        .border_1()
                        .border_color(p.border)
                        .when(on, |d| d.bg(p.accent).text_color(p.accent_text))
                        .when(!on, |d| {
                            d.text_color(p.text_secondary).hover(|s| s.bg(p.hover))
                        })
                        .child(label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(t) = this.conflict_takes.get_mut(i) {
                                *t = which;
                            }
                            cx.notify();
                        })),
                );
            }
            row = row.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_ellipsis()
                    .text_color(p.text_secondary)
                    .child(format!("ours: {ours_prev}    theirs: {theirs_prev}")),
            );
            body = body.child(row);
        }
        if self.conflict_hunks.len() > 30 {
            body = body.child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .child(tf!("…{} more blocks are not listed", self.conflict_hunks.len() - 30)),
            );
        }

        let bar = h_flex()
            .gap_2()
            .items_center()
            .child(btn(p, t!("Save and git add"), "gp-cf-save", cx, |v, window, cx| {
                match v.write_conflict_file() {
                    Some(path) => {
                        v.output = tf!("Wrote the resolved conflict to {}, staging it now", path);
                        let plan = ops::plan_add(std::slice::from_ref(&path));
                        v.run(plan, window, cx);
                    }
                    None => {
                        v.output = t!("Cannot write the conflicted file (it may have been moved)").into();
                        cx.notify();
                    }
                }
            }))
            .child(btn(p, t!("Take ours everywhere"), "gp-cf-all-ours", cx, |v, _, cx| {
                v.conflict_takes = vec![ops::Take::Ours; v.conflict_hunks.len()];
                cx.notify();
            }))
            .child(btn(p, t!("Take theirs everywhere"), "gp-cf-all-theirs", cx, |v, _, cx| {
                v.conflict_takes = vec![ops::Take::Theirs; v.conflict_hunks.len()];
                cx.notify();
            }))
            .child(btn(p, t!("Whole file as ours (git checkout --ours)"), "gp-cf-checkout-ours", cx, |v, window, cx| {
                if let Some(path) = v.conflict_files.get(v.conflict_sel).cloned() {
                    let plan = ops::Plan::new(t!("Whole file as ours"), Danger::Normal)
                        .affect(tf!("{} → our version", path))
                        .cmd(ops::Cmd::new(
                            ["checkout", "--ours", "--", path.as_str()],
                            t!("Overwrite the working file with our version"),
                        ));
                    v.run(plan, window, cx);
                }
            }))
            .child(btn(p, t!("Whole file as theirs (git checkout --theirs)"), "gp-cf-checkout-theirs", cx, |v, window, cx| {
                if let Some(path) = v.conflict_files.get(v.conflict_sel).cloned() {
                    let plan = ops::Plan::new(t!("Whole file as theirs"), Danger::Normal)
                        .affect(tf!("{} → their version", path))
                        .cmd(ops::Cmd::new(
                            ["checkout", "--theirs", "--", path.as_str()],
                            t!("Overwrite the working file with their version"),
                        ));
                    v.run(plan, window, cx);
                }
            }));

        v_flex()
            .gap_1()
            .p_2()
            .rounded(px(6.))
            .border_1()
            .border_color(hsla(0., 0.6, 0.45, 0.6))
            .child(head)
            .child(
                v_flex()
                    .id("gp-cf-hunks")
                    .max_h(px(210.))
                    .overflow_y_scroll()
                    .scrollbar_width(px(10.))
                    .child(body),
            )
            .child(bar)
            .into_any_element()
    }

    // ---- 对话框类操作 ----

    fn stash_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let git = Git::new();
        let list = ops::stash_list(&git, &self.repo).unwrap_or_default();
        let count = list.len();
        let options: Vec<SharedString> = if list.is_empty() {
            vec![t!("(no stashes)").into()]
        } else {
            list.iter().take(10).map(|s| s.as_str().into()).collect()
        };
        let selected = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let (sel, this) = (selected.clone(), cx.entity().downgrade());

        let push = Button::new(t!("Stash the current changes"), Kind::Primary, {
            let this = this.clone();
            move |value, _, cx| {
                let msg = value.unwrap_or_default().trim().to_string();
                let msg = if msg.is_empty() {
                    format!("WIP {}", stamp_now())
                } else {
                    msg
                };
                let plan = ops::plan_stash_push(&msg);
                let _ = this.update(cx, |v, cx| v.execute_plan(plan, cx));
                Ok(())
            }
        });
        let pop = Button::new(t!("Restore the selected stash"), Kind::Normal, {
            let this = this.clone();
            move |_, _, cx| {
                let ix = sel.get();
                if ix >= count {
                    return Err(t!("No stash to restore").into());
                }
                let plan = ops::plan_stash_pop(ix);
                let _ = this.update(cx, |v, cx| v.execute_plan(plan, cx));
                Ok(())
            }
        });
        prompt::show_with(
            t!("Stash"),
            Some(tf!(
                "{} stashes exist.\nCommands: git stash push -m <message> / git stash pop stash@{{N}}\n\nThe text field is the stash message (empty uses WIP + the time); pick one below to restore.",
                count
            )),
            Some((String::new(), t!("Message (optional)").into())),
            vec![prompt::Choice {
                label: t!("Stash to restore").into(),
                options,
                selected,
            }],
            vec![push, pop, Button::cancel()],
            window,
            cx,
        );
    }

    fn tags_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let git = Git::new();
        let tags = ops::tags(&git, &self.repo).unwrap_or_default();
        let count = tags.len();
        let names: Vec<String> = tags.iter().take(20).map(|t| t.name.clone()).collect();
        let options: Vec<SharedString> = if names.is_empty() {
            vec![t!("(no tags)").into()]
        } else {
            names.iter().map(|s| s.as_str().into()).collect()
        };
        let selected = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let (sel, this) = (selected.clone(), cx.entity().downgrade());

        let create = Button::new(t!("Create a tag (on HEAD)"), Kind::Primary, {
            let this = this.clone();
            move |value, _, cx| {
                let name = value.unwrap_or_default().trim().to_string();
                if name.is_empty() {
                    return Err(t!("Enter a tag name first (e.g. bak-YYYYMMDD-HHmm-project)").into());
                }
                let plan = ops::plan_tag_create(&name, "");
                let _ = this.update(cx, |v, cx| v.execute_plan(plan, cx));
                Ok(())
            }
        });
        let push = Button::new(t!("Push the selected tag"), Kind::Normal, {
            let this = this.clone();
            let names = names.clone();
            move |_, _, cx| {
                let Some(name) = names.get(sel.get()).cloned() else {
                    return Err(t!("No tag to push").into());
                };
                let plan = ops::plan_tag_push(&name);
                let _ = this.update(cx, |v, cx| v.execute_plan(plan, cx));
                Ok(())
            }
        });
        prompt::show_with(
            t!("Tags"),
            Some(tf!(
                "{} tags exist (the 20 newest are listed below).\nCommands: git tag <name> / git push origin <tag>\n\nThe text field is the name of the tag to create.",
                count
            )),
            Some((String::new(), t!("New tag name, e.g. bak-20261216-1530-PRJ").into())),
            vec![prompt::Choice {
                label: t!("Existing tags").into(),
                options,
                selected,
            }],
            vec![create, push, Button::cancel()],
            window,
            cx,
        );
    }

    fn merge_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let git = Git::new();
        let branches = ops::branches(&git, &self.repo).unwrap_or_default();
        let names: Vec<String> = branches
            .iter()
            .filter(|b| !b.is_head)
            .map(|b| b.name.clone())
            .collect();
        let options: Vec<SharedString> = if names.is_empty() {
            vec![t!("(no other local branches)").into()]
        } else {
            names.iter().take(20).map(|s| s.as_str().into()).collect()
        };
        let selected = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let mode = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let (sel, msel, this) = (selected.clone(), mode.clone(), cx.entity().downgrade());
        let names2 = names.clone();

        let go = Button::new(t!("Merge into the current branch"), Kind::Primary, {
            let this = this.clone();
            move |_, _, cx| {
                let Some(name) = names2.get(sel.get()).cloned() else {
                    return Err(t!("Choose a source branch first").into());
                };
                let plan = ops::plan_merge(&name, msel.get() == 0);
                let _ = this.update(cx, |v, cx| v.execute_plan(plan, cx));
                Ok(())
            }
        });
        prompt::show_with(
            t!("Merge branch"),
            Some(tf!(
                "Current branch: {}. It merges into this branch and does not switch.\nCommand: git merge --no-edit [--ff-only] <branch>\n\nA conflict is not committed: it appears in the Conflicts area of the Status page, where ours/theirs/both are chosen per block, then add + commit.",
                if self.branch.is_empty() { t!("(none)") } else { &self.branch }
            )),
            None,
            vec![
                prompt::Choice {
                    label: t!("Source branch").into(),
                    options,
                    selected,
                },
                prompt::Choice {
                    label: t!("Merge type").into(),
                    options: vec![
                        t!("Fast-forward only (safer)").into(),
                        t!("Normal merge (finishes when there is no conflict)").into(),
                    ],
                    selected: mode,
                },
            ],
            vec![go, Button::cancel()],
            window,
            cx,
        );
    }

    fn commit_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let git = Git::new();
        let hook = ops::precheck_hook(&git, &self.repo).ok();
        let modes = ops::add_modes(&ops::read_gitconfig_alias());
        let files: Vec<String> = self
            .entries
            .iter()
            .filter(|e| e.kind != EntryKind::Ignored && self.in_base(&e.path))
            .map(|e| e.path.clone())
            .collect();
        let entries = self.entries_in_base();
        let mut checks = Vec::new();
        for f in files.iter().take(60) {
            let on = self.checked.is_empty() || self.checked.contains(f);
            checks.push(prompt::Check {
                label: f.clone().into(),
                note: SharedString::default(),
                on: std::rc::Rc::new(std::cell::Cell::new(on)),
            });
        }
        let rcs: Vec<std::rc::Rc<std::cell::Cell<bool>>> = checks.iter().map(|c| c.on.clone()).collect();
        let file_list = files.clone();

        let hint = match &hook {
            Some(h) if h.installed && h.parsed => {
                if h.rejected.is_empty() {
                    tf!(
                        "Hook precheck: pre-commit is installed ({} types allowed); all {} staged files pass.",
                        h.allowed.len(),
                        h.staged.len()
                    )
                } else {
                    tf!(
                        "Hook precheck: pre-commit will reject {} files: {}",
                        h.rejected.len(),
                        h.rejected.iter().take(5).cloned().collect::<Vec<_>>().join("、")
                    )
                }
            }
            Some(h) if h.installed => {
                t!("Hook precheck: pre-commit is installed but its allowed_extensions could not be read, so this cannot be predicted.").to_string()
            }
            _ => t!("Hook precheck: this repository has no pre-commit, so extensions are not checked.").to_string(),
        };

        // 加入方式：默认 addv（原「当前文件夹全部改动」会连带提交整个暂存区，已移除），可切换勾选的文件或平台类型集。
        // 两行选项，避免一行塞八个分段按钮被对话框裁掉。
        let row1 = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let row2 = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let addv = modes.iter().find(|m| m.name == "addv").cloned();
        let platforms: Vec<ops::AddMode> = modes.iter().filter(|m| m.name != "addv").cloned().collect();
        let mut platform_options: Vec<SharedString> = vec![t!("Do not switch").into()];
        for m in &platforms {
            platform_options.push(m.name.clone().into());
        }
        let mut stage_options: Vec<SharedString> = Vec::new();
        if addv.is_some() {
            stage_options.push("addv".into());
        }
        stage_options.push(t!("The ticked files").into());
        let mut preview = t!("Commands (per the choices):\n· addv: git add -- the changed files of these types in this folder, then git commit --only -- the same files\n· The ticked files: git add -- <ticked paths>, then git commit --only -- the same files\n· Platform type set: git add -- the changed files of that set's types in this folder, then the same commit\nThen: git commit -m \"<message>\" (only the files added now are committed; other staged changes stay staged)\n\nThe tick boxes only apply to \"The ticked files\" (all ticked by default, at most 60 listed); a platform type set takes precedence.").to_string();
        if platforms.is_empty() {
            preview.push_str("\n\n");
            preview.push_str(t!("No other alias type sets are defined in ~/.gitconfig; you can create them on the Rules page."));
        }
        let (s1, s2) = (row1.clone(), row2.clone());
        let platforms2 = platforms.clone();
        let addv2 = addv.clone();
        let entries2 = entries.clone();
        let file_list2 = file_list.clone();
        let rcs2 = rcs.clone();
        let scope = self.base_rel();
        let scope3 = scope.clone();

        let this = cx.entity().downgrade();
        let run = Button::new(t!("Commit"), Kind::Primary, {
            let this = this.clone();
            move |value, window, cx| {
                let msg = value.unwrap_or_default().trim().to_string();
                if msg.is_empty() {
                    return Err(t!("The commit message cannot be empty (template: scope: action + result)").into());
                }
                let ticked: Vec<String> = file_list2
                    .iter()
                    .zip(rcs2.iter())
                    .filter(|(_, on)| on.get())
                    .map(|(f, _)| f.clone())
                    .collect();
                let add = dialog_add_spec(
                    s2.get().checked_sub(1).and_then(|i| platforms2.get(i)),
                    addv2.as_ref(),
                    s1.get(),
                    &entries2,
                    &ticked,
                )?;
                let plan = ops::plan_commit_with(&add, &msg, false);
                let _ = window;
                let _ = this.update(cx, |v, cx| v.execute_plan(plan, cx));
                Ok(())
            }
        });
        let no_verify = Button::new(t!("Commit with --no-verify"), Kind::Normal, {
            let this = this.clone();
            let entries = entries.clone();
            let file_list = file_list.clone();
            let rcs = rcs.clone();
            let platforms = platforms.clone();
            let addv = addv.clone();
            let (s1, s2) = (row1.clone(), row2.clone());
            move |value, window, cx| {
                let msg = value.unwrap_or_default().trim().to_string();
                if msg.is_empty() {
                    return Err(t!("A skipped hook must be explained in the commit message").into());
                }
                let msg = format!("{msg}\n\n(no-verify: 已确认跳过 pre-commit)");
                let ticked: Vec<String> = file_list
                    .iter()
                    .zip(rcs.iter())
                    .filter(|(_, on)| on.get())
                    .map(|(f, _)| f.clone())
                    .collect();
                let add = dialog_add_spec(
                    s2.get().checked_sub(1).and_then(|i| platforms.get(i)),
                    addv.as_ref(),
                    s1.get(),
                    &entries,
                    &ticked,
                )?;
                let plan = ops::plan_commit_with(&add, &msg, true);
                let _ = window;
                let _ = this.update(cx, |v, cx| v.execute_plan(plan, cx));
                Ok(())
            }
        });

        let mut choices = vec![prompt::Choice {
            label: t!("What to stage").into(),
            options: stage_options,
            selected: row1,
        }];
        if !platforms.is_empty() {
            choices.push(prompt::Choice {
                label: t!("Platform type set").into(),
                options: platform_options,
                selected: row2,
            });
        }
        prompt::show_input_with_checks(
            tf!("Commit changes · {} files", files.len()),
            Some({
                let mut m = String::new();
                if let Some(rel) = &scope3 {
                    m.push_str(&tf!("Scope: {}", format!("{rel}/")));
                    m.push_str("\n\n");
                }
                m.push_str(&tf!("{}\n\n{}", hint, preview));
                m
            }),
            Some((
                String::new(),
                t!("Commit message (e.g. scope: action + result)").into(),
            )),
            choices,
            checks,
            vec![run, no_verify, Button::cancel()],
            None,
            window,
            cx,
        );
    }

    fn pick_backup_dir(&mut self, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        let (tx, rx) = futures::channel::oneshot::channel::<Option<PathBuf>>();
        rf_win::sta::run(move |owner| {
            let _ = tx.send(rf_win::dialogs::pick(
                owner,
                t!("Choose the project folder to back up"),
                rf_win::dialogs::Pick::Folder,
            ));
        });
        cx.spawn(async move |_, cx| {
            let Ok(Some(dir)) = rx.await else { return };
            let _ = this.update(cx, |v, cx| {
                v.backup_dirs = vec![dir.clone()];
                if v.backup_target.is_empty() {
                    v.backup_target = dir
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                }
                v.backup_precheck = None;
                v.backup_note = Some(tf!("Selected: {}", dir.display()));
                cx.notify();
            });
        })
        .detach();
    }

    /// 选择压缩包（zip / 7z / rar / tar / tar.gz），预检时解压到临时目录。
    fn pick_backup_archive(&mut self, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        let (tx, rx) = futures::channel::oneshot::channel::<Option<PathBuf>>();
        rf_win::sta::run(move |owner| {
            let _ = tx.send(rf_win::dialogs::pick(
                owner,
                t!("Choose the archive to upload"),
                rf_win::dialogs::Pick::File {
                    filters: &[
                        ("压缩包", "*.zip;*.7z;*.rar;*.tar;*.tar.gz;*.tgz;*.gz"),
                        ("所有文件", "*.*"),
                    ],
                },
            ));
        });
        cx.spawn(async move |_, cx| {
            let Ok(Some(file)) = rx.await else { return };
            let _ = this.update(cx, |v, cx| {
                if !v.backup_archives.iter().any(|a| a == &file) {
                    v.backup_archives.push(file.clone());
                }
                if v.backup_target.is_empty() {
                    v.backup_target = file
                        .file_stem()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                }
                v.backup_precheck = None;
                v.backup_note = Some(tf!(
                    "Archive selected: {} (extracted to a temporary folder at precheck)",
                    file.display()
                ));
                cx.notify();
            });
        })
        .detach();
    }

    /// 导出备份 JSONL 日志到用户选择的位置。
    fn export_backup_log(&mut self, cx: &mut Context<Self>) {
        let src = backup_log_path();
        if !src.exists() {
            self.output = t!("No backup log yet: run a precheck or a backup first").into();
            cx.notify();
            return;
        }
        let (tx, rx) = futures::channel::oneshot::channel::<Option<PathBuf>>();
        rf_win::sta::run(move |owner| {
            let _ = tx.send(rf_win::dialogs::pick(
                owner,
                t!("Export backup log"),
                rf_win::dialogs::Pick::Save {
                    filters: &[("JSONL 日志", "*.jsonl"), ("所有文件", "*.*")],
                    default_name: "backup-log.jsonl",
                },
            ));
        });
        let this = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let Ok(Some(dest)) = rx.await else { return };
            let r = std::fs::copy(&src, &dest).map_err(|e| format!("{e}"));
            let _ = this.update(cx, |v, cx| {
                v.output = match r {
                    Ok(_) => tf!("Backup log exported: {} ({} bytes)", dest.display(), std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0)),
                    Err(e) => format!("导出失败：{e}"),
                };
                cx.notify();
            });
        })
        .detach();
    }

    /// 立即删除备份临时目录（不等到下次预检）。
    fn cleanup_temp(&mut self, cx: &mut Context<Self>) {
        match self.backup_temp.take() {
            Some(dir) => {
                let dir2 = dir.clone();
                std::thread::spawn(move || {
                    let _ = std::fs::remove_dir_all(dir2);
                });
                self.backup_note = Some(tf!("Temporary folder deleted: {}", dir.display()));
                append_backup_log(&format!(
                    "{{\"ts\":\"{}\",\"event\":\"cleanup\",\"dir\":\"{}\"}}",
                    stamp_now(),
                    json_escape(&dir.display().to_string())
                ));
            }
            None => self.backup_note = Some(t!("There is no temporary folder now").into()),
        }
        cx.notify();
    }

    /// 把备份日志尾部放进输出面板；`failures_only` 只看失败/强确认记录。
    fn view_backup_log(&mut self, failures_only: bool, cx: &mut Context<Self>) {
        let path = backup_log_path();
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        if text.trim().is_empty() {
            self.output_title = t!("Backup log").into();
            self.output = tf!("The log is empty: {}", path.display());
            cx.notify();
            return;
        }
        let lines: Vec<&str> = text
            .lines()
            .filter(|l| !failures_only || l.contains("\"ok\":false") || l.contains("\"event\":\"error\""))
            .collect();
        let tail: Vec<&str> = lines.iter().rev().take(60).rev().copied().collect();
        self.output_title = if failures_only {
            t!("Backup log · failures only").into()
        } else {
            t!("Backup log · last 60 entries").into()
        };
        self.output = tf!(
            "{}\n({} records in total, path {})",
            tail.join("\n"),
            lines.len(),
            path.display()
        );
        cx.notify();
    }

    /// 阈值设置：大文件 MB、强确认文件数、强确认总量 MB。
    fn limits_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = format!(
            "{},{},{}",
            self.backup_limits.big_file / (1024 * 1024),
            self.backup_limits.strong_files,
            self.backup_limits.strong_bytes / (1024 * 1024)
        );
        let this = cx.entity().downgrade();
        let go = Button::new(t!("Save thresholds"), Kind::Primary, move |value, _, cx| {
            let raw = value.unwrap_or_default();
            let parts: Vec<&str> = raw.split(',').map(|s| s.trim()).collect();
            if parts.len() != 3 {
                return Err(t!("Format: large file MB,strong-confirm files,strong-confirm total MB (e.g. 50,2000,500)").into());
            }
            let parse = |s: &str| s.parse::<u64>().map_err(|_| tf!("Not a number: {}", s));
            let big = parse(parts[0])?;
            let files = parse(parts[1])?;
            let total = parse(parts[2])?;
            if big == 0 || files == 0 || total == 0 {
                return Err(t!("All three thresholds must be greater than 0").into());
            }
            let limits = ops::Limits {
                big_file: big * 1024 * 1024,
                strong_files: files,
                strong_bytes: total * 1024 * 1024,
            };
            save_limits(&limits);
            let _ = this.update(cx, |v, cx| {
                v.backup_limits = limits;
                v.backup_note = Some(tf!(
                    "Thresholds saved: a single file >{} MB · files >{} · total >{} MB asks for a strong confirmation",
                    big, files, total
                ));
                cx.notify();
            });
            Ok(())
        });
        prompt::show(
            t!("Precheck thresholds"),
            Some(t!("When a strong confirmation (typing UPLOAD) is required; enter three numbers in order, comma separated.").to_string()),
            Some((current, "50,2000,500".to_string())),
            vec![go, Button::cancel()],
            window,
            cx,
        );
    }

    fn pick_purge_path(&mut self, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        let start = self.repo.clone();
        let (tx, rx) = futures::channel::oneshot::channel::<Option<PathBuf>>();
        rf_win::sta::run(move |owner| {
            let _ = tx.send(rf_win::dialogs::pick(
                owner,
                t!("Choose the folder to remove from all history"),
                rf_win::dialogs::Pick::Folder,
            ));
        });
        cx.spawn(async move |_, cx| {
            let Ok(Some(dir)) = rx.await else { return };
            let rel = dir
                .strip_prefix(&start)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| dir.display().to_string().replace('\\', "/"));
            let _ = this.update(cx, |v, cx| {
                v.purge_path = rel;
                v.purge_note = None;
                v.purge_sim = None;
                cx.notify();
            });
        })
        .detach();
    }

    /// 更改备份复制到仓库里的哪个目录（相对仓库根的路径）。
    fn change_backup_target_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.backup_target.clone();
        let repo_display = self.repo.display().to_string();
        let this = cx.entity().downgrade();
        let go = Button::new(t!("Save target folder"), Kind::Primary, move |value, _, cx| {
            let cleaned = normalize_target(&value.unwrap_or_default())?;
            let _ = this.update(cx, |v, cx| {
                v.backup_target = cleaned.clone();
                v.backup_precheck = None;
                v.backup_note = Some(tf!(
                    "Backup target folder set to {}/ (inside the repository)",
                    cleaned
                ));
                cx.notify();
            });
            Ok(())
        });
        prompt::show(
            t!("Backup target folder (inside the repository)"),
            Some(tf!(
                "Backup files are copied under this folder inside the repository: {}\n\nEnter a repository-relative path, e.g. backup or backup/K7A35T (no drive letter, no .., not .git).",
                repo_display
            )),
            Some((current, "backup".into())),
            vec![go, Button::cancel()],
            window,
            cx,
        );
    }

    /// 备份页临时白名单：添加允许的文件类型（不写入 `.gitignore`）。
    fn add_backup_filter_type_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        let go = Button::new(t!("Add to temporary filter"), Kind::Primary, move |value, _, cx| {
            let types = parse_exts(&value.unwrap_or_default())?;
            let _ = this.update(cx, |v, cx| {
                for ty in types {
                    v.backup_filter_types.insert(ty);
                }
                v.backup_filter_custom = true;
                v.backup_precheck = None;
                v.backup_note = Some(t!("Filter changed: precheck again before running the backup").into());
                cx.notify();
            });
            Ok(())
        });
        prompt::show(
            t!("Add backup filter type"),
            Some(t!("Temporary rule: only this backup's precheck and copy are affected; .gitignore is not written.").to_string()),
            Some((String::new(), t!("e.g. v,xdc,bit").into())),
            vec![go, Button::cancel()],
            window,
            cx,
        );
    }

    /// 备份页临时白名单：添加递归忽略的文件夹名（不写入 `.gitignore`）。
    fn add_backup_filter_dir_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        let go = Button::new(t!("Add to temporary filter"), Kind::Primary, move |value, _, cx| {
            let name = normalize_dir_name(&value.unwrap_or_default())?;
            let _ = this.update(cx, |v, cx| {
                v.backup_filter_dirs.insert(name);
                v.backup_filter_custom = true;
                v.backup_precheck = None;
                v.backup_note = Some(t!("Filter changed: precheck again before running the backup").into());
                cx.notify();
            });
            Ok(())
        });
        prompt::show(
            t!("Add backup filter ignored folder"),
            Some(t!("Enter the folder name to ignore (no dot or stars). Temporary rule: only this backup is affected; .gitignore is not written.").to_string()),
            Some((String::new(), t!("e.g. cache, Xil, runs").into())),
            vec![go, Button::cancel()],
            window,
            cx,
        );
    }

    fn run_backup_precheck(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.backup_dirs.is_empty() && self.backup_archives.is_empty() {
            self.backup_note = Some(t!("Choose source folders or archives first").into());
            cx.notify();
            return;
        }
        let repo = self.repo.clone();
        let dirs = self.backup_dirs.clone();
        let archives = self.backup_archives.clone();
        let old_temp = self.backup_temp.clone();
        let limits = self.backup_limits;
        let target = if self.backup_target.is_empty() {
            dirs.first()
                .or_else(|| archives.first())
                .and_then(|d| d.file_name())
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "backup".into())
        } else {
            self.backup_target.clone()
        };
        if self.backup_target.is_empty() {
            self.backup_target = target.clone();
        }
        let filter = self.backup_filter_custom.then(|| ops::BackupFilter {
            types: self.backup_filter_types.clone(),
            ignored_dirs: self.backup_filter_dirs.clone(),
        });
        let branch = if self.branch.is_empty() {
            "main".into()
        } else {
            self.branch.clone()
        };
        let tag = format!("bak-{}-{}", stamp_now(), tag_part(&target));
        self.backup_note = Some(if archives.is_empty() {
            t!("Prechecking…").to_string()
        } else {
            t!("Prechecking… (extracting the archives to a temporary folder first)").to_string()
        });
        cx.notify();

        let (tx, mut rx) =
            mpsc::unbounded::<Result<(ops::BackupPrecheck, Vec<ArchiveInfo>, Option<PathBuf>, Vec<(PathBuf, String)>), String>>();
        std::thread::spawn(move || {
            // 清掉上一次的临时目录（避免越堆越多）
            if let Some(old) = old_temp {
                let _ = std::fs::remove_dir_all(old);
            }
            let git = Git::new();
            let mut sources: Vec<(PathBuf, String)> = dirs
                .iter()
                .map(|d| {
                    (
                        d.clone(),
                        d.file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| "src".into()),
                    )
                })
                .collect();
            let mut infos: Vec<ArchiveInfo> = Vec::new();
            let mut temp_root: Option<PathBuf> = None;
            if !archives.is_empty() {
                let root = std::env::temp_dir().join(format!(
                    "rf-backup-{}-{}",
                    std::process::id(),
                    stamp_now()
                ));
                if let Err(e) = std::fs::create_dir_all(&root) {
                    let _ = tx.unbounded_send(Err(tf!("Cannot create the temporary folder: {}", e)));
                    return;
                }
                for a in &archives {
                    let name = a
                        .file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| "archive".into());
                    let dest = root.join(&name);
                    let started = std::time::Instant::now();
                    let r = rf_archive::extract(a, &dest, &mut |_| {}, &|| false);
                    if let Err(e) = r {
                        let _ = tx.unbounded_send(Err(tf!(
                            "Cannot extract {}: {}",
                            a.display(),
                            format!("{e:#}")
                        )));
                        return;
                    }
                    // 压缩包常把整个工程再包一层同名目录：下钻到真正的工程根，避免仓库里套娃。
                    let content = content_root(&dest);
                    let (files, bytes) = dir_stats(&content);
                    let original = std::fs::metadata(a).map(|m| m.len()).unwrap_or(0);
                    infos.push(ArchiveInfo {
                        name: name.clone(),
                        original,
                        files,
                        bytes,
                        elapsed_ms: started.elapsed().as_millis(),
                    });
                    sources.push((content, name));
                }
                temp_root = Some(root);
            }
            let r = ops::precheck_backup_with(
                &git,
                &repo,
                &sources,
                &target,
                &branch,
                &tag,
                &limits,
                filter.as_ref(),
            )
            .map(|pc| (pc, infos, temp_root, sources.clone()))
            .map_err(|e| format!("{e:#}"));
            let _ = tx.unbounded_send(r);
        });
        self._task = Some(cx.spawn(async move |this, cx| {
            if let Some(r) = rx.next().await {
                let _ = this.update(cx, |v, cx| {
                    match r {
                        Ok((pc, infos, temp, sources)) => {
                            append_backup_log(&format!(
                                "{{\"ts\":\"{}\",\"event\":\"precheck\",\"repo\":\"{}\",\"target\":\"{}\",\"tag\":\"{}\",\"files\":{},\"bytes\":{},\"upload\":{},\"upload_bytes\":{},\"ignored\":{},\"custom_filter\":{},\"archives\":{}}}",
                                stamp_now(),
                                json_escape(&v.repo.display().to_string()),
                                json_escape(&pc.target),
                                json_escape(&pc.tag),
                                pc.files,
                                pc.bytes,
                                pc.upload,
                                pc.upload_bytes,
                                pc.ignored,
                                v.backup_filter_custom,
                                infos.len()
                            ));
                            v.backup_note = Some(tf!(
                                "Precheck done: the tag will be {}{}",
                                pc.tag,
                                if infos.is_empty() {
                                    String::new()
                                } else {
                                    tf!("; {} archives extracted", infos.len())
                                }
                            ));
                            v.backup_precheck = Some(pc);
                            v.backup_extracted = infos;
                            v.backup_temp = temp;
                            v.backup_sources = sources;
                        }
                        Err(e) => v.backup_note = Some(tf!("Precheck failed: {}", e)),
                    }
                    cx.notify();
                });
            }
        }));
    }

    fn run_backup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pc) = self.backup_precheck.clone() else {
            self.backup_note = Some(t!("Run a precheck first").into());
            cx.notify();
            return;
        };
        if pc.upload == 0 {
            self.backup_note = Some(t!("The precheck found no files to upload under the current filter; adjust the filter or sources and precheck again").into());
            cx.notify();
            return;
        }
        let target = pc.target.clone();
        let tag = pc.tag.clone();
        let branch = pc.branch.clone();
        let message = format!("备份: {target} {}", stamp_now());
        let plan = ops::plan_backup(&target, &message, &tag, &branch);
        // 全链路：先把需要上传的源文件复制进仓库，再执行 add → commit → tag → push
        let allowed: BTreeSet<String> = pc.upload_paths.iter().cloned().collect();
        self.pending_copy = Some((self.repo.clone(), self.backup_sources.clone(), target.clone(), allowed));
        if pc.strong.is_empty() {
            self.run(plan, window, cx);
            return;
        }
        let this = cx.entity().downgrade();
        let warn = pc.strong.join("; ");
        let go = Button::new(t!("Continue (type UPLOAD above)"), Kind::Danger, move |value, window, cx| {
            if value.unwrap_or_default().trim() != "UPLOAD" {
                return Err(t!("Type UPLOAD in capitals to continue").into());
            }
            let plan = plan.clone();
            let _ = window;
            let _ = this.update(cx, |v, cx| v.execute_plan(plan, cx));
            Ok(())
        });
        prompt::show(
            t!("Strong confirmation"),
            Some(tf!(
                "Triggered by: {}\n\nThis uploads {} files ({} at once) and cannot be undone once it is in the history.\nType UPLOAD above to confirm.",
                warn,
                pc.upload,
                rf_gitops::human_bytes(pc.upload_bytes)
            )),
            Some((String::new(), "UPLOAD".into())),
            vec![go, Button::cancel()],
            window,
            cx,
        );
    }

    fn simulate_purge(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.purge_path.is_empty() {
            self.purge_note = Some(t!("Choose a path first").into());
            cx.notify();
            return;
        }
        let repo = self.repo.clone();
        let path = self.purge_path.clone();
        let (tx, mut rx) = mpsc::unbounded::<Result<ops::PurgeSim, String>>();
        std::thread::spawn(move || {
            let git = Git::new();
            let r = ops::simulate_purge(&git, &repo, &path).map_err(|e| format!("{e:#}"));
            let _ = tx.unbounded_send(r);
        });
        self._task = Some(cx.spawn(async move |this, cx| {
            if let Some(r) = rx.next().await {
                let _ = this.update(cx, |v, cx| {
                    match r {
                        Ok(s) => {
                            v.purge_note = None;
                            v.purge_sim = Some(s);
                        }
                        Err(e) => v.purge_note = Some(tf!("Simulation failed: {}", e)),
                    }
                    cx.notify();
                });
            }
        }));
    }

    fn purge_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.purge_path.is_empty() {
            self.purge_note = Some(t!("Choose the path to clean first").into());
            cx.notify();
            return;
        }
        let path = self.purge_path.clone();
        let backup = std::env::temp_dir().join(format!("rf-purge-backup-{}.bundle", std::process::id()));
        let git = Git::new();
        let plan = ops::plan_purge(&git, &path, &backup);
        let guide = ops::purge_push_guide().join("\n");
        let commands = plan.commands_text();
        let this = cx.entity().downgrade();
        let go = Button::new(t!("I understand the risk, run it (type DELETE)"), Kind::Danger, move |value, window, cx| {
            if value.unwrap_or_default().trim() != "DELETE" {
                return Err(t!("Type DELETE in capitals to continue").into());
            }
            let plan = plan.clone();
            let _ = window;
            let _ = this.update(cx, |v, cx| v.execute_plan(plan, cx));
            Ok(())
        });
        prompt::show(
            t!("Remove from all history (rewrites every commit hash)"),
            Some(tf!(
                "Commands:\n{}\n\nEvery colleague's old clone must be fetched again.\nRun the force push yourself (this tool does not):\n{}\n\nType DELETE above to confirm.",
                commands, guide
            )),
            Some((String::new(), "DELETE".into())),
            vec![go, Button::cancel()],
            window,
            cx,
        );
    }
}

fn kind_color(p: &Palette, kind: EntryKind) -> Hsla {
    match kind {
        EntryKind::Conflicted => hsla(0., 0.85, 0.55, 1.),
        EntryKind::Deleted => hsla(0., 0.7, 0.5, 1.),
        EntryKind::Modified => hsla(0.12, 0.9, 0.45, 1.),
        EntryKind::Staged => hsla(0.33, 0.7, 0.42, 1.),
        EntryKind::Untracked => hsla(0.55, 0.8, 0.55, 1.),
        EntryKind::Ignored => p.text_secondary,
        EntryKind::Renamed => hsla(0.75, 0.6, 0.55, 1.),
    }
}

fn folder_note(c: &Counts) -> String {
    let mut parts = Vec::new();
    if c.uncommitted() > 0 {
        parts.push(tf!("{} not in the repository", c.uncommitted()));
    }
    if c.modified > 0 {
        parts.push(tf!("{} modified", c.modified));
    }
    if c.staged > 0 {
        parts.push(tf!("{} staged", c.staged));
    }
    if c.deleted > 0 {
        parts.push(tf!("{} deleted", c.deleted));
    }
    if c.renamed > 0 {
        parts.push(tf!("{} renamed", c.renamed));
    }
    if c.conflicted > 0 {
        parts.push(tf!("{} conflicted", c.conflicted));
    }
    parts.join(" · ")
}

/// 行级差异摘要（+ 新增行 / - 删除行），最多 16 行，供写后提示与写前预览。
fn diff_summary(old: &str, new: &str) -> String {
    use std::collections::BTreeSet;
    let old_set: BTreeSet<&str> = old.lines().map(|l| l.trim_end()).collect();
    let new_set: BTreeSet<&str> = new.lines().map(|l| l.trim_end()).collect();
    let mut out = Vec::new();
    let shorten = |s: &str| {
        if s.chars().count() > 160 {
            let t: String = s.chars().take(160).collect();
            format!("{t}…")
        } else {
            s.to_string()
        }
    };
    for l in &new_set {
        if !old_set.contains(l) && !l.trim().is_empty() {
            out.push(format!("+ {}", shorten(l)));
        }
    }
    for l in &old_set {
        if !new_set.contains(l) && !l.trim().is_empty() {
            out.push(format!("- {}", shorten(l)));
        }
    }
    if out.is_empty() {
        return t!("(no line changes)").to_string();
    }
    if out.len() > 16 {
        out.truncate(16);
        out.push("…".into());
    }
    out.join("\n")
}

/// 阈值持久化文件（一行：大文件MB,强确认文件数,强确认总量MB）。
fn limits_path() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    base.join("rf-gitops").join("backup-limits.txt")
}

fn load_limits() -> ops::Limits {
    let text = std::fs::read_to_string(limits_path()).unwrap_or_default();
    let parts: Vec<u64> = text
        .trim()
        .split(',')
        .filter_map(|s| s.trim().parse().ok())
        .collect();
    if parts.len() != 3 || parts.iter().any(|v| *v == 0) {
        return ops::Limits::default();
    }
    ops::Limits {
        big_file: parts[0] * 1024 * 1024,
        strong_files: parts[1],
        strong_bytes: parts[2] * 1024 * 1024,
    }
}

fn save_limits(l: &ops::Limits) {
    let path = limits_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(
        path,
        format!(
            "{},{},{}",
            l.big_file / (1024 * 1024),
            l.strong_files,
            l.strong_bytes / (1024 * 1024)
        ),
    );
}

/// 备份日志位置（JSONL，一行一个事件）。
fn backup_log_path() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    base.join("rf-gitops").join("backup-log.jsonl")
}

/// 追加一行 JSONL；写失败静默（日志不该阻断备份本身）。
fn append_backup_log(line: &str) {
    let path = backup_log_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        use std::io::Write;
        let _ = writeln!(f, "{line}");
    }
}

/// 极简 JSON 字符串转义（只处理反斜杠、引号与换行）。
fn json_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\r', "")
        .replace('\n', "\\n")
}

/// 提交对话框选中的加入方式 → 实际要提交的路径。
///
/// 平台类型集优先；否则有 addv 时 `stage == 0` 是 addv，否则是勾选的文件。类型集按面板当前文件夹的
/// 状态清单（`entries`）挑成具体路径，`plan_commit_with` 再用 `--only -- <路径…>` 只提交这些文件。
fn dialog_add_spec(
    platform: Option<&ops::AddMode>,
    addv: Option<&ops::AddMode>,
    stage: usize,
    entries: &[Entry],
    ticked: &[String],
) -> Result<ops::AddSpec, String> {
    let types_of = |m: &ops::AddMode| -> Result<ops::AddSpec, String> {
        let paths = ops::paths_of_types(entries, &m.types);
        if paths.is_empty() {
            return Err(tf!("No changed files of the type set {}", m.name));
        }
        Ok(ops::AddSpec::Paths(paths))
    };
    if let Some(m) = platform {
        return types_of(m);
    }
    if let Some(m) = addv
        && stage == 0
    {
        return types_of(m);
    }
    if ticked.is_empty() {
        return Err(t!("Tick at least one file first, or choose addv / a platform type set").to_string());
    }
    Ok(ops::AddSpec::Paths(ticked.to_vec()))
}

/// 解析扩展名列表（逗号、分号、顿号或空白分隔；去掉 `*.` / `.` 前缀并转小写）。
fn parse_exts(raw: &str) -> Result<Vec<String>, String> {
    let types: Vec<String> = raw
        .split(|c: char| c == ',' || c == ';' || c == '、' || c.is_whitespace())
        .map(|s| {
            s.trim()
                .trim_start_matches("*.")
                .trim_start_matches('.')
                .to_lowercase()
        })
        .filter(|s| !s.is_empty())
        .collect();
    if types.is_empty() {
        return Err(t!("Enter at least one extension (no dot, e.g. v,xdc)").into());
    }
    if let Some(bad) = types
        .iter()
        .find(|t| !t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '+'))
    {
        return Err(tf!("Invalid extension: {}", bad));
    }
    Ok(types)
}

/// 解析「新建类型集」的一行输入：`addmyplat v,sv,xdc` 或 `addmyplat=v,sv,xdc`。
fn parse_alias_input(raw: &str) -> Result<(String, &str), String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(t!("Format: <alias name> <extensions>, e.g. addmyplat v,sv,xdc").into());
    }
    let (name, rest) = match s.split_once('=') {
        Some((n, r)) => (n.trim(), r),
        None => {
            let end = s.find(char::is_whitespace).unwrap_or(s.len());
            (s[..end].trim(), &s[end..])
        }
    };
    if !rules::is_valid_alias_name(name) {
        return Err(t!("Invalid alias name (letters, digits, - and _ only, cannot start with -)").into());
    }
    if rest.trim().is_empty() {
        return Err(t!("Format: <alias name> <extensions>, e.g. addmyplat v,sv,xdc").into());
    }
    Ok((name.to_string(), rest))
}

/// 规范化忽略文件夹名：去掉用户可能顺手输入的 `.`、`*`、`/`。
fn normalize_dir_name(raw: &str) -> Result<String, String> {
    let s = raw.trim().trim_matches(|c: char| c == '.' || c == '*' || c == '/');
    if s.is_empty() {
        return Err(t!("Enter a folder name first (e.g. cache, Xil, runs)").into());
    }
    if s.chars().any(|c| {
        c.is_whitespace()
            || matches!(c, '/' | '\\' | '*' | '?' | '[' | ']' | '"' | '<' | '>' | '|' | ':')
    }) {
        return Err(tf!("Invalid folder name: {}", raw.trim()));
    }
    Ok(s.to_string())
}

/// 规范化备份目标目录（仓库内相对路径），拒绝盘符、绝对路径与 `..`。
fn normalize_target(raw: &str) -> Result<String, String> {
    let s = raw.trim().replace('\\', "/");
    if s.starts_with('/') || s.contains(':') {
        return Err(tf!("Invalid target folder: {}", raw.trim()));
    }
    let cleaned = s.trim_matches('/').to_string();
    if cleaned.is_empty() {
        return Err(t!("The target folder cannot be empty").into());
    }
    let bad = cleaned.split('/').any(|part| {
        part.is_empty()
            || part == "."
            || part == ".."
            || part.eq_ignore_ascii_case(".git")
            || part.chars().any(|c| matches!(c, '*' | '?' | '"' | '<' | '>' | '|'))
    });
    if bad {
        return Err(tf!("Invalid target folder: {}", raw.trim()));
    }
    Ok(cleaned)
}

/// 生成 tag 用的安全片段：路径分隔符、空格等换成 `-`。
fn tag_part(target: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for c in target.chars() {
        if c.is_alphanumeric() || c == '_' || c == '-' {
            out.push(c);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "backup".to_string()
    } else {
        trimmed.to_string()
    }
}

/// 解压目录若只含单一顶层目录、且目录名与压缩包同名（压缩包把工程再包了一层），就下钻到真正的工程根。
///
/// 只剥掉与压缩包同名的重复外壳（可以连续剥多层同名外壳），不会误删工程里本来就只有
/// 一个子目录（例如只有 `rtl/`）的正常结构。
fn content_root(extracted: &Path) -> PathBuf {
    let stem = extracted
        .file_name()
        .map(|n| n.to_string_lossy().to_string());
    let mut cur = extracted.to_path_buf();
    for _ in 0..16 {
        let Ok(entries) = std::fs::read_dir(&cur) else { break };
        let children: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| e.file_name() != "__MACOSX")
            .map(|e| e.path())
            .collect();
        if children.len() == 1 && children[0].is_dir() {
            let child = children[0]
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if stem.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(&child)) {
                cur = children[0].clone();
                continue;
            }
        }
        break;
    }
    cur
}

/// 目录里的文件数与总字节（预检卡片第 3 项用）。
fn dir_stats(root: &Path) -> (u64, u64) {
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file() {
                files += 1;
                bytes += meta.len();
            }
        }
    }
    (files, bytes)
}

/// `YYYYMMDD-HHmm`（东八区；不引入时间库）。
fn stamp_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        + 8 * 3600;
    let (y, m, d) = civil_from_days((secs / 86400) as i64);
    let hh = (secs % 86400) / 3600;
    let mm = (secs % 3600) / 60;
    format!("{y:04}{m:02}{d:02}-{hh:02}{mm:02}")
}

/// Unix 天数 → 公历年月日（Howard Hinnant 算法）。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn btn(
    p: &Palette,
    label: &'static str,
    id: &'static str,
    cx: &mut Context<GitPanel>,
    run: impl Fn(&mut GitPanel, &mut Window, &mut Context<GitPanel>) + 'static,
) -> impl IntoElement {
    let (text, border, hover) = (p.text, p.border, p.hover);
    div()
        .id(id)
        .px_2()
        .py_1()
        .rounded(px(5.))
        .border_1()
        .border_color(border)
        .text_xs()
        .text_color(text)
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .child(label)
        .on_click(cx.listener(move |this, _, window, cx| run(this, window, cx)))
}

// ---------------------------------------------------------------- 窗口外壳

struct GitPanelWindow {
    view: Entity<GitPanel>,
}

impl Render for GitPanelWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        v_flex()
            .relative()
            .size_full()
            .bg(p.content_bg)
            .text_color(p.text)
            .child(
                gpui_kit::component::TitleBar::new()
                    .h(crate::theme::TITLEBAR_H)
                    .bg(p.titlebar_bg)
                    .border_color(gpui_kit::transparent_black())
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .text_xs()
                            .text_color(p.text)
                            .child(t!("Git operations panel")),
                    ),
            )
            .child(div().flex_1().min_h_0().child(self.view.clone()))
            .children(crate::prompt::current(window, cx))
    }
}

pub fn open(repo: PathBuf, base: PathBuf, cx: &mut App) {
    let bounds = WindowBounds::centered(size(px(1280.), px(860.)), cx);
    let options = WindowOptions {
        window_bounds: Some(bounds),
        window_min_size: Some(size(px(900.), px(560.))),
        window_background: crate::theme::cleartype_material(WindowBackgroundAppearance::MicaBackdrop),
        ..gpui_kit::component::TitleBar::window_options()
    };
    match cx.open_window(options, move |window, cx| {
        window.set_window_title(t!("Git operations panel"));
        let repo = repo.clone();
        let base = base.clone();
        let view = cx.new(move |cx| GitPanel::new(repo, base, cx));
        cx.new(|_| GitPanelWindow { view })
    }) {
        Ok(_) => {}
        Err(e) => log::warn!("git panel window: {e:#}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        content_root, normalize_dir_name, normalize_target, parse_alias_input, parse_exts, tag_part,
    };

    #[test]
    fn parses_exts_and_alias_input() {
        assert_eq!(parse_exts(" *.V, .sv; xdc ").unwrap(), vec!["v", "sv", "xdc"]);
        assert!(parse_exts(" , ").is_err());
        assert!(parse_exts("v bad*").is_err());
        let (name, rest) = parse_alias_input("addmyplat v,sv").unwrap();
        assert_eq!(name, "addmyplat");
        assert_eq!(rest.trim(), "v,sv");
        let (name, rest) = parse_alias_input("addmyplat=v, sv").unwrap();
        assert_eq!(name, "addmyplat");
        assert_eq!(rest, "v, sv");
        assert!(parse_alias_input("-bad v").is_err());
        assert!(parse_alias_input("addmyplat").is_err());
    }

    #[test]
    fn validates_backup_target_and_ignored_dir_names() {
        assert_eq!(normalize_target(" backup\\K7A ").unwrap(), "backup/K7A");
        assert!(normalize_target("").is_err());
        assert!(normalize_target("C:/abs").is_err());
        assert!(normalize_target("/abs").is_err());
        assert!(normalize_target("backup/../x").is_err());
        assert!(normalize_target(".git").is_err());
        assert_eq!(normalize_dir_name(" **/*.cache*/ ").unwrap(), "cache");
        assert_eq!(normalize_dir_name(".Xil").unwrap(), "Xil");
        assert!(normalize_dir_name("..").is_err());
        assert!(normalize_dir_name("a/b").is_err());
        assert_eq!(tag_part("backup/K7 A"), "backup-K7-A");
    }

    #[test]
    fn content_root_unwraps_only_same_name_top_folders() {
        let base = std::env::temp_dir().join(format!("rf-content-root-{}", std::process::id()));
        let root = base.join("proj");
        let inner = root.join("proj");
        std::fs::create_dir_all(inner.join("rtl")).unwrap();
        std::fs::write(inner.join("rtl").join("a.v"), b"x").unwrap();
        // 同名外壳剥掉一层，里面只有 rtl 也不再继续剥
        assert_eq!(content_root(&root), inner);
        // 只有一层同名外壳时也剥掉
        let flat = base.join("flat");
        std::fs::create_dir_all(flat.join("flat")).unwrap();
        std::fs::write(flat.join("flat").join("a.v"), b"x").unwrap();
        assert_eq!(content_root(&flat), flat.join("flat"));
        // 不同名的单一子目录保留
        let other = base.join("other");
        std::fs::create_dir_all(other.join("rtl")).unwrap();
        std::fs::write(other.join("rtl").join("a.v"), b"x").unwrap();
        assert_eq!(content_root(&other), other);
        let _ = std::fs::remove_dir_all(&base);
    }
}
