//! QuickLook (QL-Win) as the Space previewer instead of DirectLook: Settings › DirectLook › "Space opens QuickLook" (asked on
//! Discord). QuickLook watches Explorer's windows only, so rustyfiles hands it the file itself.
//!
//! QuickLook listens on the pipe `\\.\pipe\QuickLook.App.Pipe.<the user's SID>` for one line per connection:
//! `Message|path|options`. `Toggle` opens a preview of the file, or closes the preview when it already shows that file; `Switch`
//! moves an open preview to another file and does nothing while none is open (so it can be sent whenever the selection moves).
//! When the pipe is not there, QuickLook is started (a chosen executable, an installed desktop copy, or the Microsoft Store package).
//!
//! Everything here blocks (pipe, process start): the callers run it on a worker thread.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// The Microsoft Store package of QuickLook (`family!app`).
const STORE_AUMID: &str = "21090PaddyXu.QuickLook_egxr34yet59cg!Main";
const TOGGLE: &str = "QuickLook.App.PipeMessages.Toggle";
const SWITCH: &str = "QuickLook.App.PipeMessages.Switch";
/// How long a just-started QuickLook gets to open its pipe.
const START_WAIT: Duration = Duration::from_secs(6);

fn pipe() -> Option<&'static str> {
    static PIPE: OnceLock<Option<String>> = OnceLock::new();
    PIPE.get_or_init(|| rf_win::dock::startuser::current_sid().map(|sid| format!(r"\\.\pipe\QuickLook.App.Pipe.{sid}"))).as_deref()
}

/// The line QuickLook reads: the message, the path, no options.
fn line(message: &str, path: &Path) -> String {
    format!("{message}|{}|\r\n", path.display())
}

/// One message on QuickLook's pipe; false when nobody listens. The server takes one connection at a time and reopens between them,
/// so a busy pipe is tried again for a moment.
fn send(message: &str, path: &Path) -> bool {
    let Some(pipe) = pipe() else { return false };
    let until = Instant::now() + Duration::from_millis(400);
    loop {
        match std::fs::OpenOptions::new().write(true).open(pipe) {
            Ok(mut f) => return f.write_all(line(message, path).as_bytes()).and_then(|_| f.flush()).is_ok(),
            // 231 = ERROR_PIPE_BUSY: between two connections
            Err(e) if e.raw_os_error() == Some(231) && Instant::now() < until => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => return false,
        }
    }
}

/// A desktop install's QuickLook.exe, if there is one: in the usual folders, else where its uninstall entry says it was put (issue
/// 1242: installed in `D:\Program\QuickLook`, it was said to be missing).
fn desktop_exe() -> Option<PathBuf> {
    let mut places = Vec::new();
    if let Some(d) = std::env::var_os("LOCALAPPDATA") {
        places.push(PathBuf::from(d).join(r"Programs\QuickLook\QuickLook.exe"));
    }
    for var in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(d) = std::env::var_os(var) {
            places.push(PathBuf::from(d).join(r"QuickLook\QuickLook.exe"));
        }
    }
    places.into_iter().find(|p| p.is_file()).or_else(|| rf_win::editors::registered_program("QuickLook", "QuickLook.exe"))
}

/// A chosen executable must be an absolute path to classic QuickLook, since the preview uses its pipe.
pub fn valid_override(exe: &Path) -> bool {
    exe.is_absolute()
        && exe.to_str().is_some_and(|text| !text.contains(['|', '\0', '\r', '\n']))
        && exe.file_name().is_some_and(|name| name.eq_ignore_ascii_case("QuickLook.exe"))
}

/// Starts QuickLook; false when it is not installed (or would not start). The Store package is started the way the Start menu
/// does it, through Explorer: started by the activation manager (`rf_win::activate`) it ran but never opened its pipe (tried
/// 2026-11-19 with 4.5.0; through Explorer the pipe was there within a second).
fn start(exe: &Path) -> bool {
    if !exe.as_os_str().is_empty() {
        let Some(dir) = exe.parent().filter(|_| valid_override(exe)) else { return false };
        // A portable copy can keep its plug-ins and other files next to the executable.
        return std::process::Command::new(exe).current_dir(dir).spawn().is_ok();
    }
    if let Some(exe) = desktop_exe() {
        return std::process::Command::new(exe).spawn().is_ok();
    }
    store_installed() && std::process::Command::new("explorer.exe").arg(format!(r"shell:AppsFolder\{STORE_AUMID}")).spawn().is_ok()
}

/// The Store package is installed for this user (its key in the package repository). Asking Explorer for a package that is not
/// there would show the user an error window.
#[cfg(windows)]
fn store_installed() -> bool {
    let family = STORE_AUMID.split('!').next().unwrap_or_default();
    let (name, publisher) = family.split_once('_').unwrap_or((family, ""));
    let Ok(packages) = windows_registry::CURRENT_USER.open(r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages")
    else {
        return false;
    };
    packages.keys().is_ok_and(|mut keys| keys.any(|k| k.starts_with(name) && k.ends_with(publisher)))
}

#[cfg(not(windows))]
fn store_installed() -> bool {
    false
}

/// Space: QuickLook opens `path`, or closes the preview of it. Starts QuickLook when it is not running; false when it could not be
/// reached at all (not installed).
fn toggle(path: &Path, exe: &Path) -> bool {
    if send(TOGGLE, path) {
        return true;
    }
    if !start(exe) {
        log::warn!("quicklook: not running and could not be started");
        return false;
    }
    let until = Instant::now() + START_WAIT;
    while Instant::now() < until {
        std::thread::sleep(Duration::from_millis(150));
        if send(TOGGLE, path) {
            return true;
        }
    }
    log::warn!("quicklook: started, but its pipe did not open");
    false
}

/// The selection moved: an open QuickLook preview follows it (nothing happens while it is closed or QuickLook is not running).
pub fn follow(path: &Path) {
    let _ = send(SWITCH, path);
}

static USED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static FOLLOWED: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// The real file QuickLook can open for `path`: an item inside an archive has no file of its own
/// on disk so it is extracted first and the copy is handed over (issue 2998). DirectLook already
/// did this through `archive_view::look_send`. Blocking: call it on a worker.
fn real_path(path: PathBuf) -> Option<PathBuf> {
    if path.exists() || crate::archive_view::split_inside(&path).is_none() {
        return Some(path);
    }
    crate::archive_view::real_copy(&path)
}

/// Whether following the selection to `path` is worth extracting it: passing over a big member
/// of an archive must not decode it on the way. The same limit DirectLook follows with.
fn follow_worth_extracting(path: &Path, size: u64) -> bool {
    crate::archive_view::split_inside(path).is_none() || size <= crate::archive_view::PREVIEW_EXTRACT_MAX
}

/// Space in the list with QuickLook chosen: on a worker, as everything here blocks.
pub fn space(path: PathBuf, exe: PathBuf) {
    *FOLLOWED.lock().unwrap_or_else(|e| e.into_inner()) = Some(path.clone());
    std::thread::spawn(move || {
        let Some(path) = real_path(path) else {
            log::warn!("quicklook: Space on an archive item that could not be extracted");
            return;
        };
        let ok = toggle(&path, &exe);
        log::info!("quicklook: Space on {} -> {}", path.display(), if ok { "sent" } else { "not reached" });
        if ok {
            USED.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    });
}

/// The focused item of the active list (each frame): once QuickLook has been used, a new item is sent to it with `Switch`.
/// An item inside an archive is extracted first so the preview can follow into an archive too.
pub fn selection_is(path: &Path, size: u64) {
    if !USED.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let mut last = FOLLOWED.lock().unwrap_or_else(|e| e.into_inner());
    if last.as_deref() == Some(path) {
        return;
    }
    *last = Some(path.to_path_buf());
    if !follow_worth_extracting(path, size) {
        return;
    }
    let path = path.to_path_buf();
    std::thread::spawn(move || {
        if let Some(real) = real_path(path) {
            follow(&real);
        }
    });
}

/// Whether QuickLook is installed (for the setting's description).
pub fn installed() -> bool {
    static FOUND: OnceLock<bool> = OnceLock::new();
    *FOUND.get_or_init(|| desktop_exe().is_some() || store_installed())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_is_message_path_and_empty_options() {
        assert_eq!(line(TOGGLE, Path::new(r"C:\A folder\photo.jpg")), "QuickLook.App.PipeMessages.Toggle|C:\\A folder\\photo.jpg|\r\n");
    }

    #[test]
    #[cfg_attr(not(windows), ignore = "QuickLook and its named pipe are Windows' own")]
    fn an_override_names_classic_quicklook_at_an_absolute_path() {
        assert!(valid_override(Path::new(r"C:\Portable Apps\QUICKLOOK.EXE")));
        for path in ["", "QuickLook.exe", r"C:QuickLook.exe", r"C:\Portable\QuickLook.Next.App.exe", r"C:\Portable|Other\QuickLook.exe"] {
            assert!(!valid_override(Path::new(path)), "{path:?}");
        }
    }

    /// Manual: `RF_QL_PATH=<file> cargo test -p rf-app --lib quicklook::tests::manual_toggle -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn manual_toggle() {
        let p = PathBuf::from(std::env::var("RF_QL_PATH").unwrap());
        println!("pipe {:?}", pipe());
        println!("send -> {}", send(TOGGLE, &p));
    }

    #[test]
    fn looking_for_the_store_package_does_not_fail() {
        // (installed on the developer's PC, maybe not on a build machine: only that the registry walk answers)
        let _ = store_installed();
    }

    #[test]
    fn an_archive_itself_goes_to_quicklook_as_it_is() {
        let dir = std::env::temp_dir().join(format!("rf-ql-2998-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let zip = dir.join("paket.zip");
        let mut eocd = b"PK\x05\x06".to_vec();
        eocd.resize(22, 0);
        std::fs::write(&zip, eocd).unwrap();
        assert_eq!(real_path(zip.clone()), Some(zip.clone()));
        // a member of an empty archive cannot be extracted so nothing is handed over
        assert_eq!(real_path(zip.join("a.txt")), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn following_skips_a_big_archive_member() {
        let dir = std::env::temp_dir().join(format!("rf-ql-follow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let zip = dir.join("paket.zip");
        std::fs::write(&zip, b"PK").unwrap();
        assert!(follow_worth_extracting(&zip.join("a.txt"), crate::archive_view::PREVIEW_EXTRACT_MAX));
        assert!(!follow_worth_extracting(&zip.join("a.txt"), crate::archive_view::PREVIEW_EXTRACT_MAX + 1));
        assert!(follow_worth_extracting(&dir.join("big.bin"), u64::MAX));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg_attr(not(windows), ignore = "QuickLook and its named pipe are Windows' own")]
    fn the_pipe_is_named_after_the_user() {
        let p = pipe().expect("the user's SID");
        assert!(p.starts_with(r"\\.\pipe\QuickLook.App.Pipe.S-1-5-"), "{p}");
    }
}
