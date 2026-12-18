//! 文件夹备注：为当前文件夹里的每个文件/文件夹保存一段备注，存在该文件夹内的一个隐藏 JSON
//! 文件（[`NOTES_FILE`]）里：`条目名 → 备注文本`。备注文件随文件夹一起移动，默认被 Windows
//! 隐藏属性隐藏（列表默认不显示隐藏文件），也可以被其它程序/同步盘直接读写。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// 每个文件夹内保存备注的隐藏文件名。
pub const NOTES_FILE: &str = ".rustyfiles-notes.json";

/// 条目名 → 备注文本。
pub type Notes = BTreeMap<String, String>;

/// 文件夹 `dir` 的备注文件路径。
pub fn notes_path(dir: &Path) -> PathBuf {
    dir.join(NOTES_FILE)
}

/// 读取 `dir` 的备注：文件不存在、读不了或格式不对时当作没有备注。
pub fn load(dir: &Path) -> Notes {
    let Ok(data) = std::fs::read(notes_path(dir)) else { return Notes::new() };
    let Ok(mut notes) = serde_json::from_slice::<Notes>(&data) else { return Notes::new() };
    notes.retain(|name, note| !name.is_empty() && !note.trim().is_empty());
    notes
}

/// 把 `dir` 的备注写入它的隐藏文件；没有备注时删除该文件。先写同目录的临时文件再改名覆盖，
/// 写到一半中断也不会留下半个文件。
pub fn save(dir: &Path, notes: &Notes) -> std::io::Result<()> {
    let path = notes_path(dir);
    let clean: Notes = notes.iter().filter(|(name, note)| !name.is_empty() && !note.trim().is_empty()).map(|(name, note)| (name.clone(), note.clone())).collect();
    if clean.is_empty() {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    let body = serde_json::to_vec_pretty(&clean).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let tmp = dir.join(format!("{NOTES_FILE}.tmp"));
    std::fs::write(&tmp, body)?;
    let _ = hide(&tmp);
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    hide(&path)?;
    Ok(())
}

/// 给 `path` 加 Windows 隐藏属性，使资源管理器和文件列表默认不显示它。
#[cfg(windows)]
fn hide(path: &Path) -> std::io::Result<()> {
    let w = rf_win::wide::wide(path);
    unsafe { windows::Win32::Storage::FileSystem::SetFileAttributesW(windows::core::PCWSTR(w.as_ptr()), windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN) }
        .map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF))
}

#[cfg(not(windows))]
fn hide(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rf-notes-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn notes_round_trip_in_a_hidden_file() {
        let dir = temp_dir("rt");
        assert!(load(&dir).is_empty());
        let mut notes = Notes::new();
        notes.insert("src".into(), "主程序".into());
        notes.insert("README.md".into(), "说明文档".into());
        save(&dir, &notes).unwrap();
        let path = notes_path(&dir);
        assert!(path.is_file(), "the notes file exists");
        assert!(!dir.join(format!("{NOTES_FILE}.tmp")).exists(), "no temporary file left behind");
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            let attrs = std::fs::metadata(&path).unwrap().file_attributes();
            assert_eq!(attrs & 0x2, 0x2, "the notes file is hidden");
        }
        assert_eq!(load(&dir), notes, "a new view reads the same notes");
        // clearing every note removes the file
        save(&dir, &Notes::new()).unwrap();
        assert!(!path.exists(), "empty notes leave no file behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_broken_or_foreign_file_is_ignored() {
        let dir = temp_dir("bad");
        std::fs::write(notes_path(&dir), b"not json").unwrap();
        assert!(load(&dir).is_empty());
        std::fs::write(notes_path(&dir), br#"{"a":"1","empty":"  ","": "x"}"#).unwrap();
        let notes = load(&dir);
        assert_eq!(notes.len(), 1);
        assert_eq!(notes.get("a").map(String::as_str), Some("1"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
