//! 三项规则的解析、审计与生成（M1 只读：只解析 + 生成预览，不落盘）。
//!
//! 团队规则是"纵深防御"：`.gitignore` 决定哪些文件可能被看见，`addv` 类别名决定加得快，
//! `pre-commit` 决定加错了也提交不上去。三者必须使用**同一份类型集**，否则会出现
//! "能 add 不能 commit" 或 "能 commit 却压根没被 add"。本模块只做一件事：把三者读出来，
//! 列出差异，并按需生成新的配置文本。

use std::collections::{BTreeMap, BTreeSet};

/// `.gitignore` 白名单的结构化视图。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Whitelist {
    /// 放行的扩展名（不含点），对应 `!**/*.v`。
    pub types: BTreeSet<String>,
    /// 递归忽略的目录名，对应 `**/*.runs*/`。
    pub ignored_dirs: BTreeSet<String>,
    /// 其它原样保留的行（注释、`*`、`!*/`、`*.xml` 等）。
    pub others: Vec<String>,
}

/// 从仓库中读到的三项规则原文。
#[derive(Debug, Clone, Default)]
pub struct RulesSource {
    pub gitignore: String,
    pub pre_commit: String,
    pub gitconfig: String,
}

/// 审计结果：三份类型集的差异，直接驱动"规则"页的红黄绿。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Audit {
    pub gitignore_types: BTreeSet<String>,
    pub hook_types: BTreeSet<String>,
    /// 别名名 → 该别名的类型集（含 `addv` 与自定义的 `addxilinx` 等）。
    pub alias_types: BTreeMap<String, BTreeSet<String>>,
    /// 在钩子或别名里有、但 `.gitignore` 没放行 → 会被静默忽略，永远 add 不进来。
    pub missing_in_gitignore: BTreeSet<String>,
    /// 在 `.gitignore` 或别名里有、但钩子不允许 → 能 add 不能 commit。
    pub missing_in_hook: BTreeSet<String>,
    /// 全局别名 `addv` 缺少的类型（其它自定义别名不参与此项）。
    pub missing_in_addv: BTreeSet<String>,
}

impl Audit {
    /// 三处完全一致才为 true（只看 `.gitignore` / 钩子 / `addv` 三方）。
    pub fn is_consistent(&self) -> bool {
        self.gitignore_types == self.hook_types
            && self
                .alias_types
                .get("addv")
                .is_some_and(|a| *a == self.gitignore_types)
            && self.missing_in_gitignore.is_empty()
            && self.missing_in_hook.is_empty()
            && self.missing_in_addv.is_empty()
    }

    /// 一句话结论，用于面板顶部。
    pub fn summary(&self) -> String {
        if self.is_consistent() {
            return format!("三处一致：{} 类文件", self.gitignore_types.len());
        }
        let mut parts = Vec::new();
        if !self.missing_in_gitignore.is_empty() {
            parts.push(format!(
                "{} 类未在 .gitignore 放行",
                self.missing_in_gitignore.len()
            ));
        }
        if !self.missing_in_hook.is_empty() {
            parts.push(format!("{} 类会被钩子拒绝", self.missing_in_hook.len()));
        }
        if !self.missing_in_addv.is_empty() {
            parts.push(format!("addv 缺 {} 类", self.missing_in_addv.len()));
        }
        format!("不一致：{}", parts.join("；"))
    }
}

// ---------------------------------------------------------------- 解析

/// 解析 `.gitignore`，抽取白名单类型与忽略目录。
pub fn parse_gitignore(text: &str) -> Whitelist {
    let mut wl = Whitelist::default();
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r').trim();
        if line.is_empty() {
            wl.others.push(String::new());
            continue;
        }
        if let Some(pat) = line.strip_prefix('!') {
            let pat = pat.trim();
            if let Some(rest) = pat.strip_prefix("**/") {
                // `!**/*.v` → 类型；`!**/*.gitignore` 也走这里
                if let Some(ext) = rest.strip_prefix("*.") {
                    if !ext.is_empty() && !ext.contains('/') && !ext.contains('*') {
                        wl.types.insert(ext.to_string());
                        continue;
                    }
                }
            }
            wl.others.push(line.to_string());
            continue;
        }
        // 递归忽略目录：`**/*.runs*/`
        if let Some(rest) = line.strip_prefix("**/")
            && let Some(inner) = rest.strip_prefix("*.")
            && let Some(name) = inner.strip_suffix("*/")
        {
            wl.ignored_dirs.insert(name.to_string());
            continue;
        }
        wl.others.push(line.to_string());
    }
    wl
}

/// 解析 `pre-commit` 里的 `allowed_extensions=( ... )`。
pub fn parse_precommit(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut inside = false;
    for line in text.lines() {
        if !inside {
            if line.contains("allowed_extensions=(") {
                inside = true;
                // 同一行可能就写完了
                if line.contains(')') {
                    collect_quoted(line, &mut out);
                    inside = false;
                }
            }
            continue;
        }
        collect_quoted(line, &mut out);
        if line.contains(')') {
            break;
        }
    }
    out
}

fn collect_quoted(line: &str, out: &mut BTreeSet<String>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let start = i + 1;
            if let Some(end) = line[start..].find('"') {
                let token = &line[start..start + end];
                if !token.is_empty() && !token.starts_with('#') {
                    out.insert(token.to_string());
                }
                i = start + end + 1;
                continue;
            }
        }
        i += 1;
    }
}

/// 解析 `~/.gitconfig` 中某个别名里出现的所有 `*.ext`。
///
/// 别名值是一整行（可能自带续行反斜杠），这里只做"取值 + 抓扩展名"，不尝试执行。
pub fn parse_alias_types(gitconfig: &str, alias: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut in_alias = false;
    let mut value = String::new();
    for line in gitconfig.lines() {
        let trimmed = line.trim_start();
        if !in_alias {
            if !trimmed.starts_with(alias) {
                continue;
            }
            let rest = trimmed[alias.len()..].trim_start();
            if !rest.starts_with('=') {
                continue;
            }
            in_alias = true;
            value.push_str(trimmed);
            // 单行写法（本项目实际情况）：立刻结束
            if value.trim_end().ends_with('"') {
                break;
            }
            continue;
        }
        value.push_str(trimmed);
        if value.trim_end().ends_with('"') {
            break;
        }
    }
    extract_wildcards(&value, &mut out);
    out
}

/// 从任意文本中抽取 `*.ext` 形式的扩展名。
pub fn extract_wildcards(text: &str, out: &mut BTreeSet<String>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'*' && bytes[i + 1] == b'.' {
            let start = i + 2;
            let mut end = start;
            while end < bytes.len() {
                let c = bytes[end] as char;
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    end += 1;
                } else {
                    break;
                }
            }
            if end > start {
                out.insert(text[start..end].to_string());
            }
            i = end;
            continue;
        }
        i += 1;
    }
}

/// 汇总审计。
pub fn audit(src: &RulesSource, aliases: &[&str]) -> Audit {
    let wl = parse_gitignore(&src.gitignore);
    let hook_types = parse_precommit(&src.pre_commit);
    let mut alias_types: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for a in aliases {
        alias_types.insert((*a).to_string(), parse_alias_types(&src.gitconfig, a));
    }

    let mut union: BTreeSet<String> = hook_types.clone();
    for set in alias_types.values() {
        union.extend(set.iter().cloned());
    }

    let mut missing_in_gitignore = BTreeSet::new();
    for t in &union {
        if !wl.types.contains(t) {
            missing_in_gitignore.insert(t.clone());
        }
    }

    let mut upper: BTreeSet<String> = wl.types.clone();
    for set in alias_types.values() {
        upper.extend(set.iter().cloned());
    }
    let missing_in_hook: BTreeSet<String> = upper.difference(&hook_types).cloned().collect();

    let addv = alias_types.get("addv").cloned().unwrap_or_default();
    let mut base: BTreeSet<String> = wl.types.clone();
    base.extend(hook_types.iter().cloned());
    let missing_in_addv: BTreeSet<String> = base.difference(&addv).cloned().collect();

    Audit {
        gitignore_types: wl.types,
        hook_types,
        alias_types,
        missing_in_gitignore,
        missing_in_hook,
        missing_in_addv,
    }
}

// ---------------------------------------------------------------- 生成

/// 生成 `.gitignore` 的白名单段（只替换这一段，不重写整个文件）。
pub fn render_gitignore_block(types: &BTreeSet<String>, ignored_dirs: &BTreeSet<String>) -> String {
    let mut s = String::new();
    s.push_str("# 第一步：全局忽略所有文件\n*\n");
    s.push_str("# 第二步：开放目录结构（否则空目录无法提交）\n!*/\n");
    s.push_str("# 第三步：白名单文件类型（由 rf-gitops 生成）\n");
    for t in types {
        s.push_str(&format!("!**/*.{t}\n"));
    }
    s.push_str("\n# 递归忽略所有包含指定名称的文件夹\n");
    for d in ignored_dirs {
        s.push_str(&format!("**/*.{d}*/\n"));
    }
    s
}

/// 生成 `pre-commit` 的 `allowed_extensions` 数组（bash 语法，整段可直接替换）。
pub fn render_precommit_array(types: &BTreeSet<String>) -> String {
    let mut s = String::from("allowed_extensions=(\n");
    let items: Vec<String> = types.iter().map(|t| format!("\"{t}\"")).collect();
    for chunk in items.chunks(8) {
        s.push_str("    ");
        s.push_str(&chunk.join(" "));
        s.push('\n');
    }
    s.push_str(")\n");
    s
}

/// 别名名是否合法（Git 别名不能以 `-` 开头，避免与选项混淆）。
pub fn is_valid_alias_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// 生成一条 `~/.gitconfig` 别名：单行、三段 find（打印 / add / 计数）、`-print0` 处理特殊字符。
///
/// 与仓库里手工维护的 `addv` 相比，这里对路径加了引号并全程使用 `-print0 | xargs -0`，
/// 因此**路径含空格也不会被拆坏**（手工版用 `for file in $files`，空格会被当成分隔符）。
pub fn render_alias(name: &str, types: &BTreeSet<String>) -> String {
    let conds: Vec<String> = types
        .iter()
        .map(|t| format!("-iname '*.{t}'"))
        .collect();
    let find = conds.join(" -o ");
    format!(
        "\t{name} = \"!f() {{ cd \\\"${{GIT_PREFIX}}\\\" || exit 1; \
if [ -d \\\"$1\\\" ]; then \
echo \\\"目标目录: $1\\\"; \
find \\\"$1\\\" -type f \\\\( {find} \\\\) -print; \
find \\\"$1\\\" -type f \\\\( {find} \\\\) -print0 | xargs -0 git add; \
count=$(find \\\"$1\\\" -type f \\\\( {find} \\\\) | wc -l); \
echo \\\"已添加 $count 个文件\\\"; \
else echo \\\"错误：目录 '$1' 不存在\\\"; fi; }}; f\"\n"
    )
}

// ---------------------------------------------------------------- 写回（M4）

/// 把类型集写回 `.gitignore`：只替换 `!**/*.ext` 这些白名单行，其余行（`*`、`!*/`、
/// 忽略目录、注释、`!**/*.xml` 这类特殊放行）原样保留。
pub fn write_gitignore_types(text: &str, types: &BTreeSet<String>) -> String {
    let mut out = String::new();
    let mut inserted = false;
    for line in text.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix('!')
            && let Some(ext) = rest.trim().strip_prefix("**/*.")
            && !ext.is_empty()
            && !ext.contains('/')
            && !ext.contains('*')
        {
            if !inserted {
                for ty in types {
                    out.push_str(&format!("!**/*.{ty}\n"));
                }
                inserted = true;
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    if !inserted {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        for ty in types {
            out.push_str(&format!("!**/*.{ty}\n"));
        }
    }
    out
}

/// 把类型集写回 `pre-commit` 的 `allowed_extensions=( ... )` 段；找不到该段时追加到末尾。
pub fn write_precommit_types(text: &str, types: &BTreeSet<String>) -> String {
    let mut out = String::new();
    let mut replaced = false;
    let mut inside = false;
    for line in text.lines() {
        let t = line.trim();
        if !inside && t.contains("allowed_extensions=(") {
            out.push_str(&render_precommit_array(types));
            replaced = true;
            if !t.ends_with(')') {
                inside = true;
            }
            continue;
        }
        if inside {
            if t == ")" || t.ends_with(')') {
                inside = false;
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    if !replaced {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&render_precommit_array(types));
    }
    out
}

/// 把类型集写回 `~/.gitconfig` 里某个别名的行；没有该别名时插到 `[alias]` 段末尾，
/// 连 `[alias]` 段都没有时追加一段。
pub fn write_alias_types(text: &str, alias: &str, types: &BTreeSet<String>) -> String {
    let rendered = render_alias(alias, types);
    let lines: Vec<&str> = text.lines().collect();

    // 1. 已有同名别名：整行替换（别名必须是单行）。
    if let Some(ix) = lines.iter().position(|line| {
        let t = line.trim();
        !t.starts_with('[')
            && t.strip_prefix(alias)
                .map(|rest| rest.trim_start().starts_with('='))
                .unwrap_or(false)
    }) {
        let mut out: Vec<String> = lines.iter().map(|s| s.to_string()).collect();
        out[ix] = rendered.trim_end_matches('\n').to_string();
        let mut s = out.join("\n");
        s.push('\n');
        return s;
    }

    // 2. 有 [alias] 段：插到该段最后一个非空行之后。
    if let Some(head) = lines
        .iter()
        .position(|l| l.trim().eq_ignore_ascii_case("[alias]"))
    {
        let mut end = head + 1;
        while end < lines.len() && !lines[end].trim().starts_with('[') {
            end += 1;
        }
        let mut out: Vec<String> = lines.iter().map(|s| s.to_string()).collect();
        out.insert(end, rendered.trim_end_matches('\n').to_string());
        let mut s = out.join("\n");
        s.push('\n');
        return s;
    }

    // 3. 没有 [alias] 段：追加一段。
    let mut s = text.to_string();
    if !s.is_empty() && !s.ends_with('\n') {
        s.push('\n');
    }
    s.push_str("[alias]\n");
    s.push_str(&rendered);
    s
}

// ---------------------------------------------------------------- 预置类型集

/// 一套类型集：名字 + 成员 + 说明。
#[derive(Debug, Clone)]
pub struct TypeSet {
    pub alias: &'static str,
    pub label: &'static str,
    pub note: &'static str,
    pub types: &'static [&'static str],
}

/// 预置的五套类型集（成员可编辑；两处带 `TODO` 的需与组内确认一次）。
pub const PRESETS: &[TypeSet] = &[
    TypeSet {
        alias: "addv",
        label: "Xilinx / 通用（现有 addv）",
        note: "与仓库当前 .gitignore 白名单完全一致，35 类",
        types: XILINX_TYPES,
    },
    TypeSet {
        alias: "addxilinx",
        label: "Xilinx Vivado / Vitis",
        note: "在 addv 基础上显式命名，便于按平台分工",
        types: XILINX_TYPES,
    },
    TypeSet {
        alias: "addgaoyun",
        label: "高云 Gowin",
        note: "工程 .gprj、约束 .cst/.sdc、布局 .fs、布线报告 .rao（TODO 与组内确认一次）",
        types: GAOYUN_TYPES,
    },
    TypeSet {
        alias: "addjingwei",
        label: "京微齐力 / JINGWEI",
        note: "工程 .prj、约束 .fdc/.sdc（TODO 与组内确认一次）",
        types: JINGWEI_TYPES,
    },
    TypeSet {
        alias: "addother",
        label: "其它平台 / 通用源码",
        note: "C/C++ 与脚本，用于非 FPGA 的小工具与自动化",
        types: OTHER_TYPES,
    },
    TypeSet {
        alias: "adddoc",
        label: "文档与图片",
        note: "说明文档、表格、图片；不含 .txt（避免日志混入）",
        types: DOC_TYPES,
    },
];

pub const XILINX_TYPES: &[&str] = &[
    "v", "sv", "vh", "vp", "edif", "xcix", "xci", "bd", "sdc", "xdc", "aoc", "xpr", "hpr", "gprj",
    "yml", "bit", "bin", "acf", "py", "ps1", "ccp", "c", "h", "elf", "bif", "bmp", "doc", "docx",
    "xlsx", "pptx", "pdf", "gitignore", "mod", "ipc", "sample",
];

pub const GAOYUN_TYPES: &[&str] = &[
    "gprj", "cst", "sdc", "fs", "rao", "v", "sv", "vh", "vhd", "bin", "ipc",
];

pub const JINGWEI_TYPES: &[&str] = &[
    "prj", "fdc", "sdc", "v", "sv", "vh", "vhd", "bin", "bit",
];

pub const OTHER_TYPES: &[&str] = &["c", "h", "cpp", "hpp", "py", "ps1", "bat", "sh", "yml", "tcl"];

pub const DOC_TYPES: &[&str] = &["doc", "docx", "xlsx", "pptx", "pdf", "bmp", "png", "jpg"];

pub fn preset(alias: &str) -> Option<&'static TypeSet> {
    PRESETS.iter().find(|p| p.alias == alias)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GITIGNORE: &str = "# 第一步\n*\n!*/\n!**/*.v\n!**/*.sv\n!**/*.pcf\n!**/*.gitignore\n\n**/*.runs*/\n**/*.cache*/\n*.xml\n";

    const PRECOMMIT: &str = "allowed_extensions=(\n    \"v\" \"sv\"\n    \"xdc\"\n)\n";

    const GITCONFIG: &str = "[alias]\n\taddv = \"!f() { find \\\"$1\\\" -iname '*.v' -o -iname '*.sv' -o -iname '*.xdc' -o -iname '*.qsf' ; }; f\"\n";

    #[test]
    fn parses_gitignore_whitelist() {
        let wl = parse_gitignore(GITIGNORE);
        assert!(wl.types.contains("v"));
        assert!(wl.types.contains("pcf"));
        assert!(wl.types.contains("gitignore"));
        assert_eq!(wl.ignored_dirs.len(), 2);
        assert!(wl.ignored_dirs.contains("runs"));
        assert!(wl.ignored_dirs.contains("cache"));
        assert!(wl.others.iter().any(|l| l == "*.xml"));
    }

    #[test]
    fn parses_precommit_array() {
        let t = parse_precommit(PRECOMMIT);
        assert_eq!(t.len(), 3);
        assert!(t.contains("xdc"));
    }

    #[test]
    fn parses_alias_types() {
        let t = parse_alias_types(GITCONFIG, "addv");
        assert_eq!(t.len(), 4);
        assert!(t.contains("qsf"));
    }

    #[test]
    fn audit_reports_three_way_gaps() {
        let src = RulesSource {
            gitignore: GITIGNORE.into(),
            pre_commit: PRECOMMIT.into(),
            gitconfig: GITCONFIG.into(),
        };
        let a = audit(&src, &["addv"]);
        // pcf 在 .gitignore，但钩子与别名都没有
        assert!(a.missing_in_hook.contains("pcf"));
        assert!(a.missing_in_addv.contains("pcf"));
        // qsf 只在别名里 → .gitignore 与钩子都缺
        assert!(a.missing_in_gitignore.contains("qsf"));
        assert!(a.missing_in_hook.contains("qsf"));
        assert!(!a.is_consistent());
        assert!(a.summary().contains("不一致"));
    }

    #[test]
    fn alias_rendering_is_single_line_and_complete() {
        let types: BTreeSet<String> = ["v", "sv", "xdc"].iter().map(|s| s.to_string()).collect();
        let line = render_alias("addxilinx", &types);
        assert!(line.starts_with("\taddxilinx = \"!f()"));
        assert_eq!(line.matches("-iname '*.").count(), 9); // 3 类 × 3 段 find
        assert!(line.contains("-print0 | xargs -0 git add"));
        assert_eq!(line.lines().count(), 1);
    }

    #[test]
    fn writes_gitignore_types_in_place() {
        let text = "*\n!*/\n!**/*.v\n!**/*.sv\n\n**/*.runs*/\n";
        let types: BTreeSet<String> = ["v", "xdc"].iter().map(|s| s.to_string()).collect();
        let out = write_gitignore_types(text, &types);
        assert_eq!(out, "*\n!*/\n!**/*.v\n!**/*.xdc\n\n**/*.runs*/\n");
    }

    #[test]
    fn writes_precommit_block() {
        let text = "#!/bin/sh\nallowed_extensions=(\n    \"v\" \"sv\"\n)\necho done\n";
        let types: BTreeSet<String> = ["v", "sv", "xdc"].iter().map(|s| s.to_string()).collect();
        let out = write_precommit_types(text, &types);
        assert!(out.starts_with("#!/bin/sh\nallowed_extensions=(\n"));
        assert!(out.contains("\"xdc\""));
        assert!(out.ends_with("echo done\n"));
        assert_eq!(out.matches("allowed_extensions=(").count(), 1);
    }

    #[test]
    fn writes_alias_line() {
        let text = "[user]\n\tname = t\n[alias]\n\tst = status\n";
        let types: BTreeSet<String> = ["v"].iter().map(|s| s.to_string()).collect();
        let out = write_alias_types(text, "addv", &types);
        assert!(out.contains("[alias]"));
        assert!(out.contains("addv = \"!f()"));
        // 已有别名只替换一行，不重复
        let again = write_alias_types(&out, "addv", &types);
        assert_eq!(again.matches("addv = ").count(), 1);
        // 没有 [alias] 段时自动追加
        let out2 = write_alias_types("[user]\n\tname = t\n", "addv", &types);
        assert!(out2.contains("[alias]\n"));
    }

    #[test]
    fn preset_counts_and_uniqueness() {
        assert_eq!(XILINX_TYPES.len(), 35);
        let uniq: BTreeSet<&str> = XILINX_TYPES.iter().copied().collect();
        assert_eq!(uniq.len(), XILINX_TYPES.len(), "预置里不能有重复扩展名");
        assert!(preset("addgaoyun").is_some());
        assert!(preset("addjingwei").is_some());
        assert!(is_valid_alias_name("addgaoyun"));
        assert!(!is_valid_alias_name("-add"));
    }
}
