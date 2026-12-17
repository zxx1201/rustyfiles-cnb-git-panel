//! 写操作计划引擎（规格 §3）。
//!
//! 设计只有一条硬规则：**任何写操作都先产出 [`Plan`]**——完整命令、影响范围、危险级别，
//! 由 UI 展示并等用户确认；确认后 [`execute`] 逐步执行，原样保留每步的 stdout / stderr。
//! 这样界面上看到的命令一定等于真正执行的命令，用户也可以直接复制到终端复算。
//!
//! 另外两类辅助：
//! - [`explain`]：把 Git 的英文报错翻译成"哪里错了 + 下一步做什么"（钩子 / 令牌 / 非快进 /
//!   文件占用 / index.lock / 网络）。
//! - [`precheck_hook`]：提交前按 `pre-commit` 的类型集检查暂存区，提前告诉用户哪些文件会被拦。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result};

use crate::run::Git;
use crate::status::{self, EntryKind};

/// 一条 git 命令（不含可执行文件名与 `-C`，展示时补上）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cmd {
    pub args: Vec<String>,
    /// 这一步在做什么（中文，给确认卡片用）。
    pub note: String,
    /// 失败是否允许继续（例如"顺手 fetch"失败不该拦住 push）。
    pub optional: bool,
}

impl Cmd {
    pub fn new(args: impl IntoIterator<Item = impl Into<String>>, note: &str) -> Self {
        Self {
            args: args.into_iter().map(Into::into).collect(),
            note: note.to_string(),
            optional: false,
        }
    }

    pub fn optional(mut self) -> Self {
        self.optional = true;
        self
    }

    /// 可复制到终端的原文。
    pub fn display(&self) -> String {
        let mut out = String::from("git");
        for a in &self.args {
            out.push(' ');
            out.push_str(&quote(a));
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Danger {
    /// 只动暂存区 / 工作区，可恢复。
    Normal,
    /// 会丢工作区内容或改写历史，必须二次确认。
    Destructive,
}

/// 一次写操作的完整计划。
#[derive(Debug, Clone)]
pub struct Plan {
    pub title: String,
    pub danger: Danger,
    /// 影响范围：哪些文件 / 分支 / tag / 远程。
    pub affects: Vec<String>,
    pub commands: Vec<Cmd>,
}

impl Plan {
    pub fn new(title: impl Into<String>, danger: Danger) -> Self {
        Self {
            title: title.into(),
            danger,
            affects: Vec::new(),
            commands: Vec::new(),
        }
    }

    pub fn affect(mut self, line: impl Into<String>) -> Self {
        self.affects.push(line.into());
        self
    }

    pub fn cmd(mut self, c: Cmd) -> Self {
        self.commands.push(c);
        self
    }

    /// 逐条列出的命令文本（确认卡片第 6 项）。
    pub fn commands_text(&self) -> String {
        self.commands
            .iter()
            .map(|c| c.display())
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn affects_text(&self) -> String {
        self.affects.join("；")
    }
}

#[derive(Debug, Clone)]
pub struct StepResult {
    pub command: String,
    pub note: String,
    pub ok: bool,
    pub skipped: bool,
    pub stdout: String,
    pub stderr: String,
    pub elapsed_ms: u128,
}

#[derive(Debug, Clone, Default)]
pub struct RunResult {
    pub steps: Vec<StepResult>,
    /// 失败那一步的下标；`None` 表示全部成功。
    pub failed_at: Option<usize>,
}

impl RunResult {
    pub fn ok(&self) -> bool {
        self.failed_at.is_none()
    }

    /// 失败命令的原文（规格 §5.3 要求展示）。
    pub fn failed_command(&self) -> Option<&StepResult> {
        self.failed_at.and_then(|i| self.steps.get(i))
    }

    /// 供 UI 日志面板直接显示的多行文本。
    pub fn report(&self) -> String {
        let mut out = String::new();
        for s in &self.steps {
            out.push_str(&format!("$ {}\n", s.command));
            if s.skipped {
                out.push_str("（跳过）\n\n");
                continue;
            }
            if !s.stdout.trim().is_empty() {
                out.push_str(s.stdout.trim_end());
                out.push('\n');
            }
            if !s.stderr.trim().is_empty() {
                out.push_str(s.stderr.trim_end());
                out.push('\n');
            }
            out.push_str(&format!(
                "[{}] {} ms\n\n",
                if s.ok { "成功" } else { "失败" },
                s.elapsed_ms
            ));
        }
        out
    }
}

/// 逐步执行；`progress` 每开始一步回调一次（命令行原文）。
pub fn execute(git: &Git, repo: &Path, plan: &Plan, progress: &mut dyn FnMut(&str)) -> RunResult {
    let mut result = RunResult::default();
    for (i, c) in plan.commands.iter().enumerate() {
        let args: Vec<&str> = c.args.iter().map(String::as_str).collect();
        progress(&format!("$ {}", c.display()));
        let started = Instant::now();
        let (ok, stdout, stderr) = match git.run(repo, &args) {
            Ok(out) => (
                out.status.success(),
                String::from_utf8_lossy(&out.stdout).to_string(),
                String::from_utf8_lossy(&out.stderr).to_string(),
            ),
            Err(e) => (false, String::new(), format!("{e:#}")),
        };
        result.steps.push(StepResult {
            command: c.display(),
            note: c.note.clone(),
            ok,
            skipped: false,
            stdout,
            stderr,
            elapsed_ms: started.elapsed().as_millis(),
        });
        if !ok && !c.optional {
            result.failed_at = Some(i);
            break;
        }
    }
    result
}

// ---------------------------------------------------------------- 错误翻译

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Advice {
    /// 一句话说清发生了什么。
    pub headline: String,
    /// 下一步可做的动作（按推荐顺序）。
    pub next: Vec<String>,
}

/// 把 stderr / stdout 翻译成可操作的人话；无法识别时返回 `None`（由 UI 原样显示）。
pub fn explain(stderr: &str, stdout: &str) -> Option<Advice> {
    let all = format!("{stderr}\n{stdout}");
    let low = all.to_lowercase();

    if low.contains("pre-commit") && (low.contains("hook") || low.contains("declined")) {
        let mut rejected = Vec::new();
        for line in all.lines() {
            let l = line.trim();
            if (l.starts_with("- ") || l.starts_with("✗ ") || l.starts_with("x "))
                && l.len() > 2
            {
                rejected.push(l[2..].trim().to_string());
            }
        }
        let mut next = Vec::new();
        if !rejected.is_empty() {
            next.push(format!("被拒文件：{}", rejected.join("、")));
        }
        next.push("把这些文件移出暂存区后重试（默认做法）".into());
        next.push("确实要提交时用 --no-verify 跳过钩子，并在提交说明里写明原因".into());
        return Some(Advice {
            headline: "pre-commit 钩子拦截了这次提交：暂存区里有白名单之外的扩展名。".into(),
            next,
        });
    }
    if low.contains("pre-receive hook declined") || low.contains("remote rejected") {
        return Some(Advice {
            headline: "远端钩子拒绝了这次推送。".into(),
            next: vec![
                "看下面 stderr 里远端给出的规则说明（常见：单文件超限、分支保护）".into(),
                "改用 Git LFS 或把大文件移出版本库后重新提交".into(),
            ],
        });
    }
    if low.contains("authentication failed")
        || low.contains("could not read username")
        || low.contains("invalid username or password")
        || low.contains("permission denied (publickey)")
        || low.contains("403 forbidden")
        || low.contains("terminal prompts disabled")
    {
        return Some(Advice {
            headline: "认证失败：令牌过期/缺失，或本机没有该仓库权限。".into(),
            next: vec![
                "在 CNB 个人设置里重新生成访问令牌".into(),
                "Windows 凭据管理器里删除旧的 git 凭据后重试".into(),
                "确认远程地址是 https 形式（ssh 需要先配好密钥）".into(),
            ],
        });
    }
    if low.contains("non-fast-forward") || low.contains("fetch first") || low.contains("rejected") {
        return Some(Advice {
            headline: "推送被拒：远端有本地没有的提交（非快进）。".into(),
            next: vec![
                "先『拉取』把远端提交合并进来，再推送".into(),
                "确认要覆盖远端时才可以强制推送（本工具不代执行 force push）".into(),
            ],
        });
    }
    if low.contains("index.lock") {
        return Some(Advice {
            headline: "index.lock 冲突：另一个 git 进程正在改这个仓库（或上次异常退出留下锁）。".into(),
            next: vec![
                "关掉其它 Git 客户端 / 终端里的 git 命令后重试".into(),
                "确认没有 git 进程后删除 .git/index.lock 再试".into(),
            ],
        });
    }
    if low.contains("being used by another process")
        || low.contains("permission denied")
        || low.contains("unable to create file")
        || low.contains("cannot open")
    {
        return Some(Advice {
            headline: "文件被占用或无写权限：有程序（编辑器 / 杀毒 / 资源管理器预览）正握着它。".into(),
            next: vec![
                "关掉打开这些文件的程序后重试".into(),
                "确认文件不是只读属性".into(),
            ],
        });
    }
    if low.contains("could not resolve host")
        || low.contains("unable to access")
        || low.contains("connection timed out")
        || low.contains("failed to connect")
        || low.contains("network is unreachable")
        || low.contains("connection reset")
    {
        return Some(Advice {
            headline: "网络不可达：连不上远端。".into(),
            next: vec![
                "检查代理 / VPN 与远程地址是否可访问".into(),
                "稍后重试；只读操作（提交、看历史）不受影响".into(),
            ],
        });
    }
    if low.contains("your local changes would be overwritten")
        || low.contains("please commit your changes or stash them")
    {
        return Some(Advice {
            headline: "本地有未提交改动，Git 拒绝覆盖。".into(),
            next: vec![
                "先提交或『储藏』这些改动".into(),
                "确认不要时用『放弃更改』清掉".into(),
            ],
        });
    }
    if low.contains("not fully merged") {
        return Some(Advice {
            headline: "这个分支有未合并的提交，删除会丢掉它们。".into(),
            next: vec!["确认不需要后选择强制删除".into()],
        });
    }
    None
}

// ---------------------------------------------------------------- 提交前钩子预检

#[derive(Debug, Clone, Default)]
pub struct HookCheck {
    pub installed: bool,
    /// 钩子里解析出了 allowed_extensions（否则只能提示"未解析"）。
    pub parsed: bool,
    pub allowed: BTreeSet<String>,
    pub staged: Vec<String>,
    /// 会被钩子拒绝的暂存文件。
    pub rejected: Vec<String>,
}

/// 读取 `.git/hooks/pre-commit`（含 `core.hooksPath`）并对照暂存区做静态预检。
///
/// 不执行钩子本身：预检要快、要无副作用；真正执行时钩子的输出仍会原样回显。
pub fn precheck_hook(git: &Git, repo: &Path) -> Result<HookCheck> {
    let hook_path = precommit_path(git, repo);
    let installed = hook_path.exists();
    let text = std::fs::read_to_string(&hook_path).unwrap_or_default();
    let allowed = crate::rules::parse_precommit(&text);
    let parsed = !allowed.is_empty();
    let staged = staged_files(git, repo)?;
    let rejected = if parsed {
        staged
            .iter()
            .filter(|f| {
                let ext = ext_of(f);
                !ext.is_empty() && !allowed.contains(&ext)
            })
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    Ok(HookCheck {
        installed,
        parsed,
        allowed,
        staged,
        rejected,
    })
}

/// 暂存区里的文件（新增/修改/重命名，不含删除）。
pub fn staged_files(git: &Git, repo: &Path) -> Result<Vec<String>> {
    let raw = git.bytes(
        repo,
        &[
            "diff",
            "--cached",
            "--name-only",
            "-z",
            "--diff-filter=ACMR",
        ],
    )?;
    Ok(split_z(&raw))
}

fn ext_of(path: &str) -> String {
    Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn split_z(raw: &[u8]) -> Vec<String> {
    raw.split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).to_string())
        .collect()
}

// ---------------------------------------------------------------- 计划构造

pub fn plan_add(paths: &[String]) -> Plan {
    let mut p = Plan::new("加入暂存区", Danger::Normal)
        .affect(format!("{} 个文件", paths.len()));
    p.commands.push(Cmd::new(
        std::iter::once("add".to_string())
            .chain(std::iter::once("--".to_string()))
            .chain(paths.iter().cloned()),
        "把这些文件加入暂存区",
    ));
    p
}

/// 按白名单类型批量 add（等价 `addv`）：每个类型一条 `git add -- "*.v"`。
///
/// 不能把所有类型塞进一条命令：类型集里只要有一个扩展名在当前工作区没有任何文件，
/// `git add` 就会 `fatal: pathspec '*.x' did not match any files` 并整体失败，
/// 一个文件也不会进暂存区。逐条执行时把"没有该类型的文件"当作可选失败跳过。
pub fn plan_add_types(types: &BTreeSet<String>) -> Plan {
    let mut p = Plan::new("按类型批量加入暂存区", Danger::Normal).affect(format!(
        "{} 类扩展名：{}",
        types.len(),
        types.iter().cloned().collect::<Vec<_>>().join(" ")
    ));
    for ty in types {
        p.commands.push(
            Cmd::new(
                ["add".to_string(), "--".to_string(), format!("*.{ty}")],
                "按扩展名匹配整个工作区（任何深度）；这个类型没有文件时跳过",
            )
            .optional(),
        );
    }
    p
}

/// 当前状态清单里扩展名属于 `types` 的文件（`/` 分隔的仓库相对路径）。
///
/// 面板用它把"白名单批量 add"变成一条精确的 `git add -- <文件…>`：先按清单挑文件，
/// 就不会因为某个扩展名没有文件而让整条命令失败。
pub fn paths_of_types(entries: &[status::Entry], types: impl IntoIterator<Item = impl AsRef<str>>) -> Vec<String> {
    let exts: BTreeSet<String> = types
        .into_iter()
        .map(|t| t.as_ref().trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    if exts.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<String> = entries
        .iter()
        .filter(|e| e.kind != EntryKind::Ignored)
        .filter(|e| {
            std::path::Path::new(&e.path)
                .extension()
                .and_then(|x| x.to_str())
                .is_some_and(|x| exts.contains(&x.to_ascii_lowercase()))
        })
        .map(|e| e.path.clone())
        .collect();
    out.sort();
    out.dedup();
    out
}

pub fn plan_unstage(paths: &[String]) -> Plan {
    let mut p = Plan::new("移出暂存区", Danger::Normal).affect(format!("{} 个文件", paths.len()));
    p.commands.push(Cmd::new(
        std::iter::once("restore".to_string())
            .chain(std::iter::once("--staged".to_string()))
            .chain(std::iter::once("--".to_string()))
            .chain(paths.iter().cloned()),
        "只撤销暂存，工作区内容不动",
    ));
    p
}

pub fn plan_commit(message: &str, paths: &[String], no_verify: bool) -> Plan {
    plan_commit_with(&AddSpec::Paths(paths.to_vec()), message, no_verify)
}

/// 提交时"怎么把文件加入暂存区"。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddSpec {
    /// 仓库根里的全部改动（`git add -- .`）；`.gitignore` 白名单之外的文件不会被加入。
    All,
    /// 面板打开时所在文件夹及其子目录（`git add -- <folder>`）。
    ///
    /// 提交只作用于当前文件夹：在 `prj/xxx/BIT` 里打开面板时，不该把仓库里
    /// 别的工程一起提交。
    Folder(String),
    /// 明确列出要提交的文件（白名单类型集、勾选的文件都由界面先挑成具体路径）。
    ///
    /// 不再直接传扩展名通配符：`git add -- "*.v" "*.sv"` 只要有一个类型没有文件就会整体失败；
    /// 而且把具体路径交给 `git commit --only -- <路径>` 才能只提交本次加入的文件。
    Paths(Vec<String>),
}

/// 一套可切换的批量 add 方式（来自 `~/.gitconfig` 里真实存在的别名）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddMode {
    /// 别名名（`addv` / `addxilinx` / …），界面直接显示它，不再翻译成中文短名。
    pub name: String,
    pub types: Vec<String>,
}

/// 列出 `~/.gitconfig` 里真实存在的别名类型集（带 `*.ext` 的别名）。
///
/// 不再用预置类型集补齐：`.gitconfig` 里没有的别名，提交对话框就不显示，避免选了却执行不了。
/// `addv` 排在最前（加入方式第一行用它）。
pub fn add_modes(gitconfig: &str) -> Vec<AddMode> {
    crate::rules::list_alias_sets(gitconfig)
        .into_iter()
        .map(|(name, types)| AddMode {
            name,
            types: types.into_iter().collect(),
        })
        .collect()
}

/// 带「加入方式」的提交计划。
///
/// `Folder` / `Paths` 用 `git commit --only -- <路径>` 提交：普通的 `git commit` 会把暂存区里的
/// 所有内容都提交，于是「只提交当前文件夹」会把别处已暂存（比如之前 addv 留下的）改动一起带进
/// 提交，表现成提交了整个仓库。`--only` 只提交列出的路径，其它已暂存内容原样留在暂存区。
pub fn plan_commit_with(add: &AddSpec, message: &str, no_verify: bool) -> Plan {
    let mut p = Plan::new("提交", Danger::Normal);
    // 限制本次提交范围的路径；`All` 不限制（`git add -- .` 已经把整个仓库的改动都加入了）。
    let mut only: Vec<String> = Vec::new();
    let mut limited = false;
    p = match add {
        AddSpec::All => p
            .affect("当前文件夹（仓库根）里的全部改动")
            .cmd(Cmd::new(
                ["add", "--", "."],
                "把当前文件夹里的所有改动加入暂存区（.gitignore 白名单之外的文件不会被加入）",
            )),
        AddSpec::Folder(dir) => {
            limited = true;
            only.push(dir.clone());
            p.affect(format!("当前文件夹 {dir}/（含子目录）里的全部改动"))
                .cmd(Cmd::new(
                    ["add".to_string(), "--".to_string(), dir.clone()],
                    "只把当前文件夹及其子目录里的改动加入暂存区",
                ))
        }
        AddSpec::Paths(paths) => {
            limited = true;
            only.extend(paths.iter().cloned());
            p.affect(format!("勾选的 {} 个文件", paths.len()))
                .cmd(Cmd::new(
                    std::iter::once("add".to_string())
                        .chain(std::iter::once("--".to_string()))
                        .chain(paths.iter().cloned()),
                    "把勾选的文件加入暂存区",
                ))
        }
    };
    p = p.affect(format!("提交说明：{message}"));
    let mut args = vec!["commit".to_string(), "-m".to_string(), message.to_string()];
    if no_verify {
        args.push("--no-verify".to_string());
    }
    if limited {
        // 即使列表为空也要带上 `--only --`：空列表时宁可让 git 报错，也不能退化成提交整个暂存区。
        args.push("--only".to_string());
        args.push("--".to_string());
        args.extend(only);
    }
    p.cmd(Cmd::new(args, "创建提交（只提交本次加入的路径，暂存区里其它已暂存内容不动）"))
}

/// 推送：没有上游时自动 `-u origin <branch>`。
pub fn plan_push(branch: &str, has_upstream: bool) -> Plan {
    let mut p = Plan::new("推送", Danger::Normal)
        .affect(format!("分支 {branch} → origin"))
        .affect(if has_upstream {
            "已有上游：直接 push"
        } else {
            "无上游：本次会建立跟踪关系"
        });
    let args = if has_upstream {
        vec!["push".to_string(), "origin".to_string(), branch.to_string()]
    } else {
        vec![
            "push".to_string(),
            "-u".to_string(),
            "origin".to_string(),
            branch.to_string(),
        ]
    };
    p.commands.push(Cmd::new(args, "推送到 origin"));
    p
}

pub fn plan_pull(branch: &str) -> Plan {
    Plan::new("拉取", Danger::Normal)
        .affect(format!("分支 {branch} ← origin"))
        .cmd(Cmd::new(
            ["pull", "--no-rebase", "origin", branch],
            "拉取并合并（不使用 rebase，避免改写本地提交）",
        ))
}

pub fn plan_fetch() -> Plan {
    Plan::new("获取远端更新（不改工作区）", Danger::Normal)
        .affect("所有远端引用")
        .cmd(Cmd::new(
            ["fetch", "--all", "--prune", "--tags"],
            "只更新远程跟踪分支与 tag，不动本地分支",
        ))
}

pub fn plan_sync(branch: &str) -> Plan {
    Plan::new("同步（先拉后推）", Danger::Normal)
        .affect(format!("分支 {branch}"))
        .cmd(Cmd::new(
            ["pull", "--no-rebase", "origin", branch],
            "第 1 步：拉取",
        ))
        .cmd(Cmd::new(
            ["push", "origin", branch],
            "第 2 步：推送",
        ))
}

pub fn plan_branch_create(name: &str, from: &str, checkout: bool) -> Plan {
    let mut p = Plan::new("新建分支", Danger::Normal)
        .affect(format!("{from} → {name}"))
        .cmd(Cmd::new(
            vec!["branch".to_string(), name.to_string(), from.to_string()],
            "从当前提交新建分支",
        ));
    if checkout {
        p = p.cmd(Cmd::new(
            vec!["switch".to_string(), name.to_string()],
            "切换到新分支",
        ));
    }
    p
}

pub fn plan_branch_switch(name: &str) -> Plan {
    Plan::new("切换分支", Danger::Normal)
        .affect(format!("HEAD → {name}"))
        .cmd(Cmd::new(
            vec!["switch".to_string(), name.to_string()],
            "切换分支（本地改动冲突时 Git 会拒绝）",
        ))
}

pub fn plan_branch_delete(name: &str, force: bool) -> Plan {
    Plan::new(
        if force { "强制删除分支" } else { "删除分支" },
        Danger::Destructive,
    )
    .affect(format!("本地分支 {name}（远端同名分支不动）"))
    .cmd(Cmd::new(
        vec![
            "branch".to_string(),
            if force { "-D" } else { "-d" }.to_string(),
            name.to_string(),
        ],
        "删除本地分支",
    ))
}

pub fn plan_tag_create(name: &str, message: &str) -> Plan {
    let args = if message.trim().is_empty() {
        vec!["tag".to_string(), name.to_string()]
    } else {
        vec![
            "tag".to_string(),
            "-a".to_string(),
            name.to_string(),
            "-m".to_string(),
            message.to_string(),
        ]
    };
    Plan::new("创建 tag", Danger::Normal)
        .affect(format!("tag {name} → HEAD"))
        .cmd(Cmd::new(args, "在 HEAD 上创建 tag"))
}

pub fn plan_tag_push(name: &str) -> Plan {
    Plan::new("推送 tag", Danger::Normal)
        .affect(format!("tag {name} → origin"))
        .cmd(Cmd::new(
            vec!["push".to_string(), "origin".to_string(), name.to_string()],
            "只推送这一个 tag",
        ))
}

pub fn plan_tag_delete(name: &str, also_remote: bool) -> Plan {
    let mut p = Plan::new("删除 tag", Danger::Destructive)
        .affect(format!("tag {name}"))
        .cmd(Cmd::new(
            vec!["tag".to_string(), "-d".to_string(), name.to_string()],
            "删除本地 tag",
        ));
    if also_remote {
        p = p.cmd(Cmd::new(
            vec![
                "push".to_string(),
                "origin".to_string(),
                format!(":refs/tags/{name}"),
            ],
            "删除远端 tag",
        ));
    }
    p
}

pub fn plan_stash_push(message: &str) -> Plan {
    Plan::new("储藏当前改动", Danger::Normal)
        .affect("已跟踪文件的改动（未跟踪文件不包含）")
        .cmd(Cmd::new(
            ["stash", "push", "-m", message],
            "把改动收进 stash，工作区回到 HEAD",
        ))
}

pub fn plan_stash_pop(index: usize) -> Plan {
    Plan::new("恢复储藏", Danger::Normal)
        .affect(format!("stash@{{{index}}}"))
        .cmd(Cmd::new(
            vec![
                "stash".to_string(),
                "pop".to_string(),
                format!("stash@{{{index}}}"),
            ],
            "应用并删除这一条储藏（冲突时会留在 stash 里）",
        ))
}

/// 放弃单个/多个文件的本地改动：已跟踪的回滚，未跟踪的删除。
pub fn plan_discard(tracked: &[String], untracked: &[String]) -> Plan {
    let mut p = Plan::new("放弃本地改动", Danger::Destructive).affect(format!(
        "{} 个已跟踪文件回滚，{} 个未跟踪文件删除",
        tracked.len(),
        untracked.len()
    ));
    if !tracked.is_empty() {
        p = p.cmd(Cmd::new(
            std::iter::once("restore".to_string())
                .chain(std::iter::once("--".to_string()))
                .chain(tracked.iter().cloned()),
            "把已跟踪文件恢复到 HEAD（含已暂存内容）",
        ));
    }
    if !untracked.is_empty() {
        p = p.cmd(Cmd::new(
            std::iter::once("clean".to_string())
                .chain(std::iter::once("-f".to_string()))
                .chain(std::iter::once("--".to_string()))
                .chain(untracked.iter().cloned()),
            "删除未跟踪文件（不进回收站）",
        ));
    }
    p
}

/// 放弃全部：`restore -- .` + `clean -fd`。
pub fn plan_discard_all(include_untracked: bool) -> Plan {
    let mut p = Plan::new("放弃全部本地改动", Danger::Destructive).affect("整个工作区");
    p = p.cmd(Cmd::new(
        ["restore", "--", "."],
        "所有已跟踪文件恢复到 HEAD",
    ));
    if include_untracked {
        p = p.cmd(Cmd::new(
            ["clean", "-fd", "--", "."],
            "删除全部未跟踪文件与空目录（不进回收站）",
        ));
    }
    p
}

pub fn plan_merge(branch: &str, ff_only: bool) -> Plan {
    let mut args = vec!["merge".to_string(), "--no-edit".to_string()];
    if ff_only {
        args.push("--ff-only".to_string());
    }
    args.push(branch.to_string());
    Plan::new("合并分支", Danger::Normal)
        .affect(format!("{branch} → 当前分支"))
        .affect(if ff_only {
            "只允许快进：有分叉时直接失败，不产生合并提交"
        } else {
            "无冲突时自动完成；有冲突则进入冲突视图"
        })
        .cmd(Cmd::new(args, "合并（不自动开编辑器）"))
}

/// 撤销上一次本地提交，保留暂存区（规格 §5.3 的单步回滚按钮）。
pub fn plan_reset_soft() -> Plan {
    Plan::new("撤销上一次本地提交（保留暂存）", Danger::Destructive)
        .affect("HEAD~1；提交内容仍在暂存区，可再次提交")
        .cmd(Cmd::new(
            ["reset", "--soft", "HEAD~1"],
            "把 HEAD 退回一个提交，文件不改动",
        ))
}

// ---------------------------------------------------------------- 读取：分支 / tag / stash / log

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchInfo {
    pub name: String,
    pub is_head: bool,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
}

pub fn branches(git: &Git, repo: &Path) -> Result<Vec<BranchInfo>> {
    let text = git.text(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname:short)%1f%(HEAD)%1f%(upstream:short)%1f%(upstream:track)",
            "refs/heads",
        ],
    )?;
    let mut out = Vec::new();
    for line in text.lines() {
        let mut it = line.split('\u{1f}');
        let (Some(name), Some(head)) = (it.next(), it.next()) else {
            continue;
        };
        let upstream = it.next().unwrap_or("").trim().to_string();
        let track = it.next().unwrap_or("");
        let (ahead, behind) = parse_track(track);
        out.push(BranchInfo {
            name: name.to_string(),
            is_head: head.trim() == "*",
            upstream: (!upstream.is_empty()).then_some(upstream),
            ahead,
            behind,
        });
    }
    Ok(out)
}

fn parse_track(track: &str) -> (u32, u32) {
    let mut ahead = 0;
    let mut behind = 0;
    for part in track.trim_matches(['[', ']']).split(',') {
        let p = part.trim();
        if let Some(n) = p.strip_prefix("ahead ") {
            ahead = n.parse().unwrap_or(0);
        } else if let Some(n) = p.strip_prefix("behind ") {
            behind = n.parse().unwrap_or(0);
        }
    }
    (ahead, behind)
}

/// 当前分支名（空仓库为 `None`）。
pub fn current_branch(git: &Git, repo: &Path) -> Option<String> {
    let s = git
        .text(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()?;
    (!s.trim().is_empty()).then(|| s.trim().to_string())
}

pub fn has_upstream(git: &Git, repo: &Path) -> bool {
    git.run(repo, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"])
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagInfo {
    pub name: String,
    pub date: String,
    pub subject: String,
}

pub fn tags(git: &Git, repo: &Path) -> Result<Vec<TagInfo>> {
    let text = git.text(
        repo,
        &[
            "tag",
            "--sort=-creatordate",
            "--format=%(refname:short)%1f%(creatordate:short)%1f%(contents:subject)",
        ],
    )?;
    Ok(text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let mut it = l.split('\u{1f}');
            TagInfo {
                name: it.next().unwrap_or("").to_string(),
                date: it.next().unwrap_or("").to_string(),
                subject: it.next().unwrap_or("").to_string(),
            }
        })
        .collect())
}

pub fn stash_list(git: &Git, repo: &Path) -> Result<Vec<String>> {
    let out = git.run(repo, &["stash", "list", "--format=%gd%1f%s"])?;
    if !out.status.success() {
        return Ok(Vec::new());
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.replace('\u{1f}', " "))
        .collect())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    pub sha: String,
    pub short: String,
    pub author: String,
    pub date: String,
    pub subject: String,
    pub decorations: String,
    pub parents: Vec<String>,
}

pub fn log(git: &Git, repo: &Path, limit: usize, path: Option<&str>) -> Result<Vec<LogEntry>> {
    let fmt = "--pretty=format:%H%x1f%h%x1f%an%x1f%ad%x1f%s%x1f%D%x1f%P";
    let n = format!("--max-count={limit}");
    let mut args = vec!["log", n.as_str(), "--date=short", "--date-order", fmt];
    if let Some(p) = path {
        args.push("--");
        args.push(p);
    }
    let text = git.text(repo, &args)?;
    Ok(text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let mut it = l.split('\u{1f}');
            LogEntry {
                sha: it.next().unwrap_or("").to_string(),
                short: it.next().unwrap_or("").to_string(),
                author: it.next().unwrap_or("").to_string(),
                date: it.next().unwrap_or("").to_string(),
                subject: it.next().unwrap_or("").to_string(),
                decorations: it.next().unwrap_or("").to_string(),
                parents: it
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .map(str::to_string)
                    .collect(),
            }
        })
        .collect())
}

/// ASCII 提交图（近似）：每个提交一格，列表示并行分支。
///
/// 只服务"看得出分叉与合并"，不追求 `git log --graph` 的完全一致；行数多时由 UI 截断。
pub fn graph_prefix(entries: &[LogEntry]) -> Vec<String> {
    let mut lanes: Vec<Option<String>> = Vec::new();
    let mut out = Vec::with_capacity(entries.len());
    for e in entries {
        let mut col = lanes.iter().position(|l| l.as_deref() == Some(e.sha.as_str()));
        if col.is_none() {
            // 该提交没在活跃泳道里：找第一个空位，没有就新增
            col = lanes.iter().position(|l| l.is_none());
            if col.is_none() {
                lanes.push(None);
                col = Some(lanes.len() - 1);
            }
        }
        let col = col.unwrap_or(0);

        let mut line = String::new();
        for (i, lane) in lanes.iter().enumerate() {
            if i == col {
                line.push_str(if e.parents.len() > 1 { "*" } else { "*" });
            } else if lane.is_some() {
                line.push('|');
            } else {
                line.push(' ');
            }
            line.push(' ');
        }
        out.push(line.trim_end().to_string());

        // 该提交把当前位置换成第一父提交，其余父提交另开泳道
        lanes[col] = e.parents.first().cloned();
        for p in e.parents.iter().skip(1) {
            if !lanes.iter().any(|l| l.as_deref() == Some(p.as_str())) {
                lanes.push(Some(p.clone()));
            }
        }
        // 去掉重复泳道
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for lane in lanes.iter_mut() {
            if let Some(sha) = lane.clone()
                && !seen.insert(sha.clone())
            {
                *lane = None;
            }
        }
        while matches!(lanes.last(), Some(None)) {
            lanes.pop();
        }
    }
    out
}

/// 工作区对比 HEAD 的补丁（未暂存 + 已暂存合并显示）。
pub fn diff_file(git: &Git, repo: &Path, path: &str, staged: bool) -> Result<String> {
    let mut args = vec!["diff", "--no-color"];
    if staged {
        args.push("--cached");
    }
    args.push("--");
    args.push(path);
    git.text(repo, &args)
}

pub fn diff_commit(git: &Git, repo: &Path, sha: &str) -> Result<String> {
    git.text(repo, &["show", "--no-color", "--format=", "--stat", sha])
        .and_then(|stat| {
            git.text(repo, &["show", "--no-color", "--format=", sha])
                .map(|body| format!("{stat}\n{body}"))
        })
}

/// 有改动的文件清单（含状态），用于提交对话框的文件树。
pub fn changed_files(git: &Git, repo: &Path) -> Result<Vec<status::Entry>> {
    status::status(git, repo, false)
}

// ---------------------------------------------------------------- 冲突

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictHunk {
    pub ours: Vec<String>,
    pub base: Vec<String>,
    pub theirs: Vec<String>,
}

/// 解析带冲突标记的文件。只处理标准 `<<<<<<< / ||||||| / ======= / >>>>>>>` 三路标记。
pub fn parse_conflicts(text: &str) -> Vec<ConflictHunk> {
    let mut hunks = Vec::new();
    let mut cur: Option<(Vec<String>, Vec<String>, Vec<String>, u8)> = None;
    for line in text.lines() {
        if line.starts_with("<<<<<<<") {
            cur = Some((Vec::new(), Vec::new(), Vec::new(), 0));
            continue;
        }
        let Some((ours, base, theirs, mode)) = cur.as_mut() else {
            continue;
        };
        if line.starts_with("|||||||") {
            *mode = 1;
        } else if line.starts_with("=======") {
            *mode = 2;
        } else if line.starts_with(">>>>>>>") {
            let (ours, base, theirs, _) = cur.take().unwrap();
            hunks.push(ConflictHunk {
                ours,
                base,
                theirs,
            });
        } else if *mode == 0 {
            ours.push(line.to_string());
        } else if *mode == 1 {
            base.push(line.to_string());
        } else {
            theirs.push(line.to_string());
        }
    }
    hunks
}

/// 冲突块取哪一侧。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Take {
    #[default]
    Ours,
    Theirs,
    Both,
}

/// 用选择的块重写文件内容（`picks[i]` 为该块取哪一侧；缺省 ours）。
pub fn resolve_conflicts_take(text: &str, picks: &[Take]) -> String {
    let mut out = String::new();
    let mut i = 0usize;
    let mut in_conflict = false;
    let mut mode: u8 = 0;
    let (mut ours, mut theirs): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    for line in text.lines() {
        if line.starts_with("<<<<<<<") {
            in_conflict = true;
            mode = 0;
            ours.clear();
            theirs.clear();
            continue;
        }
        if !in_conflict {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if line.starts_with("|||||||") {
            mode = 1;
        } else if line.starts_with("=======") {
            mode = 2;
        } else if line.starts_with(">>>>>>>") {
            match picks.get(i).copied().unwrap_or(Take::Ours) {
                Take::Ours => {
                    for l in &ours {
                        out.push_str(l);
                        out.push('\n');
                    }
                }
                Take::Theirs => {
                    for l in &theirs {
                        out.push_str(l);
                        out.push('\n');
                    }
                }
                Take::Both => {
                    for l in ours.iter().chain(theirs.iter()) {
                        out.push_str(l);
                        out.push('\n');
                    }
                }
            }
            i += 1;
            in_conflict = false;
            mode = 0;
        } else if mode == 0 {
            ours.push(line.to_string());
        } else if mode == 2 {
            theirs.push(line.to_string());
        }
    }
    out
}

/// `picks[i] = true` 表示第 i 块取 ours，否则取 theirs。
pub fn resolve_conflicts(text: &str, picks: &[bool]) -> String {
    let take: Vec<Take> = picks
        .iter()
        .map(|b| if *b { Take::Ours } else { Take::Theirs })
        .collect();
    resolve_conflicts_take(text, &take)
}

// ---------------------------------------------------------------- 生成配置文件（规则页）

pub fn read_gitignore(repo: &Path) -> String {
    std::fs::read_to_string(repo.join(".gitignore")).unwrap_or_default()
}

/// 当前生效的 pre-commit 路径（尊重 `core.hooksPath`）。
pub fn precommit_path(git: &Git, repo: &Path) -> PathBuf {
    let p = git
        .text(repo, &["rev-parse", "--git-path", "hooks/pre-commit"])
        .unwrap_or_else(|_| ".git/hooks/pre-commit".into());
    let mut path = PathBuf::from(p);
    if !path.is_absolute() {
        path = repo.join(path);
    }
    path
}

/// `~/.gitconfig` 路径。
pub fn gitconfig_path() -> PathBuf {
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    Path::new(&home).join(".gitconfig")
}

/// 读取当前生效的 pre-commit（优先 `core.hooksPath` 指向的已安装钩子）。
pub fn read_precommit(git: &Git, repo: &Path) -> String {
    std::fs::read_to_string(precommit_path(git, repo)).unwrap_or_default()
}

pub fn read_gitconfig_alias() -> String {
    std::fs::read_to_string(gitconfig_path()).unwrap_or_default()
}

// ---------------------------------------------------------------- 历史清理（高风险）

#[derive(Debug, Clone, Default)]
pub struct PurgeSim {
    /// 目标路径前缀（仓库相对，`/` 分隔；空表示整个仓库）。
    pub path: String,
    /// 触及的提交数。
    pub commits: u64,
    /// 该路径涉及的唯一 blob 数。
    pub blobs: u64,
    /// 唯一 blob 的未压缩字节。
    pub bytes: u64,
    /// 唯一 blob 的磁盘（压缩后）字节——真正能回收的量级。
    pub packed: u64,
    /// 受影响的 tag 数。
    pub tags: u64,
}

/// 模拟：把某个路径从**全部历史**中抹掉会删掉多少东西（不改仓库）。
pub fn simulate_purge(git: &Git, repo: &Path, path: &str) -> Result<PurgeSim> {
    let path = path.trim_matches('/').replace('\\', "/");
    let mut sim = PurgeSim {
        path: path.clone(),
        ..Default::default()
    };

    // 触及的提交数
    let mut args = vec!["rev-list", "--count", "--all"];
    if !path.is_empty() {
        args.push("--");
        args.push(&path);
    }
    sim.commits = git.text(repo, &args)?.trim().parse().unwrap_or(0);

    // 该路径涉及的唯一 blob（rev-list --objects 只列可达对象）
    let mut rargs = vec!["rev-list", "--objects", "--all"];
    if !path.is_empty() {
        rargs.push("--");
        rargs.push(&path);
    }
    let listing = git.text(repo, &rargs)?;
    let mut shas: BTreeSet<String> = BTreeSet::new();
    for line in listing.lines() {
        if let Some((sha, _)) = line.split_once(' ') {
            shas.insert(sha.to_string());
        } else if !line.is_empty() {
            // 首行是提交本身，没有路径
            shas.insert(line.trim().to_string());
        }
    }

    let sizes = crate::size::object_sizes(git, repo, None, None)?;
    for sha in &shas {
        if let Some(s) = sizes.get(sha) {
            sim.blobs += 1;
            sim.bytes += s.bytes;
            sim.packed += s.disk;
        }
    }

    sim.tags = git
        .text(repo, &["tag", "--contains", "HEAD"])
        .map(|t| t.lines().filter(|l| !l.trim().is_empty()).count() as u64)
        .unwrap_or(0);
    Ok(sim)
}

/// `git filter-repo` 是否可用（可用时优先，比 filter-branch 快且更安全）。
pub fn has_filter_repo(git: &Git) -> bool {
    git.run(Path::new("."), &["filter-repo", "--version"])
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// 历史清理计划：先备份，再重写，再 gc；**不包含 force push**（由用户自己复制执行）。
pub fn plan_purge(git: &Git, path: &str, backup: &Path) -> Plan {
    plan_purge_paths(git, &[path.to_string()], backup)
}

/// 多路径版本：`paths` 里每个路径都会从全部历史中移除（空串 = 整个仓库，只做备份）。
pub fn plan_purge_paths(git: &Git, paths: &[String], backup: &Path) -> Plan {
    let filter_repo = has_filter_repo(git);
    let paths: Vec<String> = paths
        .iter()
        .map(|p| p.replace('\\', "/").trim_matches('/').to_string())
        .filter(|p| !p.is_empty())
        .collect();
    let title = if paths.len() > 1 {
        "从全部历史中彻底删除所选路径"
    } else {
        "从全部历史中彻底删除该路径"
    };
    let mut p = Plan::new(title, Danger::Destructive).affect(if paths.is_empty() {
        "路径：（整个仓库）".to_string()
    } else if paths.len() == 1 {
        format!("路径：{}（全部提交、全部分支）", paths[0])
    } else {
        format!(
            "路径：{} 个（全部提交、全部分支）：{}",
            paths.len(),
            paths.join("；")
        )
    });
    p = p
        .affect("所有基于旧提交的 clone / 分支都会失去共同历史，需要重新 clone 或 rebase")
        .affect(format!("第 1 步先做完整镜像备份：{}", backup.display()))
        .cmd(Cmd::new(
            vec![
                "bundle".to_string(),
                "create".to_string(),
                backup.display().to_string(),
                "--all".to_string(),
            ],
            "备份全部引用到一个 bundle 文件（可随时 clone 回来）",
        ));
    if paths.is_empty() {
        // 整个仓库：不提供（太危险且无意义）
        return p;
    }
    if filter_repo {
        let mut args = vec!["filter-repo".to_string()];
        for path in &paths {
            args.push("--path".to_string());
            args.push(path.clone());
        }
        args.extend(
            ["--invert-paths", "--force", "--preserve-commit-hashes"]
                .iter()
                .map(|s| s.to_string()),
        );
        p = p.cmd(Cmd::new(args, "用 git-filter-repo 重写全部历史并移除这些路径"));
    } else {
        let quoted = paths
            .iter()
            .map(|path| format!("'{path}'"))
            .collect::<Vec<_>>()
            .join(" ");
        p = p.cmd(Cmd::new(
            vec![
                "filter-branch".to_string(),
                "--force".to_string(),
                "--index-filter".to_string(),
                format!("git rm -r --cached --ignore-unmatch -- {quoted}"),
                "--prune-empty".to_string(),
                "--tag-name-filter".to_string(),
                "cat".to_string(),
                "--".to_string(),
                "--all".to_string(),
            ],
            "用 filter-branch 重写历史（慢；建议先安装 git-filter-repo）",
        ));
    }
    p.cmd(Cmd::new(
        ["reflog", "expire", "--expire=now", "--all"],
        "清空 reflog，让旧提交失去最后引用",
    ))
    .cmd(Cmd::new(
        ["gc", "--prune=now", "--aggressive"],
        "立即回收对象（这一步才真正释放磁盘）",
    ))
}

/// 用户自己执行的强推命令（规格：P2 只做引导，不代执行）。
pub fn purge_push_guide() -> Vec<String> {
    vec![
        "git push --force --all origin".to_string(),
        "git push --force --tags origin".to_string(),
        "其它同事：删除本地仓库后重新 clone（或 git fetch --all && git reset --hard origin/<branch>）"
            .to_string(),
    ]
}

// ---------------------------------------------------------------- 备份上传预检（§5.2）

#[derive(Debug, Clone, Default)]
pub struct BackupPrecheck {
    pub files: u64,
    pub bytes: u64,
    /// 白名单放行、将会入库的文件数。
    pub upload: u64,
    /// 白名单放行文件的总字节数（只复制这么多）。
    pub upload_bytes: u64,
    /// 白名单放行文件的仓库相对路径（`/` 分隔，排序）；复制步骤只复制这些。
    pub upload_paths: Vec<String>,
    /// 被忽略的文件数。
    pub ignored: u64,
    /// 忽略原因 Top 10：(原因, 数量)。
    pub ignored_top: Vec<(String, u64)>,
    /// 超阈值大文件：(路径, 字节)。
    pub big: Vec<(String, u64)>,
    /// 预计新增历史占用区间（字节）。
    pub estimate: (u64, u64),
    pub target: String,
    pub branch: String,
    pub tag: String,
    /// 将执行的命令序列。
    pub commands: Vec<String>,
    /// 触发强确认的原因。
    pub strong: Vec<String>,
}

/// 备份时使用的白名单过滤规则（临时覆盖用；不写入 `.gitignore`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackupFilter {
    /// 放行的扩展名（不含点）。
    pub types: BTreeSet<String>,
    /// 递归忽略的文件夹名：目录名包含 `.<name>` 即忽略。
    pub ignored_dirs: BTreeSet<String>,
}

impl BackupFilter {
    /// 从仓库 `.gitignore` 的解析结果取默认规则。
    pub fn from_gitignore(text: &str) -> Self {
        let wl = crate::rules::parse_gitignore(text);
        Self {
            types: wl.types,
            ignored_dirs: wl.ignored_dirs,
        }
    }
}

pub const BIG_FILE: u64 = 50 * 1024 * 1024;
pub const STRONG_FILES: u64 = 2_000;
pub const STRONG_BYTES: u64 = 500 * 1024 * 1024;

/// 预检阈值（可被界面覆盖并持久化）。
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub big_file: u64,
    pub strong_files: u64,
    pub strong_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            big_file: BIG_FILE,
            strong_files: STRONG_FILES,
            strong_bytes: STRONG_BYTES,
        }
    }
}

/// 预检：不修改仓库，只读文件系统（+ 默认规则时用 `git check-ignore`）。
///
/// `sources` 是**已经落到磁盘上的目录**（压缩包由调用方解压到临时目录后传入），
/// 每项为（源目录，源名）。只有一个源时内容直接落到 `target` 下；多个源时各自落在
/// `target/<源名>/` 下，避免多套一层同名目录。
/// `filter = None` 时按仓库 `.gitignore` 实际生效规则（`git check-ignore`）；`Some` 时用
/// 界面上的临时白名单规则，不修改 `.gitignore`。
pub fn precheck_backup(
    git: &Git,
    repo: &Path,
    sources: &[(PathBuf, String)],
    target: &str,
    branch: &str,
    tag: &str,
) -> Result<BackupPrecheck> {
    precheck_backup_with(git, repo, sources, target, branch, tag, &Limits::default(), None)
}

/// [`precheck_backup`] 的可配置阈值/过滤规则版本。
#[allow(clippy::too_many_arguments)]
pub fn precheck_backup_with(
    git: &Git,
    repo: &Path,
    sources: &[(PathBuf, String)],
    target: &str,
    branch: &str,
    tag: &str,
    limits: &Limits,
    filter: Option<&BackupFilter>,
) -> Result<BackupPrecheck> {
    let mut pc = BackupPrecheck {
        target: target.trim_matches('/').to_string(),
        branch: branch.to_string(),
        tag: tag.to_string(),
        ..Default::default()
    };

    // 1. 收集文件与仓库相对路径（单源直接落 target，多源才各自套源名子目录）
    let mut rels: Vec<(String, u64)> = Vec::new();
    let single = sources.len() == 1;
    for (dir, name) in sources {
        let base = if single {
            PathBuf::from(&pc.target)
        } else {
            PathBuf::from(&pc.target).join(name)
        };
        walk(dir, &base, &mut rels)?;
    }
    pc.files = rels.len() as u64;
    pc.bytes = rels.iter().map(|(_, b)| *b).sum();

    // 2. 白名单过滤
    let mut ignored_map: BTreeMap<String, u64> = BTreeMap::new();
    let mut ignored_paths: BTreeSet<String> = BTreeSet::new();
    if let Some(f) = filter {
        // 临时规则：纯按类型集 + 忽略文件夹名判断，结果可预测。
        for (rel, _) in &rels {
            if let Some(why) = crate::rules::filter_reason(rel, &f.types, &f.ignored_dirs) {
                ignored_paths.insert(rel.clone());
                *ignored_map.entry(why).or_insert(0) += 1;
            }
        }
    } else if !rels.is_empty() {
        // 默认：一次 check-ignore --stdin，与 `git add` 的实际行为一致。
        let mut input = String::new();
        for (rel, _) in &rels {
            input.push_str(rel);
            input.push('\n');
        }
        let out = git.run_with_stdin(
            repo,
            &["check-ignore", "-v", "--no-index", "--stdin"],
            input.as_bytes(),
        )?;
        // 输出：<source>:<line>:<pattern>\t<path>
        // 注意：`-v` 也会打印**否定规则**（`!**/*.v`）的匹配——那表示"被放行"，
        // 不是被忽略，必须跳过，否则白名单命中的文件会被算成 ignored。
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let Some((meta, path)) = line.split_once('\t') else {
                continue;
            };
            let pattern = meta.rsplit(':').next().unwrap_or(meta).to_string();
            if pattern.starts_with('!') {
                continue;
            }
            ignored_paths.insert(path.to_string());
            *ignored_map.entry(pattern).or_insert(0) += 1;
        }
    }
    pc.ignored = ignored_paths.len() as u64;
    let mut upload_paths: Vec<String> = Vec::new();
    let mut upload_bytes = 0u64;
    for (rel, size) in &rels {
        if !ignored_paths.contains(rel) {
            upload_paths.push(rel.clone());
            upload_bytes += *size;
        }
    }
    upload_paths.sort();
    pc.upload = upload_paths.len() as u64;
    pc.upload_bytes = upload_bytes;
    pc.upload_paths = upload_paths;
    let mut top: Vec<(String, u64)> = ignored_map.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1));
    top.truncate(10);
    pc.ignored_top = top;

    // 3. 大文件
    for (rel, size) in &rels {
        if *size > limits.big_file && !ignored_paths.contains(rel) {
            pc.big.push((rel.clone(), *size));
        }
    }
    pc.big.sort_by(|a, b| b.1.cmp(&a.1));
    pc.big.truncate(50);

    // 4. 预计新增历史占用区间：用本仓库实测压缩比
    let unpacked: u64 = upload_bytes;
    let ratio = repo_pack_ratio(git, repo).unwrap_or(0.35);
    pc.estimate = (
        (unpacked as f64 * ratio * 0.85) as u64,
        (unpacked as f64 * ratio * 1.15) as u64,
    );

    // 5. 命令序列
    pc.commands = vec![
        format!("git add -- {}", pc.target.clone()),
        format!("git commit -m \"备份: <工程名> <日期>\""),
        format!("git tag -a {} -m \"备份\"", pc.tag),
        format!("git push origin {}", pc.branch),
        format!("git push origin {}", pc.tag),
    ];

    // 6. 强确认
    if pc.files > limits.strong_files {
        pc.strong
            .push(format!("文件数 {} > {}", pc.files, limits.strong_files));
    }
    if pc.bytes > limits.strong_bytes {
        pc.strong.push(format!(
            "总量 {} > {}",
            crate::human_bytes(pc.bytes),
            crate::human_bytes(limits.strong_bytes)
        ));
    }
    if !pc.big.is_empty() {
        pc.strong.push(format!(
            "存在 {} 个 >{} 的单文件",
            pc.big.len(),
            crate::human_bytes(limits.big_file)
        ));
    }
    Ok(pc)
}

/// 本仓库实测压缩比：对象库磁盘占用 / 未压缩内容字节。
fn repo_pack_ratio(git: &Git, repo: &Path) -> Option<f64> {
    let sizes = crate::size::object_sizes(git, repo, None, None).ok()?;
    let (mut bytes, mut disk) = (0u64, 0u64);
    for s in sizes.values() {
        bytes += s.bytes;
        disk += s.disk;
    }
    (bytes > 0).then(|| (disk as f64 / bytes as f64).clamp(0.05, 1.0))
}

fn walk(root: &Path, base: &Path, out: &mut Vec<(String, u64)>) -> Result<()> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name == ".git" {
                continue;
            }
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                let rel = base
                    .join(rel)
                    .to_string_lossy()
                    .replace('\\', "/")
                    .trim_matches('/')
                    .to_string();
                out.push((rel, meta.len()));
            }
        }
    }
    Ok(())
}

/// 备份执行计划（确认卡片之后）。
/// 把源目录复制进仓库的目标子目录：只有一个源时内容直接落在 `<repo>/<target>/`，
/// 多个源时各自落在 `<repo>/<target>/<name>/`（不再额外套同名目录）。
///
/// 备份上传的 `git add` 只认仓库工作区里的文件，所以执行前必须先落盘复制。
/// 返回复制出来的顶层目录（仓库内绝对路径）。
pub fn copy_sources(
    repo: &Path,
    sources: &[(PathBuf, String)],
    target: &str,
) -> Result<Vec<PathBuf>> {
    copy_sources_filtered(repo, sources, target, None)
}

/// [`copy_sources`] 的过滤版本：`only = Some(集合)` 时只复制集合里的仓库相对路径
/// （预检算出的白名单放行文件），其余文件不复制进仓库。
pub fn copy_sources_filtered(
    repo: &Path,
    sources: &[(PathBuf, String)],
    target: &str,
    only: Option<&BTreeSet<String>>,
) -> Result<Vec<PathBuf>> {
    let single = sources.len() == 1;
    let mut copied = Vec::new();
    for (src, name) in sources {
        if !src.is_dir() {
            continue;
        }
        let dest_rel = if single {
            target.trim_matches('/').to_string()
        } else {
            format!("{}/{}", target.trim_matches('/'), name.trim_matches('/'))
        };
        let dest = repo.join(&dest_rel);
        std::fs::create_dir_all(&dest)
            .with_context(|| format!("创建目录失败：{}", dest.display()))?;
        copy_dir_filtered(src, src, &dest, &dest_rel, only)?;
        copied.push(dest);
    }
    Ok(copied)
}

fn copy_dir_filtered(
    root: &Path,
    dir: &Path,
    dest: &Path,
    dest_rel: &str,
    only: Option<&BTreeSet<String>>,
) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("读取失败：{}", dir.display()))? {
        let entry = entry?;
        if entry.file_name() == ".git" {
            continue;
        }
        let from = entry.path();
        let to = dest.join(entry.file_name());
        if from.is_dir() {
            copy_dir_filtered(root, &from, &to, dest_rel, only)?;
        } else if from.is_file() {
            if let Some(allowed) = only {
                let inside = from
                    .strip_prefix(root)
                    .unwrap_or(&from)
                    .to_string_lossy()
                    .replace('\\', "/");
                let rel = format!("{dest_rel}/{inside}");
                if !allowed.contains(&rel) {
                    continue;
                }
            }
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("创建目录失败：{}", parent.display()))?;
            }
            std::fs::copy(&from, &to)
                .with_context(|| format!("复制失败：{} → {}", from.display(), to.display()))?;
        }
    }
    Ok(())
}

pub fn plan_backup(target: &str, message: &str, tag: &str, branch: &str) -> Plan {
    Plan::new("备份上传", Danger::Normal)
        .affect(format!("源目录下的有效文件 → {target}"))
        .affect(format!("提交说明：{message}"))
        .affect(format!("tag：{tag}"))
        .cmd(Cmd::new(
            vec!["add".to_string(), "--".to_string(), target.to_string()],
            "白名单 add：只加 .gitignore 放行的文件",
        ))
        .cmd(Cmd::new(
            ["commit", "-m", message],
            "创建提交（钩子会再挡一次白名单）",
        ))
        .cmd(Cmd::new(
            vec![
                "tag".to_string(),
                "-a".to_string(),
                tag.to_string(),
                "-m".to_string(),
                message.to_string(),
            ],
            "打备份 tag",
        ))
        .cmd(Cmd::new(
            vec![
                "push".to_string(),
                "origin".to_string(),
                branch.to_string(),
            ],
            "推送分支",
        ))
        .cmd(Cmd::new(
            vec!["push".to_string(), "origin".to_string(), tag.to_string()],
            "推送 tag",
        ))
}

// ---------------------------------------------------------------- 工具

fn quote(a: &str) -> String {
    if a.is_empty() {
        return "\"\"".into();
    }
    let needs = a
        .chars()
        .any(|c| c.is_whitespace() || "\"'`$&|;<>(){}[]*?!#~\\".contains(c));
    if !needs {
        return a.to_string();
    }
    format!("\"{}\"", a.replace('\\', "\\\\").replace('"', "\\\""))
}

/// 把「状态类别」映射成中文说明，给状态页的筛选与文件夹聚合用。
pub fn kind_note(kind: EntryKind) -> &'static str {
    kind.label()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_only_includes_the_selected_paths() {
        let all = plan_commit_with(&AddSpec::All, "备份: demo", false);
        assert!(all.commands_text().contains("git add -- ."));
        assert!(all.commands_text().contains("git commit -m \"备份: demo\""));
        assert!(!all.commands_text().contains("--only"));

        // the panel opened in a subfolder stages and commits only that folder, not other staged changes
        let folder = plan_commit_with(&AddSpec::Folder("prj/BIT".into()), "备份: demo", false);
        assert!(folder.commands_text().contains("git add -- prj/BIT"));
        assert!(folder.commands_text().contains("git commit -m \"备份: demo\" --only -- prj/BIT"));
        assert!(!folder.commands_text().contains("git add -- ."));

        // resolved type-set / ticked paths are committed with --only too
        let paths = plan_commit_with(&AddSpec::Paths(vec!["a/top.v".into(), "a/sub.v".into()]), "备份: demo", false);
        assert!(paths.commands_text().contains("git add -- a/top.v a/sub.v"));
        assert!(paths.commands_text().contains("git commit -m \"备份: demo\" --only -- a/top.v a/sub.v"));

        // an empty list must never fall back to committing everything in the index
        let none = plan_commit_with(&AddSpec::Paths(Vec::new()), "备份: demo", true);
        assert!(none.commands_text().contains("--no-verify --only --"));
        assert!(!none.commands_text().contains("git commit -m \"备份: demo\"\n"));
    }

    #[test]
    fn paths_of_types_skips_ignored_and_other_types() {
        let entries = vec![
            status::Entry { path: "a/top.v".into(), kind: EntryKind::Modified },
            status::Entry { path: "b/old.V".into(), kind: EntryKind::Deleted },
            status::Entry { path: "a/notes.txt".into(), kind: EntryKind::Untracked },
            status::Entry { path: "a/drop.v".into(), kind: EntryKind::Ignored },
        ];
        let types: BTreeSet<String> = ["v".to_string(), "sv".to_string()].into_iter().collect();
        assert_eq!(paths_of_types(&entries, &types), vec!["a/top.v", "b/old.V"]);
    }

    #[test]
    fn add_modes_come_from_the_gitconfig_that_exists() {
        let cfg = "[alias]\n\taddxilinx = \"!f() { find '*.v' '*.xdc' }; f\"\n\taddv = \"!f() { find '*.v' '*.sv' }; f\"\n\tst = status\n";
        let modes = add_modes(cfg);
        let names: Vec<&str> = modes.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["addv", "addxilinx"]);
        assert_eq!(modes[1].types, vec!["v", "xdc"]);
        // 没配置任何别名的 .gitconfig 不再用预置集补齐
        assert!(add_modes("").is_empty());
    }

    #[test]
    fn plan_renders_copyable_commands() {
        let p = plan_commit("备份: demo 2026-12-16", &["a b/c.v".to_string()], false);
        let text = p.commands_text();
        assert!(text.contains("git add -- \"a b/c.v\""));
        assert!(text.contains("git commit -m \"备份: demo 2026-12-16\""));
    }

    #[test]
    fn explains_common_failures() {
        assert!(explain("fatal: unable to access 'https://x/': Could not resolve host: x", "").is_some());
        assert!(explain("error: pre-commit hook declined", "").unwrap().headline.contains("钩子"));
        assert!(explain("! [rejected] main -> main (non-fast-forward)", "").is_some());
        assert!(explain("fatal: Unable to create '.git/index.lock': File exists", "").is_some());
        assert!(explain("everything up-to-date", "").is_none());
    }

    #[test]
    fn resolves_conflict_both() {
        let text = "a\n<<<<<<< HEAD\nx\n=======\ny\n>>>>>>> b\n";
        assert_eq!(resolve_conflicts_take(text, &[Take::Both]), "a\nx\ny\n");
        assert_eq!(resolve_conflicts_take(text, &[Take::Theirs]), "a\ny\n");
        assert_eq!(resolve_conflicts_take(text, &[Take::Ours]), "a\nx\n");
    }

    #[test]
    fn resolves_conflict_hunks() {
        let text = "a\n<<<<<<< HEAD\nours1\nours2\n=======\ntheirs1\n>>>>>>> b\nz\n";
        let hunks = parse_conflicts(text);
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].ours, vec!["ours1", "ours2"]);
        assert_eq!(hunks[0].theirs, vec!["theirs1"]);
        assert_eq!(resolve_conflicts(text, &[true]), "a\nours1\nours2\nz\n");
        assert_eq!(resolve_conflicts(text, &[false]), "a\ntheirs1\nz\n");
    }

    #[test]
    fn graph_has_a_lane_per_commit() {
        let e = vec![
            LogEntry {
                sha: "c3".into(),
                short: "c3".into(),
                author: String::new(),
                date: String::new(),
                subject: String::new(),
                decorations: String::new(),
                parents: vec!["c2".into()],
            },
            LogEntry {
                sha: "c2".into(),
                short: "c2".into(),
                author: String::new(),
                date: String::new(),
                subject: String::new(),
                decorations: String::new(),
                parents: vec!["c1".into()],
            },
            LogEntry {
                sha: "c1".into(),
                short: "c1".into(),
                author: String::new(),
                date: String::new(),
                subject: String::new(),
                decorations: String::new(),
                parents: vec![],
            },
        ];
        let g = graph_prefix(&e);
        assert_eq!(g.len(), 3);
        assert!(g.iter().all(|l| l.contains('*')));
    }

    #[test]
    fn track_parsing() {
        assert_eq!(parse_track("[ahead 2, behind 1]"), (2, 1));
        assert_eq!(parse_track(""), (0, 0));
    }
}
