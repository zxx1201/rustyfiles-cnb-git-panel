//! Disk usage's Hard links tab: duplicate files replaced by hard links to save space, with a write-split guard that
//! keeps the locations independently editable.
//!
//! The search is [`rf_win::duplicates`] (the same one the Duplicates tab uses: size, first 64 KB, whole file). For each
//! group the user picks the main file to keep; the others are replaced by hard links to it (checked again right before:
//! same size, same BLAKE3 hash, same volume; the link is made under a temporary name and renamed over the copy, so the
//! copy is never gone). Created groups are recorded in `hardlinks.json` in the local data folder.
//!
//! Editing independence: a hard link shares the data of its file, so an editor that writes a file in place would change
//! every name of it. While RustyFiles runs, a guard watches the recorded groups (directory events give the name that was
//! written). When a group's content changes in place, the other names are restored to the original content from an
//! in-memory snapshot and become independent copies (copy-on-write), while the edited name keeps its new content. A
//! group larger than the snapshot limit (or whose edited name cannot be told) is split into independent copies instead.
//! Groups can also be split by hand from the tab. Files rewritten through a temporary file and a rename (most editors'
//! save) detach themselves automatically and never touch the other names.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, mpsc};
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use parking_lot::Mutex;
use rf_core::format;
use rf_win::duplicates::{DupScan, Group, Outcome, Phase};
use rf_win::hardlinks as hl;
use serde::{Deserialize, Serialize};

use crate::disk_usage::{DiskEvent, DiskUsageView};
use crate::fluent_menu::{self, Item, Menu, MenuIcon};
use crate::prompt::{self, Button, Kind};
use crate::{t, tf};
use crate::theme::{self, Palette};

const ROW_H: f32 = 30.;
/// The largest content kept in memory for the write-split guard (one copy per group).
const SNAPSHOT_PER_GROUP_MAX: u64 = 32 * 1024 * 1024;
/// The whole of the guard's snapshots.
const SNAPSHOT_TOTAL_MAX: u64 = 128 * 1024 * 1024;

// ---------------------------------------------------------------- the record of hard-link groups

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredGroup {
    id: String,
    /// The main file (the other paths are hard links to it).
    keeper: PathBuf,
    /// Every name of the file, `keeper` first.
    paths: Vec<PathBuf>,
    size: u64,
    /// Last write time (FILETIME) of the shared file when it was recorded or last verified.
    modified: u64,
    /// BLAKE3 hex of the content.
    hash: String,
    created_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Db {
    #[serde(default)]
    groups: Vec<StoredGroup>,
}

/// A group to merge: `keeper` stays, `others` become hard links to it.
#[derive(Debug, Clone)]
pub struct MergeSpec {
    pub keeper: PathBuf,
    pub size: u64,
    pub others: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub struct MergeReport {
    pub groups_merged: usize,
    pub links_created: usize,
    pub bytes_freed: u64,
    pub failures: Vec<String>,
    /// Groups too large for the in-memory snapshot (split by hand before editing).
    pub unprotected: usize,
}

impl MergeReport {
    pub fn summary(&self) -> String {
        let mut s = tf!(
            "Merged {} groups: created {} hard links, freed {}.",
            self.groups_merged,
            self.links_created,
            format::size(self.bytes_freed)
        );
        if self.unprotected > 0 {
            s.push('\n');
            s.push_str(&tf!(
                "{} groups are larger than the {} automatic split limit: split them by hand before editing them in place.",
                self.unprotected,
                format::size(SNAPSHOT_PER_GROUP_MAX)
            ));
        }
        if !self.failures.is_empty() {
            s.push('\n');
            s.push_str(&tf!("Skipped some files: {}", self.failures.join("; ")));
        }
        s
    }
}

#[derive(Debug, Clone, Default)]
pub struct SplitReport {
    pub split: usize,
    pub bytes_copied: u64,
    pub failures: Vec<String>,
}

/// A recorded group as the tab shows it.
#[derive(Debug, Clone)]
pub struct ManagedGroup {
    pub id: String,
    pub keeper: PathBuf,
    pub paths: Vec<PathBuf>,
    pub size: u64,
    /// Kept in memory for the write-split guard.
    pub protected: bool,
}

enum Request {
    Merge { specs: Vec<MergeSpec>, reply: mpsc::Sender<MergeReport> },
    Split { id: String, reply: mpsc::Sender<Result<SplitReport, String>> },
}

struct GuardState {
    loaded: bool,
    db: Db,
    snapshots: HashMap<String, Arc<Vec<u8>>>,
    snapshot_bytes: u64,
    unprotected: BTreeSet<String>,
    watcher: Option<hl::DirWatcher>,
    /// Lower-cased path → when a change event named it.
    recent: HashMap<String, Instant>,
    /// Paths this guard itself just replaced or linked (their own events are ignored for a moment).
    self_touched: HashMap<String, Instant>,
    /// Groups whose content changed in place but whose edited name has not been reported yet (group id → first seen).
    dirty: HashMap<String, Instant>,
    notes: Vec<String>,
    revision: u64,
    requests: VecDeque<Request>,
}

impl Default for GuardState {
    fn default() -> Self {
        Self {
            loaded: false,
            db: Db::default(),
            snapshots: HashMap::new(),
            snapshot_bytes: 0,
            unprotected: BTreeSet::new(),
            watcher: None,
            recent: HashMap::new(),
            self_touched: HashMap::new(),
            dirty: HashMap::new(),
            notes: Vec::new(),
            revision: 0,
            requests: VecDeque::new(),
        }
    }
}

static GUARD: LazyLock<Mutex<GuardState>> = LazyLock::new(|| Mutex::new(GuardState::default()));
static STARTED: AtomicBool = AtomicBool::new(false);
static GROUP_SEQ: AtomicU64 = AtomicU64::new(1);

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// The same path whatever its case, a trailing separator or a `\\?\` prefix (Windows paths).
fn key(p: &Path) -> String {
    p.to_string_lossy().trim_start_matches(r"\\?\").trim_end_matches(['\\', '/']).to_lowercase()
}

fn db_path() -> Option<PathBuf> {
    // tests must never read or write the user's own file
    if cfg!(test) {
        return None;
    }
    crate::settings::local_data_dir().map(|d| d.join("hardlinks.json"))
}

fn ensure_loaded(g: &mut GuardState) {
    if g.loaded {
        return;
    }
    g.loaded = true;
    if let Some(p) = db_path()
        && let Ok(b) = std::fs::read(&p)
        && let Ok(db) = serde_json::from_slice::<Db>(&b)
    {
        g.db = db;
    }
    if g.watcher.is_none() {
        g.watcher = hl::DirWatcher::new();
    }
    if let Some(w) = g.watcher.as_mut() {
        for grp in &g.db.groups {
            for p in &grp.paths {
                if let Some(d) = p.parent() {
                    w.watch_dir(d);
                }
            }
        }
    }
    g.revision = g.revision.wrapping_add(1);
}

fn save_db(g: &GuardState) {
    let Some(path) = db_path() else { return };
    let Some(dir) = path.parent() else { return };
    let _ = std::fs::create_dir_all(dir);
    let Ok(bytes) = serde_json::to_vec_pretty(&g.db) else { return };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, &bytes).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn push_note(g: &mut GuardState, text: String) {
    g.notes.push(text);
    if g.notes.len() > 50 {
        g.notes.drain(..g.notes.len() - 50);
    }
    g.revision = g.revision.wrapping_add(1);
}

fn forget_group(g: &mut GuardState, id: &str) {
    g.dirty.remove(id);
    g.db.groups.retain(|x| x.id != id);
    if let Some(s) = g.snapshots.remove(id) {
        g.snapshot_bytes = g.snapshot_bytes.saturating_sub(s.len() as u64);
    }
    g.unprotected.remove(id);
}

/// Starts the write-split guard (once per process): loads the recorded groups, watches their folders and checks them
/// in the background. Called at start-up; safe to call again.
pub fn start_guard() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new().name("rf-hardlink-guard".into()).spawn(|| {
        {
            let mut g = GUARD.lock();
            ensure_loaded(&mut g);
        }
        let mut tick: u32 = 0;
        loop {
            std::thread::sleep(Duration::from_millis(120));
            tick = tick.wrapping_add(1);
            // requests (merges / splits) are taken at once; checking the recorded groups is throttled (about once a second)
            // so that many groups do not mean a file open every 120 ms
            guard_step(tick % 8 == 0);
        }
    });
}

/// The recorded groups and the revision they are at (the tab refreshes when the revision changes).
pub fn managed_snapshot() -> (u64, Vec<ManagedGroup>) {
    let mut g = GUARD.lock();
    ensure_loaded(&mut g);
    let rev = g.revision;
    let list = g
        .db
        .groups
        .iter()
        .map(|x| ManagedGroup { id: x.id.clone(), keeper: x.keeper.clone(), paths: x.paths.clone(), size: x.size, protected: g.snapshots.contains_key(&x.id) })
        .collect();
    (rev, list)
}

/// Notes written by the guard since the last call (shown in the tab).
pub fn take_notes() -> Vec<String> {
    let mut g = GUARD.lock();
    g.notes.drain(..).collect()
}

/// Merges the given groups: verifies each copy again and replaces it by a hard link to its keeper. Runs on the guard's
/// thread (call it off the interface thread).
pub fn merge_groups(specs: Vec<MergeSpec>) -> MergeReport {
    start_guard();
    let (tx, rx) = mpsc::channel();
    GUARD.lock().requests.push_back(Request::Merge { specs, reply: tx });
    match rx.recv_timeout(Duration::from_secs(180)) {
        Ok(r) => r,
        Err(_) => {
            let mut r = MergeReport::default();
            r.failures.push(t!("The hard-link guard did not answer").to_string());
            r
        }
    }
}

/// Splits a recorded group back into independent copies (the keeper stays; every other name is copied and replaced).
pub fn split_group(id: String) -> Result<SplitReport, String> {
    start_guard();
    let (tx, rx) = mpsc::channel();
    GUARD.lock().requests.push_back(Request::Split { id, reply: tx });
    rx.recv_timeout(Duration::from_secs(180)).map_err(|_| t!("The hard-link guard did not answer").to_string())?
}

fn guard_step(check_groups: bool) {
    process_requests();
    drain_events();
    if check_groups {
        prefetch_snapshots();
        monitor_groups();
    }
}

fn process_requests() {
    loop {
        let req = {
            let mut g = GUARD.lock();
            ensure_loaded(&mut g);
            g.requests.pop_front()
        };
        match req {
            None => break,
            Some(Request::Merge { specs, reply }) => {
                let _ = reply.send(do_merge(specs));
            }
            Some(Request::Split { id, reply }) => {
                let _ = reply.send(do_split(&id));
            }
        }
    }
}

fn drain_events() {
    let mut g = GUARD.lock();
    let paths = g.watcher.as_ref().map(|w| w.take_paths()).unwrap_or_default();
    if paths.is_empty() {
        return;
    }
    // one timestamp per event, in the order the queue reported them
    let mut skipped: Vec<String> = Vec::new();
    for p in paths {
        let k = key(&p);
        if let Some(t) = g.self_touched.get(&k) {
            if Instant::now().duration_since(*t) < Duration::from_millis(250) {
                // an event caused by the guard's own linking / restoring / splitting
                skipped.push(k);
                continue;
            }
            g.self_touched.remove(&k);
        }
        g.recent.insert(k, Instant::now());
    }
    let now = Instant::now();
    g.recent.retain(|_, t| now.duration_since(*t) < Duration::from_secs(15));
    g.self_touched.retain(|_, t| now.duration_since(*t) < Duration::from_secs(2));
}

/// Notes that these paths are about to be (or have just been) changed by the guard itself, so their directory events
/// are not taken for someone else's edit.
fn mark_touched(g: &mut GuardState, paths: &[PathBuf]) {
    let now = Instant::now();
    for p in paths {
        let k = key(p);
        g.self_touched.insert(k.clone(), now);
        g.recent.remove(&k);
    }
}

fn clear_recent(g: &mut GuardState, paths: &[PathBuf]) {
    for p in paths {
        g.recent.remove(&key(p));
    }
}

fn prefetch_snapshots() {
    let tasks: Vec<(String, PathBuf, String, u64)> = {
        let mut g = GUARD.lock();
        let mut budget = SNAPSHOT_TOTAL_MAX.saturating_sub(g.snapshot_bytes);
        let mut out = Vec::new();
        let groups: Vec<(String, PathBuf, String, u64)> = g.db.groups.iter().map(|x| (x.id.clone(), x.keeper.clone(), x.hash.clone(), x.size)).collect();
        for (id, keeper, hash, size) in groups {
            if g.snapshots.contains_key(&id) || g.unprotected.contains(&id) {
                continue;
            }
            if size == 0 || size > SNAPSHOT_PER_GROUP_MAX || size > budget {
                g.unprotected.insert(id);
                continue;
            }
            budget = budget.saturating_sub(size);
            out.push((id, keeper, hash, size));
        }
        out
    };
    for (id, keeper, hash, size) in tasks {
        let Some(bytes) = std::fs::read(&keeper).ok().filter(|b| b.len() as u64 == size && hl::hex(&hl::hash_bytes(b)) == hash) else {
            continue;
        };
        let mut g = GUARD.lock();
        if g.snapshots.contains_key(&id) || !g.db.groups.iter().any(|x| x.id == id) {
            continue;
        }
        if g.snapshot_bytes + bytes.len() as u64 > SNAPSHOT_TOTAL_MAX {
            g.unprotected.insert(id);
            continue;
        }
        g.snapshot_bytes += bytes.len() as u64;
        g.snapshots.insert(id, Arc::new(bytes));
    }
}

/// What merging one group did (and its snapshot, if the content fits).
fn do_merge(specs: Vec<MergeSpec>) -> MergeReport {
    let mut rep = MergeReport::default();
    for spec in specs {
        if spec.others.is_empty() {
            continue;
        }
        let Some(kinfo) = hl::info(&spec.keeper) else {
            rep.failures.push(format!("{}: {}", spec.keeper.display(), t!("cannot be read")));
            continue;
        };
        if kinfo.size != spec.size {
            rep.failures.push(format!("{}: {}", spec.keeper.display(), t!("changed since the scan")));
            continue;
        }
        let Some(khash) = hl::content_hash(&spec.keeper) else {
            rep.failures.push(format!("{}: {}", spec.keeper.display(), t!("cannot be read")));
            continue;
        };
        let mut replaced: Vec<PathBuf> = Vec::new();
        for other in &spec.others {
            let before = hl::info(other);
            match hl::link_into_place_with_hash(&spec.keeper, other, &khash) {
                Ok(0) => {}
                Ok(freed) => {
                    rep.links_created += 1;
                    // a name that still had other names of its own frees nothing when this name goes
                    let effective = if before.is_some_and(|i| i.links > 1) { 0 } else { freed };
                    rep.bytes_freed += effective;
                    replaced.push(other.clone());
                }
                Err(e) => rep.failures.push(format!("{}: {e}", other.display())),
            }
        }
        if replaced.is_empty() {
            continue;
        }
        rep.groups_merged += 1;
        let mut paths = vec![spec.keeper.clone()];
        paths.extend(replaced);
        let modified = hl::info(&spec.keeper).map_or(kinfo.modified, |i| i.modified);
        let id = format!("{}-{}", now_ms(), GROUP_SEQ.fetch_add(1, Ordering::Relaxed));
        let grp = StoredGroup { id: id.clone(), keeper: spec.keeper.clone(), paths: paths.clone(), size: kinfo.size, modified, hash: hl::hex(&khash), created_ms: now_ms() };
        // snapshot for the write-split guard (only when the content fits into memory)
        let mut snapshot = None;
        if kinfo.size <= SNAPSHOT_PER_GROUP_MAX
            && let Ok(bytes) = std::fs::read(&spec.keeper)
            && bytes.len() as u64 == kinfo.size
            && hl::hash_bytes(&bytes) == khash
        {
            snapshot = Some(bytes);
        }
        let mut g = GUARD.lock();
        mark_touched(&mut g, &paths);
        g.db.groups.push(grp);
        if let Some(w) = g.watcher.as_mut() {
            for p in &paths {
                if let Some(d) = p.parent() {
                    w.watch_dir(d);
                }
            }
        }
        match snapshot {
            Some(bytes) if g.snapshot_bytes + bytes.len() as u64 <= SNAPSHOT_TOTAL_MAX => {
                g.snapshot_bytes += bytes.len() as u64;
                g.snapshots.insert(id, Arc::new(bytes));
            }
            _ => {
                g.unprotected.insert(id);
                rep.unprotected += 1;
            }
        }
        g.revision = g.revision.wrapping_add(1);
        save_db(&g);
    }
    rep
}

fn do_split(id: &str) -> Result<SplitReport, String> {
    let grp = {
        let g = GUARD.lock();
        g.db.groups.iter().find(|x| x.id == id).cloned()
    };
    let Some(grp) = grp else {
        return Err(t!("The hard-link group is no longer recorded").to_string());
    };
    let keeper_readonly = hl::info(&grp.keeper).is_some_and(|i| i.attrs & rf_core::attrs::READONLY != 0);
    let mut rep = SplitReport::default();
    let mut remaining: Vec<PathBuf> = vec![grp.keeper.clone()];
    for p in grp.paths.iter().filter(|p| **p != grp.keeper) {
        match hl::split_link(p) {
            Ok(true) => {
                rep.split += 1;
                rep.bytes_copied += grp.size;
            }
            Ok(false) => remaining.push(p.clone()),
            Err(e) => {
                rep.failures.push(format!("{}: {e}", p.display()));
                remaining.push(p.clone());
            }
        }
    }
    if keeper_readonly {
        // clearing a read-only name clears the attribute of the shared file; put it back on the keeper
        hl::set_readonly(&grp.keeper, true);
    }
    let mut g = GUARD.lock();
    mark_touched(&mut g, &grp.paths);
    if remaining.len() >= 2 {
        if let Some(x) = g.db.groups.iter_mut().find(|x| x.id == id) {
            x.paths = remaining;
        }
    } else {
        forget_group(&mut g, id);
    }
    g.revision = g.revision.wrapping_add(1);
    save_db(&g);
    Ok(rep)
}

fn monitor_groups() {
    let groups = { GUARD.lock().db.groups.clone() };
    if groups.is_empty() {
        return;
    }
    for grp in groups {
        monitor_one(grp);
    }
}

fn forget_if_present(id: &str) {
    let mut g = GUARD.lock();
    if g.db.groups.iter().any(|x| x.id == id) || g.snapshots.contains_key(id) {
        forget_group(&mut g, id);
        g.revision = g.revision.wrapping_add(1);
        save_db(&g);
    }
}

fn note_detached(g: &mut GuardState, detached: &[PathBuf]) {
    for p in detached {
        push_note(g, tf!("{} was saved as a new file; its hard link was detached automatically.", p.display()));
    }
}

fn monitor_one(grp: StoredGroup) {
    let mut alive: Vec<(PathBuf, hl::FileInfo)> = Vec::new();
    for p in &grp.paths {
        match hl::info(p) {
            Some(info) => alive.push((p.clone(), info)),
            None => {
                if hl::look(p).is_some() {
                    // it exists but could not be opened just now: look again next tick
                    return;
                }
            }
        }
    }
    if alive.len() < 2 {
        forget_if_present(&grp.id);
        return;
    }
    // the identity most of the names still share (the keeper's on a tie)
    let mut counts: HashMap<(u32, u64), usize> = HashMap::new();
    for (_, i) in &alive {
        *counts.entry((i.volume, i.index)).or_insert(0) += 1;
    }
    let keeper_id = alive.iter().find(|(p, _)| p == &grp.keeper).map(|(_, i)| (i.volume, i.index));
    let Some((&prevailing, _)) = counts.iter().max_by_key(|(id, c)| (**c, keeper_id == Some(**id))) else {
        return;
    };
    let mut remaining: Vec<(PathBuf, hl::FileInfo)> = Vec::new();
    let mut detached: Vec<PathBuf> = Vec::new();
    for (p, info) in alive {
        if (info.volume, info.index) == prevailing {
            remaining.push((p, info));
        } else {
            detached.push(p);
        }
    }
    if remaining.len() < 2 {
        let mut g = GUARD.lock();
        note_detached(&mut g, &detached);
        forget_group(&mut g, &grp.id);
        g.revision = g.revision.wrapping_add(1);
        save_db(&g);
        return;
    }
    let keeper_path = remaining
        .iter()
        .find(|(p, _)| p == &grp.keeper)
        .map(|(p, _)| p.clone())
        .unwrap_or_else(|| remaining[0].0.clone());
    let shared = remaining.iter().find(|(p, _)| p == &keeper_path).map(|(_, i)| *i).unwrap_or(remaining[0].1);
    let meta_changed = shared.size != grp.size || shared.modified != grp.modified;
    let paths_changed = keeper_path != grp.keeper || remaining.len() != grp.paths.len();
    let paths: Vec<PathBuf> = remaining.iter().map(|(p, _)| p.clone()).collect();
    if detached.is_empty() && !meta_changed && !paths_changed {
        // still the recorded content: forget the directory events seen since (reads of the shared file after a write
        // also report it; only events after a clean check belong to the next edit)
        let mut g = GUARD.lock();
        clear_recent(&mut g, &paths);
        return;
    }
    if !meta_changed {
        // only names detached (saved as a new file): the remaining names stay a group
        let mut g = GUARD.lock();
        note_detached(&mut g, &detached);
        commit_group(&mut g, &grp.id, &keeper_path, &paths, shared.size, shared.modified);
        clear_recent(&mut g, &paths);
        save_db(&g);
        return;
    }
    let Some(hash) = hl::content_hash(&keeper_path) else { return };
    let hash_hex = hl::hex(&hash);
    if hash_hex == grp.hash {
        // only metadata or a touch changed: record the new values, nothing to restore
        let mut g = GUARD.lock();
        note_detached(&mut g, &detached);
        commit_group(&mut g, &grp.id, &keeper_path, &paths, shared.size, shared.modified);
        clear_recent(&mut g, &paths);
        save_db(&g);
        return;
    }
    // the content changed in place: every name of the shared file shows the new content now
    let (recent, snapshot) = {
        let g = GUARD.lock();
        (g.recent.clone(), g.snapshots.get(&grp.id).cloned())
    };
    // The name that was written is reported first; reading another name of the changed file also reports it, later.
    // The earliest event since the last clean check is therefore the edited location.
    let mut edited: Option<(Instant, PathBuf)> = None;
    for (p, _) in &remaining {
        if let Some(t) = recent.get(&key(p)) {
            if edited.as_ref().is_none_or(|(bt, _)| *t < *bt) {
                edited = Some((*t, p.clone()));
            }
        }
    }
    if edited.is_none() && snapshot.is_some() {
        // the content changed in place but the directory event naming the edited file has not arrived yet: give it a
        // moment (it is usually delivered within milliseconds) before falling back to splitting everything
        let mut g = GUARD.lock();
        let first = *g.dirty.entry(grp.id.clone()).or_insert_with(Instant::now);
        if first.elapsed() < Duration::from_millis(1800) {
            return;
        }
    }
    if let (Some((_, edited_path)), Some(bytes)) = (edited, snapshot) {
        let others: Vec<PathBuf> = remaining.iter().map(|(p, _)| p.clone()).filter(|p| p != &edited_path).collect();
        match hl::restore_from_bytes(&others, &bytes) {
            Ok(()) => {
                let modified = hl::info(&others[0]).map_or(shared.modified, |i| i.modified);
                let mut g = GUARD.lock();
                note_detached(&mut g, &detached);
                mark_touched(&mut g, &others);
                mark_touched(&mut g, std::slice::from_ref(&edited_path));
                commit_group(&mut g, &grp.id, &others[0], &others, bytes.len() as u64, modified);
                push_note(
                    &mut g,
                    tf!(
                        "{} was edited in place: the other {} locations were split into independent copies with the original content.",
                        edited_path.display(),
                        others.len()
                    ),
                );
                save_db(&g);
                return;
            }
            Err(e) => {
                let mut g = GUARD.lock();
                push_note(&mut g, tf!("Could not restore the other locations of {}: {}", edited_path.display(), e));
                save_db(&g);
                return;
            }
        }
    }
    // no snapshot (too large / changed while RustyFiles was not running) or the edited name cannot be told:
    // split every remaining name into an independent copy so nothing keeps spreading
    for p in paths.iter().skip(1) {
        let _ = hl::split_link(p);
    }
    let mut g = GUARD.lock();
    note_detached(&mut g, &detached);
    mark_touched(&mut g, &paths);
    forget_group(&mut g, &grp.id);
    push_note(
        &mut g,
        tf!(
            "An in-place change was detected in {}; the group could not be restored automatically, so {} locations were split into independent copies.",
            paths[0].display(),
            paths.len()
        ),
    );
    save_db(&g);
}

/// Updates a recorded group after a check: its paths/keeper, or drops it when fewer than two names share the file.
fn commit_group(g: &mut GuardState, id: &str, keeper: &Path, paths: &[PathBuf], size: u64, modified: u64) {
    g.dirty.remove(id);
    if paths.len() < 2 {
        forget_group(g, id);
    } else if let Some(x) = g.db.groups.iter_mut().find(|x| x.id == id) {
        x.keeper = keeper.to_path_buf();
        x.paths = paths.to_vec();
        x.size = size;
        x.modified = modified;
    }
    g.revision = g.revision.wrapping_add(1);
}

// ---------------------------------------------------------------- the tab

enum State {
    Idle,
    Searching { scan: DupScan, folder: PathBuf, started: Instant },
    Done { folder: PathBuf, out: Outcome },
}

#[derive(Clone, Copy)]
enum Row {
    Head(usize),
    File(usize, usize),
}

pub struct HardlinksView {
    parent: WeakEntity<DiskUsageView>,
    state: State,
    /// Per group, the index of the file kept as the main one.
    keepers: Vec<usize>,
    rows: Vec<Row>,
    scroll: UniformListScrollHandle,
    note: Option<String>,
    working: bool,
    managed: Vec<ManagedGroup>,
    seen_rev: u64,
    _poll: Option<Task<()>>,
}

impl EventEmitter<DiskEvent> for HardlinksView {}

impl HardlinksView {
    pub fn new(parent: WeakEntity<DiskUsageView>, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            parent,
            state: State::Idle,
            keepers: Vec::new(),
            rows: Vec::new(),
            scroll: UniformListScrollHandle::new(),
            note: None,
            working: false,
            managed: Vec::new(),
            seen_rev: u64::MAX,
            _poll: None,
        };
        this.refresh_managed();
        this.poll(cx);
        this
    }

    fn poll(&mut self, cx: &mut Context<Self>) {
        self._poll = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(120)).await;
                let Ok(()) = this.update(cx, |v, cx| {
                    let mut changed = false;
                    if let State::Searching { scan, folder, .. } = &v.state {
                        if let Some(out) = scan.take() {
                            let folder = folder.clone();
                            if out.cancelled {
                                v.state = State::Idle;
                                v.note = Some(t!("Search stopped.").to_string());
                            } else {
                                v.keepers = out.groups.iter().map(default_keeper).collect();
                                v.state = State::Done { folder, out };
                                v.rebuild_rows();
                            }
                            changed = true;
                        } else {
                            changed = true;
                        }
                    }
                    let notes = take_notes();
                    if !notes.is_empty() {
                        v.note = Some(notes.join("\n"));
                        changed = true;
                    }
                    let (rev, managed) = managed_snapshot();
                    if rev != v.seen_rev {
                        v.seen_rev = rev;
                        v.managed = managed;
                        changed = true;
                    }
                    if changed {
                        cx.notify();
                    }
                }) else {
                    break;
                };
            }
        }));
    }

    fn refresh_managed(&mut self) {
        let (rev, managed) = managed_snapshot();
        self.seen_rev = rev;
        self.managed = managed;
    }

    fn min_mb(cx: &App) -> u32 {
        cx.global::<crate::settings::Settings>().hardlinks_min_mb
    }

    fn min_bytes(cx: &App) -> u64 {
        Self::min_mb(cx) as u64 * 1024 * 1024
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        let Some((tree, under, folder)) = self.parent.upgrade().and_then(|p| p.read(cx).search_target()) else { return };
        self.state = State::Searching { scan: DupScan::start(tree, under, Self::min_bytes(cx)), folder, started: Instant::now() };
        self.keepers.clear();
        self.rows.clear();
        cx.notify();
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if let State::Searching { scan, .. } = &self.state {
            scan.cancel();
        }
        cx.notify();
    }

    fn rebuild_rows(&mut self) {
        self.rows.clear();
        if let State::Done { out, .. } = &self.state {
            for (gi, g) in out.groups.iter().enumerate() {
                self.rows.push(Row::Head(gi));
                self.rows.extend((0..g.files.len()).map(|fi| Row::File(gi, fi)));
            }
        }
    }

    fn outcome(&self) -> Option<&Outcome> {
        match &self.state {
            State::Done { out, .. } => Some(out),
            _ => None,
        }
    }

    fn choose_keeper(&mut self, gi: usize, fi: usize, cx: &mut Context<Self>) {
        if self.working {
            return;
        }
        if let Some(k) = self.keepers.get_mut(gi)
            && *k != fi
        {
            *k = fi;
            self.note = None;
            cx.notify();
        }
    }

    fn total_saving(&self) -> u64 {
        let Some(out) = self.outcome() else { return 0 };
        out.groups.iter().enumerate().map(|(gi, g)| group_saving(g, self.keepers.get(gi).copied().unwrap_or(0))).sum()
    }

    fn specs(&self) -> Vec<MergeSpec> {
        let Some(out) = self.outcome() else { return Vec::new() };
        let mut specs = Vec::new();
        for (gi, g) in out.groups.iter().enumerate() {
            let keeper = self.keepers.get(gi).copied().unwrap_or(0);
            let Some(k) = g.files.get(keeper) else { continue };
            let others: Vec<PathBuf> = g.files.iter().enumerate().filter(|(i, _)| *i != keeper).map(|(_, d)| d.path.clone()).collect();
            if !others.is_empty() {
                specs.push(MergeSpec { keeper: k.path.clone(), size: g.size, others });
            }
        }
        specs
    }

    fn confirm_merge(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let specs = self.specs();
        if specs.is_empty() || self.working {
            return;
        }
        let groups = specs.len();
        let links: usize = specs.iter().map(|s| s.others.len()).sum();
        let saving = self.total_saving();
        let this = cx.entity().downgrade();
        let specs2 = specs.clone();
        let go = Button::new(t!("Merge into hard links"), Kind::Primary, move |_, _, cx| {
            let specs = specs2.clone();
            let _ = this.update(cx, |v, cx| v.do_merge(specs, cx));
            Ok(())
        });
        prompt::show(
            t!("Merge duplicates into hard links?"),
            Some(tf!(
                "{} groups, {} copies will be replaced by hard links to the main file of their group; about {} can be freed.\n\nThe copies are checked again before each replacement (same size, same content, same volume); a copy that changed is skipped. Hard links share one copy of the data on disk. While RustyFiles runs, editing one place in place is detected and the other places are split into independent copies with the original content (copy-on-write); files up to {} per group are protected that way, larger ones and copies saved as new files are detached automatically.",
                groups,
                links,
                format::size(saving),
                format::size(SNAPSHOT_PER_GROUP_MAX)
            )),
            None,
            vec![go, Button::cancel()],
            window,
            cx,
        );
    }

    fn do_merge(&mut self, specs: Vec<MergeSpec>, cx: &mut Context<Self>) {
        if self.working {
            return;
        }
        self.working = true;
        self.note = Some(t!("Merging into hard links…").to_string());
        cx.notify();
        let (tx, rx) = futures::channel::oneshot::channel::<MergeReport>();
        std::thread::Builder::new()
            .name("rf-hardlink-merge".into())
            .spawn(move || {
                let _ = tx.send(merge_groups(specs));
            })
            .ok();
        cx.spawn(async move |this, cx| {
            let Ok(report) = rx.await else { return };
            let _ = this.update(cx, |v, cx| {
                v.working = false;
                let summary = report.summary();
                v.refresh_managed();
                if report.links_created > 0 {
                    v.start(cx);
                }
                v.note = Some(summary);
                cx.notify();
            });
        })
        .detach();
    }

    fn do_split(&mut self, id: String, cx: &mut Context<Self>) {
        if self.working {
            return;
        }
        self.working = true;
        self.note = Some(t!("Splitting into independent copies…").to_string());
        cx.notify();
        let (tx, rx) = futures::channel::oneshot::channel::<Result<SplitReport, String>>();
        std::thread::Builder::new()
            .name("rf-hardlink-split".into())
            .spawn(move || {
                let _ = tx.send(split_group(id));
            })
            .ok();
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else { return };
            let _ = this.update(cx, |v, cx| {
                v.working = false;
                v.note = Some(match res {
                    Ok(rep) => {
                        let mut s = tf!("Split {} locations into independent copies ({} copied).", rep.split, format::size(rep.bytes_copied));
                        if !rep.failures.is_empty() {
                            s.push('\n');
                            s.push_str(&tf!("Failed on some files: {}", rep.failures.join("; ")));
                        }
                        s
                    }
                    Err(e) => e,
                });
                v.refresh_managed();
                cx.notify();
            });
        })
        .detach();
    }

    fn split_dialog(&mut self, id: String, count: usize, size: u64, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        let go = Button::new(t!("Split into independent copies"), Kind::Primary, move |_, _, cx| {
            let id = id.clone();
            let _ = this.update(cx, |v, cx| v.do_split(id, cx));
            Ok(())
        });
        prompt::show(
            t!("Split this hard-link group?"),
            Some(tf!(
                "{} locations share one copy of the file. Splitting copies the file for every location after the main one, so each can be edited on its own; this uses about {} of disk space.",
                count,
                format::size(size * count.saturating_sub(1) as u64)
            )),
            None,
            vec![go, Button::cancel()],
            window,
            cx,
        );
    }

    fn min_size_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = Self::min_mb(cx).to_string();
        let this = cx.entity().downgrade();
        let go = Button::new(t!("Save minimum size"), Kind::Primary, move |value, _, cx| {
            let raw = value.unwrap_or_default();
            let Ok(n) = raw.trim().parse::<u32>() else {
                return Err(t!("Enter a whole number of megabytes (0: every non-empty file)").to_string());
            };
            if n > 1024 * 1024 {
                return Err(t!("The value is too large").to_string());
            }
            crate::settings::update(cx, |s| s.hardlinks_min_mb = n);
            let _ = this.update(cx, |v, cx| {
                v.note = Some(if n == 0 {
                    t!("Minimum file size: every non-empty file.").to_string()
                } else {
                    tf!("Minimum file size: {}.", format::size(n as u64 * 1024 * 1024))
                });
                cx.notify();
            });
            Ok(())
        });
        prompt::show(
            t!("Smallest file for hard links"),
            Some(t!("Files smaller than this are left out of the scan and are never merged into hard links. 0 compares every non-empty file; the limit is saved in Settings → Files.").to_string()),
            Some((current, t!("e.g. 1").into())),
            vec![go, Button::cancel()],
            window,
            cx,
        );
    }

    fn file_menu(&mut self, gi: usize, fi: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.outcome().and_then(|o| o.groups.get(gi)).and_then(|g| g.files.get(fi)) else { return };
        let path = d.path.clone();
        let me = cx.entity().downgrade();
        let mut items = Vec::new();
        {
            let path = path.clone();
            items.push(Item::action(t!("Aç"), MenuIcon::Lucide(L::SquareArrowOutUpRight), move |_, cx| crate::folder_view::open_in_background(path.clone(), cx)));
        }
        {
            let (me, path) = (me.clone(), path.clone());
            items.push(Item::action(t!("Klasörde göster"), MenuIcon::Lucide(L::FolderSearch), move |_, cx| {
                let _ = me.update(cx, |_, cx| cx.emit(DiskEvent::ShowInFolder(path.clone())));
            }));
        }
        {
            let (me, path) = (me.clone(), path.clone());
            items.push(Item::action(t!("Use as main file"), MenuIcon::Lucide(L::Check), move |_, cx| {
                let _ = me.update(cx, |v, cx| {
                    if let Some(gi) = v.outcome().and_then(|o| o.groups.iter().position(|g| g.files.iter().any(|d| d.path == path))) {
                        v.choose_keeper(gi, fi, cx);
                    }
                });
            }));
        }
        fluent_menu::show(Menu { quick: Vec::new(), items }, window.mouse_position(), window, cx);
    }
}

fn group_saving(g: &Group, keeper: usize) -> u64 {
    g.files.iter().enumerate().filter(|(i, d)| *i != keeper && d.links.is_empty()).map(|(_, _)| g.size).sum()
}

/// The copy kept to begin with: a plain file (no other names of its own) when there is one, the newest of those; the
/// first one on a tie.
fn default_keeper(g: &Group) -> usize {
    let mut best = 0usize;
    for (i, d) in g.files.iter().enumerate() {
        let (bp, bm) = (g.files[best].links.is_empty(), g.files[best].modified);
        let (p, m) = (d.links.is_empty(), d.modified);
        if (p && !bp) || (p == bp && m > bm) {
            best = i;
        }
    }
    best
}

fn btn(id: &'static str, p: &Palette, label: impl Into<SharedString>, primary: bool, enabled: bool) -> Stateful<Div> {
    div()
        .id(id)
        .h(px(30.))
        .px_3()
        .flex()
        .items_center()
        .rounded(theme::RADIUS_SM)
        .text_sm()
        .whitespace_nowrap()
        .when(primary, |d| d.bg(p.accent).text_color(p.accent_text))
        .when(!primary, |d| d.bg(p.hover).border_1().border_color(p.border).text_color(p.text))
        .when(enabled, |d| d.cursor_pointer().tab_index(0).active(|s| s.opacity(0.8)).when(!primary, |d| d.hover(|s| s.bg(p.pressed))))
        .when(!enabled, |d| d.opacity(0.5))
        .child(label.into())
}

impl Render for HardlinksView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let main: AnyElement = match &self.state {
            State::Idle => self.render_idle(&p, cx).into_any_element(),
            State::Searching { scan, folder, started } => {
                let pr = scan.progress();
                let (files, files_total) = (pr.files_done.load(Ordering::Relaxed), pr.files_total.load(Ordering::Relaxed));
                let (bytes, bytes_total) = (pr.bytes_done.load(Ordering::Relaxed), pr.bytes_total.load(Ordering::Relaxed));
                let what = match pr.phase() {
                    Phase::Sizes => t!("Boyutlar karşılaştırılıyor…").to_string(),
                    Phase::Starts => t!("{n} dosyanın başı okunuyor…").replace("{n}", &files_total.to_string()),
                    Phase::Whole | Phase::Done => t!("{n} dosya tamamen okunuyor…").replace("{n}", &files_total.to_string()),
                };
                let frac = if bytes_total > 0 { (bytes as f32 / bytes_total as f32).clamp(0., 1.) } else { 0. };
                let detail = format!("{files} / {files_total} · {} / {} · {} s", format::size(bytes), format::size(bytes_total), started.elapsed().as_secs());
                v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .child(Icon::new(L::Link).size(px(36.)).text_color(p.accent))
                    .child(div().text_color(p.text).child(what))
                    .child(div().text_xs().text_color(p.text_tertiary).child(folder.to_string_lossy().into_owned()))
                    .child(div().w(px(320.)).h(px(4.)).rounded_full().bg(p.pressed).child(div().h_full().rounded_full().bg(p.accent).w(px(320. * frac))))
                    .child(div().text_sm().text_color(p.text_secondary).child(detail))
                    .child(btn("hl-cancel", &p, t!("İptal"), false, true).on_click(cx.listener(|v, _, _, cx| v.cancel(cx))))
                    .into_any_element()
            }
            State::Done { .. } => self.render_done(&p, cx).into_any_element(),
        };
        if self.managed.is_empty() {
            main.into_any_element()
        } else {
            v_flex().size_full().child(div().flex_1().min_h_0().child(main)).child(self.render_managed(&p, cx)).into_any_element()
        }
    }
}

impl HardlinksView {
    fn render_idle(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let folder = self.parent.upgrade().and_then(|v| v.read(cx).search_target()).map(|(_, _, f)| f);
        let min = Self::min_bytes(cx);
        let size_line = if min == 0 {
            t!("Every non-empty file is compared.").to_string()
        } else {
            tf!("Files smaller than {} are left out.", format::size(min))
        };
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_2()
            .px_6()
            .child(Icon::new(L::Link).size(px(36.)).text_color(p.accent))
            .child(div().text_color(p.text).child(t!("Free space with hard links")))
            .when_some(folder, |d, f| d.child(div().text_sm().text_color(p.text_secondary).child(f.to_string_lossy().into_owned())))
            .child(div().text_xs().text_color(p.text_tertiary).child(size_line))
            .child(
                div().text_xs().text_color(p.text_tertiary).max_w(px(560.)).text_center().whitespace_normal().child(t!(
                    "Finds duplicate files, keeps one main file per group and replaces the other copies with hard links to it. Hard links share one copy of the data on disk; while RustyFiles runs, editing one place in place is detected and the other places are split into independent copies with the original content, so a change at one location does not change the others."
                )),
            )
            .when_some(self.note.clone(), |d, n| d.child(div().text_xs().text_color(p.text_secondary).max_w(px(560.)).text_center().whitespace_normal().child(n)))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .pt_2()
                    .child(btn("hl-find", p, t!("Scan for duplicates"), true, true).on_click(cx.listener(|v, _, _, cx| v.start(cx))))
                    .child(btn("hl-min", p, t!("Minimum file size…"), false, true).on_click(cx.listener(|v, _, window, cx| v.min_size_dialog(window, cx)))),
            )
    }

    fn render_done(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let State::Done { out, folder } = &self.state else { unreachable!() };
        let saving = self.total_saving();
        let mut summary = if out.groups.is_empty() {
            t!("No duplicate files found.").to_string()
        } else {
            tf!(
                "{} groups of identical files · up to {} can be freed with hard links",
                out.groups.len(),
                format::size(saving)
            )
        };
        if out.skipped > 0 {
            let skipped = match out.skipped {
                1 => t!("1 dosya okunamadı (kullanımda, erişim yok, yalnızca çevrimiçi ya da değişti)").to_string(),
                n => t!("{n} dosya okunamadı (kullanımda, erişim yok, yalnızca çevrimiçi ya da değişti)").replace("{n}", &n.to_string()),
            };
            summary.push_str(&format!("  ·  {skipped}"));
        }
        let has = !out.groups.is_empty();
        let merge_label = if has {
            tf!("Merge into hard links (free {})", format::size(saving))
        } else {
            t!("Merge into hard links").to_string()
        };
        let min = Self::min_mb(cx);
        let min_hint = if min == 0 {
            t!("Every non-empty file").to_string()
        } else {
            format::size(min as u64 * 1024 * 1024)
        };
        let can_merge = has && !self.working;
        let bar = h_flex()
            .px_3()
            .py_2()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(p.divider)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().text_sm().text_color(p.text).child(summary))
                    .child(div().text_xs().text_color(p.text_tertiary).overflow_hidden().text_ellipsis().whitespace_nowrap().child(folder.to_string_lossy().into_owned())),
            )
            .child(btn("hl-min-2", p, tf!("Smallest file: {}", min_hint), false, true).on_click(cx.listener(|v, _, window, cx| v.min_size_dialog(window, cx))))
            .child(btn("hl-again", p, t!("Yeniden ara"), false, true).on_click(cx.listener(|v, _, _, cx| v.start(cx))))
            .when(has, |d| {
                d.child(btn("hl-merge", p, merge_label, true, can_merge).when(can_merge, |b| b.on_click(cx.listener(|v, _, window, cx| v.confirm_merge(window, cx)))))
            });
        let hint = has.then(|| {
            div()
                .px_3()
                .py_1()
                .text_xs()
                .text_color(p.text_tertiary)
                .border_b_1()
                .border_color(p.divider)
                .child(t!("Click a file to choose the main file of its group; the other copies become hard links to it."))
        });
        let note = self.note.clone().map(|n| {
            div().px_3().py_1().text_xs().text_color(p.text_secondary).whitespace_normal().border_b_1().border_color(p.divider).child(n)
        });
        let body = if has {
            let pal = *p;
            uniform_list("hl-rows", self.rows.len(), cx.processor(move |v, range: std::ops::Range<usize>, _, cx| v.render_rows(range, &pal, cx)))
                .track_scroll(&self.scroll)
                .flex_1()
                .min_h_0()
                .p_1()
                .into_any_element()
        } else {
            div().flex_1().into_any_element()
        };
        v_flex().size_full().child(bar).children(hint).children(note).child(body)
    }

    fn render_managed(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let total_paths: usize = self.managed.iter().map(|g| g.paths.len()).sum();
        let total_saved: u64 = self.managed.iter().map(|g| g.size * g.paths.len().saturating_sub(1) as u64).sum();
        let mut rows = v_flex().gap_1();
        for g in &self.managed {
            let name = g.keeper.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let dir = g.keeper.parent().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
            let badge = if g.protected {
                t!("write-split protected").to_string()
            } else {
                t!("too large for automatic protection — split before editing").to_string()
            };
            let id = g.id.clone();
            let count = g.paths.len();
            let size = g.size;
            rows = rows.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .py_1()
                    .px_1()
                    .rounded(theme::RADIUS_SM)
                    .hover(|s| s.bg(p.hover))
                    .child(Icon::new(L::Link).size(px(14.)).text_color(p.accent))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_sm().text_color(p.text).overflow_hidden().text_ellipsis().whitespace_nowrap().child(name))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.text_tertiary)
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .child(tf!(
                                        "{} locations · {} each · saves {} · {} · {}",
                                        count,
                                        format::size(size),
                                        format::size(size * count.saturating_sub(1) as u64),
                                        badge,
                                        dir
                                    )),
                            ),
                    )
                    .child(
                        btn("hl-split", p, t!("Split into independent copies"), false, !self.working)
                            .on_click(cx.listener(move |v, _, window, cx| v.split_dialog(id.clone(), count, size, window, cx))),
                    ),
            );
        }
        v_flex()
            .flex_shrink_0()
            .max_h(px(190.))
            .border_t_1()
            .border_color(p.divider)
            .child(
                div().px_3().pt_2().pb_1().text_xs().text_color(p.text_secondary).child(tf!(
                    "Recorded hard-link groups: {} groups · {} paths · {} saved",
                    self.managed.len(),
                    total_paths,
                    format::size(total_saved)
                )),
            )
            .child(div().id("hl-managed").flex_1().min_h_0().overflow_y_scroll().scrollbar_width(px(10.)).px_2().pb_2().child(rows))
    }

    fn render_rows(&mut self, range: std::ops::Range<usize>, p: &Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(out) = self.outcome() else { return Vec::new() };
        range
            .filter_map(|i| {
                let row = *self.rows.get(i)?;
                Some(match row {
                    Row::Head(gi) => {
                        let g = &out.groups[gi];
                        let keeper = self.keepers.get(gi).copied().unwrap_or(0);
                        let save = group_saving(g, keeper);
                        h_flex()
                            .id(("hl-head", i))
                            .w_full()
                            .h(px(ROW_H))
                            .px_2()
                            .gap_2()
                            .items_end()
                            .pb_1()
                            .text_xs()
                            .child(div().font_weight(FontWeight::SEMIBOLD).text_color(p.text).child(format!("{} × {}", format::size(g.size), g.files.len())))
                            .child(div().text_color(p.text_tertiary).child(tf!("hard links free {}", format::size(save))))
                            .into_any_element()
                    }
                    Row::File(gi, fi) => {
                        let g = &out.groups[gi];
                        let d = &g.files[fi];
                        let is_keeper = self.keepers.get(gi).copied().unwrap_or(0) == fi;
                        let name = d.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        let dir = d.path.parent().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
                        let when = format::datetime(format::filetime_to_unix_ms(d.modified));
                        let links = match d.links.len() {
                            0 => None,
                            1 => Some(t!("+1 sabit bağlantı").to_string()),
                            n => Some(t!("+{n} sabit bağlantı").replace("{n}", &n.to_string())),
                        };
                        h_flex()
                            .id(("hl-file", i))
                            .w_full()
                            .h(px(ROW_H))
                            .px_2()
                            .gap_2()
                            .items_center()
                            .rounded(theme::RADIUS_SM)
                            .text_sm()
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .when(is_keeper, |d| d.bg(p.selection))
                            .child(
                                div()
                                    .size(px(16.))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_full()
                                    .border_1()
                                    .when(is_keeper, |d| d.bg(p.accent).border_color(p.accent).child(Icon::new(L::Check).size(px(11.)).text_color(p.accent_text)))
                                    .when(!is_keeper, |d| d.border_color(p.text_tertiary)),
                            )
                            .when(is_keeper, |d| d.child(div().flex_shrink_0().text_xs().text_color(p.accent).child(t!("Main file"))))
                            .child(div().flex_shrink_0().max_w(px(240.)).overflow_hidden().text_ellipsis().whitespace_nowrap().text_color(p.text).child(name))
                            .child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().text_xs().text_color(p.text_tertiary).child(dir))
                            .children(links.map(|l| div().flex_shrink_0().text_xs().text_color(p.text_tertiary).child(l)))
                            .child(div().flex_shrink_0().text_xs().text_color(p.text_secondary).child(when))
                            .on_click(cx.listener(move |v, ev: &ClickEvent, _, cx| {
                                if ev.click_count() >= 2 {
                                    if let Some(d) = v.outcome().and_then(|o| o.groups.get(gi)).and_then(|g| g.files.get(fi)) {
                                        crate::folder_view::open_in_background(d.path.clone(), cx);
                                    }
                                } else {
                                    v.choose_keeper(gi, fi, cx);
                                }
                            }))
                            .on_mouse_down(MouseButton::Right, cx.listener(move |v, _: &MouseDownEvent, window, cx| v.file_menu(gi, fi, window, cx)))
                            .into_any_element()
                    }
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{MergeSpec, default_keeper, group_saving, managed_snapshot, merge_groups, split_group, take_notes};
    use rf_win::duplicates::{Dup, Group};
    use rf_win::hardlinks as hl;
    use std::path::PathBuf;
    use std::time::Duration;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let d = std::env::temp_dir().join(format!("rf-disk-hardlinks-{}-{tag}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn dup(path: &str, modified: u64, links: Vec<PathBuf>) -> Dup {
        Dup { path: path.into(), modified, links }
    }

    #[test]
    fn the_newest_plain_file_is_kept_and_linked_copies_free_nothing() {
        let mut g = Group { size: 100, files: vec![dup("a", 5, vec![]), dup("b", 9, vec![]), dup("c", 7, vec![])] };
        assert_eq!(default_keeper(&g), 1, "the newest plain copy is the main file");
        assert_eq!(group_saving(&g, 1), 200);
        g.files[0].links.push("elsewhere".into());
        assert_eq!(default_keeper(&g), 1, "plain files are preferred over linked ones");
        assert_eq!(group_saving(&g, 1), 100, "a copy with other names frees nothing");
    }

    #[test]
    fn merged_groups_are_recorded_and_an_in_place_edit_is_split_by_the_guard() {
        let d = temp_dir("guard");
        let a = d.join("a.v");
        let b = d.join("b.v");
        let content = b"module m; endmodule\n".repeat(40);
        std::fs::write(&a, &content).unwrap();
        std::fs::write(&b, &content).unwrap();
        let rep = merge_groups(vec![MergeSpec { keeper: a.clone(), size: content.len() as u64, others: vec![b.clone()] }]);
        assert_eq!(rep.groups_merged, 1, "{:?}", rep.failures);
        assert_eq!(rep.links_created, 1, "{:?}", rep.failures);
        assert_eq!(rep.bytes_freed, content.len() as u64);
        let (ia, ib) = (hl::info(&a).unwrap(), hl::info(&b).unwrap());
        assert_eq!(ia.index, ib.index, "b is a hard link to a");
        assert_eq!(ia.links, 2);
        let (_, groups) = managed_snapshot();
        assert!(groups.iter().any(|g| g.keeper == a && g.protected), "the group is recorded with a snapshot");
        // let the folder watch get armed before the edit (in use it is armed long before anyone edits)
        std::thread::sleep(Duration::from_millis(350));

        // an in-place write through b changes the shared file; the guard restores a's original content and splits it off
        std::fs::write(&b, b"edited-content").unwrap();
        let mut restored = false;
        for _ in 0..160 {
            std::thread::sleep(Duration::from_millis(50));
            let (ra, rb) = (std::fs::read(&a).unwrap_or_default(), std::fs::read(&b).unwrap_or_default());
            if ra == content && rb == b"edited-content" && hl::info(&a).unwrap().index != hl::info(&b).unwrap().index {
                restored = true;
                break;
            }
        }
        if !restored {
            eprintln!("DEBUG notes: {:?}", take_notes());
            eprintln!("DEBUG a: {:?}", hl::info(&a));
            eprintln!("DEBUG b: {:?}", hl::info(&b));
        }
        assert!(restored, "a should be restored to the original content and split off");
        let (_, groups) = managed_snapshot();
        assert!(groups.iter().all(|g| g.keeper != a), "a lone copy is no longer a group");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn split_breaks_the_record_and_keeps_every_copy() {
        let d = temp_dir("split");
        let a = d.join("a.bin");
        let b = d.join("b.bin");
        let c = d.join("c.bin");
        let content = vec![7u8; 4096];
        for p in [&a, &b, &c] {
            std::fs::write(p, &content).unwrap();
        }
        let rep = merge_groups(vec![MergeSpec { keeper: a.clone(), size: content.len() as u64, others: vec![b.clone(), c.clone()] }]).clone();
        assert_eq!(rep.links_created, 2, "{:?}", rep.failures);
        assert_eq!(hl::info(&a).unwrap().index, hl::info(&c).unwrap().index);
        let (_, groups) = managed_snapshot();
        let id = groups.iter().find(|g| g.keeper == a).map(|g| g.id.clone()).expect("group recorded");
        let srep = split_group(id.clone()).unwrap();
        assert_eq!(srep.split, 2, "{:?}", srep.failures);
        let (ia, ib, ic) = (hl::info(&a).unwrap(), hl::info(&b).unwrap(), hl::info(&c).unwrap());
        assert_eq!((ia.links, ib.links, ic.links), (1, 1, 1), "every name is an independent file again");
        assert_ne!(ia.index, ib.index);
        assert_ne!(ib.index, ic.index);
        for p in [&a, &b, &c] {
            assert_eq!(std::fs::read(p).unwrap(), content);
        }
        let (_, groups) = managed_snapshot();
        assert!(groups.iter().all(|g| g.id != id), "the record is gone");
        let _ = std::fs::remove_dir_all(&d);
    }
}
