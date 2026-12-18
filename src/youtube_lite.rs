use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct YouTubeTweaks {
    pub enabled: bool,
    pub clean_player_ui: bool,
    pub theater_mode: bool,
    pub pip_button: bool,
    pub block_live_chat: bool,
    pub ad_skip: bool,
    pub lite_mode: bool,
}

impl Default for YouTubeTweaks {
    fn default() -> Self {
        Self {
            enabled: true,
            clean_player_ui: true,
            theater_mode: true,
            pip_button: true,
            block_live_chat: true,
            ad_skip: true,
            lite_mode: false,
        }
    }
}

impl YouTubeTweaks {
    pub fn lite_active(&self) -> bool {
        self.enabled && self.lite_mode
    }

    pub fn live_chat_blocked(&self) -> bool {
        self.enabled && self.block_live_chat
    }

    pub fn flags_bits(&self) -> u64 {
        (self.enabled as u64)
            | ((self.clean_player_ui as u64) << 1)
            | ((self.theater_mode as u64) << 2)
            | ((self.pip_button as u64) << 3)
            | ((self.block_live_chat as u64) << 4)
            | ((self.ad_skip as u64) << 5)
            | ((self.lite_mode as u64) << 6)
    }

    pub fn to_js_literal(&self) -> String {
        format!(
            "{{enabled:{},clean_player_ui:{},theater_mode:{},pip_button:{},block_live_chat:{},ad_skip:{},lite_mode:{}}}",
            self.enabled,
            self.clean_player_ui,
            self.theater_mode,
            self.pip_button,
            self.block_live_chat,
            self.ad_skip,
            self.lite_mode,
        )
    }
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static BLOCK_LIVE_CHAT: AtomicBool = AtomicBool::new(true);

pub fn apply_tweaks(t: YouTubeTweaks) {
    ENABLED.store(t.lite_active(), Ordering::Relaxed);
    BLOCK_LIVE_CHAT.store(t.live_chat_blocked(), Ordering::Relaxed);
}

#[cfg(test)]
fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

pub fn is_live_chat_blocked() -> bool {
    BLOCK_LIVE_CHAT.load(Ordering::Relaxed)
}

/// Returns true for top-level YouTube watch URLs that should load in YouTube Lite mode.
/// Bypasses cleanly when `?qrk_full=1` (or `&qrk_full=1`) is present or when disabled.
pub fn should_intercept_watch(url: &str) -> bool {
    if !is_enabled() {
        return false;
    }
    let Some(rest) = url
        .strip_prefix("https://www.youtube.com/watch?")
        .or_else(|| url.strip_prefix("https://m.youtube.com/watch?"))
        .or_else(|| url.strip_prefix("https://youtube.com/watch?"))
    else {
        return false;
    };
    let query = rest.split('#').next().unwrap_or(rest);
    let mut has_v = false;
    for kv in query.split('&') {
        if kv == "qrk_full=1" {
            return false;
        }
        if let Some(val) = kv.strip_prefix("v=") {
            if !val.is_empty() {
                has_v = true;
            }
        }
    }
    has_v
}

#[cfg(target_os = "windows")]
#[link(name = "shlwapi")]
extern "system" {
    fn SHCreateMemStream(p_init: *const u8, cb_init: u32) -> *mut std::ffi::c_void;
}

#[cfg(target_os = "windows")]
pub unsafe fn make_html_stream() -> Option<windows::Win32::System::Com::IStream> {
    make_stream_from_bytes(YOUTUBE_LITE_HTML.as_bytes())
}

#[cfg(target_os = "windows")]
unsafe fn make_stream_from_bytes(bytes: &[u8]) -> Option<windows::Win32::System::Com::IStream> {
    use windows::core::Interface;
    use windows::Win32::System::Com::IStream;
    let raw = SHCreateMemStream(bytes.as_ptr(), bytes.len() as u32);
    if raw.is_null() {
        None
    } else {
        Some(IStream::from_raw(raw))
    }
}

/// Builds the tiny non-YouTube origin wrapper iframe HTML so YouTube's `/embed/` receives a
/// non-`youtube.com` Referer (`https://qrk-yt-player.invalid/`), avoiding YouTube error 152-4.
pub fn build_player_wrapper_html(url: &str) -> Option<String> {
    let query = url.strip_prefix("https://qrk-yt-player.invalid/?")?;
    let mut video_id = "";
    let mut start = "";
    let mut list = "";
    for kv in query.split('&') {
        if let Some(v) = kv.strip_prefix("v=") {
            video_id = v;
        } else if let Some(s) = kv.strip_prefix("start=") {
            start = s;
        } else if let Some(l) = kv.strip_prefix("list=") {
            list = l;
        }
    }
    if video_id.is_empty()
        || !video_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    let mut embed = format!(
        "https://www.youtube.com/embed/{video_id}?autoplay=1&rel=0"
    );
    if !start.is_empty() && start.bytes().all(|b| b.is_ascii_digit()) {
        embed.push_str(&format!("&start={start}"));
    }
    if !list.is_empty()
        && list
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        embed.push_str(&format!("&list={list}"));
    }
    Some(format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><meta name="referrer" content="strict-origin-when-cross-origin"><style>html,body,iframe{{margin:0;padding:0;width:100%;height:100%;border:0;background:#000;overflow:hidden}}</style></head><body><iframe allow="autoplay; encrypted-media; picture-in-picture; fullscreen" allowfullscreen referrerpolicy="strict-origin-when-cross-origin" src="{embed}"></iframe></body></html>"#
    ))
}

#[cfg(target_os = "windows")]
pub unsafe fn make_player_wrapper_stream(
    url: &str,
) -> Option<windows::Win32::System::Com::IStream> {
    let html = build_player_wrapper_html(url)?;
    make_stream_from_bytes(html.as_bytes())
}

pub const YOUTUBE_LITE_HTML: &str = r##"<!doctype html>
<html lang="es" data-qrk-yt-lite="1">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>YouTube Lite</title>
<style>
  :root {
    color-scheme: dark light;
    --bg: #0f0f0f;
    --surface: #181818;
    --surface-hover: #242424;
    --fg: #f1f1f1;
    --muted: #aaaaaa;
    --border: rgba(255,255,255,0.1);
    --accent: #3ea6ff;
    --btn-bg: rgba(255,255,255,0.09);
    --btn-hover: rgba(255,255,255,0.16);
    --sub-bg: #f1f1f1;
    --sub-fg: #0f0f0f;
  }
  @media (prefers-color-scheme: light) {
    :root:not([data-theme="dark"]) {
      --bg: #f8f8f7;
      --surface: #ffffff;
      --surface-hover: #f0f0ef;
      --fg: #111111;
      --muted: #606060;
      --border: rgba(0,0,0,0.1);
      --accent: #065fd4;
      --btn-bg: rgba(0,0,0,0.06);
      --btn-hover: rgba(0,0,0,0.12);
      --sub-bg: #111111;
      --sub-fg: #ffffff;
    }
  }
  :root[data-theme="light"] {
    --bg: #f8f8f7;
    --surface: #ffffff;
    --surface-hover: #f0f0ef;
    --fg: #111111;
    --muted: #606060;
    --border: rgba(0,0,0,0.1);
    --accent: #065fd4;
    --btn-bg: rgba(0,0,0,0.06);
    --btn-hover: rgba(0,0,0,0.12);
    --sub-bg: #111111;
    --sub-fg: #ffffff;
  }
  * { box-sizing: border-box; margin: 0; padding: 0; }
  body {
    background: var(--bg);
    color: var(--fg);
    font: 14px/1.45 system-ui, -apple-system, "Segoe UI", sans-serif;
    min-height: 100vh;
  }
  .wrap { max-width: 1120px; margin: 0 auto; padding: 12px 18px 56px; }
  .topbar {
    display: flex;
    align-items: center;
    gap: 10px;
    margin-bottom: 12px;
    flex-wrap: wrap;
  }
  .brand {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    font-weight: 700;
    font-size: 15px;
    color: var(--fg);
    text-decoration: none;
    white-space: nowrap;
  }
  .brand-dot {
    width: 10px; height: 10px; border-radius: 3px; background: #ff0033; display: inline-block;
  }
  .search-form {
    flex: 1 1 240px;
    max-width: 520px;
    display: flex;
    margin: 0 auto;
  }
  .search-form input {
    width: 100%;
    background: var(--surface);
    color: var(--fg);
    border: 1px solid var(--border);
    border-radius: 999px;
    padding: 6px 14px;
    font: inherit;
    font-size: 13px;
    outline: none;
  }
  .search-form input:focus { border-color: var(--accent); }
  .top-actions { display: flex; align-items: center; gap: 8px; }
  .pill {
    font: inherit;
    font-size: 12px;
    font-weight: 500;
    color: var(--fg);
    background: var(--btn-bg);
    border: 1px solid var(--border);
    border-radius: 999px;
    padding: 5px 12px;
    text-decoration: none;
    cursor: pointer;
    white-space: nowrap;
  }
  .pill:hover { background: var(--btn-hover); }
  .pill.active { background: var(--accent); color: #fff; border-color: transparent; }
  .pill.sub-btn { background: var(--sub-bg); color: var(--sub-fg); border-color: transparent; font-weight: 600; }
  .pill.sub-btn.subscribed { background: var(--btn-bg); color: var(--fg); border-color: var(--border); }
  .player-box {
    position: relative;
    width: 100%;
    aspect-ratio: 16 / 9;
    background: #000;
    border-radius: 12px;
    overflow: hidden;
  }
  .player-box iframe { width: 100%; height: 100%; border: 0; display: block; }
  h1 { font-size: 20px; font-weight: 600; margin: 14px 0 10px; line-height: 1.3; }
  .meta-bar {
    display: flex;
    flex-wrap: wrap;
    justify-content: space-between;
    align-items: center;
    gap: 10px;
    margin-bottom: 12px;
  }
  .meta-left { display: flex; flex-wrap: wrap; align-items: center; gap: 10px; }
  .channel { color: var(--fg); font-weight: 600; text-decoration: none; font-size: 14.5px; }
  .channel:hover { text-decoration: underline; }
  .stats { color: var(--muted); font-size: 13px; }
  .actions { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; }
  details.desc {
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: 10px;
    padding: 10px 14px;
    margin-bottom: 18px;
    font-size: 13px;
  }
  details.desc summary { cursor: pointer; color: var(--muted); font-weight: 500; user-select: none; }
  .desc-body { margin-top: 8px; white-space: pre-wrap; word-break: break-word; color: var(--fg); opacity: 0.92; }
  h2 {
    font-size: 16px;
    font-weight: 600;
    margin: 24px 0 12px;
    padding-bottom: 6px;
    border-bottom: 1px solid var(--border);
    display: flex;
    align-items: baseline;
    gap: 8px;
  }
  .status { color: var(--muted); font-size: 13px; font-weight: 400; }
  .comment-form {
    display: none;
    gap: 8px;
    margin-bottom: 14px;
  }
  .comment-form.show { display: flex; }
  .comment-form input {
    flex: 1;
    background: var(--surface);
    color: var(--fg);
    border: 1px solid var(--border);
    border-radius: 10px;
    padding: 8px 12px;
    font: inherit;
    font-size: 13.5px;
    outline: none;
  }
  .comment-form input:focus { border-color: var(--accent); }
  .comments { display: flex; flex-direction: column; gap: 10px; }
  .comment {
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: 10px;
    padding: 10px 12px;
  }
  .c-head { display: flex; gap: 8px; align-items: baseline; margin-bottom: 4px; font-size: 12px; }
  .c-author { font-weight: 600; color: var(--fg); }
  .c-time { color: var(--muted); }
  .c-text { font-size: 13.5px; white-space: pre-wrap; word-break: break-word; }
  .more-wrap { margin-top: 12px; }
  .recs {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(240px, 1fr));
    gap: 14px;
  }
  .rec {
    display: flex;
    flex-direction: column;
    text-decoration: none;
    color: inherit;
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: 10px;
    overflow: hidden;
    transition: background 0.12s ease;
  }
  .rec:hover { background: var(--surface-hover); }
  .rec-thumb { position: relative; width: 100%; aspect-ratio: 16 / 9; background: #111; }
  .rec-thumb img { width: 100%; height: 100%; object-fit: cover; display: block; }
  .rec-dur {
    position: absolute; right: 6px; bottom: 6px;
    background: rgba(0,0,0,0.82); color: #fff;
    font-size: 11px; font-weight: 600; padding: 1px 5px; border-radius: 4px;
  }
  .rec-body { padding: 8px 10px 10px; }
  .rec-title {
    font-size: 13px; font-weight: 600; line-height: 1.35;
    display: -webkit-box; -webkit-line-clamp: 2; -webkit-box-orient: vertical;
    overflow: hidden; margin-bottom: 4px;
  }
  .rec-sub { font-size: 12px; color: var(--muted); }
  .notice {
    background: var(--surface); border: 1px solid var(--border);
    border-radius: 10px; padding: 10px 14px; margin-bottom: 12px; font-size: 13px; display: none;
  }
</style>
</head>
<body>
<div class="wrap">
  <div class="topbar">
    <a class="brand" href="https://www.youtube.com/"><span class="brand-dot"></span>YouTube Lite</a>
    <form class="search-form" id="searchForm">
      <input id="searchInput" type="search" placeholder="Buscar en YouTube..." autocomplete="off">
    </form>
    <div class="top-actions">
      <a class="pill" id="loginLink" href="#" style="display:none">Iniciar sesión</a>
      <a class="pill" id="fullLink" href="#">YouTube completo</a>
    </div>
  </div>

  <div class="notice" id="notice"></div>
  <div class="player-box">
    <iframe id="player" allow="autoplay; encrypted-media; picture-in-picture; fullscreen" allowfullscreen></iframe>
  </div>

  <h1 id="title">Cargando...</h1>
  <div class="meta-bar">
    <div class="meta-left">
      <a class="channel" id="channel" href="#"></a>
      <span class="stats" id="stats"></span>
    </div>
    <div class="actions">
      <button class="pill" id="btnLike" type="button" style="display:none">👍 Me gusta</button>
      <button class="pill sub-btn" id="btnSub" type="button" style="display:none">Suscribirse</button>
    </div>
  </div>

  <details class="desc">
    <summary>Descripción</summary>
    <div class="desc-body" id="desc"></div>
  </details>

  <h2>Comentarios <span id="cCount" class="status"></span></h2>
  <form class="comment-form" id="commentForm">
    <input id="commentInput" type="text" placeholder="Añade un comentario..." autocomplete="off">
    <button class="pill active" type="submit" id="btnCommentSend">Comentar</button>
  </form>
  <div id="comments" class="comments"><div class="status">Cargando comentarios...</div></div>
  <div class="more-wrap">
    <button class="pill" id="btnMoreComments" type="button" style="display:none">Cargar más comentarios</button>
  </div>

  <h2>Recomendados <span id="rCount" class="status"></span></h2>
  <div id="recs" class="recs"><div class="status">Cargando recomendados...</div></div>
</div>

<script>
(() => {
  // Sync theme with Qrk's initial theme hint when available
  if (window.__qrkInitialTheme === 'dark' || window.__qrkInitialTheme === 'light') {
    document.documentElement.setAttribute('data-theme', window.__qrkInitialTheme);
  }

  const player = document.getElementById('player');
  const titleEl = document.getElementById('title');
  const channelEl = document.getElementById('channel');
  const statsEl = document.getElementById('stats');
  const descEl = document.getElementById('desc');
  const noticeEl = document.getElementById('notice');
  const fullLink = document.getElementById('fullLink');
  const loginLink = document.getElementById('loginLink');
  const btnLike = document.getElementById('btnLike');
  const btnSub = document.getElementById('btnSub');
  const commentForm = document.getElementById('commentForm');
  const commentInput = document.getElementById('commentInput');
  const btnCommentSend = document.getElementById('btnCommentSend');
  const commentsEl = document.getElementById('comments');
  const cCountEl = document.getElementById('cCount');
  const btnMoreComments = document.getElementById('btnMoreComments');
  const recsEl = document.getElementById('recs');
  const rCountEl = document.getElementById('rCount');

  document.getElementById('searchForm').addEventListener('submit', (e) => {
    e.preventDefault();
    const q = document.getElementById('searchInput').value.trim();
    if (q) location.href = `https://www.youtube.com/results?search_query=${encodeURIComponent(q)}`;
  });

  let state = {
    videoId: '',
    apiKey: '',
    clientVersion: '2.20250101.00.00',
    channelId: '',
    liked: false,
    subscribed: false,
    createCommentParams: '',
    nextCommentsToken: '',
    totalComments: 0,
    loggedIn: false,
  };

  function parseStartSeconds(t) {
    if (!t) return 0;
    if (/^\d+$/.test(t)) return parseInt(t, 10);
    let secs = 0;
    const h = t.match(/(\d+)h/i); if (h) secs += parseInt(h[1], 10) * 3600;
    const m = t.match(/(\d+)m/i); if (m) secs += parseInt(m[1], 10) * 60;
    const s = t.match(/(\d+)s/i); if (s) secs += parseInt(s[1], 10);
    return secs;
  }

  function fullUrlFor(href) {
    try {
      const u = new URL(href);
      u.searchParams.set('qrk_full', '1');
      return u.toString();
    } catch {
      return href + (href.includes('?') ? '&qrk_full=1' : '?qrk_full=1');
    }
  }

  function extractJson(html, marker) {
    const idx = html.indexOf(marker);
    if (idx < 0) return null;
    const start = html.indexOf('{', idx + marker.length);
    if (start < 0) return null;
    let depth = 0, inStr = false, esc = false;
    for (let i = start; i < html.length; i++) {
      const c = html[i];
      if (inStr) {
        if (esc) esc = false;
        else if (c === '\\') esc = true;
        else if (c === '"') inStr = false;
      } else {
        if (c === '"') inStr = true;
        else if (c === '{') depth++;
        else if (c === '}') {
          depth--;
          if (depth === 0) {
            try { return JSON.parse(html.slice(start, i + 1)); } catch { return null; }
          }
        }
      }
    }
    return null;
  }

  function hasSapisid() {
    return /(?:^|;\s*)(?:__Secure-3PAPISID|SAPISID)=([^;]+)/.test(document.cookie);
  }

  async function sapisidAuth() {
    try {
      const m = document.cookie.match(/(?:^|;\s*)(?:__Secure-3PAPISID|SAPISID)=([^;]+)/);
      if (!m) return null;
      const ts = Math.floor(Date.now() / 1000);
      const raw = `${ts} ${m[1]} https://www.youtube.com`;
      const buf = await crypto.subtle.digest('SHA-1', new TextEncoder().encode(raw));
      const hex = Array.from(new Uint8Array(buf)).map(b => b.toString(16).padStart(2, '0')).join('');
      return `SAPISIDHASH ${ts}_${hex}`;
    } catch { return null; }
  }

  async function innertubePost(endpoint, body) {
    if (!state.apiKey) throw new Error('missing apiKey');
    const headers = {
      'Content-Type': 'application/json',
      'X-Origin': 'https://www.youtube.com',
      'X-Goog-AuthUser': '0',
    };
    const auth = await sapisidAuth();
    if (auth) headers['Authorization'] = auth;
    const resp = await fetch(`https://www.youtube.com/youtubei/v1/${endpoint}?key=${encodeURIComponent(state.apiKey)}`, {
      method: 'POST',
      credentials: 'include',
      headers,
      body: JSON.stringify({
        context: {
          client: {
            clientName: 'WEB',
            clientVersion: state.clientVersion,
            hl: navigator.language?.slice(0, 2) || 'es',
            gl: 'ES',
          }
        },
        ...body,
      }),
    });
    if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
    return resp.json();
  }

  function textOf(obj) {
    if (!obj) return '';
    if (typeof obj === 'string') return obj;
    if (obj.simpleText) return obj.simpleText;
    if (Array.isArray(obj.runs)) return obj.runs.map(r => r.text || '').join('');
    if (obj.content) return obj.content;
    return '';
  }

  function collectRecs(initialData) {
    const out = [];
    const top = initialData?.contents?.twoColumnWatchNextResults?.secondaryResults?.secondaryResults?.results || [];
    const results = [];
    for (const item of top) {
      if (item.itemSectionRenderer?.contents) results.push(...item.itemSectionRenderer.contents);
      else results.push(item);
    }
    for (const item of results) {
      const cv = item.compactVideoRenderer;
      if (cv && cv.videoId) {
        const thumbs = cv.thumbnail?.thumbnails || [];
        out.push({
          id: cv.videoId,
          title: textOf(cv.title),
          sub: [textOf(cv.longBylineText) || textOf(cv.shortBylineText), textOf(cv.shortViewCountText) || textOf(cv.viewCountText)].filter(Boolean).join(' · '),
          dur: textOf(cv.lengthText),
          thumb: thumbs[thumbs.length - 1]?.url || `https://i.ytimg.com/vi/${cv.videoId}/mqdefault.jpg`,
        });
        continue;
      }
      const lv = item.lockupViewModel;
      if (lv && lv.contentId && lv.contentType === 'LOCKUP_CONTENT_TYPE_VIDEO') {
        const md = lv.metadata?.lockupMetadataViewModel;
        const rows = md?.metadata?.contentMetadataViewModel?.metadataRows || [];
        const sub = rows.flatMap(r => (r.metadataParts || []).map(p => p.text?.content || '')).filter(Boolean).join(' · ');
        const sources = lv.contentImage?.thumbnailViewModel?.image?.sources || [];
        const overlays = lv.contentImage?.thumbnailViewModel?.overlays || [];
        let dur = '';
        for (const ov of overlays) {
          const b = ov?.thumbnailOverlayBadgeViewModel?.thumbnailBadges?.[0]?.thumbnailBadgeViewModel?.text;
          if (b) { dur = b; break; }
        }
        out.push({
          id: lv.contentId,
          title: md?.title?.content || '',
          sub,
          dur,
          thumb: sources[sources.length - 1]?.url || `https://i.ytimg.com/vi/${lv.contentId}/mqdefault.jpg`,
        });
      }
    }
    return out;
  }

  function findCommentsContinuation(initialData) {
    const sections = initialData?.contents?.twoColumnWatchNextResults?.results?.results?.contents || [];
    for (const s of sections) {
      const isr = s.itemSectionRenderer;
      if (!isr) continue;
      if (isr.sectionIdentifier === 'comment-item-section' || isr.targetId === 'comments-section') {
        const c = isr.contents?.[0]?.continuationItemRenderer?.continuationEndpoint?.continuationCommand?.token;
        if (c) return c;
      }
      for (const it of (isr.contents || [])) {
        const tok = it.continuationItemRenderer?.continuationEndpoint?.continuationCommand?.token;
        if (tok && tok.length > 20) return tok;
      }
    }
    return null;
  }

  function parseCommentsPage(nextJson) {
    const list = [];
    let nextToken = '';
    let createParams = '';

    const eps = nextJson?.onResponseReceivedEndpoints || [];
    for (const ep of eps) {
      const items = ep?.reloadContinuationItemsCommand?.continuationItems || ep?.appendContinuationItemsAction?.continuationItems || [];
      for (const it of items) {
        const sb = it?.commentsHeaderRenderer?.createRenderer?.commentSimpleboxRenderer;
        const cp = sb?.submitButton?.buttonRenderer?.serviceEndpoint?.createCommentEndpoint?.createCommentParams;
        if (cp) createParams = cp;

        const tok = it?.continuationItemRenderer?.continuationEndpoint?.continuationCommand?.token;
        if (tok) nextToken = tok;

        const c = it?.commentThreadRenderer?.comment?.commentRenderer;
        if (c) {
          list.push({
            author: textOf(c.authorText),
            time: textOf(c.publishedTimeText),
            text: textOf(c.contentText),
            likes: textOf(c.voteCount),
          });
        }
      }
    }

    if (list.length === 0) {
      const muts = nextJson?.frameworkUpdates?.entityBatchUpdate?.mutations || [];
      for (const m of muts) {
        const p = m?.payload?.commentEntityPayload;
        if (p && p.properties?.content?.content) {
          list.push({
            author: p.author?.displayName || 'Usuario',
            time: p.properties?.publishedTime || '',
            text: p.properties.content.content,
            likes: p.toolbar?.likeCountNotliked || '',
          });
        }
      }
    }
    return { list, nextToken, createParams };
  }

  function renderCommentNode(c) {
    const div = document.createElement('div');
    div.className = 'comment';
    const h = document.createElement('div');
    h.className = 'c-head';
    const a = document.createElement('span');
    a.className = 'c-author';
    a.textContent = c.author;
    const tm = document.createElement('span');
    tm.className = 'c-time';
    tm.textContent = [c.time, c.likes ? `👍 ${c.likes}` : ''].filter(Boolean).join(' · ');
    const txt = document.createElement('div');
    txt.className = 'c-text';
    txt.textContent = c.text;
    h.append(a, tm);
    div.append(h, txt);
    return div;
  }

  async function fetchComments(token, append) {
    if (!token) return;
    btnMoreComments.disabled = true;
    try {
      const nextJson = await innertubePost('next', { continuation: token });
      const { list, nextToken, createParams } = parseCommentsPage(nextJson);
      if (createParams) {
        state.createCommentParams = createParams;
        if (state.loggedIn) commentForm.classList.add('show');
      }
      if (!append) {
        commentsEl.innerHTML = '';
        state.totalComments = 0;
      }
      for (const c of list) {
        commentsEl.appendChild(renderCommentNode(c));
      }
      state.totalComments += list.length;
      cCountEl.textContent = state.totalComments ? `(${state.totalComments}${nextToken ? '+' : ''})` : '';
      if (state.totalComments === 0) {
        commentsEl.innerHTML = '<div class="status">No hay comentarios o están desactivados.</div>';
      }
      state.nextCommentsToken = nextToken;
      btnMoreComments.style.display = nextToken ? '' : 'none';
    } catch {
      if (!append) commentsEl.innerHTML = '<div class="status">No se pudieron cargar los comentarios.</div>';
    } finally {
      btnMoreComments.disabled = false;
    }
  }

  btnMoreComments.addEventListener('click', () => {
    if (state.nextCommentsToken) fetchComments(state.nextCommentsToken, true);
  });

  btnLike.addEventListener('click', async () => {
    if (!state.loggedIn || !state.videoId) return;
    const nextLiked = !state.liked;
    btnLike.disabled = true;
    try {
      await innertubePost(nextLiked ? 'like/like' : 'like/removelike', { target: { videoId: state.videoId } });
      state.liked = nextLiked;
      btnLike.classList.toggle('active', nextLiked);
      btnLike.textContent = nextLiked ? '👍 Te gusta' : '👍 Me gusta';
    } catch {}
    btnLike.disabled = false;
  });

  btnSub.addEventListener('click', async () => {
    if (!state.loggedIn || !state.channelId) return;
    const nextSub = !state.subscribed;
    btnSub.disabled = true;
    try {
      await innertubePost(nextSub ? 'subscription/subscribe' : 'subscription/unsubscribe', { channelIds: [state.channelId] });
      state.subscribed = nextSub;
      btnSub.classList.toggle('subscribed', nextSub);
      btnSub.textContent = nextSub ? 'Suscrito ✓' : 'Suscribirse';
    } catch {}
    btnSub.disabled = false;
  });

  commentForm.addEventListener('submit', async (e) => {
    e.preventDefault();
    const text = commentInput.value.trim();
    if (!text || !state.createCommentParams) return;
    btnCommentSend.disabled = true;
    try {
      await innertubePost('comment/create_comment', {
        createCommentParams: state.createCommentParams,
        commentText: text,
      });
      commentInput.value = '';
      commentsEl.prepend(renderCommentNode({ author: 'Tú', time: 'Ahora', text, likes: '' }));
      state.totalComments += 1;
      cCountEl.textContent = `(${state.totalComments})`;
    } catch {}
    btnCommentSend.disabled = false;
  });

  async function loadVideo(targetHref, pushHistory) {
    const u = new URL(targetHref);
    const videoId = u.searchParams.get('v') || '';
    if (!videoId) {
      location.replace(fullUrlFor(targetHref));
      return;
    }
    if (pushHistory) {
      history.pushState({ href: targetHref }, '', targetHref);
      window.scrollTo(0, 0);
    }

    state = {
      videoId,
      apiKey: '',
      clientVersion: '2.20250101.00.00',
      channelId: '',
      liked: false,
      subscribed: false,
      createCommentParams: '',
      nextCommentsToken: '',
      totalComments: 0,
      loggedIn: hasSapisid(),
    };

    fullLink.href = fullUrlFor(targetHref);
    loginLink.style.display = state.loggedIn ? 'none' : '';
    loginLink.href = `https://accounts.google.com/ServiceLogin?service=youtube&continue=${encodeURIComponent(targetHref)}`;
    noticeEl.style.display = 'none';
    commentForm.classList.remove('show');
    btnMoreComments.style.display = 'none';
    btnLike.style.display = state.loggedIn ? '' : 'none';
    btnLike.classList.remove('active');
    btnLike.textContent = '👍 Me gusta';
    btnSub.style.display = 'none';
    btnSub.classList.remove('subscribed');
    btnSub.textContent = 'Suscribirse';
    titleEl.textContent = 'Cargando...';
    channelEl.textContent = '';
    statsEl.textContent = '';
    descEl.textContent = '';
    commentsEl.innerHTML = '<div class="status">Cargando comentarios...</div>';
    cCountEl.textContent = '';
    recsEl.innerHTML = '<div class="status">Cargando recomendados...</div>';
    rCountEl.textContent = '';

    const startSec = parseStartSeconds(u.searchParams.get('t'));
    const listId = u.searchParams.get('list');
    let wrapperUrl = `https://qrk-yt-player.invalid/?v=${encodeURIComponent(videoId)}`;
    if (startSec > 0) wrapperUrl += `&start=${startSec}`;
    if (listId) wrapperUrl += `&list=${encodeURIComponent(listId)}`;
    player.src = wrapperUrl;

    try {
      const resp = await fetch(targetHref, { credentials: 'include' });
      const html = await resp.text();
      if (state.videoId !== videoId) return; // superseded by newer navigation

      const playerResp = extractJson(html, 'var ytInitialPlayerResponse =') || extractJson(html, 'ytInitialPlayerResponse =');
      const initialData = extractJson(html, 'var ytInitialData =') || extractJson(html, 'ytInitialData =');

      // Auto-fallback if video disables embedding
      if (playerResp?.playabilityStatus && playerResp.playabilityStatus.playableInEmbed === false) {
        noticeEl.textContent = 'Este vídeo bloquea la reproducción embebida. Abriendo YouTube completo...';
        noticeEl.style.display = 'block';
        location.replace(fullUrlFor(targetHref));
        return;
      }

      const vd = playerResp?.videoDetails;
      if (vd) {
        document.title = `${vd.title} - YouTube`;
        titleEl.textContent = vd.title || '';
        channelEl.textContent = vd.author || '';
        state.channelId = vd.channelId || '';
        if (state.channelId) {
          channelEl.href = `https://www.youtube.com/channel/${encodeURIComponent(state.channelId)}`;
          if (state.loggedIn) btnSub.style.display = '';
        }
        const views = vd.viewCount ? `${Number(vd.viewCount).toLocaleString()} visualizaciones` : '';
        const pub = playerResp?.microformat?.playerMicroformatRenderer?.publishDate || '';
        statsEl.textContent = [views, pub].filter(Boolean).join(' · ');
        descEl.textContent = vd.shortDescription || '';
      }

      const apiKeyMatch = html.match(/"INNERTUBE_API_KEY":"([^"]+)"/);
      const clientVerMatch = html.match(/"INNERTUBE_CLIENT_VERSION":"([^"]+)"/);
      if (apiKeyMatch) state.apiKey = apiKeyMatch[1];
      if (clientVerMatch) state.clientVersion = clientVerMatch[1];

      // Detect initial subscribed state when logged in
      try {
        const primary = initialData?.contents?.twoColumnWatchNextResults?.results?.results?.contents || [];
        for (const c of primary) {
          const subBtn = c?.videoSecondaryInfoRenderer?.subscribeButton?.subscribeButtonRenderer;
          if (subBtn && typeof subBtn.subscribed === 'boolean') {
            state.subscribed = subBtn.subscribed;
            btnSub.classList.toggle('subscribed', state.subscribed);
            btnSub.textContent = state.subscribed ? 'Suscrito ✓' : 'Suscribirse';
          }
        }
      } catch {}

      // Render recommendations below
      const recs = collectRecs(initialData);
      rCountEl.textContent = recs.length ? `(${recs.length})` : '';
      recsEl.innerHTML = '';
      if (recs.length === 0) {
        recsEl.innerHTML = '<div class="status">No hay recomendados disponibles.</div>';
      } else {
        for (const r of recs) {
          const a = document.createElement('a');
          a.className = 'rec';
          a.href = `https://www.youtube.com/watch?v=${encodeURIComponent(r.id)}`;
          a.addEventListener('click', (ev) => {
            if (ev.metaKey || ev.ctrlKey || ev.shiftKey || ev.button !== 0) return;
            ev.preventDefault();
            loadVideo(a.href, true);
          });
          const tw = document.createElement('div');
          tw.className = 'rec-thumb';
          const img = document.createElement('img');
          img.loading = 'lazy';
          img.decoding = 'async';
          img.src = r.thumb;
          tw.appendChild(img);
          if (r.dur) {
            const d = document.createElement('span');
            d.className = 'rec-dur';
            d.textContent = r.dur;
            tw.appendChild(d);
          }
          const body = document.createElement('div');
          body.className = 'rec-body';
          const t = document.createElement('div');
          t.className = 'rec-title';
          t.textContent = r.title;
          const s = document.createElement('div');
          s.className = 'rec-sub';
          s.textContent = r.sub;
          body.append(t, s);
          a.append(tw, body);
          recsEl.appendChild(a);
        }
      }

      // Load real comments
      const cont = findCommentsContinuation(initialData);
      if (state.apiKey && cont) {
        fetchComments(cont, false);
      } else {
        commentsEl.innerHTML = '<div class="status">Comentarios no disponibles.</div>';
      }
    } catch {
      noticeEl.innerHTML = 'No se pudo cargar YouTube Lite. <a href="' + fullUrlFor(targetHref) + '" style="color:var(--accent)">Abrir YouTube completo</a>';
      noticeEl.style.display = 'block';
    }
  }

  window.addEventListener('popstate', () => {
    if (location.pathname === '/watch' && !location.search.includes('qrk_full=1')) {
      loadVideo(location.href, false);
    } else {
      location.reload();
    }
  });

  loadVideo(location.href, false);
})();
</script>
</body>
</html>"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intercepts_watch_and_respects_bypass_and_toggle() {
        set_enabled(true);
        assert!(should_intercept_watch("https://www.youtube.com/watch?v=aqz-KE-bpKQ"));
        assert!(should_intercept_watch("https://m.youtube.com/watch?v=abc123&t=42s"));
        assert!(!should_intercept_watch("https://www.youtube.com/watch?v=aqz-KE-bpKQ&qrk_full=1"));
        assert!(!should_intercept_watch("https://www.youtube.com/watch?qrk_full=1&v=aqz-KE-bpKQ"));
        assert!(!should_intercept_watch("https://www.youtube.com/embed/aqz-KE-bpKQ"));
        assert!(!should_intercept_watch("https://www.youtube.com/"));
        assert!(!should_intercept_watch("https://www.youtube.com/results?search_query=rust"));

        set_enabled(false);
        assert!(!should_intercept_watch("https://www.youtube.com/watch?v=aqz-KE-bpKQ"));
        set_enabled(true);

        let html = build_player_wrapper_html("https://qrk-yt-player.invalid/?v=aqz-KE-bpKQ&start=42")
            .expect("valid wrapper html");
        assert!(html.contains("https://www.youtube.com/embed/aqz-KE-bpKQ?autoplay=1&rel=0&start=42"));
        assert!(build_player_wrapper_html("https://qrk-yt-player.invalid/?v=bad\"id").is_none());
    }
}
