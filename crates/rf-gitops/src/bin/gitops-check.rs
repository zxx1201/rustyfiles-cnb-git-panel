//! 命令行自检工具：让界面上的每个数字都能在终端复算。
//!
//! ```text
//! cargo run -p rf-gitops --bin gitops-check -- presets
//! cargo run -p rf-gitops --bin gitops-check -- audit  C:\WorkFiles\git_remote
//! cargo run -p rf-gitops --bin gitops-check -- size   C:\WorkFiles\git_remote PRJ-BACKUP
//! cargo run -p rf-gitops --bin gitops-check -- selfcheck C:\WorkFiles\git_remote PRJ-BACKUP
//! ```

use std::path::{Path, PathBuf};
use std::time::Instant;

use rf_gitops::{Git, human_bytes, rules, size, status};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match run(&args) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("错误：{e:#}");
            1
        }
    };
    std::process::exit(code);
}

fn run(args: &[String]) -> anyhow::Result<()> {
    let git = Git::new();
    match args.first().map(String::as_str) {
        Some("version") | None => {
            println!("git: {}", git.version()?);
            println!("用法：status|size|selfcheck|audit|presets|alias <参数>");
        }
        Some("presets") => {
            for p in rules::PRESETS {
                println!("{:<12} {} 类  {}", p.alias, p.types.len(), p.label);
                println!("             {}", p.note);
            }
        }
        Some("alias") => {
            let name = args.get(1).map(String::as_str).unwrap_or("addxilinx");
            let set: std::collections::BTreeSet<String> = rules::preset(name)
                .map(|p| p.types.iter().map(|s| s.to_string()).collect())
                .unwrap_or_else(|| {
                    rules::XILINX_TYPES.iter().map(|s| s.to_string()).collect()
                });
            print!("{}", rules::render_alias(name, &set));
        }
        Some("status") => {
            let repo = repo_arg(args, 1)?;
            let with_ignored = args.iter().any(|a| a == "--ignored");
            let entries = status::status(&git, &repo, with_ignored)?;
            let counts = status::total_counts(&entries);
            println!(
                "已暂存 {} · 修改 {} · 删除 {} · 冲突 {} · 未跟踪 {} · 忽略 {}",
                counts.staged,
                counts.modified,
                counts.deleted,
                counts.conflicted,
                counts.untracked,
                counts.ignored
            );
            for f in [status::Filter::HideUncommitted, status::Filter::ChangedOnly] {
                let n = entries.iter().filter(|e| f.allows(e.kind)).count();
                println!("筛选「{}」后可见 {} 条", f.label(), n);
            }
        }
        Some("size") => {
            let repo = repo_arg(args, 1)?;
            let dir = args.get(2).map(String::as_str).unwrap_or("");
            let use_cache = args.iter().any(|a| a == "--cache");
            let t0 = Instant::now();
            let report = size::measure(
                &git,
                &repo,
                &size::SizeOptions {
                    refish: "HEAD".into(),
                    use_cache,
                    history_timeout: None,
                },
                None,
                &mut |stage, done| {
                    if done % 20_000 == 0 {
                        eprintln!("[{stage:?}] {done}");
                    }
                },
            )?;
            let d = report.get(dir);
            println!("目录：{}", if dir.is_empty() { "（总计）" } else { dir });
            println!(
                "快照体积 {}（{}）",
                human_bytes(d.snapshot),
                d.snapshot
            );
            println!(
                "历史占用 {}（{}）{}",
                human_bytes(d.history),
                if d.history_known() {
                    d.history.to_string()
                } else {
                    "—".into()
                },
                if d.history_known() { "" } else { "未扫描" }
            );
            println!("对象数 {}", report.objects_scanned);
            println!(
                "历史列：{}",
                if report.history_scanned {
                    "已扫描"
                } else {
                    "未扫描/失败"
                }
            );
            if let Some(e) = &report.history_error {
                println!("历史列错误：{e}");
            }
            println!("耗时 {:?}", t0.elapsed());
            println!("\n按历史占用排序（前 15）：");
            for (name, s) in report.ranked().into_iter().take(15) {
                println!(
                    "  {:<44} 快照 {:>10}  历史 {:>10}",
                    name,
                    human_bytes(s.snapshot),
                    human_bytes(s.history)
                );
            }
        }
        Some("selfcheck") => {
            let repo = repo_arg(args, 1)?;
            let dir = args.get(2).map(String::as_str).unwrap_or("");
            let report = size::measure(
                &git,
                &repo,
                &size::SizeOptions {
                    use_cache: false,
                    ..Default::default()
                },
                None,
                &mut |_, _| {},
            )?;
            let table = report.get(dir).history;
            let independent = size::self_check_dir(&git, &repo, dir, None)?;
            println!("表内历史占用：{table}");
            println!("独立重算：    {independent}");
            if table == independent {
                println!("✅ 一致");
            } else {
                let diff = table.abs_diff(independent);
                println!("❌ 差 {diff} 字节");
                anyhow::bail!("自检不一致");
            }
        }
        Some("audit") => {
            let repo = repo_arg(args, 1)?;
            let gitconfig = args
                .get(2)
                .map(PathBuf::from)
                .or_else(|| dirs_home().map(|h| h.join(".gitconfig")));
            let src = rules::RulesSource {
                gitignore: read(repo.join(".gitignore")),
                pre_commit: {
                    // 已安装的钩子优先；没有就退回仓库里的模板
                    let installed = read(repo.join(".git/hooks/pre-commit"));
                    if installed.is_empty() {
                        read(repo.join("myhooks/pre-commit"))
                    } else {
                        installed
                    }
                },
                gitconfig: gitconfig.map(read).unwrap_or_default(),
            };
            let audit = rules::audit(
                &src,
                &[
                    "addv",
                    "addxilinx",
                    "addgaoyun",
                    "addjingwei",
                    "addother",
                    "adddoc",
                ],
            );
            println!("{}", audit.summary());
            println!(
                ".gitignore {} 类 · 钩子 {} 类 · 别名 {}",
                audit.gitignore_types.len(),
                audit.hook_types.len(),
                audit
                    .alias_types
                    .iter()
                    .map(|(k, v)| format!("{k}:{}", v.len()))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
            for (name, set) in [
                ("未在 .gitignore 放行", &audit.missing_in_gitignore),
                ("会被钩子拒绝", &audit.missing_in_hook),
                ("addv 缺少", &audit.missing_in_addv),
            ] {
                if !set.is_empty() {
                    println!(
                        "{name}：{}",
                        set.iter().cloned().collect::<Vec<_>>().join(" ")
                    );
                }
            }
        }
        Some(other) => anyhow::bail!("未知子命令 {other}"),
    }
    Ok(())
}

fn repo_arg(args: &[String], i: usize) -> anyhow::Result<PathBuf> {
    let p = args
        .get(i)
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    Ok(p)
}

fn read(p: impl AsRef<Path>) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

fn dirs_home() -> Option<PathBuf> {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .ok()
        .map(PathBuf::from)
}
