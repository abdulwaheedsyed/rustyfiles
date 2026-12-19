//! The table converter's side of the app: `rustyfiles.exe --table-helper <file> <format> [--semicolon] [--compact]`, the process
//! that reads one table file (CSV, XLSX, XLS, ODS, JSON...) and writes the converted one(s) next to it, and the Status Center job's
//! way of running it (`convert_files`).
//!
//! WHY ITS OWN PROCESS. A workbook is a file from anywhere, read by third-party parsers (calamine) in a build that aborts on a panic
//! (`panic = "abort"`), and a huge or hostile file can also take very long or fill the memory. In a helper process the worst that
//! happens is that this one file is reported as not converted; the file manager and its other jobs go on (AGENTS.md: a part that
//! fails must not take down another).
//!
//! WHAT IT CAN DO. Read the one file it is named, write new files beside it (`rf_convert::write_new`: never over a file), print one
//! line a new file (`OK <path>`) or one line with the reason (`ERR <why>`) on stdout. No window, no settings, no network.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rf_convert::{TableFormat, TableOptions};

pub const ARG: &str = "--table-helper";

/// A conversion that has not ended after this long is stopped (a file that makes the parser spin).
const LIMIT: Duration = Duration::from_secs(15 * 60);

pub fn is_arg(first: Option<&str>) -> bool {
    first == Some(ARG)
}

/// Runs the helper (`args` are the words after `--table-helper`); the exit code of the process.
pub fn run(args: &[String]) -> i32 {
    let out = |s: String| {
        use std::io::Write;
        let mut so = std::io::stdout().lock();
        let _ = writeln!(so, "{s}");
        let _ = so.flush();
    };
    let (Some(file), Some(format)) = (args.first(), args.get(1).and_then(|e| TableFormat::of_target_name(e))) else {
        out("ERR the helper was started wrongly".into());
        return 2;
    };
    let options = TableOptions { semicolon: args.iter().any(|a| a == "--semicolon"), compact_json: args.iter().any(|a| a == "--compact") };
    match rf_convert::convert_table_file(Path::new(file), format, &options) {
        Ok(made) => {
            for p in made {
                out(format!("OK {}", p.display()));
            }
            0
        }
        Err(e) => {
            out(format!("ERR {}", format!("{e:#}").replace(['\r', '\n'], " ")));
            1
        }
    }
}

/// What the helper said, read: the new files, or why not.
fn read_reply(text: &str) -> anyhow::Result<Vec<PathBuf>> {
    let mut made = Vec::new();
    for line in text.lines() {
        if let Some(p) = line.strip_prefix("OK ") {
            made.push(PathBuf::from(p));
        } else if let Some(why) = line.strip_prefix("ERR ") {
            anyhow::bail!("{why}");
        }
    }
    anyhow::ensure!(!made.is_empty(), "the converter stopped on this file (it may be damaged)");
    Ok(made)
}

/// `source` converted to `format` by a helper process. `Ok(None)` when `cancel` was raised (the helper is ended).
pub fn convert_file(source: &Path, format: TableFormat, options: &TableOptions, cancel: &AtomicBool) -> anyhow::Result<Option<Vec<PathBuf>>> {
    #[cfg(windows)]
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    #[cfg(windows)]
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = Command::new(crate::own_program()?);
    cmd.arg(ARG).arg(source).arg(format.ext());
    if options.semicolon {
        cmd.arg("--semicolon");
    }
    if options.compact_json {
        cmd.arg("--compact");
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let mut child = cmd.spawn()?;
    // (read on a thread: a workbook of many sheets prints more than a pipe holds, and the helper would wait for us)
    let mut stdout = child.stdout.take().ok_or_else(|| anyhow::anyhow!("no pipe"))?;
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.read_to_string(&mut text);
        text
    });
    let started = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return Ok(None);
        }
        if started.elapsed() > LIMIT {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            anyhow::bail!("the conversion took too long and was stopped");
        }
        if child.try_wait()?.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    let text = reader.join().unwrap_or_default();
    read_reply(&text).map(Some)
}

#[cfg(test)]
mod tests {
    use super::read_reply;

    #[test]
    fn the_helpers_words_are_read() {
        let ok = read_reply("OK C:\\a\\b.csv\nOK C:\\a\\b (2).csv\n").unwrap();
        assert_eq!(ok.len(), 2);
        assert_eq!(read_reply("ERR not JSON: eof").unwrap_err().to_string(), "not JSON: eof");
        assert!(read_reply("").is_err(), "a helper that said nothing was stopped");
    }
}
