//! What running a plan reports, the same on every system: why a step was left alone, what a run
//! did (the journal entry one undo puts back), and what the Recycle Bin is set to take. The runner
//! itself, which moves the files, is the platform's (`rf_win::organize`, `rf_linux::organize`);
//! these types were rf-win's and moved here unchanged so the Linux runner reports the same way.

use std::path::{Path, PathBuf};

/// A file that changed more recently than this is not touched by an automatic run.
pub const SETTLE_MS: i64 = 10_000;
/// The most steps an automatic run does; the rest wait for the next run.
pub const AUTO_CAP: usize = 500;

/// Why a step was not done (not an error: the file stays as it is).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    Gone,
    NotAFile,
    Hidden,
    Partial,
    OutsideRoot,
    Link,
    InUse,
    /// Changed in the last [`SETTLE_MS`] (automatic runs only): tried again later.
    TooYoung,
    NoRecycleBin,
    /// The drive's Recycle Bin is switched off or would not take a file this big: the shell
    /// would ask whether to delete it for good, which a rule never does.
    BinRefuses,
    /// Not the file that was planned any more (a different size or time since the plan).
    Changed,
}

impl Why {
    pub fn text(self) -> &'static str {
        match self {
            Why::Gone => T!("Dosya artık yok"),
            Why::NotAFile => T!("Dosya değil"),
            Why::Hidden => T!("Gizli ya da sistem dosyası"),
            Why::Partial => T!("Henüz yazılıyor (kısmi indirme)"),
            Why::OutsideRoot => T!("İzlenen klasörün dışında"),
            Why::Link => T!("Bağlantı (sembolik) dosya"),
            Why::InUse => T!("Başka bir uygulama kullanıyor"),
            Why::TooYoung => T!("Az önce değişti: biraz beklenecek"),
            Why::NoRecycleBin => T!("Bu sürücüde Geri Dönüşüm Kutusu yok"),
            Why::BinRefuses => T!("Geri Dönüşüm Kutusu kapalı ya da bu dosya için fazla büyük"),
            Why::Changed => T!("Planlandıktan sonra değişti"),
        }
    }

    /// Worth trying again after a while.
    pub fn retry_later(self) -> bool {
        matches!(self, Why::InUse | Why::TooYoung | Why::Changed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skip {
    pub path: PathBuf,
    pub why: Why,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub path: PathBuf,
    pub message: String,
}

/// Everything one run did: the journal entry of the undo.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Record {
    /// Tells this run from others in the undo stack.
    pub token: u64,
    /// (from, to) of every file moved or renamed, in order.
    pub moves: Vec<(PathBuf, PathBuf)>,
    /// (original path, path inside the Recycle Bin) of every file sent there.
    pub recycled: Vec<(PathBuf, PathBuf)>,
    /// Folders the run had to create, outermost first.
    pub created_dirs: Vec<PathBuf>,
}

impl Record {
    pub fn count(&self) -> usize {
        self.moves.len() + self.recycled.len()
    }
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub record: Record,
    pub failed: Vec<Failure>,
    pub skipped: Vec<Skip>,
    /// Steps left for the next run because of the cap.
    pub deferred_by_cap: usize,
    pub cancelled: bool,
}

impl Report {
    /// Files to look at again later (in use, changed a moment ago).
    pub fn retry_later(&self) -> Vec<PathBuf> {
        self.skipped.iter().filter(|s| s.why.retry_later()).map(|s| s.path.clone()).collect()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RunOptions {
    /// A run started by the folder watcher (not by the user's click): files that changed a
    /// moment ago wait.
    pub automatic: bool,
    /// At most this many steps; the rest are counted in [`Report::deferred_by_cap`].
    pub cap: usize,
    /// Now, Unix milliseconds (passed in so tests can say).
    pub now_ms: i64,
}

impl RunOptions {
    pub fn manual(now_ms: i64) -> Self {
        Self { automatic: false, cap: usize::MAX, now_ms }
    }
    pub fn automatic(now_ms: i64) -> Self {
        Self { automatic: true, cap: AUTO_CAP, now_ms }
    }
}

/// Sends files to the Recycle Bin, and only there.
pub trait Recycler {
    /// Can this file go to a Recycle Bin? (Removable and network drives have none on Windows: the
    /// shell would delete for good there. Linux uses only the home trash, so a file on another file
    /// system has none either. Such files are left alone.)
    fn can_recycle(&self, path: &Path) -> bool;
    /// Will the drive's bin take this very file? (It can be switched off for the drive, or the
    /// file can be bigger than the bin: the shell would then ask whether to delete for good.)
    fn bin_takes(&self, _path: &Path) -> bool {
        true
    }
    /// Recycles the files; returns (original, path in the bin) for each that went.
    fn recycle(&self, paths: &[PathBuf]) -> anyhow::Result<Vec<(PathBuf, PathBuf)>>;
}

/// What a drive's Recycle Bin is set to take.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BinSettings {
    /// "Don't move files to the Recycle Bin. Remove files immediately when deleted."
    pub disabled: bool,
    /// The bin's maximum size in bytes, when the drive has a custom one.
    pub max_bytes: Option<u64>,
    /// The size of the drive (0 = unknown).
    pub drive_bytes: u64,
}

/// Would the bin take a file of this size? When the drive has no custom maximum the shell's
/// default is about a tenth of the drive; a bigger file is not recycled either, to be safe.
pub fn bin_accepts(s: BinSettings, size: u64) -> bool {
    if s.disabled {
        return false;
    }
    match (s.max_bytes, s.drive_bytes) {
        (Some(max), _) => size <= max,
        (None, 0) => true,
        (None, drive) => size <= drive / 10,
    }
}

#[derive(Debug, Clone, Default)]
pub struct UndoReport {
    pub restored: usize,
    pub failed: Vec<Failure>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_files_in_use_or_just_changed_are_tried_again() {
        let skip = |n: &str, why| Skip { path: PathBuf::from(n), why };
        let rep = Report { skipped: vec![skip("a", Why::InUse), skip("b", Why::Hidden), skip("c", Why::TooYoung), skip("d", Why::Changed), skip("e", Why::NoRecycleBin)], ..Report::default() };
        assert_eq!(rep.retry_later(), [PathBuf::from("a"), PathBuf::from("c"), PathBuf::from("d")]);
    }

    #[test]
    fn the_bin_takes_what_its_settings_allow() {
        let on = BinSettings { disabled: false, max_bytes: Some(100 << 20), drive_bytes: 1 << 40 };
        assert!(bin_accepts(on, 100 << 20));
        assert!(!bin_accepts(on, (100 << 20) + 1), "bigger than the bin");
        assert!(!bin_accepts(BinSettings { disabled: true, ..on }, 1), "the bin is off");
        let dflt = BinSettings { disabled: false, max_bytes: None, drive_bytes: 1000 };
        assert!(bin_accepts(dflt, 100) && !bin_accepts(dflt, 101), "no custom size: a tenth of the drive");
        assert!(bin_accepts(BinSettings::default(), u64::MAX), "nothing is known: the drive check decides alone");
    }

    #[test]
    fn every_reason_has_a_text() {
        for why in [Why::Gone, Why::NotAFile, Why::Hidden, Why::Partial, Why::OutsideRoot, Why::Link, Why::InUse, Why::TooYoung, Why::NoRecycleBin, Why::BinRefuses, Why::Changed] {
            assert!(!why.text().is_empty(), "{why:?}");
        }
    }
}
