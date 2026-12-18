//! The folder organizer's hands on Linux: collecting file facts, and running a plan. The same
//! promises as `rf_win::organize`, kept the Linux way:
//! * nothing is ever deleted for good: the only way a file leaves is the trash (the home trash
//!   of `rf_core::freedesktop_trash`, through [`Recycler`]); there is no delete call in this file;
//! * nothing is ever overwritten: a move that meets an existing name is numbered (the rename
//!   itself refuses to replace, `RENAME_NOREPLACE`);
//! * a file that is still being written is left alone: partial-download names, a file another
//!   program holds open for writing, and (in automatic runs) one that changed in the last 10 s;
//! * hidden files (a name starting with a dot, or inside such a folder), links, anything that is
//!   not a plain file, and anything outside the watched folder are skipped again when the step
//!   runs, whatever the plan said;
//! * one failure never stops the rest; every failure is listed;
//! * everything that happened is in one [`Record`], so one undo puts it all back.
//!
//! Blocking: call from a worker thread.

use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rf_core::freedesktop_trash::Trash;
use rf_core::organize::safety::{ProtectedPaths, is_partial_download};
use rf_core::organize::{Dest, FileFact, FileKind, Step, numbered_name};
use rf_core::{Entry, EntryKind};

// What a run reports is the same as on Windows (rf-core has it): the interface reads one shape.
pub use rf_core::organize::runner::{AUTO_CAP, BinSettings, Failure, Record, Recycler, Report, RunOptions, SETTLE_MS, Skip, UndoReport, Why, bin_accepts};

/// Marks a user-facing Turkish text (the app translates it; a test there checks every one has an
/// English pair).
fn tx(s: &'static str) -> &'static str {
    s
}

/// A dot at the start of a name hides it on Linux; there is no hidden or system attribute.
fn hidden(name: &str) -> bool {
    name.starts_with('.')
}

/// The home trash, with the progress of a Status Center job.
pub struct ShellRecycler {
    pub tracker: Arc<crate::fileops::Tracker>,
}

impl Recycler for ShellRecycler {
    fn can_recycle(&self, path: &Path) -> bool {
        Trash::from_env().is_some_and(|t| on_the_trash_file_system(t.root(), path))
    }

    fn bin_takes(&self, path: &Path) -> bool {
        bin_accepts(bin_settings(path), std::fs::symlink_metadata(path).map_or(0, |m| m.len()))
    }

    fn recycle(&self, paths: &[PathBuf]) -> anyhow::Result<Vec<(PathBuf, PathBuf)>> {
        let before = self.tracker.results.lock().unwrap().len();
        // `false`: to the trash, never permanently
        let r = crate::fileops::delete_tracked(paths, false, self.tracker.clone());
        let results = self.tracker.results.lock().unwrap();
        went(r, &results[before.min(results.len())..])
    }
}

/// What a recycle reports. The trash goes on after a file it could not take and says so only at
/// the end, as an error: the files that did go must still reach the undo record, or one undo
/// would not bring them back. The run lists the others as not sent.
fn went(r: anyhow::Result<bool>, sent: &[(PathBuf, PathBuf)]) -> anyhow::Result<Vec<(PathBuf, PathBuf)>> {
    match r {
        Err(e) if sent.is_empty() => Err(e),
        Err(e) => {
            log::warn!("organizer: not every file went to the trash: {e:#}");
            Ok(sent.to_vec())
        }
        Ok(_) => Ok(sent.to_vec()),
    }
}

/// Is `path` on the file system of the trash at `trash_root`? Only the home trash is used here
/// (`rf_core::freedesktop_trash` does not write a drive's own `.Trash-<uid>` yet), so a file on
/// another file system would be copied all the way into the home folder: slow, it fills the home
/// disk with what was meant to free another one, and Windows leaves files on a drive without a bin
/// alone as well. Such files get [`Why::NoRecycleBin`].
fn on_the_trash_file_system(trash_root: &Path, path: &Path) -> bool {
    let Ok(file) = std::fs::symlink_metadata(path) else { return false };
    // (the trash is made the first time something is sent there: its nearest folder that exists tells the file system)
    let mut at = Some(trash_root);
    while let Some(dir) = at {
        if let Ok(m) = std::fs::metadata(dir) {
            return m.dev() == file.dev();
        }
        at = dir.parent();
    }
    false
}

/// What the trash is set to take. The freedesktop trash has no switch and no size of its own, and a
/// file reaches it by a rename on its own file system (see [`on_the_trash_file_system`]), which
/// takes no room: so no size limit is made up here (Windows' "a tenth of the drive" is its bin's
/// own default). It refuses only when there is no trash at all (no home folder).
pub fn bin_settings(_path: &Path) -> BinSettings {
    BinSettings { disabled: Trash::from_env().is_none(), max_bytes: None, drive_bytes: 0 }
}

/// A rename that fails instead of replacing an existing target; to another file system it copies
/// (see [`copy_then_remove`]).
pub fn move_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    match crate::fileops::rename_no_replace(from, to) {
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => copy_then_remove(from, to),
        r => r,
    }
}

static COPY_TOKENS: AtomicU64 = AtomicU64::new(1);

/// A move to another file system, the way rf-win does it: the copy goes to a name nobody else uses
/// (a hidden `.part` file, which every organizer pass ignores), is renamed into place without
/// replacing anything, and only then is the source removed; if that last step is refused the copy
/// is taken away again and the file stays where it was. Two things Windows' copy does by itself
/// are done here: the copy keeps the file's modified time, and a source that changed while it was
/// copied (a writer that was not seen) keeps its place, as the copy would be missing the end.
pub(crate) fn copy_then_remove(from: &Path, to: &Path) -> std::io::Result<()> {
    if exists(to) {
        return Err(std::io::ErrorKind::AlreadyExists.into());
    }
    let before = std::fs::symlink_metadata(from)?;
    let dir = to.parent().unwrap_or(Path::new(""));
    let tmp = dir.join(format!(".rf-moving-{}-{}.part", std::process::id(), COPY_TOKENS.fetch_add(1, Ordering::Relaxed)));
    if let Err(e) = copy_keeping_time(from, &tmp, &before) {
        remove_own_file(&tmp);
        return Err(e);
    }
    match std::fs::symlink_metadata(from) {
        Ok(now) if now.len() == before.len() && now.mtime() == before.mtime() && now.mtime_nsec() == before.mtime_nsec() => {}
        Ok(_) => {
            remove_own_file(&tmp);
            return Err(std::io::Error::other(tx("Dosya kopyalanırken değişti")));
        }
        Err(e) => {
            remove_own_file(&tmp);
            return Err(e);
        }
    }
    // (the same file system now: a plain rename that fails if the name is taken)
    if let Err(e) = move_no_replace(&tmp, to) {
        remove_own_file(&tmp);
        return Err(e);
    }
    if let Err(e) = remove_source(from) {
        remove_own_file(to);
        return Err(e);
    }
    Ok(())
}

fn copy_keeping_time(from: &Path, to: &Path, meta: &std::fs::Metadata) -> std::io::Result<()> {
    std::fs::copy(from, to)?;
    let times = std::fs::FileTimes::new().set_modified(meta.modified()?).set_accessed(meta.accessed()?);
    std::fs::OpenOptions::new().write(true).open(to)?.set_times(times)
}

/// Removes the source of a move once its copy is in place. The one call that takes a user's file
/// away: only ever after the same bytes are at their new name.
fn remove_source(from: &Path) -> std::io::Result<()> {
    std::fs::remove_file(from)
}

/// Removes a file this module made itself a moment ago (a half copy, a copy that has to be taken
/// back).
fn remove_own_file(p: &Path) {
    let _ = std::fs::remove_file(p);
}

/// Removes a folder, but only while it is empty (it fails otherwise, which is wanted): used for
/// the folders a run made itself.
fn remove_empty_dir(p: &Path) {
    let _ = std::fs::remove_dir(p);
}

fn is_link_meta(m: &std::fs::Metadata) -> bool {
    m.file_type().is_symlink()
}

fn time_ms(t: std::io::Result<std::time::SystemTime>) -> i64 {
    t.ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as i64)
}

/// The files of a run that some program has open for writing (rf-win opens each file sharing only
/// reading, which fails while a writer has it; Linux has no such sharing, so `/proc` is asked).
/// One look at `/proc` reads every open descriptor of every program: too much for each of hundreds
/// of steps, so the answer is used for a second, and a writer that starts later is seen by the
/// steps after that.
struct Writers {
    files: HashSet<PathBuf>,
    held: HashSet<PathBuf>,
    at: Option<Instant>,
}

impl Writers {
    fn new<'a>(sources: impl Iterator<Item = &'a Path>) -> Self {
        Writers { files: sources.map(crate::lockers::real_path).collect(), held: HashSet::new(), at: None }
    }

    fn holds(&mut self, path: &Path) -> bool {
        let real = crate::lockers::real_path(path);
        let stale = self.at.is_none_or(|t| t.elapsed() > Duration::from_secs(1));
        if stale || self.files.insert(real.clone()) {
            self.held = crate::lockers::open_for_writing(&self.files);
            self.at = Some(Instant::now());
        }
        self.held.contains(&real)
    }
}

/// The checks every step passes just before it runs (the plan may be minutes old).
fn inspect(step: &Step, opts: &RunOptions, writers: &mut Writers) -> Result<(), Why> {
    let src = &step.source;
    let meta = std::fs::symlink_metadata(src).map_err(|_| Why::Gone)?;
    if is_link_meta(&meta) {
        return Err(Why::Link);
    }
    // a folder, and also a pipe, a socket or a device: none is a file to organize, and opening a
    // pipe to look at it would wait for a writer forever
    if !meta.is_file() {
        return Err(Why::NotAFile);
    }
    let name = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if hidden(&name) {
        return Err(Why::Hidden);
    }
    if is_partial_download(&name) {
        return Err(Why::Partial);
    }
    // (paths compared as they are: Linux names are case-sensitive, unlike the plan's Windows-style comparison)
    let parent = src.parent().unwrap_or(Path::new(""));
    if !(parent == step.root || (step.subfolders && parent.starts_with(&step.root))) {
        return Err(Why::OutsideRoot);
    }
    // a hidden or linked folder between the watched folder and the file (.git, .stversions ...)
    // puts the file out of bounds, as it does in a scan
    if let Some(why) = bad_ancestor(src, &step.root) {
        return Err(why);
    }
    // not the file that was planned any more
    if step.modified_ms > 0 && (meta.len() != step.size || (time_ms(meta.modified()) - step.modified_ms).abs() > 1000) {
        return Err(Why::Changed);
    }
    if writers.holds(src) {
        return Err(Why::InUse);
    }
    if opts.automatic {
        let newest = time_ms(meta.modified()).max(time_ms(meta.created()));
        if opts.now_ms - newest < SETTLE_MS {
            return Err(Why::TooYoung);
        }
    }
    Ok(())
}

/// The folders from the file's own up to (not including) the watched folder: any that is hidden
/// or a link makes the file off limits.
fn bad_ancestor(src: &Path, root: &Path) -> Option<Why> {
    let mut cur = src.parent();
    while let Some(dir) = cur {
        if dir == root || !dir.starts_with(root) {
            break;
        }
        match std::fs::symlink_metadata(dir) {
            Ok(m) => {
                if is_link_meta(&m) {
                    return Some(Why::Link);
                }
                if dir.file_name().is_some_and(|n| hidden(&n.to_string_lossy())) {
                    return Some(Why::Hidden);
                }
            }
            Err(_) => return Some(Why::Gone),
        }
        cur = dir.parent();
    }
    None
}

/// Creates `dir` and its missing parents; the ones that were missing go into `created`.
fn ensure_dir(dir: &Path, created: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let mut missing = Vec::new();
    let mut cur = dir;
    loop {
        // (`metadata` follows a link: a destination such as ~/Pictures that is a link to another
        // disk is a folder to the user, and is used as one)
        match std::fs::metadata(cur) {
            Ok(m) => {
                // a file where a folder is needed
                if !m.is_dir() && missing.is_empty() {
                    return Err(std::io::Error::other(tx("Hedef bir klasör değil, aynı adlı bir dosya var")));
                }
                break;
            }
            // (any other error, access denied say, is not "missing": making the folder would only fail worse)
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            Err(_) => {
                missing.push(cur.to_path_buf());
                match cur.parent() {
                    Some(p) if !p.as_os_str().is_empty() => cur = p,
                    _ => break,
                }
            }
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    created.extend(missing.into_iter().rev());
    Ok(())
}

static TOKENS: AtomicU64 = AtomicU64::new(1);

/// Runs the steps. `progress(done, total, name)` is called before each one; `cancel` is looked
/// at between steps.
pub fn run(steps: &[Step], opts: &RunOptions, recycler: &dyn Recycler, progress: &dyn Fn(usize, usize, &str), cancel: &AtomicBool) -> Report {
    let mut rep = Report { record: Record { token: TOKENS.fetch_add(1, Ordering::Relaxed), ..Record::default() }, ..Report::default() };
    let take = steps.len().min(opts.cap);
    rep.deferred_by_cap = steps.len() - take;
    let mut writers = Writers::new(steps[..take].iter().map(|s| s.source.as_path()));
    let mut bin: Vec<&Step> = Vec::new();
    for (i, st) in steps[..take].iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            rep.cancelled = true;
            break;
        }
        let name = st.source.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        progress(i, take, &name);
        if let Err(why) = inspect(st, opts, &mut writers) {
            rep.skipped.push(Skip { path: st.source.clone(), why });
            continue;
        }
        match &st.dest {
            Dest::Recycle => {
                if !recycler.can_recycle(&st.source) {
                    rep.skipped.push(Skip { path: st.source.clone(), why: Why::NoRecycleBin });
                } else if !recycler.bin_takes(&st.source) {
                    rep.skipped.push(Skip { path: st.source.clone(), why: Why::BinRefuses });
                } else {
                    bin.push(st);
                }
            }
            Dest::Move(dest) => match do_move(&st.source, dest, &mut rep.record.created_dirs) {
                Ok(done) => rep.record.moves.push((st.source.clone(), done)),
                Err(e) => rep.failed.push(Failure { path: st.source.clone(), message: e }),
            },
        }
    }
    // The bin goes last, in one go, which can be long after the first check (copies to another
    // file system in between): every file is looked at once more right before it is sent.
    let mut checked: Vec<&Step> = Vec::new();
    if !rep.cancelled {
        for st in bin {
            match inspect(st, opts, &mut writers) {
                Ok(()) => checked.push(st),
                Err(why) => rep.skipped.push(Skip { path: st.source.clone(), why }),
            }
        }
    }
    let bin = checked;
    if !bin.is_empty() && !rep.cancelled {
        let paths: Vec<PathBuf> = bin.iter().map(|s| s.source.clone()).collect();
        progress(take, take, "");
        match recycler.recycle(&paths) {
            Ok(pairs) => {
                for p in &paths {
                    if !pairs.iter().any(|(orig, _)| orig == p) {
                        rep.failed.push(Failure { path: p.clone(), message: tx("Geri Dönüşüm Kutusu'na gönderilemedi").to_string() });
                    }
                }
                rep.record.recycled = pairs;
            }
            Err(e) => {
                for p in paths {
                    rep.failed.push(Failure { path: p, message: format!("{e:#}") });
                }
            }
        }
    }
    progress(take, take, "");
    rep
}

/// Moves one file; a name that turns out to be taken (someone else was faster than the plan)
/// gets a number. Returns the path it ended up at.
fn do_move(src: &Path, dest: &Path, created: &mut Vec<PathBuf>) -> Result<PathBuf, String> {
    let made_before = created.len();
    let r = move_into(src, dest, created);
    if r.is_err() {
        // folders made for a move that did not happen would only be left behind (and no undo entry
        // exists for a run that moved nothing): take them away again, innermost first
        for d in created.drain(made_before..).rev() {
            remove_empty_dir(&d);
        }
    }
    r
}

fn move_into(src: &Path, dest: &Path, created: &mut Vec<PathBuf>) -> Result<PathBuf, String> {
    if let Some(dir) = dest.parent() {
        ensure_dir(dir, created).map_err(|e| format!("{}: {e}", tx("Hedef klasör oluşturulamadı")))?;
    }
    let dir = dest.parent().map(Path::to_path_buf).unwrap_or_default();
    let name = dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut target = dest.to_path_buf();
    for n in 2..=60u32 {
        match move_no_replace(src, &target) {
            Ok(()) => return Ok(target),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => target = dir.join(numbered_name(&name, n)),
            Err(e) => return Err(e.to_string()),
        }
    }
    Err(tx("Hedefte aynı ad bulundu").to_string())
}

/// Puts the moved files back (newest first) and removes the folders the run made, when they are
/// empty again. A file that is gone, or whose old place has been taken, is left and listed.
/// The trash part of the record is for the caller (`recycle::restore` puts it back).
pub fn undo_moves(rec: &Record) -> UndoReport {
    let mut out = UndoReport::default();
    for (from, to) in rec.moves.iter().rev() {
        let fail = |out: &mut UndoReport, m: &'static str| out.failed.push(Failure { path: to.clone(), message: m.to_string() });
        if std::fs::symlink_metadata(to).is_err() {
            fail(&mut out, tx("Dosya artık yok"));
            continue;
        }
        if std::fs::symlink_metadata(from).is_ok() {
            fail(&mut out, tx("Eski yeri başka bir dosya tutuyor"));
            continue;
        }
        if let Some(dir) = from.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match move_no_replace(to, from) {
            Ok(()) => out.restored += 1,
            Err(e) => out.failed.push(Failure { path: to.clone(), message: e.to_string() }),
        }
    }
    for d in rec.created_dirs.iter().rev() {
        // (fails while anything is inside: that is wanted)
        remove_empty_dir(d);
    }
    out
}

/// Does the moves of the record again (after an undo).
pub fn redo_moves(rec: &Record) -> UndoReport {
    let mut out = UndoReport::default();
    let mut created = Vec::new();
    for (from, to) in &rec.moves {
        if std::fs::symlink_metadata(from).is_err() || std::fs::symlink_metadata(to).is_ok() {
            out.failed.push(Failure { path: from.clone(), message: tx("Dosya taşınamadı").to_string() });
            continue;
        }
        let r = match to.parent() {
            Some(dir) => ensure_dir(dir, &mut created).and_then(|_| move_no_replace(from, to)),
            None => move_no_replace(from, to),
        };
        match r {
            Ok(()) => out.restored += 1,
            Err(e) => out.failed.push(Failure { path: from.clone(), message: e.to_string() }),
        }
    }
    out
}

/// The facts of one plain file. The extension is read the way the folder listing reads it, so a
/// rule's kinds match what the window shows.
fn fact_of(path: PathBuf, m: &std::fs::Metadata, classify: fn(&str) -> FileKind) -> FileFact {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let e = Entry::new(&name, EntryKind::File, m.len(), time_ms(m.modified()), time_ms(m.created()), 0);
    let mut f = FileFact::new(path, e.size, e.modified_ms, e.created_ms, classify(&e.ext));
    f.hidden = hidden(&name);
    f
}

/// Every file of `root` (and of the folders below it, with `subfolders`) as facts. Links are not
/// followed (a linked folder is not entered, a linked file is not this folder's); pipes, sockets
/// and devices are no files; hidden folders and the app's own folders are skipped. `cancelled`
/// is polled between folders and every few thousand names.
pub fn scan(root: &Path, subfolders: bool, classify: fn(&str) -> FileKind, protected: &ProtectedPaths, cancelled: &dyn Fn() -> bool) -> Vec<FileFact> {
    let mut facts = Vec::new();
    let mut stack: Vec<(PathBuf, u32)> = vec![(root.to_path_buf(), 0)];
    'dirs: while let Some((dir, depth)) = stack.pop() {
        if cancelled() {
            break;
        }
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) => {
                log::debug!("organize scan {}: {e}", dir.display());
                continue;
            }
        };
        let mut subdirs = Vec::new();
        for (i, de) in rd.flatten().enumerate() {
            if i % 4096 == 4095 && cancelled() {
                break 'dirs;
            }
            // (the kind of a name comes with the listing: no extra look, and a link is a link here, not what it points to)
            let Ok(t) = de.file_type() else { continue };
            if t.is_dir() {
                if subfolders && depth < 24 && !hidden(&de.file_name().to_string_lossy()) {
                    subdirs.push(de.path());
                }
            } else if t.is_file()
                && let Ok(m) = de.metadata()
            {
                facts.push(fact_of(de.path(), &m, classify));
            }
        }
        for d in subdirs {
            if !protected.is_app_file(&d) {
                stack.push((d, depth + 1));
            }
        }
    }
    facts
}

/// Facts for some names of one folder (what a folder watcher reported): one `stat` each, names
/// that are gone, folders, links and other non-files drop out. The cost does not depend on the
/// folder's size.
pub fn facts_for_names(dir: &Path, names: &[String], classify: fn(&str) -> FileKind) -> Vec<FileFact> {
    let mut out = Vec::new();
    for n in names {
        let p = dir.join(n);
        if let Ok(m) = std::fs::symlink_metadata(&p)
            && m.is_file()
        {
            out.push(fact_of(p, &m, classify));
        }
    }
    out
}

/// The same for full paths (the watcher of a folder with its subfolders).
pub fn facts_for_paths(paths: &[PathBuf], classify: fn(&str) -> FileKind) -> Vec<FileFact> {
    let mut out = Vec::new();
    for p in paths {
        let (Some(dir), Some(name)) = (p.parent(), p.file_name()) else { continue };
        out.extend(facts_for_names(dir, &[name.to_string_lossy().into_owned()], classify));
    }
    out
}

/// Can the folder be opened to list its files? `None`: yes. Otherwise the reason, from the system
/// (a folder that was renamed, a drive that is not mounted, no access): a run over such a folder
/// must not pass for "nothing matches".
pub fn folder_problem(root: &Path) -> Option<String> {
    std::fs::read_dir(root).err().map(|e| e.to_string())
}

/// Does something exist at `p` (a file, a folder, a broken link)?
pub fn exists(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rf_core::organize::{Action, Condition, Join, NameOp, PlanContext, Rule, plan};
    use std::cell::RefCell;
    use std::os::unix::fs::PermissionsExt;

    fn classify(ext: &str) -> FileKind {
        match ext {
            "jpg" | "png" => FileKind::Image,
            "txt" | "pdf" => FileKind::Document,
            _ => FileKind::Other,
        }
    }

    struct Dir(PathBuf);
    impl Dir {
        fn new(name: &str) -> Dir {
            Dir::under(&std::env::temp_dir(), name)
        }
        fn under(base: &Path, name: &str) -> Dir {
            let d = base.join(format!("rf-organize-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Dir(d)
        }
        fn p(&self, rel: &str) -> PathBuf {
            self.0.join(rel)
        }
        fn write(&self, rel: &str, body: &str) -> PathBuf {
            let p = self.p(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, body).unwrap();
            p
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            // (a test may have left a folder read-only: give it back first so the tree can go)
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A bin that is a folder inside the test's own folder: no real trash is touched.
    struct FakeBin {
        dir: PathBuf,
        sent: RefCell<Vec<PathBuf>>,
        fail: bool,
    }
    impl FakeBin {
        fn new(dir: &Dir) -> Self {
            FakeBin { dir: dir.p("$bin"), sent: RefCell::new(Vec::new()), fail: false }
        }
    }
    impl Recycler for FakeBin {
        fn can_recycle(&self, _: &Path) -> bool {
            true
        }
        fn recycle(&self, paths: &[PathBuf]) -> anyhow::Result<Vec<(PathBuf, PathBuf)>> {
            anyhow::ensure!(!self.fail, "no bin");
            std::fs::create_dir_all(&self.dir)?;
            let mut out = Vec::new();
            for (i, p) in paths.iter().enumerate() {
                let to = self.dir.join(format!("{i}-{}", p.file_name().unwrap().to_string_lossy()));
                std::fs::rename(p, &to)?;
                self.sent.borrow_mut().push(p.clone());
                out.push((p.clone(), to));
            }
            Ok(out)
        }
    }

    fn now() -> i64 {
        time_ms(Ok(std::time::SystemTime::now()))
    }

    /// Later than now by more than the settling time. A file's birth time cannot be set back on
    /// Linux, so the automatic runs that must find a file "old" are run a little in the future.
    fn later() -> i64 {
        now() + SETTLE_MS + 1_000
    }

    fn rule(dir: &Path, name: &str, conditions: Vec<Condition>, action: Action) -> Rule {
        Rule { id: 1, name: name.into(), folder: dir.to_path_buf(), conditions, action, ..Rule::default() }
    }

    fn ext(list: &[&str]) -> Condition {
        Condition::Extension { list: list.iter().map(|s| s.to_string()).collect() }
    }

    fn make_plan(rules: &[Rule], root: &Path, subfolders: bool) -> rf_core::organize::Plan {
        let protected = ProtectedPaths::default();
        let facts = scan(root, subfolders, classify, &protected, &|| false);
        let ex = |p: &Path| exists(p);
        let ctx = PlanContext::new(now(), classify, &ex, &protected);
        plan(rules, &facts, &ctx)
    }

    fn go(steps: &[Step], opts: &RunOptions, bin: &dyn Recycler) -> Report {
        run(steps, opts, bin, &|_, _, _| {}, &AtomicBool::new(false))
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    }

    /// A step that moves `p` into `root`'s "hedef" folder.
    fn step(root: &Path, p: &Path, subfolders: bool) -> Step {
        Step {
            source: p.to_path_buf(),
            dest: Dest::Move(root.join("hedef").join(p.file_name().unwrap())),
            rule_id: 1,
            rule_name: "r".into(),
            root: root.to_path_buf(),
            subfolders,
            size: 0,
            modified_ms: 0,
        }
    }

    fn mkfifo(p: &Path) {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "mkfifo");
    }

    #[test]
    fn files_move_and_the_destination_folders_are_made() {
        let d = Dir::new("move");
        d.write("a.jpg", "A");
        d.write("b.JPG", "B");
        d.write("c.txt", "C");
        let r = rule(&d.p(""), "resimler", vec![ext(&["jpg"])], Action::MoveToTemplate { template: format!("{}/Resimler/{{kind}}/{{ext}}", d.p("hedef").display()) });
        let p = make_plan(&[r], &d.0, false);
        assert_eq!(p.steps.len(), 2, "{p:?}");
        let rep = go(&p.steps, &RunOptions::manual(now()), &FakeBin::new(&d));
        assert!(rep.failed.is_empty() && rep.skipped.is_empty(), "{rep:?}");
        assert_eq!(rep.record.moves.len(), 2);
        assert_eq!(std::fs::read_to_string(d.p("hedef/Resimler/Images/jpg/a.jpg")).unwrap(), "A");
        assert_eq!(std::fs::read_to_string(d.p("hedef/Resimler/Images/JPG/b.JPG")).unwrap(), "B");
        assert_eq!(names(&d.0), ["c.txt", "hedef"]);
        // the folders it made, outermost first ("JPG" and "jpg" are two folders here, unlike on NTFS)
        let mut made: Vec<String> = rep.record.created_dirs.iter().map(|p| p.strip_prefix(&d.0).unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(made[..3], ["hedef", "hedef/Resimler", "hedef/Resimler/Images"]);
        made.sort();
        assert_eq!(made, ["hedef", "hedef/Resimler", "hedef/Resimler/Images", "hedef/Resimler/Images/JPG", "hedef/Resimler/Images/jpg"]);
    }

    #[test]
    fn a_taken_name_is_numbered_never_overwritten() {
        let d = Dir::new("clash");
        d.write("a.txt", "yeni");
        d.write("hedef/a.txt", "eski");
        d.write("hedef/a (2).txt", "eski2");
        let r = rule(&d.p(""), "r", vec![ext(&["txt"])], Action::MoveTo { folder: d.p("hedef") });
        let p = make_plan(&[r], &d.0, false);
        let rep = go(&p.steps, &RunOptions::manual(now()), &FakeBin::new(&d));
        assert_eq!(rep.record.moves, [(d.p("a.txt"), d.p("hedef/a (3).txt"))]);
        assert_eq!(std::fs::read_to_string(d.p("hedef/a.txt")).unwrap(), "eski");
        assert_eq!(std::fs::read_to_string(d.p("hedef/a (2).txt")).unwrap(), "eski2");
        assert_eq!(std::fs::read_to_string(d.p("hedef/a (3).txt")).unwrap(), "yeni");
    }

    #[test]
    fn a_name_taken_after_the_plan_is_numbered_when_the_step_runs() {
        let d = Dir::new("late-clash");
        d.write("a.txt", "yeni");
        let r = rule(&d.p(""), "r", vec![ext(&["txt"])], Action::MoveTo { folder: d.p("hedef") });
        let p = make_plan(&[r], &d.0, false);
        assert_eq!(p.steps[0].dest, Dest::Move(d.p("hedef/a.txt")));
        // somebody else puts a file there before "Uygula"
        d.write("hedef/a.txt", "baska");
        let rep = go(&p.steps, &RunOptions::manual(now()), &FakeBin::new(&d));
        assert_eq!(std::fs::read_to_string(d.p("hedef/a.txt")).unwrap(), "baska");
        assert_eq!(std::fs::read_to_string(d.p("hedef/a (2).txt")).unwrap(), "yeni");
        assert_eq!(rep.record.moves[0].1, d.p("hedef/a (2).txt"));
    }

    #[test]
    fn clashes_inside_one_plan_are_numbered() {
        let d = Dir::new("plan-clash");
        d.write("x/a.txt", "1");
        d.write("y/a.txt", "2");
        d.write("z/a.txt", "3");
        let out = Dir::new("plan-clash-out");
        let mut r = rule(&d.p(""), "r", vec![ext(&["txt"])], Action::MoveTo { folder: out.p("hedef") });
        r.subfolders = true;
        let p = make_plan(&[r], &d.0, true);
        let rep = go(&p.steps, &RunOptions::manual(now()), &FakeBin::new(&d));
        assert!(rep.failed.is_empty(), "{rep:?}");
        assert_eq!(names(&out.p("hedef")), ["a (2).txt", "a (3).txt", "a.txt"]);
    }

    #[test]
    fn what_must_not_be_touched_is_skipped_when_the_step_runs() {
        let d = Dir::new("skip");
        let hidden = d.write(".gizli.txt", "x");
        let part = d.write("film.mp4.crdownload", "x");
        let ok = d.write("iyi.txt", "x");
        let written = d.write("yaziliyor.txt", "x");
        let folder = d.p("klasor.txt");
        std::fs::create_dir_all(&folder).unwrap();
        let pipe = d.p("boru.txt");
        mkfifo(&pipe);
        let link = d.p("baglanti.txt");
        std::os::unix::fs::symlink(&ok, &link).unwrap();
        // a writer holds this one open, as a browser or a torrent client would
        let _writer = std::fs::OpenOptions::new().append(true).open(&written).unwrap();
        let outside = Dir::new("skip-outside");
        let stray = outside.write("disarida.txt", "x");
        let steps: Vec<Step> = [&hidden, &part, &link, &ok, &written, &folder, &pipe, &stray, &d.p("yok.txt")].iter().map(|p| step(&d.0, p, false)).collect();
        let rep = go(&steps, &RunOptions::manual(now()), &FakeBin::new(&d));
        let why: Vec<(String, Why)> = rep.skipped.iter().map(|s| (s.path.file_name().unwrap().to_string_lossy().into_owned(), s.why)).collect();
        assert_eq!(
            why,
            [
                (".gizli.txt".to_string(), Why::Hidden),
                ("film.mp4.crdownload".to_string(), Why::Partial),
                ("baglanti.txt".to_string(), Why::Link),
                ("yaziliyor.txt".to_string(), Why::InUse),
                ("klasor.txt".to_string(), Why::NotAFile),
                ("boru.txt".to_string(), Why::NotAFile),
                ("disarida.txt".to_string(), Why::OutsideRoot),
                ("yok.txt".to_string(), Why::Gone),
            ]
        );
        assert_eq!(rep.record.moves.len(), 1);
        assert!(!ok.exists() && d.p("hedef/iyi.txt").exists());
        assert!(hidden.exists() && part.exists() && written.exists() && stray.exists() && exists(&link) && exists(&pipe));
        assert!(rep.failed.is_empty());
    }

    #[test]
    fn a_file_only_read_by_another_program_is_not_in_use() {
        let d = Dir::new("reader");
        let a = d.write("a.txt", "x");
        let _reader = std::fs::File::open(&a).unwrap();
        let rep = go(&[step(&d.0, &a, false)], &RunOptions::manual(now()), &FakeBin::new(&d));
        assert_eq!(rep.record.moves.len(), 1, "{rep:?}");
    }

    #[test]
    fn an_automatic_run_waits_for_files_that_just_changed() {
        let d = Dir::new("young");
        let fresh = d.write("yeni.txt", "x");
        let r = rule(&d.p(""), "r", vec![ext(&["txt"])], Action::MoveTo { folder: d.p("hedef") });
        let p = make_plan(std::slice::from_ref(&r), &d.0, false);
        assert_eq!(p.steps.len(), 1);
        let rep = go(&p.steps, &RunOptions::automatic(now()), &FakeBin::new(&d));
        assert_eq!(rep.record.moves.len(), 0);
        assert_eq!(rep.skipped, [Skip { path: fresh.clone(), why: Why::TooYoung }]);
        assert_eq!(rep.retry_later(), [fresh.clone()]);
        // once ten seconds have passed, the automatic one takes it
        let rep = go(&p.steps, &RunOptions::automatic(later()), &FakeBin::new(&d));
        assert_eq!(rep.record.moves.len(), 1);
        assert!(!fresh.exists());
        // a run the user asked for does not wait
        let d2 = Dir::new("young2");
        d2.write("yeni.txt", "x");
        let p = make_plan(&[rule(&d2.p(""), "r", vec![ext(&["txt"])], Action::MoveTo { folder: d2.p("hedef") })], &d2.0, false);
        let rep = go(&p.steps, &RunOptions::manual(now()), &FakeBin::new(&d2));
        assert_eq!(rep.record.moves.len(), 1);
        // the modified time counts as well as the birth time: one ahead of the clock still waits
        let d3 = Dir::new("young3");
        let ahead = d3.write("ileri.txt", "x");
        let t = std::time::SystemTime::now() + Duration::from_secs(60);
        std::fs::OpenOptions::new().write(true).open(&ahead).unwrap().set_times(std::fs::FileTimes::new().set_modified(t)).unwrap();
        let p = make_plan(&[rule(&d3.p(""), "r", vec![ext(&["txt"])], Action::MoveTo { folder: d3.p("hedef") })], &d3.0, false);
        let rep = go(&p.steps, &RunOptions::automatic(later()), &FakeBin::new(&d3));
        assert_eq!(rep.skipped, [Skip { path: ahead, why: Why::TooYoung }]);
    }

    #[test]
    fn at_most_the_cap_per_run_the_rest_waits() {
        let d = Dir::new("cap");
        for i in 0..520 {
            d.write(&format!("f{i:03}.txt"), "x");
        }
        let r = rule(&d.p(""), "r", vec![ext(&["txt"])], Action::MoveTo { folder: d.p("hedef") });
        let p = make_plan(std::slice::from_ref(&r), &d.0, false);
        assert_eq!(p.steps.len(), 520);
        let rep = go(&p.steps, &RunOptions::automatic(later()), &FakeBin::new(&d));
        assert_eq!(rep.record.moves.len(), AUTO_CAP);
        assert_eq!(rep.deferred_by_cap, 20);
        assert_eq!(std::fs::read_dir(d.p("hedef")).unwrap().count(), 500);
        // the next run plans the 20 that are left
        let p = make_plan(&[r], &d.0, false);
        assert_eq!(p.steps.len(), 20);
        let rep = go(&p.steps, &RunOptions::automatic(later()), &FakeBin::new(&d));
        assert_eq!((rep.record.moves.len(), rep.deferred_by_cap), (20, 0));
        // a user's own run has no cap
        let d2 = Dir::new("cap2");
        for i in 0..520 {
            d2.write(&format!("f{i:03}.txt"), "x");
        }
        let r = rule(&d2.p(""), "r", vec![ext(&["txt"])], Action::MoveTo { folder: d2.p("hedef") });
        let p = make_plan(&[r], &d2.0, false);
        let rep = go(&p.steps, &RunOptions::manual(now()), &FakeBin::new(&d2));
        assert_eq!(rep.record.moves.len(), 520);
    }

    #[test]
    fn one_failure_does_not_stop_the_others() {
        let d = Dir::new("fail");
        d.write("a.txt", "1");
        d.write("b.txt", "2");
        d.write("c.txt", "3");
        // a FILE where b's destination folder would have to be
        let template = format!("{}/{{name}}", d.p("hedef").display());
        let r = rule(&d.p(""), "r", vec![ext(&["txt"])], Action::MoveToTemplate { template: template.clone() });
        d.write("hedef", "ben bir dosyayım");
        let p = make_plan(&[r], &d.0, false);
        assert_eq!(p.steps.len(), 3);
        let rep = go(&p.steps, &RunOptions::manual(now()), &FakeBin::new(&d));
        assert_eq!(rep.failed.len(), 3, "the folder cannot be made for any of them");
        assert!(rep.failed.iter().all(|f| !f.message.is_empty()));
        // now only one of them fails
        std::fs::remove_file(d.p("hedef")).unwrap();
        d.write("hedef/b", "ben de bir dosyayım");
        let r = rule(&d.p(""), "r", vec![ext(&["txt"])], Action::MoveToTemplate { template });
        let p = make_plan(&[r], &d.0, false);
        let rep = go(&p.steps, &RunOptions::manual(now()), &FakeBin::new(&d));
        assert_eq!(rep.failed.len(), 1);
        assert_eq!(rep.failed[0].path, d.p("b.txt"));
        assert_eq!(rep.record.moves.len(), 2);
        assert!(d.p("b.txt").exists() && !d.p("a.txt").exists() && !d.p("c.txt").exists());
    }

    #[test]
    fn recycling_goes_through_the_bin_only() {
        let d = Dir::new("bin");
        d.write("a.tmpx", "1");
        d.write("b.tmpx", "2");
        d.write("c.txt", "3");
        let r = rule(&d.p(""), "çöp", vec![ext(&["tmpx"])], Action::Recycle);
        let p = make_plan(&[r], &d.0, false);
        let bin = FakeBin::new(&d);
        let rep = go(&p.steps, &RunOptions::manual(now()), &bin);
        assert_eq!(rep.record.recycled.len(), 2);
        assert_eq!(bin.sent.borrow().len(), 2);
        assert!(!d.p("a.tmpx").exists() && !d.p("b.tmpx").exists() && d.p("c.txt").exists());
        // the bin says no: the files stay, the failures are listed, nothing is deleted
        let d2 = Dir::new("bin2");
        d2.write("a.tmpx", "1");
        let r = rule(&d2.p(""), "çöp", vec![ext(&["tmpx"])], Action::Recycle);
        let p = make_plan(&[r], &d2.0, false);
        let mut bin = FakeBin::new(&d2);
        bin.fail = true;
        let rep = go(&p.steps, &RunOptions::manual(now()), &bin);
        assert_eq!(rep.failed.len(), 1);
        assert!(d2.p("a.tmpx").exists());
        // a file system without a bin
        struct NoBin;
        impl Recycler for NoBin {
            fn can_recycle(&self, _: &Path) -> bool {
                false
            }
            fn recycle(&self, _: &[PathBuf]) -> anyhow::Result<Vec<(PathBuf, PathBuf)>> {
                panic!("must not be asked")
            }
        }
        let rep = go(&p.steps, &RunOptions::manual(now()), &NoBin);
        assert_eq!(rep.skipped, [Skip { path: d2.p("a.tmpx"), why: Why::NoRecycleBin }]);
        assert!(d2.p("a.tmpx").exists());
    }

    /// The trash sends what it can and reports the rest as an error at the end. The files that went
    /// are in the undo record all the same, and the run lists only the others as not sent.
    #[test]
    fn files_that_went_to_the_trash_are_kept_when_another_did_not() {
        let sent = [(PathBuf::from("/x/a.tmpx"), PathBuf::from("/t/files/a.tmpx"))];
        assert_eq!(went(Err(anyhow::anyhow!("1 item(s) could not be moved")), &sent).unwrap(), sent);
        assert!(went(Err(anyhow::anyhow!("no home folder")), &[]).is_err(), "nothing went: the error is the answer");
        assert_eq!(went(Ok(true), &sent).unwrap(), sent);
        // what the run makes of it
        struct HalfBin(PathBuf);
        impl Recycler for HalfBin {
            fn can_recycle(&self, _: &Path) -> bool {
                true
            }
            fn recycle(&self, _: &[PathBuf]) -> anyhow::Result<Vec<(PathBuf, PathBuf)>> {
                went(Err(anyhow::anyhow!("1 item(s) could not be moved")), &[(self.0.clone(), PathBuf::from("/t/files/a.tmpx"))])
            }
        }
        let d = Dir::new("half-bin");
        let a = d.write("a.tmpx", "1");
        let b = d.write("b.tmpx", "2");
        let r = rule(&d.p(""), "çöp", vec![ext(&["tmpx"])], Action::Recycle);
        let p = make_plan(&[r], &d.0, false);
        let rep = go(&p.steps, &RunOptions::manual(now()), &HalfBin(a.clone()));
        assert_eq!(rep.record.recycled, [(a, PathBuf::from("/t/files/a.tmpx"))]);
        assert_eq!(rep.failed.iter().map(|f| f.path.clone()).collect::<Vec<_>>(), [b]);
    }

    #[test]
    fn the_trash_takes_only_files_of_its_own_file_system() {
        let d = Dir::new("trash-fs");
        let a = d.write("a.txt", "x");
        // a trash that does not exist yet: the folder it would be made in tells
        assert!(on_the_trash_file_system(&d.p("data/Trash"), &a));
        assert!(!on_the_trash_file_system(&d.p("data/Trash"), &d.p("yok.txt")), "a file that is gone");
        // /proc is a file system of its own, never the trash's
        assert!(!on_the_trash_file_system(Path::new("/proc/self"), &a));
        let shm = Path::new("/dev/shm");
        if std::fs::metadata(shm).is_ok_and(|m| m.dev() != std::fs::metadata(&d.0).unwrap().dev()) {
            let other = Dir::under(shm, "trash-fs");
            assert!(!on_the_trash_file_system(&d.p("data/Trash"), &other.write("b.txt", "x")));
        }
    }

    #[test]
    fn this_file_cannot_delete_for_good() {
        // The runner's only way to remove a file is the Recycler. Nothing above the tests may
        // call a delete: look at the source.
        let src = include_str!("organize.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        for forbidden in ["remove_dir_all", "delete_permanent", "delete_tracked(paths, true", "permanent: true", "unlink"] {
            assert!(!code.contains(forbidden), "found {forbidden}");
        }
        // remove_dir only for the folders the run itself made, and only while empty
        assert_eq!(code.matches("remove_dir(").count(), 1);
        // remove_file: the source of a move to another file system once its copy is in place, and a
        // copy this module made itself (each in a function of its own)
        assert_eq!(code.matches("remove_file(").count(), 2);
        assert!(code.contains("fn remove_source(") && code.contains("fn remove_own_file("));
        assert!(code.contains("delete_tracked(paths, false"));
    }

    #[test]
    fn one_undo_puts_the_whole_run_back() {
        let d = Dir::new("undo");
        d.write("a.jpg", "A");
        d.write("b.jpg", "B");
        d.write("c.pdf", "C");
        d.write("d.tmpx", "D");
        let rules = [
            rule(&d.p(""), "resimler", vec![ext(&["jpg"])], Action::MoveToTemplate { template: format!("{}/Arşiv/{{ext}}", d.p("hedef").display()) }),
            Rule { id: 2, ..rule(&d.p(""), "pdf", vec![Condition::Name { op: NameOp::StartsWith, text: "c".into() }], Action::Rename { template: "yeni {name}.{ext}".into() }) },
            Rule { id: 3, ..rule(&d.p(""), "çöp", vec![ext(&["tmpx"])], Action::Recycle) },
        ];
        let before = names(&d.0);
        let p = make_plan(&rules, &d.0, false);
        let bin = FakeBin::new(&d);
        let rep = go(&p.steps, &RunOptions::manual(now()), &bin);
        assert_eq!((rep.record.moves.len(), rep.record.recycled.len()), (3, 1), "{rep:?}");
        assert!(rep.failed.is_empty());
        assert_eq!(std::fs::read_to_string(d.p("yeni c.pdf")).unwrap(), "C");
        // the moves go back and the folders the run made go away
        let u = undo_moves(&rep.record);
        assert_eq!((u.restored, u.failed.len()), (3, 0), "{u:?}");
        assert_eq!(std::fs::read_to_string(d.p("a.jpg")).unwrap(), "A");
        assert_eq!(std::fs::read_to_string(d.p("b.jpg")).unwrap(), "B");
        assert_eq!(std::fs::read_to_string(d.p("c.pdf")).unwrap(), "C");
        assert!(!d.p("hedef").exists(), "the folders the run made are removed");
        // (the bin part is the trash's to restore: here it is still in the fake bin)
        assert_eq!(rep.record.recycled.len(), 1);
        assert!(rep.record.recycled[0].1.exists());
        let mut now_names = names(&d.0);
        now_names.retain(|n| n != "$bin");
        let mut want = before.clone();
        want.retain(|n| n != "d.tmpx");
        assert_eq!(now_names, want);
        // and again (redo)
        let r = redo_moves(&rep.record);
        assert_eq!((r.restored, r.failed.len()), (3, 0), "{r:?}");
        assert!(d.p("hedef/Arşiv/jpg/a.jpg").exists() && d.p("yeni c.pdf").exists());
    }

    #[test]
    fn undo_leaves_what_it_cannot_put_back_and_says_so() {
        let d = Dir::new("undo-conflict");
        d.write("a.txt", "A");
        d.write("b.txt", "B");
        let r = rule(&d.p(""), "r", vec![ext(&["txt"])], Action::MoveTo { folder: d.p("hedef") });
        let p = make_plan(&[r], &d.0, false);
        let rep = go(&p.steps, &RunOptions::manual(now()), &FakeBin::new(&d));
        assert_eq!(rep.record.moves.len(), 2);
        // a new a.txt took the old place; b.txt was deleted by the user meanwhile
        d.write("a.txt", "YENİ");
        std::fs::remove_file(d.p("hedef/b.txt")).unwrap();
        let u = undo_moves(&rep.record);
        assert_eq!(u.restored, 0);
        assert_eq!(u.failed.len(), 2);
        assert_eq!(std::fs::read_to_string(d.p("a.txt")).unwrap(), "YENİ");
        assert!(d.p("hedef/a.txt").exists(), "kept, not lost");
        // the folder is not empty, so it stays
        assert!(d.p("hedef").exists());
    }

    #[test]
    fn scan_lists_files_below_when_asked_and_skips_hidden_folders() {
        let d = Dir::new("scan");
        d.write("a.txt", "1");
        d.write("alt/b.txt", "2");
        d.write("alt/derin/c.txt", "3");
        d.write(".gizli/d.txt", "4");
        d.write(".nokta.txt", "5");
        mkfifo(&d.p("boru.txt"));
        std::os::unix::fs::symlink(d.p("a.txt"), d.p("baglanti.txt")).unwrap();
        let protected = ProtectedPaths::default();
        let flat = scan(&d.0, false, classify, &protected, &|| false);
        let mut flat_names: Vec<(String, bool)> = flat.iter().map(|f| (f.name.clone(), f.hidden)).collect();
        flat_names.sort();
        // (a dot file is listed as hidden, so the plan counts it and leaves it; no pipe, no link)
        assert_eq!(flat_names, [(".nokta.txt".to_string(), true), ("a.txt".to_string(), false)]);
        let mut deep: Vec<String> = scan(&d.0, true, classify, &protected, &|| false).iter().filter(|f| !f.hidden).map(|f| f.name.clone()).collect();
        deep.sort();
        assert_eq!(deep, ["a.txt", "b.txt", "c.txt"]);
        // only the named files are looked at
        let some = facts_for_names(&d.0, &["a.txt".to_string(), "yok.txt".to_string(), "alt".to_string(), "boru.txt".to_string(), "baglanti.txt".to_string()], classify);
        assert_eq!(some.len(), 1);
        assert_eq!(some[0].name, "a.txt");
        assert_eq!(some[0].size, 1);
        assert_eq!(some[0].kind, FileKind::Document);
        assert!(some[0].modified_ms > 0);
        let by_path = facts_for_paths(&[d.p("alt/derin/c.txt")], classify);
        assert_eq!(by_path.len(), 1);
        // an app folder is not entered
        let mut protected = ProtectedPaths::default();
        protected.app_dirs.push(d.p("alt"));
        let mut deep: Vec<String> = scan(&d.0, true, classify, &protected, &|| false).iter().filter(|f| !f.hidden).map(|f| f.name.clone()).collect();
        deep.sort();
        assert_eq!(deep, ["a.txt"]);
    }

    #[test]
    fn the_kind_comes_from_the_extension_whatever_its_case() {
        let d = Dir::new("case");
        d.write("FOTO.JPG", "1");
        let facts = scan(&d.0, false, classify, &ProtectedPaths::default(), &|| false);
        assert_eq!(facts[0].kind, FileKind::Image);
    }

    /// The administrator may take a file out of a read-only folder all the same.
    fn root() -> bool {
        unsafe { libc::geteuid() == 0 }
    }

    #[test]
    fn a_failed_move_leaves_no_empty_folders_behind() {
        if root() {
            return;
        }
        let d = Dir::new("fail-dirs");
        let a = d.write("a.txt", "1");
        let out = Dir::new("fail-dirs-out");
        let r = rule(&d.p(""), "r", vec![ext(&["txt"])], Action::MoveToTemplate { template: format!("{}/yeni/{{ext}}", out.p("hedef").display()) });
        let p = make_plan(&[r], &d.0, false);
        // the file's folder is read-only: the file cannot be taken out of it
        std::fs::set_permissions(&d.0, std::fs::Permissions::from_mode(0o555)).unwrap();
        let rep = go(&p.steps, &RunOptions::manual(now()), &FakeBin::new(&d));
        std::fs::set_permissions(&d.0, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(rep.failed.len(), 1, "{rep:?}");
        assert!(a.exists());
        assert!(!out.p("hedef").exists(), "the folders made for the move that failed are gone again");
        assert!(rep.record.created_dirs.is_empty());
    }

    #[test]
    fn a_hidden_or_linked_folder_on_the_way_puts_a_file_out_of_bounds() {
        let d = Dir::new("ancestors");
        let inner = d.write(".gizli/derin/x.txt", "x");
        let plain = d.write("acik/y.txt", "y");
        // a link to a folder somewhere else
        let elsewhere = Dir::new("ancestors-elsewhere");
        let through = elsewhere.write("z.txt", "z");
        let link = d.p("kisayol");
        std::os::unix::fs::symlink(&elsewhere.0, &link).unwrap();
        let steps = vec![step(&d.0, &inner, true), step(&d.0, &plain, true), step(&d.0, &link.join("z.txt"), true)];
        let rep = go(&steps, &RunOptions::manual(now()), &FakeBin::new(&d));
        assert_eq!(rep.record.moves.len(), 1, "{rep:?}");
        assert!(rep.skipped.contains(&Skip { path: inner.clone(), why: Why::Hidden }));
        assert!(inner.exists());
        assert!(rep.skipped.contains(&Skip { path: link.join("z.txt"), why: Why::Link }));
        assert!(through.exists());
        // a scan does not go through the link either
        let seen: Vec<String> = scan(&d.0, true, classify, &ProtectedPaths::default(), &|| false).iter().map(|f| f.name.clone()).collect();
        assert!(!seen.contains(&"z.txt".to_string()), "{seen:?}");
        // and a watched folder that itself sits under a dot folder is fine: only the folders below it count
        let deep = Dir::new("ancestors-root");
        let a = deep.write(".config/izlenen/a.txt", "a");
        let rep = go(&[step(&deep.p(".config/izlenen"), &a, false)], &RunOptions::manual(now()), &FakeBin::new(&deep));
        assert_eq!(rep.record.moves.len(), 1, "{rep:?}");
    }

    #[test]
    fn a_destination_that_is_a_link_to_a_folder_is_used_as_the_folder() {
        let d = Dir::new("dest-link");
        d.write("a.txt", "A");
        let real = Dir::new("dest-link-real");
        let link = d.p("Resimler");
        std::os::unix::fs::symlink(&real.0, &link).unwrap();
        let r = rule(&d.p(""), "r", vec![ext(&["txt"])], Action::MoveTo { folder: link.clone() });
        let p = make_plan(&[r], &d.0, false);
        let rep = go(&p.steps, &RunOptions::manual(now()), &FakeBin::new(&d));
        assert!(rep.failed.is_empty(), "{rep:?}");
        assert_eq!(std::fs::read_to_string(real.p("a.txt")).unwrap(), "A");
        assert!(rep.record.created_dirs.is_empty(), "the folder was there: nothing to take away on undo");
        let u = undo_moves(&rep.record);
        assert_eq!(u.restored, 1);
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "the link stays");
    }

    #[test]
    fn a_file_that_is_not_the_planned_one_any_more_stays() {
        let d = Dir::new("changed");
        let a = d.write("a.txt", "kisa");
        let b = d.write("b.txt", "kisa");
        let r = rule(&d.p(""), "r", vec![ext(&["txt"])], Action::MoveTo { folder: d.p("hedef") });
        let p = make_plan(&[r], &d.0, false);
        assert_eq!(p.steps.len(), 2);
        assert!(p.steps.iter().all(|s| s.modified_ms > 0 && s.size == 4));
        // a preview stays open; meanwhile a is overwritten with something else
        std::fs::write(&a, "cok daha uzun bir icerik").unwrap();
        let rep = go(&p.steps, &RunOptions::manual(now()), &FakeBin::new(&d));
        assert_eq!(rep.skipped, [Skip { path: a.clone(), why: Why::Changed }]);
        assert_eq!(rep.record.moves.len(), 1);
        assert!(a.exists() && !b.exists());
        // the recycle batch is looked at again right before it is sent
        let d2 = Dir::new("changed-bin");
        let c = d2.write("c.tmpx", "1");
        let r = rule(&d2.p(""), "çöp", vec![ext(&["tmpx"])], Action::Recycle);
        let p = make_plan(&[r], &d2.0, false);
        std::fs::write(&c, "iki baytlik degil").unwrap();
        let bin = FakeBin::new(&d2);
        let rep = go(&p.steps, &RunOptions::manual(now()), &bin);
        assert_eq!(rep.skipped, [Skip { path: c.clone(), why: Why::Changed }]);
        assert!(bin.sent.borrow().is_empty() && c.exists());
    }

    #[test]
    fn the_bin_must_be_able_to_take_the_file_or_it_stays() {
        // a file the recycler says no to is skipped with its own reason and not handed to the trash
        struct Refuses;
        impl Recycler for Refuses {
            fn can_recycle(&self, _: &Path) -> bool {
                true
            }
            fn bin_takes(&self, _: &Path) -> bool {
                false
            }
            fn recycle(&self, _: &[PathBuf]) -> anyhow::Result<Vec<(PathBuf, PathBuf)>> {
                panic!("must not be asked")
            }
        }
        let d = Dir::new("bin-refuses");
        d.write("a.tmpx", "1");
        let r = rule(&d.p(""), "çöp", vec![ext(&["tmpx"])], Action::Recycle);
        let p = make_plan(&[r], &d.0, false);
        let rep = go(&p.steps, &RunOptions::manual(now()), &Refuses);
        assert_eq!(rep.skipped, [Skip { path: d.p("a.tmpx"), why: Why::BinRefuses }]);
        assert!(d.p("a.tmpx").exists());
        // the trash has no size limit of its own: a big file is not refused for its size
        assert!(bin_accepts(BinSettings { disabled: false, max_bytes: None, drive_bytes: 0 }, u64::MAX));
    }

    #[test]
    fn a_move_to_another_file_system_never_leaves_a_half_or_a_second_copy() {
        // (the copy is the same whatever the file systems: it is called directly here, on one)
        let d = Dir::new("xcopy");
        let a = d.write("a.txt", "icerik");
        let old = std::time::SystemTime::now() - Duration::from_secs(3600 * 24);
        std::fs::OpenOptions::new().write(true).open(&a).unwrap().set_times(std::fs::FileTimes::new().set_modified(old)).unwrap();
        let target = d.p("hedef/a.txt");
        std::fs::create_dir_all(d.p("hedef")).unwrap();
        copy_then_remove(&a, &target).unwrap();
        assert!(!a.exists());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "icerik");
        assert_eq!(std::fs::metadata(&target).unwrap().modified().unwrap(), old, "the copy keeps the file's time");
        assert_eq!(names(&d.p("hedef")), ["a.txt"], "no temporary file is left");
        // a name that is taken: nothing is overwritten, nothing is left over
        let b = d.write("b.txt", "yeni");
        d.write("hedef/b.txt", "eski");
        let e = copy_then_remove(&b, &d.p("hedef/b.txt")).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(d.p("hedef/b.txt")).unwrap(), "eski");
        assert!(b.exists());
        // the source cannot be removed (its folder is read-only): the copy is taken back, the file
        // stays where it was, and there is no duplicate
        if root() {
            return;
        }
        let src = Dir::new("xcopy-src");
        let c = src.write("c.txt", "uc");
        std::fs::set_permissions(&src.0, std::fs::Permissions::from_mode(0o555)).unwrap();
        let r = copy_then_remove(&c, &d.p("hedef/c.txt"));
        std::fs::set_permissions(&src.0, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(r.is_err());
        assert!(c.exists());
        assert_eq!(names(&d.p("hedef")), ["a.txt", "b.txt"]);
    }

    /// A real move across file systems, where the second one is there (/dev/shm is a file system of
    /// its own on most systems): the rename says EXDEV and the careful copy takes over.
    #[test]
    fn a_rule_moves_a_file_to_another_file_system_and_undo_brings_it_back() {
        let shm = Path::new("/dev/shm");
        let d = Dir::new("xdev");
        if !std::fs::metadata(shm).is_ok_and(|m| m.dev() != std::fs::metadata(&d.0).unwrap().dev()) {
            return;
        }
        let out = Dir::under(shm, "xdev");
        d.write("a.txt", "A");
        let r = rule(&d.p(""), "r", vec![ext(&["txt"])], Action::MoveTo { folder: out.p("hedef") });
        let p = make_plan(&[r], &d.0, false);
        let rep = go(&p.steps, &RunOptions::manual(now()), &FakeBin::new(&d));
        assert!(rep.failed.is_empty(), "{rep:?}");
        assert_eq!(std::fs::read_to_string(out.p("hedef/a.txt")).unwrap(), "A");
        assert!(!d.p("a.txt").exists());
        assert_eq!(undo_moves(&rep.record).restored, 1);
        assert_eq!(std::fs::read_to_string(d.p("a.txt")).unwrap(), "A");
        assert!(!out.p("hedef").exists());
    }

    #[test]
    fn a_folder_that_cannot_be_listed_says_why() {
        let d = Dir::new("problem");
        assert_eq!(folder_problem(&d.0), None);
        assert!(folder_problem(&d.p("yok")).is_some());
        // a file is not a folder either
        let f = d.write("a.txt", "x");
        assert!(folder_problem(&f).is_some());
    }

    #[test]
    fn something_is_there_even_when_it_is_a_broken_link() {
        let d = Dir::new("exists");
        let link = d.p("kirik");
        std::os::unix::fs::symlink(d.p("yok"), &link).unwrap();
        assert!(exists(&link));
        assert!(!exists(&d.p("yok")));
    }

    #[test]
    fn a_cancelled_run_stops_between_steps() {
        let d = Dir::new("cancel");
        for i in 0..5 {
            d.write(&format!("f{i}.txt"), "x");
        }
        let r = rule(&d.p(""), "r", vec![ext(&["txt"])], Action::MoveTo { folder: d.p("hedef") });
        let p = make_plan(&[r], &d.0, false);
        let cancel = AtomicBool::new(false);
        let n = std::cell::Cell::new(0);
        let rep = run(&p.steps, &RunOptions::manual(now()), &FakeBin::new(&d), &|_, _, _| {
            n.set(n.get() + 1);
            if n.get() == 3 {
                cancel.store(true, Ordering::Relaxed);
            }
        }, &cancel);
        assert!(rep.cancelled);
        // (asked to stop while the third step was announced: that one is still done, the next not)
        assert_eq!(rep.record.moves.len(), 3);
        // what was done can still be undone
        assert_eq!(undo_moves(&rep.record).restored, 3);
    }

    #[test]
    fn the_plan_and_the_runner_agree_on_rules_with_any() {
        let d = Dir::new("any");
        d.write("a.jpg", "1");
        d.write("rapor-final.docx", "2");
        d.write("c.bin", "3");
        let mut r = rule(&d.p(""), "r", vec![ext(&["jpg"]), Condition::Name { op: NameOp::StartsWith, text: "RAPOR".into() }], Action::MoveTo { folder: d.p("hedef") });
        r.join = Join::Any;
        let p = make_plan(&[r], &d.0, false);
        let rep = go(&p.steps, &RunOptions::manual(now()), &FakeBin::new(&d));
        assert_eq!(rep.record.moves.len(), 2);
        assert_eq!(names(&d.0), ["c.bin", "hedef"]);
    }
}
