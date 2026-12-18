use serde::Serialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize)]
pub struct DetectedBrowser {
    pub id: String,
    pub name: String,
    pub engine: String, // "gecko" | "chromium"
    pub profile_path: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ImportedEntry {
    pub title: String,
    pub url: String,
    /// Bookmark folder path (outermost first); empty for history and top-level bookmarks.
    pub folder: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ImportResult {
    pub browser_name: String,
    pub bookmarks: Vec<ImportedEntry>,
    pub history: Vec<ImportedEntry>,
    pub passwords: Vec<crate::passwords::Credential>,
    pub password_error: Option<String>,
}

fn find_gecko_profile(profiles_dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(profiles_dir).ok()?;
    let mut best: Option<PathBuf> = None;
    for e in entries.flatten() {
        let p = e.path();
        if !p.is_dir() || !p.join("places.sqlite").exists() {
            continue;
        }
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.to_ascii_lowercase().contains("default") {
            return Some(p);
        }
        if best.is_none() {
            best = Some(p);
        }
    }
    best
}

pub fn detect_browsers() -> Vec<DetectedBrowser> {
    let mut found = Vec::new();
    #[cfg(target_os = "windows")]
    {
        let appdata = std::env::var_os("APPDATA").map(PathBuf::from);
        let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);

        if let Some(ref ad) = appdata {
            // Zen Browser
            if let Some(p) = find_gecko_profile(&ad.join("zen").join("Profiles")) {
                found.push(DetectedBrowser {
                    id: "zen".into(),
                    name: "Zen Browser".into(),
                    engine: "gecko".into(),
                    profile_path: p.to_string_lossy().into_owned(),
                });
            }
            // Firefox
            if let Some(p) = find_gecko_profile(&ad.join("Mozilla").join("Firefox").join("Profiles")) {
                found.push(DetectedBrowser {
                    id: "firefox".into(),
                    name: "Firefox".into(),
                    engine: "gecko".into(),
                    profile_path: p.to_string_lossy().into_owned(),
                });
            }
            // Opera & Opera GX
            for (id, name, folder) in [
                ("opera", "Opera", "Opera Stable"),
                ("operagx", "Opera GX", "Opera GX Stable"),
            ] {
                let p = ad.join("Opera Software").join(folder);
                if p.join("Bookmarks").exists() || p.join("History").exists() {
                    found.push(DetectedBrowser {
                        id: id.into(),
                        name: name.into(),
                        engine: "chromium".into(),
                        profile_path: p.to_string_lossy().into_owned(),
                    });
                }
            }
        }

        if let Some(ref la) = local {
            let chromium_candidates = [
                ("chrome", "Google Chrome", la.join("Google\\Chrome\\User Data\\Default")),
                ("edge", "Microsoft Edge", la.join("Microsoft\\Edge\\User Data\\Default")),
                ("brave", "Brave", la.join("BraveSoftware\\Brave-Browser\\User Data\\Default")),
                ("vivaldi", "Vivaldi", la.join("Vivaldi\\User Data\\Default")),
            ];
            for (id, name, p) in chromium_candidates {
                if p.join("Bookmarks").exists() || p.join("History").exists() {
                    found.push(DetectedBrowser {
                        id: id.into(),
                        name: name.into(),
                        engine: "chromium".into(),
                        profile_path: p.to_string_lossy().into_owned(),
                    });
                }
            }
            // Arc (Store package)
            if let Ok(pkgs) = std::fs::read_dir(la.join("Packages")) {
                for entry in pkgs.flatten() {
                    let fname = entry.file_name().to_string_lossy().into_owned();
                    if fname.starts_with("TheBrowserCompany.Arc_") {
                        let p = entry.path().join("LocalCache\\Local\\Arc\\User Data\\Default");
                        if p.join("Bookmarks").exists() || p.join("History").exists() {
                            found.push(DetectedBrowser {
                                id: "arc".into(),
                                name: "Arc".into(),
                                engine: "chromium".into(),
                                profile_path: p.to_string_lossy().into_owned(),
                            });
                            break;
                        }
                    }
                }
            }
        }
    }
    found
}

fn collect_chromium_bookmarks(node: &serde_json::Value, path: &[String], out: &mut Vec<ImportedEntry>) {
    if let Some(kind) = node.get("type").and_then(|v| v.as_str()) {
        if kind == "url" {
            if let Some(url) = node.get("url").and_then(|v| v.as_str()) {
                if url.starts_with("http://") || url.starts_with("https://") {
                    let title = node
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or(url)
                        .to_string();
                    out.push(ImportedEntry {
                        title,
                        url: url.to_string(),
                        folder: path.to_vec(),
                    });
                }
            }
        }
    }
    if let Some(children) = node.get("children").and_then(|v| v.as_array()) {
        for c in children {
            let mut sub = path.to_vec();
            if c.get("type").and_then(|v| v.as_str()) == Some("folder") {
                sub.push(c.get("name").and_then(|v| v.as_str()).unwrap_or("Carpeta").to_string());
            }
            collect_chromium_bookmarks(c, &sub, out);
        }
    }
}

fn copy_temp_sqlite(src: &Path) -> Option<PathBuf> {
    let tmp = std::env::temp_dir().join(format!("qrk_imp_{}.sqlite", std::process::id()));
    std::fs::copy(src, &tmp).ok()?;
    Some(tmp)
}

pub fn import_from_browser(
    browser: &DetectedBrowser,
    want_bookmarks: bool,
    want_history: bool,
    want_passwords: bool,
) -> ImportResult {
    let mut res = ImportResult {
        browser_name: browser.name.clone(),
        ..Default::default()
    };
    let profile = PathBuf::from(&browser.profile_path);
    if want_passwords {
        match (browser.engine.as_str(), crate::passwords::import_chromium(&profile)) {
            ("chromium", Ok(list)) => res.passwords = list,
            ("chromium", Err(e)) => res.password_error = Some(e),
            // shortcut: Gecko logins need NSS (key4.db) to decrypt; add when someone needs Firefox/Zen passwords.
            _ => res.password_error = Some("solo desde navegadores Chromium (Vivaldi, Edge, Brave, Opera…)".into()),
        }
    }

    if browser.engine == "chromium" {
        if want_bookmarks {
            if let Ok(raw) = std::fs::read_to_string(profile.join("Bookmarks")) {
                if let Ok(json) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if let Some(roots) = json.get("roots").and_then(|v| v.as_object()) {
                        for (key, root) in roots {
                            // The bookmarks bar is the top level; other roots ("Otros favoritos"…) become folders
                            let path: Vec<String> = match root.get("name").and_then(|v| v.as_str()) {
                                Some(name) if key != "bookmark_bar" => vec![name.to_string()],
                                _ => vec![],
                            };
                            collect_chromium_bookmarks(root, &path, &mut res.bookmarks);
                        }
                    }
                }
            }
        }
        if want_history {
            if let Some(tmp) = copy_temp_sqlite(&profile.join("History")) {
                if let Ok(conn) = rusqlite::Connection::open(&tmp) {
                    if let Ok(mut stmt) = conn.prepare(
                        "SELECT title, url FROM urls WHERE url LIKE 'http%' ORDER BY last_visit_time DESC LIMIT 200",
                    ) {
                        if let Ok(rows) = stmt.query_map([], |r| {
                            Ok(ImportedEntry {
                                title: r.get::<_, String>(0).unwrap_or_default(),
                                url: r.get::<_, String>(1).unwrap_or_default(),
                                ..Default::default()
                            })
                        }) {
                            for item in rows.flatten() {
                                if !item.url.is_empty() {
                                    res.history.push(item);
                                }
                            }
                        }
                    }
                }
                let _ = std::fs::remove_file(tmp);
            }
        }
    } else if browser.engine == "gecko" {
        if let Some(tmp) = copy_temp_sqlite(&profile.join("places.sqlite")) {
            if let Ok(conn) = rusqlite::Connection::open(&tmp) {
                if want_bookmarks {
                    // folder id -> (parent id, display name or None for the toolbar/root levels)
                    let mut folders: std::collections::HashMap<i64, (i64, Option<String>)> = Default::default();
                    if let Ok(mut stmt) = conn.prepare("SELECT id, parent, COALESCE(title, ''), COALESCE(guid, '') FROM moz_bookmarks WHERE type = 2") {
                        if let Ok(rows) = stmt.query_map([], |r| {
                            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))
                        }) {
                            for (id, parent, title, guid) in rows.flatten() {
                                let name = match guid.as_str() {
                                    "root________" | "toolbar_____" => None,
                                    "menu________" => Some("Menú de marcadores".to_string()),
                                    "unfiled_____" => Some("Otros marcadores".to_string()),
                                    "mobile______" => Some("Móvil".to_string()),
                                    _ => Some(if title.is_empty() { "Carpeta".to_string() } else { title }),
                                };
                                folders.insert(id, (parent, name));
                            }
                        }
                    }
                    let path_of = |mut id: i64| {
                        let mut path = Vec::new();
                        for _ in 0..32 {
                            let Some((parent, name)) = folders.get(&id) else { break };
                            if let Some(n) = name {
                                path.push(n.clone());
                            }
                            id = *parent;
                        }
                        path.reverse();
                        path
                    };
                    if let Ok(mut stmt) = conn.prepare(
                        "SELECT COALESCE(b.title, p.title, p.url), p.url, b.parent \
                         FROM moz_bookmarks b JOIN moz_places p ON b.fk = p.id \
                         WHERE b.type = 1 AND p.url LIKE 'http%' ORDER BY b.parent, b.position LIMIT 2000",
                    ) {
                        if let Ok(rows) = stmt.query_map([], |r| {
                            Ok(ImportedEntry {
                                title: r.get::<_, String>(0).unwrap_or_default(),
                                url: r.get::<_, String>(1).unwrap_or_default(),
                                folder: path_of(r.get::<_, i64>(2).unwrap_or(0)),
                            })
                        }) {
                            for item in rows.flatten() {
                                if !item.url.is_empty() {
                                    res.bookmarks.push(item);
                                }
                            }
                        }
                    }
                }
                if want_history {
                    if let Ok(mut stmt) = conn.prepare(
                        "SELECT COALESCE(title, url), url FROM moz_places \
                         WHERE url LIKE 'http%' AND last_visit_date IS NOT NULL \
                         ORDER BY last_visit_date DESC LIMIT 200",
                    ) {
                        if let Ok(rows) = stmt.query_map([], |r| {
                            Ok(ImportedEntry {
                                title: r.get::<_, String>(0).unwrap_or_default(),
                                url: r.get::<_, String>(1).unwrap_or_default(),
                                ..Default::default()
                            })
                        }) {
                            for item in rows.flatten() {
                                if !item.url.is_empty() {
                                    res.history.push(item);
                                }
                            }
                        }
                    }
                }
            }
            let _ = std::fs::remove_file(tmp);
        }
    }

    res
}

#[cfg(test)]
mod folder_tests {
    use super::*;

    #[test]
    fn chromium_bookmarks_keep_folder_path() {
        let json: serde_json::Value = serde_json::from_str(r#"{"type":"folder","name":"Bar","children":[
            {"type":"url","name":"A","url":"https://a.com"},
            {"type":"folder","name":"Dev","children":[
                {"type":"folder","name":"Rust","children":[{"type":"url","name":"R","url":"https://r.rs"}]},
                {"type":"url","name":"js","url":"javascript:alert(1)"}]}]}"#).unwrap();
        let mut out = vec![];
        collect_chromium_bookmarks(&json, &[], &mut out);
        assert_eq!(out.len(), 2);
        assert!(out[0].folder.is_empty());
        assert_eq!(out[1].folder, vec!["Dev".to_string(), "Rust".to_string()]);
    }
}
