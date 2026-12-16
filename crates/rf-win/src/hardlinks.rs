//! Hard links for Disk usage's Hard links tab: identifying the same file under several names (volume serial number +
//! file index), content hashes (BLAKE3, the same as `duplicates`), replacing a duplicate with a hard link in place
//! (atomic: link to a temporary name, then rename over the duplicate), splitting a hard link back into an independent
//! copy, and restoring the other names of a group from a snapshot (copy-on-write protection).
//!
//! Every function here may block on disk reads; never call them on the interface thread.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rf_core::attrs;

/// Attributes that rule a file out: a cloud placeholder whose content is elsewhere, a reparse point, a folder.
const SKIP_ATTRS: u32 = attrs::OFFLINE | attrs::RECALL_ON_OPEN | attrs::RECALL_ON_DATA_ACCESS | attrs::REPARSE_POINT | attrs::DIRECTORY;

const BUF: usize = 1 << 20;

/// What is known about a file on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileInfo {
    /// Volume serial number.
    pub volume: u32,
    /// File index on its volume: the same (volume, index) is the same file under another name (a hard link).
    pub index: u64,
    /// Number of directory entries (names) of the file; more than one means it is a hard link.
    pub links: u32,
    pub size: u64,
    /// Last write time (FILETIME, 100 ns since 1601).
    pub modified: u64,
    pub attrs: u32,
}

/// Size, last write time and attributes, without opening the file (no recall of a cloud placeholder).
pub fn look(path: &Path) -> Option<(u64, u64, u32)> {
    use windows::Win32::Storage::FileSystem::{GetFileAttributesExW, GetFileExInfoStandard, WIN32_FILE_ATTRIBUTE_DATA};
    let w = crate::wide::wide(path.as_os_str());
    let mut d = WIN32_FILE_ATTRIBUTE_DATA::default();
    // SAFETY: `w` is NUL-terminated and outlives the call; `d` is the struct GetFileExInfoStandard fills.
    unsafe { GetFileAttributesExW(windows::core::PCWSTR(w.as_ptr()), GetFileExInfoStandard, (&mut d as *mut WIN32_FILE_ATTRIBUTE_DATA).cast()) }.ok()?;
    let size = ((d.nFileSizeHigh as u64) << 32) | d.nFileSizeLow as u64;
    let modified = ((d.ftLastWriteTime.dwHighDateTime as u64) << 32) | d.ftLastWriteTime.dwLowDateTime as u64;
    Some((size, modified, d.dwFileAttributes))
}

/// Whether `path` exists as a regular file that may be read and linked.
pub fn is_regular(path: &Path) -> bool {
    look(path).is_some_and(|(_, _, a)| a & SKIP_ATTRS == 0)
}

/// Identity, link count, size and times of `path`. `None` when it cannot be read (missing, in use exclusively, a
/// folder, a cloud placeholder or a reparse point).
pub fn info(path: &Path) -> Option<FileInfo> {
    let (size, modified, a) = look(path)?;
    if a & SKIP_ATTRS != 0 {
        return None;
    }
    let f = File::open(path).ok()?;
    let (volume, index, links) = identity(&f)?;
    Some(FileInfo { volume, index, links, size, modified, attrs: a })
}

fn identity(f: &File) -> Option<(u32, u64, u32)> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};
    let mut i = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is the open file's own and stays open for the call.
    unsafe { GetFileInformationByHandle(HANDLE(f.as_raw_handle()), &mut i) }.ok()?;
    Some((i.dwVolumeSerialNumber, ((i.nFileIndexHigh as u64) << 32) | i.nFileIndexLow as u64, i.nNumberOfLinks))
}

/// BLAKE3 hash of the whole file (same hash `duplicates` compares content by).
pub fn content_hash(path: &Path) -> Option<[u8; 32]> {
    let mut f = File::open(path).ok()?;
    hash_reader(&mut f)
}

fn hash_reader(f: &mut File) -> Option<[u8; 32]> {
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; BUF];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Some(*h.finalize().as_bytes())
}

/// BLAKE3 hash of bytes already in memory.
pub fn hash_bytes(data: &[u8]) -> [u8; 32] {
    *blake3::hash(data).as_bytes()
}

/// Lower-case hexadecimal of a hash.
pub fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Whether two paths hold the same content (same size and same BLAKE3 hash).
pub fn same_content(a: &Path, b: &Path) -> bool {
    let (Some((sa, ..)), Some((sb, ..))) = (look(a), look(b)) else { return false };
    if sa != sb {
        return false;
    }
    match (content_hash(a), content_hash(b)) {
        (Some(ha), Some(hb)) => ha == hb,
        _ => false,
    }
}

/// Watches folders for changes to their files (names and content changes; reads are ignored) and keeps the paths
/// reported since the last [`take_paths`](Self::take_paths). Used by the hard-link write-split guard.
pub struct DirWatcher {
    watcher: notify::RecommendedWatcher,
    watched: std::collections::BTreeSet<String>,
    queue: std::sync::Arc<parking_lot::Mutex<Vec<PathBuf>>>,
}

impl DirWatcher {
    pub fn new() -> Option<Self> {
        let queue: std::sync::Arc<parking_lot::Mutex<Vec<PathBuf>>> = Default::default();
        let q = queue.clone();
        let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            let Ok(ev) = res else { return };
            if matches!(ev.kind, notify::EventKind::Access(_)) {
                return;
            }
            let mut g = q.lock();
            for p in ev.paths {
                if g.len() < 4096 {
                    g.push(p);
                }
            }
        })
        .ok()?;
        Some(Self { watcher, watched: Default::default(), queue })
    }

    /// Starts watching `dir` (its direct children) when it is not watched yet.
    pub fn watch_dir(&mut self, dir: &Path) {
        use notify::Watcher as _;
        let key = dir.to_string_lossy().trim_start_matches(r"\\?\").trim_end_matches(['\\', '/']).to_lowercase();
        if self.watched.contains(&key) {
            return;
        }
        if self.watcher.watch(dir, notify::RecursiveMode::NonRecursive).is_ok() {
            self.watched.insert(key);
        }
    }

    /// The paths reported since the last call (the queue is emptied).
    pub fn take_paths(&self) -> Vec<PathBuf> {
        std::mem::take(&mut *self.queue.lock())
    }
}

/// A temporary, hidden name next to `path` (same folder, same volume: hard links only work on one volume).
fn temp_sibling(path: &Path) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    loop {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let p = dir.join(format!(".{name}.rf-hl-{}-{n}.tmp", std::process::id()));
        if !p.exists() {
            return p;
        }
    }
}

/// Replaces `target` (a separate copy with identical content) by a hard link to `keeper`.
///
/// Verified first: both are regular files on the same volume with the same size and the same BLAKE3 hash. The link is
/// made under a temporary name and renamed over `target`, so `target` never disappears: if linking fails, `target` is
/// untouched (no delete-then-link window). Returns the bytes the old copy took (its size).
pub fn link_into_place(keeper: &Path, target: &Path) -> Result<u64, String> {
    let k = info(keeper).ok_or_else(|| format!("无法读取保留文件：{}", keeper.display()))?;
    let t = info(target).ok_or_else(|| format!("无法读取目标文件：{}", target.display()))?;
    if k.volume != t.volume {
        return Err("不在同一个磁盘卷，无法创建硬链接".into());
    }
    if k.size != t.size {
        return Err("文件大小已变化，跳过".into());
    }
    if k.index == t.index && k.volume == t.volume {
        return Ok(0);
    }
    let kh = content_hash(keeper).ok_or_else(|| format!("读取失败：{}", keeper.display()))?;
    link_into_place_with_hash(keeper, target, &kh)
}

/// [`link_into_place`] with the keeper's content hash already computed (a group hashes its keeper once).
pub fn link_into_place_with_hash(keeper: &Path, target: &Path, keeper_hash: &[u8; 32]) -> Result<u64, String> {
    let k = info(keeper).ok_or_else(|| format!("无法读取保留文件：{}", keeper.display()))?;
    let t = info(target).ok_or_else(|| format!("无法读取目标文件：{}", target.display()))?;
    if k.volume != t.volume {
        return Err("不在同一个磁盘卷，无法创建硬链接".into());
    }
    if k.size != t.size {
        return Err("文件大小已变化，不再相同，跳过".into());
    }
    if k.index == t.index && k.volume == t.volume {
        return Ok(0);
    }
    let th = content_hash(target).ok_or_else(|| format!("读取失败：{}", target.display()))?;
    if &th != keeper_hash {
        return Err("内容已变化，不再相同，跳过".into());
    }
    if t.attrs & attrs::READONLY != 0 {
        return Err("目标是只读文件，跳过".into());
    }
    let tmp = temp_sibling(target);
    if let Err(e) = std::fs::hard_link(keeper, &tmp) {
        return Err(format!("创建硬链接失败：{e}"));
    }
    if let Err(e) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("替换目标失败：{e}"));
    }
    match (info(keeper), info(target)) {
        (Some(a), Some(b)) if a.index == b.index && a.volume == b.volume => Ok(t.size),
        _ => Err("替换后校验失败".into()),
    }
}

/// Splits one name of a hard-linked file into an independent copy (same content, a new file of its own).
///
/// The copy is made next to the file and renamed over it, so the name is never gone; the other names of the old file
/// keep their content. Returns `false` when the file has only one name already.
pub fn split_link(path: &Path) -> Result<bool, String> {
    let before = info(path).ok_or_else(|| format!("无法读取文件：{}", path.display()))?;
    if before.links <= 1 {
        return Ok(false);
    }
    let readonly = before.attrs & attrs::READONLY != 0;
    if readonly {
        set_readonly(path, false);
    }
    let tmp = temp_sibling(path);
    if let Err(e) = std::fs::copy(path, &tmp) {
        if readonly {
            set_readonly(path, true);
        }
        return Err(format!("复制失败：{e}"));
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        if readonly {
            set_readonly(path, true);
        }
        return Err(format!("替换失败：{e}"));
    }
    if readonly {
        set_readonly(path, true);
    }
    match info(path) {
        Some(after) if after.index != before.index => Ok(true),
        _ => Err("拆分后校验失败".into()),
    }
}

/// Sets or clears the read-only attribute of `path`.
pub fn set_readonly(path: &Path, readonly: bool) {
    if let Ok(md) = std::fs::metadata(path) {
        let mut perm = md.permissions();
        if perm.readonly() != readonly {
            perm.set_readonly(readonly);
            let _ = std::fs::set_permissions(path, perm);
        }
    }
}

/// Restores `others` (the names of a hard-linked group other than the one that was just edited) to the original
/// content `data`: one new file is written and the names are replaced with links to it, so they are independent of the
/// edited name (which keeps the new content).
pub fn restore_from_bytes(others: &[PathBuf], data: &[u8]) -> Result<(), String> {
    let Some((first, rest)) = others.split_first() else { return Ok(()) };
    if let Some((_, _, a)) = look(first)
        && a & attrs::READONLY != 0
    {
        set_readonly(first, false);
    }
    let tmp = temp_sibling(first);
    if let Err(e) = std::fs::write(&tmp, data) {
        return Err(format!("恢复失败：{e}"));
    }
    if let Err(e) = std::fs::rename(&tmp, first) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("恢复失败：{e}"));
    }
    for p in rest {
        if let Some((_, _, a)) = look(p)
            && a & attrs::READONLY != 0
        {
            set_readonly(p, false);
        }
        let t = temp_sibling(p);
        if let Err(e) = std::fs::hard_link(first, &t) {
            return Err(format!("恢复失败：{e}"));
        }
        if let Err(e) = std::fs::rename(&t, p) {
            let _ = std::fs::remove_file(&t);
            return Err(format!("恢复失败：{e}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let d = std::env::temp_dir().join(format!("rf-hardlinks-{}-{tag}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn link_into_place_shares_the_file_and_frees_the_copy() {
        let d = temp_dir("link");
        let a = d.join("a.v");
        let b = d.join("b.v");
        std::fs::write(&a, b"module a; endmodule\n").unwrap();
        std::fs::write(&b, b"module a; endmodule\n").unwrap();
        assert_ne!(info(&a).unwrap().index, info(&b).unwrap().index);

        let freed = link_into_place(&a, &b).unwrap();
        assert_eq!(freed, 20);
        let (ia, ib) = (info(&a).unwrap(), info(&b).unwrap());
        assert_eq!(ia.index, ib.index, "b is now a hard link to a");
        assert_eq!(ib.links, 2);
        assert_eq!(std::fs::read(&b).unwrap(), b"module a; endmodule\n");
        // linking again is a no-op
        assert_eq!(link_into_place(&a, &b).unwrap(), 0);

        // splitting b gives it its own file again; a is untouched
        assert!(split_link(&b).unwrap());
        let (ia, ib) = (info(&a).unwrap(), info(&b).unwrap());
        assert_ne!(ia.index, ib.index);
        assert_eq!(ib.links, 1);
        assert_eq!(std::fs::read(&b).unwrap(), b"module a; endmodule\n");
        assert!(!split_link(&b).unwrap(), "nothing to split any more");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn different_content_is_never_replaced() {
        let d = temp_dir("diff");
        let a = d.join("a.v");
        let b = d.join("b.v");
        std::fs::write(&a, b"one").unwrap();
        std::fs::write(&b, b"two").unwrap();
        assert!(link_into_place(&a, &b).is_err());
        assert_eq!(std::fs::read(&b).unwrap(), b"two", "the target must stay as it was");
        assert_eq!(info(&b).unwrap().links, 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn restoring_others_keeps_the_edited_copy_apart() {
        let d = temp_dir("restore");
        let a = d.join("a.bin");
        let b = d.join("b.bin");
        let c = d.join("c.bin");
        std::fs::write(&a, b"original-content").unwrap();
        std::fs::write(&b, b"original-content").unwrap();
        std::fs::write(&c, b"original-content").unwrap();
        link_into_place(&a, &b).unwrap();
        link_into_place(&a, &c).unwrap();
        // someone edits a in place: every name of the shared file sees the new content
        std::fs::write(&a, b"edited").unwrap();
        assert_eq!(std::fs::read(&b).unwrap(), b"edited");
        // the guard restores b and c from its snapshot
        restore_from_bytes(&[b.clone(), c.clone()], b"original-content").unwrap();
        assert_eq!(std::fs::read(&a).unwrap(), b"edited", "the edit stays where it was made");
        assert_eq!(std::fs::read(&b).unwrap(), b"original-content");
        assert_eq!(std::fs::read(&c).unwrap(), b"original-content");
        let (ia, ib, ic) = (info(&a).unwrap(), info(&b).unwrap(), info(&c).unwrap());
        assert_ne!(ia.index, ib.index, "the edited name is independent");
        assert_eq!(ib.index, ic.index, "the restored ones share the original content again");
        let _ = std::fs::remove_dir_all(&d);
    }
}
