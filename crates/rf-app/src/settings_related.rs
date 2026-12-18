//! "İlgili ayarlar" at the end of a Settings sub-page: settings that live on another sub-page but that someone on this one may be
//! looking for. WHY: the settings people did not find where they looked (Discord, 2026-12-06/07: "Kısayol oluştur" looked for among
//! the copying settings while its switch was the context menu's; "Dock boyutu" wanted where "Yan adalar…" was switched on). A link
//! opens the other sub-page with the setting's row marked, as a search result does.
//!
//! The titles are the Turkish source texts the settings are drawn with (`t!`), the key the search marks a row by.

use crate::settings_nav::Sub;

/// The start-at-sign-in switch's title, as `settings_view` draws it on this system.
const START_WITH_SYSTEM: &str =
    if cfg!(target_os = "linux") { "Oturum açıldığında rustyfiles'ı aç" } else { "Windows başladığında rustyfiles'ı aç" };

/// The related settings of a sub-page: (the sub-page it is on, its title).
pub fn related(sub: Sub) -> &'static [(Sub, &'static str)] {
    match sub {
        Sub::FilesCopy => &[(Sub::ContextMenu, "Sağ tık menüsünde her zaman tüm komutlar")],
        Sub::ContextMenu => &[(Sub::FilesArchives, "Sıkıştır'a tıklayınca"), (Sub::FilesArchives, "Çıkar'a tıklayınca")],
        Sub::FilesArchives => &[(Sub::ContextMenu, "Sağ tık menüsünde her zaman tüm komutlar")],
        Sub::FilesPreview => &[(Sub::LookWindow, "DirectLook'u kullan")],
        Sub::FileSearch => &[(Sub::HyperSearch, "Web araması"), (Sub::FilesSizes, "Klasör boyutlarını Everything'den al")],
        Sub::FilesSizes => &[(Sub::FileSearch, "Hızlı arama dizini")],
        Sub::AppearanceWindow => &[(Sub::DockGeneral, "Düz arka plan")],
        Sub::DockGeneral => &[(Sub::Desktop, "Masaüstü simgelerini göster")],
        Sub::Integration => &[(Sub::GeneralStartup, START_WITH_SYSTEM)],
        Sub::Tabs => &[(Sub::TwinPane, "Yeni sekmeleri çift bölmeyle aç")],
        Sub::TwinPane => &[(Sub::Tabs, "Yeni sekme şunu açar")],
        _ => &[],
    }
}

// (some links lead to the Dock's and the desktop's settings, whose entry tables are Windows only)
#[cfg(all(test, windows))]
mod tests {
    use super::related;
    use crate::settings_nav::{SUBS, Sub};

    /// The sub-page a setting is drawn on, read from the sources (the same way the placement tests read them): the Dock's and the
    /// desktop's entry tables, else the page functions of `settings_view` with their marks.
    fn sub_of_title(title: &str) -> Option<Sub> {
        if let Some(e) = crate::dock_page::entries().into_iter().find(|e| e.title == title) {
            return Some(e.section.sub());
        }
        if crate::desktop_page::entries().iter().any(|e| e.title == title) {
            return Some(Sub::Desktop);
        }
        let src = include_str!("settings_view.rs");
        let names: Vec<(String, Sub)> = SUBS.iter().map(|i| (format!("{:?}", i.sub), i.sub)).collect();
        let by_name = |n: &str| names.iter().find(|(s, _)| s == n).map(|x| x.1);
        for (func, home) in [
            ("general", Sub::GeneralLanguage),
            ("files", Sub::FilesView),
            ("advanced", Sub::GeneralBackup),
            ("look", Sub::LookWindow),
            ("layout", Sub::FilesLayout),
            ("quick_search_cards", Sub::HyperSearch),
        ] {
            let start = src.find(&format!("\nfn {func}(")).unwrap_or_else(|| panic!("fn {func}"));
            let end = src[start + 1..].find("\nfn ").map_or(src.len(), |e| start + 1 + e);
            let body = &src[start..end];
            let Some(at) = body.find(&format!("t!(\"{title}\")")) else { continue };
            let before = &body[..at];
            let mark = ["part_at(", "note_as("].iter().filter_map(|m| before.rfind(m)).max();
            return Some(match mark {
                Some(m) => {
                    let line = &before[m..];
                    let s = line.find("Sub::").expect("a mark names a sub") + 5;
                    by_name(&line[s..].chars().take_while(|c| c.is_alphanumeric()).collect::<String>()).expect("a known sub")
                }
                None => home,
            });
        }
        None
    }

    #[test]
    fn every_related_setting_exists_where_it_points() {
        for info in &SUBS {
            for &(to, title) in related(info.sub) {
                assert_ne!(to, info.sub, "{:?} links to itself", info.sub);
                assert_eq!(sub_of_title(title), Some(to), "{title} (linked from {:?}) is not on {to:?}", info.sub);
                // (and its English is there: the link is drawn with the setting's own title)
                assert!(crate::i18n_en::EN.iter().any(|(k, _)| *k == title), "{title} has no English");
            }
        }
    }
}
