//! "Open with" on Linux: the programs the desktop offers for a file type, read the freedesktop way.
//!
//! - A file's type is its MIME type, found from its extension in shared-mime-info's `globs2` (the heaviest
//!   glob wins); its parents (`subclasses`: `text/x-rust` is a `text/plain`) are offered for too.
//! - The programs are `.desktop` files: the user's and the system's `mimeapps.list` name the default ones and
//!   the added and removed ones, and each `applications` folder's `mimeinfo.cache` lists the rest.
//! - A program starts with its `Exec=` line, the files put in for its field codes (`%f %F %u %U`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::ctxmenu::ShellIcon;

/// One program offered for a file type: the name its menu row shows, its icon (a theme name or a path) and the
/// icon itself when a PNG of it was found.
#[derive(Clone)]
pub struct App {
    pub name: String,
    /// The `.desktop` file id (`org.gnome.TextEditor.desktop`): as on Windows (issue 3725), two programs can share one name,
    /// so a row is opened by this, never by its name
    pub id: String,
    pub icon_location: String,
    pub icon_index: i32,
    pub icon: Option<ShellIcon>,
}

/// The programs offered for `ext` (".txt"): the default first, then the ones the user added, then the rest, each
/// once; hidden and removed ones are left out.
pub fn handlers(ext: &str) -> Vec<App> {
    let dirs = Dirs::from_env();
    apps_for(ext, &dirs)
        .into_iter()
        .map(|e| {
            let icon = find_icon(&e.icon, &dirs.data);
            App { name: e.name, id: e.id, icon_location: e.icon, icon_index: 0, icon }
        })
        .collect()
}

/// "Choose another app": every program that opens files and is shown in the desktop's app list, by name, but the ones
/// `handlers(ext)` offers already. Linux has no chooser of its own to hand this to (the portal's needs a window of the
/// desktop's toolkit to sit on), so the menu lists them.
pub fn other_apps(ext: &str) -> Vec<App> {
    let dirs = Dirs::from_env();
    let offered: Vec<String> = apps_for(ext, &dirs).into_iter().map(|e| e.name).collect();
    others(&offered, all_apps(&dirs))
        .into_iter()
        .map(|e| {
            let icon = find_icon(&e.icon, &dirs.data);
            App { name: e.name, id: e.id, icon_location: e.icon, icon_index: 0, icon }
        })
        .collect()
}

/// The programs of `all` that open files and are not in `offered`, by name.
fn others(offered: &[String], all: Vec<Entry>) -> Vec<Entry> {
    let mut out: Vec<Entry> = all.into_iter().filter(|e| !e.no_display && takes_files(&e.exec) && !offered.contains(&e.name)).collect();
    out.sort_by_key(|e| e.name.to_lowercase());
    out.dedup_by(|a, b| a.name == b.name);
    out
}

/// Whether an `Exec` line has a place for files (a program without one would start without the file).
fn takes_files(exec: &str) -> bool {
    split_exec(exec).iter().any(|w| ["%f", "%F", "%u", "%U"].iter().any(|c| w.contains(c)))
}

/// Every application of the data folders, each desktop id once (the first folder's wins; `a/b.desktop` is `a-b.desktop`).
fn all_apps(dirs: &Dirs) -> Vec<Entry> {
    let lang = std::env::var("LC_ALL").or_else(|_| std::env::var("LC_MESSAGES")).or_else(|_| std::env::var("LANG")).unwrap_or_default();
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for d in &dirs.data {
        let apps = d.join("applications");
        let mut stack = vec![apps.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let path = e.path();
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    stack.push(path);
                    continue;
                }
                if path.extension().is_none_or(|x| x != "desktop") {
                    continue;
                }
                let Ok(rel) = path.strip_prefix(&apps) else { continue };
                let id = rel.to_string_lossy().replace('/', "-");
                if seen.contains(&id) {
                    continue;
                }
                seen.push(id.clone());
                if let Ok(text) = std::fs::read_to_string(&path)
                    && let Some(entry) = parse_entry(&id, &path, &text, &lang)
                {
                    out.push(entry);
                }
            }
        }
    }
    out
}

/// The extension (".glb") "Open with" lists programs for: the items' own, when they all have the same one.
/// Its case is kept (`.C` is C++, `.c` is C: see `mime_of`); extensions that differ only in case are one selection.
pub fn ext_for_items(items: &[PathBuf]) -> Option<String> {
    let ext = |p: &Path| p.extension().map(|e| format!(".{}", e.to_string_lossy()));
    let first = ext(items.first()?)?;
    items.iter().all(|p| ext(p).is_some_and(|e| e.to_lowercase() == first.to_lowercase())).then_some(first)
}

/// Opens `items` with the program `id` (its `.desktop` file id, [`App::id`]) among those offered for `ext`.
pub fn invoke(ext: &str, id: &str, items: &[PathBuf]) -> anyhow::Result<()> {
    let dirs = Dirs::from_env();
    // (a program of "Choose another app" is not one of the type's: it is looked for among all of them)
    let entry = apps_for(ext, &dirs)
        .into_iter()
        .find(|e| e.id == id)
        .or_else(|| all_apps(&dirs).into_iter().find(|e| e.id == id))
        .ok_or_else(|| anyhow::anyhow!("no program {id:?} for {ext}"))?;
    let dir = items.first().and_then(|p| p.parent()).map(Path::to_path_buf);
    for argv in command_lines(&entry, items) {
        let (program, args) = argv.split_first().ok_or_else(|| anyhow::anyhow!("{}: empty Exec line", entry.id))?;
        crate::shell::spawn_detached(Path::new(program), args, dir.as_deref())?;
    }
    Ok(())
}

/// The desktop's program for plain text (`text/plain`'s default, else the first one offered for it): what "Edit in text editor"
/// (F4) starts when Settings names no editor, as Notepad is on Windows. Its name, for Settings.
pub fn text_editor_name() -> Option<String> {
    text_editor_in(&Dirs::from_env()).map(|e| e.name)
}

/// Opens `items` in the desktop's program for plain text ([`text_editor_name`]), whatever their own type is.
pub fn open_in_text_editor(items: &[PathBuf]) -> anyhow::Result<()> {
    let entry = text_editor_in(&Dirs::from_env()).ok_or_else(|| anyhow::anyhow!("no program for plain text"))?;
    // (a program that takes one file at a time is started once for each: at most 20 of them, as Notepad on Windows)
    let one_each = !(entry.exec.contains("%F") || entry.exec.contains("%U"));
    let items = if one_each { &items[..items.len().min(20)] } else { items };
    invoke(".txt", &entry.id, items)
}

fn text_editor_in(dirs: &Dirs) -> Option<Entry> {
    apps_for(".txt", dirs).into_iter().next()
}

/// Where the desktop keeps its settings and data (XDG Base Directory), most important first.
#[derive(Debug, Clone, Default)]
pub(crate) struct Dirs {
    pub config: Vec<PathBuf>,
    pub data: Vec<PathBuf>,
}

impl Dirs {
    fn from_env() -> Dirs {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
        let list = |name: &str, default: &str| -> Vec<PathBuf> {
            let v = var(name).unwrap_or_else(|| default.into());
            std::env::split_paths(&v).filter(|p| p.is_absolute()).collect()
        };
        let mut config = vec![var("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".config"))];
        config.extend(list("XDG_CONFIG_DIRS", "/etc/xdg"));
        let mut data = vec![var("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local/share"))];
        data.extend(list("XDG_DATA_DIRS", "/usr/local/share:/usr/share"));
        Dirs { config, data }
    }
}

/// A `.desktop` file, as much of it as "Open with" needs.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Entry {
    pub id: String,
    pub path: PathBuf,
    pub name: String,
    pub exec: String,
    pub icon: String,
    /// `NoDisplay=true`: a program that opens files but is not in the app list (offered for its types, not among all)
    pub no_display: bool,
}

/// The programs for `ext`, in the order they are offered.
pub(crate) fn apps_for(ext: &str, dirs: &Dirs) -> Vec<Entry> {
    // (the case stays: a case-sensitive glob is a different type, `*.C` against `*.c`)
    let ext = ext.trim_start_matches('.');
    if ext.is_empty() {
        return Vec::new();
    }
    let Some(mime) = mime_of(ext, &dirs.data) else { return Vec::new() };
    let types = with_parents(&mime, &dirs.data);
    let lists = MimeApps::read(dirs);
    let lang = std::env::var("LC_ALL").or_else(|_| std::env::var("LC_MESSAGES")).or_else(|_| std::env::var("LANG")).unwrap_or_default();

    let mut ids: Vec<String> = Vec::new();
    let push = |id: &str, ids: &mut Vec<String>| {
        if !ids.iter().any(|i| i == id) {
            ids.push(id.to_string());
        }
    };
    for t in &types {
        for id in lists.default.get(t).into_iter().flatten() {
            push(id, &mut ids);
        }
    }
    for t in &types {
        for id in lists.added.get(t).into_iter().flatten() {
            push(id, &mut ids);
        }
    }
    for t in &types {
        for id in cached_ids(t, &dirs.data) {
            push(&id, &mut ids);
        }
    }
    let removed = |id: &str| types.iter().any(|t| lists.removed.get(t).is_some_and(|r| r.iter().any(|x| x == id)));
    let mut out: Vec<Entry> = Vec::new();
    for id in ids {
        if removed(&id) {
            continue;
        }
        if let Some(e) = find_entry(&id, &dirs.data, &lang)
            && !out.iter().any(|o| o.name == e.name)
        {
            out.push(e);
        }
    }
    out
}

/// The MIME type of an extension: the heaviest `*.ext` glob of shared-mime-info.
fn mime_of(ext: &str, data: &[PathBuf]) -> Option<String> {
    let want = format!("*.{ext}");
    // (a case-sensitive glob that matches wins over a case-blind one of the same weight: `*.C` is C++, `*.c` is C)
    let mut best: Option<((u32, bool), String)> = None;
    for d in data {
        let Ok(text) = std::fs::read_to_string(d.join("mime/globs2")) else { continue };
        for line in text.lines().filter(|l| !l.starts_with('#')) {
            let mut parts = line.splitn(4, ':');
            let (Some(weight), Some(mime), Some(glob)) = (parts.next(), parts.next(), parts.next()) else { continue };
            let case_sensitive = parts.next().is_some_and(|f| f.split(',').any(|f| f == "cs"));
            let hit = if case_sensitive { glob == want } else { glob.eq_ignore_ascii_case(&want) };
            let rank = (weight.parse::<u32>().unwrap_or(50), case_sensitive);
            if hit && best.as_ref().is_none_or(|(r, _)| rank > *r) {
                best = Some((rank, mime.to_string()));
            }
        }
    }
    best.map(|(_, m)| m)
}

/// `mime` and the types it is a kind of (`subclasses`), nearest first; every text type is also `text/plain`.
fn with_parents(mime: &str, data: &[PathBuf]) -> Vec<String> {
    let mut parents: HashMap<String, Vec<String>> = HashMap::new();
    for d in data {
        let Ok(text) = std::fs::read_to_string(d.join("mime/subclasses")) else { continue };
        for line in text.lines() {
            if let Some((child, parent)) = line.split_once(' ') {
                parents.entry(child.to_string()).or_default().push(parent.to_string());
            }
        }
    }
    let mut out = vec![mime.to_string()];
    let mut i = 0;
    while i < out.len() && out.len() < 16 {
        for p in parents.get(&out[i]).cloned().unwrap_or_default() {
            if !out.contains(&p) {
                out.push(p);
            }
        }
        i += 1;
    }
    if mime.starts_with("text/") && !out.iter().any(|t| t == "text/plain") {
        out.push("text/plain".into());
    }
    out
}

/// The three lists of `mimeapps.list`, merged with the most important file first.
#[derive(Debug, Default)]
pub(crate) struct MimeApps {
    pub default: HashMap<String, Vec<String>>,
    pub added: HashMap<String, Vec<String>>,
    pub removed: HashMap<String, Vec<String>>,
}

impl MimeApps {
    fn read(dirs: &Dirs) -> MimeApps {
        let desktops: Vec<String> = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().split(':').filter(|d| !d.is_empty()).map(str::to_lowercase).collect();
        let mut files: Vec<PathBuf> = Vec::new();
        for d in &dirs.config {
            files.extend(desktops.iter().map(|de| d.join(format!("{de}-mimeapps.list"))));
            files.push(d.join("mimeapps.list"));
        }
        for d in &dirs.data {
            let apps = d.join("applications");
            files.extend(desktops.iter().map(|de| apps.join(format!("{de}-mimeapps.list"))));
            files.push(apps.join("mimeapps.list"));
            // (the list before mimeapps.list: still the only one on some systems)
            files.push(apps.join("defaults.list"));
        }
        let mut out = MimeApps::default();
        for f in files {
            if let Ok(text) = std::fs::read_to_string(&f) {
                out.merge(&text);
            }
        }
        out
    }

    /// Adds one file's lists after the ones read already (which win for a default).
    pub(crate) fn merge(&mut self, text: &str) {
        let mut section = "";
        for line in text.lines().map(str::trim) {
            if line.starts_with('[') {
                section = line;
                continue;
            }
            let Some((mime, ids)) = line.split_once('=') else { continue };
            let ids = ids.split(';').map(str::trim).filter(|i| !i.is_empty()).map(String::from);
            let list = match section {
                "[Default Applications]" => &mut self.default,
                "[Added Associations]" => &mut self.added,
                "[Removed Associations]" => &mut self.removed,
                _ => continue,
            };
            let have = list.entry(mime.trim().to_string()).or_default();
            for id in ids {
                if !have.contains(&id) {
                    have.push(id);
                }
            }
        }
    }
}

/// The desktop ids `mimeinfo.cache` lists for `mime`, folder by folder.
fn cached_ids(mime: &str, data: &[PathBuf]) -> Vec<String> {
    let mut out = Vec::new();
    for d in data {
        let Ok(text) = std::fs::read_to_string(d.join("applications/mimeinfo.cache")) else { continue };
        for line in text.lines() {
            if let Some((m, ids)) = line.split_once('=')
                && m == mime
            {
                out.extend(ids.split(';').filter(|i| !i.is_empty()).map(String::from));
            }
        }
    }
    out
}

/// The `.desktop` file of a desktop id, from the first data folder that has it (`a-b.desktop` may also be `a/b.desktop`).
fn find_entry(id: &str, data: &[PathBuf], lang: &str) -> Option<Entry> {
    for d in data {
        let apps = d.join("applications");
        let mut candidates = vec![apps.join(id)];
        if id.contains('-') {
            candidates.push(apps.join(id.replacen('-', "/", 1)));
        }
        for p in candidates {
            if let Ok(text) = std::fs::read_to_string(&p) {
                return parse_entry(id, &p, &text, lang);
            }
        }
    }
    None
}

/// The `[Desktop Entry]` group of a `.desktop` file; `None` for one that is hidden, not an application, has no
/// command, or whose `TryExec` program is not installed.
pub(crate) fn parse_entry(id: &str, path: &Path, text: &str, lang: &str) -> Option<Entry> {
    let mut in_main = false;
    let mut keys: HashMap<String, String> = HashMap::new();
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_main = line == "[Desktop Entry]";
            continue;
        }
        if !in_main || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            keys.entry(k.trim().to_string()).or_insert_with(|| v.trim().to_string());
        }
    }
    let yes = |k: &str| keys.get(k).is_some_and(|v| v == "true");
    if yes("Hidden") || keys.get("Type").is_some_and(|t| t != "Application") {
        return None;
    }
    let exec = keys.get("Exec").filter(|e| !e.is_empty())?.clone();
    if let Some(t) = keys.get("TryExec").filter(|t| !t.is_empty())
        && !(if t.contains('/') { Path::new(t).is_file() } else { crate::on_path(t) })
    {
        return None;
    }
    // "ru_RU.UTF-8" → Name[ru_RU], then Name[ru], then Name
    let code = lang.split(['.', '@']).next().unwrap_or("");
    let short = code.split('_').next().unwrap_or("");
    let name = [format!("Name[{code}]"), format!("Name[{short}]"), "Name".to_string()]
        .iter()
        .filter(|k| k.as_str() != "Name[]")
        .find_map(|k| keys.get(k).filter(|v| !v.is_empty()).cloned())?;
    Some(Entry { id: id.to_string(), path: path.to_path_buf(), name, exec, icon: keys.get("Icon").cloned().unwrap_or_default(), no_display: yes("NoDisplay") })
}

/// The command lines that open `items` with `entry`: one when its `Exec` takes a list (`%F`, `%U`), else one per item.
/// A command with no field code for files gets them at its end.
pub(crate) fn command_lines(entry: &Entry, items: &[PathBuf]) -> Vec<Vec<String>> {
    let words = split_exec(&entry.exec);
    let takes_list = words.iter().any(|w| w == "%F" || w == "%U");
    let takes_one = words.iter().any(|w| w.contains("%f") || w.contains("%u"));
    let build = |files: &[PathBuf]| -> Vec<String> {
        let mut out = Vec::new();
        let mut placed = false;
        for w in &words {
            match w.as_str() {
                "%F" | "%U" => {
                    out.extend(files.iter().map(|f| f.to_string_lossy().into_owned()));
                    placed = true;
                }
                "%i" => {
                    if !entry.icon.is_empty() {
                        out.push("--icon".into());
                        out.push(entry.icon.clone());
                    }
                }
                _ => {
                    let mut s = String::new();
                    let mut chars = w.chars().peekable();
                    while let Some(c) = chars.next() {
                        if c != '%' {
                            s.push(c);
                            continue;
                        }
                        match chars.next() {
                            Some('%') => s.push('%'),
                            Some('f') | Some('u') => {
                                if let Some(f) = files.first() {
                                    s.push_str(&f.to_string_lossy());
                                }
                                placed = true;
                            }
                            Some('c') => s.push_str(&entry.name),
                            Some('k') => s.push_str(&entry.path.to_string_lossy()),
                            // deprecated (%d %D %n %N %v %m) and unknown codes are dropped
                            _ => {}
                        }
                    }
                    if !s.is_empty() || !w.contains('%') {
                        out.push(s);
                    }
                }
            }
        }
        if !placed {
            out.extend(files.iter().map(|f| f.to_string_lossy().into_owned()));
        }
        out
    };
    if takes_list || !takes_one || items.len() <= 1 {
        vec![build(items)]
    } else {
        items.iter().map(|i| build(std::slice::from_ref(i))).collect()
    }
}

/// An `Exec` value split into words: double quotes hold a word together, and inside them `\"`, `` \` ``, `\$`
/// and `\\` stand for the character.
pub(crate) fn split_exec(exec: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut any = false;
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            '\\' if quoted => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            c if c.is_whitespace() && !quoted => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            c => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// A program's icon as a 32 px BGRA picture: a path, or a theme name looked up in the hicolor theme and in
/// pixmaps. Only PNGs are read (an icon that is only an SVG shows the menu's own program icon).
fn find_icon(icon: &str, data: &[PathBuf]) -> Option<ShellIcon> {
    if icon.is_empty() {
        return None;
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if icon.starts_with('/') {
        candidates.push(PathBuf::from(icon));
    } else {
        for size in ["32x32", "48x48", "24x24", "64x64", "128x128", "256x256"] {
            candidates.extend(data.iter().map(|d| d.join(format!("icons/hicolor/{size}/apps/{icon}.png"))));
        }
        candidates.extend(data.iter().map(|d| d.join(format!("pixmaps/{icon}.png"))));
    }
    let path = candidates.into_iter().find(|p| p.extension().is_some_and(|e| e == "png") && p.is_file())?;
    let img = image::open(&path).ok()?.resize(32, 32, image::imageops::FilterType::Triangle).to_rgba8();
    let (width, height) = img.dimensions();
    let mut bgra = img.into_raw();
    for px in bgra.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    Some(ShellIcon { width, height, bgra, monochrome: false })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rf-openwith-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn entry(exec: &str) -> Entry {
        Entry { id: "t.desktop".into(), path: "/usr/share/applications/t.desktop".into(), name: "Tool".into(), exec: exec.into(), icon: "tool".into(), no_display: false }
    }

    fn files(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn exec_words_keep_their_quotes_together() {
        assert_eq!(split_exec(r#"env "A B" tool %f"#), ["env", "A B", "tool", "%f"]);
        assert_eq!(split_exec(r#"sh -c "echo \"hi\" \$HOME""#), ["sh", "-c", r#"echo "hi" $HOME"#]);
        assert_eq!(split_exec(r#"a "" b"#), ["a", "", "b"]);
    }

    #[test]
    fn a_list_code_takes_every_file_in_one_command() {
        let lines = command_lines(&entry("tool --new %F"), &files(&["/a b.txt", "/c.txt"]));
        assert_eq!(lines, [vec!["tool", "--new", "/a b.txt", "/c.txt"]]);
    }

    #[test]
    fn a_single_file_code_starts_one_command_per_file() {
        let lines = command_lines(&entry("tool %u"), &files(&["/a.txt", "/b.txt"]));
        assert_eq!(lines, [vec!["tool", "/a.txt"], vec!["tool", "/b.txt"]]);
    }

    #[test]
    fn the_other_codes_are_filled_or_dropped() {
        let lines = command_lines(&entry("tool %i --title=%c %k %d %% %f"), &files(&["/a.txt"]));
        assert_eq!(lines, [vec!["tool", "--icon", "tool", "--title=Tool", "/usr/share/applications/t.desktop", "%", "/a.txt"]]);
    }

    #[test]
    fn a_command_without_a_file_code_gets_the_files_at_its_end() {
        let lines = command_lines(&entry("tool --open"), &files(&["/a.txt", "/b.txt"]));
        assert_eq!(lines, [vec!["tool", "--open", "/a.txt", "/b.txt"]]);
    }

    #[test]
    fn hidden_and_non_applications_are_not_offered_and_the_name_follows_the_language() {
        let p = Path::new("/x.desktop");
        let text = "[Desktop Entry]\nType=Application\nName=Text Editor\nName[ru]=Текстовый редактор\nExec=ed %f\n[Desktop Action new]\nName=New\nExec=other\n";
        let e = parse_entry("x.desktop", p, text, "ru_RU.UTF-8").unwrap();
        assert_eq!((e.name.as_str(), e.exec.as_str()), ("Текстовый редактор", "ed %f"));
        assert_eq!(parse_entry("x.desktop", p, text, "de_DE.UTF-8").unwrap().name, "Text Editor");
        assert!(parse_entry("x.desktop", p, "[Desktop Entry]\nType=Application\nName=A\nExec=a\nHidden=true\n", "").is_none());
        assert!(parse_entry("x.desktop", p, "[Desktop Entry]\nType=Link\nName=A\nURL=http://x\n", "").is_none());
        assert!(parse_entry("x.desktop", p, "[Desktop Entry]\nType=Application\nName=A\nExec=a\nTryExec=/nonexistent/rf-tool\n", "").is_none());
    }

    #[test]
    fn the_default_comes_first_then_the_added_then_the_rest_and_removed_ones_go() {
        let root = scratch("order");
        let (cfg, data) = (root.join("config"), root.join("data"));
        let apps = data.join("applications");
        std::fs::create_dir_all(data.join("mime")).unwrap();
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(data.join("mime/globs2"), "50:text/plain:*.txt\n50:text/x-rust:*.rs\n").unwrap();
        std::fs::write(data.join("mime/subclasses"), "text/x-rust text/plain\n").unwrap();
        for (id, name) in [("ed.desktop", "Editor"), ("view.desktop", "Viewer"), ("ide.desktop", "IDE"), ("gone.desktop", "Gone"), ("pad.desktop", "Pad")] {
            std::fs::write(apps.join(id), format!("[Desktop Entry]\nType=Application\nName={name}\nExec={id} %f\n")).unwrap();
        }
        std::fs::write(apps.join("mimeinfo.cache"), "[MIME Cache]\ntext/plain=view.desktop;gone.desktop;pad.desktop;\ntext/x-rust=ide.desktop;\n").unwrap();
        std::fs::write(cfg.join("mimeapps.list"), "[Default Applications]\ntext/x-rust=ed.desktop\n[Added Associations]\ntext/plain=pad.desktop;\n[Removed Associations]\ntext/plain=gone.desktop;\n").unwrap();
        let dirs = Dirs { config: vec![cfg], data: vec![data] };
        let names: Vec<String> = apps_for(".RS", &dirs).into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["Editor", "Pad", "IDE", "Viewer"]);
        assert!(apps_for(".unknown", &dirs).is_empty());
        // (F4's text editor is plain text's first program: here the one the user added)
        assert_eq!(text_editor_in(&dirs).map(|e| e.name).as_deref(), Some("Pad"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_heaviest_glob_names_the_type_and_case_counts_only_when_asked() {
        let root = scratch("glob");
        std::fs::create_dir_all(root.join("mime")).unwrap();
        std::fs::write(root.join("mime/globs2"), "#comment\n40:text/x-generic:*.c\n50:text/x-csrc:*.c\n50:text/x-c++src:*.C:cs\n").unwrap();
        assert_eq!(mime_of("c", std::slice::from_ref(&root)).as_deref(), Some("text/x-csrc"));
        assert_eq!(mime_of("C", std::slice::from_ref(&root)).as_deref(), Some("text/x-c++src"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The case of the extension reaches the glob lookup: a `.C` file is offered the C++ programs, not the C ones
    /// (the lookup knew, but the extension was lower-cased on the way to it). Files whose extensions differ only
    /// in case are still one selection.
    #[test]
    fn a_case_sensitive_extension_keeps_its_case_on_the_way_to_the_programs() {
        let root = scratch("case-ext");
        let data = root.join("data");
        let apps = data.join("applications");
        std::fs::create_dir_all(data.join("mime")).unwrap();
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::write(data.join("mime/globs2"), "50:text/x-csrc:*.c\n50:text/x-c++src:*.C:cs\n").unwrap();
        for (id, name) in [("c.desktop", "C Tool"), ("cpp.desktop", "C++ Tool")] {
            std::fs::write(apps.join(id), format!("[Desktop Entry]\nType=Application\nName={name}\nExec={id} %f\n")).unwrap();
        }
        std::fs::write(apps.join("mimeinfo.cache"), "[MIME Cache]\ntext/x-csrc=c.desktop;\ntext/x-c++src=cpp.desktop;\n").unwrap();
        let dirs = Dirs { config: vec![], data: vec![data] };
        let offered = |file: &str| {
            let ext = ext_for_items(&files(&[file])).unwrap();
            apps_for(&ext, &dirs).into_iter().map(|e| e.name).collect::<Vec<_>>()
        };
        assert_eq!(offered("/x/main.C"), ["C++ Tool"]);
        assert_eq!(offered("/x/main.c"), ["C Tool"]);
        assert_eq!(ext_for_items(&files(&["/x/a.JPG", "/x/b.jpg"])).as_deref(), Some(".JPG"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn another_app_is_any_listed_program_that_opens_files_but_the_offered_ones() {
        let root = scratch("others");
        let apps = root.join("applications");
        std::fs::create_dir_all(apps.join("sub")).unwrap();
        let w = |p: &str, body: &str| std::fs::write(apps.join(p), format!("[Desktop Entry]\nType=Application\n{body}\n")).unwrap();
        w("ed.desktop", "Name=Editor\nExec=ed %f");
        w("paint.desktop", "Name=paint\nExec=paint %U");
        w("sub/viewer.desktop", "Name=Viewer\nExec=viewer %F");
        w("clock.desktop", "Name=Clock\nExec=clock");
        w("helper.desktop", "Name=Helper\nExec=helper %f\nNoDisplay=true");
        let dirs = Dirs { config: vec![], data: vec![root.clone()] };
        let all = all_apps(&dirs);
        assert!(all.iter().any(|e| e.id == "sub-viewer.desktop"), "a program in a subfolder has the folder in its id");
        let names: Vec<String> = others(&["Editor".to_string()], all).into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["paint", "Viewer"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_program_starts_with_the_file() {
        let root = scratch("invoke");
        let out = root.join("out.txt");
        let script = root.join("tool.sh");
        crate::write_program(&script, &format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n", out.display()));
        let e = Entry { exec: format!("{} --x %f", script.display()), ..entry("") };
        let file = root.join("a b.txt");
        for argv in command_lines(&e, std::slice::from_ref(&file)) {
            let (p, a) = argv.split_first().unwrap();
            crate::shell::spawn_detached(Path::new(p), a, None).unwrap();
        }
        for _ in 0..250 {
            if std::fs::read_to_string(&out).is_ok_and(|s| s.lines().count() == 2) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(std::fs::read_to_string(&out).unwrap(), format!("--x\n{}\n", file.display()));
        let _ = std::fs::remove_dir_all(&root);
    }
}
