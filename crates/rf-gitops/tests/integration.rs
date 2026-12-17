//! 端到端测试：在临时目录里建真实 Git 仓库，验证两列体积、状态解析与自检。

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rf_gitops::rules::{self, RulesSource};
use rf_gitops::size::{self, DirSize, SizeOptions};
use rf_gitops::status::{self, EntryKind};
use rf_gitops::Git;

struct TempRepo {
    path: PathBuf,
    git: Git,
}

impl TempRepo {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "rf-gitops-test-{}-{tag}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        let git = Git::new();
        git.run(&path, &["init"]).unwrap();
        git.run(&path, &["config", "user.email", "test@example.com"])
            .unwrap();
        git.run(&path, &["config", "user.name", "rf-gitops-test"])
            .unwrap();
        git.run(&path, &["config", "commit.gpgsign", "false"])
            .unwrap();
        Self { path, git }
    }

    fn write(&self, rel: &str, bytes: &[u8]) {
        let p = self.path.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(p, bytes).unwrap();
    }

    fn remove(&self, rel: &str) {
        std::fs::remove_file(self.path.join(rel)).unwrap();
    }

    fn commit(&self, msg: &str) {
        self.git.run(&self.path, &["add", "-A"]).unwrap();
        let out = self.git.run(&self.path, &["commit", "-m", msg]).unwrap();
        assert!(
            out.status.success(),
            "commit 失败：{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn bytes(n: usize) -> Vec<u8> {
    vec![b'a'; n]
}

#[test]
fn snapshot_counts_each_level() {
    let repo = TempRepo::new("snapshot");
    repo.write("src/top.v", &bytes(100));
    repo.write("src/sub/clk.v", &bytes(50));
    repo.write("doc/a.md", &bytes(7));
    repo.commit("init");

    let m = size::snapshot(&repo.git, repo.path(), "HEAD").unwrap();
    assert_eq!(m[""], 157);
    assert_eq!(m["src"], 150);
    assert_eq!(m["src/sub"], 50);
    assert_eq!(m["doc"], 7);
    // 文件本身不是目录键
    assert!(!m.contains_key("src/top.v"));
}

#[test]
fn history_keeps_deleted_files() {
    let repo = TempRepo::new("history");
    repo.write("src/top.v", &bytes(100));
    repo.write("src/sub/clk.v", &bytes(50));
    repo.commit("init");
    repo.remove("src/sub/clk.v");
    repo.commit("删除 clk");

    let snap = size::snapshot(&repo.git, repo.path(), "HEAD").unwrap();
    assert_eq!(snap.get("src/sub").copied().unwrap_or(0), 0);

    let (hist, objects) = size::history(&repo.git, repo.path(), None, None, &mut |_| {}).unwrap();
    assert!(objects >= 2, "应至少统计到两个 blob，实际 {objects}");
    assert_eq!(hist["src/sub"], 50, "删除的文件仍占历史空间");
    assert_eq!(hist[""], 150);
    assert!(hist["src/sub"] > snap.get("src/sub").copied().unwrap_or(0));
}

#[test]
fn measure_fills_both_columns_without_cache() {
    let repo = TempRepo::new("measure");
    repo.write("rtl/a.v", &bytes(10));
    repo.commit("init");

    let report = size::measure(
        &repo.git,
        repo.path(),
        &SizeOptions {
            use_cache: false,
            ..Default::default()
        },
        None,
        &mut |_, _| {},
    )
    .unwrap();

    let d = report.get("rtl");
    assert_eq!(d.snapshot, 10);
    assert!(d.history_known());
    assert_eq!(d.history, 10);
    assert!(report.history_error.is_none());
    assert!(!report.ranked().is_empty());
    // 未扫描的目录必须返回 UNKNOWN，而不是 0
    assert_eq!(report.get("不存在").history, DirSize::UNKNOWN);
}

#[test]
fn status_separates_untracked_and_ignored() {
    let repo = TempRepo::new("status");
    repo.write(".gitignore", b"*.log\n");
    repo.write("keep.v", &bytes(1));
    repo.commit("init");
    repo.write("new.v", &bytes(1));
    repo.write("noise.log", &bytes(1));

    let entries = status::status(&repo.git, repo.path(), true).unwrap();
    let kind_of = |p: &str| entries.iter().find(|e| e.path == p).map(|e| e.kind);
    assert_eq!(kind_of("new.v"), Some(EntryKind::Untracked));
    assert_eq!(kind_of("noise.log"), Some(EntryKind::Ignored));

    let counts = status::total_counts(&entries);
    assert_eq!(counts.untracked, 1);
    assert_eq!(counts.ignored, 1);

    let visible = entries
        .iter()
        .filter(|e| status::Filter::HideUncommitted.allows(e.kind))
        .count();
    assert_eq!(visible, 0, "默认筛选下不应看到未入库文件");

    // 修改已跟踪文件 → 计入 modified
    repo.write("keep.v", &bytes(2));
    let entries = status::status(&repo.git, repo.path(), false).unwrap();
    assert!(entries.iter().any(|e| e.path == "keep.v" && e.kind == EntryKind::Modified));
}

#[test]
fn self_check_matches_history() {
    let repo = TempRepo::new("selfcheck");
    repo.write("a/x.v", &bytes(30));
    repo.write("a/y.v", &bytes(70));
    repo.write("b/z.v", &bytes(5));
    repo.commit("init");
    repo.write("a/x.v", &bytes(31));
    repo.commit("改 x");

    let (hist, _) = size::history(&repo.git, repo.path(), None, None, &mut |_| {}).unwrap();
    let independent = size::self_check_dir(&repo.git, repo.path(), "a", None).unwrap();
    assert_eq!(hist["a"], independent, "两条命令路径必须得到同一个数");
}

#[test]
fn merge_with_conflict_stops_and_marks_conflicted() {
    use rf_gitops::ops;

    let repo = TempRepo::new("merge");
    repo.write("a.txt", b"base\n");
    repo.commit("base");
    let base_branch = repo
        .git
        .text(repo.path(), &["symbolic-ref", "--short", "HEAD"])
        .unwrap();
    repo.git.run(repo.path(), &["checkout", "-q", "-b", "feat"]).unwrap();
    repo.write("a.txt", b"feat\n");
    repo.commit("feat");
    repo.git.run(repo.path(), &["checkout", "-q", &base_branch]).unwrap();
    repo.write("a.txt", b"main\n");
    repo.commit("main");

    let plan = ops::plan_merge("feat", false);
    assert!(plan.commands_text().contains("git merge --no-edit feat"));
    let result = ops::execute(&repo.git, repo.path(), &plan, &mut |_| {});
    assert!(!result.ok(), "有冲突时 merge 必须失败并停在原地");
    let entries = status::status(&repo.git, repo.path(), false).unwrap();
    assert!(
        entries.iter().any(|e| e.kind == EntryKind::Conflicted),
        "冲突文件必须出现在状态里，供冲突视图处理"
    );

    // 逐块取 theirs 后写回 + add：状态里不再有冲突，且已进入暂存区
    let text = std::fs::read_to_string(repo.path().join("a.txt")).unwrap();
    let hunks = ops::parse_conflicts(&text);
    assert_eq!(hunks.len(), 1);
    let picked = ops::resolve_conflicts_take(&text, &[ops::Take::Theirs]);
    assert_eq!(picked, "feat\n");
    repo.write("a.txt", picked.as_bytes());
    let add = ops::plan_add(&["a.txt".to_string()]);
    assert!(ops::execute(&repo.git, repo.path(), &add, &mut |_| {}).ok());
    let entries = status::status(&repo.git, repo.path(), false).unwrap();
    assert!(!entries.iter().any(|e| e.kind == EntryKind::Conflicted));
}

#[test]
fn stash_push_and_pop_round_trip() {
    use rf_gitops::ops;

    let repo = TempRepo::new("stash");
    repo.write("a.txt", b"one\n");
    repo.commit("base");
    repo.write("a.txt", b"two\n");

    let push = ops::plan_stash_push("WIP test");
    assert!(ops::execute(&repo.git, repo.path(), &push, &mut |_| {}).ok());
    // Windows 下 Git 会把 LF 换成 CRLF，比较时去掉行尾差异
    let after_push = std::fs::read_to_string(repo.path().join("a.txt")).unwrap();
    assert_eq!(after_push.trim(), "one");

    let list = ops::stash_list(&repo.git, repo.path()).unwrap();
    assert_eq!(list.len(), 1, "储藏列表应有 1 条：{list:?}");

    let pop = ops::plan_stash_pop(0);
    assert!(ops::execute(&repo.git, repo.path(), &pop, &mut |_| {}).ok());
    let after_pop = std::fs::read_to_string(repo.path().join("a.txt")).unwrap();
    assert_eq!(after_pop.trim(), "two");
}

#[test]
fn tag_create_and_list() {
    use rf_gitops::ops;

    let repo = TempRepo::new("tag");
    repo.write("a.txt", b"x\n");
    repo.commit("base");
    let plan = ops::plan_tag_create("bak-20261216-1200-demo", "");
    assert!(ops::execute(&repo.git, repo.path(), &plan, &mut |_| {}).ok());
    let tags = ops::tags(&repo.git, repo.path()).unwrap();
    assert_eq!(tags[0].name, "bak-20261216-1200-demo");
}

#[test]
fn size_cache_feeds_panel_summary() {
    let repo = TempRepo::new("cache");
    repo.write("a/x.v", &bytes(1000));
    repo.write("b/y.v", &bytes(500));
    repo.commit("base");
    let _ = size::measure(
        &repo.git,
        repo.path(),
        &SizeOptions {
            use_cache: true,
            ..Default::default()
        },
        None,
        &mut |_, _| {},
    )
    .unwrap();
    let summary = size::cached_summary(repo.path());
    assert!(summary.is_some(), "扫描后应能读到体积缓存摘要");
    let (snap, hist, packed) = summary.unwrap();
    assert_eq!(snap, 1500);
    assert!(hist >= 1500 && packed > 0);
    let rows = size::cached_ranked(repo.path(), 8);
    assert!(!rows.is_empty(), "应按目录给出体积列表");
    assert!(rows.iter().all(|(d, ..)| !d.is_empty()));
}

#[test]
fn backup_precheck_reports_filter_and_big_files() {
    use rf_gitops::ops;

    let repo = TempRepo::new("precheck");
    repo.write(".gitignore", b"*.log\n");
    repo.commit("base");
    let src = repo.path().join("proj_src");
    std::fs::create_dir_all(src.join("rtl")).unwrap();
    std::fs::write(src.join("rtl/a.v"), b"0123456789").unwrap();
    std::fs::write(src.join("noise.log"), b"noise").unwrap();
    std::fs::write(src.join("big.bin"), b"01234567890123456789").unwrap();

    let sources = vec![(src.clone(), "proj".to_string())];
    let limits = ops::Limits {
        big_file: 15,
        strong_files: 1000,
        strong_bytes: 1 << 30,
    };
    let pc = ops::precheck_backup_with(
        &repo.git,
        repo.path(),
        &sources,
        "backup",
        "main",
        "bak-test",
        &limits,
        None,
    )
    .unwrap();
    assert_eq!(pc.files, 3);
    assert_eq!(pc.ignored, 1, "noise.log 应被白名单忽略");
    assert_eq!(pc.upload, 2);
    // 单源直接落在目标目录下，不再套一层源名
    assert!(pc.upload_paths.iter().any(|p| p == "backup/rtl/a.v"), "{:?}", pc.upload_paths);
    assert_eq!(pc.upload_bytes, 30);
    assert_eq!(pc.big.len(), 1, "big.bin 超过 15 字节阈值");
    assert!(pc.big[0].0.contains("big.bin"));
    assert!(pc.commands[0].contains("git add -- backup"));
    assert!(pc.strong.iter().any(|s| s.contains("单文件")));
}

#[test]
fn backup_precheck_uses_the_temporary_filter() {
    use rf_gitops::ops;

    let repo = TempRepo::new("precheck-temp-filter");
    repo.write(".gitignore", b"*.log\n");
    repo.commit("base");
    let src = repo.path().join("proj");
    std::fs::create_dir_all(src.join("rtl/.cache")).unwrap();
    std::fs::write(src.join("rtl/a.v"), b"0123456789").unwrap();
    std::fs::write(src.join("rtl/b.txt"), b"notes").unwrap();
    std::fs::write(src.join("rtl/.cache/x.v"), b"cached").unwrap();

    let filter = ops::BackupFilter {
        types: ["v".to_string()].into_iter().collect(),
        ignored_dirs: ["cache".to_string()].into_iter().collect(),
    };
    let pc = ops::precheck_backup_with(
        &repo.git,
        repo.path(),
        &[(src, "proj".to_string())],
        "backup",
        "main",
        "bak-t",
        &ops::Limits::default(),
        Some(&filter),
    )
    .unwrap();
    assert_eq!(pc.files, 3);
    assert_eq!(pc.upload, 1, "只有 rtl/a.v 通过临时规则");
    assert_eq!(pc.upload_paths, vec!["backup/rtl/a.v"]);
    assert_eq!(pc.ignored, 2);
    assert!(pc.ignored_top.iter().any(|(why, _)| why.contains("cache")));
    assert!(pc.ignored_top.iter().any(|(why, _)| why.contains(".txt")));
}

#[test]
fn copy_sources_filtered_only_copies_upload_files() {
    use rf_gitops::ops;

    let repo = TempRepo::new("copy-filtered");
    let src = temp_dir("copy-filtered-src");
    std::fs::create_dir_all(src.join("rtl/.cache")).unwrap();
    std::fs::write(src.join("rtl/a.v"), b"module a; endmodule\n").unwrap();
    std::fs::write(src.join("rtl/b.txt"), b"notes\n").unwrap();
    std::fs::write(src.join("rtl/.cache/x.v"), b"cached\n").unwrap();

    let only: std::collections::BTreeSet<String> =
        ["backup/rtl/a.v".to_string()].into_iter().collect();
    let copied = ops::copy_sources_filtered(
        repo.path(),
        &[(src.clone(), "proj".to_string())],
        "backup",
        Some(&only),
    )
    .unwrap();
    assert_eq!(copied.len(), 1);
    assert!(repo.path().join("backup/rtl/a.v").is_file());
    assert!(!repo.path().join("backup/rtl/b.txt").exists());
    assert!(!repo.path().join("backup/rtl/.cache").exists());
    assert!(!repo.path().join("backup/proj").exists(), "单源不再套源名目录");

    let _ = std::fs::remove_dir_all(&src);
}

#[test]
fn backup_precheck_respects_negated_whitelist() {
    use rf_gitops::ops;

    let repo = TempRepo::new("precheck-neg");
    repo.write(".gitignore", b"*\n!*/\n!**/*.v\n");
    // `*` 会把 .gitignore 自己也忽略，测试里强制加入
    repo.git
        .run(repo.path(), &["add", "-f", ".gitignore"])
        .unwrap();
    repo.commit("base");
    let src = repo.path().join("proj");
    std::fs::create_dir_all(src.join("rtl")).unwrap();
    std::fs::write(src.join("rtl/a.v"), b"module a; endmodule").unwrap();
    std::fs::write(src.join("rtl/b.txt"), b"notes").unwrap();

    let pc = ops::precheck_backup_with(
        &repo.git,
        repo.path(),
        &[(src, "proj".to_string())],
        "backup",
        "main",
        "bak-t",
        &ops::Limits::default(),
        None,
    )
    .unwrap();
    assert_eq!(pc.files, 2);
    assert_eq!(pc.upload, 1, "被 !**/*.v 放行的 a.v 必须算作可上传");
    assert_eq!(pc.ignored, 1, "b.txt 才应被忽略");
    assert!(
        pc.ignored_top.iter().all(|(p, _)| !p.starts_with('!')),
        "忽略原因不能来自否定规则：{:?}",
        pc.ignored_top
    );
}

#[test]
fn rules_audit_on_real_files() {
    let repo = TempRepo::new("rules");
    repo.write(
        ".gitignore",
        b"*\n!*/\n!**/*.v\n!**/*.sv\n!**/*.xdc\n!**/*.gitignore\n\n**/*.runs*/\n",
    );
    repo.write(
        "myhooks/pre-commit",
        b"allowed_extensions=(\n    \"v\" \"sv\"\n)\n",
    );
    repo.write(
        "gitconfig.txt",
        b"[alias]\n\taddv = \"!f() { find \\\"$1\\\" -iname '*.v' -o -iname '*.sv' ; }; f\"\n",
    );
    repo.commit("init");

    let src = RulesSource {
        gitignore: std::fs::read_to_string(repo.path().join(".gitignore")).unwrap(),
        pre_commit: std::fs::read_to_string(repo.path().join("myhooks/pre-commit")).unwrap(),
        gitconfig: std::fs::read_to_string(repo.path().join("gitconfig.txt")).unwrap(),
    };
    let audit = rules::audit(&src, &["addv"]);
    assert!(audit.missing_in_hook.contains("xdc"), "xdc 能 add 但会被钩子拒绝");
    assert!(audit.missing_in_addv.contains("xdc"));
    assert!(!audit.is_consistent());
    // v / sv / xdc / gitignore（规则文件自身也被放行）
    assert_eq!(audit.gitignore_types.len(), 4);
}

#[test]
fn rendered_alias_has_three_find_blocks() {
    let types: std::collections::BTreeSet<String> =
        ["gprj", "cst", "sdc", "fs", "rao"].iter().map(|s| s.to_string()).collect();
    let line = rules::render_alias("addgaoyun", &types);
    assert_eq!(line.matches("-iname '*.").count(), 15);
    assert!(line.contains("addgaoyun = \"!f()"));
    assert_eq!(line.lines().count(), 1);
}

/// 独立的临时目录（远端裸库、源目录用；`TempRepo` 只管仓库自己）。
fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path =
        std::env::temp_dir().join(format!("rf-gitops-test-{}-{tag}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&path).unwrap();
    path
}

#[test]
fn backup_chain_copies_commits_tags_and_pushes() {
    use rf_gitops::ops;

    let repo = TempRepo::new("chain");
    repo.write(".gitignore", b"*\n!*/\n!**/*.v\n!**/*.gitignore\n");
    // `*` 也忽略 .gitignore 自己，测试里强制加入
    repo.git
        .run(repo.path(), &["add", "-f", ".gitignore"])
        .unwrap();
    repo.commit("base");
    let branch = repo
        .git
        .text(repo.path(), &["symbolic-ref", "--short", "HEAD"])
        .unwrap();

    let remote = temp_dir("chain-remote");
    repo.git.run(&remote, &["init", "--bare", "."]).unwrap();
    repo.git
        .run(repo.path(), &["remote", "add", "origin", remote.to_str().unwrap()])
        .unwrap();
    let pushed = repo
        .git
        .run(repo.path(), &["push", "-u", "origin", &branch])
        .unwrap();
    assert!(
        pushed.status.success(),
        "初始推送失败：{}",
        String::from_utf8_lossy(&pushed.stderr)
    );

    // 源目录：一个白名单文件 + 一个被忽略文件
    let src = temp_dir("chain-src");
    std::fs::create_dir_all(src.join("rtl")).unwrap();
    std::fs::write(src.join("rtl/a.v"), b"module a; endmodule\n").unwrap();
    std::fs::write(src.join("noise.log"), b"noise\n").unwrap();

    let copied = ops::copy_sources(repo.path(), &[(src.clone(), "proj".to_string())], "bak").unwrap();
    assert_eq!(copied.len(), 1, "应复制出一个顶层目录");
    // 单源直接落在目标目录下，不再套一层源名
    assert!(repo.path().join("bak/rtl/a.v").is_file());

    let tag = "bak-20261216-0000-chain";
    let message = "备份: bak chain";
    let plan = ops::plan_backup("bak", message, tag, &branch);
    let r = ops::execute(&repo.git, repo.path(), &plan, &mut |_| {});
    assert!(r.ok(), "全链路应成功：{}", r.report());
    assert_eq!(r.steps.len(), 5);

    // 只有白名单文件进了库
    let files = repo.git.text(repo.path(), &["ls-files"]).unwrap();
    assert!(files.lines().any(|l| l == "bak/rtl/a.v"));
    assert!(!files.contains("noise.log"), "被忽略的文件不能入库：{files}");

    // 提交、tag、远端分支与 tag 都在
    let subject = repo.git.text(repo.path(), &["log", "-1", "--format=%s"]).unwrap();
    assert_eq!(subject, message);
    let local_tag = repo.git.text(repo.path(), &["tag", "-l", tag]).unwrap();
    assert_eq!(local_tag, tag);

    let head = repo.git.text(repo.path(), &["rev-parse", "HEAD"]).unwrap();
    let remote_head = repo
        .git
        .text(repo.path(), &["ls-remote", "origin", &branch])
        .unwrap();
    assert!(
        remote_head.starts_with(&head),
        "远端分支应指向本地 HEAD：{remote_head} vs {head}"
    );
    let remote_tags = repo
        .git
        .text(repo.path(), &["ls-remote", "--tags", "origin"])
        .unwrap();
    assert!(remote_tags.contains(tag), "远端应有 tag：{remote_tags}");

    let _ = std::fs::remove_dir_all(&remote);
    let _ = std::fs::remove_dir_all(&src);
}

#[test]
fn backup_chain_stops_on_non_fast_forward_push() {
    use rf_gitops::ops;

    let repo = TempRepo::new("chain-ff");
    repo.write(".gitignore", b"*\n!*/\n!**/*.v\n!**/*.gitignore\n");
    repo.git
        .run(repo.path(), &["add", "-f", ".gitignore"])
        .unwrap();
    repo.commit("base");
    let branch = repo
        .git
        .text(repo.path(), &["symbolic-ref", "--short", "HEAD"])
        .unwrap();

    let remote = temp_dir("ff-remote");
    repo.git.run(&remote, &["init", "--bare", "."]).unwrap();
    repo.git
        .run(repo.path(), &["remote", "add", "origin", remote.to_str().unwrap()])
        .unwrap();
    let pushed = repo
        .git
        .run(repo.path(), &["push", "-u", "origin", &branch])
        .unwrap();
    assert!(pushed.status.success());

    // 另一份 clone 先推一个提交，让本地推送变成非快进
    let clone = temp_dir("ff-clone");
    let cloned = repo
        .git
        .run(
            &clone,
            &["clone", remote.to_str().unwrap(), clone.to_str().unwrap()],
        )
        .unwrap();
    assert!(
        cloned.status.success(),
        "clone 失败：{}",
        String::from_utf8_lossy(&cloned.stderr)
    );
    repo.git
        .run(&clone, &["config", "user.email", "other@example.com"])
        .unwrap();
    repo.git
        .run(&clone, &["config", "user.name", "other"])
        .unwrap();
    repo.git
        .run(&clone, &["checkout", "-B", &branch, &format!("origin/{branch}")])
        .unwrap();
    // 文件名必须在白名单里（`*` + `!**/*.v`），否则 add -A 什么都不会暂存
    std::fs::write(clone.join("base.v"), b"other\n").unwrap();
    repo.git.run(&clone, &["add", "-A"]).unwrap();
    let committed = repo
        .git
        .run(&clone, &["commit", "-m", "remote ahead"])
        .unwrap();
    assert!(
        committed.status.success(),
        "另一份 clone 提交失败：{}",
        String::from_utf8_lossy(&committed.stderr)
    );
    let ahead = repo
        .git
        .run(&clone, &["push", "origin", &branch])
        .unwrap();
    assert!(
        ahead.status.success(),
        "另一份 clone 推送失败：{}",
        String::from_utf8_lossy(&ahead.stderr)
    );

    let src = temp_dir("ff-src");
    std::fs::create_dir_all(src.join("rtl")).unwrap();
    std::fs::write(src.join("rtl/a.v"), b"module a; endmodule\n").unwrap();
    let copied = ops::copy_sources(repo.path(), &[(src.clone(), "proj".to_string())], "bak").unwrap();
    assert_eq!(copied.len(), 1);

    let tag = "bak-20261216-0001-ff";
    let plan = ops::plan_backup("bak", "备份: bak ff", tag, &branch);
    let r = ops::execute(&repo.git, repo.path(), &plan, &mut |_| {});

    assert_eq!(
        r.failed_at,
        Some(3),
        "应在第 4 步 push 分支失败并停步：{}",
        r.report()
    );
    assert_eq!(r.steps.len(), 4, "失败后不能继续执行 push tag");
    assert!(r.steps[0].ok && r.steps[1].ok && r.steps[2].ok);
    assert!(!r.steps[3].ok);

    // 不自动回滚：本地提交和 tag 都还在
    let subject = repo.git.text(repo.path(), &["log", "-1", "--format=%s"]).unwrap();
    assert_eq!(subject, "备份: bak ff");
    let local_tag = repo.git.text(repo.path(), &["tag", "-l", tag]).unwrap();
    assert_eq!(local_tag, tag);

    // 远端没有被本地改写，也没有 tag
    let remote_tags = repo
        .git
        .text(repo.path(), &["ls-remote", "--tags", "origin"])
        .unwrap();
    assert!(!remote_tags.contains(tag), "推送失败时远端不能有 tag");
    let local_head = repo.git.text(repo.path(), &["rev-parse", "HEAD"]).unwrap();
    let remote_head = repo
        .git
        .text(repo.path(), &["ls-remote", "origin", &branch])
        .unwrap();
    assert!(
        !remote_head.starts_with(&local_head),
        "远端分支不应被非快进推送改写"
    );

    // 失败后的补救：撤销上一次本地提交，内容留在暂存区
    let undo = ops::plan_reset_soft();
    assert!(ops::execute(&repo.git, repo.path(), &undo, &mut |_| {}).ok());
    let head_after = repo.git.text(repo.path(), &["log", "-1", "--format=%s"]).unwrap();
    assert_eq!(head_after, "base", "HEAD 应退回上一个提交");
    let staged = repo
        .git
        .text(repo.path(), &["diff", "--cached", "--name-only"])
        .unwrap();
    assert!(
        staged.contains("bak/rtl/a.v"),
        "撤销提交后文件必须仍在暂存区：{staged}"
    );
    let tag_after = repo.git.text(repo.path(), &["tag", "-l", tag]).unwrap();
    assert_eq!(tag_after, tag, "撤销提交不动 tag");

    let _ = std::fs::remove_dir_all(&remote);
    let _ = std::fs::remove_dir_all(&clone);
    let _ = std::fs::remove_dir_all(&src);
}

#[test]
fn residue_lists_split_existing_and_deleted_by_size() {
    use rf_gitops::{ops, size};

    let repo = TempRepo::new("residue");
    repo.write("a.v", &bytes(300));
    repo.write("b.v", &bytes(20));
    repo.write("old/bin.bin", &bytes(500));
    repo.commit("base");
    // 同一路径改大一次：残留清单要取最大版本，并记下 2 个历史版本
    repo.write("old/bin.bin", &bytes(900));
    repo.commit("改大");
    repo.remove("old/bin.bin");
    repo.commit("删除");

    // 现有文件：只列 HEAD 里的，按大小降序
    let tracked = size::tracked_files(&repo.git, repo.path(), "HEAD").unwrap();
    let paths: Vec<&str> = tracked.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["a.v", "b.v"]);
    assert_eq!(tracked[0].bytes, 300);
    assert_eq!(tracked[1].bytes, 20);

    // 已删除文件：历史有、HEAD 没有；取最大版本，记版本数
    let deleted = size::residue_files(&repo.git, repo.path(), None, None).unwrap();
    let bin = deleted
        .iter()
        .find(|f| f.path == "old/bin.bin")
        .expect("已删除文件应出现在历史残留清单");
    assert_eq!(bin.bytes, 900, "应取该路径历史最大版本");
    assert_eq!(bin.versions, 2);
    assert!(
        !deleted.iter().any(|f| f.path == "a.v" || f.path == "b.v"),
        "HEAD 里还有的文件不能算残留：{deleted:?}"
    );

    // 多路径清理计划：备份 + 两条路径一起进重写命令
    let backup = repo.path().join("rf-backup.bundle");
    let plan = ops::plan_purge_paths(
        &repo.git,
        &["old/bin.bin".to_string(), "a.v".to_string()],
        &backup,
    );
    assert_eq!(plan.title, "从全部历史中彻底删除所选路径");
    let text = plan.commands_text();
    assert!(text.contains("bundle"), "第 1 步必须先做备份：{text}");
    assert!(
        text.contains("old/bin.bin") && text.contains("a.v"),
        "两个路径都要出现在重写命令里：{text}"
    );
    assert!(text.contains("reflog") && text.contains("gc --prune=now"));
}

#[test]
fn committing_a_folder_leaves_other_staged_changes_out() {
    use rf_gitops::ops;

    let repo = TempRepo::new("commit-folder");
    repo.write("prj/BIT/top.v", b"a\n");
    repo.write("prj/BIT/keep.v", b"k\n");
    repo.write("other/notes.txt", b"b\n");
    repo.commit("init");

    repo.write("prj/BIT/top.v", b"changed\n");
    repo.write("prj/BIT/new.v", b"new\n");
    repo.remove("prj/BIT/keep.v");
    repo.write("other/notes.txt", b"changed too\n");
    repo.write("other/extra.txt", b"extra\n");
    // 别处已经暂存的改动（例如之前一次 addv 留下的）：不能被当前文件夹的提交带上
    repo.git.run(repo.path(), &["add", "--", "other"]).unwrap();

    let plan = ops::plan_commit_with(&ops::AddSpec::Folder("prj/BIT".into()), "only BIT", false);
    assert!(plan.commands_text().contains("--only -- prj/BIT"));
    let result = ops::execute(&repo.git, repo.path(), &plan, &mut |_| {});
    assert!(result.ok());

    let mut files: Vec<String> = repo
        .git
        .text(repo.path(), &["show", "--name-only", "--format=", "HEAD"])
        .unwrap()
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| l.to_string())
        .collect();
    files.sort();
    assert_eq!(files, vec!["prj/BIT/keep.v", "prj/BIT/new.v", "prj/BIT/top.v"]);
    let staged = repo.git.text(repo.path(), &["diff", "--cached", "--name-only"]).unwrap();
    assert!(staged.contains("other/notes.txt"), "别处暂存内容应留在暂存区：{staged}");
    assert!(staged.contains("other/extra.txt"), "别处新文件应留在暂存区：{staged}");
    let subject = repo.git.text(repo.path(), &["log", "-1", "--format=%s"]).unwrap();
    assert_eq!(subject.trim(), "only BIT");
}

#[test]
fn committing_listed_paths_leaves_other_staged_changes_out() {
    use rf_gitops::ops;

    let repo = TempRepo::new("commit-paths");
    repo.write("a/top.v", b"a\n");
    repo.write("b/top.v", b"b\n");
    repo.commit("init");
    repo.write("a/top.v", b"a changed\n");
    repo.write("b/top.v", b"b changed\n");
    repo.write("b/extra.v", b"b extra\n");
    repo.git.run(repo.path(), &["add", "--", "b"]).unwrap();

    // 对应 addv / 平台类型集 / 勾选的文件：只加入并提交挑出来的路径
    let plan = ops::plan_commit_with(&ops::AddSpec::Paths(vec!["a/top.v".to_string()]), "only a", false);
    assert!(plan.commands_text().contains("--only -- a/top.v"));
    let result = ops::execute(&repo.git, repo.path(), &plan, &mut |_| {});
    assert!(result.ok());

    let files = repo.git.text(repo.path(), &["show", "--name-only", "--format=", "HEAD"]).unwrap();
    let files: Vec<&str> = files.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(files, vec!["a/top.v"]);
    let staged = repo.git.text(repo.path(), &["diff", "--cached", "--name-only"]).unwrap();
    assert!(staged.contains("b/top.v") && staged.contains("b/extra.v"), "b 的暂存内容不能被提交：{staged}");
    let status = repo.git.text(repo.path(), &["status", "--porcelain"]).unwrap();
    assert!(!status.contains("a/top.v"), "a/top.v 应已提交：{status}");
}

