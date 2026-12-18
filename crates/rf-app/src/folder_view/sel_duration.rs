//! Combined media duration of the currently selected video/audio files, shown in the status bar.
//!
//! Reuses `prop_cols`'s process-wide `PropCache` and `Backoff` so reads warm the Duration property
//! column/sort for free and cached selections resolve synchronously without spawning any background
//! work. Uncached reads are debounced, bounded per selection, cancelled on any selection or folder
//! change, and never touch cloud placeholders or network shares.
//!
//! Uncached local files run in two phases:
//! 1. A minimal header-only pass (`rf_core::media_duration::duration_100ns`) for ISO BMFF (MP4/MOV)
//!    and Matroska/WebM (MKV/WebM) that avoids queueing hundreds of sequential COM calls on
//!    `rf-shell-sta`.
//! 2. A bounded Windows `SystemSource` fallback via `rf_win::propcols::read_batch` for every other
//!    format (MP3, WAV, FLAC, OGG, AVI, WMV, TS, …) and any file Phase 1 skips.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize};

use parking_lot::Mutex;
use rf_core::propcols::{PropCache, PropCell, PropValue};
use rf_win::propcols as wp;

use super::*;

const DURATION_PROP: &str = "System.Media.Duration";
const READ_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);
const DEBOUNCE_MS: u64 = 30;
const PROGRESS_PING_MS: u64 = 200;
/// Live status bar update cadence during Phase 1 header scanning (smooth counter on HDD, zero cost on fast SSD batches).
const LIVE_PING_MS: u64 = 120;
/// Cap on uncached files probed by the pure-Rust header reader in Phase 1
/// (runs in ~20-100ms for hundreds of files on SSD without touching `rf-shell-sta`; cached files have no cap).
const MAX_FAST_PROBE: usize = 2000;
/// Cap on files that miss Phase 1 and fall back to Windows `SystemSource` on `rf-shell-sta`.
const MAX_SHELL_FALLBACK: usize = 500;
/// Maximum parallel worker threads used during Phase 1 header reading on non-spinning drives (SSD/NVMe).
const MAX_FAST_WORKERS: usize = 8;

/// Per-drive-letter cache of `rf_win::drives::seek_penalty` so `DeviceIoControl` runs at most once per drive.
static SPINNING_DRIVES: OnceLock<Mutex<HashMap<u8, bool>>> = OnceLock::new();

fn is_spinning_drive(path: &Path) -> bool {
    let Some(s) = path.to_str() else { return false };
    let b = s.as_bytes();
    if b.len() < 2 || b[1] != b':' || !b[0].is_ascii_alphabetic() {
        return false;
    }
    let letter = b[0].to_ascii_uppercase();
    let map = SPINNING_DRIVES.get_or_init(Default::default);
    if let Some(&spinning) = map.lock().get(&letter) {
        return spinning;
    }
    let spinning = rf_win::drives::seek_penalty(path) == Some(true);
    map.lock().insert(letter, spinning);
    spinning
}

/// Pure Phase 1 worker count: spinning HDDs use 1 sequential thread (avoiding disk-head thrashing
/// and thumbnail starvation, matching `rf_win::nameindex`), while SSDs/NVMe fan out up to `MAX_FAST_WORKERS`.
fn fast_worker_count(eligible_len: usize, spinning: bool, available_cores: usize) -> usize {
    if eligible_len <= 2 || spinning {
        1
    } else {
        eligible_len.min(MAX_FAST_WORKERS).min(available_cores).max(1)
    }
}

/// Combined media duration of the currently selected video/audio files, shown in the status bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectionDuration {
    /// Sum of known durations in Windows 100-ns ticks (avoids per-file rounding drift across many clips).
    pub total_100ns: u64,
    /// Number of selected media files that contributed a positive duration so far.
    pub counted: usize,
    /// Total eligible local media files in the selection.
    pub total_media: usize,
    /// True while uncached files are still being read in the background.
    pub loading: bool,
}

/// Standard video and audio containers whose duration Windows property handlers report.
/// Deliberately excludes NLE project files (`prproj`, `aep`, `drp`), MIDI (`mid`), images, and documents.
pub(super) fn is_media_ext(ext: &str) -> bool {
    const EXTS: &[&str] = &[
        // Video containers
        "mp4", "m4v", "mkv", "mov", "avi", "wmv", "webm", "mts", "m2ts", "ts", "mpg", "mpeg", "3gp", "3g2", "flv", "asf", "vob", "ogv", "mxf",
        // Audio containers
        "mp3", "flac", "m4a", "aac", "ogg", "oga", "opus", "wav", "wma", "aiff", "aif", "ape", "alac", "mka", "wv",
    ];
    EXTS.iter().any(|e| ext.eq_ignore_ascii_case(e))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SelectionKey {
    generation: u64,
    entries_gen: u64,
    count: usize,
    xor_hash: u64,
    sum_hash: u64,
    marquee: bool,
}

fn mix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn selection_key(generation: u64, entries_gen: u64, selected: &HashSet<u32>, marquee: bool) -> SelectionKey {
    let mut xor_hash = 0u64;
    let mut sum_hash = 0u64;
    for &i in selected {
        let h = mix64(u64::from(i));
        xor_hash ^= h;
        sum_hash = sum_hash.wrapping_add(h);
    }
    SelectionKey { generation, entries_gen, count: selected.len(), xor_hash, sum_hash, marquee }
}

#[derive(Default)]
pub(super) struct SelDurationState {
    key: Option<SelectionKey>,
    result: Option<SelectionDuration>,
    job_gen: u64,
    cancel: Option<Arc<AtomicBool>>,
    _task: Option<Task<()>>,
}

impl Drop for SelDurationState {
    fn drop(&mut self) {
        if let Some(c) = self.cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
    }
}

struct MediaCandidate {
    path: PathBuf,
    size: u64,
    modified_ms: i64,
}

fn ticks_of(cell: &PropCell) -> Option<u64> {
    match &cell.value {
        PropValue::Int(v) if *v > 0 => Some(*v as u64),
        _ => None,
    }
}

/// Formats 100-ns ticks as `"HH:MM:SS"` matching Windows `System.Media.Duration` display text,
/// so warming the shared `PropCache` also serves the Details view Duration column consistently.
fn hms_text(ticks: u64) -> Arc<str> {
    let secs = rf_core::format::duration_secs_from_100ns(ticks).unwrap_or(0);
    Arc::from(format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60))
}

fn has_fast_header_ext(path: &Path) -> bool {
    const FAST_EXTS: &[&str] = &["mp4", "m4v", "mov", "m4a", "3gp", "3g2", "mkv", "webm", "mka"];
    path.extension().and_then(|e| e.to_str()).is_some_and(|ext| FAST_EXTS.iter().any(|e| ext.eq_ignore_ascii_case(e)))
}

fn read_fast_local_100ns(path: &Path) -> Option<u64> {
    if !has_fast_header_ext(path) {
        return None;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let md = std::fs::symlink_metadata(path).ok()?;
        wp::precheck(md.file_attributes()).ok()?;
    }
    rf_core::media_duration::duration_100ns(path)
}

/// Phase 1: reads container headers (1 sequential thread on spinning HDD, parallel on SSD/NVMe) without
/// locking `PropCache` during I/O, emitting live throttled progress updates as clips complete.
/// Returns a vector aligned with `eligible` where positive entries are 100-ns ticks and `0` means miss.
#[allow(clippy::too_many_arguments)]
fn run_fast_phase(
    todo: &[MediaCandidate],
    eligible: &[usize],
    base_total: u64,
    base_counted: usize,
    spinning: bool,
    fast_read: &(dyn Fn(&Path) -> Option<u64> + Sync),
    cancel: &AtomicBool,
    on_progress: &(dyn Fn(u64, usize) + Sync),
) -> Vec<u64> {
    if eligible.is_empty() || cancel.load(Ordering::Relaxed) {
        return Vec::new();
    }

    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let n_workers = fast_worker_count(eligible.len(), spinning, cores);
    let start = Instant::now();
    let live_total = AtomicU64::new(base_total);
    let live_counted = AtomicUsize::new(base_counted);
    let last_ping_ms = AtomicU64::new(0);

    let record_hit = |ticks: u64| {
        let cur_total = live_total.fetch_add(ticks, Ordering::Relaxed).saturating_add(ticks);
        let cur_counted = live_counted.fetch_add(1, Ordering::Relaxed) + 1;
        let elapsed = start.elapsed().as_millis() as u64;
        let prev = last_ping_ms.load(Ordering::Relaxed);
        let first_large = eligible.len() >= 10 && prev == 0 && cur_counted == base_counted + 1;
        if first_large || elapsed.saturating_sub(prev) >= LIVE_PING_MS {
            let mark = elapsed.max(1);
            if last_ping_ms.compare_exchange(prev, mark, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
                on_progress(cur_total, cur_counted);
            }
        }
    };

    if n_workers <= 1 {
        let mut out = vec![0u64; eligible.len()];
        for (slot, &idx) in out.iter_mut().zip(eligible) {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            if let Some(ticks) = fast_read(&todo[idx].path)
                && ticks > 0
            {
                *slot = ticks;
                record_hit(ticks);
            }
        }
        return out;
    }

    let next = AtomicUsize::new(0);
    let next_ref = &next;
    let record_hit_ref = &record_hit;
    let mut buckets: Vec<Vec<(usize, u64)>> = (0..n_workers).map(|_| Vec::with_capacity(eligible.len() / n_workers + 1)).collect();
    let bucket_slots = buckets.as_mut_slice();
    std::thread::scope(|s| {
        for bucket in bucket_slots {
            s.spawn(move || {
                while !cancel.load(Ordering::Relaxed) {
                    let k = next_ref.fetch_add(1, Ordering::Relaxed);
                    let Some(&idx) = eligible.get(k) else { break };
                    if let Some(ticks) = fast_read(&todo[idx].path)
                        && ticks > 0
                    {
                        bucket.push((k, ticks));
                        record_hit_ref(ticks);
                    }
                }
            });
        }
    });

    let mut out = vec![0u64; eligible.len()];
    for bucket in buckets {
        for (k, ticks) in bucket {
            out[k] = ticks;
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn gather_durations(
    todo: &[MediaCandidate],
    base_total: u64,
    base_counted: usize,
    check_network: bool,
    spinning: bool,
    fast_read: &(dyn Fn(&Path) -> Option<u64> + Sync),
    src: &dyn wp::PropSource,
    cache: &Mutex<PropCache>,
    cancel: &AtomicBool,
    on_timeout: &dyn Fn(PathBuf, u64, i64),
    on_progress: &(dyn Fn(u64, usize) + Sync),
) -> (u64, usize, wp::BatchEnd) {
    let mut eligible: Vec<usize> = Vec::with_capacity(todo.len());
    if check_network {
        let mut net_cache: HashMap<PathBuf, bool> = HashMap::new();
        for (idx, c) in todo.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return (base_total, base_counted, wp::BatchEnd::Cancelled);
            }
            let parent = c.path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(c.path.as_path());
            let is_net = if let Some(&net) = net_cache.get(parent) {
                net
            } else {
                let net = rf_win::localized::is_network(parent);
                net_cache.insert(parent.to_path_buf(), net);
                net
            };
            if !is_net {
                eligible.push(idx);
            }
        }
    } else {
        eligible.extend(0..todo.len());
    }

    let mut total_100ns = base_total;
    let mut counted = base_counted;
    let prop_name: Arc<str> = Arc::from(DURATION_PROP);

    // Phase 1: Fast header pass (1 sequential thread on HDD, parallel on SSD/NVMe; zero Windows Shell / COM calls).
    let phase1 = run_fast_phase(todo, &eligible, base_total, base_counted, spinning, fast_read, cancel, on_progress);
    let mut phase1_hits: Vec<(usize, u64)> = Vec::new();
    let mut fallback: Vec<usize> = Vec::new();
    for (idx, ticks) in eligible.into_iter().zip(phase1) {
        if ticks > 0 {
            total_100ns = total_100ns.saturating_add(ticks);
            counted += 1;
            phase1_hits.push((idx, ticks));
        } else {
            fallback.push(idx);
        }
    }
    if !phase1_hits.is_empty() {
        let mut guard = cache.lock();
        for (idx, ticks) in phase1_hits {
            let c = &todo[idx];
            let cell = PropCell {
                text: hms_text(ticks),
                value: PropValue::Int(ticks.min(i64::MAX as u64) as i64),
            };
            guard.put(c.path.clone(), c.size, c.modified_ms, vec![(prop_name.clone(), cell)]);
        }
    }

    if cancel.load(Ordering::Relaxed) {
        return (total_100ns, counted, wp::BatchEnd::Cancelled);
    }

    if fallback.is_empty() || fallback.len() > MAX_SHELL_FALLBACK {
        return (total_100ns, counted, wp::BatchEnd::Finished);
    }

    if total_100ns > 0 {
        on_progress(total_100ns, counted);
    }

    // Phase 2: Windows Shell fallback via rf-shell-sta for files Phase 1 could not parse.
    let fallback_jobs: Vec<(usize, PathBuf)> = fallback.into_iter().map(|idx| (idx, todo[idx].path.clone())).collect();
    let names = [prop_name.clone()];
    let mut last_ping = Instant::now();

    let end = wp::read_batch(src, fallback_jobs, &names, cancel, |idx, res| {
        let c = &todo[idx];
        match res {
            Ok(cells) => {
                let cell = cells.into_iter().next().unwrap_or_else(PropCell::empty);
                if let Some(ticks) = ticks_of(&cell) {
                    total_100ns = total_100ns.saturating_add(ticks);
                    counted += 1;
                }
                cache.lock().put(c.path.clone(), c.size, c.modified_ms, vec![(prop_name.clone(), cell)]);
            }
            Err(wp::ReadFail::Timeout) => {
                on_timeout(c.path.clone(), c.size, c.modified_ms);
            }
            Err(_) => {
                cache.lock().put(c.path.clone(), c.size, c.modified_ms, vec![(prop_name.clone(), PropCell::empty())]);
            }
        }
        if total_100ns > 0 && last_ping.elapsed() >= std::time::Duration::from_millis(PROGRESS_PING_MS) {
            last_ping = Instant::now();
            on_progress(total_100ns, counted);
        }
    });

    (total_100ns, counted, end)
}

impl FolderView {
    pub(super) fn sel_duration_reset(&mut self) {
        if let Some(c) = self.sel_dur.cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        self.sel_dur._task = None;
        self.sel_dur.key = None;
        self.sel_dur.result = None;
        self.sel_dur.job_gen = self.sel_dur.job_gen.wrapping_add(1);
    }

    pub(crate) fn selection_duration(&self) -> Option<SelectionDuration> {
        self.sel_dur.result.filter(|d| d.total_100ns > 0)
    }

    pub(crate) fn sync_selection_duration(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if !enabled || self.loading || self.selected.is_empty() {
            if self.sel_dur.key.is_some()
                || self.sel_dur.result.is_some()
                || self.sel_dur.cancel.is_some()
                || self.sel_dur._task.is_some()
            {
                self.sel_duration_reset();
            }
            return;
        }

        let key = selection_key(self.generation, self.entries_gen, &self.selected, self.marquee.is_some());
        if self.sel_dur.key == Some(key) {
            return;
        }

        let check_network = match self.location() {
            Location::Path(_) => self.props_local().then_some(false),
            Location::Search { root, .. } if !root.as_os_str().is_empty() => Some(true),
            Location::Tag(_) | Location::Library { .. } => Some(true),
            _ => None,
        };
        let Some(check_network) = check_network else {
            self.sel_duration_reset();
            self.sel_dur.key = Some(key);
            return;
        };

        let mut candidates: Vec<MediaCandidate> = Vec::new();
        for &ei in &self.selected {
            let Some(e) = self.entries.get(ei as usize) else { continue };
            if e.is_dir() || e.is_cloud_placeholder() || !is_media_ext(&e.ext) {
                continue;
            }
            let Some(path) = self.path_of(ei) else { continue };
            if check_network && (crate::archive_view::is_browsable_path_by_name(&path) || rf_win::ftp::is_remote(&path)) {
                continue;
            }
            candidates.push(MediaCandidate { path, size: e.size, modified_ms: e.modified_ms });
        }

        if candidates.is_empty() {
            self.sel_duration_reset();
            self.sel_dur.key = Some(key);
            return;
        }

        let total_media = candidates.len();
        let mut cached_total = 0u64;
        let mut cached_counted = 0usize;
        let mut uncached: Vec<usize> = Vec::new();
        for (ci, chunk) in candidates.chunks(2048).enumerate() {
            let guard = prop_cols::shared_cache().lock();
            for (k, c) in chunk.iter().enumerate() {
                match guard.get(&c.path, c.size, c.modified_ms, DURATION_PROP) {
                    Some(cell) => {
                        if let Some(t) = ticks_of(cell) {
                            cached_total = cached_total.saturating_add(t);
                            cached_counted += 1;
                        }
                    }
                    None => uncached.push(ci * 2048 + k),
                }
            }
        }

        let mut todo: Vec<MediaCandidate> = Vec::new();
        if !uncached.is_empty() {
            let now = Instant::now();
            let mut slots: Vec<Option<MediaCandidate>> = candidates.into_iter().map(Some).collect();
            todo.reserve(uncached.len().min(MAX_FAST_PROBE + 1));
            for idx in uncached {
                if let Some(c) = slots[idx].take()
                    && !prop_cols::backoff_is_waiting(&c.path, c.size, c.modified_ms, now)
                {
                    todo.push(c);
                    if todo.len() > MAX_FAST_PROBE {
                        break;
                    }
                }
            }
        }

        if let Some(c) = self.sel_dur.cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        self.sel_dur._task = None;
        self.sel_dur.job_gen = self.sel_dur.job_gen.wrapping_add(1);
        let my_gen = self.sel_dur.job_gen;
        self.sel_dur.key = Some(key);

        if todo.is_empty() || self.marquee.is_some() || todo.len() > MAX_FAST_PROBE {
            self.sel_dur.result = (cached_total > 0).then_some(SelectionDuration {
                total_100ns: cached_total,
                counted: cached_counted,
                total_media,
                loading: false,
            });
            return;
        }

        self.sel_dur.result = (cached_total > 0).then_some(SelectionDuration {
            total_100ns: cached_total,
            counted: cached_counted,
            total_media,
            loading: true,
        });

        let cancel = Arc::new(AtomicBool::new(false));
        self.sel_dur.cancel = Some(cancel.clone());
        self.sel_dur._task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(DEBOUNCE_MS)).await;
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let (tx, mut rx) = mpsc::unbounded::<(u64, usize, bool)>();
            let worker_cancel = cancel.clone();
            let worker = cx.background_executor().spawn(async move {
                let src = wp::SystemSource::new(READ_LIMIT);
                let spinning = todo.first().is_some_and(|c| is_spinning_drive(&c.path));
                let on_timeout = |path: PathBuf, size: u64, modified_ms: i64| {
                    prop_cols::backoff_note(path, size, modified_ms, Instant::now());
                };
                let on_progress = |total: u64, counted: usize| {
                    let _ = tx.unbounded_send((total, counted, true));
                };
                let (total, counted, end) = gather_durations(
                    &todo,
                    cached_total,
                    cached_counted,
                    check_network,
                    spinning,
                    &read_fast_local_100ns,
                    &src,
                    prop_cols::shared_cache(),
                    &worker_cancel,
                    &on_timeout,
                    &on_progress,
                );
                prop_cols::bump_cache_version();
                if end != wp::BatchEnd::Cancelled {
                    let _ = tx.unbounded_send((total, counted, false));
                }
            });

            while let Some(mut latest) = rx.next().await {
                while let Ok(next) = rx.try_recv() {
                    latest = next;
                }
                let (total, counted, loading) = latest;
                if this
                    .update(cx, |v, cx| {
                        if v.sel_dur.job_gen != my_gen {
                            return;
                        }
                        v.sel_dur.result = (total > 0).then_some(SelectionDuration {
                            total_100ns: total,
                            counted,
                            total_media,
                            loading,
                        });
                        if !loading {
                            v.sel_dur.cancel = None;
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    cancel.store(true, Ordering::Relaxed);
                    break;
                }
            }
            drop(worker);
        }));
    }
}

#[cfg(test)]
// (off Windows the tests that read through `read_batch` are left out, and what only they use is unused)
#[cfg_attr(not(windows), allow(unused_imports, dead_code))]
mod tests {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use parking_lot::Mutex;
    use rf_core::propcols::{PropCache, PropCell, PropValue};
    // (the tests that read through `read_batch` are Windows only: off Windows it is a stand-in that reads nothing)
    #[cfg(windows)]
    use rf_win::propcols::{BatchEnd, FakeSource, ReadFail};

    // (not `use super::*`: that brings gpui's `test` attribute macro into scope and #[test] then loops)
    use super::{
        DURATION_PROP, MAX_FAST_WORKERS, MAX_SHELL_FALLBACK, MediaCandidate, fast_worker_count, gather_durations, hms_text, is_media_ext,
        read_fast_local_100ns, selection_key, ticks_of,
    };

    fn candidates(base: &Path, count: usize) -> Vec<MediaCandidate> {
        (0..count)
            .map(|i| MediaCandidate { path: base.join(format!("clip{i}.mp4")), size: 1024 + i as u64, modified_ms: 5_000 + i as i64 })
            .collect()
    }

    fn clip_index(path: &Path) -> usize {
        path.file_stem().unwrap().to_string_lossy().strip_prefix("clip").unwrap().parse().unwrap()
    }

    /// Builds a minimal valid MP4 (`ftyp` + `moov/mvhd` v0) lasting `ms` milliseconds.
    fn make_mp4(ms: u32) -> Vec<u8> {
        let mut ftyp = Vec::with_capacity(16);
        ftyp.extend_from_slice(&16u32.to_be_bytes());
        ftyp.extend_from_slice(b"ftypisom\0\0\0\0");

        let mut mvhd = vec![0u8; 28];
        mvhd[0..4].copy_from_slice(&28u32.to_be_bytes());
        mvhd[4..8].copy_from_slice(b"mvhd");
        mvhd[20..24].copy_from_slice(&1_000u32.to_be_bytes()); // timescale = 1000
        mvhd[24..28].copy_from_slice(&ms.to_be_bytes());

        let mut out = ftyp;
        out.extend_from_slice(&((8 + mvhd.len()) as u32).to_be_bytes());
        out.extend_from_slice(b"moov");
        out.extend_from_slice(&mvhd);
        out
    }

    struct TempCleanup(Vec<PathBuf>);

    impl Drop for TempCleanup {
        fn drop(&mut self) {
            for p in &self.0 {
                let _ = std::fs::remove_file(p);
            }
        }
    }

    #[test]
    fn is_media_ext_matches_video_and_audio_and_skips_projects_and_docs() {
        for ext in [
            "mp4", "MP4", "m4v", "mkv", "MkV", "mov", "avi", "wmv", "webm", "mts", "m2ts", "m2TS", "ts", "mpg", "mpeg", "3gp", "3g2", "flv", "asf", "vob",
            "ogv", "mxf", "mp3", "MP3", "flac", "FLAC", "m4a", "aac", "ogg", "oga", "opus", "wav", "wma", "aiff", "aif", "ape", "alac", "mka", "wv",
        ] {
            assert!(is_media_ext(ext), "expected {ext:?} to be recognized as media");
        }
        for ext in ["", "prproj", "aep", "drp", "mid", "midi", "jpg", "jpeg", "png", "gif", "pdf", "docx", "txt", "zip", "rs", "exe"] {
            assert!(!is_media_ext(ext), "expected {ext:?} to be excluded");
        }
    }

    #[test]
    fn selection_key_is_order_independent_and_tracks_marquee() {
        let mut a = HashSet::new();
        for i in [3u32, 17, 42, 999, 0, 12345] {
            a.insert(i);
        }
        let mut b = HashSet::new();
        for i in [12345u32, 0, 999, 42, 17, 3] {
            b.insert(i);
        }
        assert_eq!(selection_key(1, 2, &a, false), selection_key(1, 2, &b, false));
        assert_ne!(selection_key(1, 2, &a, false), selection_key(1, 2, &a, true));
        assert_ne!(selection_key(1, 2, &a, false), selection_key(2, 2, &a, false));
        assert_ne!(selection_key(1, 2, &a, false), selection_key(1, 3, &a, false));

        b.insert(77);
        assert_ne!(selection_key(1, 2, &a, false), selection_key(1, 2, &b, false));
    }

    #[test]
    #[cfg(windows)]
    fn gather_durations_sums_50_clips_without_truncation_and_warms_cache() {
        let cache = Mutex::new(PropCache::with_cap(100));
        let todo = candidates(Path::new("C:/rf-sel-dur-test-a"), 50);
        // 1.6s per clip in Windows 100-ns ticks -> 50 * 1.6s = exact 80.0s (no per-file rounding drift)
        let src = FakeSource::new(|_, _| Ok(vec![PropCell::new("00:00:01", PropValue::Int(16_000_000))]));
        let cancel = AtomicBool::new(false);

        let (total, counted, end) = gather_durations(&todo, 0, 0, false, false, &|_| None, &src, &cache, &cancel, &|_, _, _| {}, &|_, _| {});
        assert_eq!(end, BatchEnd::Finished);
        assert_eq!(total, 800_000_000);
        assert_eq!(counted, 50);
        assert_eq!(src.calls.load(Ordering::SeqCst), 50);

        // Second pass finds every clip warm in the shared PropCache with exact ticks.
        let guard = cache.lock();
        let mut cached_total = 0u64;
        let mut cached_counted = 0usize;
        for c in &todo {
            let cell = guard.get(&c.path, c.size, c.modified_ms, DURATION_PROP).expect("clip should be cached");
            let ticks = ticks_of(cell).expect("cached duration ticks should be positive");
            cached_total += ticks;
            cached_counted += 1;
        }
        assert_eq!(cached_total, 800_000_000);
        assert_eq!(cached_counted, 50);
    }

    #[test]
    #[cfg(windows)]
    fn gather_durations_handles_timeout_backoff_errors_and_cancellation() {
        // Part 1: timeout invokes on_timeout without caching empty; unavailable & empty cache empty; valid clips sum.
        let cache = Mutex::new(PropCache::with_cap(100));
        let todo = candidates(Path::new("C:/rf-sel-dur-test-b"), 5);
        let src = FakeSource::new(|p, _| match clip_index(p) {
            0 => Ok(vec![PropCell::new("00:00:05", PropValue::Int(50_000_000))]),
            1 => Err(ReadFail::Timeout),
            2 => Err(ReadFail::Unavailable),
            3 => Ok(vec![PropCell::empty()]),
            4 => Ok(vec![PropCell::new("00:00:10", PropValue::Int(100_000_000))]),
            _ => unreachable!(),
        });
        let cancel = AtomicBool::new(false);
        let timeouts: Mutex<Vec<(PathBuf, u64, i64)>> = Mutex::new(Vec::new());
        let on_timeout = |path: PathBuf, size: u64, modified_ms: i64| {
            timeouts.lock().push((path, size, modified_ms));
        };

        let (total, counted, end) = gather_durations(&todo, 0, 0, false, false, &|_| None, &src, &cache, &cancel, &on_timeout, &|_, _| {});
        assert_eq!(end, BatchEnd::Finished);
        assert_eq!(total, 150_000_000);
        assert_eq!(counted, 2);
        assert_eq!(timeouts.lock().as_slice(), &[(todo[1].path.clone(), todo[1].size, todo[1].modified_ms)]);

        {
            let guard = cache.lock();
            assert_eq!(guard.get(&todo[0].path, todo[0].size, todo[0].modified_ms, DURATION_PROP).and_then(ticks_of), Some(50_000_000));
            assert!(
                guard.get(&todo[1].path, todo[1].size, todo[1].modified_ms, DURATION_PROP).is_none(),
                "timeout must not cache an empty cell"
            );
            assert!(
                guard
                    .get(&todo[2].path, todo[2].size, todo[2].modified_ms, DURATION_PROP)
                    .is_some_and(|c| c.value.is_empty()),
                "unavailable should be cached as empty"
            );
            assert!(
                guard
                    .get(&todo[3].path, todo[3].size, todo[3].modified_ms, DURATION_PROP)
                    .is_some_and(|c| c.value.is_empty()),
                "empty duration should be cached"
            );
            assert_eq!(guard.get(&todo[4].path, todo[4].size, todo[4].modified_ms, DURATION_PROP).and_then(ticks_of), Some(100_000_000));
        }

        // Part 2: cancellation stops probing between files and preserves base totals + completed clips.
        let cache2 = Mutex::new(PropCache::with_cap(100));
        let todo2 = candidates(Path::new("C:/rf-sel-dur-test-c"), 20);
        let cancel2 = Arc::new(AtomicBool::new(false));
        let cancel_flag = cancel2.clone();
        let src2 = FakeSource::new(move |p, _| {
            if clip_index(p) == 3 {
                cancel_flag.store(true, Ordering::Relaxed);
            }
            Ok(vec![PropCell::new("00:00:02", PropValue::Int(20_000_000))])
        });
        let (total2, counted2, end2) =
            gather_durations(&todo2, 10_000_000, 1, false, false, &|_| None, &src2, &cache2, &cancel2, &|_, _, _| {}, &|_, _| {});
        assert_eq!(end2, BatchEnd::Cancelled);
        assert_eq!(src2.calls.load(Ordering::SeqCst), 4);
        assert_eq!(total2, 10_000_000 + 4 * 20_000_000);
        assert_eq!(counted2, 5);

        // Part 3: check_network skips UNC paths without invoking PropSource.
        let net_todo = vec![MediaCandidate { path: PathBuf::from(r"\\server\share\clip0.mp4"), size: 100, modified_ms: 1 }];
        let net_src = FakeSource::new(|_, _| Ok(vec![PropCell::new("00:00:01", PropValue::Int(10_000_000))]));
        let (net_total, net_counted, net_end) =
            gather_durations(&net_todo, 0, 0, true, false, &|_| None, &net_src, &cache2, &AtomicBool::new(false), &|_, _, _| {}, &|_, _| {});
        assert_eq!(net_end, BatchEnd::Finished);
        assert_eq!(net_src.calls.load(Ordering::SeqCst), 0);
        assert_eq!(net_total, 0);
        assert_eq!(net_counted, 0);
    }

    #[test]
    #[cfg(windows)]
    fn gather_durations_fast_path_reads_real_file_without_touching_shell_fallback() {
        let mp4 = make_mp4(1_600); // exact 1.6s = 16_000_000 100-ns ticks (rounds to 00:00:02 per file)
        let pid = std::process::id();
        let dir = std::env::temp_dir();
        let mut paths = Vec::new();
        let mut todo = Vec::new();
        for i in 0..3 {
            let path = dir.join(format!("rf-sel-dur-fast-{pid}-{i}.mp4"));
            std::fs::write(&path, &mp4).expect("write temp mp4");
            todo.push(MediaCandidate { path: path.clone(), size: mp4.len() as u64, modified_ms: 10_000 + i as i64 });
            paths.push(path);
        }
        let _cleanup = TempCleanup(paths);

        let cache = Mutex::new(PropCache::with_cap(32));
        let src = FakeSource::new(|_, _| panic!("shell fallback must not be called when Phase 1 resolves all files"));
        let cancel = AtomicBool::new(false);

        let (total, counted, end) =
            gather_durations(&todo, 0, 0, false, false, &read_fast_local_100ns, &src, &cache, &cancel, &|_, _, _| {}, &|_, _| {});
        assert_eq!(end, BatchEnd::Finished);
        assert_eq!(total, 48_000_000);
        assert_eq!(counted, 3);
        assert_eq!(src.calls.load(Ordering::SeqCst), 0);

        let guard = cache.lock();
        for c in &todo {
            let cell = guard.get(&c.path, c.size, c.modified_ms, DURATION_PROP).expect("fast hit should warm PropCache");
            assert_eq!(cell.value, PropValue::Int(16_000_000));
            assert_eq!(&*cell.text, "00:00:02");
        }
        assert_eq!(&*hms_text(3_765 * 10_000_000), "01:02:45");
    }

    #[test]
    #[cfg(windows)]
    fn gather_durations_mixed_phase1_and_fallback_reports_progress_and_caps_shell() {
        // Part 1: Phase 1 hits warm cache and emit immediate progress before Phase 2 resolves misses.
        let cache = Mutex::new(PropCache::with_cap(100));
        let todo = candidates(Path::new("C:/rf-sel-dur-test-mix"), 6);
        let fast: fn(&Path) -> Option<u64> = |p| (clip_index(p) % 2 == 0).then_some(10_000_000);
        let src = FakeSource::new(|_, _| Ok(vec![PropCell::new("00:00:02", PropValue::Int(20_000_000))]));
        let cancel = AtomicBool::new(false);
        let progress_pings: Mutex<Vec<(u64, usize)>> = Mutex::new(Vec::new());

        let (total, counted, end) = gather_durations(
            &todo,
            0,
            0,
            false,
            false,
            &fast,
            &src,
            &cache,
            &cancel,
            &|_, _, _| {},
            &|t, c| progress_pings.lock().push((t, c)),
        );
        assert_eq!(end, BatchEnd::Finished);
        assert_eq!(total, 3 * 10_000_000 + 3 * 20_000_000);
        assert_eq!(counted, 6);
        assert_eq!(src.calls.load(Ordering::SeqCst), 3);
        assert_eq!(progress_pings.lock().first().copied(), Some((30_000_000, 3)));

        // Part 2: When misses exceed MAX_SHELL_FALLBACK, Phase 2 is skipped cleanly while Phase 1 results stay.
        let cache2 = Mutex::new(PropCache::with_cap(100));
        let todo2 = candidates(Path::new("C:/rf-sel-dur-test-cap"), MAX_SHELL_FALLBACK + 2);
        let fast2: fn(&Path) -> Option<u64> = |p| (clip_index(p) == 0).then_some(15_000_000);
        let src2 = FakeSource::new(|_, _| panic!("Phase 2 should be skipped when fallback exceeds MAX_SHELL_FALLBACK"));
        let (total2, counted2, end2) =
            gather_durations(&todo2, 0, 0, false, false, &fast2, &src2, &cache2, &AtomicBool::new(false), &|_, _, _| {}, &|_, _| {});
        assert_eq!(end2, BatchEnd::Finished);
        assert_eq!(total2, 15_000_000);
        assert_eq!(counted2, 1);
        assert_eq!(src2.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn fast_worker_count_uses_one_thread_on_hdd_and_parallel_on_ssd() {
        assert_eq!(fast_worker_count(1122, true, 16), 1, "spinning HDD must stay sequential");
        assert_eq!(fast_worker_count(50, true, 8), 1);
        assert_eq!(fast_worker_count(1122, false, 16), MAX_FAST_WORKERS);
        assert_eq!(fast_worker_count(50, false, 4), 4);
        assert_eq!(fast_worker_count(2, false, 16), 1);
        assert_eq!(fast_worker_count(4, false, 16), 4);
    }

    #[test]
    #[cfg(windows)]
    fn gather_durations_phase1_emits_live_progress_on_large_hdd_batch() {
        let cache = Mutex::new(PropCache::with_cap(64));
        let todo = candidates(Path::new("F:/rf-sel-dur-hdd"), 15);
        let src = FakeSource::new(|_, _| panic!("Phase 2 must not run when Phase 1 handles every clip"));
        let cancel = AtomicBool::new(false);
        let pings: Mutex<Vec<(u64, usize)>> = Mutex::new(Vec::new());

        let (total, counted, end) = gather_durations(
            &todo,
            0,
            0,
            false,
            true,
            &|_| Some(10_000_000),
            &src,
            &cache,
            &cancel,
            &|_, _, _| {},
            &|t, c| pings.lock().push((t, c)),
        );
        assert_eq!(end, BatchEnd::Finished);
        assert_eq!(total, 150_000_000);
        assert_eq!(counted, 15);
        let recorded = pings.lock();
        assert!(!recorded.is_empty(), "large Phase 1 batch should emit live progress before finishing");
        assert_eq!(recorded[0], (10_000_000, 1));
    }
}
