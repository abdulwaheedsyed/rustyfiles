//! Audio conversion in a helper process of its own: `rustyfiles.exe --audio-helper <file> <format> <kbps> <rate> <channels> <bits> <tags>`
//! converts ONE file (`rf_win::convert_audio::convert_file`) and tells what it does on stdout, one line at a time:
//! `DEST <path>` when the new file exists, `P <permille>` as it goes, and at the end `OK <path>` or `ERR <why>`.
//!
//! WHY ITS OWN PROCESS. The decoders are third party code reading files of any origin, the release profile aborts on a panic, and
//! Windows' encoders are drivers of a kind: whatever goes wrong with one file ends that process only, and the file manager says so
//! for that file and goes on with the rest.
//!
//! CANCEL AND CRASH. The file manager ends the helper (`Child::kill`) and removes the half-written file named by `DEST`. The helper
//! watches its stdin too: when the file manager is gone (it crashed or was closed) stdin ends, and the helper removes its file and
//! exits, so nothing half-written is left behind either way.
//!
//! WHAT IT CAN DO. Read the named audio file, write one new file next to it, never replace one, no window, no connection.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rf_convert::audio::{AudioFormat, AudioOptions};

pub const ARG: &str = "--audio-helper";

/// A helper that says nothing for this long is hung (an encoder that never returns): it is ended and the file is reported.
const SILENCE: Duration = Duration::from_secs(120);

pub fn is_arg(first: Option<&str>) -> bool {
    first == Some(ARG)
}

/// The file the helper is writing, for the thread that sees the file manager go away.
static DEST: Mutex<Option<PathBuf>> = Mutex::new(None);

fn say(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{}", line.replace(['\r', '\n'], " "));
    let _ = out.flush();
}

/// The words the file manager starts the helper with, after `--audio-helper`.
fn encode_args(source: &Path, format: AudioFormat, o: &AudioOptions) -> Vec<String> {
    vec![
        source.to_string_lossy().into_owned(),
        format.ext().into(),
        o.bitrate_kbps.to_string(),
        o.sample_rate.unwrap_or(0).to_string(),
        o.channels.unwrap_or(0).to_string(),
        o.bits.unwrap_or(0).to_string(),
        u8::from(o.keep_tags).to_string(),
    ]
}

/// Reads them back; `None` for anything that does not fit (the helper then refuses).
fn decode_args(args: &[String]) -> Option<(PathBuf, AudioFormat, AudioOptions)> {
    let [source, ext, kbps, rate, channels, bits, tags] = args else { return None };
    let source = PathBuf::from(source);
    let format = AudioFormat::of_ext(ext)?;
    let (kbps, rate, channels, bits): (u32, u32, u16, u8) = (kbps.parse().ok()?, rate.parse().ok()?, channels.parse().ok()?, bits.parse().ok()?);
    if !(8..=640).contains(&kbps) || rate > 384_000 || channels > 8 || !matches!(bits, 0 | 16 | 24) {
        return None;
    }
    let options = AudioOptions {
        bitrate_kbps: kbps,
        sample_rate: (rate != 0).then_some(rate),
        channels: (channels != 0).then_some(channels),
        bits: (bits != 0).then_some(bits),
        keep_tags: tags == "1",
    };
    // (only a full path of a real file with the extension of an audio file; no device names)
    let text = source.to_string_lossy();
    let ok = source.is_absolute()
        && rf_convert::is_audio(&rf_convert::ext_of(&source))
        && !text.starts_with(r"\\.\")
        && !text.starts_with(r"\\?\GLOBALROOT")
        && std::fs::metadata(&source).is_ok_and(|m| m.is_file());
    ok.then_some((source, format, options))
}

/// Runs the helper (the words after `--audio-helper`); the exit code of the process.
pub fn run(args: &[String]) -> i32 {
    let Some((source, format, options)) = decode_args(args) else {
        say("ERR the helper was not asked for a file it takes");
        return 2;
    };
    lower_priority();
    // the file manager's end of our stdin closing means it is gone: no half file stays
    let _ = std::thread::Builder::new().name("rf-audio-helper-in".into()).spawn(|| {
        let mut sink = [0u8; 64];
        let mut stdin = std::io::stdin();
        while stdin.read(&mut sink).is_ok_and(|n| n > 0) {}
        if let Some(path) = DEST.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = std::fs::remove_file(path);
        }
        std::process::exit(3);
    });
    let mut last = (Instant::now() - Duration::from_secs(1), -1i32);
    let mut progress = |p: f32| {
        let permille = (p.clamp(0.0, 1.0) * 1000.0) as i32;
        if permille != last.1 && (last.0.elapsed() >= Duration::from_millis(100) || permille == 1000) {
            last = (Instant::now(), permille);
            say(&format!("P {permille}"));
        }
    };
    let on_dest = |p: &Path| {
        *DEST.lock().unwrap_or_else(|e| e.into_inner()) = Some(p.to_path_buf());
        say(&format!("DEST {}", p.display()));
    };
    match rf_win::convert_audio::convert_file(&source, format, &options, &on_dest, &mut progress, &|| false) {
        Ok(Some(path)) => {
            *DEST.lock().unwrap_or_else(|e| e.into_inner()) = None;
            say(&format!("OK {}", path.display()));
            0
        }
        Ok(None) => 1,
        Err(e) => {
            *DEST.lock().unwrap_or_else(|e| e.into_inner()) = None;
            say(&format!("ERR {e:#}"));
            1
        }
    }
}

/// This process's CPU priority below normal: a long conversion gives way to what the user is doing.
#[cfg(windows)]
fn lower_priority() {
    use windows::Win32::System::Threading::{BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, SetPriorityClass};
    unsafe {
        let _ = SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS);
    }
}

#[cfg(not(windows))]
fn lower_priority() {}

/// The exe started as the helper: this program's own, unless a test names the real one.
static HELPER_EXE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// What the helper said, as the file manager reads it.
#[derive(Debug, PartialEq)]
enum Line {
    Dest(PathBuf),
    Progress(f32),
    Done(PathBuf),
    Failed(String),
}

fn parse_line(line: &str) -> Option<Line> {
    let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
    Some(match word {
        "DEST" => Line::Dest(PathBuf::from(rest)),
        "P" => Line::Progress(rest.trim().parse::<f32>().ok()? / 1000.0),
        "OK" => Line::Done(PathBuf::from(rest)),
        "ERR" => Line::Failed(rest.to_string()),
        _ => return None,
    })
}

/// Converts one file in a helper. `progress(0..=1)` as it goes. `Ok(None)`: `cancel` was set, the helper was ended and its
/// half-written file removed.
pub fn convert_one(source: &Path, format: AudioFormat, options: &AudioOptions, cancel: &AtomicBool, progress: &mut dyn FnMut(f32)) -> anyhow::Result<Option<PathBuf>> {
    #[cfg(windows)]
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    #[cfg(windows)]
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // (a test names the built rustyfiles.exe: its own exe is the test harness)
    let exe = match HELPER_EXE.get() {
        Some(p) => p.clone(),
        None => crate::own_program()?,
    };
    let mut cmd = Command::new(exe);
    cmd.arg(ARG)
        .args(encode_args(source, format, options))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let mut child = cmd.spawn()?;
    // (held until the end: closing it is how the helper learns that we are gone)
    let _stdin = child.stdin.take();
    let stdout = child.stdout.take().ok_or_else(|| anyhow::anyhow!("the helper has no output"))?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new().name("rf-audio-convert-reader".into()).spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if let Some(l) = parse_line(&line) {
                if tx.send(l).is_err() {
                    break;
                }
            }
        }
    })?;
    let mut dest: Option<PathBuf> = None;
    let mut heard = Instant::now();
    let end = |child: &mut std::process::Child, dest: &Option<PathBuf>| {
        let _ = child.kill();
        let _ = child.wait();
        if let Some(d) = dest {
            let _ = std::fs::remove_file(d);
        }
    };
    loop {
        if cancel.load(Ordering::Relaxed) {
            end(&mut child, &dest);
            return Ok(None);
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Line::Dest(p)) => {
                dest = Some(p);
                heard = Instant::now();
            }
            Ok(Line::Progress(p)) => {
                progress(p);
                heard = Instant::now();
            }
            Ok(Line::Done(p)) => {
                let _ = child.wait();
                return Ok(Some(p));
            }
            Ok(Line::Failed(why)) => {
                let _ = child.wait();
                if let Some(d) = &dest {
                    let _ = std::fs::remove_file(d);
                }
                anyhow::bail!("{why}");
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if heard.elapsed() > SILENCE {
                    end(&mut child, &dest);
                    anyhow::bail!("the conversion hung and was ended");
                }
            }
            // the helper's output ended without an answer: it crashed (a decoder that aborted)
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                end(&mut child, &dest);
                anyhow::bail!("the file could not be read as audio (the decoder crashed on it)");
            }
        }
    }
}

/// Converts `sources` one after another, each in a helper. `progress(overall 0..=1, name of the file)` as it goes. A file that
/// fails is an outcome with the reason; the rest are still made. Stops when `cancel` is set (the file in work is removed, and it
/// and the ones after it are not among the outcomes).
pub fn convert_files(sources: &[PathBuf], format: AudioFormat, options: &AudioOptions, cancel: &AtomicBool, progress: &mut dyn FnMut(f32, &str)) -> Vec<rf_win::convert::Outcome> {
    let mut outcomes = Vec::new();
    let n = sources.len().max(1) as f32;
    for (i, source) in sources.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let name = rf_core::history::display_name(source);
        progress(i as f32 / n, &name);
        let result = convert_one(source, format, options, cancel, &mut |p| progress((i as f32 + p) / n, &name));
        match result {
            Ok(Some(path)) => outcomes.push(rf_win::convert::Outcome { source: source.clone(), result: Ok(path) }),
            Ok(None) => break,
            Err(e) => outcomes.push(rf_win::convert::Outcome { source: source.clone(), result: Err(e) }),
        }
    }
    outcomes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_helper_is_told_what_to_do_in_words_and_reads_them_back() {
        let dir = std::env::temp_dir().join(format!("rf-audio-helper-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.flac");
        std::fs::write(&file, b"x").unwrap();
        let o = AudioOptions { bitrate_kbps: 128, sample_rate: Some(44_100), channels: Some(1), bits: Some(24), keep_tags: false };
        let words = encode_args(&file, AudioFormat::Mp3, &o);
        assert_eq!(decode_args(&words), Some((file.clone(), AudioFormat::Mp3, o)));
        let plain = encode_args(&file, AudioFormat::Wav, &AudioOptions::default());
        assert_eq!(decode_args(&plain).map(|(_, f, o)| (f, o)), Some((AudioFormat::Wav, AudioOptions::default())));
        // what it refuses: a folder, a missing file, a file of another kind, a path that is not full, numbers out of range, a wrong count
        assert_eq!(decode_args(&encode_args(&dir, AudioFormat::Mp3, &o)), None);
        assert_eq!(decode_args(&encode_args(&dir.join("missing.flac"), AudioFormat::Mp3, &o)), None);
        let txt = dir.join("a.txt");
        std::fs::write(&txt, b"x").unwrap();
        assert_eq!(decode_args(&encode_args(&txt, AudioFormat::Mp3, &o)), None);
        assert_eq!(decode_args(&encode_args(Path::new("a.flac"), AudioFormat::Mp3, &o)), None);
        let mut bad = words.clone();
        bad[2] = "5000".into();
        assert_eq!(decode_args(&bad), None);
        bad = words.clone();
        bad[5] = "12".into();
        assert_eq!(decode_args(&bad), None);
        assert_eq!(decode_args(&words[..6]), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The built rustyfiles.exe beside the test's own (`cargo test` builds the binary of the package too).
    fn built_exe() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?.parent()?.parent()?.join("rustyfiles.exe");
        exe.is_file().then_some(exe)
    }

    /// A cancel ends the helper in the middle of a long file and leaves no half-written file; a finished run leaves the new file;
    /// a file that is no audio is an error and leaves nothing.
    #[test]
    fn a_cancel_leaves_no_half_file_and_a_run_makes_the_file() {
        let Some(exe) = built_exe() else { return };
        let _ = HELPER_EXE.set(exe);
        let dir = std::env::temp_dir().join(format!("rf-audio-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // two minutes of a tone: long enough that the helper is still busy when the cancel comes
        let wav = dir.join("long.wav");
        let mut sink = rf_convert::audio::WavSink::new(std::fs::File::create(&wav).unwrap(), 44_100, 2, 16).unwrap();
        for s in 0..120 {
            let block: Vec<f32> = (0..44_100)
                .flat_map(|i| {
                    let x = (2.0 * std::f32::consts::PI * 330.0 * ((s * 44_100 + i) % 44_100) as f32 / 44_100.0).sin() * 0.3;
                    [x, -x]
                })
                .collect();
            rf_convert::audio::PcmSink::write(&mut sink, &block).unwrap();
        }
        rf_convert::audio::PcmSink::finish(Box::new(sink)).unwrap();
        let cancel = AtomicBool::new(false);
        let mut seen = false;
        let out = convert_one(&wav, AudioFormat::Flac, &AudioOptions::default(), &cancel, &mut |p| {
            let _ = p;
            seen = true;
            cancel.store(true, Ordering::Relaxed);
        });
        assert!(matches!(out, Ok(None)), "{out:?}");
        assert!(seen, "the helper had begun");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "only the source is left");
        // not cancelled: the file is made, whole
        let never = AtomicBool::new(false);
        let made = convert_one(&wav, AudioFormat::Flac, &AudioOptions::default(), &never, &mut |_| {}).unwrap().unwrap();
        assert_eq!(made, dir.join("long.flac"));
        assert!(std::fs::metadata(&made).unwrap().len() > 100_000);
        // no audio: an error and no file
        let junk = dir.join("junk.mp3");
        std::fs::write(&junk, b"not music").unwrap();
        assert!(convert_one(&junk, AudioFormat::Wav, &AudioOptions::default(), &never, &mut |_| {}).is_err());
        assert!(!dir.join("junk.wav").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_helper_lines_are_read() {
        assert_eq!(parse_line("P 250"), Some(Line::Progress(0.25)));
        assert_eq!(parse_line(r"DEST C:\a b\c.mp3"), Some(Line::Dest(PathBuf::from(r"C:\a b\c.mp3"))));
        assert_eq!(parse_line("OK C:\\x.m4a"), Some(Line::Done(PathBuf::from("C:\\x.m4a"))));
        assert_eq!(parse_line("ERR the file is damaged"), Some(Line::Failed("the file is damaged".into())));
        assert_eq!(parse_line("noise"), None);
        assert_eq!(parse_line("P x"), None);
    }
}
