//! 执行 `git` 子进程的唯一出口。
//!
//! 设计约束（与 rustyfiles 上游一致，见 `crates/rf-win/src/git.rs` 的模块注释）：
//! - 一律调用用户机器上的 `git`，不链接 libgit2，保证忽略规则、钩子、子模块行为与命令行完全一致；
//! - 阻塞调用，调用方负责放到后台线程 / executor，绝不在 UI 线程执行；
//! - Windows 上创建进程不弹控制台窗口。

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 一次可取消的 Git 调用句柄。
#[derive(Debug, Clone)]
pub struct Git {
    program: PathBuf,
}

impl Default for Git {
    fn default() -> Self {
        Self::new()
    }
}

impl Git {
    /// 使用 PATH 中的 `git`。
    pub fn new() -> Self {
        Self {
            program: PathBuf::from("git"),
        }
    }

    /// 使用指定的 git 可执行文件（对应上游 `rf_win::git_program` 解析出的路径）。
    pub fn at(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
        }
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    /// 自检：`git --version` 是否可用。
    pub fn version(&self) -> Result<String> {
        let out = self.command(Path::new("."), &["--version"]).output()?;
        if !out.status.success() {
            bail!("git --version 退出码 {}", out.status);
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn command(&self, repo: &Path, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.program);
        // 关闭路径引号转义：中文/空格路径按原样输出，避免聚合时拿到 `\351\251\261` 这种转义串。
        cmd.arg("-c").arg("core.quotepath=false");
        // 统一加 -C，避免调用方切换当前目录；-C 对 --version 之类无害。
        cmd.arg("-C").arg(repo);
        cmd.args(args);
        cmd.env("GIT_TERMINAL_PROMPT", "0"); // 绝不在后台等待终端输入
        cmd.env("GIT_OPTIONAL_LOCKS", "0"); // 只读命令不抢 index.lock
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd
    }

    /// 同步执行并收集输出。
    pub fn run(&self, repo: &Path, args: &[&str]) -> Result<Output> {
        self.command(repo, args)
            .output()
            .with_context(|| format!("执行 git {} 失败", args.join(" ")))
    }

    /// 执行并要求成功，返回去掉结尾换行的 stdout 文本。
    pub fn text(&self, repo: &Path, args: &[&str]) -> Result<String> {
        let out = self.run(repo, args)?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            bail!("git {} 失败：{}", args.join(" "), err.trim());
        }
        let s = String::from_utf8_lossy(&out.stdout).to_string();
        Ok(s.trim_end_matches(['\n', '\r']).to_string())
    }

    /// 执行并要求成功，返回原始字节（配对 `-z` 使用）。
    pub fn bytes(&self, repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
        let out = self.run(repo, args)?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            bail!("git {} 失败：{}", args.join(" "), err.trim());
        }
        Ok(out.stdout)
    }

    /// 异步管道喂 stdin 并收集输出（`git check-ignore --stdin` 这类批量查询）。
    pub fn run_with_stdin(&self, repo: &Path, args: &[&str], input: &[u8]) -> Result<Output> {
        use std::io::Write;
        let mut child = self
            .command(repo, args)
            .stdin(Stdio::piped())
            .spawn()
            .with_context(|| format!("启动 git {} 失败", args.join(" ")))?;
        if let Some(mut stdin) = child.stdin.take() {
            let data = input.to_vec();
            // 超过管道缓冲时写入会阻塞，必须另起线程写，否则与大输出形成死锁。
            std::thread::spawn(move || {
                let _ = stdin.write_all(&data);
            });
        }
        child
            .wait_with_output()
            .with_context(|| format!("等待 git {} 失败", args.join(" ")))
    }

    /// 流式执行：逐行回调，支持取消与超时。
    ///
    /// 用于 `rev-list --objects --all` 这类可能跑数分钟的命令；回调返回后立即检查取消标记。
    pub fn stream(
        &self,
        repo: &Path,
        args: &[&str],
        cancel: Option<&Arc<AtomicBool>>,
        timeout: Option<Duration>,
        mut on_line: impl FnMut(&str),
    ) -> Result<()> {
        let started = Instant::now();
        let mut child: Child = self
            .command(repo, args)
            .spawn()
            .with_context(|| format!("启动 git {} 失败", args.join(" ")))?;

        let stdout = child
            .stdout
            .take()
            .context("无法读取 git 子进程的 stdout")?;
        let reader = BufReader::with_capacity(1 << 16, stdout);

        let mut cancelled = false;
        for line in reader.lines() {
            if let Some(flag) = cancel
                && flag.load(Ordering::Relaxed)
            {
                cancelled = true;
                break;
            }
            if let Some(limit) = timeout
                && started.elapsed() > limit
            {
                let _ = child.kill();
                let _ = child.wait();
                bail!("git {} 超时（{:?}）", args.join(" "), limit);
            }
            match line {
                Ok(l) => on_line(&l),
                Err(e) => {
                    let _ = child.kill();
                    bail!("读取 git 输出失败：{e}");
                }
            }
        }

        if cancelled {
            let _ = child.kill();
            let _ = child.wait();
            bail!("已取消");
        }

        let status = child.wait()?;
        if !status.success() {
            let mut err = String::new();
            if let Some(mut e) = child.stderr.take() {
                use std::io::Read;
                let _ = e.read_to_string(&mut err);
            }
            bail!("git {} 退出码 {}：{}", args.join(" "), status, err.trim());
        }
        Ok(())
    }

    /// 仓库根目录（向上找到 `.git`）。不是仓库时返回 `None`。
    pub fn repo_root(&self, dir: &Path) -> Option<PathBuf> {
        let out = self
            .run(dir, &["rev-parse", "--show-toplevel"])
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if text.is_empty() {
            None
        } else {
            Some(PathBuf::from(text))
        }
    }

    /// 当前 HEAD 的提交号（空仓库返回 `None`）。
    pub fn head(&self, repo: &Path) -> Option<String> {
        let out = self.run(repo, &["rev-parse", "HEAD"]).ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!s.is_empty()).then_some(s)
    }
}

/// 取消标记的便捷构造。
pub fn cancel_flag() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}
