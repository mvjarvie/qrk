use adblock::lists::{FilterSet, ParseOptions};
use adblock::request::Request;
use adblock::Engine;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, SystemTime};

const FILTER_LIST_URLS: &[&str] = &[
    "https://easylist.to/easylist/easylist.txt",
    "https://easylist.to/easylist/easyprivacy.txt",
    "https://pgl.yoyo.org/adservers/serverlist.php?hostformat=adblockplus&showintro=1&mimetype=plaintext",
];

// Built-in core rules active immediately on cold start before EasyList finishes downloading,
// plus Nivel 1 zero-breakage telemetry, error-reporting and ad-pixel blocks.
const BUILTIN_RULES: &str = r#"
||doubleclick.net^
||googlesyndication.com^
||googleadservices.com^
||adservice.google.com^
||pagead2.googlesyndication.com^
||securepubads.g.doubleclick.net^
||imasdk.googleapis.com^
||youtube.com/pagead/*
||youtube.com/api/stats/ads*
! The player's own telemetry (qoe, atr, log_event, ptracking...) stays open: YouTube reads failures there as an ad blocker
||youtube.com/get_midroll_*
||play.google.com/log*
||google.com/gen_204*
||events.redditmedia.com^
||alb.reddit.com^
||w3-reporting.reddit.com^
||error-tracking.reddit.com^
||api.github.com/_private/browser/stats*
||collector.github.com^
||spade.twitch.tv^
||client-event-reporter.twitch.tv^
||countess.twitch.tv^
||science.twitch.tv^
||google-analytics.com^
||googletagmanager.com^
||amazon-adsystem.com^
||adnxs.com^
||taboola.com^
||outbrain.com^
||criteo.com^
||criteo.net^
||pubmatic.com^
||rubiconproject.com^
||openx.net^
||scorecardresearch.com^
||quantserve.com^
||hotjar.com^
||mixpanel.com^
||segment.io^
||ads.twitter.com^
||ads.yahoo.com^
||moatads.com^
||casalemedia.com^
||serving-sys.com^
||2mdn.net^
||sentry.io^$third-party
||ingest.sentry.io^$third-party
||browser-intake-datadoghq.com^$third-party
||js-agent.newrelic.com^$third-party
||bam.nr-data.net^$third-party
||clarity.ms^$third-party
||fullstory.com^$third-party
||bugsnag.com^$third-party
||amplitude.com^$third-party
||snowplowanalytics.com^$third-party
||braze.com^$third-party
||onesignal.com^$third-party
||permutive.com^$third-party
||chartbeat.com^$third-party
||chartbeat.net^$third-party
||parsely.com^$third-party
||p1.parsely.com^$third-party
||sail-horizon.com^$third-party
||static.ads-twitter.com^$third-party
||analytics.tiktok.com^$third-party
||sb.scorecardresearch.com^$third-party
||tags.tiqcdn.com^$third-party
||assets.adobedtm.com^$third-party
||logx.optimizely.com^$third-party
||cdn.segment.com^$third-party
||api.segment.io^$third-party
||heapanalytics.com^$third-party
||cloudflareinsights.com^$third-party
||px.ads.linkedin.com^$third-party
||snap.licdn.com^$third-party
||bat.bing.com^$third-party
||s.yimg.com/wi/ytc.js*
||t.co/i/adsct*
||tr.snapchat.com^$third-party
||sc-static.net/scevent*
"#;

const CACHE_SLOTS: usize = 4096;
const ZERO_ATOM: AtomicU64 = AtomicU64::new(0);
const SNAPSHOT_MAGIC: &[u8; 8] = b"QRKADB01";

static ENABLED: AtomicBool = AtomicBool::new(true);
static BLOCKED_COUNT: AtomicU64 = AtomicU64::new(0);
static ENGINE_GEN: AtomicU64 = AtomicU64::new(1);
static DECISION_CACHE: [AtomicU64; CACHE_SLOTS] = [ZERO_ATOM; CACHE_SLOTS];
static ENGINE: OnceLock<RwLock<Engine>> = OnceLock::new();

fn fnv1a_step(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn mix64(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

fn rules_signature() -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    h = fnv1a_step(h, BUILTIN_RULES.as_bytes());
    for u in FILTER_LIST_URLS {
        h = fnv1a_step(h, u.as_bytes());
    }
    mix64(h)
}

fn extract_host(url: &str) -> &str {
    let after_scheme = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    authority.rsplit('@').next().unwrap_or(authority)
}

fn cache_key(gen: u64, req_type: &str, source_host: &str, url: &str) -> (usize, u64) {
    let url_clean = url.split('#').next().unwrap_or(url);
    let mut h = fnv1a_step(0xcbf29ce484222325 ^ gen, req_type.as_bytes());
    h = fnv1a_step(h, &[0xff]);
    h = fnv1a_step(h, source_host.as_bytes());
    h = fnv1a_step(h, &[0xff]);
    h = fnv1a_step(h, url_clean.as_bytes());
    let mixed = mix64(h);
    let idx = (mixed as usize) & (CACHE_SLOTS - 1);
    // Bit 62 set guarantees tag != 0, so empty slots (0) never collide.
    let tag = (mixed >> 2) | (1u64 << 62);
    (idx, tag)
}

fn build_engine(extra_rules: Option<&str>) -> Engine {
    let mut filter_set = FilterSet::new(false);
    filter_set.add_filter_list(BUILTIN_RULES.to_string(), ParseOptions::default());
    if let Some(rules) = extra_rules {
        filter_set.add_filter_list(rules.to_string(), ParseOptions::default());
    }
    Engine::new_with_filter_set(filter_set)
}

fn serialize_snapshot(eng: &Engine) -> Vec<u8> {
    let raw = eng.serialize();
    let mut out = Vec::with_capacity(16 + raw.len());
    out.extend_from_slice(SNAPSHOT_MAGIC);
    out.extend_from_slice(&rules_signature().to_le_bytes());
    out.extend_from_slice(&raw);
    out
}

fn deserialize_snapshot(bytes: &[u8]) -> Option<Engine> {
    if bytes.len() <= 16 || &bytes[0..8] != SNAPSHOT_MAGIC {
        return None;
    }
    let sig = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
    if sig != rules_signature() {
        return None;
    }
    let mut eng = Engine::default();
    eng.deserialize(&bytes[16..]).ok()?;
    Some(eng)
}

fn save_snapshot_atomic(path: &PathBuf, eng: &Engine) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("dat.tmp");
    if std::fs::write(&tmp, serialize_snapshot(eng)).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

fn swap_engine(eng: Engine) {
    if let Ok(mut guard) = engine().write() {
        *guard = eng;
        ENGINE_GEN.fetch_add(1, Ordering::Relaxed);
    }
}

fn engine() -> &'static RwLock<Engine> {
    ENGINE.get_or_init(|| RwLock::new(build_engine(None)))
}

pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

pub fn blocked_count() -> u64 {
    BLOCKED_COUNT.load(Ordering::Relaxed)
}

fn is_fresh(path: &PathBuf, max_age: Duration) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < max_age)
}

pub fn init_background(cache_dir: Option<PathBuf>, enabled: bool) {
    set_enabled(enabled);

    if let Some(d) = &cache_dir {
        load_allow(d.join("adblock_allow.json"));
    }

    let snap_path = cache_dir.as_ref().map(|d| d.join("adblock_engine.dat"));
    let txt_path = cache_dir.map(|d| d.join("adblock_filters.txt"));

    // Fast cold-start path: load precompiled FlatBuffer snapshot in ~2-5ms so full EasyList/EasyPrivacy
    // rules are active before the first tab navigation starts, with zero rule-parsing CPU spike.
    let mut snap_loaded = false;
    if let Some(sp) = &snap_path {
        if let Ok(bytes) = std::fs::read(sp) {
            if let Some(eng) = deserialize_snapshot(&bytes) {
                if ENGINE.set(RwLock::new(eng)).is_err() {
                    if let Some(eng2) = deserialize_snapshot(&bytes) {
                        swap_engine(eng2);
                    }
                } else {
                    ENGINE_GEN.fetch_add(1, Ordering::Relaxed);
                }
                snap_loaded = true;
            }
        }
    }
    if !snap_loaded {
        let _ = engine(); // fallback to BUILTIN_RULES synchronously until background compile finishes
    }

    let max_age = Duration::from_secs(24 * 3600);
    std::thread::spawn(move || {
        if !snap_loaded {
            if let Some(cached) = txt_path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).filter(|t| !t.is_empty()) {
                swap_engine(build_engine(Some(&cached)));
            }
        }
        // Keeps checking while the browser stays open, not only at startup
        loop {
            if !txt_path.as_ref().is_some_and(|p| is_fresh(p, max_age)) {
                // All lists or nothing: a partial download must not replace a full one
                let all: Option<Vec<String>> = FILTER_LIST_URLS
                    .iter()
                    .map(|u| ureq::get(u).timeout(Duration::from_secs(20)).call().ok()?.into_string().ok())
                    .collect();
                if let Some(combined) = all.map(|v| v.join("\n")).filter(|t| !t.trim().is_empty()) {
                    let eng = build_engine(Some(&combined));
                    if let Some(sp) = &snap_path {
                        save_snapshot_atomic(sp, &eng);
                    }
                    swap_engine(eng);
                    if let Some(tp) = &txt_path {
                        let _ = std::fs::write(tp, combined);
                    }
                }
            }
            std::thread::sleep(Duration::from_secs(1800));
        }
    });
}

// Sites where the user chose to see ads
static ALLOW: RwLock<Vec<String>> = RwLock::new(Vec::new());
static ALLOW_PATH: OnceLock<PathBuf> = OnceLock::new();

fn load_allow(path: PathBuf) {
    if let Some(list) = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()) {
        *ALLOW.write().unwrap() = list;
    }
    let _ = ALLOW_PATH.set(path);
}

pub fn is_allowed(url: &str) -> bool {
    let list = ALLOW.read().unwrap();
    !list.is_empty() && list.contains(&crate::features::site_of(url))
}

/// Returns true when the site is now allowed to show ads.
pub fn toggle_allow(site: &str) -> bool {
    let mut list = ALLOW.write().unwrap();
    let now = !list.iter().any(|s| s == site);
    if now {
        list.push(site.to_string());
    } else {
        list.retain(|s| s != site);
    }
    if let (Some(p), Ok(json)) = (ALLOW_PATH.get(), serde_json::to_string(&*list)) {
        let _ = std::fs::write(p, json);
    }
    now
}

/// JS appended to the per-tab flags: turns the in-page blocking off on allowed sites.
pub fn allow_js() -> String {
    let json = serde_json::to_string(&*ALLOW.read().unwrap()).unwrap_or_else(|_| "[]".into());
    format!("if ({json}.some(h => location.hostname === h || location.hostname.endsWith('.' + h))) window.__qrkBlockTrackers = false;")
}

pub fn should_block(url: &str, source_url: &str, request_type: &str) -> bool {
    if !is_enabled() {
        return false;
    }
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return false;
    }
    if request_type == "ping" {
        BLOCKED_COUNT.fetch_add(1, Ordering::Relaxed);
        return true;
    }
    let src = if source_url.starts_with("http://") || source_url.starts_with("https://") {
        source_url
    } else {
        url
    };
    if is_allowed(src) {
        return false;
    }
    let gen = ENGINE_GEN.load(Ordering::Relaxed);
    let (idx, tag) = cache_key(gen, request_type, extract_host(src), url);
    let cached = DECISION_CACHE[idx].load(Ordering::Relaxed);
    if (cached >> 1) == tag {
        let blocked = (cached & 1) != 0;
        if blocked {
            BLOCKED_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        return blocked;
    }

    let Ok(req) = Request::new(url, src, request_type, "GET") else {
        return false;
    };
    let Ok(guard) = engine().read() else {
        return false;
    };
    let res = guard.check_network_request(&req);
    let blocked = res.filter.is_some() && res.exception.is_none();
    drop(guard);

    DECISION_CACHE[idx].store((tag << 1) | (blocked as u64), Ordering::Relaxed);
    if blocked {
        BLOCKED_COUNT.fetch_add(1, Ordering::Relaxed);
    }
    blocked
}

#[cfg(target_os = "windows")]
pub fn attach_to_webview(wv: &wry::WebView) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT,
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE,
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_OTHER, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_PING,
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET,
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST,
    };
    use webview2_com::{take_pwstr, WebResourceRequestedEventHandler};
    use windows::core::{w, PWSTR};
    use wry::WebViewExtWindows;

    let core = wv.webview();
    let env = wv.environment();

    unsafe {
        // Only intercept filterable contexts so fonts, video/audio media chunks, text tracks,
        // and websockets stay inside Chromium's network process without COM IPC round-trips.
        for ctx in [
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT,
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET,
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE,
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT,
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST,
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH,
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_PING,
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_OTHER,
        ] {
            let _ = core.AddWebResourceRequestedFilter(w!("*"), ctx);
        }

        let mut token = 0i64;
        let handler = WebResourceRequestedEventHandler::create(Box::new(move |sender, args| {
            let Some(args) = args else { return Ok(()) };

            let mut ctx = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL;
            let _ = args.ResourceContext(&mut ctx);

            let mut adblock_on = is_enabled();
            if adblock_on && !ALLOW.read().unwrap().is_empty() {
                let mut src_raw = PWSTR::null();
                if sender.as_ref().is_some_and(|s| s.Source(&mut src_raw).is_ok()) {
                    adblock_on = !is_allowed(&take_pwstr(src_raw));
                }
            }

            if ctx == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT {
                if let Ok(req) = args.Request() {
                    let mut raw = PWSTR::null();
                    if req.Uri(&mut raw).is_ok() {
                        let resp = match crate::safety::check(&take_pwstr(raw)) {
                            crate::safety::Verdict::Ok => None,
                            crate::safety::Verdict::Warn(html) => {
                                let stream = windows_sys_stream(html.as_bytes());
                                env.CreateWebResourceResponse(stream.as_ref(), 200, w!("OK"), w!("Content-Type: text/html; charset=utf-8\r\nCache-Control: no-store")).ok()
                            }
                            crate::safety::Verdict::Continue(to) => {
                                let headers = windows::core::HSTRING::from(format!("Location: {to}\r\nCache-Control: no-store"));
                                env.CreateWebResourceResponse(None, 307, w!("Temporary Redirect"), &headers).ok()
                            }
                        };
                        if let Some(resp) = resp {
                            let _ = args.SetResponse(&resp);
                            return Ok(());
                        }
                    }
                }
            }

            // Fast-path: block fire-and-forget telemetry beacons/pings without COM URI/Source lookups
            if ctx == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_PING {
                // YouTube's own pings (generate_204...) must succeed, or it flags an ad blocker
                let yt_ping = adblock_on
                    && args.Request().ok().is_some_and(|r| {
                        let mut raw = PWSTR::null();
                        r.Uri(&mut raw).is_ok() && {
                            let u = take_pwstr(raw);
                            u.starts_with("https://www.youtube.com/") || u.starts_with("https://m.youtube.com/")
                        }
                    });
                if adblock_on && !yt_ping {
                    BLOCKED_COUNT.fetch_add(1, Ordering::Relaxed);
                    if let Ok(resp) = env.CreateWebResourceResponse(None, 403, w!("Blocked"), w!("")) {
                        let _ = args.SetResponse(&resp);
                    }
                }
                return Ok(());
            }

            let yt_lite = crate::youtube_lite::is_enabled()
                && (ctx == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT
                    || ctx == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT);
            let yt_block_chat = crate::youtube_lite::is_live_chat_blocked();
            if !yt_lite && !yt_block_chat && !adblock_on {
                return Ok(());
            }

            // Single COM Request/Uri fetch shared across YouTube Lite and adblock
            let Ok(req) = args.Request() else { return Ok(()) };
            let mut uri_raw = PWSTR::null();
            if req.Uri(&mut uri_raw).is_err() {
                return Ok(());
            }
            let url = take_pwstr(uri_raw);

            // YouTube Lite: serve minimal same-origin shell on /watch? navigations
            // and block YouTube's Service Worker script so it cannot hijack /watch? away from WebResourceRequested
            if yt_lite {
                if ctx == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT
                    && crate::youtube_lite::should_intercept_watch(&url)
                {
                    if let Some(stream) = crate::youtube_lite::make_html_stream() {
                        if let Ok(resp) = env.CreateWebResourceResponse(
                            &stream,
                            200,
                            w!("OK"),
                            w!("Content-Type: text/html; charset=utf-8\r\nCache-Control: no-store"),
                        ) {
                            let _ = args.SetResponse(&resp);
                            return Ok(());
                        }
                    }
                } else if ctx == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT
                    && url.starts_with("https://qrk-yt-player.invalid/?")
                {
                    if let Some(stream) = crate::youtube_lite::make_player_wrapper_stream(&url) {
                        if let Ok(resp) = env.CreateWebResourceResponse(
                            &stream,
                            200,
                            w!("OK"),
                            w!("Content-Type: text/html; charset=utf-8\r\nReferrer-Policy: strict-origin-when-cross-origin\r\nCache-Control: no-store"),
                        ) {
                            let _ = args.SetResponse(&resp);
                            return Ok(());
                        }
                    }
                } else if ctx == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT
                    && (url.starts_with("https://www.youtube.com/sw.js")
                        || url.starts_with("https://m.youtube.com/sw.js"))
                {
                    if let Ok(resp) = env.CreateWebResourceResponse(None, 403, w!("Blocked"), w!(""))
                    {
                        let _ = args.SetResponse(&resp);
                        return Ok(());
                    }
                }
            }

            // Block YouTube live chat iframe & API requests completely (zero load, zero flash)
            if yt_block_chat
                && (url.starts_with("https://www.youtube.com/live_chat")
                    || url.starts_with("https://m.youtube.com/live_chat")
                    || url.starts_with("https://www.youtube.com/youtubei/v1/live_chat/")
                    || url.starts_with("https://m.youtube.com/youtubei/v1/live_chat/"))
            {
                if let Ok(resp) =
                    env.CreateWebResourceResponse(None, 204, w!("No Content"), w!(""))
                {
                    let _ = args.SetResponse(&resp);
                    return Ok(());
                }
            }

            if !adblock_on || (!url.starts_with("http://") && !url.starts_with("https://")) {
                return Ok(());
            }

            let source = sender
                .and_then(|s| {
                    let mut src_raw = PWSTR::null();
                    s.Source(&mut src_raw).ok().map(|_| take_pwstr(src_raw))
                })
                .unwrap_or_default();

            let req_type = match ctx {
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT => "document",
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET => "stylesheet",
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE => "image",
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT => "script",
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST => "xmlhttprequest",
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH => "fetch",
                _ => "other",
            };

            if should_block(&url, &source, req_type) {
                if let Ok(resp) = env.CreateWebResourceResponse(None, 403, w!("Blocked"), w!("")) {
                    let _ = args.SetResponse(&resp);
                }
            }
            Ok(())
        }));
        let _ = core.add_WebResourceRequested(&handler, &mut token);
    }
}

#[cfg(target_os = "windows")]
fn windows_sys_stream(bytes: &[u8]) -> Option<windows::Win32::System::Com::IStream> {
    use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
    use windows::Win32::System::Com::STREAM_SEEK_SET;
    unsafe {
        let s = CreateStreamOnHGlobal(Default::default(), true).ok()?;
        s.Write(bytes.as_ptr().cast(), bytes.len() as u32, None).ok().ok()?;
        s.Seek(0, STREAM_SEEK_SET, None).ok()?;
        Some(s)
    }
}

#[cfg(not(target_os = "windows"))]
pub fn attach_to_webview(_wv: &wry::WebView) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nivel1_blocks_telemetry_and_pings_without_breaking_sites() {
        set_enabled(true);

        // Must block: telemetry, beacons, 3p error-reporting/analytics
        // YouTube's own player telemetry must stay open (its failure reads as an ad blocker)
        assert!(!should_block(
            "https://www.youtube.com/youtubei/v1/log_event?alt=json",
            "https://www.youtube.com/watch?v=aqz-KE-bpKQ",
            "fetch"
        ));
        assert!(should_block(
            "https://ingest.sentry.io/api/123/envelope/",
            "https://www.theverge.com/",
            "fetch"
        ));
        assert!(should_block(
            "https://www.clarity.ms/tag/abc",
            "https://www.xataka.com/",
            "script"
        ));
        assert!(should_block(
            "https://example.com/analytics",
            "https://example.com/",
            "ping"
        ));

        // Must NOT block: YouTube watch history, 1p Sentry, fonts, embeds, normal pages
        assert!(!should_block(
            "https://www.youtube.com/api/stats/watchtime?docid=abc",
            "https://www.youtube.com/watch?v=aqz-KE-bpKQ",
            "xmlhttprequest"
        ));
        assert!(!should_block(
            "https://sentry.io/organizations/demo/issues/",
            "https://sentry.io/",
            "document"
        ));
        assert!(!should_block(
            "https://fonts.gstatic.com/s/roboto/v30/font.woff2",
            "https://www.youtube.com/",
            "font"
        ));
        assert!(!should_block(
            "https://github.com/rust-lang/rust",
            "https://github.com/rust-lang/rust",
            "document"
        ));
    }

    #[test]
    fn binary_snapshot_roundtrip_and_cache_invalidation() {
        set_enabled(true);

        let eng = build_engine(Some("||qrk-snap-test-ad.example^"));
        let bytes = serialize_snapshot(&eng);
        let restored = deserialize_snapshot(&bytes).expect("snapshot must deserialize");
        let req = Request::new(
            "https://qrk-snap-test-ad.example/banner.js",
            "https://news.example/",
            "script",
            "GET",
        )
        .unwrap();
        assert!(restored.check_network_request(&req).filter.is_some());

        // Corrupted signature must reject snapshot cleanly
        let mut tampered = bytes.clone();
        tampered[8] ^= 0xff;
        assert!(deserialize_snapshot(&tampered).is_none());

        // Cache hit and O(1) generation invalidation on engine swap
        let test_url = "https://qrk-cache-invalidation.example/track.js";
        assert!(!should_block(test_url, "https://news.example/", "script"));
        // Repeat call hits DECISION_CACHE
        assert!(!should_block(test_url, "https://news.example/article-2", "script"));

        swap_engine(build_engine(Some("||qrk-cache-invalidation.example^")));
        assert!(should_block(test_url, "https://news.example/", "script"));
        swap_engine(build_engine(None));
    }
}
