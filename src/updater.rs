//! Auto-update from GitHub releases. The state is a static the UI reads through `push_ui_state`.
//! Flow: check -> (auto) download + SHA-256 check -> "ready" tab in the bar -> click -> installer runs silently, Qrk reopens.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

const REPO: &str = "mvjarvie/qrk";
const ASSET: &str = "Qrk-Setup.exe";
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");

#[derive(Default)]
struct Inner {
    status: &'static str, // "" | checking | available | downloading | ready
    version: String,
    notes: String,
    url: String,
    size: u64,
    sha256: String,
    installer: Option<PathBuf>,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    auto: bool,
    seen: String,
    notes_ver: String,
    notes: String,
}

impl Default for Saved {
    fn default() -> Self {
        Saved { auto: true, seen: String::new(), notes_ver: String::new(), notes: String::new() }
    }
}

static STATE: Mutex<Inner> = Mutex::new(Inner {
    status: "",
    version: String::new(),
    notes: String::new(),
    url: String::new(),
    size: 0,
    sha256: String::new(),
    installer: None,
});

#[derive(Serialize)]
pub struct Snapshot {
    pub status: &'static str,
    pub version: String,
    pub current: &'static str,
    pub auto: bool,
}

fn saved_path() -> Option<PathBuf> {
    crate::data_dir().map(|d| d.join("update.json"))
}

fn load() -> Saved {
    saved_path().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn store(s: &Saved) {
    if let (Some(p), Ok(j)) = (saved_path(), serde_json::to_string(s)) {
        let _ = std::fs::write(p, j);
    }
}

pub fn snapshot() -> Snapshot {
    let s = STATE.lock().unwrap();
    Snapshot { status: s.status, version: s.version.clone(), current: CURRENT, auto: load().auto }
}

pub fn set_auto(on: bool) {
    let mut s = load();
    s.auto = on;
    store(&s);
}

fn ver_tuple(v: &str) -> Vec<u64> {
    // Cargo only takes three numbers, so a same-version rebuild is "0.2.3+1" here and "v0.2.3.1" as release tag
    v.trim().trim_start_matches('v').split(['.', '+']).map(|p| p.parse().unwrap_or(0)).collect()
}

fn set_status(status: &'static str) {
    STATE.lock().unwrap().status = status;
}

/// Look for a newer release; with auto-update on, also download it.
fn check(auto: bool) -> Result<(), String> {
    let rel: serde_json::Value = ureq::get(&format!("https://api.github.com/repos/{REPO}/releases/latest"))
        .set("User-Agent", "Qrk-updater")
        .set("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(20))
        .call()
        .map_err(|e| e.to_string())?
        .into_string()
        .map_err(|e| e.to_string())
        .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))?;
    let tag = rel["tag_name"].as_str().ok_or("sin tag")?;
    if ver_tuple(tag) <= ver_tuple(CURRENT) {
        set_status("");
        return Ok(());
    }
    let asset = rel["assets"].as_array().and_then(|a| a.iter().find(|x| x["name"] == ASSET)).ok_or("la release no trae el instalador")?;
    let url = asset["browser_download_url"].as_str().unwrap_or_default().to_string();
    // only ever fetch from this repo's releases
    if !url.starts_with(&format!("https://github.com/{REPO}/releases/download/")) {
        return Err("URL de descarga inesperada".into());
    }
    let sha = asset["digest"].as_str().unwrap_or_default().trim_start_matches("sha256:").to_ascii_lowercase();
    if sha.len() != 64 {
        return Err("la release no publica el SHA-256 del instalador".into());
    }
    let version = tag.trim_start_matches('v').to_string();
    let notes = rel["body"].as_str().unwrap_or_default().to_string();
    {
        let mut s = STATE.lock().unwrap();
        if s.status == "ready" && s.version == version {
            return Ok(());
        }
        s.version = version;
        s.notes = notes;
        s.url = url;
        s.size = asset["size"].as_u64().unwrap_or(0);
        s.sha256 = sha;
        s.status = "available";
    }
    if auto { download() } else { Ok(()) }
}

fn download() -> Result<(), String> {
    let (url, size, sha, version, notes) = {
        let mut s = STATE.lock().unwrap();
        if s.status == "downloading" {
            return Ok(());
        }
        s.status = "downloading";
        (s.url.clone(), s.size, s.sha256.clone(), s.version.clone(), s.notes.clone())
    };
    let dir = std::env::temp_dir().join("qrk-update");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let part = dir.join(format!("Qrk-Setup-{version}.part"));
    let done = dir.join(format!("Qrk-Setup-{version}.exe"));
    let res = (|| -> Result<(), String> {
        let resp = ureq::get(&url).set("User-Agent", "Qrk-updater").timeout(Duration::from_secs(600)).call().map_err(|e| e.to_string())?;
        let mut r = resp.into_reader();
        let mut f = std::fs::File::create(&part).map_err(|e| e.to_string())?;
        let mut h = Sha256::new();
        let (mut buf, mut total) = (vec![0u8; 64 * 1024], 0u64);
        loop {
            let n = r.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
            f.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            total += n as u64;
        }
        drop(f);
        let got: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        if (size != 0 && total != size) || got != sha {
            return Err("el instalador descargado no coincide con su SHA-256".into());
        }
        std::fs::rename(&part, &done).map_err(|e| e.to_string())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&part);
        set_status("available");
        return res;
    }
    let mut sv = load();
    sv.notes_ver = version;
    sv.notes = notes;
    store(&sv);
    let mut s = STATE.lock().unwrap();
    s.installer = Some(done);
    s.status = "ready";
    Ok(())
}

fn run(f: impl FnOnce() -> Result<(), String>, notify: &(dyn Fn() + Send + Sync)) {
    if let Err(e) = f() {
        eprintln!("qrk update: {e}");
        let mut st = STATE.lock().unwrap();
        if st.status == "checking" {
            st.status = ""; // a failed check shows nothing; the next one retries
        }
    }
    notify();
}

/// Checks 25 s after launch and then every 6 h. `notify` tells the UI the state changed.
pub fn start(notify: impl Fn() + Send + Sync + 'static) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(25));
        loop {
            if STATE.lock().unwrap().status != "ready" {
                run(|| check(load().auto), &notify);
            }
            std::thread::sleep(Duration::from_secs(6 * 3600));
        }
    });
}

/// Manual "check now" (also used when auto-update is off).
pub fn check_now(notify: impl Fn() + Send + Sync + 'static) {
    set_status("checking");
    notify();
    std::thread::spawn(move || run(|| check(false), &notify));
}

pub fn download_now(notify: impl Fn() + Send + Sync + 'static) {
    std::thread::spawn(move || {
        notify();
        run(download, &notify)
    });
}

/// Launches the installer detached (after this process exits) and reopens Qrk. The caller must exit right after.
pub fn apply() -> Result<(), String> {
    let setup = STATE.lock().unwrap().installer.clone().ok_or("no hay actualización lista")?;
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let line = format!(
            "/C ping -n 3 127.0.0.1 >nul & start /wait \"\" \"{}\" /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /CLOSEAPPLICATIONS & start \"\" \"{}\"",
            setup.display(),
            exe.display()
        );
        // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
        std::process::Command::new("cmd").raw_arg(line).creation_flags(0x0800_0000 | 0x0000_0200).spawn().map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = setup;
        Err("solo disponible en Windows".into())
    }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// After an update: the changes page for this version, once. First run of the feature just records the version.
pub fn take_changelog() -> Option<String> {
    let mut sv = load();
    if sv.seen == CURRENT {
        return None;
    }
    let first = sv.seen.is_empty();
    sv.seen = CURRENT.to_string();
    let notes = (ver_tuple(&sv.notes_ver) == ver_tuple(CURRENT)).then(|| sv.notes.clone());
    store(&sv);
    if first {
        return None;
    }
    let mut body = String::new();
    let mut list = false;
    for line in notes.unwrap_or_else(|| "Sin notas para esta versión.".into()).lines() {
        let t = line.trim();
        let item = t.strip_prefix("- ").or_else(|| t.strip_prefix("* "));
        if item.is_none() && list {
            body.push_str("</ul>");
            list = false;
        }
        if let Some(i) = item {
            if !list {
                body.push_str("<ul>");
                list = true;
            }
            body.push_str(&format!("<li>{}</li>", esc(i)));
        } else if t.starts_with('#') || t.ends_with(':') {
            body.push_str(&format!("<h2>{}</h2>", esc(t.trim_start_matches('#').trim_end_matches(':').trim())));
        } else if !t.is_empty() {
            body.push_str(&format!("<p>{}</p>", esc(t)));
        }
    }
    if list {
        body.push_str("</ul>");
    }
    let html = format!(
        "<!doctype html><meta charset=utf-8><title>Qrk {CURRENT}: novedades</title><style>\
         :root{{color-scheme:light dark}}body{{font:15px/1.6 system-ui,sans-serif;max-width:640px;margin:48px auto;padding:0 20px}}\
         h1{{font-size:26px;margin:0 0 4px}}h1+p{{opacity:.6;margin:0 0 24px}}h2{{font-size:17px;margin:26px 0 6px}}\
         ul{{padding-left:20px;margin:0}}li{{margin:4px 0}}</style>\
         <h1>Qrk se ha actualizado</h1><p>Versión {CURRENT}</p>{body}"
    );
    let dir = std::env::temp_dir().join("qrk-update");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(format!("novedades-{CURRENT}.html"));
    std::fs::write(&path, html).ok()?;
    Some(format!("file:///{}", path.to_string_lossy().replace('\\', "/")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_numerically() {
        assert!(ver_tuple("v0.10.0") > ver_tuple("0.9.9"));
        assert!(ver_tuple("0.2.0") <= ver_tuple("0.2.0"));
        assert!(ver_tuple("v0.2.3.1") > ver_tuple("0.2.3"));
        assert_eq!(ver_tuple("v0.2.3.1"), ver_tuple("0.2.3+1"));
    }
}
