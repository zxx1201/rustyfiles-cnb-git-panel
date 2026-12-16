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
            Tab::Status => "状态",
            Tab::Residue => "历史残留",
            Tab::Volume => "体积",
            Tab::Rules => "规则",
            Tab::Backup => "备份上传",
            Tab::Cleanup => "历史清理",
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

/// 规则页可编辑的三份文件。
#[derive(Clone, Copy, PartialEq, Eq)]
enum RuleKind {
    Ignore,
    Hook,
    Alias,
}

impl RuleKind {
    fn id(self) -> &'static str {
        match self {
            RuleKind::Ignore => "ignore",
            RuleKind::Hook => "hook",
            RuleKind::Alias => "alias",
        }
    }

    fn title(self) -> &'static str {
        match self {
            RuleKind::Ignore => ".gitignore · 白名单",
            RuleKind::Hook => "pre-commit · 钩子",
            RuleKind::Alias => "addv · 别名类型集",
        }
    }

    fn desc(self) -> &'static str {
        match self {
            RuleKind::Ignore => "先忽略一切（*），再逐个放行——决定哪些文件可能被 Git 看见",
            RuleKind::Hook => "提交前检查暂存区扩展名，不在白名单的一律拦截",
            RuleKind::Alias => "按白名单类型批量 git add；同类型集另有 addxilinx / addgaoyun / addjingwei 等",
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
    rule_hook: BTreeSet<String>,
    rule_alias: BTreeSet<String>,
}

enum Msg {
    Line(String),
    Done(RunResult),
    CopyFailed(String),
}

pub struct GitPanel {
    repo: PathBuf,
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
    /// 规则页可编辑的三份类型集（添加/删除后立即写回对应文件）。
    rule_ignore: BTreeSet<String>,
    rule_hook: BTreeSet<String>,
    rule_alias: BTreeSet<String>,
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
    /// 执行备份前的复制任务（仓库、源、目标子目录），由 execute_plan 消费。
    pending_copy: Option<(PathBuf, Vec<(PathBuf, String)>, String)>,
    backup_target: String,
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
    pub fn new(repo: PathBuf, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            repo: repo.clone(),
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
            rule_hook: BTreeSet::new(),
            rule_alias: BTreeSet::new(),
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
        self.rule_hook = s.rule_hook;
        self.rule_alias = s.rule_alias;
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
                self.conflict_note = Some(format!(
                    "{path} 里没有标准冲突标记（二进制冲突或已手工改过）：可用下面的『整份取 ours/theirs』。"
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
        self.output = format!(
            "影响范围：{}\n\n将执行：\n{}\n\n执行中…\n",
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
                if let Some((repo_copy, sources, target)) = copy {
                    match ops::copy_sources(&repo_copy, &sources, &target) {
                        Ok(dirs) => {
                            let _ = tx_line.unbounded_send(Msg::Line(format!(
                                "已复制 {} 个源目录到 {}/（复制完成，开始执行 git 命令）",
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
                            v.output.push_str(&format!(
                                "\n复制失败：{e}\n未执行任何 git 命令（仓库未被改动，临时目录保留）。\n"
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
                                v.output.push_str(&format!("失败命令：{}\n", step.command));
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
                                        "临时解压目录已删除（日志保留，可『导出备份日志…』）"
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
        let message = format!(
            "影响范围：{}\n\n将要执行的完整命令：\n{}\n\n执行结果会原样显示在下方（stdout / stderr 都不改写）。",
            if plan.affects.is_empty() {
                "（未声明）".to_string()
            } else {
                plan.affects_text()
            },
            plan.commands_text()
        );
        let label = if plan.danger == Danger::Destructive {
            "确认执行（不可撤销）"
        } else {
            "执行"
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
    let audit = Some(rules::audit(
        &src,
        &[
            "addv",
            "addxilinx",
            "addgaoyun",
            "addjingwei",
            "addother",
            "adddoc",
        ],
    ));
    let rule_ignore = rules::parse_gitignore(&src.gitignore).types;
    let rule_hook = rules::parse_precommit(&src.pre_commit);
    let rule_alias = rules::parse_alias_types(&src.gitconfig, "addv");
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
        rule_hook,
        rule_alias,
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
                div().text_sm().text_color(p.text).child(format!(
                    "{}  ·  分支 {}  ↑{} ↓{}",
                    self.repo.display(),
                    if self.branch.is_empty() {
                        "（无）"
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
                        None => "未连接远程仓库".to_string(),
                    }),
            );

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
                                        "命令输出".to_string()
                                    } else {
                                        format!("命令输出 · {}", self.output_title)
                                    }),
                            )
                            .when(!self.output.is_empty(), |d| {
                                d.child(div().ml_auto().text_xs().text_color(p.text_secondary).child(if self.busy {
                                    "执行中…"
                                } else {
                                    "完成"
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
                                "这里原样显示每个写操作的 stdout / stderr；失败时会追加『哪里错了 + 下一步做什么』。".to_string()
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
                        "已列出 ignored".to_string()
                    } else {
                        format!("ignored 默认隐藏（{} 个，点击列出）", self.counts.ignored)
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.include_ignored = !this.include_ignored;
                        this.loaded = false;
                        this.reload(cx);
                    })),
            );
            row
        };

        let counts = div().text_xs().text_color(p.text_secondary).child(format!(
            "已暂存 {} · 已修改 {} · 已删除 {} · 重命名 {} · 冲突 {} · 未跟踪 {} · 已忽略 {}",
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
            .child(btn(p, "刷新", "gp-refresh", cx, |v, _, cx| {
                v.loaded = false;
                v.reload(cx);
            }))
            .child(btn(p, "加入暂存", "gp-add", cx, |v, window, cx| {
                let mut paths = v.selected_paths();
                if paths.is_empty() {
                    paths = v
                        .entries
                        .iter()
                        .filter(|e| e.kind == EntryKind::Untracked || e.kind == EntryKind::Modified)
                        .map(|e| e.path.clone())
                        .collect();
                }
                if paths.is_empty() {
                    v.output = "没有可加入暂存的文件".into();
                    cx.notify();
                    return;
                }
                let plan = ops::plan_add(&paths);
                v.run(plan, window, cx);
            }))
            .child(btn(p, "移出暂存", "gp-unstage", cx, |v, window, cx| {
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
                    v.output = "没有已暂存的文件".into();
                    cx.notify();
                    return;
                }
                let plan = ops::plan_unstage(&paths);
                v.run(plan, window, cx);
            }))
            .child(btn(p, "白名单批量 add", "gp-addv", cx, |v, window, cx| {
                let types = v
                    .audit
                    .as_ref()
                    .and_then(|a| a.alias_types.get("addv").cloned())
                    .or_else(|| v.audit.as_ref().map(|a| a.gitignore_types.clone()))
                    .unwrap_or_default();
                if types.is_empty() {
                    v.output = "读不到白名单类型集：先到『规则』页看一眼 .gitignore / addv".into();
                    cx.notify();
                    return;
                }
                let plan = ops::plan_add_types(&types);
                v.run(plan, window, cx);
            }))
            .child(btn(p, "放弃所选…", "gp-discard", cx, |v, window, cx| {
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
                    v.output = "先在上面的列表里点选要放弃的文件".into();
                    cx.notify();
                    return;
                }
                let plan = ops::plan_discard(&tracked, &untracked);
                v.run(plan, window, cx);
            }))
            .child(btn(p, "全部放弃…", "gp-discard-all", cx, |v, window, cx| {
                let plan = ops::plan_discard_all(true);
                v.run(plan, window, cx);
            }))
            .child(btn(p, "提交更改…", "gp-commit", cx, |v, window, cx| {
                v.commit_dialog(window, cx);
            }));

        // 第二行：stash / tag / merge —— P0 里剩下的三个入口。
        let extras = h_flex()
            .gap_2()
            .items_center()
            .child(btn(p, "储藏…", "gp-stash", cx, |v, window, cx| {
                v.stash_dialog(window, cx);
            }))
            .child(btn(p, "标签…", "gp-tags", cx, |v, window, cx| {
                v.tags_dialog(window, cx);
            }))
            .child(btn(p, "合并…", "gp-merge", cx, |v, window, cx| {
                v.merge_dialog(window, cx);
            }))
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .child("合并有冲突时会自动出现在下方『冲突』区（逐块选 ours/theirs/both）。"),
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
                .child("当前筛选下没有文件。ignored 默认隐藏；需要时点上面的『ignored 默认隐藏』。")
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
                                this.diff_title = format!("工作区差异 · {path}");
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
                .unwrap_or_else(|e| format!("无法读取差异：{e:#}"));
            let _ = tx.unbounded_send(text);
        });
        self._task = Some(cx.spawn(async move |this, cx| {
            if let Some(t) = rx.next().await {
                let _ = this.update(cx, |v, cx| {
                    v.diff = if t.trim().is_empty() {
                        "（没有文本差异：可能是二进制文件，或改动在另一侧）".to_string()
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
                    .child("点左边一行文件或一个提交，这里显示差异（+ 绿 / - 红）。"),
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
            Some("扫描中…（rev-list --objects --all；大仓库可能要一会儿）".into());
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
                        Err(e) => v.residue_note = Some(format!("扫描失败：{e}")),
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
            format!(
                "现有文件 {}（{}）",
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
            format!(
                "已删除文件 {}（{}）",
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
            .child(btn(p, "重新扫描", "gp-res-refresh", cx, |v, _, cx| {
                v.scan_residue(cx);
            }));
        if view == ResidueView::Deleted {
            tools = tools
                .child(btn(p, "全选", "gp-res-all", cx, |v, _, cx| {
                    v.residue_checked = v.residue_deleted.iter().map(|f| f.path.clone()).collect();
                    cx.notify();
                }))
                .child(btn(p, "清空", "gp-res-none", cx, |v, _, cx| {
                    v.residue_checked.clear();
                    cx.notify();
                }))
                .child(btn(
                    p,
                    "删除所选（改写历史）…",
                    "gp-res-purge",
                    cx,
                    |v, window, cx| {
                        v.residue_purge_dialog(window, cx);
                    },
                ));
        }
        tools = tools.child(btn(p, "体积窗口", "gp-res-size", cx, |v, _, cx| {
            crate::git_size_view::open(v.repo.clone(), cx);
        }));

        let hint = match view {
            ResidueView::Existing => format!(
                "HEAD 里被跟踪的文件按大小降序；合计 {}。这些文件要留在仓库里，删除/压缩请用『体积』页或 Git LFS。",
                rf_gitops::human_bytes(tracked_bytes)
            ),
            ResidueView::Deleted => format!(
                "历史里出现过、HEAD 已经没有的文件按最大版本大小降序；合计 {}（压缩后约 {}）。勾选后可以彻底删除，真正释放历史体积。",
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
            format!(
                "已选 {} 个 · 最大版本合计 {} · 压缩后约 {} · 历史版本 {} 个",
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
            .child(div().w(px(16.)).flex_shrink_0().child("选"))
            .child(div().flex_1().min_w_0().child("路径（按大小降序）"))
            .child(div().w(px(90.)).flex_shrink_0().child("大小"))
            .child(div().w(px(170.)).flex_shrink_0().child("详情"));

        let empty = (n == 0).then(|| {
            div()
                .p_2()
                .text_xs()
                .text_color(p.text_secondary)
                .child(match view {
                    ResidueView::Existing => "HEAD 里没有文件（空仓库？）".to_string(),
                    ResidueView::Deleted => {
                        "没有历史残留：所有出现过的文件都还在 HEAD 里。".to_string()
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
                    .child("历史残留文件（按大小排序）"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .whitespace_normal()
                    .child("『现有文件』= HEAD 里被跟踪的文件；『已删除文件』= 历史里出现过、HEAD 已经没有的残留。删除残留会重写全部历史（filter-repo / filter-branch），所有提交哈希都会变，强推需要你自己执行。"),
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
                        format!(
                            "{} 个版本 · 磁盘 {}",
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
            self.residue_note = Some("先在『已删除文件』列表里点选要删除的路径".into());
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
            "我已了解风险，执行（需输入 DELETE）",
            Kind::Danger,
            move |value, window, cx| {
                if value.unwrap_or_default().trim() != "DELETE" {
                    return Err("请输入大写 DELETE 才能继续".into());
                }
                let plan = plan.clone();
                let _ = window;
                let _ = this.update(cx, |v, cx| v.execute_plan(plan, cx));
                Ok(())
            },
        );
        prompt::show(
            "删除历史残留（会改写所有提交哈希）",
            Some(format!(
                "将要删除 {} 个路径（最大版本合计 {}，压缩后约 {}，历史版本 {} 个）：\n{}\n\n将要执行的命令：\n{commands}\n\n执行后，所有同事的旧 clone 都需要重新获取。\n强推需要你自己执行（本工具不代执行）：\n{guide}\n\n确认请在上框输入 DELETE。",
                paths.len(),
                rf_gitops::human_bytes(bytes),
                rf_gitops::human_bytes(disk),
                versions,
                preview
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
            RuleKind::Alias => self.rule_alias.clone(),
        }
    }

    fn set_rule_set(&mut self, kind: RuleKind, set: BTreeSet<String>) {
        match kind {
            RuleKind::Ignore => self.rule_ignore = set,
            RuleKind::Hook => self.rule_hook = set,
            RuleKind::Alias => self.rule_alias = set,
        }
    }

    fn rule_file_path(&self, kind: RuleKind) -> PathBuf {
        match kind {
            RuleKind::Ignore => self.repo.join(".gitignore"),
            RuleKind::Hook => ops::precommit_path(&Git::new(), &self.repo),
            RuleKind::Alias => ops::gitconfig_path(),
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
            RuleKind::Ignore => rules::write_gitignore_types(&text, set),
            RuleKind::Hook => rules::write_precommit_types(&text, set),
            RuleKind::Alias => rules::write_alias_types(&text, "addv", set),
        };
        Some((path, text, new_text))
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
            self.rule_note = Some("内容没有变化，未写入".into());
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
                self.rule_note = Some(format!(
                    "已写入 {}\n{}\n（改前备份 {}）",
                    path.display(),
                    diff_summary(old, new),
                    backup.display()
                ));
                self.loaded = false;
                self.reload(cx);
            }
            Err(e) => {
                self.rule_note = Some(format!("写入 {} 失败：{e}", path.display()));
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
                self.rule_note = Some(format!(
                    "{} 不存在，仓库里也没有 myhooks/pre-commit 模板：请先把模板复制到该路径",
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
        let go = Button::new("写入 ~/.gitconfig", Kind::Primary, move |_, _, cx| {
            let (path, old, new) = (path.clone(), old.clone(), new.clone());
            let _ = this.update(cx, |v, cx| v.apply_rule_write(path, &old, &new, cx));
            Ok(())
        });
        prompt::show(
            "生成 5 套平台别名（写前预览）",
            Some(format!(
                "文件：{}\n将写入：{}\n\n差异预览：\n{}\n\n只替换/追加这些别名的行，其它内容不动；写前自动备份 .rf-bak。",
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
        let go = Button::new("添加并写入", Kind::Primary, move |value, _, cx| {
            let raw = value.unwrap_or_default();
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
                return Err("至少输入一个扩展名（不含点，例如 v,xdc）".into());
            }
            if let Some(bad) = types
                .iter()
                .find(|t| !t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '+'))
            {
                return Err(format!("扩展名不合法：{bad}"));
            }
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
            format!("添加类型 · {}", kind.title()),
            Some(format!(
                "写入文件：{file}\n\n输入要放行的扩展名（不含点，逗号或空格分隔，可一次输入多个）。保存后立即写回文件，并留一份 .rf-bak 备份。"
            )),
            Some((String::new(), "例如：v,xdc,bit".into())),
            vec![go, Button::cancel()],
            window,
            cx,
        );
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
                    .child("（还没有类型；点右侧『添加类型』）"),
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
                            .child("+ 添加类型")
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
                            .child("用记事本打开")
                            .on_click(cx.listener(move |v, _, _, cx| {
                                let path = v.rule_file_path(kind);
                                if !path.exists() {
                                    if let Some(parent) = path.parent() {
                                        let _ = rf_win::shell::open(parent);
                                    }
                                    v.rule_note = Some(format!(
                                        "{} 不存在，已打开所在文件夹",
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
                    .child(format!("{} 类 · {path_text}", types.len())),
            )
            .child(chips)
            .into_any_element()
    }

    fn render_rules(&mut self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let summary = self
            .audit
            .as_ref()
            .map(|a| a.summary())
            .unwrap_or_else(|| "尚未读取规则".to_string());
        let consistent = self.audit.as_ref().is_some_and(|a| a.is_consistent());
        let summary_color = if consistent { hsla(0.33, 0.6, 0.42, 1.) } else { p.accent };

        let blocks = vec![
            self.rule_block(p, RuleKind::Ignore, &self.rule_ignore, cx),
            self.rule_block(p, RuleKind::Hook, &self.rule_hook, cx),
            self.rule_block(p, RuleKind::Alias, &self.rule_alias, cx),
        ];

        let mut view = v_flex()
            .gap_2()
            .size_full()
            .child(div().text_sm().text_color(summary_color).child(summary))
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .whitespace_normal()
                    .child("三者是纵深防御，不是三选一：.gitignore 管『看不见』；addv 管『加得快』；pre-commit 管『加错了也提交不上去』。任一层单独使用都会漏，三处必须使用同一份类型集。"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .whitespace_normal()
                    .child("下面每块可直接增删类型：改完立即写回文件，并留一份 .rf-bak 改前备份。pre-commit 未安装时，用仓库里的 myhooks/pre-commit 作为模板安装；~/.gitconfig 不存在时会新建 [alias] 段。"),
            );
        if let Some(note) = &self.rule_note {
            view = view.child(div().text_xs().text_color(p.accent).whitespace_normal().child(note.clone()));
        }
        view.child(
            h_flex()
                .gap_2()
                .items_center()
                .child(btn(p, "一键生成 5 套平台别名…", "gp-rule-aliases", cx, |v, window, cx| {
                    v.generate_all_aliases(window, cx);
                }))
                .child(
                    div()
                        .text_xs()
                        .text_color(p.text_secondary)
                        .child("按预置类型集写入 addxilinx / addgaoyun / addjingwei / addother / adddoc（先预览差异再写）"),
                ),
        )
        .child(
            v_flex()
                .id("gp-rules")
                .flex_1()
                .min_h_0()
                .gap_2()
                .overflow_y_scroll()
                .scrollbar_width(px(10.))
                .children(blocks),
        )
    }

    fn render_backup(&mut self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let dirs = if self.backup_dirs.is_empty() {
            "（未选择）".to_string()
        } else {
            self.backup_dirs
                .iter()
                .map(|d| d.display().to_string())
                .collect::<Vec<_>>()
                .join("；")
        };
        let archives = if self.backup_archives.is_empty() {
            "（未选择）".to_string()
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
        let card = self.backup_precheck.as_ref().map(|pc| {
            let mut lines = Vec::new();
            lines.push(format!(
                "1. 待上传文件 {} 个 / {}（{} 字节）",
                pc.files,
                rf_gitops::human_bytes(pc.bytes),
                pc.bytes
            ));
            lines.push(format!(
                "2. 白名单过滤：应上传 {} 个，被忽略 {} 个",
                pc.upload, pc.ignored
            ));
            for (why, n) in &pc.ignored_top {
                lines.push(format!("   · {why} → {n} 个文件"));
            }
            if extracted.is_empty() {
                lines.push("3. 压缩包：未选择压缩包（支持 zip / 7z / rar / tar / tar.gz）".to_string());
            } else {
                lines.push("3. 解压清单：".to_string());
                for a in &extracted {
                    lines.push(format!(
                        "   · {} 原 {} → 解压后 {}（{} 个文件，耗时 {} ms）",
                        a.name,
                        rf_gitops::human_bytes(a.original),
                        rf_gitops::human_bytes(a.bytes),
                        a.files,
                        a.elapsed_ms
                    ));
                }
            }
            lines.push(if pc.big.is_empty() {
                "4. 大文件：无 >50 MB 的单文件".to_string()
            } else {
                format!(
                    "4. 大文件：{} 个 >50 MB，请改用 Git LFS 或不入库",
                    pc.big.len()
                )
            });
            for (path, size) in pc.big.iter().take(10) {
                lines.push(format!("   · {path}  {}", rf_gitops::human_bytes(*size)));
            }
            lines.push(format!(
                "5. 预计新增历史占用：{} ~ {}（按本仓库实测压缩比估算，非精确值）",
                rf_gitops::human_bytes(pc.estimate.0),
                rf_gitops::human_bytes(pc.estimate.1)
            ));
            lines.push(format!(
                "6. 目标 {} · 分支 {} · tag {} · 命令：",
                pc.target, pc.branch, pc.tag
            ));
            lines.push(format!(
                "   · 执行前先把源目录复制到 {}/（复制失败则不执行任何 git 命令）",
                pc.target
            ));
            for c in &pc.commands {
                lines.push(format!("   $ {c}"));
            }
            lines.push(match &temp {
                Some(t) => format!(
                    "7. 临时目录：{}（解压后占用 {}）——执行完成或再次预检时自动删除，日志保留",
                    t.display(),
                    rf_gitops::human_bytes(temp_bytes)
                ),
                None => "7. 临时目录：未创建（未选择压缩包时不需要）".to_string(),
            });
            if !pc.strong.is_empty() {
                lines.push(format!("⚠ 强确认：{}", pc.strong.join("；")));
            }
            lines.join("\n")
        });

        let tools = h_flex()
            .gap_2()
            .items_center()
            .child(btn(p, "选择源目录…", "gp-bk-pick", cx, |v, _, cx| {
                v.pick_backup_dir(cx);
            }))
            .child(btn(p, "选择压缩包…", "gp-bk-archive", cx, |v, _, cx| {
                v.pick_backup_archive(cx);
            }))
            .child(btn(p, "预检", "gp-bk-precheck", cx, |v, window, cx| {
                v.run_backup_precheck(window, cx);
            }))
            .child(btn(p, "执行备份", "gp-bk-run", cx, |v, window, cx| {
                v.run_backup(window, cx);
            }));

        let tools2 = h_flex()
            .gap_2()
            .items_center()
            .child(btn(p, "撤销上一次本地提交（保留暂存）", "gp-undo-commit", cx, |v, window, cx| {
                let plan = ops::plan_reset_soft();
                v.run(plan, window, cx);
            }))
            .child(btn(p, "导出备份日志…", "gp-bk-log-export", cx, |v, _, cx| {
                v.export_backup_log(cx);
            }))
            .child(btn(p, "打开日志文件夹", "gp-bk-log-open", cx, |_, _, _| {
                if let Some(dir) = backup_log_path().parent() {
                    let _ = std::fs::create_dir_all(dir);
                    let _ = rf_win::shell::open(dir);
                }
            }));

        let tools3 = h_flex()
            .gap_2()
            .items_center()
            .child(btn(p, "查看最近日志", "gp-bk-log-view", cx, |v, _, cx| {
                v.view_backup_log(false, cx);
            }))
            .child(btn(p, "仅看失败", "gp-bk-log-fail", cx, |v, _, cx| {
                v.view_backup_log(true, cx);
            }))
            .child(btn(p, "立即清理临时目录", "gp-bk-clean", cx, |v, _, cx| {
                v.cleanup_temp(cx);
            }))
            .child(btn(p, "阈值…", "gp-bk-limits", cx, |v, window, cx| {
                v.limits_dialog(window, cx);
            }))
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .child(format!(
                        "当前阈值：单文件 >{} MB · 文件数 >{} · 总量 >{} MB",
                        self.backup_limits.big_file / (1024 * 1024),
                        self.backup_limits.strong_files,
                        self.backup_limits.strong_bytes / (1024 * 1024)
                    )),
            );

        let mut view = v_flex()
            .gap_2()
            .size_full()
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .child(format!("源目录：{dirs}")),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .whitespace_normal()
                    .child(format!("压缩包：{archives}（zip / 7z / rar / tar / tar.gz；预检时解压到临时目录）")),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .child(format!(
                        "目标子目录：{} · 提交信息『备份: <工程名> <日期>』 · tag『bak-YYYYMMDD-HHmm-<工程名>』",
                        if self.backup_target.is_empty() {
                            "（未设定）".to_string()
                        } else {
                            self.backup_target.clone()
                        }
                    )),
            )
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
                .child("预检会输出一张固定 7 项的确认卡片（文件数与字节、白名单过滤与 Top10 忽略原因、压缩包解压清单、大文件、预计历史区间、目标/分支/tag/命令、临时目录）。预检不修改仓库。触发强确认时会要求手输 UPLOAD。"),
        };
        view.child(body)
    }

    fn render_cleanup(&mut self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let sim_text = self.purge_sim.as_ref().map(|s| {
            format!(
                "路径：{}\n涉及提交：{}\n唯一 blob：{} 个\n未压缩内容：{}（{} 字节）\n压缩后磁盘：{}（可回收量级）",
                if s.path.is_empty() { "（整个仓库）" } else { &s.path },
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
                    .child("按历史占用彻底删除某些提交"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .whitespace_normal()
                    .child("Git 没有『删除某个目录的历史』的原生命令，只能重写全部历史（filter-repo / filter-branch），因此每个提交的哈希都会变。本页先模拟（不改仓库），确认后依次执行：bundle 全量备份 → 重写 → reflog 过期 → gc 回收。强推只给命令，不代执行。"),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(btn(p, "选择路径…", "gp-purge-pick", cx, |v, _, cx| {
                        v.pick_purge_path(cx);
                    }))
                    .child(btn(p, "模拟（不改仓库）", "gp-purge-sim", cx, |v, window, cx| {
                        v.simulate_purge(window, cx);
                    }))
                    .child(btn(p, "执行清理…", "gp-purge-run", cx, |v, window, cx| {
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
                                "（未选择路径）".to_string()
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
                            "先选择路径，再点『模拟』：会显示涉及多少提交、多少唯一 blob、能回收多少字节。".to_string()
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
                    .child(format!("冲突：{} 个文件", files.len())),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_secondary)
                    .child("逐块选 ours / theirs / both，保存后自动 git add；全部解决完再提交。"),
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
                    .child(format!("…还有 {} 块未列出", self.conflict_hunks.len() - 30)),
            );
        }

        let bar = h_flex()
            .gap_2()
            .items_center()
            .child(btn(p, "保存并 git add", "gp-cf-save", cx, |v, window, cx| {
                match v.write_conflict_file() {
                    Some(path) => {
                        v.output = format!("已写入 {path} 的冲突解决结果，准备 git add");
                        let plan = ops::plan_add(std::slice::from_ref(&path));
                        v.run(plan, window, cx);
                    }
                    None => {
                        v.output = "无法写入冲突文件（文件可能已被移动）".into();
                        cx.notify();
                    }
                }
            }))
            .child(btn(p, "全部取 ours", "gp-cf-all-ours", cx, |v, _, cx| {
                v.conflict_takes = vec![ops::Take::Ours; v.conflict_hunks.len()];
                cx.notify();
            }))
            .child(btn(p, "全部取 theirs", "gp-cf-all-theirs", cx, |v, _, cx| {
                v.conflict_takes = vec![ops::Take::Theirs; v.conflict_hunks.len()];
                cx.notify();
            }))
            .child(btn(p, "整份取 ours（git checkout --ours）", "gp-cf-checkout-ours", cx, |v, window, cx| {
                if let Some(path) = v.conflict_files.get(v.conflict_sel).cloned() {
                    let plan = ops::Plan::new("整份取 ours", Danger::Normal)
                        .affect(format!("{path} → 我方版本"))
                        .cmd(ops::Cmd::new(
                            ["checkout", "--ours", "--", path.as_str()],
                            "用我方版本覆盖工作区文件",
                        ));
                    v.run(plan, window, cx);
                }
            }))
            .child(btn(p, "整份取 theirs（git checkout --theirs）", "gp-cf-checkout-theirs", cx, |v, window, cx| {
                if let Some(path) = v.conflict_files.get(v.conflict_sel).cloned() {
                    let plan = ops::Plan::new("整份取 theirs", Danger::Normal)
                        .affect(format!("{path} → 对方版本"))
                        .cmd(ops::Cmd::new(
                            ["checkout", "--theirs", "--", path.as_str()],
                            "用对方版本覆盖工作区文件",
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
            vec!["（没有储藏）".into()]
        } else {
            list.iter().take(10).map(|s| s.as_str().into()).collect()
        };
        let selected = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let (sel, this) = (selected.clone(), cx.entity().downgrade());

        let push = Button::new("储藏当前改动", Kind::Primary, {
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
        let pop = Button::new("恢复所选储藏", Kind::Normal, {
            let this = this.clone();
            move |_, _, cx| {
                let ix = sel.get();
                if ix >= count {
                    return Err("没有可恢复的储藏".into());
                }
                let plan = ops::plan_stash_pop(ix);
                let _ = this.update(cx, |v, cx| v.execute_plan(plan, cx));
                Ok(())
            }
        });
        prompt::show_with(
            "储藏（stash）",
            Some(format!(
                "现有 {count} 条储藏。\n命令：git stash push -m <说明> / git stash pop stash@{{N}}\n\n输入框填『储藏说明』（留空则用 WIP + 时间）；下面选一条用于恢复。"
            )),
            Some((String::new(), "说明（可选）".into())),
            vec![prompt::Choice {
                label: "选择要恢复的储藏".into(),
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
            vec!["（没有 tag）".into()]
        } else {
            names.iter().map(|s| s.as_str().into()).collect()
        };
        let selected = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let (sel, this) = (selected.clone(), cx.entity().downgrade());

        let create = Button::new("创建 tag（在 HEAD 上）", Kind::Primary, {
            let this = this.clone();
            move |value, _, cx| {
                let name = value.unwrap_or_default().trim().to_string();
                if name.is_empty() {
                    return Err("先输入 tag 名称（建议 bak-YYYYMMDD-HHmm-工程名）".into());
                }
                let plan = ops::plan_tag_create(&name, "");
                let _ = this.update(cx, |v, cx| v.execute_plan(plan, cx));
                Ok(())
            }
        });
        let push = Button::new("推送所选 tag", Kind::Normal, {
            let this = this.clone();
            let names = names.clone();
            move |_, _, cx| {
                let Some(name) = names.get(sel.get()).cloned() else {
                    return Err("没有可推送的 tag".into());
                };
                let plan = ops::plan_tag_push(&name);
                let _ = this.update(cx, |v, cx| v.execute_plan(plan, cx));
                Ok(())
            }
        });
        prompt::show_with(
            "标签（tag）",
            Some(format!(
                "现有 {count} 个 tag（下面列出最近 20 个）。\n命令：git tag <名称> / git push origin <tag>\n\n输入框填新 tag 名称，用于创建。"
            )),
            Some((String::new(), "新 tag 名称，例如 bak-20261216-1530-PRJ".into())),
            vec![prompt::Choice {
                label: "已有 tag".into(),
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
            vec!["（没有其它本地分支）".into()]
        } else {
            names.iter().take(20).map(|s| s.as_str().into()).collect()
        };
        let selected = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let mode = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let (sel, msel, this) = (selected.clone(), mode.clone(), cx.entity().downgrade());
        let names2 = names.clone();

        let go = Button::new("合并到当前分支", Kind::Primary, {
            let this = this.clone();
            move |_, _, cx| {
                let Some(name) = names2.get(sel.get()).cloned() else {
                    return Err("先选一个源分支".into());
                };
                let plan = ops::plan_merge(&name, msel.get() == 0);
                let _ = this.update(cx, |v, cx| v.execute_plan(plan, cx));
                Ok(())
            }
        });
        prompt::show_with(
            "合并分支",
            Some(format!(
                "当前分支：{}。只合并到当前分支，不切换。\n命令：git merge --no-edit [--ff-only] <分支>\n\n有冲突时不会自动提交，冲突会出现在状态页的『冲突』区，逐块选 ours/theirs/both 后 add + 提交。",
                if self.branch.is_empty() { "（无）" } else { &self.branch }
            )),
            None,
            vec![
                prompt::Choice {
                    label: "源分支".into(),
                    options,
                    selected,
                },
                prompt::Choice {
                    label: "合并方式".into(),
                    options: vec![
                        "仅快进（更安全）".into(),
                        "普通合并（无冲突自动完成）".into(),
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
            .filter(|e| !e.kind.is_uncommitted() && e.kind != EntryKind::Ignored)
            .map(|e| e.path.clone())
            .collect();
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
                    format!(
                        "钩子预检：pre-commit 已安装（允许 {} 类），暂存区 {} 个文件都会被放行。",
                        h.allowed.len(),
                        h.staged.len()
                    )
                } else {
                    format!(
                        "钩子预检：pre-commit 将拒绝 {} 个文件：{}",
                        h.rejected.len(),
                        h.rejected.iter().take(5).cloned().collect::<Vec<_>>().join("、")
                    )
                }
            }
            Some(h) if h.installed => {
                "钩子预检：pre-commit 已安装，但没能解析出 allowed_extensions，无法静态预判。".to_string()
            }
            _ => "钩子预检：本仓库没有安装 pre-commit，提交不会被扩展名拦截。".to_string(),
        };

        // 加入方式：默认「当前文件夹全部改动」，可切换 addv 或某个平台类型集。
        // 两行选项，避免一行塞八个分段按钮被对话框裁掉。
        let row1 = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let row2 = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let addv = modes.first().cloned();
        let platforms: Vec<ops::AddMode> = modes.iter().skip(1).cloned().collect();
        let mut platform_options: Vec<SharedString> = vec!["不切换".into()];
        for m in &platforms {
            platform_options.push(mode_short(&m.name).into());
        }
        let preview = "将执行（按所选组合）：\n· 当前文件夹全部改动：git add -- .\n· 勾选的文件：git add -- <勾选路径>\n· addv：git add -- \"*.v\" \"*.sv\" …（全部类型集）\n· 平台类型集：git add -- 该集合的 *.扩展名\n然后：git commit -m \"<提交说明>\"\n\n勾选框只对『勾选的文件』生效（默认全选，最多列出 60 个）；选了平台类型集时以它为准。";
        let (s1, s2) = (row1.clone(), row2.clone());
        let platforms2 = platforms.clone();
        let addv2 = addv.clone();

        let this = cx.entity().downgrade();
        let run = Button::new("提交", Kind::Primary, {
            let this = this.clone();
            move |value, window, cx| {
                let msg = value.unwrap_or_default().trim().to_string();
                if msg.is_empty() {
                    return Err("提交说明不能为空（模板：范围: 动作 + 结果）".into());
                }
                let add = match s2.get().checked_sub(1).and_then(|i| platforms2.get(i)) {
                    Some(m) => ops::AddSpec::Types(m.types.clone()),
                    None => match s1.get() {
                        0 => ops::AddSpec::All,
                        1 => ops::AddSpec::Paths(
                            file_list
                                .iter()
                                .zip(rcs.iter())
                                .filter(|(_, on)| on.get())
                                .map(|(f, _)| f.clone())
                                .collect(),
                        ),
                        _ => match &addv2 {
                            Some(m) => ops::AddSpec::Types(m.types.clone()),
                            None => ops::AddSpec::All,
                        },
                    },
                };
                let plan = ops::plan_commit_with(&add, &msg, false);
                let _ = window;
                let _ = this.update(cx, |v, cx| v.execute_plan(plan, cx));
                Ok(())
            }
        });
        let no_verify = Button::new("--no-verify 提交", Kind::Normal, {
            let this = this.clone();
            move |value, window, cx| {
                let msg = value.unwrap_or_default().trim().to_string();
                if msg.is_empty() {
                    return Err("跳过钩子必须在提交说明里写明原因".into());
                }
                let msg = format!("{msg}\n\n(no-verify: 已确认跳过 pre-commit)");
                let plan = ops::plan_commit_with(&ops::AddSpec::All, &msg, true);
                let _ = window;
                let _ = this.update(cx, |v, cx| v.execute_plan(plan, cx));
                Ok(())
            }
        });

        prompt::show_with_checks(
            format!("提交更改 · {} 个文件", files.len()),
            Some(format!(
                "{hint}\n\n{preview}\n\n勾选框只对『勾选的文件』这一方式生效（默认全选，最多列出 60 个）。"
            )),
            vec![
                prompt::Choice {
                    label: "加入方式".into(),
                    options: vec![
                        "当前文件夹全部改动".into(),
                        "勾选的文件".into(),
                        "addv（全部类型集）".into(),
                    ],
                    selected: row1,
                },
                prompt::Choice {
                    label: "平台类型集".into(),
                    options: platform_options,
                    selected: row2,
                },
            ],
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
                "选择要备份的工程目录",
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
                v.backup_note = Some(format!("已选择：{}", dir.display()));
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
                "选择要上传的压缩包",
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
                v.backup_note = Some(format!(
                    "已选择压缩包：{}（预检时会解压到临时目录）",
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
            self.output = "还没有备份日志：先做一次预检或执行一次备份".into();
            cx.notify();
            return;
        }
        let (tx, rx) = futures::channel::oneshot::channel::<Option<PathBuf>>();
        rf_win::sta::run(move |owner| {
            let _ = tx.send(rf_win::dialogs::pick(
                owner,
                "导出备份日志",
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
                    Ok(_) => format!("备份日志已导出：{}（{} 字节）", dest.display(), std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0)),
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
                self.backup_note = Some(format!("已删除临时目录：{}", dir.display()));
                append_backup_log(&format!(
                    "{{\"ts\":\"{}\",\"event\":\"cleanup\",\"dir\":\"{}\"}}",
                    stamp_now(),
                    json_escape(&dir.display().to_string())
                ));
            }
            None => self.backup_note = Some("当前没有临时目录".into()),
        }
        cx.notify();
    }

    /// 把备份日志尾部放进输出面板；`failures_only` 只看失败/强确认记录。
    fn view_backup_log(&mut self, failures_only: bool, cx: &mut Context<Self>) {
        let path = backup_log_path();
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        if text.trim().is_empty() {
            self.output_title = "备份日志".into();
            self.output = format!("日志为空：{}", path.display());
            cx.notify();
            return;
        }
        let lines: Vec<&str> = text
            .lines()
            .filter(|l| !failures_only || l.contains("\"ok\":false") || l.contains("\"event\":\"error\""))
            .collect();
        let tail: Vec<&str> = lines.iter().rev().take(60).rev().copied().collect();
        self.output_title = if failures_only {
            "备份日志 · 仅失败".into()
        } else {
            "备份日志 · 最近 60 条".into()
        };
        self.output = format!(
            "{}\n（共 {} 条记录，路径 {}）",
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
        let go = Button::new("保存阈值", Kind::Primary, move |value, _, cx| {
            let raw = value.unwrap_or_default();
            let parts: Vec<&str> = raw.split(',').map(|s| s.trim()).collect();
            if parts.len() != 3 {
                return Err("格式：大文件MB,强确认文件数,强确认总量MB（例如 50,2000,500）".into());
            }
            let parse = |s: &str| s.parse::<u64>().map_err(|_| format!("不是数字：{s}"));
            let big = parse(parts[0])?;
            let files = parse(parts[1])?;
            let total = parse(parts[2])?;
            if big == 0 || files == 0 || total == 0 {
                return Err("三个阈值都必须大于 0".into());
            }
            let limits = ops::Limits {
                big_file: big * 1024 * 1024,
                strong_files: files,
                strong_bytes: total * 1024 * 1024,
            };
            save_limits(&limits);
            let _ = this.update(cx, |v, cx| {
                v.backup_limits = limits;
                v.backup_note = Some(format!(
                    "阈值已保存：单文件 >{big} MB · 文件数 >{files} · 总量 >{total} MB 触发强确认"
                ));
                cx.notify();
            });
            Ok(())
        });
        prompt::show(
            "预检阈值",
            Some("触发强确认（需手输 UPLOAD）的条件；按顺序输入三个数，逗号分隔。".to_string()),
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
                "选择要从全部历史中删除的目录",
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

    fn run_backup_precheck(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.backup_dirs.is_empty() && self.backup_archives.is_empty() {
            self.backup_note = Some("先选择源目录或压缩包".into());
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
        let branch = if self.branch.is_empty() {
            "main".into()
        } else {
            self.branch.clone()
        };
        let tag = format!("bak-{}-{}", stamp_now(), target);
        self.backup_note = Some(if archives.is_empty() {
            "预检中…".to_string()
        } else {
            "预检中…（先把压缩包解压到临时目录）".to_string()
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
                    let _ = tx.unbounded_send(Err(format!("创建临时目录失败：{e}")));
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
                        let _ = tx.unbounded_send(Err(format!(
                            "解压 {} 失败：{e:#}",
                            a.display()
                        )));
                        return;
                    }
                    let (files, bytes) = dir_stats(&dest);
                    let original = std::fs::metadata(a).map(|m| m.len()).unwrap_or(0);
                    infos.push(ArchiveInfo {
                        name,
                        original,
                        files,
                        bytes,
                        elapsed_ms: started.elapsed().as_millis(),
                    });
                    sources.push((
                        dest,
                        a.file_stem()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_else(|| "archive".into()),
                    ));
                }
                temp_root = Some(root);
            }
            let r = ops::precheck_backup_with(&git, &repo, &sources, &target, &branch, &tag, &limits)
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
                                "{{\"ts\":\"{}\",\"event\":\"precheck\",\"repo\":\"{}\",\"target\":\"{}\",\"tag\":\"{}\",\"files\":{},\"bytes\":{},\"ignored\":{},\"archives\":{}}}",
                                stamp_now(),
                                json_escape(&v.repo.display().to_string()),
                                json_escape(&pc.target),
                                json_escape(&pc.tag),
                                pc.files,
                                pc.bytes,
                                pc.ignored,
                                infos.len()
                            ));
                            v.backup_note = Some(format!(
                                "预检完成：tag 将是 {}{}",
                                pc.tag,
                                if infos.is_empty() {
                                    String::new()
                                } else {
                                    format!("；已解压 {} 个压缩包", infos.len())
                                }
                            ));
                            v.backup_precheck = Some(pc);
                            v.backup_extracted = infos;
                            v.backup_temp = temp;
                            v.backup_sources = sources;
                        }
                        Err(e) => v.backup_note = Some(format!("预检失败：{e}")),
                    }
                    cx.notify();
                });
            }
        }));
    }

    fn run_backup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pc) = self.backup_precheck.clone() else {
            self.backup_note = Some("先做预检".into());
            cx.notify();
            return;
        };
        let target = pc.target.clone();
        let tag = pc.tag.clone();
        let branch = pc.branch.clone();
        let message = format!("备份: {target} {}", stamp_now());
        let plan = ops::plan_backup(&target, &message, &tag, &branch);
        // 全链路：先把源（含临时解压目录）复制进仓库，再执行 add → commit → tag → push
        self.pending_copy = Some((self.repo.clone(), self.backup_sources.clone(), target.clone()));
        if pc.strong.is_empty() {
            self.run(plan, window, cx);
            return;
        }
        let this = cx.entity().downgrade();
        let warn = pc.strong.join("；");
        let go = Button::new("继续（需在上框输入 UPLOAD）", Kind::Danger, move |value, window, cx| {
            if value.unwrap_or_default().trim() != "UPLOAD" {
                return Err("请输入大写 UPLOAD 才能继续".into());
            }
            let plan = plan.clone();
            let _ = window;
            let _ = this.update(cx, |v, cx| v.execute_plan(plan, cx));
            Ok(())
        });
        prompt::show(
            "强确认",
            Some(format!(
                "触发条件：{warn}\n\n这会一次上传 {} 个文件、{}，且写入历史后不可撤回。\n确认请在上框输入 UPLOAD。",
                pc.files,
                rf_gitops::human_bytes(pc.bytes)
            )),
            Some((String::new(), "UPLOAD".into())),
            vec![go, Button::cancel()],
            window,
            cx,
        );
    }

    fn simulate_purge(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.purge_path.is_empty() {
            self.purge_note = Some("先选择路径".into());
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
                        Err(e) => v.purge_note = Some(format!("模拟失败：{e}")),
                    }
                    cx.notify();
                });
            }
        }));
    }

    fn purge_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.purge_path.is_empty() {
            self.purge_note = Some("先选择要清理的路径".into());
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
        let go = Button::new("我已了解风险，执行（需输入 DELETE）", Kind::Danger, move |value, window, cx| {
            if value.unwrap_or_default().trim() != "DELETE" {
                return Err("请输入大写 DELETE 才能继续".into());
            }
            let plan = plan.clone();
            let _ = window;
            let _ = this.update(cx, |v, cx| v.execute_plan(plan, cx));
            Ok(())
        });
        prompt::show(
            "从全部历史中删除（会改写所有提交哈希）",
            Some(format!(
                "将要执行的命令：\n{commands}\n\n执行后，所有同事的旧 clone 都需要重新获取。\n强推需要你自己执行（本工具不代执行）：\n{guide}\n\n确认请在上框输入 DELETE。"
            )),
            Some((String::new(), "DELETE".into())),
            vec![go, Button::cancel()],
            window,
            cx,
        );
    }
}

/// 平台别名在对话框里的短名（完整说明在类型集预览里）。
fn mode_short(alias: &str) -> &'static str {
    match alias {
        "addxilinx" => "Xilinx",
        "addgaoyun" => "高云",
        "addjingwei" => "京微",
        "addother" => "其它",
        "adddoc" => "文档",
        _ => "其它",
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
        parts.push(format!("{} 个未入库", c.uncommitted()));
    }
    if c.modified > 0 {
        parts.push(format!("{} 个已修改", c.modified));
    }
    if c.staged > 0 {
        parts.push(format!("{} 个已暂存", c.staged));
    }
    if c.deleted > 0 {
        parts.push(format!("{} 个已删除", c.deleted));
    }
    if c.renamed > 0 {
        parts.push(format!("{} 个重命名", c.renamed));
    }
    if c.conflicted > 0 {
        parts.push(format!("{} 个冲突", c.conflicted));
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
        return "（无行级变化）".to_string();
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
                            .child("Git 操作面板"),
                    ),
            )
            .child(div().flex_1().min_h_0().child(self.view.clone()))
            .children(crate::prompt::current(window, cx))
    }
}

pub fn open(repo: PathBuf, cx: &mut App) {
    let bounds = WindowBounds::centered(size(px(1280.), px(860.)), cx);
    let options = WindowOptions {
        window_bounds: Some(bounds),
        window_min_size: Some(size(px(900.), px(560.))),
        window_background: crate::theme::cleartype_material(WindowBackgroundAppearance::MicaBackdrop),
        ..gpui_kit::component::TitleBar::window_options()
    };
    match cx.open_window(options, move |window, cx| {
        window.set_window_title("Git 操作面板");
        let repo = repo.clone();
        let view = cx.new(move |cx| GitPanel::new(repo, cx));
        cx.new(|_| GitPanelWindow { view })
    }) {
        Ok(_) => {}
        Err(e) => log::warn!("git panel window: {e:#}"),
    }
}
