//! Built-in Git (like Files): the status bar shows the branch and ahead/behind; the sync
//! button offers Pull / Push / Sync / Fetch, the branch button switches or creates branches.
//! Network operations run in the Status Center with git's progress lines.

use std::path::{Path, PathBuf};

use gpui_kit::assets::IconName as L;
use gpui_kit::*;
use rf_win::git::{self, CheckoutMode};

use crate::fluent_menu::{self, Item, Menu, MenuIcon};
use crate::folder_view::FolderView;
use crate::prompt::{self, Button, Kind};
use crate::t;

type View = WeakEntity<FolderView>;

fn refresh(view: &View, cx: &mut App) {
    let _ = view.update(cx, |v, cx| v.refresh(cx));
}

/// Pull / Push / Sync / Fetch menu. The remote is asked for first, off the interface's thread (through WSL that takes a while).
pub fn sync_menu(view: View, root: PathBuf, current: Option<PathBuf>, ahead: u32, behind: u32, pos: Point<Pixels>, window: &mut Window, cx: &mut App) {
    let handle = window.window_handle();
    let task = cx.background_executor().spawn({
        let root = root.clone();
        async move { git::remote_url(&root) }
    });
    cx.spawn(async move |cx| {
        let remote = task.await;
        let _ = cx.update_window(handle, |_, window, cx| show_sync_menu(view, root, current, remote, ahead, behind, pos, window, cx));
    })
    .detach();
}

#[allow(clippy::too_many_arguments)]
fn show_sync_menu(view: View, root: PathBuf, current: Option<PathBuf>, remote: Option<String>, ahead: u32, behind: u32, pos: Point<Pixels>, window: &mut Window, cx: &mut App) {
    type Op = fn(&Path, &mut dyn FnMut(&str)) -> anyhow::Result<()>;
    let item = |label: &str, icon: L, hint: Option<String>, title: &'static str, op: Op| {
        let (view, root) = (view.clone(), root.clone());
        let mut it = Item::action(label.to_string(), MenuIcon::Lucide(icon), move |_, cx| run_op(cx, format!("{}: {}", crate::i18n::t(title), repo_name(&root)), root.clone(), op, view.clone()));
        if let Some(h) = hint {
            it = it.hint(h);
        }
        it
    };
    let mut items = Vec::new();
    if remote.is_some() {
        items.extend([
            item(t!("Çek (pull)"), L::ArrowDown, (behind > 0).then(|| format!("↓{behind}")), "Çekiliyor", git::pull),
            item(t!("Gönder (push)"), L::ArrowUp, (ahead > 0).then(|| format!("↑{ahead}")), "Gönderiliyor", git::push),
            item(t!("Eşitle"), L::RefreshCw, None, "Eşitleniyor", git::sync),
            Item::Separator,
            item(t!("Uzak depodan getir (fetch)"), L::CloudDownload, None, "Getiriliyor", git::fetch),
            Item::Separator,
        ]);
    }
    {
        // 组内扩展：Git 操作面板（状态 / 历史 / 体积 / 规则 / 备份 / 清理）
        let root = root.clone();
        let base = current.clone().unwrap_or_else(|| root.clone());
        items.push(Item::action(
            "Git 操作面板…",
            MenuIcon::Lucide(L::GitCommitHorizontal),
            move |_, cx| crate::git_panel_view::open(root.clone(), base.clone(), cx),
        ));
        items.push(Item::Separator);
    }
    {
        // 组内扩展：仓库体积（只读，数据来自 rf-gitops）
        let root = root.clone();
        items.push(Item::action(
            "仓库体积…",
            MenuIcon::Lucide(L::GitBranch),
            move |_, cx| crate::git_size_view::open(root.clone(), cx),
        ));
        items.push(Item::Separator);
    }
    {
        let (view, root, cur) = (view.clone(), root.clone(), current.clone());
        items.push(Item::action(t!("Değişiklikleri kaydet (commit)…"), MenuIcon::Lucide(L::GitCommitHorizontal), move |window, cx| commit_dialog(view.clone(), root.clone(), cur.clone(), window, cx)));
    }
    {
        let (view, root, current) = (view.clone(), root.clone(), remote.clone());
        let label = if remote.is_some() { t!("Uzak depo adresini değiştir…") } else { t!("Uzak depoya bağla…") };
        items.push(Item::action(label, MenuIcon::Lucide(L::Link), move |window, cx| connect_dialog(view.clone(), root.clone(), current.clone(), window, cx)));
    }
    fluent_menu::show(Menu { quick: Vec::new(), items }, pos, window, cx);
}

fn repo_name(root: &Path) -> String {
    rf_core::history::display_name(root)
}

fn run_op(cx: &mut App, title: String, root: PathBuf, op: fn(&Path, &mut dyn FnMut(&str)) -> anyhow::Result<()>, view: View) {
    crate::status_center::start_with(
        cx,
        title,
        move |t| {
            op(&root, &mut |line: &str| (t.on_progress)(0, 0, Some(line.to_string())))?;
            Ok(true)
        },
        Some(Box::new(move |_, cx| refresh(&view, cx))),
    );
}

/// "Commit changes…": 默认用 addv 把当前文件夹及子目录里符合白名单类型的改动加入暂存区并提交，
/// 也可以切换成其它平台类型集（类型集与列表来自本机 ~/.gitconfig 里实际存在的别名，只显示别名命令名）。
///
/// 提交范围：总是以当前文件夹为界（`scope`），并且用 `git commit --only -- <文件…>` 只提交本次
/// 挑出来的文件，不会把暂存区里其它已暂存内容（例如别处之前 addv 留下的）一起提交。
/// 「当前文件夹全部改动」选项曾导致提交整个仓库，已移除。
fn commit_dialog(view: View, root: PathBuf, current: Option<PathBuf>, window: &mut Window, cx: &mut App) {
    let modes = rf_gitops::ops::add_modes(&rf_gitops::ops::read_gitconfig_alias());
    let addv = modes.iter().find(|m| m.name == "addv").cloned();
    // 当前文件夹相对仓库根（`/` 分隔）；在仓库根打开时为空，表示整个仓库。
    let scope = current
        .as_deref()
        .and_then(|c| c.strip_prefix(&root).ok())
        .map(|r| r.to_string_lossy().replace('\\', "/"))
        .filter(|r| !r.is_empty());
    // 行1 = 加入方式（只有 addv，默认选中；原「当前文件夹全部改动」已删除），行2 = 平台类型集（默认不切换）。
    let row1 = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let row2 = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let platforms: Vec<rf_gitops::ops::AddMode> = modes.iter().filter(|m| m.name != "addv").cloned().collect();
    let mut platform_options: Vec<SharedString> = vec![t!("Do not switch").into()];
    for m in &platforms {
        platform_options.push(m.name.clone().into());
    }
    let mut stage_options: Vec<SharedString> = Vec::new();
    if addv.is_some() {
        stage_options.push("addv".into());
    }

    let mut preview = String::from("将执行（按所选组合）：\n· addv：在当前文件夹范围内按白名单类型挑出有改动的文件 → git add -- <文件…> → git commit --only -- <同样的文件>\n· 平台类型集：在当前文件夹范围内按该集合的类型挑出有改动的文件 → 同样只提交这些文件\n然后：git commit -m \"<提交说明>\"（--only 只提交本次加入的文件，暂存区里其它已暂存内容不会被带上）\n\n完整命令行会在任务开始时原样显示；.gitignore 白名单之外的文件不会被加入");
    if addv.is_none() {
        preview.push_str("\n\n~/.gitconfig 里没有 addv 别名；请先在「规则」页生成 addv，或选择平台类型集。");
    }
    if platforms.is_empty() {
        preview.push_str("\n\n~/.gitconfig 里没有其它别名类型集，可在「规则」页新建。");
    }

    let (view2, root2) = (view.clone(), root.clone());
    let addv2 = addv.clone();
    let platforms2 = platforms.clone();
    let s2 = row2.clone();
    let scope2 = scope.clone();
    let go = Button::new(t!("Kaydet"), Kind::Primary, move |msg, _, cx| {
        let msg = msg.unwrap_or_default().trim().to_string();
        if msg.is_empty() {
            return Err(t!("Ne değiştiğini kısaca yazın").into());
        }
        let chosen = match s2.get().checked_sub(1).and_then(|i| platforms2.get(i)) {
            Some(m) => Some((m.name.clone(), m.types.clone())),
            None => addv2.as_ref().map(|m| (m.name.clone(), m.types.clone())),
        };
        let Some((mode_name, types)) = chosen else {
            return Err("~/.gitconfig 里没有 addv 别名；请先在「规则」页生成 addv，或选择平台类型集".into());
        };
        run_commit(cx, root2.clone(), view2.clone(), mode_name, types, scope2.clone(), msg);
        Ok(())
    });
    let mut choices = Vec::new();
    if !stage_options.is_empty() {
        choices.push(prompt::Choice {
            label: "加入方式".into(),
            options: stage_options,
            selected: row1,
        });
    }
    if !platforms.is_empty() {
        choices.push(prompt::Choice {
            label: "平台类型集".into(),
            options: platform_options,
            selected: row2,
        });
    }
    prompt::show_with(
        t!("Değişiklikleri kaydet"),
        Some(match &scope {
            Some(rel) => format!("在 {rel}/ 及子目录里按白名单类型用 addv 加入并提交改动（只提交本次挑出的文件，不会带上其它已暂存内容）；也可以切换成某个平台类型集。\n\n{preview}"),
            None => format!("在仓库根目录按白名单类型用 addv 加入并提交改动（只提交本次挑出的文件，不会带上其它已暂存内容）；也可以切换成某个平台类型集。\n\n{preview}"),
        }),
        Some((String::new(), t!("Örneğin: Kapak resmi güncellendi").to_string())),
        choices,
        vec![go, Button::cancel()],
        window,
        cx,
    );
}

/// 执行一次按白名单类型集的提交：先在后台读仓库状态，在当前文件夹范围内按 `types` 挑出有改动的文件，
/// 再执行 `git add -- <文件…>` + `git commit --only -- <文件…>`。命令与输出在 Status Center 里逐条回显。
fn run_commit(cx: &mut App, root: PathBuf, view: View, mode: String, types: Vec<String>, scope: Option<String>, msg: String) {
    let title = format!("提交 {}", repo_name(&root));
    crate::status_center::start_with(
        cx,
        title,
        move |t| {
            let git = rf_gitops::Git::new();
            let entries = rf_gitops::status::status(&git, &root, false)
                .map_err(|e| anyhow::anyhow!("读取仓库状态失败：{e}"))?;
            let entries: Vec<_> = entries
                .into_iter()
                .filter(|e| match &scope {
                    Some(rel) => e.path == *rel || e.path.starts_with(&format!("{rel}/")),
                    None => true,
                })
                .collect();
            let paths = rf_gitops::ops::paths_of_types(&entries, &types);
            if paths.is_empty() {
                let where_ = match &scope {
                    Some(rel) => format!("当前文件夹 {rel}/ 下"),
                    None => "仓库里".to_string(),
                };
                return Err(anyhow::anyhow!("{where_}没有符合 {mode} 白名单类型的改动文件"));
            }
            let plan = rf_gitops::ops::plan_commit_with(&rf_gitops::ops::AddSpec::Paths(paths), &msg, false);
            (t.on_progress)(0, 0, Some(format!("$ {}", plan.commands_text())));
            let result = rf_gitops::ops::execute(&git, &root, &plan, &mut |line| {
                (t.on_progress)(0, 0, Some(line.to_string()));
            });
            for step in &result.steps {
                if !step.stdout.trim().is_empty() {
                    (t.on_progress)(0, 0, Some(step.stdout.trim_end().to_string()));
                }
                if !step.stderr.trim().is_empty() {
                    (t.on_progress)(0, 0, Some(step.stderr.trim_end().to_string()));
                }
            }
            if let Some(step) = result.failed_command() {
                let advice = rf_gitops::ops::explain(&step.stderr, &step.stdout);
                let mut msg = format!("失败命令：{}\n{}", step.command, step.stderr.trim());
                if let Some(a) = advice {
                    msg.push('\n');
                    msg.push_str(&a.headline);
                    for n in a.next {
                        msg.push_str(&format!("\n→ {n}"));
                    }
                }
                return Err(anyhow::anyhow!(msg));
            }
            Ok(true)
        },
        Some(Box::new(move |_, cx| refresh(&view, cx))),
    );
}

/// "Connect to a remote…" / "Change remote address…": sets `origin`; "Connect and push" also
/// sends the current branch (with upstream) right away.
fn connect_dialog(view: View, root: PathBuf, current: Option<String>, window: &mut Window, cx: &mut App) {
    let start = |push: bool, view: View, root: PathBuf| {
        move |url: Option<String>, _: &mut Window, cx: &mut App| -> Result<(), String> {
            let url = url.unwrap_or_default().trim().to_string();
            if url.is_empty() {
                return Err(t!("Depo adresini girin").into());
            }
            let (root, view) = (root.clone(), view.clone());
            let title = format!("{} {}", t!("Uzak depoya bağlanıyor:"), repo_name(&root));
            crate::status_center::start_with(
                cx,
                title,
                move |t| {
                    git::connect_remote(&root, &url)?;
                    if push {
                        git::push(&root, &mut |line: &str| (t.on_progress)(0, 0, Some(line.to_string())))?;
                    }
                    Ok(true)
                },
                Some(Box::new(move |_, cx| refresh(&view, cx))),
            );
            Ok(())
        }
    };
    let mut buttons = Vec::new();
    if current.is_none() {
        buttons.push(Button::new(t!("Bağla ve gönder"), Kind::Primary, start(true, view.clone(), root.clone())));
        buttons.push(Button::new(t!("Yalnızca bağla"), Kind::Normal, start(false, view.clone(), root.clone())));
    } else {
        buttons.push(Button::new(t!("Değiştir"), Kind::Primary, start(false, view.clone(), root.clone())));
    }
    buttons.push(Button::cancel());
    prompt::show(
        if current.is_none() { t!("Uzak depoya bağla") } else { t!("Uzak depo adresi") },
        Some(t!("GitHub, GitLab ya da başka bir sunucudaki boş bir deponun adresi. Önce orada bir depo oluşturun.").to_string()),
        Some((current.unwrap_or_default(), "https://github.com/kullanici/depo.git".to_string())),
        buttons,
        window,
        cx,
    );
}

/// "Initialize Git repository" for a folder that is not in one.
pub fn init_repo(view: View, dir: PathBuf, cx: &mut App) {
    let title = format!("{} {}", t!("Git deposu başlatılıyor:"), repo_name(&dir));
    crate::status_center::start_with(
        cx,
        title,
        move |_| {
            git::init(&dir)?;
            Ok(true)
        },
        Some(Box::new(move |_, cx| refresh(&view, cx))),
    );
}

/// "Clone repository…": asks for the address, clones into a new folder inside `dir`.
pub fn clone_dialog(view: View, dir: PathBuf, window: &mut Window, cx: &mut App) {
    let go = Button::new(t!("Klonla"), Kind::Primary, move |url, _, cx| {
        let url = url.unwrap_or_default().trim().to_string();
        if url.is_empty() {
            return Err(t!("Depo adresini girin").into());
        }
        let (dir, view) = (dir.clone(), view.clone());
        let title = format!("{} {}", t!("Klonlanıyor:"), url.rsplit('/').next().unwrap_or(&url).trim_end_matches(".git"));
        crate::status_center::start_with(
            cx,
            title,
            move |t| {
                git::clone(&url, &dir, &mut |line: &str| (t.on_progress)(0, 0, Some(line.to_string())))?;
                Ok(true)
            },
            Some(Box::new(move |_, cx| {
                if let Some(v) = view.upgrade() {
                    v.update(cx, |v, cx| v.refresh(cx));
                }
            })),
        );
        Ok(())
    });
    prompt::show(
        t!("Depoyu klonla"),
        Some(t!("Depo bu klasörün içinde yeni bir klasöre klonlanır.").to_string()),
        Some((String::new(), "https://github.com/kullanici/depo.git".to_string())),
        vec![go, Button::cancel()],
        window,
        cx,
    );
}

/// Branch list (local, then remote) with "New branch…"; picking one switches to it.
pub fn branch_menu(view: View, root: PathBuf, pos: Point<Pixels>, window: &mut Window, cx: &mut App) {
    let handle = window.window_handle();
    let task = cx.background_executor().spawn({
        let root = root.clone();
        async move { git::branches(&root) }
    });
    cx.spawn(async move |cx| {
        let branches = match task.await {
            Ok(b) => b,
            Err(e) => {
                log::warn!("git branches: {e:#}");
                return;
            }
        };
        let _ = cx.update_window(handle, |_, window, cx| {
            let mut items = Vec::new();
            {
                let (view, root) = (view.clone(), root.clone());
                items.push(Item::action(t!("Yeni dal oluştur…"), MenuIcon::Lucide(L::GitBranchPlus), move |window, cx| {
                    new_branch_dialog(view.clone(), root.clone(), window, cx)
                }));
            }
            items.push(Item::Separator);
            let mut remote = Vec::new();
            let mut deletable = Vec::new();
            for b in branches {
                let hint = match (b.ahead, b.behind) {
                    (0, 0) => None,
                    (a, 0) => Some(format!("↑{a}")),
                    (0, d) => Some(format!("↓{d}")),
                    (a, d) => Some(format!("↑{a} ↓{d}")),
                };
                let (dview, droot) = (view.clone(), root.clone());
                let (view, root, name) = (view.clone(), root.clone(), b.name.clone());
                let is_head = b.is_head;
                let mut it = Item::action(b.name.clone(), MenuIcon::Lucide(L::GitBranch), move |window, cx| {
                    if !is_head {
                        checkout(view.clone(), root.clone(), name.clone(), CheckoutMode::Normal, window, cx)
                    }
                })
                .checked(b.is_head);
                if let Some(h) = hint {
                    it = it.hint(h);
                }
                if b.is_remote {
                    remote.push(it);
                } else {
                    items.push(it);
                    // (git refuses to delete the branch you are on)
                    if !b.is_head {
                        let (view, root, name) = (dview, droot, b.name.clone());
                        deletable.push(Item::action(b.name.clone(), MenuIcon::Lucide(L::GitBranch), move |window, cx| {
                            delete_branch_dialog(view.clone(), root.clone(), name.clone(), false, window, cx)
                        }));
                    }
                }
            }
            if !deletable.is_empty() {
                items.push(Item::Separator);
                items.push(Item::sub(t!("Dal sil"), MenuIcon::Lucide(L::Trash), deletable));
            }
            if !remote.is_empty() {
                items.push(Item::Separator);
                items.push(Item::sub(t!("Uzak dallar"), MenuIcon::Lucide(L::Cloud), remote));
            }
            fluent_menu::show(Menu { quick: Vec::new(), items }, pos, window, cx);
        });
    })
    .detach();
}

fn checkout(view: View, root: PathBuf, branch: String, mode: CheckoutMode, window: &mut Window, cx: &mut App) {
    let handle = window.window_handle();
    let task = cx.background_executor().spawn({
        let (root, branch) = (root.clone(), branch.clone());
        async move { git::checkout(&root, &branch, mode).map_err(|e| format!("{e:#}")) }
    });
    cx.spawn(async move |cx| {
        let r = task.await;
        let _ = cx.update_window(handle, |_, window, cx| match r {
            Ok(()) => refresh(&view, cx),
            Err(e) if e.starts_with(t!("Dal değiştirilemedi: yerel değişiklikler çakışıyor. Değişiklikleri saklayın ya da atın.")) && matches!(mode, CheckoutMode::Normal) => {
                // Files asks what to do with uncommitted changes
                let (v1, r1, b1) = (view.clone(), root.clone(), branch.clone());
                let (v2, r2, b2) = (view.clone(), root.clone(), branch.clone());
                prompt::show(
                    t!("Kaydedilmemiş değişiklikler var"),
                    Some(format!("{} \"{branch}\"", t!("Değişikliklerinizle ne yapılsın? Geçilecek dal:"))),
                    None,
                    vec![
                        Button::new(t!("Yanımda götür"), Kind::Primary, move |_, window, cx| {
                            checkout(v1.clone(), r1.clone(), b1.clone(), CheckoutMode::Stash, window, cx);
                            Ok(())
                        }),
                        Button::new(t!("Değişiklikleri at"), Kind::Danger, move |_, window, cx| {
                            checkout(v2.clone(), r2.clone(), b2.clone(), CheckoutMode::Discard, window, cx);
                            Ok(())
                        }),
                        Button::cancel(),
                    ],
                    window,
                    cx,
                );
            }
            Err(e) => error_dialog(t!("Dal değiştirilemedi"), e, window, cx),
        });
    })
    .detach();
}

/// Asks, then deletes a local branch. A branch with commits that are in no other branch is
/// refused by git: the question is asked again (`force`), saying so.
fn delete_branch_dialog(view: View, root: PathBuf, branch: String, force: bool, window: &mut Window, cx: &mut App) {
    let msg = if force {
        format!("\"{branch}\" {}", t!("başka bir dala birleştirilmemiş: silinirse bu daldaki commit'lere artık bir daldan ulaşılamaz."))
    } else {
        format!("\"{branch}\" {}", t!("yerel dalı silinecek. Uzak depodaki dal olduğu gibi kalır."))
    };
    let label = if force { t!("Yine de sil") } else { t!("Sil") };
    prompt::show(
        t!("Dal silinsin mi?"),
        Some(msg),
        None,
        vec![
            Button::new(label, Kind::Danger, move |_, window, cx| {
                let handle = window.window_handle();
                let task = cx.background_executor().spawn({
                    let (root, branch) = (root.clone(), branch.clone());
                    async move { git::delete_branch(&root, &branch, force).map_err(|e| format!("{e:#}")) }
                });
                let (view, root, branch) = (view.clone(), root.clone(), branch.clone());
                cx.spawn(async move |cx| {
                    let r = task.await;
                    let _ = cx.update_window(handle, |_, window, cx| match r {
                        Ok(()) => refresh(&view, cx),
                        Err(e) if !force && e.contains("not fully merged") => delete_branch_dialog(view.clone(), root.clone(), branch.clone(), true, window, cx),
                        Err(e) => error_dialog(t!("Dal silinemedi"), e, window, cx),
                    });
                })
                .detach();
                Ok(())
            }),
            Button::cancel(),
        ],
        window,
        cx,
    );
}

fn error_dialog(title: &str, message: String, window: &mut Window, cx: &mut App) {
    prompt::show(title.to_string(), Some(crate::i18n::td(&message)), None, vec![Button::new(t!("Tamam"), Kind::Primary, |_, _, _| Ok(()))], window, cx);
}

fn new_branch_dialog(view: View, root: PathBuf, window: &mut Window, cx: &mut App) {
    prompt::show(
        t!("Yeni dal"),
        Some(t!("Yeni dal geçerli daldan oluşturulur ve ona geçilir.").to_string()),
        Some((String::new(), t!("Dal adı").to_string())),
        vec![
            Button::new(t!("Oluştur"), Kind::Primary, move |value, window, cx| {
                let name = value.unwrap_or_default().trim().to_string();
                if !git::is_valid_branch_name(&name) {
                    return Err(t!("Geçersiz dal adı (boşluk, .., ~ ^ : ? * [ \\ kullanılamaz)").to_string());
                }
                let (view, root) = (view.clone(), root.clone());
                let handle = window.window_handle();
                let task = cx.background_executor().spawn({
                    let (root, name) = (root.clone(), name.clone());
                    async move { git::create_branch(&root, &name, None, true).map_err(|e| format!("{e:#}")) }
                });
                cx.spawn(async move |cx| {
                    let r = task.await;
                    let _ = cx.update_window(handle, |_, window, cx| match r {
                        Ok(()) => refresh(&view, cx),
                        Err(e) => error_dialog(t!("Dal oluşturulamadı"), e, window, cx),
                    });
                })
                .detach();
                Ok(())
            }),
            Button::cancel(),
        ],
        window,
        cx,
    );
}
