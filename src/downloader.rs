use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::{Duration, Instant};

const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Debug, Clone, Default)]
pub struct DownloadAuth {
    pub cookies: Option<String>,
    pub referer: Option<String>,
}

struct HttpControl {
    paused: AtomicBool,
    cancelled: AtomicBool,
}

static HTTP_CONTROLS: OnceLock<Mutex<HashMap<u64, Arc<HttpControl>>>> = OnceLock::new();

fn http_controls() -> &'static Mutex<HashMap<u64, Arc<HttpControl>>> {
    HTTP_CONTROLS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn pause_http(id: u64) -> bool {
    if let Ok(map) = http_controls().lock() {
        if let Some(c) = map.get(&id) {
            c.paused.store(true, Ordering::Relaxed);
            return true;
        }
    }
    false
}

pub fn resume_http(id: u64) -> bool {
    if let Ok(map) = http_controls().lock() {
        if let Some(c) = map.get(&id) {
            c.paused.store(false, Ordering::Relaxed);
            return true;
        }
    }
    false
}

pub fn cancel_http(id: u64) -> bool {
    if let Ok(mut map) = http_controls().lock() {
        if let Some(c) = map.remove(&id) {
            c.cancelled.store(true, Ordering::Relaxed);
            return true;
        }
    }
    false
}

#[cfg(target_os = "windows")]
use std::os::windows::fs::FileExt;
#[cfg(unix)]
use std::os::unix::fs::FileExt;

pub struct DownloadProgress {
    pub id: u64,
    pub downloaded: u64,
    pub total: u64,
    pub speed_bps: u64,
    pub connections: u32,
}

fn write_at_offset(file: &File, buf: &[u8], offset: u64) -> std::io::Result<()> {
    let mut written = 0usize;
    while written < buf.len() {
        #[cfg(target_os = "windows")]
        let n = file.seek_write(&buf[written..], offset + written as u64)?;
        #[cfg(unix)]
        let n = file.write_at(&buf[written..], offset + written as u64)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write chunk",
            ));
        }
        written += n;
    }
    Ok(())
}

fn apply_auth(mut req: ureq::Request, auth: &DownloadAuth, with_cookies: bool) -> ureq::Request {
    req = req.set("User-Agent", BROWSER_UA);
    if let Some(ref c) = auth.cookies {
        if with_cookies && !c.is_empty() {
            req = req.set("Cookie", c);
        }
    }
    if let Some(ref r) = auth.referer {
        if with_cookies && (r.starts_with("http://") || r.starts_with("https://")) {
            req = req.set("Referer", r);
        }
    }
    req
}

/// GET that follows redirects by hand: cookies and referer go only to the host they were taken for.
fn fetch(url: &str, auth: &DownloadAuth, range: Option<&str>, timeout: Duration) -> Result<ureq::Response, String> {
    let agent = ureq::AgentBuilder::new().redirects(0).build();
    let origin_host = crate::features::host_of(url);
    let mut cur = url.to_string();
    for _ in 0..5 {
        let same_host = crate::features::host_of(&cur) == origin_host;
        let mut req = apply_auth(agent.get(&cur), auth, same_host).timeout(timeout);
        if let Some(r) = range {
            req = req.set("Range", r);
        }
        let resp = req.call().map_err(|e| e.to_string())?;
        if !(300..400).contains(&resp.status()) {
            return Ok(resp);
        }
        let loc = resp.header("Location").ok_or("redirect sin Location")?;
        let next = if loc.contains("://") {
            loc.to_string()
        } else {
            let base = cur.split(['?', '#']).next().unwrap_or(&cur);
            let root = base.splitn(4, '/').take(3).collect::<Vec<_>>().join("/");
            if loc.starts_with('/') { format!("{root}{loc}") } else { format!("{}/{loc}", base.rsplit_once('/').map_or(base, |x| x.0)) }
        };
        if !next.starts_with("http://") && !next.starts_with("https://") {
            return Err("redirect a un esquema no permitido".into());
        }
        cur = next;
    }
    Err("demasiadas redirecciones".into())
}

fn probe_url(url: &str, auth: &DownloadAuth) -> Option<(u64, bool)> {
    let resp = fetch(url, auth, Some("bytes=0-0"), Duration::from_secs(12)).ok()?;
    let status = resp.status();
    if status == 206 {
        if let Some(cr) = resp.header("Content-Range") {
            if let Some(total_str) = cr.rsplit('/').next() {
                if let Ok(total) = total_str.parse::<u64>() {
                    return Some((total, true));
                }
            }
        }
    }
    if status == 200 {
        let len = resp
            .header("Content-Length")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let accepts = resp
            .header("Accept-Ranges")
            .map(|s| s.eq_ignore_ascii_case("bytes"))
            .unwrap_or(false);
        return Some((len, accepts && len > 0));
    }
    None
}

pub fn infer_filename(url: &str) -> String {
    let cleaned = url.split('?').next().unwrap_or(url).split('#').next().unwrap_or(url);
    let last = cleaned.rsplit('/').next().unwrap_or("").trim();
    if last.is_empty() || !last.contains('.') {
        "descarga.bin".to_string()
    } else {
        last.chars()
            .map(|c| match c {
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
                _ => c,
            })
            .collect()
    }
}

/// Native multi-connection chunked HTTP Range download accelerator (with WebView2 cookies & single-stream fallback).
pub fn download_accelerated<F>(
    id: u64,
    url: String,
    target_path: PathBuf,
    max_connections: u32,
    auth: DownloadAuth,
    on_progress: F,
) -> Result<(), String>
where
    F: Fn(DownloadProgress) + Send + Sync + 'static,
{
    if url.to_ascii_lowercase().contains(".invalid/") || url.to_ascii_lowercase().ends_with(".invalid") {
        return Err("URL de descarga interna no válida".into());
    }
    if let Some(parent) = target_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // Fallback gracefully to a 1-connection authenticated GET when a server rejects Range probes
    let (probed_total, supports_range) = probe_url(&url, &auth).unwrap_or((0, false));
    let conns = if supports_range && probed_total >= 512 * 1024 {
        max_connections.clamp(1, 16)
    } else {
        1
    };

    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&target_path)
        .map_err(|e| e.to_string())?;

    if probed_total > 0 {
        let _ = file.set_len(probed_total);
    }

    let file = Arc::new(file);
    let total_atomic = Arc::new(AtomicU64::new(probed_total));
    let downloaded = Arc::new(AtomicU64::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let ctrl = Arc::new(HttpControl {
        paused: AtomicBool::new(false),
        cancelled: AtomicBool::new(false),
    });
    if let Ok(mut map) = http_controls().lock() {
        map.insert(id, ctrl.clone());
    }
    let on_progress = Arc::new(on_progress);

    // Progress reporter thread (5 Hz)
    let p_dl = downloaded.clone();
    let p_tot = total_atomic.clone();
    let p_done = done.clone();
    let p_ctrl = ctrl.clone();
    let p_cb = on_progress.clone();
    let reporter = std::thread::spawn(move || {
        let start = Instant::now();
        while !p_done.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(200));
            if p_ctrl.cancelled.load(Ordering::Relaxed) {
                break;
            }
            let cur = p_dl.load(Ordering::Relaxed);
            let tot = p_tot.load(Ordering::Relaxed);
            let secs = start.elapsed().as_secs_f64().max(0.05);
            let speed = if p_ctrl.paused.load(Ordering::Relaxed) {
                0
            } else {
                (cur as f64 / secs) as u64
            };
            p_cb(DownloadProgress {
                id,
                downloaded: cur,
                total: tot,
                speed_bps: speed,
                connections: conns,
            });
        }
    });

    if conns == 1 {
        let resp = match fetch(&url, &auth, None, Duration::from_secs(60)) {
            Ok(r) => r,
            Err(e) => {
                done.store(true, Ordering::Relaxed);
                let _ = reporter.join();
                if let Ok(mut map) = http_controls().lock() {
                    map.remove(&id);
                }
                drop(file);
                let _ = std::fs::remove_file(&target_path);
                return Err(e);
            }
        };
        if total_atomic.load(Ordering::Relaxed) == 0 {
            if let Some(cl) = resp
                .header("Content-Length")
                .and_then(|s| s.parse::<u64>().ok())
            {
                total_atomic.store(cl, Ordering::Relaxed);
            }
        }
        let mut reader = resp.into_reader();
        let mut buf = vec![0u8; 64 * 1024];
        let mut offset = 0u64;
        loop {
            if ctrl.cancelled.load(Ordering::Relaxed) {
                break;
            }
            while ctrl.paused.load(Ordering::Relaxed) {
                if ctrl.cancelled.load(Ordering::Relaxed) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(120));
            }
            if ctrl.cancelled.load(Ordering::Relaxed) {
                break;
            }
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    write_at_offset(&file, &buf[..n], offset).map_err(|e| e.to_string())?;
                    offset += n as u64;
                    downloaded.fetch_add(n as u64, Ordering::Relaxed);
                }
                Err(e) => {
                    done.store(true, Ordering::Relaxed);
                    let _ = reporter.join();
                    if let Ok(mut map) = http_controls().lock() {
                        map.remove(&id);
                    }
                    return Err(e.to_string());
                }
            }
        }
    } else {
        let total = probed_total;
        let chunk_size = (total + conns as u64 - 1) / conns as u64;
        let mut handles = Vec::with_capacity(conns as usize);

        for i in 0..conns as u64 {
            let start = i * chunk_size;
            if start >= total {
                break;
            }
            let end = ((i + 1) * chunk_size - 1).min(total - 1);
            let u = url.clone();
            let f = file.clone();
            let dl = downloaded.clone();
            let fl = failed.clone();
            let c = ctrl.clone();
            let a = auth.clone();

            handles.push(std::thread::spawn(move || {
                let range_hdr = format!("bytes={start}-{end}");
                let resp = match fetch(&u, &a, Some(&range_hdr), Duration::from_secs(60)) {
                    Ok(r) => r,
                    Err(_) => {
                        fl.store(true, Ordering::Relaxed);
                        return;
                    }
                };
                let mut reader = resp.into_reader();
                let mut buf = vec![0u8; 64 * 1024];
                let mut pos = start;
                let max_bytes = end - start + 1;
                let mut read_total = 0u64;
                while read_total < max_bytes {
                    if fl.load(Ordering::Relaxed) || c.cancelled.load(Ordering::Relaxed) {
                        return;
                    }
                    while c.paused.load(Ordering::Relaxed) {
                        if c.cancelled.load(Ordering::Relaxed) || fl.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(120));
                    }
                    let want = ((max_bytes - read_total) as usize).min(buf.len());
                    match reader.read(&mut buf[..want]) {
                        Ok(0) => break,
                        Ok(n) => {
                            if write_at_offset(&f, &buf[..n], pos).is_err() {
                                fl.store(true, Ordering::Relaxed);
                                return;
                            }
                            pos += n as u64;
                            read_total += n as u64;
                            dl.fetch_add(n as u64, Ordering::Relaxed);
                        }
                        Err(_) => {
                            fl.store(true, Ordering::Relaxed);
                            return;
                        }
                    }
                }
            }));
        }

        for h in handles {
            let _ = h.join();
        }
    }

    done.store(true, Ordering::Relaxed);
    let _ = reporter.join();
    if let Ok(mut map) = http_controls().lock() {
        map.remove(&id);
    }

    if ctrl.cancelled.load(Ordering::Relaxed) {
        drop(file);
        let _ = std::fs::remove_file(&target_path);
        return Err("Cancelada".into());
    }

    if failed.load(Ordering::Relaxed) {
        drop(file);
        let _ = std::fs::remove_file(&target_path);
        return Err("chunk_failed".into());
    }

    let final_bytes = downloaded.load(Ordering::Relaxed);
    let final_total = total_atomic.load(Ordering::Relaxed).max(final_bytes);
    mark_from_internet(&target_path);
    on_progress(DownloadProgress {
        id,
        downloaded: final_bytes,
        total: final_total,
        speed_bps: 0,
        connections: conns,
    });
    Ok(())
}

/// "This came from the internet": what makes Windows ask before running it. Best effort (NTFS only).
pub fn mark_from_internet(path: &Path) {
    #[cfg(target_os = "windows")]
    {
        let mut ads = path.as_os_str().to_owned();
        ads.push(":Zone.Identifier");
        if path.is_file() {
            let _ = std::fs::write(ads, "[ZoneTransfer]\r\nZoneId=3\r\n");
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = path;
}

pub fn unique_target_path(dir: &Path, filename: &str) -> PathBuf {
    let base = dir.join(filename);
    if !base.exists() {
        return base;
    }
    let stem = base.file_stem().and_then(|s| s.to_str()).unwrap_or("descarga");
    let ext = base.extension().and_then(|s| s.to_str()).unwrap_or("");
    for i in 1..1000 {
        let name = if ext.is_empty() {
            format!("{stem} ({i})")
        } else {
            format!("{stem} ({i}).{ext}")
        } ;
        let p = dir.join(name);
        if !p.exists() {
            return p;
        }
    }
    base
}

#[cfg(all(test, target_os = "windows"))]
mod motw_tests {
    #[test]
    fn downloaded_files_are_marked_as_from_the_internet() {
        let p = std::env::temp_dir().join(format!("qrk_motw_{}.bin", std::process::id()));
        std::fs::write(&p, b"x").unwrap();
        super::mark_from_internet(&p);
        let mut ads = p.as_os_str().to_owned();
        ads.push(":Zone.Identifier");
        assert!(std::fs::read_to_string(ads).unwrap().contains("ZoneId=3"));
        let _ = std::fs::remove_file(p);
    }
}
