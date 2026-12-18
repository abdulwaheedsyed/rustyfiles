//! Linux platform layer for rustyfiles.
//!
//! This crate is compiled as an empty stub on non-Linux targets so that
//! `cargo test --workspace` on Windows and macOS pays zero cost and pulls no
//! Unix-only dependencies.

#![cfg(target_os = "linux")]

mod ops;
pub mod collate;
pub mod convert_documents;
mod devices;
mod inotify;
pub mod lockers;
pub mod gvfs;
// SFTP (issue 1379) and the translator of the shared crates' texts (issue 1225): the Windows build's own code, which is plain
// Rust. The stubs that stood here left SFTP out and showed those texts in Turkish.
#[path = "../../rf-win/src/sftp.rs"]
pub mod sftp;
#[path = "../../rf-win/src/tr.rs"]
pub mod tr;
pub mod openwith;
pub mod platform;
pub mod recent;
pub mod search;
mod stubs;
mod thumbnails;

pub use platform::*;
pub use stubs::*;

pub use platform::drives::{Drive, DriveKind, list_drives};
pub use platform::known::{KnownFolder, known_folders};
pub use platform::listing::{ListError, list_dir, stat_entry};

/// Whether `program` is in a folder of $PATH (the desktop's helpers, such as notify-send, are optional).
pub(crate) fn on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(program).is_file()))
}

pub fn has_subfolder(dir: &std::path::Path) -> Option<bool> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            return Some(true);
        }
    }
    Some(false)
}

pub fn explorer_age_ms() -> Option<u64> {
    None
}

/// Milliseconds since process start (used by `RUSTYFILES_TRACE_START`).
pub fn process_age_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// Writes a script for a test to start, with its execute bits. `cp` writes it, not this process: while
/// this process has a file open for writing, every program another test thread starts gets a copy of
/// that handle and keeps it from its fork to its exec, and the kernel refuses to start a file that is
/// open for writing anywhere ("Text file busy"). Nothing of `cp`'s is open once it has ended.
#[cfg(test)]
pub(crate) fn write_program(path: &std::path::Path, body: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    let draft = path.with_extension("draft");
    std::fs::write(&draft, body).unwrap();
    let copied = std::process::Command::new("cp").arg(&draft).arg(path).status().unwrap();
    std::fs::remove_file(&draft).unwrap();
    assert!(copied.success(), "cp to {}", path.display());
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lockers_reject_invalid_and_protected_pids() {
        let forbidden = [
            0u32,
            1,
            std::process::id(),
            (i32::MAX as u32).saturating_add(1),
            u32::MAX,
        ];
        for pid in forbidden {
            let locker = lockers::Locker { pid, name: "test".into() };
            assert!(!lockers::can_close(&locker), "can_close should reject pid {pid}");
            assert_eq!(lockers::ask_to_close(pid), 0, "ask_to_close should reject pid {pid}");
            assert!(lockers::end(pid).is_err(), "end should reject pid {pid}");
            assert!(!lockers::running(pid), "running should reject pid {pid}");
        }
    }

    #[test]
    fn rename_no_replace_is_atomic_and_preserves_existing() {
        let base = std::env::temp_dir().join(format!("rf-linux-rename-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let src = base.join("src.txt");
        let dst = base.join("dst.txt");
        let fresh = base.join("fresh.txt");
        let broken_link = base.join("broken_link");

        std::fs::write(&src, b"source").unwrap();
        std::fs::write(&dst, b"existing").unwrap();

        // Must fail with AlreadyExists and keep both files untouched.
        let err = fileops::rename_no_replace(&src, &dst).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&src).unwrap(), b"source");
        assert_eq!(std::fs::read(&dst).unwrap(), b"existing");

        // Must also fail on a dangling symlink (unlike Path::exists()).
        std::os::unix::fs::symlink(base.join("nonexistent-target"), &broken_link).unwrap();
        let err = fileops::rename_no_replace(&src, &broken_link).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(src.exists());

        // Must succeed when destination does not exist.
        fileops::rename_no_replace(&src, &fresh).unwrap();
        assert!(!src.exists());
        assert_eq!(std::fs::read(&fresh).unwrap(), b"source");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn default_fm_off_removes_only_our_name() {
        let ours = "[Default Applications]\ninode/directory=com.rustyfiles.linux.desktop\ntext/plain=nvim.desktop\n";
        assert_eq!(default_fm::without_us(ours), "[Default Applications]\ntext/plain=nvim.desktop\n");
        let shared = "[Default Applications]\ninode/directory=com.rustyfiles.linux.desktop;thunar.desktop;\n";
        assert_eq!(default_fm::without_us(shared), "[Default Applications]\ninode/directory=thunar.desktop;\n");
        let other = "[Default Applications]\ninode/directory=thunar.desktop\n";
        assert_eq!(default_fm::without_us(other), other);
        let entry = default_fm::entry_text("/usr/bin/rustyfiles");
        assert!(entry.contains("MimeType=inode/directory;") && entry.contains("Exec=\"/usr/bin/rustyfiles\" %U"));
    }
}
