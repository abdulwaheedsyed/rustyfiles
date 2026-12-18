//! A folder handed to the running rustyfiles by another launch (the taskbar, Win+E, a program's "show in folder") is read from the
//! moment its line arrives, while its window is still being made.
//!
//! WHY (measured 2026-12-11 on the 100 000-file folder of the speed test, rustyfiles running in the background): the line arrives
//! about 22 ms after the launch, the new window takes 24 ms to make (the same every time), and only then did its view start reading
//! the folder, which takes 40-44 ms more. Reading it at once lays the two side by side: the list is whole about 24 ms sooner, and
//! the last part of it lands less often a frame later (the spread of 91-128 ms in twenty opens).
//!
//! Only a plain folder on a local disk is read ahead: an archive, FTP, SFTP or a network path keeps the view's own way. What was read
//! is kept for [`KEEP`]; a view of the same folder that starts in that time takes it over ([`take`]), otherwise it is let go.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rf_core::Entry;

/// How long a reading waits for its view.
const KEEP: Duration = Duration::from_secs(3);

/// What the reading thread sends.
pub enum Piece {
    Batch(Vec<Entry>),
    Done(Result<usize, String>),
}

struct Ahead {
    path: PathBuf,
    started: Instant,
    rx: Receiver<Piece>,
    cancel: Arc<AtomicBool>,
}

static SLOT: Mutex<Option<Ahead>> = Mutex::new(None);

/// Whether `path` is read ahead: a folder on a local drive letter (on Linux, a path from the root), not inside an archive, not FTP/SFTP, not a network path.
fn eligible(path: &Path) -> bool {
    let s = path.as_os_str().to_string_lossy();
    let b = s.as_bytes();
    let drive_letter = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/');
    // On Linux a second launch hands its folder over too (a line over handover's socket), but as a path from the root: asking
    // for a drive letter read nothing ahead there. A mounted share counts as a mapped drive letter does on Windows, since the
    // view reads both the same way.
    let local = if cfg!(windows) { drive_letter } else { b.first() == Some(&b'/') };
    local && !rf_win::ftp::is_ftp(path) && !rf_win::sftp::is_sftp(path) && crate::archive_view::split(path).is_none()
}

/// Starts reading `path` for the window about to be made. A reading still waiting from before is stopped and let go.
pub fn start(path: &Path) {
    if !eligible(path) {
        return;
    }
    let (tx, rx) = channel::<Piece>();
    let cancel = Arc::new(AtomicBool::new(false));
    let stop = cancel.clone();
    let dir = path.to_path_buf();
    let spawned = std::thread::Builder::new().name("rf-list-ahead".into()).spawn(move || {
        let r = rf_win::list_dir(&dir, 512, &|| stop.load(Ordering::Relaxed), &mut |b| {
            let _ = tx.send(Piece::Batch(b));
        })
        .map_err(|e| e.to_string());
        let _ = tx.send(Piece::Done(r));
    });
    if spawned.is_err() {
        return;
    }
    let old = SLOT.lock().unwrap_or_else(|e| e.into_inner()).replace(Ahead { path: path.to_path_buf(), started: Instant::now(), rx, cancel });
    if let Some(old) = old {
        old.cancel.store(true, Ordering::Relaxed);
    }
}

/// The reading of `path` started by [`start`] less than [`KEEP`] ago, for the view that shows it; `None` otherwise (it is then read
/// the usual way). A reading of another folder, or an old one, is stopped and let go.
pub fn take(path: &Path) -> Option<(Receiver<Piece>, Arc<AtomicBool>)> {
    let ahead = SLOT.lock().unwrap_or_else(|e| e.into_inner()).take()?;
    // (navtree::norm folds letter case, as Windows does; on Linux `/x/Docs` and `/x/docs` are two folders, so the paths must match)
    let same = if cfg!(windows) { rf_core::navtree::norm(&ahead.path) == rf_core::navtree::norm(path) } else { ahead.path == path };
    if same && ahead.started.elapsed() < KEEP {
        return Some((ahead.rx, ahead.cancel));
    }
    ahead.cancel.store(true, Ordering::Relaxed);
    None
}

/// Passes a taken reading on as if it were the view's own `list_dir`: each batch to `on_batch`, and its result. `cancelled` is the
/// view's: when it says stop (another folder was opened), the reading is stopped too.
pub fn relay(rx: Receiver<Piece>, ahead_cancel: Arc<AtomicBool>, cancelled: &dyn Fn() -> bool, on_batch: &mut dyn FnMut(Vec<Entry>)) -> Result<usize, String> {
    loop {
        if cancelled() {
            ahead_cancel.store(true, Ordering::Relaxed);
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Piece::Batch(b)) => on_batch(b),
            Ok(Piece::Done(r)) => return r,
            Err(RecvTimeoutError::Timeout) => {}
            // the reading thread is gone without a word (it cannot panic short of a bug): the view says so as an error
            Err(RecvTimeoutError::Disconnected) => return Err("the folder could not be read".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_local_folders_are_read_ahead() {
        #[cfg(windows)]
        {
            assert!(eligible(Path::new(r"C:\Users")));
            assert!(eligible(Path::new("D:/data")));
        }
        #[cfg(not(windows))]
        {
            assert!(eligible(Path::new("/home/user/Downloads")));
            assert!(!eligible(Path::new("home/user")), "a relative path");
        }
        assert!(!eligible(Path::new(r"\\server\share\folder")));
        assert!(!eligible(Path::new("ftp://host/folder")));
        assert!(!eligible(Path::new("sftp://user@host/folder")));
        assert!(!eligible(Path::new("")));
    }

    #[test]
    fn a_reading_is_taken_once_for_its_own_folder_and_relayed_whole() {
        let dir = std::env::temp_dir().join(format!("rf-ahead-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..1200 {
            std::fs::write(dir.join(format!("f{i}.txt")), b"x").unwrap();
        }
        start(&dir);
        assert!(take(&dir.join("other")).is_none(), "another folder takes nothing, and the reading is let go");
        #[cfg(not(windows))]
        {
            start(&dir);
            let upper = std::path::PathBuf::from(dir.to_string_lossy().to_uppercase());
            assert!(take(&upper).is_none(), "on Linux the same name in other letters is another folder");
        }
        start(&dir);
        let (rx, cancel) = take(&dir).expect("its own folder takes it");
        assert!(take(&dir).is_none(), "taken once");
        let mut n = 0;
        let r = relay(rx, cancel, &|| false, &mut |b| n += b.len());
        assert_eq!(r, Ok(1200));
        assert_eq!(n, 1200);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
