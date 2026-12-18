//! Disk usage on Linux: where the space under a folder goes (the "Show disk usage" view).
//!
//! The same tree as rf-win's: a compact struct-of-arrays where every directory's entries get one
//! contiguous run of ids, reserved when the directory is listed, so a parent's id is always below
//! its children's and one backwards pass totals every folder. The folder is listed by a few
//! low-priority threads with `read_dir` and `lstat`.
//!
//! What it counts follows the folder sizes column (`foldersize`): symbolic links are neither
//! counted nor followed (Windows leaves its reparse points out the same way), unreadable folders
//! are skipped, and a file with several hard links counts under each of its names. Two things are
//! Linux's own:
//! - The walk stays on the file system of the folder it starts from, like `du -x`. Under `/` that
//!   leaves out `/proc`, `/sys`, `/run` and the like (`/proc/kcore` alone claims 128 TB) and other
//!   disks mounted below; they are analysed by opening them. A folder mounted again somewhere
//!   else on the same file system (a bind mount) is left out too, or its files would count twice.
//! - The size on disk is what the file system says the file holds (`st_blocks`), so sparse and
//!   compressed files count what they really take.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use parking_lot::{Condvar, Mutex};

const DIR: u8 = 1;
/// No parent: the root.
const NONE: u32 = u32::MAX;

/// Which size ranks and measures the entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Metric {
    /// What the files hold.
    #[default]
    Logical,
    /// What they take on the disk.
    OnDisk,
}

/// What the walk has found so far, readable from any thread while it runs.
#[derive(Default)]
pub struct Progress {
    pub entries: AtomicU64,
    pub bytes: AtomicU64,
}

/// The finished tree. Id 0 is the folder that was walked.
#[derive(Clone)]
pub struct DiskTree {
    root: PathBuf,
    parent: Vec<u32>,
    name_off: Vec<u32>,
    name_len: Vec<u16>,
    size: Vec<u64>,
    /// Size on disk of every entry (a folder's is its total). Unlike on Windows it cannot be worked
    /// out from the size, so files keep their own.
    alloc: Vec<u64>,
    /// A folder's place in the folder-only arrays below; `NONE` for files.
    slot: Vec<u32>,
    /// Per folder (by slot): files below, children `first..first + count`.
    dir_files: Vec<u32>,
    dir_first: Vec<u32>,
    dir_count: Vec<u32>,
    flags: Vec<u8>,
    /// The names as the file system has them: bytes, not always UTF-8.
    names: Vec<u8>,
    /// Folders that could not be listed (permission denied and the like).
    skipped: u32,
    cancelled: bool,
}

/// One listed directory, waiting to be put into the arrays.
struct Chunk {
    base: u32,
    parent: u32,
    names: Vec<u8>,
    lens: Vec<u16>,
    sizes: Vec<u64>,
    allocs: Vec<u64>,
    flags: Vec<u8>,
}

/// The folders still to list, shared by the walking threads. `busy` counts the threads listing
/// one right now: the walk is over when nothing is queued and nobody is busy.
struct Queue {
    todo: Vec<(PathBuf, u32)>,
    busy: usize,
}

struct Build<'a> {
    /// The file system the walk stays on.
    dev: u64,
    queue: Mutex<Queue>,
    wake: Condvar,
    next: AtomicU32,
    chunks: Mutex<Vec<Chunk>>,
    cancel: &'a AtomicBool,
    progress: &'a Progress,
    skipped: AtomicU32,
}

impl Build<'_> {
    fn worker(&self) {
        // Below the interface and everything else the user runs, like the Windows walk's below-normal
        // threads. On Linux the nice value belongs to the thread, and these threads end with the walk.
        unsafe {
            let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
            libc::setpriority(libc::PRIO_PROCESS, tid, 10);
        }
        loop {
            let (dir, id) = {
                let mut q = self.queue.lock();
                loop {
                    if let Some(job) = q.todo.pop() {
                        q.busy += 1;
                        break job;
                    }
                    if q.busy == 0 {
                        return;
                    }
                    self.wake.wait(&mut q);
                }
            };
            let subs = self.list(&dir, id);
            let mut q = self.queue.lock();
            q.busy -= 1;
            let more = !subs.is_empty();
            q.todo.extend(subs);
            if more || q.busy == 0 {
                self.wake.notify_all();
            }
        }
    }

    /// Lists one directory into a chunk and gives back its sub-folders to list.
    fn list(&self, dir: &Path, id: u32) -> Vec<(PathBuf, u32)> {
        if self.cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let Ok(read) = std::fs::read_dir(dir) else {
            self.skipped.fetch_add(1, Ordering::Relaxed);
            return Vec::new();
        };
        let (mut names, mut lens, mut sizes, mut allocs, mut flags, mut subs) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut bytes = 0u64;
        for entry in read.flatten() {
            // (an entry deleted since the listing has no metadata: it is simply not there)
            let Ok(md) = entry.metadata() else { continue };
            let kind = md.file_type();
            if kind.is_symlink() {
                continue;
            }
            let is_dir = kind.is_dir();
            if is_dir && md.dev() != self.dev {
                // another file system mounted here
                continue;
            }
            if is_dir && is_mount_point(&entry.path()) {
                // a folder of this same file system mounted here (a bind mount): its device is the
                // walk's own, so only the mount tells it apart, and walked it would count the files
                // of the folder it shows a second time
                continue;
            }
            let name = entry.file_name();
            let name = &name.as_bytes()[..name.len().min(u16::MAX as usize)];
            let (size, alloc) = if is_dir { (0, 0) } else { (md.len(), md.blocks().saturating_mul(512)) };
            if is_dir {
                subs.push((flags.len() as u32, entry.path()));
            }
            lens.push(name.len() as u16);
            names.extend_from_slice(name);
            sizes.push(size);
            allocs.push(alloc);
            flags.push(if is_dir { DIR } else { 0 });
            bytes += size;
        }
        if lens.is_empty() {
            return Vec::new();
        }
        self.progress.entries.fetch_add(lens.len() as u64, Ordering::Relaxed);
        self.progress.bytes.fetch_add(bytes, Ordering::Relaxed);
        let base = self.next.fetch_add(lens.len() as u32, Ordering::Relaxed);
        self.chunks.lock().push(Chunk { base, parent: id, names, lens, sizes, allocs, flags });
        subs.into_iter().map(|(k, path)| (path, base + k)).collect()
    }
}

/// Whether something is mounted on `dir` (statx's mount-root attribute). A kernel without it (before
/// 5.8) says no, and such a folder is walked as before.
fn is_mount_point(dir: &Path) -> bool {
    let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else { return false };
    let mut stx: libc::statx = unsafe { std::mem::zeroed() };
    let flags = libc::AT_SYMLINK_NOFOLLOW | libc::AT_STATX_DONT_SYNC;
    if unsafe { libc::statx(libc::AT_FDCWD, c.as_ptr(), flags, libc::STATX_TYPE, &mut stx) } != 0 {
        return false;
    }
    let bit = libc::STATX_ATTR_MOUNT_ROOT as u64;
    stx.stx_attributes_mask & bit != 0 && stx.stx_attributes & bit != 0
}

impl DiskTree {
    /// Walks `root` (blocking; `cancel` stops it early, and the tree then holds what was found
    /// so far, see [`DiskTree::cancelled`]). `progress` is updated as directories are listed.
    pub fn build(root: &Path, cancel: &AtomicBool, progress: &Progress) -> DiskTree {
        let b = Build {
            // (the root itself may be a link to a folder: the walk starts where it leads)
            dev: std::fs::metadata(root).map_or(0, |m| m.dev()),
            queue: Mutex::new(Queue { todo: vec![(root.to_path_buf(), 0)], busy: 0 }),
            wake: Condvar::new(),
            next: AtomicU32::new(1),
            chunks: Mutex::new(Vec::new()),
            cancel,
            progress,
            skipped: AtomicU32::new(0),
        };
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(4, 8);
        std::thread::scope(|s| {
            for i in 0..threads {
                let b = &b;
                let _ = std::thread::Builder::new().name(format!("rf-diskusage-{i}")).spawn_scoped(s, move || b.worker());
            }
        });
        let total = b.next.load(Ordering::Relaxed) as usize;
        DiskTree::assemble(root, total, b.chunks.into_inner(), b.skipped.load(Ordering::Relaxed), cancel.load(Ordering::Relaxed))
    }

    /// Lays the listed directories out as the arrays. `total` is the number of ids reserved, the
    /// root's included.
    fn assemble(root: &Path, total: usize, mut chunks: Vec<Chunk>, skipped: u32, cancelled: bool) -> DiskTree {
        chunks.sort_unstable_by_key(|c| c.base);
        let dirs = 1 + chunks.iter().map(|c| c.flags.iter().filter(|&&f| f & DIR != 0).count()).sum::<usize>();
        let mut t = DiskTree {
            root: root.to_path_buf(),
            parent: vec![NONE; total],
            name_off: vec![0; total],
            name_len: vec![0; total],
            size: vec![0; total],
            alloc: vec![0; total],
            slot: vec![NONE; total],
            dir_files: Vec::with_capacity(dirs),
            dir_first: Vec::with_capacity(dirs),
            dir_count: Vec::with_capacity(dirs),
            flags: vec![0; total],
            names: Vec::with_capacity(chunks.iter().map(|c| c.names.len()).sum()),
            skipped,
            cancelled,
        };
        t.flags[0] = DIR;
        t.new_slot(0);
        // chunks in id order: a folder's own entry (in its parent's listing) is laid out, and
        // gets its slot, before its listing comes
        for c in chunks {
            let ps = t.slot[c.parent as usize] as usize;
            t.dir_count[ps] = c.lens.len() as u32;
            t.dir_first[ps] = c.base;
            let mut off = 0usize;
            for (k, (&len, &f)) in c.lens.iter().zip(&c.flags).enumerate() {
                let i = c.base as usize + k;
                t.parent[i] = c.parent;
                t.name_off[i] = t.names.len() as u32;
                t.name_len[i] = len;
                t.flags[i] = f;
                t.names.extend_from_slice(&c.names[off..off + len as usize]);
                off += len as usize;
                if f & DIR == 0 {
                    t.size[i] = c.sizes[k];
                    t.alloc[i] = c.allocs[k];
                } else {
                    t.new_slot(i as u32);
                }
            }
        }
        // ids reserved by a cancelled walk but never filled keep parent NONE and size 0; a
        // child's id is always greater than its parent's, so one pass backwards totals everything
        for i in (1..total).rev() {
            let p = t.parent[i];
            if p != NONE {
                let files = t.files(i as u32);
                t.size[p as usize] += t.size[i];
                t.alloc[p as usize] += t.alloc[i];
                let ps = t.slot[p as usize] as usize;
                t.dir_files[ps] = t.dir_files[ps].saturating_add(files);
            }
        }
        t
    }

    fn new_slot(&mut self, i: u32) {
        self.slot[i as usize] = self.dir_files.len() as u32;
        self.dir_files.push(0);
        self.dir_first.push(0);
        self.dir_count.push(0);
    }

    pub fn root_path(&self) -> &Path {
        &self.root
    }

    /// Entries, the root included.
    pub fn len(&self) -> usize {
        self.parent.len()
    }

    pub fn is_empty(&self) -> bool {
        self.parent.len() <= 1
    }

    /// The walk was stopped before it finished.
    pub fn cancelled(&self) -> bool {
        self.cancelled
    }

    /// Folders that could not be read.
    pub fn skipped(&self) -> u32 {
        self.skipped
    }

    /// Bytes held (arrays and names).
    pub fn memory(&self) -> usize {
        let n = self.parent.capacity();
        n * (4 + 4 + 2 + 8 + 8 + 4 + 1) + self.dir_files.capacity() * (4 + 4 + 4) + self.names.capacity()
    }

    fn raw_name(&self, i: u32) -> &[u8] {
        let (o, l) = (self.name_off[i as usize] as usize, self.name_len[i as usize] as usize);
        &self.names[o..o + l]
    }

    /// The name to show. A name that is not UTF-8 (a file from an old system or a broken archive)
    /// shows as a replacement character; [`DiskTree::path`] still has its real bytes.
    pub fn name(&self, i: u32) -> &str {
        std::str::from_utf8(self.raw_name(i)).unwrap_or("\u{FFFD}")
    }

    pub fn is_dir(&self, i: u32) -> bool {
        self.flags[i as usize] & DIR != 0
    }

    pub fn parent(&self, i: u32) -> Option<u32> {
        Some(self.parent[i as usize]).filter(|&p| p != NONE)
    }

    pub fn size(&self, i: u32) -> u64 {
        self.size[i as usize]
    }

    pub fn allocated(&self, i: u32) -> u64 {
        self.alloc[i as usize]
    }

    pub fn weight(&self, i: u32, m: Metric) -> u64 {
        match m {
            Metric::Logical => self.size(i),
            Metric::OnDisk => self.allocated(i),
        }
    }

    /// Files below `i` (1 for a file).
    pub fn files(&self, i: u32) -> u32 {
        match self.slot[i as usize] {
            // a file counts itself; a reserved id a cancelled walk never filled counts nothing
            NONE => (self.parent[i as usize] != NONE) as u32,
            d => self.dir_files[d as usize],
        }
    }

    /// The ids of `i`'s direct children (none for files and empty folders).
    pub fn children(&self, i: u32) -> impl Iterator<Item = u32> + '_ {
        let ids = match self.slot[i as usize] {
            NONE => 0..0,
            d => {
                let f = self.dir_first[d as usize];
                f..f + self.dir_count[d as usize]
            }
        };
        // (one that was taken out has no parent any more, see `remove`)
        ids.filter(|&c| self.parent[c as usize] != NONE)
    }

    /// Takes `i`, with everything in it, out of the tree: it was deleted, so its size leaves every
    /// folder above it. The other ids stay as they are.
    pub fn remove(&mut self, i: u32) {
        let mut above = self.parent(i);
        let (size, alloc, files) = (self.size(i), self.allocated(i), self.files(i));
        self.parent[i as usize] = NONE;
        while let Some(p) = above {
            let d = self.slot[p as usize] as usize;
            self.size[p as usize] -= size;
            self.alloc[p as usize] -= alloc;
            self.dir_files[d] = self.dir_files[d].saturating_sub(files);
            above = self.parent(p);
        }
    }

    /// Whether `i` is `dir` or lies in it.
    pub fn lies_in(&self, i: u32, dir: u32) -> bool {
        std::iter::successors(Some(i), |&c| self.parent(c)).any(|c| c == dir)
    }

    /// `i`'s children, biggest first (ties by name, plain byte order: this runs on every redraw
    /// of a big folder).
    pub fn sorted_children(&self, i: u32, m: Metric) -> Vec<u32> {
        let mut v: Vec<u32> = self.children(i).collect();
        v.sort_unstable_by(|&a, &b| self.weight(b, m).cmp(&self.weight(a, m)).then_with(|| self.raw_name(a).cmp(self.raw_name(b))));
        v
    }

    /// Full path of `i`.
    pub fn path(&self, i: u32) -> PathBuf {
        let mut parts = Vec::new();
        let mut cur = i;
        while let Some(p) = self.parent(cur) {
            parts.push(cur);
            cur = p;
        }
        let mut path = self.root.clone();
        for &c in parts.iter().rev() {
            path.push(OsStr::from_bytes(self.raw_name(c)));
        }
        path
    }

    /// Id of the entry at `path` if it lies in the tree. Names match exactly: on Linux `a` and `A`
    /// are two files.
    pub fn find(&self, path: &Path) -> Option<u32> {
        let rel = path.strip_prefix(&self.root).ok()?;
        let mut cur = 0u32;
        for comp in rel.components() {
            let want = comp.as_os_str().as_bytes();
            cur = self.children(cur).find(|&c| self.raw_name(c) == want)?;
        }
        Some(cur)
    }
}

/// A walk running in the background. Dropping it (closing the tab) stops the walk.
pub struct DiskScan {
    cancel: Arc<AtomicBool>,
    progress: Arc<Progress>,
    result: Arc<Mutex<Option<DiskTree>>>,
}

impl DiskScan {
    pub fn start(root: PathBuf) -> DiskScan {
        DiskScan::start_with(root, |_, _, _| None)
    }

    /// Like [`DiskScan::start`], but `fast` is tried first. On Windows that reads the NTFS file
    /// table; Linux has no such path, and rf-app passes a `fast` that gives `None`, but a tree it
    /// does give is taken.
    pub fn start_with(root: PathBuf, fast: impl FnOnce(&Path, &AtomicBool, &Progress) -> Option<DiskTree> + Send + 'static) -> DiskScan {
        let scan = DiskScan { cancel: Arc::default(), progress: Arc::default(), result: Arc::default() };
        let (cancel, progress, result) = (scan.cancel.clone(), scan.progress.clone(), scan.result.clone());
        let _ = std::thread::Builder::new().name("rf-diskusage".into()).spawn(move || {
            let quick = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fast(&root, &cancel, &progress))).unwrap_or(None);
            let t = match quick {
                Some(t) => t,
                None => {
                    progress.entries.store(0, Ordering::Relaxed);
                    progress.bytes.store(0, Ordering::Relaxed);
                    DiskTree::build(&root, &cancel, &progress)
                }
            };
            *result.lock() = Some(t);
        });
        scan
    }

    /// (entries, bytes) found so far.
    pub fn progress(&self) -> (u64, u64) {
        (self.progress.entries.load(Ordering::Relaxed), self.progress.bytes.load(Ordering::Relaxed))
    }

    /// The tree once the walk has finished (taken: later calls return `None`).
    pub fn take(&self) -> Option<DiskTree> {
        self.result.lock().take()
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Drop for DiskScan {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rf-linux-diskusage-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn build(root: &Path) -> DiskTree {
        DiskTree::build(root, &AtomicBool::new(false), &Progress::default())
    }

    fn names(t: &DiskTree, i: u32) -> Vec<String> {
        t.sorted_children(i, Metric::Logical).into_iter().map(|c| t.name(c).to_string()).collect()
    }

    #[test]
    fn folders_total_what_lies_in_them() {
        let d = temp("totals");
        fs::create_dir_all(d.join("a/b")).unwrap();
        fs::create_dir(d.join("empty")).unwrap();
        fs::write(d.join("a/one"), vec![0u8; 1000]).unwrap();
        fs::write(d.join("a/b/two"), vec![0u8; 3000]).unwrap();
        fs::write(d.join("top"), vec![0u8; 10]).unwrap();
        let progress = Progress::default();
        let t = DiskTree::build(&d, &AtomicBool::new(false), &progress);
        assert!(!t.cancelled());
        assert_eq!(t.skipped(), 0);
        assert_eq!(t.size(0), 4010);
        assert_eq!(t.files(0), 3);
        assert_eq!(names(&t, 0), ["a", "top", "empty"], "biggest first, ties by name");
        let a = t.find(&d.join("a")).unwrap();
        assert!(t.is_dir(a));
        assert_eq!((t.size(a), t.files(a)), (4000, 2));
        let two = t.find(&d.join("a/b/two")).unwrap();
        assert_eq!(t.path(two), d.join("a/b/two"));
        assert!(t.lies_in(two, a) && !t.lies_in(a, two));
        assert_eq!(progress.entries.load(Ordering::Relaxed), 6);
        assert_eq!(progress.bytes.load(Ordering::Relaxed), 4010);
        // what the files take on the disk is at least what they hold (ext4, tmpfs and btrfs give whole blocks)
        assert!(t.allocated(0) >= 4010, "{}", t.allocated(0));
        assert_eq!(t.allocated(0), t.allocated(a) + t.allocated(t.find(&d.join("top")).unwrap()));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn links_are_neither_counted_nor_followed() {
        let d = temp("links");
        let outside = temp("links-outside");
        fs::write(outside.join("big"), vec![0u8; 5000]).unwrap();
        fs::write(d.join("small"), b"12345").unwrap();
        std::os::unix::fs::symlink(&outside, d.join("to-dir")).unwrap();
        std::os::unix::fs::symlink(outside.join("big"), d.join("to-file")).unwrap();
        let t = build(&d);
        assert_eq!(t.size(0), 5);
        assert_eq!(names(&t, 0), ["small"]);
        let _ = fs::remove_dir_all(&d);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn a_sparse_file_takes_less_on_disk_than_it_holds() {
        let d = temp("sparse");
        let f = fs::File::create(d.join("sparse")).unwrap();
        f.set_len(64 << 20).unwrap();
        drop(f);
        let t = build(&d);
        assert_eq!(t.size(0), 64 << 20);
        assert!(t.allocated(0) < 1 << 20, "{}", t.allocated(0));
        assert_eq!(t.weight(0, Metric::OnDisk), t.allocated(0));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_name_that_is_not_utf8_keeps_its_path() {
        let d = temp("bytes");
        let raw = OsStr::from_bytes(b"caf\xe9");
        // (a file system that refuses such names, like some FUSE ones, has nothing to test)
        if fs::write(d.join(raw), b"x").is_err() {
            return;
        }
        let t = build(&d);
        let i = t.find(&d.join(raw)).unwrap();
        assert_eq!(t.name(i), "\u{FFFD}");
        assert_eq!(t.path(i), d.join(raw));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn names_differing_in_case_are_two_entries() {
        let d = temp("case");
        fs::write(d.join("a"), b"1").unwrap();
        fs::write(d.join("A"), b"22").unwrap();
        let t = build(&d);
        assert_eq!(t.size(t.find(&d.join("a")).unwrap()), 1);
        assert_eq!(t.size(t.find(&d.join("A")).unwrap()), 2);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn removing_an_entry_takes_its_size_from_every_folder_above() {
        let d = temp("remove");
        fs::create_dir_all(d.join("x/y")).unwrap();
        fs::write(d.join("x/y/f"), vec![0u8; 700]).unwrap();
        fs::write(d.join("x/g"), vec![0u8; 300]).unwrap();
        let mut t = build(&d);
        let (x, y) = (t.find(&d.join("x")).unwrap(), t.find(&d.join("x/y")).unwrap());
        let alloc = t.allocated(0);
        let y_alloc = t.allocated(y);
        t.remove(y);
        assert_eq!((t.size(0), t.size(x), t.files(0)), (300, 300, 1));
        assert_eq!(t.allocated(0), alloc - y_alloc);
        assert_eq!(t.children(x).count(), 1);
        assert_eq!(t.find(&d.join("x/y")), None);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn an_unreadable_folder_is_skipped() {
        use std::os::unix::fs::PermissionsExt;
        // (root reads everything)
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let d = temp("unreadable");
        fs::create_dir(d.join("locked")).unwrap();
        fs::write(d.join("locked/f"), b"hidden").unwrap();
        fs::write(d.join("seen"), b"abc").unwrap();
        fs::set_permissions(d.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
        let t = build(&d);
        fs::set_permissions(d.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(t.skipped(), 1);
        assert_eq!(t.size(0), 3);
        assert!(t.find(&d.join("locked")).is_some(), "the folder itself is still listed");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_cancelled_walk_keeps_only_the_root() {
        let d = temp("cancel");
        fs::write(d.join("f"), b"x").unwrap();
        let t = DiskTree::build(&d, &AtomicBool::new(true), &Progress::default());
        assert!(t.cancelled() && t.is_empty());
        assert_eq!((t.size(0), t.files(0)), (0, 0));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_missing_folder_gives_an_empty_tree() {
        let t = build(Path::new("/nonexistent-rf-diskusage"));
        assert!(t.is_empty());
        assert_eq!(t.skipped(), 1);
    }

    #[test]
    fn the_walk_stays_on_one_file_system() {
        // /proc is its own file system on every Linux: listing / must not queue it. (One listing is
        // enough to see it; walking all of / would take the test minutes.)
        let root_dev = fs::metadata("/").unwrap().dev();
        let proc_dev = fs::metadata("/proc").map(|m| m.dev()).unwrap_or(root_dev);
        if proc_dev == root_dev {
            return;
        }
        let progress = Progress::default();
        let cancel = AtomicBool::new(false);
        let b = Build {
            dev: root_dev,
            queue: Mutex::new(Queue { todo: Vec::new(), busy: 0 }),
            wake: Condvar::new(),
            next: AtomicU32::new(1),
            chunks: Mutex::new(Vec::new()),
            cancel: &cancel,
            progress: &progress,
            skipped: AtomicU32::new(0),
        };
        let subs = b.list(Path::new("/"), 0);
        assert!(subs.iter().all(|(p, _)| p != Path::new("/proc")), "{subs:?}");
        assert!(!subs.is_empty(), "/ has folders on the same file system");
    }

    #[test]
    fn a_bind_mounted_folder_is_counted_once() {
        // A bind mount shows a folder a second time on the same file system: same device, same
        // inodes. Mounting needs a user namespace, so the walk runs in this test binary started again
        // by `unshare` (`bind_mount_walk` below). Where user namespaces, or a mount in one, are not
        // allowed there is nothing to test.
        if !std::process::Command::new("unshare").args(["-rm", "--", "true"]).status().is_ok_and(|s| s.success()) {
            return;
        }
        let d = temp("bind");
        fs::create_dir_all(d.join("real")).unwrap();
        fs::create_dir(d.join("shown")).unwrap();
        fs::write(d.join("real/f"), vec![0u8; 100]).unwrap();
        let out = std::process::Command::new("unshare")
            .args(["-rm", "--", "sh", "-c", r#"mount --bind "$1/real" "$1/shown" || exit 77; exec "$2" --exact --ignored --nocapture platform::diskusage::tests::bind_mount_walk"#, "sh"])
            .arg(&d)
            .arg(std::env::current_exe().unwrap())
            .env("RF_DISKUSAGE_BIND_TEST", &d)
            .output()
            .unwrap();
        let _ = fs::remove_dir_all(&d);
        if out.status.code() == Some(77) {
            return; // (the mount was refused)
        }
        let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success() && text.contains("1 passed"), "{text}");
    }

    /// The walk inside the namespace, where `real` is mounted again on `shown`.
    #[test]
    #[ignore = "started by a_bind_mounted_folder_is_counted_once"]
    fn bind_mount_walk() {
        let Some(d) = std::env::var_os("RF_DISKUSAGE_BIND_TEST").map(PathBuf::from) else { return };
        let t = build(&d);
        assert!(t.find(&d.join("shown")).is_none(), "the mount is left out");
        assert!(t.find(&d.join("real/f")).is_some());
        assert_eq!((t.size(0), t.files(0)), (100, 1));
    }

    #[test]
    fn a_scan_runs_in_the_background_and_gives_its_tree_once() {
        let d = temp("scan");
        fs::write(d.join("f"), vec![0u8; 42]).unwrap();
        let scan = DiskScan::start(d.clone());
        let t = loop {
            if let Some(t) = scan.take() {
                break t;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert_eq!(t.size(0), 42);
        assert_eq!(scan.progress(), (1, 42));
        assert!(scan.take().is_none());
        let _ = fs::remove_dir_all(&d);
    }
}
