//! `rf-gitops`：CNB Git 仓库管理的**只读**逻辑层（M1）。
//!
//! 与 UI 无关，可在后台线程直接调用；所有结论都能用命令行复算。
//!
//! - [`run`]：git 子进程的唯一出口（可取消、可超时、无窗口）。
//! - [`status`]：`porcelain=v2` 解析、`untracked` / `ignored` 分离、筛选开关模型。
//! - [`size`]：目录体积两列（快照体积 / 历史占用）、缓存与自检。
//! - [`rules`]：`.gitignore` 白名单、`pre-commit`、`addv` 系别名的解析、审计与生成。
//!
//! 尚未包含（按里程碑后置）：备份上传预检（M3，写操作）与规则落盘（M4）。

pub mod ops;
pub mod rules;
pub mod run;
pub mod size;
pub mod status;

pub use run::{Git, cancel_flag};

/// 人类可读字节数（与 UI 的"1.2 GB / 3.4 GB"口径一致，1024 进制）。
pub fn human_bytes(bytes: u64) -> String {
    if bytes == size::DirSize::UNKNOWN {
        return "未扫描".to_string();
    }
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < UNITS.len() {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

/// 精确字节数（预检卡片要求"人类可读 + 精确值"同时出现）。
pub fn exact_bytes(bytes: u64) -> String {
    if bytes == size::DirSize::UNKNOWN {
        return "—".to_string();
    }
    format!("{bytes} 字节")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_bytes_scales() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(999), "999 B");
        assert_eq!(human_bytes(1024), "1.0 KB");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(human_bytes(3_650_000_000), "3.4 GB");
        assert_eq!(human_bytes(size::DirSize::UNKNOWN), "未扫描");
    }
}
