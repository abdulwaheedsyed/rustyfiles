//! Which programs hold a file open, read from `/proc`: the same question Windows' Restart Manager
//! answers there (a Discord request, 2026-11-28: "see what's locking your files or folders").
//!
//! Linux lets a file be renamed or deleted while it is open, so nothing here blocks an operation:
//! the list is what the "in use" prompt names, and what it offers to close. A folder is asked
//! about through the files in it (the first [`MAX_FILES`] of them, a few levels deep), and through
//! the programs working in it ([`working_in`]). The folder organizer is the one that holds back:
//! it leaves a file some program is still writing alone ([`open_for_writing`]).
//!
//! Only this user's programs can be seen: another user's `/proc/<pid>/fd` is not readable without
//! administrator rights, and those processes are left out rather than guessed at.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// At most this many files of a folder are asked about.
pub const MAX_FILES: usize = 2000;
/// ... found no deeper than this under the folder.
const MAX_DEPTH: usize = 4;

/// A program that holds one of the files open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Locker {
    pub pid: u32,
    /// The program's name as the system tells it ("firefox", "soffice.bin").
    pub name: String,
}

/// The programs that hold `paths` (files, or folders through their files) open, and for folders also the programs working in them
/// ([`working_in`]). Blocking: off the UI thread.
pub fn who_holds(paths: &[PathBuf]) -> anyhow::Result<Vec<Locker>> {
    let dirs: Vec<PathBuf> = paths.iter().filter(|p| p.is_dir()).cloned().collect();
    let mut out = holding_files(paths);
    for l in working_in(&dirs) {
        if !out.iter().any(|o| o.pid == l.pid) {
            out.push(l);
        }
    }
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(out)
}

pub fn who_holds_within(paths: &[PathBuf], _limit: std::time::Duration) -> Vec<Locker> {
    who_holds(paths).unwrap_or_default()
}

fn holding_files(paths: &[PathBuf]) -> Vec<Locker> {
    // `/proc/<pid>/fd` links name the real path of the open file, so the files asked about are
    // compared by theirs: a path through a linked folder still matches.
    let wanted: HashSet<PathBuf> = files_of(paths).iter().map(|f| real(f)).collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for pid in pids() {
        if holds_any(pid, &wanted) {
            if let Some(name) = name_of(pid) {
                out.push(Locker { pid, name });
            }
        }
    }
    out
}

/// Whether the program has one of `wanted` open. Another user's folder of descriptors is not
/// readable and counts as holding nothing.
fn holds_any(pid: u32, wanted: &HashSet<PathBuf>) -> bool {
    let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else { return false };
    fds.flatten().any(|fd| std::fs::read_link(fd.path()).is_ok_and(|target| wanted.contains(&target)))
}

/// Which of `files` (real paths, see [`real`]) some program has open for writing. The organizer
/// leaves such a file alone, as rf-win does when a program holds one open for writing: a move to
/// another file system copies it, and the copy would miss what is written after. One pass over
/// `/proc` answers for all of them. Only the descriptors of a wanted file have their access mode
/// read (`fdinfo`'s octal `flags:`); a program that only reads the file does not count.
pub fn open_for_writing(files: &HashSet<PathBuf>) -> HashSet<PathBuf> {
    let mut out = HashSet::new();
    if files.is_empty() {
        return out;
    }
    for pid in pids() {
        let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else { continue };
        for fd in fds.flatten() {
            let Ok(target) = std::fs::read_link(fd.path()) else { continue };
            if files.contains(&target) && !out.contains(&target) && writes(pid, &fd.file_name().to_string_lossy()) {
                out.insert(target);
            }
        }
    }
    out
}

/// Whether descriptor `fd` of `pid` was opened for writing (`O_WRONLY` or `O_RDWR`).
fn writes(pid: u32, fd: &str) -> bool {
    let Ok(info) = std::fs::read_to_string(format!("/proc/{pid}/fdinfo/{fd}")) else { return false };
    let flags = info.lines().find_map(|l| l.strip_prefix("flags:")).and_then(|f| u32::from_str_radix(f.trim(), 8).ok());
    flags.is_some_and(|f| f & libc::O_ACCMODE as u32 != libc::O_RDONLY as u32)
}

/// The real path of a file, as [`open_for_writing`] compares it.
pub fn real_path(p: &Path) -> PathBuf {
    real(p)
}

/// The files to ask about: each file as it is, a folder's files (see the module).
fn files_of(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for p in paths {
        if p.is_dir() {
            walk(p, 0, &mut out);
        } else {
            out.push(p.clone());
        }
        if out.len() >= MAX_FILES {
            out.truncate(MAX_FILES);
            break;
        }
    }
    out
}

fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut sub = Vec::new();
    for e in rd.flatten() {
        if out.len() >= MAX_FILES {
            return;
        }
        let Ok(t) = e.file_type() else { continue };
        if t.is_dir() {
            // (not into links: a linked folder can lead anywhere, even back up)
            if !t.is_symlink() {
                sub.push(e.path());
            }
        } else {
            out.push(e.path());
        }
    }
    if depth < MAX_DEPTH {
        for d in sub {
            walk(&d, depth + 1, out);
        }
    }
}

/// The programs whose working folder is one of `dirs` or inside one (a terminal or an editor opened there): the folder is in use
/// even though no file in it is open. Read from each process's `/proc/<pid>/cwd`; the processes this user can't read (other
/// users', the system's) are left out.
pub fn working_in(dirs: &[PathBuf]) -> Vec<Locker> {
    let mut out = Vec::new();
    if dirs.is_empty() {
        return out;
    }
    let dirs: Vec<PathBuf> = dirs.iter().map(|d| real(d)).collect();
    for pid in pids() {
        if pid <= 1 {
            continue;
        }
        if let Some(cwd) = working_folder(pid) {
            if dirs.iter().any(|d| cwd.starts_with(d)) {
                if let Some(name) = name_of(pid) {
                    out.push(Locker { pid, name });
                }
            }
        }
    }
    out
}

/// A process's working folder, without the ` (deleted)` the kernel appends once the folder is gone:
/// a program still standing in a deleted folder under the one asked about holds it all the same.
fn working_folder(pid: u32) -> Option<PathBuf> {
    let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
    Some(without_deleted(cwd))
}

fn without_deleted(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(stripped) => PathBuf::from(stripped),
        None => path,
    }
}

/// The real path of `p`, or `p` itself when it cannot be resolved (gone already, no permission):
/// descriptor links are absolute, so an unresolved relative path simply matches nothing.
fn real(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// Every process id the kernel lists.
fn pids() -> Vec<u32> {
    let Ok(rd) = std::fs::read_dir("/proc") else { return Vec::new() };
    rd.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect()
}

/// The program's name: its executable's file name, or the kernel's short name for it when the
/// executable cannot be read. `None` when the process is already gone.
fn name_of(pid: u32) -> Option<String> {
    if let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe")) {
        if let Some(name) = without_deleted(exe).file_name() {
            return Some(name.to_string_lossy().into_owned());
        }
    }
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let name = comm.trim_end();
    (!name.is_empty()).then(|| name.to_string())
}

/// Validate a `u32` PID before passing it to `libc::kill`.
/// Rejects 0 (own process group), 1 (init), our own PID, and any value
/// above `i32::MAX` (which would wrap negative and signal a process group).
fn target_pid(pid: u32) -> Option<libc::pid_t> {
    if pid <= 1 || pid == std::process::id() {
        return None;
    }
    let raw = libc::pid_t::try_from(pid).ok()?;
    (raw > 1).then_some(raw)
}

/// Whether the app offers to close `l`: not this program, not init, not a process group in disguise.
pub fn can_close(l: &Locker) -> bool {
    target_pid(l.pid).is_some()
}

/// Asks the program to close: `SIGTERM`, which a program may still answer by asking to save.
/// Returns 1 when the signal was sent, 0 when the pid is not one we may signal.
pub fn ask_to_close(pid: u32) -> usize {
    let Some(raw) = target_pid(pid) else { return 0; };
    if unsafe { libc::kill(raw, libc::SIGTERM) } == 0 { 1 } else { 0 }
}

/// Ends the program at once (unsaved work in it is lost): only on the user's explicit "Force close".
pub fn end(pid: u32) -> anyhow::Result<()> {
    let Some(raw) = target_pid(pid) else {
        anyhow::bail!("refusing to terminate invalid or protected pid {pid}");
    };
    if unsafe { libc::kill(raw, libc::SIGKILL) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ESRCH) {
            return Err(err.into());
        }
    }
    Ok(())
}

/// Whether the process is still running.
pub fn running(pid: u32) -> bool {
    let Some(raw) = target_pid(pid) else { return false; };
    if unsafe { libc::kill(raw, 0) } == 0 {
        true
    } else {
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    /// A file this test holds open is reported with this process; once closed, nothing holds it.
    #[test]
    fn a_file_held_open_names_the_program_that_holds_it() {
        let dir = std::env::temp_dir().join(format!("rf-lockers-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("held.txt");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(b"x").unwrap();
        let held = super::who_holds(&[path.clone()]).unwrap();
        assert!(held.iter().any(|l| l.pid == std::process::id()), "{held:?}");
        drop(f);
        let free = super::who_holds(&[path.clone()]).unwrap();
        assert!(!free.iter().any(|l| l.pid == std::process::id()), "{free:?}");
        // a folder is asked about through its files
        let f2 = std::fs::File::open(&path).unwrap();
        let by_folder = super::who_holds(&[dir.clone()]).unwrap();
        assert!(by_folder.iter().any(|l| l.pid == std::process::id()), "{by_folder:?}");
        drop(f2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file open for writing is found; open only for reading, or closed again, it is not.
    #[test]
    fn a_file_open_for_writing_is_told_from_one_only_read() {
        let dir = std::env::temp_dir().join(format!("rf-lockers-writing-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("written.txt");
        std::fs::write(&path, b"x").unwrap();
        let wanted: std::collections::HashSet<_> = [super::real_path(&path)].into_iter().collect();
        assert!(super::open_for_writing(&wanted).is_empty(), "nobody has it open");
        let reader = std::fs::File::open(&path).unwrap();
        assert!(super::open_for_writing(&wanted).is_empty(), "a reader does not count");
        let writer = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        assert_eq!(super::open_for_writing(&wanted), wanted);
        drop(writer);
        drop(reader);
        assert!(super::open_for_writing(&wanted).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A program whose working folder is inside a folder holds the folder: it is named for the folder and for its parent, not
    /// for a folder beside it.
    #[test]
    fn a_program_working_in_a_folder_is_named_for_it() {
        let base = std::env::temp_dir().join(format!("rf-lockers-cwd-{}", std::process::id()));
        let inner = base.join("work").join("deeper");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::create_dir_all(base.join("worker")).unwrap();
        // (a program that waits in the folder)
        let mut child = std::process::Command::new("sleep").arg("20").current_dir(&inner).spawn().unwrap();
        let pid = child.id();
        let held = |d: &std::path::Path| super::working_in(&[d.to_path_buf()]).iter().any(|l| l.pid == pid);
        let seen = (0..100).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            held(&inner)
        });
        let (parent, beside) = (held(&base.join("work")), held(&base.join("worker")));
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&base);
        assert!(seen, "the child's own folder");
        assert!(parent, "the folder around it");
        assert!(!beside, "a folder whose name only starts the same");
    }
}
