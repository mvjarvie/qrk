use librqbit::api::TorrentIdOrHash;
use librqbit::{AddTorrent, AddTorrentOptions, ManagedTorrent, Session, SessionOptions};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::Duration;
use tokio::runtime::Runtime;
use tokio::sync::OnceCell;

pub struct TorrentProgress {
    pub id: u64,
    pub name: Option<String>,
    pub downloaded: u64,
    pub total: u64,
    pub speed_bps: u64,
    pub peers: u32,
}

struct ActiveTorrent {
    handle: Arc<ManagedTorrent>,
    cancelled: Arc<AtomicBool>,
}

struct TorrentEngine {
    rt: Runtime,
    session: OnceCell<Arc<Session>>,
    active: Mutex<HashMap<u64, ActiveTorrent>>,
}

static ENGINE: OnceLock<TorrentEngine> = OnceLock::new();

fn engine() -> &'static TorrentEngine {
    ENGINE.get_or_init(|| {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("Failed to start torrent runtime");
        TorrentEngine {
            rt,
            session: OnceCell::new(),
            active: Mutex::new(HashMap::new()),
        }
    })
}

pub fn pause_torrent(id: u64) -> bool {
    let Some(eng) = ENGINE.get() else { return false };
    let handle = eng
        .active
        .lock()
        .ok()
        .and_then(|m| m.get(&id).map(|t| t.handle.clone()));
    let Some(handle) = handle else { return false };
    if let Some(session) = eng.session.get().cloned() {
        eng.rt.spawn(async move {
            let _ = session.pause(&handle).await;
        });
        return true;
    }
    false
}

pub fn resume_torrent(id: u64) -> bool {
    let Some(eng) = ENGINE.get() else { return false };
    let handle = eng
        .active
        .lock()
        .ok()
        .and_then(|m| m.get(&id).map(|t| t.handle.clone()));
    let Some(handle) = handle else { return false };
    if let Some(session) = eng.session.get().cloned() {
        eng.rt.spawn(async move {
            let _ = session.unpause(&handle).await;
        });
        return true;
    }
    false
}

pub fn cancel_torrent(id: u64) -> bool {
    let Some(eng) = ENGINE.get() else { return false };
    let entry = eng.active.lock().ok().and_then(|mut m| m.remove(&id));
    let Some(entry) = entry else { return false };
    entry.cancelled.store(true, Ordering::Relaxed);
    if let Some(session) = eng.session.get().cloned() {
        let tid = entry.handle.id();
        eng.rt.spawn(async move {
            let _ = session.delete(TorrentIdOrHash::Id(tid), false).await;
        });
        return true;
    }
    false
}

pub fn is_magnet(input: &str) -> bool {
    input.trim().to_ascii_lowercase().starts_with("magnet:?")
}

pub fn is_torrent_source(input: &str) -> bool {
    let s = input.trim();
    if is_magnet(s) {
        return true;
    }
    let lower = s.to_ascii_lowercase();
    let clean = lower
        .split('?')
        .next()
        .unwrap_or(&lower)
        .split('#')
        .next()
        .unwrap_or(&lower);
    clean.ends_with(".torrent")
}

pub fn looks_like_torrent_file(path: &Path) -> bool {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("torrent"))
        .unwrap_or(false)
    {
        return true;
    }
    if let Ok(mut f) = std::fs::File::open(path) {
        let mut head = [0u8; 16];
        if let Ok(n) = f.read(&mut head) {
            let slice = &head[..n];
            if slice.starts_with(b"d8:announce") || slice.starts_with(b"d4:info") {
                return true;
            }
        }
    }
    false
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn infer_torrent_name(source: &str) -> String {
    let s = source.trim();
    if is_magnet(s) {
        if let Some(q) = s.split_once('?').map(|x| x.1) {
            for part in q.split('&') {
                if let Some(val) = part.strip_prefix("dn=") {
                    let name = percent_decode(val).trim().to_string();
                    if !name.is_empty() {
                        return name;
                    }
                }
            }
        }
        return "Magnet torrent".into();
    }
    Path::new(s)
        .file_stem()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "Torrent".into())
}

fn fetch_torrent_url_bytes(url: &str) -> Result<Vec<u8>, String> {
    let resp = ureq::get(url)
        .set(
            "User-Agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        )
        .timeout(Duration::from_secs(20))
        .call()
        .map_err(|e| format!("HTTP .torrent: {e}"))?;
    let mut bytes = Vec::new();
    resp.into_reader()
        .take(16 * 1024 * 1024)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Leer .torrent: {e}"))?;
    if bytes.is_empty() || bytes[0] != b'd' {
        return Err("El enlace no devolvió un archivo .torrent válido".into());
    }
    Ok(bytes)
}

pub fn start_torrent<F, D>(
    id: u64,
    source: String,
    output_dir: PathBuf,
    on_progress: F,
    on_done: D,
) where
    F: Fn(TorrentProgress) + Send + Sync + 'static,
    D: Fn(u64, bool, Option<String>) + Send + Sync + 'static,
{
    let eng = engine();
    let default_dir = output_dir.clone();
    eng.rt.spawn(async move {
        let _ = std::fs::create_dir_all(&output_dir);

        let session_res = eng
            .session
            .get_or_try_init(|| async move {
                Session::new_with_opts(default_dir, SessionOptions::default()).await
            })
            .await;

        let session = match session_res {
            Ok(s) => s,
            Err(e) => {
                on_done(id, false, Some(format!("Sesión torrent: {e}")));
                return;
            }
        };

        let add_req = if is_magnet(&source) {
            AddTorrent::from_url(source)
        } else if source.starts_with("http://") || source.starts_with("https://") {
            let url_clone = source.clone();
            match tokio::task::spawn_blocking(move || fetch_torrent_url_bytes(&url_clone)).await {
                Ok(Ok(bytes)) => AddTorrent::from_bytes(bytes),
                Ok(Err(e)) => {
                    on_done(id, false, Some(e));
                    return;
                }
                Err(e) => {
                    on_done(id, false, Some(e.to_string()));
                    return;
                }
            }
        } else {
            match std::fs::read(&source) {
                Ok(bytes) => {
                    if bytes.is_empty() || bytes[0] != b'd' {
                        on_done(
                            id,
                            false,
                            Some("El archivo no es un .torrent válido".into()),
                        );
                        return;
                    }
                    AddTorrent::from_bytes(bytes)
                }
                Err(e) => {
                    on_done(id, false, Some(format!("No se pudo leer .torrent: {e}")));
                    return;
                }
            }
        };

        let opts = AddTorrentOptions {
            overwrite: true,
            output_folder: Some(output_dir.to_string_lossy().into_owned()),
            ..Default::default()
        };

        let resp = match session.add_torrent(add_req, Some(opts)).await {
            Ok(r) => r,
            Err(e) => {
                on_done(id, false, Some(format!("Torrent: {e}")));
                return;
            }
        };

        let Some(handle) = resp.into_handle() else {
            on_done(id, false, Some("No se pudo iniciar el torrent".into()));
            return;
        };

        let cancelled = Arc::new(AtomicBool::new(false));
        if let Ok(mut map) = eng.active.lock() {
            map.insert(
                id,
                ActiveTorrent {
                    handle: handle.clone(),
                    cancelled: cancelled.clone(),
                },
            );
        }

        let mut ticker = tokio::time::interval(Duration::from_millis(500));
        loop {
            ticker.tick().await;
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            let stats = handle.stats();
            let (speed_bps, peers) = stats
                .live
                .as_ref()
                .map(|l| {
                    (
                        l.download_speed.as_bytes(),
                        l.snapshot.peer_stats.live as u32,
                    )
                })
                .unwrap_or((0, 0));

            on_progress(TorrentProgress {
                id,
                name: handle.name(),
                downloaded: stats.progress_bytes,
                total: stats.total_bytes,
                speed_bps,
                peers,
            });

            if stats.finished {
                let _ = handle.with_metadata(|m| {
                    for f in &m.file_infos {
                        crate::downloader::mark_from_internet(&output_dir.join(&f.relative_filename));
                    }
                });
                if let Ok(mut map) = eng.active.lock() {
                    map.remove(&id);
                }
                on_done(id, true, None);
                return;
            }
            if let Some(err) = stats.error {
                if let Ok(mut map) = eng.active.lock() {
                    map.remove(&id);
                }
                on_done(id, false, Some(err));
                return;
            }
        }
    });
}
