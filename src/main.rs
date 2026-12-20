#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod adblock;
mod updater;
mod safety;
mod downloader;
mod extensions;
mod features;
mod youtube_lite;
#[cfg(target_os = "windows")]
mod platform;
#[cfg(target_os = "macos")]
#[path = "platform_mac.rs"]
mod platform;
mod importer;
mod passwords;
mod ipc;
use ipc::ContentIpcCmd;
mod torrent;
#[allow(dead_code)] // disabled, see page_css
mod web_styles;

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicIsize, AtomicU64, Ordering},
    Arc, OnceLock, RwLock,
};
use std::time::{Duration, Instant};
use tao::{
    dpi::{LogicalPosition, LogicalSize},
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    window::{ResizeDirection, Theme, Window, WindowBuilder},
};
use wry::{NewWindowResponse, Rect, WebContext, WebView, WebViewBuilder};

#[cfg(target_os = "windows")]
use tao::platform::windows::WindowBuilderExtWindows;
#[cfg(target_os = "windows")]
use wry::WebViewBuilderExtWindows;

const UI_HTML: &str = include_str!("../ui/index.html");
const START_HTML: &str = include_str!("../ui/start.html");

/// Height (logical px) the Options panel needs
/// False until the bar's first paint: windows stay hidden so the app never shows half-loaded
static UI_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The window is revealed once the bar has rendered AND the first page has painted (or after a short timeout)
static UI_RENDERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static TAB_PAINTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static REVEAL_FORCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static RELEASE_FORCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Once the first page has painted (or after a long wait) the window gets its material back.
fn release_opaque(main_window: &Window, app: &AppState) {
    #[cfg(target_os = "windows")]
    if TAB_PAINTED.load(std::sync::atomic::Ordering::Relaxed) || RELEASE_FORCE.load(std::sync::atomic::Ordering::Relaxed) {
        if MAIN_OPAQUE.swap(false, std::sync::atomic::Ordering::Relaxed) {
            apply_main_backdrop(main_window, app.material, app.web_transparency);
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = (main_window, app);
}

fn try_reveal(main_window: &Window, ui_window: &Window, app: &mut AppState, proxy: &EventLoopProxy<UserEvent>) {
    use std::sync::atomic::Ordering::Relaxed;
    if UI_READY.load(Relaxed) || !UI_RENDERED.load(Relaxed) || !(TAB_PAINTED.load(Relaxed) || REVEAL_FORCE.load(Relaxed)) {
        return;
    }
    UI_READY.store(true, Relaxed);
    main_window.set_visible(true);
    release_opaque(main_window, app);
    sync_overlay(main_window, ui_window, app, proxy, false);
    focus_active_webview(main_window, app);
}
/// Options window is only shown once its panel has been laid out
static SETTINGS_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static SETTINGS_H: std::sync::Mutex<f64> = std::sync::Mutex::new(600.0);

thread_local! {
    /// Options lives in its own window so the bar stays visible and usable beside it
    static SETTINGS_WIN: std::cell::RefCell<Option<(WebView, Window)>> = const { std::cell::RefCell::new(None) };
}

/// Language of the OS (primary subtag, e.g. "es"): the default translation target
fn system_lang() -> String {
    #[cfg(target_os = "windows")]
    {
        let mut buf = [0u16; 85];
        let n = unsafe { windows_sys::Win32::Globalization::GetUserDefaultLocaleName(buf.as_mut_ptr(), buf.len() as i32) };
        if n > 1 {
            let s = String::from_utf16_lossy(&buf[..n as usize - 1]);
            return s.split(['-', '_']).next().unwrap_or("en").to_lowercase();
        }
    }
    #[cfg(not(target_os = "windows"))]
    if let Ok(l) = std::env::var("LANG") {
        if let Some(p) = l.split(['_', '.']).next().filter(|p| p.len() >= 2) {
            return p.to_lowercase();
        }
    }
    "en".into()
}

/// Chosen translation language, or the OS one while it is "auto"
fn translate_target(app: &AppState) -> String {
    if app.translate_lang.is_empty() || app.translate_lang == "auto" { system_lang() } else { app.translate_lang.clone() }
}

/// Runs a script in the bar's webview and in the Options window
fn eval_ui(wv: &WebView, js: &str) {
    let _ = wv.evaluate_script(js);
    SETTINGS_WIN.with(|s| {
        if let Some((w, _)) = s.borrow().as_ref() {
            let _ = w.evaluate_script(js);
        }
    });
}

/// Shows (or hides) the Options window next to the main window's content
#[cfg(target_os = "windows")]
fn place_settings_win(main_window: &Window, app: &AppState) {
    SETTINGS_WIN.with(|s| {
        let s = s.borrow();
        let Some((_, win)) = s.as_ref() else { return };
        if app.overlay != OverlayState::SettingsOpen || main_window.is_minimized() {
            show_overlay_win32(win, 0, 0, 1, 1, false, false);
            SETTINGS_READY.store(false, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        if !SETTINGS_READY.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let (Ok(pos), scale) = (main_window.inner_position(), main_window.scale_factor()) else { return };
        let size = main_window.inner_size();
        let (w, h) = (size.width as f64, size.height as f64);
        let pw = (720.0 * scale).min(w * 0.94).max(1.0);
        // may be taller than a small Qrk window: only the screen limits it
        let screen = main_window.current_monitor().map(|m| (m.position().y as f64, m.size().height as f64));
        let ph = (*SETTINGS_H.lock().unwrap() * scale).min(screen.map_or(h, |s| s.1) * 0.92).max(1.0);
        let x = pos.x + ((w - pw) / 2.0).round() as i32;
        let mut y = pos.y as f64 + (h - ph) / 2.0;
        if let Some((top, height)) = screen {
            y = y.min(top + height * 0.96 - ph).max(top);
        }
        let y = y.round() as i32;
        apply_popup_backdrop(win, app.material, app.is_dark(), app.dark_shade);
        show_overlay_win32(win, x, y, pw.round() as i32, ph.round() as i32, true, false);
    });
}

#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
fn open_settings_win(
    elwt: &tao::event_loop::EventLoopWindowTarget<UserEvent>,
    main_window: &Window,
    web_context: &mut WebContext,
    app: &AppState,
    proxy: &EventLoopProxy<UserEvent>,
    pane: &str,
) {
    let safe = if !pane.is_empty() && pane.len() <= 24 && pane.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') { pane } else { "general" };
    if SETTINGS_WIN.with(|s| s.borrow().is_none()) {
        let Ok(win) = WindowBuilder::new()
            .with_title("Qrk Opciones")
            .with_decorations(false)
            .with_transparent(true)
            .with_resizable(false)
            .with_visible(false)
            .with_undecorated_shadow(false)
            .with_skip_taskbar(true)
            .build(elwt)
        else {
            return;
        };
        {
            use tao::platform::windows::WindowExtWindows;
            use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND};
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                GetWindowLongPtrW, SetLayeredWindowAttributes, SetWindowLongPtrW, GWLP_HWNDPARENT, GWL_EXSTYLE, LWA_ALPHA, WS_EX_LAYERED,
            };
            let hwnd = win.hwnd() as windows_sys::Win32::Foundation::HWND;
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, main_window.hwnd() as isize);
                let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | (WS_EX_LAYERED as isize));
                SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
                let corner: i32 = DWMWCP_ROUND as i32;
                DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE as u32, &corner as *const _ as *const _, 4);
            }
        }
        apply_window_theme(&win, app.is_dark(), app.dark_shade);
        let p = proxy.clone();
        let b = WebViewBuilder::new_with_web_context(web_context)
            .with_transparent(true)
            .with_background_color((0, 0, 0, 0))
            .with_html(UI_HTML)
            .with_initialization_script(&format!("window.__QRK_SETTINGS = true; window.__QRK_PANE = '{safe}';"))
            .with_ipc_handler(move |req| {
                if let Ok(cmd) = serde_json::from_str::<IpcCmd>(req.body()) {
                    let _ = p.send_event(UserEvent::Ipc(cmd));
                }
            })
            .with_browser_extensions_enabled(true)
            .with_additional_browser_args(browser_args());
        let Ok(wv) = b.build(&win) else { return };
        SETTINGS_WIN.with(|s| *s.borrow_mut() = Some((wv, win)));
    } else {
        SETTINGS_WIN.with(|s| {
            if let Some((wv, _)) = s.borrow().as_ref() {
                let _ = wv.evaluate_script(&format!("window.__qrkOpenSettings && window.__qrkOpenSettings('{safe}');"));
            }
        });
    }
    place_settings_win(main_window, app);
    SETTINGS_WIN.with(|s| {
        if let Some((_, win)) = s.borrow().as_ref() {
            win.set_focus();
        }
    });
}

static SIDEBAR_W: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(204);
fn sidebar_w() -> f64 {
    SIDEBAR_W.load(std::sync::atomic::Ordering::Relaxed) as f64
}
const TOPBAR_HEIGHT: f64 = 42.0;
const ANIM_DURATION_MS: f32 = 155.0;

#[cfg(target_os = "windows")]
static ORIG_MAIN_WNDPROC: AtomicIsize = AtomicIsize::new(0);
#[cfg(target_os = "windows")]
static OVERLAY_HWND_GLOBAL: AtomicIsize = AtomicIsize::new(0);
#[cfg(target_os = "windows")]
static EXT_POPUP_HWND_GLOBAL: AtomicIsize = AtomicIsize::new(0);

/// Known only to the script Qrk injects: what tells its real-click messages from a page's own.
fn gesture_key() -> &'static str {
    static KEY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    KEY.get_or_init(passwords::token)
}

const CONTENT_INIT_SCRIPT: &str = r#"
(() => {
  if (window.__qrkInjected) return;
  window.__qrkInjected = true;
  // Iframes only get hotkeys, scrollbar styling and YouTube ad pruning; the rest is per-tab.
  const isTop = window.top === window;
  // Saved before any page script runs, so a page cannot listen in on them
  const rawSend = window.chrome && window.chrome.webview ? window.chrome.webview.postMessage.bind(window.chrome.webview) : (s) => window.ipc.postMessage(s);
  const rawString = JSON.stringify;
  const onIdle = (fn, t = 450) => (window.requestIdleCallback ? requestIdleCallback(fn, { timeout: t }) : setTimeout(fn, 16));

  const post = (msg) => {
    try { window.ipc.postMessage(JSON.stringify(msg)); } catch (_) {}
  };

  // Turbo 1: Force font-display: swap on JS-loaded non-icon webfonts to eliminate FOIT invisible text
  const ICON_FONT_RE = /icon|symbol|awesome|fa-|codicon|glyph|dingbat|emoji|octicons|icomoon/i;
  if (typeof window.FontFace === 'function') {
    const OrigFontFace = window.FontFace;
    const PatchedFontFace = function(family, source, descriptors) {
      let desc = descriptors;
      if (window.__qrkTurbo !== false && !ICON_FONT_RE.test(String(family || ''))) {
        if (!desc || !desc.display || desc.display === 'auto' || desc.display === 'block') {
          desc = Object.assign({}, desc, { display: 'swap' });
        }
      }
      return new OrigFontFace(family, source, desc);
    };
    PatchedFontFace.prototype = OrigFontFace.prototype;
    Object.setPrototypeOf(PatchedFontFace, OrigFontFace);
    window.FontFace = PatchedFontFace;
  }

  // 1. Standard browser + Qrk hotkeys
  window.addEventListener('keydown', (e) => {
    const k = e.key.toLowerCase();
    if (e.key === 'Escape' && document.getElementById('__qrk_reader')) { e.preventDefault(); window.__qrkReader(); return; }
    if (e.ctrlKey && !e.altKey) {
      if (k === 'c' && e.shiftKey) { e.preventDefault(); post({ cmd: 'copy_clean_link' }); }
      else if (k === 'l') { e.preventDefault(); post({ cmd: 'hotkey_palette', new_tab: false }); }
      else if (k === 't' && !e.shiftKey) { e.preventDefault(); post({ cmd: 'hotkey_palette', new_tab: true }); }
      else if (k === 't' && e.shiftKey) { e.preventDefault(); post({ cmd: 'reopen_closed_tab' }); }
      else if (k === 'p' && e.shiftKey) { e.preventDefault(); post({ cmd: 'new_private_tab' }); }
      else if (k === 'p' && !e.shiftKey) { e.preventDefault(); window.print(); }
      else if (k === 'i' && e.shiftKey) { e.preventDefault(); post({ cmd: 'open_devtools' }); }
      else if (k === 'h') { e.preventDefault(); post({ cmd: 'hotkey_settings_pane', pane: 'history' }); }
      else if (k === 'j') { e.preventDefault(); post({ cmd: 'hotkey_settings_pane', pane: 'downloads' }); }
      else if (k === 'w') { e.preventDefault(); post({ cmd: 'hotkey_close_tab' }); }
      else if (k === 'r') { e.preventDefault(); location.reload(); }
      else if (k === 'd') { e.preventDefault(); post({ cmd: 'toggle_bookmark' }); }
      else if (k === 'f') { e.preventDefault(); window.__qrkToggleFind && window.__qrkToggleFind(); }
      else if (e.key === ',') { e.preventDefault(); post({ cmd: 'hotkey_settings_pane', pane: 'general' }); }
      else if (e.key === '=' || e.key === '+') { e.preventDefault(); post({ cmd: 'zoom_delta', delta: 0.1 }); }
      else if (e.key === '-') { e.preventDefault(); post({ cmd: 'zoom_delta', delta: -0.1 }); }
      else if (e.key === '0') { e.preventDefault(); post({ cmd: 'zoom_reset' }); }
      else if (e.key === 'Tab') { e.preventDefault(); post({ cmd: 'cycle_tab', reverse: e.shiftKey }); }
      else if (e.key >= '1' && e.key <= '9') { e.preventDefault(); post({ cmd: 'select_tab_index', index: parseInt(e.key, 10) - 1 }); }
    } else if (e.altKey && !e.ctrlKey) {
      if (k === 'l') { e.preventDefault(); post({ cmd: 'toggle_layout' }); }
      else if (k === 'c') { e.preventDefault(); post({ cmd: 'toggle_pin' }); }
      else if (k === 'm') { e.preventDefault(); post({ cmd: 'cycle_material' }); }
      else if (e.key === 'ArrowLeft') { e.preventDefault(); history.back(); }
      else if (e.key === 'ArrowRight') { e.preventDefault(); history.forward(); }
      else if (e.key === 'Home') { e.preventDefault(); post({ cmd: 'go_home' }); }
    } else if (e.key === 'F9') {
      e.preventDefault(); if (window.__qrkReader) window.__qrkReader();
    } else if (e.key === 'F5') {
      e.preventDefault(); location.reload();
    } else if (e.key === 'F12') {
      e.preventDefault(); post({ cmd: 'open_devtools' });
    }
  }, true);

  // 2. Native 8-direction borderless window resize (6px border) + top-zone drag (32px)
  const EDGE = 6;
  const getResizeDir = (x, y) => {
    const w = window.innerWidth, h = window.innerHeight;
    const L = x <= EDGE, R = x >= w - EDGE, T = y <= EDGE, B = y >= h - EDGE;
    if (T && L) return ['nw', 'nwse-resize'];
    if (T && R) return ['ne', 'nesw-resize'];
    if (B && L) return ['sw', 'nesw-resize'];
    if (B && R) return ['se', 'nwse-resize'];
    if (L) return ['w', 'ew-resize'];
    if (R) return ['e', 'ew-resize'];
    if (T) return ['n', 'ns-resize'];
    if (B) return ['s', 'ns-resize'];
    return null;
  };

  let lastEdgeSent = 0;
  let lastResizeCursor = '';
  if (isTop) window.addEventListener('mousemove', (e) => {
    const dir = getResizeDir(e.clientX, e.clientY);
    const cur = dir ? dir[1] : '';
    if (cur !== lastResizeCursor) {
      lastResizeCursor = cur;
      document.documentElement.style.cursor = cur;
    }

    const now = performance.now();
    if (now - lastEdgeSent < 110) return;
    const BAR_EDGE = 18;
    if (e.clientX <= BAR_EDGE) {
      lastEdgeSent = now;
      post({ cmd: 'edge_hit', edge: 'left' });
    } else if (e.clientY <= BAR_EDGE) {
      lastEdgeSent = now;
      post({ cmd: 'edge_hit', edge: 'top' });
    } else if (e.clientX >= innerWidth - 3) {
      lastEdgeSent = now;
      post({ cmd: 'edge_hit', edge: 'right' });
    } else if (e.clientY >= innerHeight - 6) {
      lastEdgeSent = now;
      post({ cmd: 'edge_hit', edge: 'bottom' });
    }
  }, { passive: true });

  const INTERACTIVE_SEL = 'a,button,input,textarea,select,label,[role="button"],[role="link"],[role="tab"],[contenteditable="true"],video,audio';
  if (isTop) window.addEventListener('mousedown', (e) => {
    if (e.button !== 0) return;
    const dir = getResizeDir(e.clientX, e.clientY);
    if (dir) {
      e.preventDefault();
      post({ cmd: 'resize_window', direction: dir[0] });
      return;
    }
    if (window.__qrkTopDrag === false || e.clientY > 18) return;
    const t = e.target;
    if (t && t.closest && t.closest(INTERACTIVE_SEL)) return;
    if (t && t instanceof Element && getComputedStyle(t).cursor === 'pointer') return;
    post({ cmd: 'drag_window' });
  });

  if (isTop) window.addEventListener('dblclick', (e) => {
    if (window.__qrkTopDrag === false || e.clientY > 18) return;
    const t = e.target;
    if (t && t.closest && t.closest(INTERACTIVE_SEL)) return;
    if (t && t instanceof Element && getComputedStyle(t).cursor === 'pointer') return;
    post({ cmd: 'maximize' });
  });

  // 3. Minimalist auto-hiding scrollbar + Ctrl+F find bar + cosmetic adblock + YouTube tweaks
  const injectOverlays = () => {
    const style = document.createElement('style');
    style.textContent = `
      html, body { scrollbar-width: none !important; }
      html::-webkit-scrollbar, body::-webkit-scrollbar {
        display: none !important; width: 0 !important; height: 0 !important;
      }
      #__qrk_sb {
        position: fixed !important; top: 0 !important; right: 3px !important; width: 5px !important;
        border-radius: 99px !important; background: rgba(145, 145, 145, 0.45) !important;
        box-shadow: 0 0 0 0.5px rgba(0, 0, 0, 0.2) !important;
        pointer-events: none !important; z-index: 2147483646 !important; opacity: 0 !important;
        transition: opacity 0.22s cubic-bezier(0.2, 0.9, 0.3, 1) !important;
        will-change: transform, opacity !important;
      }
      #__qrk_sb.show { opacity: 1 !important; }
      #__qrk_find {
        position: fixed !important; top: 12px !important; right: 16px !important; z-index: 2147483647 !important;
        display: none; align-items: center; gap: 6px; padding: 6px 10px; border-radius: 9px;
        background: rgba(22, 22, 22, 0.92); color: #f2f2f2; border: 1px solid rgba(255,255,255,0.14);
        box-shadow: 0 12px 32px rgba(0,0,0,0.45); backdrop-filter: blur(16px);
        font: 12.5px "Segoe UI Variable", "Segoe UI", sans-serif;
      }
      #__qrk_find.open { display: flex !important; }
      #__qrk_find input {
        width: 190px; background: transparent; border: none; outline: none; color: inherit; font: inherit;
      }
      #__qrk_find button {
        border: none; background: rgba(255,255,255,0.08); color: inherit; border-radius: 5px;
        width: 22px; height: 22px; cursor: pointer; font-size: 12px; line-height: 1;
      }
      #__qrk_find button:hover { background: rgba(255,255,255,0.16); }
    `;
    (document.head || document.documentElement).appendChild(style);

    if (isTop) {
      const thumb = document.createElement('div');
      thumb.id = '__qrk_sb';
      (document.body || document.documentElement).appendChild(thumb);
      let sbTimer = null;
      const updateThumb = () => {
        const doc = document.documentElement;
        const scrollH = Math.max(doc.scrollHeight, document.body ? document.body.scrollHeight : 0);
        const viewH = window.innerHeight;
        if (scrollH <= viewH + 2) { thumb.classList.remove('show'); return; }
        const thumbH = Math.max(32, Math.round(viewH * (viewH / scrollH)));
        const maxScroll = scrollH - viewH;
        const top = 4 + Math.round((window.scrollY / maxScroll) * (viewH - thumbH - 8));
        thumb.style.height = thumbH + 'px';
        thumb.style.transform = 'translate3d(0,' + top + 'px,0)';
        thumb.classList.add('show');
        clearTimeout(sbTimer);
        sbTimer = setTimeout(() => thumb.classList.remove('show'), 750);
      };
      window.addEventListener('scroll', updateThumb, { passive: true });
      window.addEventListener('resize', () => { if (thumb.classList.contains('show')) updateThumb(); }, { passive: true });
    }

    if (isTop) {
    const findBar = document.createElement('div');
    findBar.id = '__qrk_find';
    const findInput = document.createElement('input');
    findInput.type = 'text';
    findInput.placeholder = 'Buscar en la página...';
    const mkFindBtn = (d, title, txt) => {
      const b = document.createElement('button');
      b.dataset.d = d;
      b.setAttribute('aria-label', title);
      b.textContent = txt;
      return b;
    };
    findBar.append(
      findInput,
      mkFindBtn('prev', 'Anterior', '↑'),
      mkFindBtn('next', 'Siguiente', '↓'),
      mkFindBtn('close', 'Cerrar', '×')
    );
    (document.body || document.documentElement).appendChild(findBar);
    const doFind = (backwards) => {
      const q = findInput.value;
      if (q) window.find(q, false, backwards, true, false, false, false);
    };
    findInput.addEventListener('keydown', (e) => {
      if (e.key === 'Enter') { e.preventDefault(); doFind(e.shiftKey); }
      else if (e.key === 'Escape') { e.preventDefault(); findBar.classList.remove('open'); }
    });
    findBar.addEventListener('click', (e) => {
      const d = e.target && e.target.dataset && e.target.dataset.d;
      if (d === 'prev') doFind(true);
      else if (d === 'next') doFind(false);
      else if (d === 'close') findBar.classList.remove('open');
    });
    window.__qrkToggleFind = () => {
      findBar.classList.toggle('open');
      if (findBar.classList.contains('open')) { findInput.focus(); findInput.select(); }
    };
    }

    if (window.__qrkBlockTrackers !== false && location.protocol.startsWith('http')) {
      const adStyle = document.createElement('style');
      adStyle.textContent = `
        ins.adsbygoogle, [id^="google_ads_iframe"], iframe[src*="doubleclick.net"],
        iframe[src*="googlesyndication.com"], .ytd-ad-slot-renderer, ytd-promoted-sparkles-web-renderer {
          display: none !important;
        }
      `;
      (document.head || document.documentElement).appendChild(adStyle);
    }
  };

  // Zen Internet native CSS injector (keeps style anchored at end of <head>)
  let zenObserver = null;
  window.__qrkApplyWebCss = (css) => {
    const id = '__qrk_zen_web';
    const head = document.head || document.documentElement;
    if (!head) return;
    let el = document.getElementById(id);
    if (!css) {
      if (el) el.textContent = '';
      return;
    }
    if (!el) {
      el = document.createElement('style');
      el.id = id;
    }
    el.textContent = css;
    if (head.lastChild !== el) head.appendChild(el);
    if (!zenObserver) {
      zenObserver = new MutationObserver(() => {
        const cur = document.getElementById(id);
        if (cur && cur.textContent && head.lastChild !== cur) head.appendChild(cur);
      });
      zenObserver.observe(head, { childList: true });
    }
  };

  // Native YouTube in-stream ad pruner & YouTube Lite bridge (controlled by YouTube Tweaks)
  if (location.hostname.endsWith('youtube.com')) {
    const ytOn = (k) => { const c = window.__qrkYt; return !!(c && c.enabled && c[k]); };
    const pruneYtAds = (obj) => {
      if (!obj || typeof obj !== 'object') return obj;
      try {
        delete obj.adPlacements;
        delete obj.playerAds;
        delete obj.adSlots;
        delete obj.adBreakHeartbeatParams;
        if (obj.playerResponse && typeof obj.playerResponse === 'object') {
          delete obj.playerResponse.adPlacements;
          delete obj.playerResponse.playerAds;
          delete obj.playerResponse.adSlots;
        }
      } catch (_) {}
      return obj;
    };

    try {
      let _ytResp = window.ytInitialPlayerResponse;
      if (_ytResp && ytOn('ad_skip') && window.__qrkBlockTrackers !== false) pruneYtAds(_ytResp);
      Object.defineProperty(window, 'ytInitialPlayerResponse', {
        configurable: true,
        get() { return _ytResp; },
        set(v) {
          _ytResp = (ytOn('ad_skip') && window.__qrkBlockTrackers !== false) ? pruneYtAds(v) : v;
        }
      });
    } catch (_) {}

    // In-app navigations get their player data by several routes (fetch, XHR, arrays of responses);
    // all of them end in one of these two parsers.
    const pruneParsed = (v) => {
      if (!v || typeof v !== 'object' || !ytOn('ad_skip') || window.__qrkBlockTrackers === false) return v;
      if (Array.isArray(v)) { for (const x of v) if (x && x.playerResponse) pruneYtAds(x); return v; }
      return pruneYtAds(v);
    };
    const origParse = JSON.parse;
    JSON.parse = function() { return pruneParsed(origParse.apply(this, arguments)); };
    const origJson = Response.prototype.json;
    Response.prototype.json = function() { return origJson.call(this).then(pruneParsed); };

    const injectYtAdCss = () => {
      if (!document.documentElement || document.documentElement.dataset.qrkYtLite === '1') return;
      const head = document.head || document.documentElement;
      if (!head) return;
      let st = document.getElementById('__qrk_yt_adblock');
      if (!ytOn('ad_skip') || window.__qrkBlockTrackers === false) {
        if (st) st.textContent = '';
        return;
      }
      if (!st) {
        st = document.createElement('style');
        st.id = '__qrk_yt_adblock';
        head.appendChild(st);
      }
      st.textContent = [
        'ytd-ad-slot-renderer, ytd-in-feed-ad-layout-renderer, ytd-promoted-sparkles-web-renderer,',
        'ytd-display-ad-renderer, ytd-banner-promo-renderer, ytd-statement-banner-renderer,',
        'ytd-promoted-video-renderer, ytd-compact-promoted-video-renderer, ytd-merch-shelf-renderer,',
        '#player-ads, #masthead-ad, .ytp-ad-overlay-container, .ytp-ad-message-container,',
        'tp-yt-paper-dialog:has(ytd-enforcement-message-view-model) { display: none !important; }',
        '#movie_player.ad-showing video { opacity: 0 !important; }'
      ].join('\n');
    };
    window.__qrkSyncYtAdCss = injectYtAdCss;
    document.addEventListener('DOMContentLoaded', injectYtAdCss, { once: true });
    window.addEventListener('load', injectYtAdCss, { once: true });

    // YouTube Lite bridge: clear legacy YouTube Service Worker (which otherwise bypasses
    // WebView2 WebResourceRequested) and route SPA /watch clicks to a clean document load.
    if (isTop) {
      const maybeEnterYtLite = async () => {
        if (!ytOn('lite_mode')) return;
        if (document.documentElement.dataset.qrkYtLite === '1') return;
        try {
          if (navigator.serviceWorker && navigator.serviceWorker.getRegistrations) {
            const regs = await navigator.serviceWorker.getRegistrations();
            if (regs.length) await Promise.all(regs.map(r => r.unregister().catch(() => {})));
          }
        } catch (_) {}
        if (
          location.pathname === '/watch' &&
          /[?&]v=[^&]+/.test(location.search) &&
          !/[?&]qrk_full=1(&|$)/.test(location.search)
        ) {
          try {
            if (sessionStorage.getItem('__qrk_ytl_try') !== location.href) {
              sessionStorage.setItem('__qrk_ytl_try', location.href);
              location.replace(location.href);
            }
          } catch (_) {}
        }
      };
      document.addEventListener('DOMContentLoaded', () => { maybeEnterYtLite(); }, { once: true });
      window.addEventListener('yt-navigate-finish', () => { maybeEnterYtLite(); });
      try {
        const origPush = history.pushState;
        history.pushState = function() {
          const r = origPush.apply(this, arguments);
          setTimeout(maybeEnterYtLite, 0);
          return r;
        };
      } catch (_) {}
      document.addEventListener('click', (e) => {
        if (window.__qrkYoutubeLite === false) return;
        if (document.documentElement.dataset.qrkYtLite === '1') return;
        if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
        const path = e.composedPath ? e.composedPath() : [];
        const a = path.find(n => n && n.tagName === 'A' && n.href) || (e.target && e.target.closest ? e.target.closest('a[href]') : null);
        if (!a) return;
        try {
          const u = new URL(a.href, location.href);
          if (
            (u.hostname === 'www.youtube.com' || u.hostname === 'm.youtube.com' || u.hostname === 'youtube.com') &&
            u.pathname === '/watch' &&
            u.searchParams.get('v') &&
            u.searchParams.get('qrk_full') !== '1'
          ) {
            e.preventDefault();
            e.stopImmediatePropagation();
            try { sessionStorage.removeItem('__qrk_ytl_try'); } catch (_) {}
            location.assign(u.toString());
          }
        } catch (_) {}
      }, true);
    }

    // An ad that still gets through: never painted, and skipped as soon as the player flags it
    let adPlayer = null;
    const skipAd = () => {
      if (window.__qrkBlockTrackers === false) return;
      const player = document.getElementById('movie_player');
      if (player && player !== adPlayer) {
        adPlayer = player;
        new MutationObserver(skipAd).observe(player, { attributes: true, attributeFilter: ['class'] });
      }
      // YouTube's "ad blockers are not allowed" wall: it pauses the video and dims the page behind a
      // dialog. The dialog is already hidden by CSS; drop its scrim too and resume playback.
      const wall = document.querySelector('ytd-enforcement-message-view-model');
      if (wall) {
        (wall.closest('tp-yt-paper-dialog') || wall).remove();
        document.querySelectorAll('tp-yt-iron-overlay-backdrop').forEach((b) => {
          try { b.close && b.close(); } catch (_) {}
          b.classList.remove('opened');
          b.style.setProperty('display', 'none', 'important');
          setTimeout(() => b.style.removeProperty('display'), 2000);
        });
        const v = document.querySelector('#movie_player video');
        if (v && v.paused) v.play().catch(() => {});
      }
      if (player && player.classList.contains('ad-showing')) {
        const video = player.querySelector('video');
        if (video && isFinite(video.duration) && video.duration > 0) {
          video.muted = true;
          video.currentTime = video.duration;
        }
        const skip = document.querySelector('.ytp-skip-ad-button, .ytp-ad-skip-button, .ytp-ad-skip-button-modern');
        if (skip) skip.click();
      }
    };
    setInterval(skipAd, 350);
  }

  if (isTop && location.protocol.startsWith('http')) {
    const reqStyle = () => post({ cmd: 'request_web_style', host: location.hostname });
    reqStyle();
    document.addEventListener('DOMContentLoaded', reqStyle, { once: true });
    window.addEventListener('load', reqStyle, { once: true });
  }

  // 4. Ctrl/middle-click on a link: open it in a background tab that loads only when opened
  if (isTop) {
    const bgOpen = (e) => {
      if (!(e.button === 1 || (e.button === 0 && e.ctrlKey && !e.shiftKey && !e.altKey))) return;
      const a = e.target && e.target.closest && e.target.closest('a[href]');
      if (!a || !/^https?:/i.test(a.href)) return;
      e.preventDefault();
      e.stopImmediatePropagation();
      // Only a real click gets here with the key; a page can neither fake isTrusted nor see the string
      if (e.isTrusted) rawSend('{"cmd":"open_background","key":"__QRK_GESTURE__","url":' + rawString(a.href) + '}');
    };
    window.addEventListener('click', bgOpen, true);
    window.addEventListener('auxclick', bgOpen, true);
  }

  // 5. Thin loading bar (DOMContentLoaded -> load). No beforeunload: it would disable the back/forward cache.
  if (isTop && location.protocol.startsWith('http')) {
    window.addEventListener('pageshow', (e) => {
      if (e.persisted) {
        const b = document.getElementById('__qrk_load');
        if (b) b.remove();
        post({ cmd: 'painted' });
      }
    });
  }
  if (isTop && location.protocol.startsWith('http') && document.readyState !== 'complete') {
    const bar = document.createElement('div');
    bar.id = '__qrk_load';
    const s = bar.style;
    s.cssText = 'position:fixed;top:0;left:0;right:0;height:2px;z-index:2147483647;pointer-events:none;transform-origin:0 50%;transform:scaleX(0.08);opacity:1;background:linear-gradient(90deg,rgba(130,150,255,0),rgba(130,150,255,.85));transition:transform 6s cubic-bezier(.1,.7,.2,1),opacity .35s ease';
    document.addEventListener('DOMContentLoaded', () => {
      (document.body || document.documentElement).appendChild(bar);
      requestAnimationFrame(() => { s.transform = 'scaleX(0.85)'; });
    }, { once: true });
    window.addEventListener('load', () => {
      s.transition = 'transform .2s ease, opacity .35s ease .15s';
      s.transform = 'scaleX(1)';
      s.opacity = '0';
      setTimeout(() => bar.remove(), 700);
    }, { once: true });
  }

  // 6. Block autoplay with sound until the user has interacted with the page (muted autoplay is fine)
  document.addEventListener('play', (e) => {
    const v = e.target;
    if (window.__qrkBlockAutoplay === false || !(v instanceof HTMLMediaElement)) return;
    if (v.muted || v.volume === 0) return;
    const ua = navigator.userActivation;
    if (ua && !ua.hasBeenActive) v.pause();
  }, true);

  // 7. Reject cookie banners: known CMP buttons first, then a "reject" button inside a cookie/consent container
  const isConsentFrame = isTop || /consent|cmp|cookie|privacy|sp_message|didomi|onetrust|trustarc|sourcepoint/i.test(location.href + ' ' + (window.name || ''));
  if (isConsentFrame && location.protocol.startsWith('http') && !/oauth|authorize|signin|login/i.test(location.pathname)) {
    const CMP_SEL = [
      '#onetrust-reject-all-handler', '#didomi-notice-disagree-button',
      '#CybotCookiebotDialogBodyButtonDecline', '#CybotCookiebotDialogBodyLevelButtonLevelOptinDeclineAll',
      '.cky-btn-reject', '.cmplz-deny', '.fc-cta-do-not-consent', 'button.sp_choice_type_REJECT_ALL',
      '.osano-cm-denyAll', '.iubenda-cs-reject-btn', '#tarteaucitronAllDenied2', '.cc-deny',
      '[data-cookiefirst-action=reject]', '[data-testid=uc-deny-all-button]', '#axeptio_btn_dismiss',
      '#onetrust-pc-btn-handler.ot-pc-refuse-all-handler', '.ot-pc-refuse-all-handler', '#truste-consent-required', '.qc-cmp2-summary-buttons button[mode=secondary]',
      '#cookie-reject', '.cookie-reject', '.js-cookie-reject', '#reject-cookies', '[data-action=reject]', '[data-cookie-reject]', '#btn-cookie-decline'
    ].join(',');
    const REJECT_RE = /^(rechazar|denegar|no aceptar|no, gracias|continuar sin aceptar|reject|decline|deny|refuse|disagree|continue without (accepting|agreeing)|tout refuser|refuser|continuer sans accepter|alle ablehnen|ablehnen|nur (notwendige|erforderliche)|rifiuta|rechazar y cerrar)( (all|todo|todas|todos|everything|non-essential|optional|opcionales|no esenciales|all cookies|cookies|las cookies|todas las cookies|non-essential cookies|optional cookies|cookies opcionales|cookies no esenciales))*$|^(solo|sólo|usar solo|aceptar solo|accept only|only|use only|allow only|necessary|essential|required|reject non-essential)( las| the)?( cookies)?( (necesarias|esenciales|necessary|essential|required))?( cookies)?( only)?$/i;
    const BOX_RE = /cookie|consent|gdpr|rgpd|didomi|onetrust|cmp|privacy|banner|notice/i;
    const visible = (el) => el.getClientRects().length > 0;
    const MANAGE_RE = /^(configurar|gestionar|personalizar|ajustes|configuración|preferencias|más opciones|ver opciones|opciones|(configurar|gestionar|personalizar|ajustar) (las )?(cookies|preferencias|opciones)|manage|customi[sz]e|settings|preferences|more options|options|(manage|customi[sz]e|set|cookie) (cookies|preferences|options|settings)|paramétrer|gérer|personnaliser|einstellungen|verwalten|anpassen|impostazioni|gestisci|personalizza)$/i;
    const OBJECT_RE = /^(rechazar todo|rechazar todas|oponerse a todo|desactivar todo|reject all|object to all|disagree to all|disable all|turn off all|deny all|refuse all|tout refuser|alle ablehnen)$/i;
    const SAVE_RE = /^(guardar|confirmar|aceptar selección|aceptar la selección|guardar (y salir|preferencias|ajustes|selección|configuración|cambios)|confirmar (mis )?(elecciones|selección|preferencias|opciones)|save|save (and exit|& exit|preferences|settings|choices)|confirm( my)? (choices|selection)|accept selected|allow selection|enregistrer|speichern|auswahl bestätigen|salva)$/i;
    const btnText = (b) => (b.innerText || b.value || '').replace(/\s+/g, ' ').trim().replace(/[.!]$/, '');
    const inBox = (el, depth) => {
      if (/^consent\./.test(location.hostname)) return true;
      for (let p = el, i = 0; p && i < depth; p = p.parentElement, i++) {
        const cls = typeof p.className === 'string' ? p.className : '';
        if (BOX_RE.test((p.id || '') + ' ' + cls + ' ' + ((p.getAttribute && p.getAttribute('aria-label')) || ''))) return true;
      }
      return false;
    };
    const findBtn = (re) => {
      for (const b of document.querySelectorAll('button,a,[role=button],input[type=button],input[type=submit]')) {
        const t = btnText(b);
        if (t && t.length <= 40 && re.test(t) && visible(b) && inBox(b, 12)) return b;
      }
      return null;
    };
    const isOn = (t) => t.checked === true || t.getAttribute('aria-checked') === 'true';
    const shown = (t) => visible(t) || (t.parentElement && visible(t.parentElement)) || (t.labels && t.labels[0] && visible(t.labels[0]));
    const inPanel = (t) => shown(t) && inBox(t, 14);
    // Optional switches still on (required ones are disabled and stay on, by design)
    const tgl = () => Array.from(document.querySelectorAll('input[type=checkbox],[role=switch],[role=checkbox]'))
      .filter(t => !t.disabled && t.getAttribute('aria-disabled') !== 'true' && isOn(t) && inPanel(t));
    let done = false, tries = 0, timer = null, managed = false;
    const attempt = () => {
      timer = null;
      if (done || window.__qrkCookieReject === false) return;
      let btn = Array.from(document.querySelectorAll(CMP_SEL)).find(visible);
      if (!btn) { // Usercentrics keeps its dialog in a shadow root
        const sr = document.querySelector('#usercentrics-root');
        btn = sr && sr.shadowRoot && sr.shadowRoot.querySelector('[data-testid=uc-deny-all-button]');
      }
      if (!btn) {
        const consentHost = /^consent\./.test(location.hostname);
        for (const b of document.querySelectorAll('button,a,[role=button],input[type=button],input[type=submit]')) {
          const t = (b.innerText || b.value || '').replace(/\s+/g, ' ').trim().replace(/[.!]$/, '');
          if (!t || t.length > 40 || !REJECT_RE.test(t) || !visible(b)) continue;
          let ok = consentHost;
          for (let p = b, i = 0; p && i < 10 && !ok; p = p.parentElement, i++) {
            const cls = typeof p.className === 'string' ? p.className : '';
            ok = BOX_RE.test((p.id || '') + ' ' + cls + ' ' + ((p.getAttribute && p.getAttribute('aria-label')) || ''));
            // or the banner simply talks about cookies
            if (!ok && i >= 1 && p.innerText && p.innerText.length < 1500 && /cookies?/i.test(p.innerText)) ok = true;
          }
          if (ok) { btn = b; break; }
        }
      }
      if (btn) { done = true; obs.disconnect(); btn.click(); return; }
      // No reject button: open "Manage/Configure", then refuse everything there. Nothing is hidden or
      // forced, so a banner we cannot read stays on screen for the user to deal with.
      if (!managed) {
        const m = findBtn(MANAGE_RE);
        if (m) { managed = true; m.click(); setTimeout(attempt, 800); }
        return;
      }
      const all = findBtn(OBJECT_RE);
      if (all) { done = true; obs.disconnect(); all.click(); return; }
      const on = tgl();
      if (on.length) { on.forEach(t => t.click()); setTimeout(attempt, 400); return; }
      const save = findBtn(SAVE_RE);
      // Only save once every optional switch is off: never confirm a half-cleared panel
      if (save && !tgl().length) { done = true; obs.disconnect(); save.click(); }
    };
    const obs = new MutationObserver(() => {
      if (!timer && !done && ++tries < 60) timer = setTimeout(attempt, 250);
    });
    const startCookies = () => {
      attempt();
      if (done) return;
      obs.observe(document.documentElement, { childList: true, subtree: true });
      setTimeout(() => obs.disconnect(), 15000);
    };
    if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', () => onIdle(startCookies, 400), { once: true });
    else onIdle(startCookies, 400);
  }

  // 8. Reader mode (F9): copies the main text block into a clean overlay, built with DOM APIs only
  if (isTop) {
    window.__qrkReader = () => {
      const open = document.getElementById('__qrk_reader');
      if (open) { open.remove(); document.documentElement.style.overflow = ''; return; }
      const score = new Map();
      for (const p of document.querySelectorAll('p')) {
        const len = p.textContent.trim().length;
        if (len >= 40 && p.parentElement) score.set(p.parentElement, (score.get(p.parentElement) || 0) + len);
      }
      let root = null, best = 0;
      for (const [el, n] of score) if (n > best) { best = n; root = el; }
      const art = document.querySelector('article');
      if (art && root && art.contains(root) && art.textContent.length < best * 3) root = art;
      if (!root || best < 400) return;
      const dark = (window.__qrkTheme || window.__qrkInitialTheme) === 'dark';
      const ov = document.createElement('div');
      ov.id = '__qrk_reader';
      const st = document.createElement('style');
      st.textContent = '#__qrk_reader{position:fixed;inset:0;z-index:2147483646;overflow:auto;background:' + (dark ? '#161616' : '#f7f5f0') + ';color:' + (dark ? '#e4e2dd' : '#23211e') + ';font:19px/1.72 Charter,"Iowan Old Style",Georgia,serif}'
        + '#__qrk_reader article{max-width:68ch;margin:0 auto;padding:72px 28px 120px}'
        + '#__qrk_reader h1{font:600 2em/1.2 "Segoe UI Variable","Segoe UI",sans-serif;margin:0 0 1em}'
        + '#__qrk_reader h2,#__qrk_reader h3,#__qrk_reader h4{font-family:"Segoe UI Variable","Segoe UI",sans-serif;line-height:1.3;margin:1.6em 0 .5em}'
        + '#__qrk_reader img,#__qrk_reader figure{max-width:100%;height:auto;margin:1.2em 0;border-radius:6px}'
        + '#__qrk_reader pre{overflow:auto;padding:12px;border-radius:6px;background:' + (dark ? '#222' : '#ece9e2') + ';font-size:.8em}'
        + '#__qrk_reader a{color:inherit;text-decoration-color:' + (dark ? '#777' : '#aaa') + '}'
        + '#__qrk_reader blockquote{margin:1em 0;padding-left:1em;border-left:3px solid ' + (dark ? '#444' : '#ccc') + '}';
      const box = document.createElement('article');
      const h = document.createElement('h1');
      h.textContent = document.title;
      box.append(h);
      for (const n of root.querySelectorAll('h1,h2,h3,h4,p,ul,ol,blockquote,pre,figure,img')) {
        const outer = n.parentElement && n.parentElement.closest('ul,ol,blockquote,pre,figure');
        if (outer && root.contains(outer)) continue;
        if (n.tagName === 'IMG' && !(n.currentSrc || n.src)) continue;
        const c = n.cloneNode(true);
        c.querySelectorAll('script,style,iframe,button,form,svg,noscript').forEach(x => x.remove());
        for (const el of [c, ...c.querySelectorAll('*')]) { el.removeAttribute('style'); el.removeAttribute('class'); }
        box.append(c);
      }
      ov.append(st, box);
      document.documentElement.append(ov);
      document.documentElement.style.overflow = 'hidden';
      ov.tabIndex = -1;
      ov.focus();
    };
  }

  // 8a. First paint: until then the tab's webview is opaque
  if (isTop) {
    const painted = () => requestAnimationFrame(() => requestAnimationFrame(() => post({ cmd: 'painted' })));
    if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', painted, { once: true }); else painted();
  }

  // 8b. Page language (html lang / content-language), so the bar can offer translation
  if (isTop && location.protocol.startsWith('http')) {
    let sentLang = null;
    // shortcut: stopword vote when the page declares no language, only a handful of languages, upgrade if more are needed
    const guessLang = () => {
      if (!document.body) return '';
      const words = (document.body.innerText || '').slice(0, 4000).toLowerCase().match(/[a-zàâçéèêëîïôûùüœäöß]+/g) || [];
      const sw = {
        en: 'the and of to in is that for with you are this on it as your',
        es: 'el la de que y en los las del por con una para es un se',
        fr: 'le la les des et est une pour dans que qui pas sur au avec',
        de: 'der die und das ist nicht ein eine mit den zu von für auf',
        it: 'il lo la di che e per un una con non sono del della le',
        pt: 'o a os as de que e do da em um uma para com não'
      };
      let best = '', top = 0;
      for (const k in sw) { const set = new Set(sw[k].split(' ')); const n = words.reduce((a, w) => a + (set.has(w) ? 1 : 0), 0); if (n > top) { top = n; best = k; } }
      return words.length > 30 && top / words.length > 0.08 ? best : '';
    };
    const sendLang = () => {
      const m = document.querySelector('meta[http-equiv="content-language" i]');
      const l = (document.documentElement.lang || (m && m.content) || guessLang()).trim().toLowerCase();
      if (l && l !== sentLang) { sentLang = l; post({ cmd: 'page_lang', lang: l }); }
    };
    if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', () => onIdle(sendLang, 600), { once: true }); else onIdle(sendLang, 600);
    window.addEventListener('load', () => setTimeout(() => { sentLang = null; onIdle(sendLang, 800); }, 800), { once: true });
  }

  // 9. Visible text for "search in open tabs" / full-text history (sent once per load)
  if (isTop && location.protocol.startsWith('http')) {
    window.addEventListener('load', () => setTimeout(() => {
      const b = document.body;
      if (b) post({ cmd: 'page_text', text: (b.innerText || '').slice(0, 20000) });
    }, 1500), { once: true });
  }

  // 10. Passwords: form detection, save prompt and account chooser.
  // Rust decides from the sending document's URL. Only the account chooser lives in the page; "save?" is a native window.
  if (isTop && location.protocol.startsWith('http')) {
    const attachShadow = Element.prototype.attachShadow;
    const mk = Document.prototype.createElement.bind(document);
    const vis = (el) => el.getClientRects().length > 0;
    const USER_RE = /user|email|mail|login|account|identifier|usuario|correo/i;
    let asked = false, mo = null, lastUser = '', sentPw = '', card = null, cardTimer = 0;
    const check = () => {
      if (asked || !document.querySelector('input[type=password]')) return;
      asked = true;
      if (mo) mo.disconnect();
      post({ cmd: 'login_form' });
    };
    window.addEventListener('load', () => {
      check();
      if (asked || !document.body) return;
      let t = 0;
      mo = new MutationObserver(() => { if (!t) t = setTimeout(() => { t = 0; check(); }, 300); });
      mo.observe(document.body, { childList: true, subtree: true });
      setTimeout(() => mo && mo.disconnect(), 20000);
    }, { once: true });

    // Remember the username across 2-step logins (email first, password on the next screen)
    document.addEventListener('change', (e) => {
      const t = e.target;
      if (t instanceof HTMLInputElement && t.value && (t.type === 'email' || (t.type === 'text' && USER_RE.test(t.name + ' ' + t.id + ' ' + t.autocomplete)))) lastUser = t.value;
    }, true);
    const capture = () => {
      const pw = [...document.querySelectorAll('input[type=password]')].find((p) => p.value && vis(p));
      if (!pw || pw.value === sentPw) return;
      let user = '';
      for (const c of (pw.form || document).querySelectorAll('input[type=email],input[type=text],input[type=tel],input:not([type])')) {
        if (vis(c) && c.value && (c.compareDocumentPosition(pw) & Node.DOCUMENT_POSITION_FOLLOWING)) user = c.value;
      }
      sentPw = pw.value;
      post({ cmd: 'login_submit', username: user || lastUser, password: pw.value });
    };
    document.addEventListener('submit', capture, true);
    document.addEventListener('keydown', (e) => { if (e.key === 'Enter' && e.target instanceof HTMLInputElement) capture(); }, true);
    document.addEventListener('click', (e) => { const t = e.target; if (t && t.closest && t.closest('button,input[type=submit],[role=button]')) capture(); }, true);

    const closeCard = () => { clearTimeout(cardTimer); if (card) { card.remove(); card = null; } };
    const showCard = (token, title, buttons, ttl) => {
      closeCard();
      card = mk('qrk-pw');
      const root = attachShadow.call(card, { mode: 'closed' });
      root.innerHTML = '<style>' +
        '.c{position:fixed;top:12px;right:12px;z-index:2147483647;max-width:320px;padding:12px;border-radius:12px;' +
        'background:rgba(28,28,30,.96);color:rgba(255,255,255,.92);font:13px/1.35 system-ui,sans-serif;' +
        'box-shadow:0 8px 28px rgba(0,0,0,.35);border:1px solid rgba(255,255,255,.08)}' +
        '.t{margin-bottom:10px;word-break:break-all}.b{display:flex;flex-wrap:wrap;gap:6px}' +
        'button{all:unset;cursor:pointer;padding:5px 10px;border-radius:7px;background:rgba(255,255,255,.08)}' +
        'button:hover{background:rgba(255,255,255,.16)}button.p{background:rgba(255,255,255,.9);color:rgba(0,0,0,.9)}' +
        '</style><div class="c"><div class="t"></div><div class="b"></div></div>';
      root.querySelector('.t').textContent = title;
      const row = root.querySelector('.b');
      for (const [label, action, primary] of buttons) {
        const b = mk('button');
        b.textContent = label;
        if (primary) b.className = 'p';
        b.addEventListener('click', () => { if (action !== 'dismiss') post({ cmd: 'pw_answer', token, action }); closeCard(); });
        row.appendChild(b);
      }
      document.documentElement.appendChild(card);
      cardTimer = setTimeout(closeCard, ttl);
    };
    Object.defineProperty(window, '__qrkPwChoose', {
      value: (token, users) => showCard(token, 'Iniciar sesión como…',
        users.map((u) => [u || '(sin usuario)', 'fill:' + u]).concat([['×', 'dismiss']]), 15000),
    });
  }

  // 10b. YouTube Tweaks: clean UI CSS + default theater mode + block live chat + native PiP button
  if (isTop && /(^|\.)youtube\.com$/i.test(location.hostname)) {
    const ytOn = (k) => { const c = window.__qrkYt; return !!(c && c.enabled && c[k]); };
    const setWideCookie = () => {
      if (!ytOn('theater_mode')) return;
      try { document.cookie = 'wide=1; path=/; domain=.youtube.com; max-age=31536000; SameSite=Lax'; } catch (_) {}
    };
    setWideCookie();

    const setStyleTag = (id, css) => {
      try {
        const host = document.head || document.documentElement;
        if (!host) return;
        let el = document.getElementById(id);
        if (!css) { if (el) el.textContent = ''; return; }
        if (!el) { el = document.createElement('style'); el.id = id; host.appendChild(el); }
        el.textContent = css;
      } catch (_) {}
    };

    const YT_CLEAN_UI_CSS = `
      ytd-app:has(ytd-watch-flexy:not([hidden])) #page-manager { margin-top: 0 !important; }
      ytd-watch-flexy #ytd-player, ytd-watch-flexy #player-container,
      ytd-watch-flexy .html5-video-player, ytd-watch-flexy video {
        border: none !important; border-radius: 0 !important; outline: none !important; box-shadow: none !important;
      }
      ytd-watch-flexy[theater] #full-bleed-container,
      ytd-watch-flexy[theater] #player-full-bleed-container,
      ytd-watch-flexy[theater] #movie_player {
        overflow: hidden !important;
      }
      ytd-watch-flexy[theater] video.html5-main-video {
        transform: scale(1.002) !important;
        transform-origin: top left !important;
      }
      #cinematics-container, #cinematics { display: none !important; }
      ytd-app:has(ytd-watch-flexy:not([hidden])) #masthead-container {
        position: fixed !important; top: 0 !important; left: 0 !important; right: 0 !important; z-index: 2020 !important;
        opacity: 0 !important; transform: translateY(-100%) !important; pointer-events: none !important;
        transition: opacity 0.25s cubic-bezier(0.4, 0, 0.2, 1), transform 0.25s cubic-bezier(0.4, 0, 0.2, 1) !important;
      }
      ytd-app:has(ytd-watch-flexy:not([hidden])) #masthead-container #background.ytd-masthead {
        background-color: transparent !important;
      }
      ytd-app:has(ytd-watch-flexy:not([hidden])) #masthead-container::before {
        content: "" !important; position: fixed !important; top: 100% !important; left: 0 !important; right: 0 !important;
        height: 40px !important; pointer-events: auto !important; z-index: 2021 !important;
      }
      /* shown: the strip must not sit over the buttons (hover stays through the container's own children) */
      ytd-app:has(ytd-watch-flexy:not([hidden])):has(ytd-watch-flexy #movie_player:not(.ytp-autohide)) #masthead-container::before,
      ytd-app:has(ytd-watch-flexy:not([hidden])) #masthead-container:hover::before,
      ytd-app:has(ytd-watch-flexy:not([hidden])) #masthead-container:focus-within::before { pointer-events: none !important; }
      ytd-app:has(ytd-watch-flexy:not([hidden])):has(ytd-watch-flexy #movie_player:not(.ytp-autohide)) #masthead-container,
      ytd-app:has(ytd-watch-flexy:not([hidden])) #masthead-container:hover,
      ytd-app:has(ytd-watch-flexy:not([hidden])) #masthead-container:focus-within {
        opacity: 1 !important; transform: translateY(0) !important; pointer-events: auto !important;
      }
    `;
    const YT_NOCHAT_CSS = 'ytd-live-chat-frame,#chat-container,#panels-full-bleed-container:has(ytd-live-chat-frame){display:none!important;width:0!important;height:0!important;min-width:0!important;max-width:0!important;overflow:hidden!important}ytd-watch-flexy[theater]{--ytd-watch-flexy-panel-max-width:0px!important;--ytd-watch-flexy-chat-width:0px!important}';

    const applyYtStyles = () => {
      setStyleTag('__qrk_yt_clean_ui', ytOn('clean_player_ui') ? YT_CLEAN_UI_CSS : '');
      setStyleTag('__qrk_yt_nochat', ytOn('block_live_chat') ? YT_NOCHAT_CSS : '');
      try { if (window.__qrkSyncYtAdCss) window.__qrkSyncYtAdCss(); } catch (_) {}
    };
    applyYtStyles();
    document.addEventListener('readystatechange', applyYtStyles);

    let lastWatchUrl = '', userToggledSize = false;
    let ytRetryTimer = 0, ytRetries = 0;

    document.addEventListener('click', (e) => {
      if (!e.isTrusted || !e.target || !e.target.closest) return;
      if (e.target.closest('.ytp-size-button')) userToggledSize = true;
    }, true);

    const isWatchPage = () => location.pathname === '/watch' || location.pathname.startsWith('/live/');

    const ensureYtTheater = () => {
      if (!ytOn('theater_mode') || !isWatchPage() || document.fullscreenElement || userToggledSize) return true;
      const flexy = document.querySelector('ytd-watch-flexy');
      if (!flexy) return false;
      if (flexy.hasAttribute('theater')) return true;
      const btn = document.querySelector('#movie_player .ytp-size-button, .ytp-size-button');
      if (!btn || btn.offsetParent === null) return false;
      setWideCookie();
      btn.click();
      return flexy.hasAttribute('theater');
    };

    const ensureYtNoChat = () => {
      if (!ytOn('block_live_chat') || !isWatchPage()) return true;
      const flexy = document.querySelector('ytd-watch-flexy');
      if (flexy) {
        if (flexy.hasAttribute('live-chat-present-and-expanded')) flexy.removeAttribute('live-chat-present-and-expanded');
        if (flexy.hasAttribute('panel-expanded')) flexy.removeAttribute('panel-expanded');
        if (flexy.hasAttribute('should-stamp-chat')) flexy.removeAttribute('should-stamp-chat');
      }
      for (const chat of document.querySelectorAll('ytd-live-chat-frame')) {
        if (!chat.hasAttribute('collapsed')) chat.setAttribute('collapsed', '');
        chat.style.setProperty('display', 'none', 'important');
      }
      const cc = document.getElementById('chat-container');
      if (cc) cc.style.display = 'none';
      return true;
    };

    const ensureYtPipBtn = () => {
      const existing = document.querySelector('.qrk-yt-pip-btn');
      if (!ytOn('pip_button')) {
        if (existing) existing.remove();
        return;
      }
      const right = document.querySelector('.ytp-right-controls');
      if (!right || existing) return;
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'ytp-button qrk-yt-pip-btn';
      btn.setAttribute('aria-label', 'Desenganchar vídeo (PiP)');
      btn.style.display = 'inline-flex';
      btn.style.alignItems = 'center';
      btn.style.justifyContent = 'center';
      btn.style.verticalAlign = 'top';
      const ns = 'http://www.w3.org/2000/svg';
      const svg = document.createElementNS(ns, 'svg');
      svg.setAttribute('viewBox', '0 0 36 36');
      svg.setAttribute('width', '100%');
      svg.setAttribute('height', '100%');
      const outer = document.createElementNS(ns, 'path');
      outer.setAttribute('fill', '#fff');
      outer.setAttribute('d', 'M25 17h-8v6h8v-6zm4-6H7c-1.1 0-2 .9-2 2v10c0 1.1.9 2 2 2h22c1.1 0 2-.9 2-2V13c0-1.1-.9-2-2-2zm0 12H7V13h22v10z');
      svg.appendChild(outer);
      btn.appendChild(svg);
      btn.addEventListener('click', (e) => {
        e.stopPropagation();
        const v = document.querySelector('#movie_player video, video.html5-main-video, video');
        if (!v) return;
        if (document.pictureInPictureElement) {
          document.exitPictureInPicture().catch(() => {});
        } else {
          v.disablePictureInPicture = false;
          v.requestPictureInPicture().catch(() => {});
        }
      });
      const anchor = right.querySelector('.ytp-size-button') || right.querySelector('.ytp-fullscreen-button');
      if (anchor && anchor.parentNode) anchor.parentNode.insertBefore(btn, anchor);
      else right.appendChild(btn);
    };

    const runYtSync = () => {
      if (location.href !== lastWatchUrl) {
        lastWatchUrl = location.href;
        userToggledSize = false;
        ytRetries = 0;
        setWideCookie();
      }
      applyYtStyles();
      try { ensureYtPipBtn(); } catch (_) {}
      let thOk = false;
      try { thOk = ensureYtTheater(); } catch (_) {}
      try { ensureYtNoChat(); } catch (_) {}
      if (!thOk && ytRetries < 35) {
        ytRetries++;
        clearTimeout(ytRetryTimer);
        ytRetryTimer = setTimeout(runYtSync, 320);
      }
    };
    window.__qrkApplyYtTweaks = () => { ytRetries = 0; runYtSync(); };

    let ytTick = 0;
    const syncYt = () => {
      if (ytTick) return;
      ytTick = setTimeout(() => { ytTick = 0; runYtSync(); }, 180);
    };
    window.addEventListener('yt-navigate-start', setWideCookie);
    window.addEventListener('yt-navigate-finish', () => { ytRetries = 0; syncYt(); });
    window.addEventListener('yt-page-data-updated', () => { ytRetries = 0; syncYt(); });
    const bootYt = () => {
      syncYt();
      new MutationObserver(syncYt).observe(document.body || document.documentElement, { childList: true, subtree: true });
    };
    if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', bootYt, { once: true });
    else bootYt();
  }

  // 11. Link prefetch driven by mouse intent. WebView2 does not prerender, so only the HTML is fetched
  // (nothing runs until the click). Same-origin only: anything earlier than a click towards another
  // origin would hand that server the user's IP.
  if (isTop && location.protocol.startsWith('http')) {
    const UNSAFE_URL_RE = /log-?out|sign-?out|salir|cerrar|delete|remove|destroy|borrar|eliminar|unsubscribe|baja|cart|carrito|checkout|buy|comprar|pay|pagar|auth|log-?in|sign-?in|callback|download|descarga|\/api\/|[?&](token|sig|signature|key|nonce|csrf|action|do)=|\.(zip|rar|7z|exe|msi|dmg|iso|pdf|torrent)(\?|$)/i;
    const UNSAFE_TEXT_RE = /log ?out|sign ?out|cerrar sesi|salir|desconect|delete|remove|borrar|eliminar|quitar|unsubscribe|darse de baja|cancel|\bbuy\b|comprar|\bpay\b|pagar|confirm|aceptar|descargar|download/i;
    const rules = [];
    const done = new Set();
    const preconnected = new Set();
    const prefetch = (a, u) => {
      if (done.has(u.href) || (navigator.connection && navigator.connection.saveData)) return;
      if (u.pathname === location.pathname && u.search === location.search) return;
      if (a.hasAttribute('download') || a.matches('[rel~=nofollow], [data-method], [data-turbo-method]')) return;
      let path = u.pathname + u.search;
      try { path = decodeURIComponent(path); } catch (_) {}
      const label = [a.textContent, a.getAttribute('aria-label'), a.title].join(' ');
      if (UNSAFE_URL_RE.test(path) || UNSAFE_TEXT_RE.test(label)) return;
      if (!HTMLScriptElement.supports || !HTMLScriptElement.supports('speculationrules')) return;
      done.add(u.href);
      const s = document.createElement('script');
      s.type = 'speculationrules';
      const nonceEl = document.querySelector('script[nonce]');
      if (nonceEl && nonceEl.nonce) s.nonce = nonceEl.nonce;
      s.textContent = JSON.stringify({ prefetch: [{ urls: [u.href], eagerness: 'immediate' }] });
      (document.head || document.documentElement).appendChild(s);
      // Removing a rule cancels its speculation: only the two latest guesses stay alive
      rules.push([s, u.href]);
      if (rules.length > 2) { const [old, href] = rules.shift(); old.remove(); done.delete(href); }
    };
    const preconnect = (origin) => {
      if (preconnected.has(origin) || preconnected.size >= 24) return;
      preconnected.add(origin);
      const pc = document.createElement('link');
      pc.rel = 'preconnect';
      pc.href = origin;
      pc.dataset.qrk = '1';
      (document.head || document.documentElement).appendChild(pc);
    };
    // On a search engine the links were chosen by the engine, so hovering a result may warm its server
    const engine = /^(www\.google\.(com|[a-z]{2}|co\.[a-z]{2}|com\.[a-z]{2})|www\.bing\.com|duckduckgo\.com)$/.test(location.hostname);
    const resultOrigin = (u) => {
      if (!engine) return null;
      if (u.origin !== location.origin) return u.origin;
      // Bing wraps results in /ck/a?u=a1<base64url of the target>
      const w = u.pathname === '/ck/a' && u.searchParams.get('u');
      if (!w || !w.startsWith('a1')) return null;
      try { return new URL(atob(w.slice(2).replace(/-/g, '+').replace(/_/g, '/'))).origin; } catch (_) { return null; }
    };
    const linkAt = (node) => {
      const a = node && node.closest && node.closest('a[href]');
      if (!a) return null;
      try {
        const u = new URL(a.href, location.href);
        return u.protocol === 'http:' || u.protocol === 'https:' ? [a, u] : null;
      } catch (_) { return null; }
    };
    let hoverTimer = 0, hoverAnchor = null;
    window.addEventListener('pointerover', (e) => {
      const l = linkAt(e.target);
      if ((l && l[0]) === hoverAnchor) return;
      clearTimeout(hoverTimer);
      hoverAnchor = l && l[0];
      if (!l) return;
      const far = resultOrigin(l[1]);
      if (far) hoverTimer = setTimeout(() => preconnect(far), 65);
      else if (l[1].origin === location.origin) hoverTimer = setTimeout(() => prefetch(l[0], l[1]), 80);
    }, { passive: true });
    let px = 0, py = 0, pt = 0, pv = 0, aimed = null;
    window.addEventListener('pointermove', (e) => {
      if (e.pointerType !== 'mouse') return;
      const t = e.timeStamp, dt = t - pt;
      if (dt < 30) return;
      const vx = (e.clientX - px) / dt, vy = (e.clientY - py) / dt, v = Math.hypot(vx, vy);
      const braking = dt < 120 && pv > 0.3 && v < pv * 0.8;
      px = e.clientX; py = e.clientY; pt = t; pv = dt < 120 ? v : 0;
      if (!braking) { aimed = null; return; }
      // Braking: look where the pointer will be in ~120 ms; two samples in a row on one link = intent
      const l = linkAt(document.elementFromPoint(px + vx * 120, py + vy * 120)) || linkAt(e.target);
      if (l && l[0] === aimed && l[1].origin === location.origin) prefetch(l[0], l[1]);
      aimed = l && l[0];
    }, { passive: true });
    window.addEventListener('pointerdown', (e) => {
      if (e.button !== 0) return;
      const l = linkAt(e.target);
      if (!l) return;
      const far = resultOrigin(l[1]);
      if (far) return preconnect(far);
      if (l[1].origin === location.origin) return prefetch(l[0], l[1]);
      preconnect(l[1].origin);
    }, { passive: true });
  }

  // 12. Turbo Mode (enabled by default): CSS font-display swap + async image decoding + off-screen lazy media/iframes
  if (location.protocol.startsWith('http')) {
    const CRITICAL_IFRAME_RE = /auth|login|signin|sso|oauth|captcha|challenge|turnstile|recaptcha|hcaptcha|stripe|paypal|checkout|pay/i;
    let imgSeen = 0;

    const patchFonts = () => {
      if (window.__qrkTurbo === false) return;
      try {
        if (document.fonts && document.fonts.forEach) {
          document.fonts.forEach((f) => {
            if (f && !ICON_FONT_RE.test(f.family || '') && (!f.display || f.display === 'auto' || f.display === 'block')) {
              try { f.display = 'swap'; } catch (_) {}
            }
          });
        }
      } catch (_) {}
      try {
        for (const sheet of document.styleSheets) {
          let rules;
          try { rules = sheet.cssRules; } catch (_) { continue; }
          if (!rules) continue;
          for (const r of rules) {
            if (r.type === 5 && r.style) {
              const fam = r.style.getPropertyValue('font-family') || '';
              const cur = (r.style.getPropertyValue('font-display') || '').trim();
              if (!ICON_FONT_RE.test(fam) && (!cur || cur === 'auto' || cur === 'block')) {
                try { r.style.setProperty('font-display', 'swap'); } catch (_) {}
              }
            }
          }
        }
      } catch (_) {}
    };

    const optimizeTurboDom = () => {
      if (window.__qrkTurbo === false) return;
      const viewH = window.innerHeight || 800;
      for (const img of document.getElementsByTagName('img')) {
        if (img.dataset.qrkT) continue;
        img.dataset.qrkT = '1';
        const idx = imgSeen++;
        if (!img.getAttribute('decoding')) img.decoding = 'async';
        if (!img.getAttribute('loading') && img.getAttribute('fetchpriority') !== 'high') {
          if (idx >= 3) {
            const r = img.getBoundingClientRect();
            if (r.top > viewH * 1.25) {
              img.loading = 'lazy';
              if (!img.getAttribute('fetchpriority')) img.fetchPriority = 'low';
            }
          }
        }
      }
      if (isTop) {
        for (const ifr of document.getElementsByTagName('iframe')) {
          if (ifr.dataset.qrkT) continue;
          ifr.dataset.qrkT = '1';
          if (ifr.getAttribute('loading')) continue;
          const src = ifr.getAttribute('src') || '';
          if (!/^https?:\/\//i.test(src) || CRITICAL_IFRAME_RE.test(src)) continue;
          const r = ifr.getBoundingClientRect();
          if ((r.width > 0 && r.width <= 16) || (r.height > 0 && r.height <= 16)) continue;
          if (r.top > viewH * 1.35) {
            ifr.loading = 'lazy';
          }
        }
      }
    };

    const startTurbo = () => {
      if (window.__qrkTurbo === false) return;
      optimizeTurboDom();
      onIdle(patchFonts, 500);
      if (!isTop || !document.documentElement) return;
      let t = 0;
      const mo = new MutationObserver(() => {
        if (window.__qrkTurbo === false) return;
        if (!t) t = setTimeout(() => { t = 0; onIdle(optimizeTurboDom, 400); }, 180);
      });
      mo.observe(document.documentElement, { childList: true, subtree: true });
      window.addEventListener('load', () => {
        onIdle(patchFonts, 700);
        setTimeout(() => mo.disconnect(), 8000);
      }, { once: true });
    };

    if (document.readyState === 'loading') {
      document.addEventListener('DOMContentLoaded', startTurbo, { once: true });
    } else {
      startTurbo();
    }
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', () => {
      if (isTop) injectOverlays();
      else onIdle(injectOverlays, 350);
    }, { once: true });
  } else {
    injectOverlays();
  }
})();
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayoutMode {
    Sidebar,
    Topbar,
}

impl LayoutMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Sidebar => "sidebar",
            Self::Topbar => "topbar",
        }
    }
    fn from_str(s: &str) -> Self {
        match s {
            "topbar" => Self::Topbar,
            _ => Self::Sidebar,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MaterialMode {
    Acrylic,
    Matte,
}

impl MaterialMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Acrylic => "acrylic",
            Self::Matte => "matte",
        }
    }
    fn from_str(s: &str) -> Self {
        match s {
            "matte" => Self::Matte,
            _ => Self::Acrylic,
        }
    }
    fn next(self) -> Self {
        match self {
            Self::Acrylic => Self::Matte,
            Self::Matte => Self::Acrylic,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThemePref {
    System,
    Dark,
    Light,
}

impl ThemePref {
    fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }
    fn from_str(s: &str) -> Self {
        match s {
            "dark" => Self::Dark,
            "light" => Self::Light,
            _ => Self::System,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DarkShade {
    Black,
    Gray,
}

impl DarkShade {
    fn as_str(self) -> &'static str {
        match self {
            Self::Black => "black",
            Self::Gray => "gray",
        }
    }
    fn from_str(s: &str) -> Self {
        match s {
            "gray" => Self::Gray,
            _ => Self::Black,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchEngine {
    Ddg,
    Google,
    Brave,
    Perplexity,
}

impl SearchEngine {
    fn origin(self) -> &'static str {
        match self {
            Self::Ddg => "https://duckduckgo.com",
            Self::Google => "https://www.google.com",
            Self::Brave => "https://search.brave.com",
            Self::Perplexity => "https://www.perplexity.ai",
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Ddg => "ddg",
            Self::Google => "google",
            Self::Brave => "brave",
            Self::Perplexity => "perplexity",
        }
    }
    fn from_str(s: &str) -> Self {
        match s {
            "google" => Self::Google,
            "brave" => Self::Brave,
            "perplexity" => Self::Perplexity,
            _ => Self::Ddg,
        }
    }
    fn search_url(self, encoded_query: &str) -> String {
        match self {
            Self::Ddg => format!("https://duckduckgo.com/?q={encoded_query}"),
            Self::Google => format!("https://www.google.com/search?q={encoded_query}"),
            Self::Brave => format!("https://search.brave.com/search?q={encoded_query}"),
            Self::Perplexity => format!("https://www.perplexity.ai/search?q={encoded_query}"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Bookmark {
    title: String,
    url: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    folder: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HistoryEntry {
    title: String,
    url: String,
}

/// Merges imported entries by URL: new URLs are appended, known ones get the fresh title. Returns (added, updated).
fn upsert_imported<T>(
    list: &mut Vec<T>,
    items: Vec<importer::ImportedEntry>,
    fields: impl Fn(&mut T) -> (&String, &mut String),
    make: impl Fn(importer::ImportedEntry) -> T,
) -> (usize, usize) {
    let mut index: HashMap<String, usize> = HashMap::new();
    for (i, x) in list.iter_mut().enumerate() {
        index.entry(fields(x).0.clone()).or_insert(i);
    }
    let (mut added, mut updated) = (0, 0);
    for e in items {
        if e.url.is_empty() {
            continue;
        }
        if let Some(&i) = index.get(&e.url) {
            let (_, title) = fields(&mut list[i]);
            if !e.title.is_empty() && *title != e.title {
                *title = e.title;
                updated += 1;
            }
        } else {
            index.insert(e.url.clone(), list.len());
            list.push(make(e));
            added += 1;
        }
    }
    (added, updated)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct DownloadItem {
    id: u64,
    name: String,
    path: String,
    url: String,
    status: String, // "downloading" | "done" | "failed"
    downloaded: u64,
    total: u64,
    speed_bps: u64,
    connections: u32,
    is_torrent: bool,
    error: String,
    #[serde(default)]
    dock_hidden: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(default)]
struct SavedSettings {
    layout: String,
    /// Bar on the far side: right instead of left, bottom instead of top
    bar_flip: bool,
    pinned: bool,
    material: String,
    theme: String,
    dark_shade: String,
    web_transparency: bool,
    force_web_transparency: bool,
    top_drag: bool,
    ws_tint: bool,
    dl_wave: bool,
    dl_sound: bool,
    newtab_start: bool,
    /// (title, url) shown on the start page
    quick_links: Vec<(String, String)>,
    search_engine: String,
    homepage: String,
    restore_session: bool,
    default_zoom: f64,
    block_trackers: bool,
    youtube_lite: bool,
    yt_tweaks: youtube_lite::YouTubeTweaks,
    turbo_mode: bool,
    https_only: bool,
    block_popups: bool,
    auto_sleep_mins: u32,
    space_sleep_mins: u32,
    download_dir: String,
    download_connections: u32,
    bookmarks: Vec<Bookmark>,
    session_urls: Vec<String>,
    session_tabs: Vec<SavedTab>,
    session_groups: Vec<SavedGroup>,
    session_active: usize,
    workspaces: Vec<Workspace>,
    translate_on: bool, // new key: older files stored false by default, so the feature starts ON again
    translate_lang: String,
    sidebar_w: u32,
    autoplay_block: bool,
    auto_pip: bool,
    cookie_reject: bool,
    clear_on_close: bool,
    auto_close_hours: u32,
    doh: String,
    site_rules: HashMap<String, SiteRule>,
    watches: Vec<PageWatch>,
    window: Option<WindowGeom>,
    pw_offer: bool,
    pw_never: Vec<String>,
    bm_folders: Vec<String>,
    /// Bar icons the user hid, per layout ("sidebar" / "topbar")
    hidden_icons: HashMap<String, Vec<String>>,
}

/// The account chooser shown in a tab; the answer must carry the same token.
#[derive(Debug)]
struct PwPrompt {
    token: String,
    tab_id: u64,
}

const PW_UNLOCK_SECS: u64 = 300;

/// Physical pixels of the main window; size is the restored (non-maximized) one.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct WindowGeom {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    maximized: bool,
}

fn capture_window(win: &tao::window::Window, prev: Option<WindowGeom>) -> Option<WindowGeom> {
    if win.is_minimized() {
        return prev;
    }
    let maximized = win.is_maximized();
    // While maximized, keep the last normal rect so un-maximizing next session restores it
    if maximized {
        return prev.map(|g| WindowGeom { maximized: true, ..g }).or(Some(WindowGeom { x: 0, y: 0, w: 0, h: 0, maximized: true }));
    }
    let pos = win.outer_position().ok()?;
    let size = win.inner_size();
    Some(WindowGeom { x: pos.x, y: pos.y, w: size.width, h: size.height, maximized: false })
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct SiteRule {
    zoom: Option<f64>,
    no_js: bool,
    force_dark: bool,
    mobile_ua: bool,
    never_sleep: bool,
    keep_data: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct PageWatch {
    url: String,
    title: String,
    hash: u64,
    changed: bool,
    last_check: u64,
}

#[derive(Debug, Clone, Serialize)]
struct PermDto {
    origin: String,
    kind: String,
    state: String,
}

impl Default for SavedSettings {
    fn default() -> Self {
        Self {
            layout: "sidebar".into(),
            bar_flip: false,
            pinned: false,
            material: "acrylic".into(),
            theme: "system".into(),
            dark_shade: "black".into(),
            web_transparency: true,
            force_web_transparency: true,
            top_drag: true,
            ws_tint: true,
            dl_wave: true,
            dl_sound: false,
            newtab_start: false,
            quick_links: default_quick_links(),
            search_engine: "ddg".into(),
            homepage: "qrk://start".into(),
            restore_session: true,
            default_zoom: 1.0,
            block_trackers: true,
            youtube_lite: false,
            yt_tweaks: youtube_lite::YouTubeTweaks::default(),
            turbo_mode: true,
            https_only: true,
            block_popups: false,
            auto_sleep_mins: 15,
            space_sleep_mins: 1,
            download_dir: default_downloads_dir().to_string_lossy().into_owned(),
            download_connections: 8,
            bookmarks: vec![
                Bookmark { title: "YouTube".into(), url: "https://www.youtube.com".into(), folder: vec![] },
                Bookmark { title: "GitHub".into(), url: "https://github.com".into(), folder: vec![] },
            ],
            session_urls: vec![],
            session_tabs: vec![],
            session_groups: vec![],
            session_active: 0,
            workspaces: vec![],
            translate_on: true,
            translate_lang: "auto".into(),
            sidebar_w: 204,
            autoplay_block: true,
            auto_pip: false,
            cookie_reject: true,
            clear_on_close: false,
            auto_close_hours: 0,
            doh: "off".into(),
            site_rules: HashMap::new(),
            watches: vec![],
            window: None,
            pw_offer: true,
            pw_never: vec![],
            bm_folders: vec![],
            hidden_icons: HashMap::new(),
        }
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn doh_template(provider: &str) -> Option<&'static str> {
    match provider {
        "cloudflare" => Some("https://cloudflare-dns.com/dns-query"),
        "quad9" => Some("https://dns.quad9.net/dns-query"),
        "google" => Some("https://dns.google/dns-query"),
        "mullvad" => Some("https://dns.mullvad.net/dns-query"),
        _ => None,
    }
}

/// Browser args shared by every WebView (WebView2 requires identical args per profile).
/// Real file names WebView2 learned from the server (Content-Disposition), keyed by URL, for downloads Qrk re-runs itself
static DL_NAMES: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

static BROWSER_ARGS: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn browser_args() -> String {
    BROWSER_ARGS.get().cloned().unwrap_or_else(|| build_browser_args("off"))
}

fn build_browser_args(doh: &str) -> String {
    // wry's defaults, which passing our own args would otherwise drop
    let mut args = String::from(
        "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection \
         --enable-quic \
         --disk-cache-size=536870912 \
         --media-cache-size=134217728",
    );
    let mut features = String::from("BackForwardCache,AsyncDns,HappyEyeballsV3,ParallelDownloading");
    if let Some(t) = doh_template(doh) {
        let escaped: String = t
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || b == b'.' || b == b'-' {
                    (b as char).to_string()
                } else {
                    format!("%{:02X}", b)
                }
            })
            .collect();
        features.push_str(&format!(",DnsOverHttps:Fallback/true/Templates/{escaped}"));
    }
    args.push_str(" --enable-features=");
    args.push_str(&features);
    args
}

fn extract_safe_origin(url: &str) -> Option<String> {
    let (scheme, rest) = if let Some(r) = url.strip_prefix("https://") {
        ("https://", r)
    } else if let Some(r) = url.strip_prefix("http://") {
        ("http://", r)
    } else {
        return None;
    };
    let host_port = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host_port.is_empty()
        || !host_port.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']')
        })
    {
        return None;
    }
    let host_only = host_port.split(':').next().unwrap_or("");
    let tld = host_only.rsplit('.').next().unwrap_or("");
    if !host_only.contains('.')
        || tld.len() < 2
        || tld.len() > 12
        || !tld.bytes().all(|b| b.is_ascii_alphabetic())
    {
        return None;
    }
    Some(format!("{scheme}{host_port}"))
}

/// Resolves user omnibox / start-page typing into a safe `https://host` origin to preconnect
/// before Enter is pressed, without leaking partial domain typos or search query text.
fn preconnect_origin_for_input(
    raw_input: &str,
    engine: SearchEngine,
    https_only: bool,
) -> Option<String> {
    let s = raw_input.trim();
    if s.is_empty() || s.starts_with('>') || s.starts_with('?') {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("qrk://")
        || lower.starts_with("chrome-extension://")
        || lower.starts_with("about:")
        || lower.starts_with("magnet:")
        || lower.starts_with("file:")
        || lower.starts_with("javascript:")
        || lower.starts_with("data:")
    {
        return None;
    }
    if lower.starts_with("https://") || lower.starts_with("http://") {
        return extract_safe_origin(&normalize_url(s, engine, https_only));
    }
    if s.starts_with('!') {
        let bang = s.split_whitespace().next().unwrap_or(s);
        let expanded = normalize_url(bang, engine, https_only);
        if expanded != engine.origin() {
            return extract_safe_origin(&expanded);
        }
    }
    if !s.contains(char::is_whitespace) && s.contains('.') && !is_local_host(s) {
        return extract_safe_origin(&format!(
            "{}://{}",
            if https_only { "https" } else { "http" },
            s
        ));
    }
    if s.len() >= 3 {
        return Some(engine.origin().to_string());
    }
    None
}

fn save_passwords(app: &mut AppState) {
    if !passwords_path().is_some_and(|p| passwords::save(&p, &app.passwords)) {
        app.status_notice = "No se pudieron guardar las contraseñas".into();
    }
}

fn passwords_path() -> Option<PathBuf> {
    data_dir().map(|d| d.join("passwords.dat"))
}

fn data_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("APPDATA").map(PathBuf::from)?;
    #[cfg(not(target_os = "windows"))]
    let base = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config"))?;
    Some(base.join("Qrk"))
}

fn default_downloads_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        return PathBuf::from(profile).join("Downloads");
    }
    #[cfg(not(target_os = "windows"))]
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join("Downloads");
    }
    PathBuf::from(".")
}

fn atomic_write(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, bytes).is_ok() {
        if std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::write(path, bytes);
            let _ = std::fs::remove_file(&tmp);
        }
    } else {
        let _ = std::fs::write(path, bytes);
    }
}

fn load_settings() -> SavedSettings {
    data_dir()
        .map(|d| d.join("settings.json"))
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_settings(app: &AppState) {
    let Some(dir) = data_dir() else { return };
    let session_urls = if app.restore_session {
        app.tabs
            .iter()
            .filter(|t| !t.private)
            .map(|t| t.url.clone())
            .collect()
    } else {
        vec![]
    };
    let live: Vec<&Tab> = app.tabs.iter().filter(|t| !t.private).collect();
    let (session_tabs, session_groups) = if app.restore_session {
        (
            live.iter().map(|t| SavedTab {
                url: t.url.clone(), title: t.title.clone(), group: t.group, ws: t.ws, pinned: t.pinned_tab,
                opener: t.opener.and_then(|o| live.iter().position(|x| x.id == o)),
            }).collect(),
            app.groups.iter().filter(|g| live.iter().any(|t| t.group == Some(g.id)))
                .map(|g| SavedGroup { id: g.id, name: g.name.clone(), color: g.color.into(), collapsed: g.collapsed }).collect(),
        )
    } else { (vec![], vec![]) };
    let session_active = live.iter().position(|t| t.id == app.active_id).unwrap_or(0);
    let data = SavedSettings {
        session_tabs,
        session_groups,
        session_active,
        workspaces: app.workspaces.clone(),
        translate_on: app.translate_ok,
        translate_lang: app.translate_lang.clone(),
        sidebar_w: sidebar_w() as u32,
        layout: app.layout.as_str().into(),
        bar_flip: app.bar_flip,
        // compact forces the bar open; persist what the user had
        pinned: if app.compact { app.compact_prev.map_or(app.pinned, |p| p.2) } else { app.pinned },
        material: app.material.as_str().into(),
        theme: app.theme.as_str().into(),
        dark_shade: app.dark_shade.as_str().into(),
        web_transparency: app.web_transparency,
        force_web_transparency: app.force_web_transparency,
        top_drag: app.top_drag,
        ws_tint: app.ws_tint,
        dl_wave: app.dl_wave,
        dl_sound: app.dl_sound,
        newtab_start: app.newtab_start,
        quick_links: app.quick_links.clone(),
        search_engine: app.search_engine.as_str().into(),
        homepage: app.homepage.clone(),
        restore_session: app.restore_session,
        default_zoom: app.default_zoom,
        block_trackers: app.block_trackers,
        youtube_lite: app.yt_tweaks.lite_active(),
        yt_tweaks: app.yt_tweaks,
        turbo_mode: app.turbo_mode,
        https_only: app.https_only,
        block_popups: app.block_popups,
        auto_sleep_mins: app.auto_sleep_mins,
        space_sleep_mins: app.space_sleep_mins,
        download_dir: app.download_dir.clone(),
        download_connections: app.download_connections,
        bookmarks: app.bookmarks.clone(),
        session_urls,
        autoplay_block: app.autoplay_block,
        auto_pip: app.auto_pip,
        cookie_reject: app.cookie_reject,
        clear_on_close: app.clear_on_close,
        auto_close_hours: app.auto_close_hours,
        doh: app.doh.clone(),
        site_rules: app.site_rules.clone(),
        watches: app.watches.clone(),
        window: app.window,
        pw_offer: app.pw_offer,
        pw_never: app.pw_never.clone(),
        bm_folders: app.bm_folders.clone(),
        hidden_icons: app.hidden_icons.clone(),
    };
    if let Ok(json) = serde_json::to_string_pretty(&data) {
        atomic_write(&dir.join("settings.json"), json.as_bytes());
    }
}

fn load_history() -> Vec<HistoryEntry> {
    data_dir()
        .map(|d| d.join("history.json"))
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_history(history: &[HistoryEntry]) {
    let Some(dir) = data_dir() else { return };
    if let Ok(json) = serde_json::to_string(history) {
        atomic_write(&dir.join("history.json"), json.as_bytes());
    }
}

fn load_downloads() -> Vec<DownloadItem> {
    let mut list: Vec<DownloadItem> = data_dir()
        .map(|d| d.join("downloads.json"))
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    list.retain(|d| !d.url.to_ascii_lowercase().contains("permanently-removed.invalid"));
    list
}

fn save_downloads(downloads: &[DownloadItem]) {
    let Some(dir) = data_dir() else { return };
    if let Ok(json) = serde_json::to_string_pretty(downloads) {
        atomic_write(&dir.join("downloads.json"), json.as_bytes());
    }
}

fn trim_downloads(downloads: &mut Vec<DownloadItem>) {
    if downloads.len() <= 40 {
        return;
    }
    let mut kept_finished = 0usize;
    downloads.retain(|d| {
        if d.status == "downloading" || d.status == "paused" {
            true
        } else {
            kept_finished += 1;
            kept_finished <= 40
        }
    });
}

fn is_blocked_tracker(url: &str) -> bool {
    const BLOCKED: &[&str] = &[
        "doubleclick.net",
        "googlesyndication.com",
        "googleadservices.com",
        "adservice.google.",
        "pagead2.googlesyndication.com",
        "ads.yahoo.com",
        "adnxs.com",
        "taboola.com",
        "outbrain.com",
        "criteo.com",
    ];
    let lower = url.to_ascii_lowercase();
    BLOCKED.iter().any(|dom| lower.contains(dom))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverlayState {
    Hidden,
    BarOpen,
    BarInput,
    PaletteOpen,
    SettingsOpen,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum IpcCmd {
    Ready,
    AddWorkspace,
    SwitchWorkspace { id: u64 },
    RenameWorkspace { id: u64, name: String },
    DeleteWorkspace { id: u64 },
    MoveToWorkspace { tab: u64, ws: u64 },
    SetTranslate { enabled: bool, lang: String },
    SetSidebarWidth { w: f64 },
    SettingsHeight { h: f64 },
    UiRendered,
    PeekBar,
    OpenSettingsPane { pane: String },
    SaveSidebarWidth,
    SetWorkspaceColor { id: u64, color: String },
    TranslatePage,
    EdgeHit { edge: String },
    EdgeOvershoot { edge: String },
    CloseBar,
    FocusPage,
    OpenInlineNewTab,
    RefocusBar,
    CloseInlineNewTab,
    OpenPalette,
    ClosePalette,
    /// Top-bar dropdown: rect in UI CSS px, html built by the UI, vars = its theme CSS variables
    BarMenu {
        #[serde(default)]
        rect: Option<[f64; 4]>,
        #[serde(default)]
        html: String,
        #[serde(default)]
        vars: HashMap<String, String>,
        /// The menu has a text field, so its window may take the keyboard
        #[serde(default)]
        focus: bool,
    },
    OpenSettings,
    CloseSettings,
    HotkeyPalette { new_tab: bool },
    HotkeySettingsPane { pane: String },
    HotkeyCloseTab,
    SetBarPos { pos: String },
    ToggleLayout,
    ToggleCompact,
    MediaToggle { id: u64 },
    CompactRefresh,
    CompactHeight { h: f64 },
    CompactWidth { w: f64 },
    TogglePin,
    SetMaterial { material: String },
    CycleMaterial,
    SetTheme { theme: String },
    SetDarkShade { shade: String },
    SetWebTransparency { enabled: bool },
    SetForceWebTransparency { enabled: bool },
    RequestWebStyle { host: String },
    SetTopDrag { enabled: bool },
    SetWsTint { enabled: bool },
    SetDlWave { enabled: bool },
    SetAutoUpdate { enabled: bool },
    CheckUpdate,
    DownloadUpdate,
    ApplyUpdate,
    SetDlSound { enabled: bool },
    SetNewtabStart { enabled: bool },
    SetSearchEngine { engine: String },
    SetHomepage { url: String },
    SetRestoreSession { enabled: bool },
    SetDefaultZoom { zoom: f64 },
    SetBlockTrackers { enabled: bool },
    SetYoutubeLite { enabled: bool },
    SetYtTweaks { tweaks: youtube_lite::YouTubeTweaks },
    SetTurboMode { enabled: bool },
    Preconnect { input: String },
    SetDefaultBrowser,
    SetHttpsOnly { enabled: bool },
    SetBlockPopups { enabled: bool },
    SetAutoSleep { mins: u32 },
    SetSpaceSleep { mins: u32 },
    SetDownloadDir { path: String },
    PickDownloadDir,
    SetDownloadConnections { conns: u32 },
    StartAcceleratedDownload { url: String },
    PickTorrentFile,
    PauseDownload { id: u64 },
    ResumeDownload { id: u64 },
    CancelDownload { id: u64 },
    RetryDownload { id: u64 },
    RemoveDownload { id: u64 },
    DismissDockDownload { id: u64 },
    ClearDownloads,
    ImportBrowser { browser_id: String, bookmarks: bool, history: bool, #[serde(default)] passwords: bool },
    CopyPassword { origin: String, username: String },
    CopyUsername { username: String },
    CopyTabUrl { id: u64 },
    PwUnlock { #[serde(default)] then: Option<serde_json::Value> },
    ClearNotice,
    PwReveal { origin: String, username: String },
    SavePassword { site: String, username: String, password: String, old_origin: Option<String>, old_username: Option<String> },
    SetPwOffer { enabled: bool },
    SetHiddenIcons { layout: String, ids: Vec<String> },
    RemovePwNever { site: String },
    SetBmFolders { folders: Vec<String> },
    RemovePassword { origin: String, username: String },
    PickExtensionFolder,
    PickExtensionArchive,
    InstallStoreExtension { input: String },
    OpenExtensionPopup { id: String },
    ToggleExtension { id: String },
    RemoveExtension { id: String },
    OpenExtensionsDir,
    SleepInactiveTabs,
    ToggleBookmark,
    RemoveBookmark { url: String },
    UpsertBookmark { url: String, title: String, #[serde(default)] folder: Vec<String> },
    OpenFolder { folder: Vec<String> },
    /// gid None: start a new group with this tab
    GroupTab { id: u64, #[serde(default)] gid: Option<u64> },
    UngroupTab { id: u64 },
    UngroupAll { gid: u64 },
    ToggleGroup { gid: u64 },
    RenameGroup { gid: u64, name: String },
    SaveGroupSession { gid: u64 },
    TabInfo { id: u64 },
    RemoveHistoryItem { url: String },
    ClearHistory,
    ClearBrowsingData,
    ResetDefaults,
    OpenDownloads,
    OpenFile { path: String },
    NewPrivateTab,
    DuplicateTab { id: u64 },
    AddQuickLink { id: u64 },
    ToggleAdAllow { id: u64 },
    TogglePinTab { id: u64 },
    CloseOtherTabs { id: u64 },
    ReopenClosedTab,
    CycleTab { reverse: bool },
    SelectTabIndex { index: usize },
    ZoomDelta { delta: f64 },
    ZoomReset,
    GoHome,
    FindInPage,
    OpenDevtools,
    PrintPage,
    Navigate { input: String },
    NewTab { input: String },
    SelectTab { id: u64 },
    MoveTab { id: u64, target: u64, after: bool },
    CloseTab { id: u64 },
    SleepTab { id: u64 },
    WakeTab { id: u64 },
    Prerender { input: String },
    DropPrerender { seq: u64 },
    UnwakeTab { id: u64, seq: u64 },
    Back,
    Forward,
    Reload,
    Minimize,
    Maximize,
    DragWindow,
    ResizeWindow { direction: String },
    Quit,
    ToggleMute { id: u64 },
    CopyCleanLink,
    ToggleSplit { id: Option<u64> },
    ReaderMode,
    WatchPage,
    RemoveWatch { url: String },
    OpenWatch { url: String },
    PaletteQuery { q: String },
    ListPermissions,
    SetPermission { origin: String, kind: String, state: String },
    SetSiteRule { key: String, value: bool },
    ResetSiteZoom,
    RemoveSiteRule { site: String },
    ClearSiteData,
    SetAutoplayBlock { enabled: bool },
    SetAutoPip { enabled: bool },
    SetCookieReject { enabled: bool },
    SetClearOnClose { enabled: bool },
    SetAutoCloseHours { hours: u32 },
    SetDoh { provider: String },
}

#[derive(Debug)]
enum UserEvent {
    Beat,
    Ipc(IpcCmd),
    TranslateDone { tab_id: u64, seq: usize, out: Vec<String> },
    TranslateFailed { tab_id: u64, msg: String },
    /// Models are on disk: run this batch in the translator
    TranslateReady { tab_id: u64, seq: usize, texts: Vec<String>, models: String },
    TrIpc(TrIpc),
    Notice(String),
    /// Message from the bookmarks dropdown window, forwarded to the UI
    BarMenuMsg(serde_json::Value),
    /// `src` is the URL of the document that sent it, as reported by the engine
    ContentIpc { tab_id: u64, cmd: ContentIpcCmd, src: String },
    /// A web page started a store install: nothing happens until the user says yes
    ConfirmExtension(String),
    PwCard { token: String, action: String },
    OpenLinkTab { url: String, private: bool, opener: Option<u64> },
    ExternalOpen(Option<String>),
    TabThumb { id: u64, data: String },
    /// macOS: global pointer position (points, top-left origin), polled natively
    #[cfg(target_os = "macos")]
    MacCursor(f64, f64),
    KeepSessionCookies,
    /// Delayed snapshot of whatever tab is on screen by then
    SnapActive,
    TabInfo(serde_json::Value),
    StartDownloadFromTab { tab_id: Option<u64>, url: String },
    TitleChanged { tab_id: u64, title: String },
    UrlChanged { tab_id: u64, url: String },
    DownloadStarted { native_key: u64, name: String, path: String, url: String },
    DownloadCompleted { native_key: u64, url: String, path: Option<PathBuf>, ok: bool },
    AccelProgress { id: u64, name: Option<String>, downloaded: u64, total: u64, speed_bps: u64, connections: u32 },
    NativeProgress { url: String, downloaded: u64, total: u64, speed_bps: u64, failed: bool },
    AccelDone { id: u64, ok: bool, error: Option<String> },
    PickedDownloadDir(String),
    PwUnlocked(bool),
    PickedTorrentFile(String),
    ImportedBrowserData(importer::ImportResult),
    ExtensionInstalled(Result<(String, PathBuf), String>),
    ExtensionStatus(String),
    ExtensionsUpdated,
    CloseExtPopup,
    #[allow(dead_code)]
    WebStylesLoaded,
    AnimTick,
    AutoSleepCheck,
    /// A workspace has been out of sight long enough to close its pages
    SpaceSleepCheck,
    ReplenishWarm { seq: u64 },
    UpdateChanged,
    /// The throwaway views of "clear browsing data" have had time to finish
    DropCleaners,
    AudioChanged { tab_id: u64, playing: bool },
    PermissionsListed(Vec<PermDto>),
    WatchResult { url: String, hash: Option<u64> },
}

#[derive(Serialize)]
struct TabDto {
    id: u64,
    title: String,
    url: String,
    sleeping: bool,
    ads_allowed: bool,
    pinned_tab: bool,
    private: bool,
    audible: bool,
    muted: bool,
    split: bool,
    opener: Option<u64>,
    group: Option<u64>,
    ws: u64,
    page_lang: String,
    translated: bool,
}

#[derive(Serialize)]
struct UiStateDto {
    workspaces: Vec<Workspace>,
    active_ws: u64,
    translate_ok: bool,
    translate_lang: String,
    translate_target: String,
    sidebar_w: u32,
    settings_open: bool,
    groups: Vec<TabGroup>,
    layout: &'static str,
    bar_flip: bool,
    pinned: bool,
    compact: bool,
    material: &'static str,
    theme: &'static str,
    resolved_theme: &'static str,
    dark_shade: &'static str,
    web_transparency: bool,
    force_web_transparency: bool,
    top_drag: bool,
    ws_tint: bool,
    dl_wave: bool,
    dl_sound: bool,
    newtab_start: bool,
    update: updater::Snapshot,
    search_engine: &'static str,
    homepage: String,
    restore_session: bool,
    default_zoom: f64,
    current_zoom: f64,
    block_trackers: bool,
    blocked_count: u64,
    youtube_lite: bool,
    yt_tweaks: youtube_lite::YouTubeTweaks,
    turbo_mode: bool,
    is_default_browser: bool,
    https_only: bool,
    block_popups: bool,
    auto_sleep_mins: u32,
    space_sleep_mins: u32,
    download_dir: String,
    download_connections: u32,
    is_bookmarked: bool,
    bookmarks: Vec<Bookmark>,
    history: Vec<HistoryEntry>,
    downloads: Vec<DownloadItem>,
    detected_browsers: Vec<importer::DetectedBrowser>,
    extensions: Vec<extensions::ExtensionInfo>,
    status_notice: String,
    active_id: u64,
    tabs: Vec<TabDto>,
    autoplay_block: bool,
    auto_pip: bool,
    cookie_reject: bool,
    clear_on_close: bool,
    auto_close_hours: u32,
    doh: String,
    current_site: String,
    site_rule: SiteRule,
    site_rules: HashMap<String, SiteRule>,
    permissions: Vec<PermDto>,
    watches: Vec<PageWatch>,
    split_active: bool,
    passwords: Vec<(String, String)>,
    pw_unlocked: bool,
    pw_offer: bool,
    pw_never: Vec<String>,
    bm_folders: Vec<String>,
    hidden_icons: HashMap<String, Vec<String>>,
}

struct Tab {
    id: u64,
    title: String,
    url: String,
    zoom: f64,
    pinned_tab: bool,
    private: bool,
    last_active: Instant,
    webview: Option<WebView>,
    audible: bool,
    muted: bool,
    /// Lowercased visible text (≤20k chars) for palette search; empty until the page reports it.
    page_text: String,
    /// Language the page declares (lowercase, e.g. "en", "pt-br"); empty if unknown
    page_lang: String,
    /// Page text is currently translated
    translated: bool,
    /// Tab this one was opened from (drawn nested under it)
    opener: Option<u64>,
    group: Option<u64>,
    /// JPEG data URL of the last time the tab was on screen, for the hover preview
    thumb: String,
    /// Workspace this tab belongs to
    ws: u64,
}

impl Tab {
    /// A fresh tab: not pinned, silent, no page text yet.
    fn new(id: u64, title: String, url: String, zoom: f64, private: bool, webview: Option<WebView>, opener: Option<u64>, group: Option<u64>, ws: u64) -> Tab {
        Tab {
            id, title, url, zoom, private, webview, opener, group, ws,
            pinned_tab: false,
            last_active: Instant::now(),
            audible: false,
            muted: false,
            page_text: String::new(),
            page_lang: String::new(),
            translated: false,
            thumb: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Workspace {
    id: u64,
    name: String,
    color: String,
}

/// Tab as stored in the session file (opener is an index into the saved list)
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct SavedTab {
    url: String,
    title: String,
    opener: Option<usize>,
    group: Option<u64>,
    ws: u64,
    pinned: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedGroup {
    id: u64,
    name: String,
    color: String,
    collapsed: bool,
}

#[derive(Clone, Serialize)]
struct TabGroup {
    id: u64,
    name: String,
    color: &'static str,
    collapsed: bool,
}

const GROUP_COLORS: [&str; 6] = ["#5b8def", "#e0795b", "#58b368", "#c56cd6", "#d9b43f", "#4fb3c4"];

struct WarmWebView {
    ws: u64,
    sig: u64,
    slot: Arc<AtomicU64>,
    // Declared before `Ctxs::map` so WebView drops before its WebContext.
    webview: WebView,
}

/// One WebView2 profile (cookies, storage) per workspace; workspace 1 keeps the original folder.
struct Ctxs {
    parked: Vec<Parked>,
    warm: Option<WarmWebView>,
    warm_seq: Arc<AtomicU64>,
    recent_preconnects: Vec<(u64, String, Instant)>,
    pre: Option<Pre>,
    base: Option<PathBuf>,
    map: HashMap<u64, WebContext>,
}

impl Ctxs {
    fn new(base: Option<PathBuf>) -> Self {
        Self {
            parked: Vec::new(),
            warm: None,
            warm_seq: Arc::new(AtomicU64::new(0)),
            recent_preconnects: Vec::new(),
            pre: None,
            base,
            map: HashMap::new(),
        }
    }

    fn dir(&self, ws: u64) -> Option<PathBuf> {
        self.base.as_ref().map(|d| d.join(if ws == 1 { "webview2".to_string() } else { format!("webview2-ws{ws}") }))
    }

    fn get(&mut self, ws: u64) -> &mut WebContext {
        let dir = self.dir(ws);
        self.map.entry(ws).or_insert_with(|| match dir {
            Some(d) => WebContext::new(Some(d)),
            None => WebContext::default(),
        })
    }

    fn schedule_replenish(&self, proxy: &EventLoopProxy<UserEvent>, delay_ms: u64) {
        let seq = self.warm_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let p = proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            let _ = p.send_event(UserEvent::ReplenishWarm { seq });
        });
    }

    fn preconnect(
        &mut self,
        ws: u64,
        origin: &str,
        active_wv: Option<&WebView>,
        ui_wv: &WebView,
    ) {
        let Some(safe) = extract_safe_origin(origin) else {
            return;
        };
        let now = Instant::now();
        self.recent_preconnects
            .retain(|(_, _, t)| now.duration_since(*t).as_secs() < 45);
        if self
            .recent_preconnects
            .iter()
            .any(|(w, o, _)| *w == ws && o == &safe)
        {
            return;
        }
        if self.recent_preconnects.len() >= 32 {
            self.recent_preconnects.remove(0);
        }
        self.recent_preconnects.push((ws, safe.clone(), now));

        let target = self
            .warm
            .as_ref()
            .filter(|w| w.ws == ws)
            .map(|w| &w.webview)
            .or(active_wv)
            .or(if ws == 1 { Some(ui_wv) } else { None });
        if let Some(wv) = target {
            let host = safe
                .strip_prefix("https://")
                .or_else(|| safe.strip_prefix("http://"))
                .unwrap_or(&safe);
            let js = format!(
                "(()=>{{const h=document.head||document.documentElement;if(!h)return;const d=document.createElement('link');d.rel='dns-prefetch';d.href='//{host}';const p=document.createElement('link');p.rel='preconnect';p.href='{safe}';p.crossOrigin='';h.append(d,p);}})();"
            );
            let _ = wv.evaluate_script(&js);
        }
    }
}

/// tab id -> workspace, read by create_tab_webview to pick the profile
static TAB_WS: std::sync::Mutex<Vec<(u64, u64)>> = std::sync::Mutex::new(Vec::new());
fn set_tab_ws(id: u64, ws: u64) {
    if let Ok(mut m) = TAB_WS.lock() {
        match m.iter_mut().find(|e| e.0 == id) {
            Some(e) => e.1 = ws,
            None => m.push((id, ws)),
        }
    }
}
fn tab_ws(id: u64) -> u64 {
    TAB_WS.lock().ok().and_then(|m| m.iter().find(|e| e.0 == id).map(|e| e.1)).unwrap_or(1)
}

/// The page the user is about to open (address bar completion or a hovered start-page link),
/// loading in the hidden pre-warmed tab so that its history still starts at Inicio.
struct Pre {
    url: String,
    seq: u64,
    warm: WarmWebView,
}

/// The other side of a prerendered navigation: the page left behind (`back`), or, after going back
/// to it, the prerendered page (Adelante). Its slot is 0 while parked, so its events reach no tab.
/// shortcut: one step per tab; a second prerendered navigation replaces it, use a stack if that hurts.
struct Parked {
    tab: u64,
    back: bool,
    shown_url: String,
    webview: WebView,
    slot: Arc<AtomicU64>,
}

/// Every tab webview's slot, to find the one currently owned by a tab
static SLOTS: std::sync::Mutex<Vec<std::sync::Weak<AtomicU64>>> = std::sync::Mutex::new(Vec::new());
fn slot_of(tab_id: u64) -> Option<Arc<AtomicU64>> {
    let mut s = SLOTS.lock().unwrap();
    s.retain(|w| w.strong_count() > 0);
    s.iter().rev().filter_map(|w| w.upgrade()).find(|a| a.load(Ordering::Acquire) == tab_id)
}

fn park(ctxs: &mut Ctxs, tab: u64, back: bool, shown_url: String, webview: WebView, slot: Arc<AtomicU64>) {
    slot.store(0, Ordering::Release);
    let _ = webview.set_visible(false);
    #[cfg(target_os = "windows")]
    platform::set_muted(&webview, true);
    let _ = webview.evaluate_script("document.querySelectorAll('video,audio').forEach(m => m.pause())");
    ctxs.parked.retain(|p| p.tab != tab);
    ctxs.parked.push(Parked { tab, back, shown_url, webview, slot });
}

/// Puts the parked webview of `tab_id` on screen and parks the one that was there.
fn swap_parked(ctxs: &mut Ctxs, app: &mut AppState, tab_id: u64, back: bool, proxy: &EventLoopProxy<UserEvent>) -> bool {
    let Some(i) = ctxs.parked.iter().position(|p| p.tab == tab_id && p.back == back) else { return false };
    let Some(cur_slot) = slot_of(tab_id) else { return false };
    let Some(tab) = app.tabs.iter_mut().find(|t| t.id == tab_id && t.webview.is_some()) else { return false };
    let p = ctxs.parked.remove(i);
    let cur = tab.webview.take().unwrap();
    if back {
        // it got here by going back to the Inicio entry under the prerendered page
        let _ = cur.evaluate_script("history.forward()");
    }
    p.slot.store(tab_id, Ordering::Release);
    #[cfg(target_os = "windows")]
    platform::set_muted(&p.webview, tab.muted);
    let _ = p.webview.set_visible(true);
    let url = p.webview.url().unwrap_or_default();
    tab.url = url.clone();
    let _ = proxy.send_event(UserEvent::UrlChanged { tab_id, url: url.clone() });
    let px = proxy.clone();
    let _ = p.webview.evaluate_script_with_callback("document.title", move |json: String| {
        if let Ok(title) = serde_json::from_str::<String>(&json) {
            let _ = px.send_event(UserEvent::TitleChanged { tab_id, title });
        }
    });
    tab.webview = Some(p.webview);
    park(ctxs, tab_id, !back, url, cur, cur_slot);
    true
}

/// Bumped by every new guess and every navigation, so a guess waiting for a webview knows it is stale
static PRE_GEN: AtomicU64 = AtomicU64::new(0);

fn same_target(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

fn prerenderable(url: &str) -> bool {
    let l = url.to_ascii_lowercase();
    (l.starts_with("https://") || l.starts_with("http://"))
        && !["logout", "log-out", "signout", "sign-out", "salir", "delete", "unsubscribe", "checkout", "token="]
            .iter()
            .any(|w| l.contains(w))
}

/// Hands the prerendered page over to `tab_id` if it is exactly what is being opened.
fn adopt_prerender(ctxs: &mut Ctxs, tab_id: u64, url: &str, bounds: Rect, opts: &TabCreateOpts, proxy: &EventLoopProxy<UserEvent>) -> Option<WebView> {
    PRE_GEN.fetch_add(1, Ordering::Relaxed);
    let ws = tab_ws(tab_id);
    let sig = opts.warm_sig();
    if opts.private || !ctxs.pre.as_ref().is_some_and(|p| p.warm.ws == ws && p.warm.sig == sig && same_target(&p.url, url)) {
        return None;
    }
    let Pre { url: target, warm, .. } = ctxs.pre.take()?;
    if let Ok(mut p) = opts.shared_prefs.write() {
        p.tab_applied.remove(&tab_id);
    }
    warm.slot.store(tab_id, Ordering::Release);
    let wv = warm.webview;
    let _ = wv.set_bounds(bounds);
    if (opts.zoom - 1.0).abs() > 0.001 {
        let _ = wv.zoom(opts.zoom);
    }
    #[cfg(target_os = "windows")]
    platform::set_muted(&wv, false);
    let _ = wv.set_visible(true);
    // Title and URL events were dropped while the webview belonged to no tab
    let now = wv.url().ok().filter(|u| u.starts_with("http")).unwrap_or(target);
    let _ = proxy.send_event(UserEvent::UrlChanged { tab_id, url: now });
    let p = proxy.clone();
    let _ = wv.evaluate_script_with_callback("document.title", move |json: String| {
        if let Ok(title) = serde_json::from_str::<String>(&json) {
            let _ = p.send_event(UserEvent::TitleChanged { tab_id, title });
        }
    });
    let _ = proxy.send_event(UserEvent::ContentIpc { tab_id, cmd: ContentIpcCmd::Painted, src: String::new() });
    ctxs.schedule_replenish(proxy, 600);
    Some(wv)
}

/// Hibernated tabs woken because the pointer reached them, and not selected yet: tab id -> wake number
static WOKEN: std::sync::Mutex<Vec<(u64, u64)>> = std::sync::Mutex::new(Vec::new());
fn take_woken(id: u64, seq: Option<u64>) -> bool {
    let mut w = WOKEN.lock().unwrap();
    let n = w.len();
    w.retain(|e| !(e.0 == id && seq.is_none_or(|s| s == e.1)));
    w.len() != n
}

fn schedule_space_sleep(proxy: &EventLoopProxy<UserEvent>, mins: u32) {
    let p = proxy.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(mins as u64 * 60));
        let _ = p.send_event(UserEvent::SpaceSleepCheck);
    });
}

/// The workspace being viewed is the one of the active tab.
fn cur_ws(app: &AppState) -> u64 {
    app.tabs.iter().find(|t| t.id == app.active_id).map(|t| t.ws)
        .or_else(|| app.workspaces.first().map(|w| w.id)).unwrap_or(1)
}

// ---- Local page translation: Bergamot (the engine of Firefox Translations) + Mozilla's models ----
// Nothing is bundled: the engine and each language's model are downloaded the first time they are needed
// into <data>/translate and run in a hidden webview (ui/translator.html) that is dropped when idle.
const TRANSLATOR_HTML: &str = include_str!("../ui/translator.html");
const TR_ENGINE_URL: &str = "https://cdn.jsdelivr.net/npm/@browsermt/bergamot-translator@0.4.9/worker/";
/// (file, sha256): pinned, a mismatch aborts the download
const TR_ENGINE: [(&str, &str); 2] = [
    ("bergamot-translator-worker.js", "748b2418418a2ffc6e70721aeb10098d8e6fb589ea156b91f4ae8bc3490d8f7a"),
    ("bergamot-translator-worker.wasm", "95a2b58dd6773bf1b3f345d71f9149928b9f75f4ec9c9064c0b3e42c298671b2"),
];
const TR_RECORDS_URL: &str = "https://firefox.settings.services.mozilla.com/v1/buckets/main/collections/translations-models/records";
const TR_CDN: &str = "https://firefox-settings-attachments.cdn.mozilla.net/";
static TR_DL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn tr_dir() -> Option<PathBuf> {
    data_dir().map(|d| d.join("translate"))
}

/// Page/UI language tag -> the code Mozilla's models use
fn tr_code(l: &str) -> String {
    let l = l.trim().to_lowercase().replace('_', "-");
    match l.as_str() {
        "zh-tw" | "zh-hk" | "zh-mo" | "zh-hant" => "zh-Hant".into(),
        "zh" | "zh-cn" | "zh-sg" | "zh-hans" => "zh-Hans".into(),
        "no" => "nb".into(),
        "iw" => "he".into(),
        _ => l.split('-').next().unwrap_or("").to_string(),
    }
}

struct TrFile {
    name: String,
    url: String,
    sha: String,
    size: u64,
}

fn tr_safe_name(n: &str) -> String {
    n.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')).collect()
}

/// Mozilla's model registry, cached for two weeks; `force` refetches it
fn tr_registry(dir: &Path, force: bool) -> Result<serde_json::Value, String> {
    let path = dir.join("registry.json");
    let fresh = std::fs::metadata(&path).and_then(|m| m.modified()).ok()
        .is_some_and(|t| t.elapsed().map(|e| e < Duration::from_secs(14 * 86400)).unwrap_or(false));
    if !force && fresh {
        if let Some(v) = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()) {
            return Ok(v);
        }
    }
    let body = ureq::get(TR_RECORDS_URL).timeout(Duration::from_secs(60)).call().ok().and_then(|r| r.into_string().ok());
    match body.and_then(|b| serde_json::from_str::<serde_json::Value>(&b).ok()).filter(|v| v.get("data").is_some()) {
        Some(v) => {
            let _ = std::fs::write(&path, v.to_string());
            Ok(v)
        }
        None => std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).ok_or_else(|| "sin conexión con el repositorio de modelos".to_string()),
    }
}

/// Latest released model/lex/vocab files for one direction, as (role, file)
fn tr_pair_files(reg: &serde_json::Value, from: &str, to: &str) -> Option<Vec<(String, TrFile)>> {
    let ver = |v: &str| -> Option<Vec<u32>> { v.split('.').map(|p| p.parse().ok()).collect() };
    let mut best: HashMap<String, (Vec<u32>, TrFile)> = HashMap::new();
    for r in reg.get("data")?.as_array()? {
        let (f, t, kind) = (r["fromLang"].as_str()?, r["toLang"].as_str()?, r["fileType"].as_str()?);
        if f != from || t != to || !matches!(kind, "model" | "lex" | "vocab" | "srcvocab" | "trgvocab") {
            continue;
        }
        let Some(v) = r["version"].as_str().and_then(ver) else { continue };
        let a = &r["attachment"];
        let (sha, loc) = (a["hash"].as_str()?, a["location"].as_str()?);
        let file = TrFile {
            name: format!("{}-{}", &sha[..12.min(sha.len())], tr_safe_name(r["name"].as_str()?)),
            url: format!("{TR_CDN}{loc}"),
            sha: sha.to_string(),
            size: a["size"].as_u64().unwrap_or(0),
        };
        if best.get(kind).is_none_or(|(bv, _)| v > *bv) {
            best.insert(kind.to_string(), (v, file));
        }
    }
    let ok = best.contains_key("model") && best.contains_key("lex") && (best.contains_key("vocab") || (best.contains_key("srcvocab") && best.contains_key("trgvocab")));
    ok.then(|| best.into_iter().map(|(k, (_, f))| (k, f)).collect())
}

fn tr_download(url: &str, dest: &Path, sha: &str, on_bytes: &mut dyn FnMut(u64)) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Write};
    let agent = ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(15)).timeout_read(Duration::from_secs(45)).build();
    let mut r = agent.get(url).call().map_err(|e| e.to_string())?.into_reader();
    let part = dest.with_extension("part");
    let mut f = std::fs::File::create(&part).map_err(|e| e.to_string())?;
    let (mut h, mut buf) = (Sha256::new(), vec![0u8; 64 * 1024]);
    loop {
        let n = r.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        f.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        on_bytes(n as u64);
    }
    drop(f);
    let got: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if !got.eq_ignore_ascii_case(sha) {
        let _ = std::fs::remove_file(&part);
        return Err("descarga dañada (la suma de comprobación no coincide)".into());
    }
    std::fs::rename(&part, dest).map_err(|e| e.to_string())
}

/// Makes sure the engine and the models for from->to (pivoting through English) are on disk.
/// Returns the `models` array of the job for translator.html.
fn tr_prepare(from: &str, to: &str, notice: &dyn Fn(String)) -> Result<String, String> {
    let _one_at_a_time = TR_DL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tr_dir().ok_or("sin carpeta de datos")?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let steps: Vec<(&str, &str)> = if from == "en" || to == "en" { vec![(from, to)] } else { vec![(from, "en"), ("en", to)] };
    let mut reg = tr_registry(&dir, false)?;
    let mut plan: Vec<(String, Vec<(String, TrFile)>)> = Vec::new();
    for (a, b) in steps {
        let mut files = tr_pair_files(&reg, a, b);
        if files.is_none() {
            reg = tr_registry(&dir, true)?; // the cached list may predate this language
            files = tr_pair_files(&reg, a, b);
        }
        plan.push((format!("{a}{b}"), files.ok_or_else(|| format!("no hay modelo de traducción {a} → {b}"))?));
    }
    let mut todo: Vec<(String, String, String, u64)> = Vec::new(); // (url, name, sha, size)
    for (file, sha) in TR_ENGINE {
        if !dir.join(file).exists() {
            todo.push((format!("{TR_ENGINE_URL}{file}"), file.to_string(), sha.to_string(), 0));
        }
    }
    for (_, files) in &plan {
        for (_, f) in files {
            if !dir.join(&f.name).exists() {
                todo.push((f.url.clone(), f.name.clone(), f.sha.clone(), f.size));
            }
        }
    }
    if !todo.is_empty() {
        let total: u64 = todo.iter().map(|t| t.3).sum::<u64>() + if todo.iter().any(|t| t.3 == 0) { 5_300_000 } else { 0 };
        notice(format!("Descargando traducción {from} → {to} (≈ {} MB, solo esta vez)…", total / 1_000_000));
        let (mut done, mut last_pct) = (0u64, 0u64);
        for (url, name, sha, _) in todo {
            tr_download(&url, &dir.join(&name), &sha, &mut |n| {
                done += n;
                let pct = (done * 100 / total.max(1)).min(99) / 10 * 10;
                if pct > last_pct {
                    last_pct = pct;
                    notice(format!("Descargando traducción {from} → {to}… {pct} %"));
                }
            })
            .map_err(|e| format!("{name}: {e}"))?;
        }
        notice("Traducción lista".into());
    }
    let models: Vec<serde_json::Value> = plan
        .iter()
        .map(|(key, files)| {
            let by = |role: &str| files.iter().find(|(r, _)| r == role).map(|(_, f)| f.name.clone());
            let vocabs: Vec<String> = match by("vocab") {
                Some(v) => vec![v],
                None => [by("srcvocab"), by("trgvocab")].into_iter().flatten().collect(),
            };
            serde_json::json!({ "key": key, "model": by("model"), "lex": by("lex"), "vocabs": vocabs })
        })
        .collect();
    Ok(serde_json::Value::Array(models).to_string())
}

/// What translator.html serves: itself at "/", and downloaded files at "/f/<name>"
fn tr_serve(path: &str) -> wry::http::Response<std::borrow::Cow<'static, [u8]>> {
    let reply = |code: u16, ctype: &str, body: Vec<u8>| {
        wry::http::Response::builder().status(code).header("Content-Type", ctype).body(std::borrow::Cow::Owned(body)).unwrap_or_default()
    };
    if path == "/" || path.is_empty() {
        return reply(200, "text/html; charset=utf-8", TRANSLATOR_HTML.as_bytes().to_vec());
    }
    let name = path.strip_prefix("/f/").unwrap_or("");
    if name.is_empty() || name.starts_with('.') || name != tr_safe_name(name) {
        return reply(404, "text/plain", Vec::new());
    }
    match tr_dir().and_then(|d| std::fs::read(d.join(name)).ok()) {
        Some(b) => reply(200, "application/octet-stream", b),
        None => reply(404, "text/plain", Vec::new()),
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum TrIpc {
    TrReady,
    TrResult { tab: u64, seq: usize, out: Vec<String> },
    TrError { tab: u64, msg: String },
}

#[cfg(target_os = "windows")]
struct TrWin {
    wv: WebView,
    _win: Window,
    ready: bool,
    queue: Vec<String>,
    last: Instant,
}

thread_local! {
    static TRANS: std::cell::RefCell<Option<TrWin>> = const { std::cell::RefCell::new(None) };
}

/// Hands a translation job to the hidden translator, creating it on first use
#[cfg(target_os = "windows")]
fn tr_send(
    elwt: &tao::event_loop::EventLoopWindowTarget<UserEvent>,
    web_context: &mut WebContext,
    proxy: &EventLoopProxy<UserEvent>,
    job: String,
) -> Result<(), String> {
    TRANS.with(|t| {
        let mut t = t.borrow_mut();
        if t.is_none() {
            let win = WindowBuilder::new()
                .with_title("Qrk Traductor")
                .with_decorations(false)
                .with_visible(false)
                .with_skip_taskbar(true)
                .build(elwt)
                .map_err(|e| e.to_string())?;
            let p = proxy.clone();
            let wv = WebViewBuilder::new_with_web_context(web_context)
                .with_asynchronous_custom_protocol("qrktr".into(), |_id, req, responder| {
                    let path = req.uri().path().to_string();
                    std::thread::spawn(move || responder.respond(tr_serve(&path)));
                })
                .with_url("http://qrktr.localhost/")
                .with_ipc_handler(move |req| {
                    if let Ok(m) = serde_json::from_str::<TrIpc>(req.body()) {
                        let _ = p.send_event(UserEvent::TrIpc(m));
                    }
                })
                .with_browser_extensions_enabled(true)
                .with_additional_browser_args(browser_args())
                .build(&win)
                .map_err(|e| e.to_string())?;
            *t = Some(TrWin { wv, _win: win, ready: false, queue: Vec::new(), last: Instant::now() });
        }
        let tw = t.as_mut().ok_or("traductor no disponible")?;
        tw.last = Instant::now();
        if tw.ready {
            let _ = tw.wv.evaluate_script(&format!("window.__qrkTrJob({job});"));
        } else {
            tw.queue.push(job);
        }
        Ok(())
    })
}

#[cfg(not(target_os = "windows"))]
fn tr_send(
    _elwt: &tao::event_loop::EventLoopWindowTarget<UserEvent>,
    _web_context: &mut WebContext,
    _proxy: &EventLoopProxy<UserEvent>,
    _job: String,
) -> Result<(), String> {
    Err("la traducción local aún no está disponible en este sistema".into())
}

const TRANSLATE_JS: &str = r#"(()=>{
 if(window.__qrkTr){const T=window.__qrkTr;removeEventListener('scroll',T.onscroll);delete window.__qrkTr;delete window.__qrkTrApply;
  const H=innerHeight,ds=T.units.filter(u=>u.done);
  // undo mirrors the translation: glitch the text first, then swap back and recompose
  ds.forEach(u=>{const e=u.el||u.w;if(!e)return;const r=e.getBoundingClientRect();e.classList.remove('qrk-gr');if(r.bottom>0&&r.top<H)e.classList.add('qrk-gl');});
  setTimeout(()=>ds.forEach(u=>{const e=u.el||u.w;if(u.el){if(u.el.isConnected)u.el.replaceChildren(...u.orig);}else if(u.node.isConnected)u.node.nodeValue=u.orig;
   if(e){e.classList.remove('qrk-gl');e.classList.add('qrk-gr');setTimeout(()=>e.classList.remove('qrk-gr'),500);}}),450);
  return;}
 const SKIP=/^(SCRIPT|STYLE|NOSCRIPT|TEXTAREA|SVG|PRE|SELECT|IFRAME|CANVAS|VIDEO|AUDIO|OBJECT|INPUT|TITLE)$/i;
 const INL=/^(A|ABBR|ACRONYM|B|BDI|BDO|BIG|CITE|CODE|DATA|DEL|DFN|EM|FONT|I|IMG|INS|KBD|LABEL|MARK|Q|S|SAMP|SMALL|SPAN|STRIKE|STRONG|SUB|SUP|TIME|TT|U|VAR|WBR|BR)$/i;
 const L=/\p{L}/u,units=[];
 if(!document.getElementById('qrk-gl-css')){const st=document.createElement('style');st.id='qrk-gl-css';st.textContent='@keyframes qrkgl{0%,100%{text-shadow:none}15%{text-shadow:.06em 0 #f0f,-.06em 0 #0ff;-webkit-text-fill-color:transparent}30%{text-shadow:-.08em .03em #f0f,.08em -.03em #0ff}45%{text-shadow:.04em 0 #f0f,-.04em 0 #0ff;-webkit-text-fill-color:currentColor}60%{text-shadow:-.1em 0 #0ff,.1em 0 #f0f;-webkit-text-fill-color:transparent}80%{text-shadow:.05em -.03em #f0f,-.05em .03em #0ff}}@keyframes qrkgr{0%{text-shadow:.1em 0 #f0f,-.1em 0 #0ff;-webkit-text-fill-color:transparent}35%{text-shadow:-.07em 0 #f0f,.07em 0 #0ff;-webkit-text-fill-color:currentColor}70%{text-shadow:.03em 0 #f0f,-.03em 0 #0ff}100%{text-shadow:none}}.qrk-gl{animation:qrkgl .6s steps(1) infinite}.qrk-gr{animation:qrkgr .4s steps(1) 1}@media(prefers-reduced-motion:reduce){.qrk-gl,.qrk-gr{animation:none}}';document.head.appendChild(st);}
 const esc=s=>s.replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;');
 const skip=e=>SKIP.test(e.tagName)||e.isContentEditable||e.translate===false||e.classList.contains('notranslate');
 const scan=el=>{
  if(skip(el))return;
  if([...el.children].every(k=>INL.test(k.tagName))){
   const h=el.innerHTML.trim();
   if(h.length<=6000){if(L.test(el.textContent)&&el.textContent.trim().length>1)units.push({el,orig:[...el.childNodes],html:h});return;}
  }
  for(const c of el.childNodes){
   if(c.nodeType===1)scan(c);
   else if(c.nodeType===3&&L.test(c.nodeValue)&&c.nodeValue.trim().length>1)units.push({node:c,orig:c.nodeValue,html:esc(c.nodeValue.trim())});
  }
 };
 scan(document.body);
 const T=window.__qrkTr={units,batches:[],q:[],busy:0};
 const pump=()=>{while(T.busy<3&&T.q.length){const s=T.q.shift();T.busy++;window.ipc.postMessage(JSON.stringify({cmd:'translate',seq:s,texts:T.batches[s].map(i=>units[i].html)}));}};
 // only what is on screen or within ~2 screens below goes in; the rest follows as the page scrolls
 const enqueue=()=>{
  const H=innerHeight,c=[];
  units.forEach((u,i)=>{if(u.q)return;const r=(u.el||u.node.parentElement).getBoundingClientRect();
   if(!r.width&&!r.height){u.k=1e9;}else if(r.bottom>-H&&r.top<H*3){u.k=Math.abs(r.top);}else return;c.push([u.k,i]);});
  c.sort((a,b)=>a[0]-b[0]);
  let cur=[],len=0;const flush=()=>{if(cur.length){T.q.push(T.batches.push(cur)-1);cur=[];len=0;}};
  c.forEach(([,i])=>{const u=units[i];u.q=1;if(u.k<H){const e=tgt(u);if(e)e.classList.add('qrk-gl');}if(cur.length>=30||len+u.html.length>6000)flush();cur.push(i);len+=u.html.length;});
  flush();pump();
 };
 T.onscroll=()=>{clearTimeout(T.tm);T.tm=setTimeout(enqueue,150);};
 addEventListener('scroll',T.onscroll,{passive:true});
 const tgt=u=>{if(u.el)return u.el;if(!u.w&&u.node.isConnected){const w=document.createElement('span');u.node.before(w);w.appendChild(u.node);u.w=w;}return u.w;};
 const html=o=>{const t=document.createElement('template');t.innerHTML=o;return t.content;};
 window.__qrkTrApply=(s,out)=>{T.busy=Math.max(0,T.busy-1);(T.batches[s]||[]).forEach((i,k)=>{const u=units[i],o=out[k];if(!o)return;
  if(u.el){u.el.classList.remove('qrk-gl');if(u.el.isConnected){u.el.replaceChildren(html(o));u.done=true;u.el.classList.add('qrk-gr');setTimeout(()=>u.el.classList.remove('qrk-gr'),500);}}
  else if(u.node.isConnected){const e=tgt(u);if(e)e.classList.remove('qrk-gl');u.node.nodeValue=u.node.nodeValue.replace(u.node.nodeValue.trim(),()=>html(o).textContent);u.done=true;if(e){e.classList.add('qrk-gr');setTimeout(()=>e.classList.remove('qrk-gr'),500);}}});pump();};
 enqueue();
})();"#;

/// Where a tab opened from `parent` goes: after the parent and the tabs already nested under it.
fn child_pos(tabs: &[Tab], parent: u64) -> Option<usize> {
    let mut i = tabs.iter().position(|t| t.id == parent)?;
    let mut family = vec![parent];
    i += 1;
    while i < tabs.len() && tabs[i].opener.is_some_and(|o| family.contains(&o)) {
        family.push(tabs[i].id);
        i += 1;
    }
    Some(i)
}

struct BarAnim {
    from: f32,
    to: f32,
    current: f32,
    started: Instant,
    running: bool,
    gen_id: Arc<AtomicU64>,
}

impl BarAnim {
    fn new() -> Self {
        Self {
            from: 0.0,
            to: 0.0,
            current: 0.0,
            started: Instant::now(),
            running: false,
            gen_id: Arc::new(AtomicU64::new(0)),
        }
    }

    fn animate_to(&mut self, target: f32, proxy: &EventLoopProxy<UserEvent>) {
        if (self.to - target).abs() < 0.001
            && (self.running || (self.current - target).abs() < 0.001)
        {
            return;
        }
        self.from = self.current;
        self.to = target;
        self.started = Instant::now();
        self.running = true;

        let my_gen = self.gen_id.fetch_add(1, Ordering::SeqCst) + 1;
        let gen_ref = self.gen_id.clone();
        let proxy = proxy.clone();
        std::thread::spawn(move || {
            while gen_ref.load(Ordering::SeqCst) == my_gen {
                std::thread::sleep(Duration::from_millis(8));
                if gen_ref.load(Ordering::SeqCst) != my_gen {
                    break;
                }
                if proxy.send_event(UserEvent::AnimTick).is_err() {
                    break;
                }
            }
        });
    }

    fn snap(&mut self, value: f32) {
        self.from = value;
        self.to = value;
        self.current = value;
        self.running = false;
        self.gen_id.fetch_add(1, Ordering::SeqCst);
    }

    fn step(&mut self) -> (f32, bool) {
        if !self.running {
            return (self.current, false);
        }
        let elapsed = self.started.elapsed().as_secs_f32() * 1000.0;
        let t = (elapsed / ANIM_DURATION_MS).clamp(0.0, 1.0);
        let eased = if self.to > self.from {
            1.0 - (1.0 - t).powi(3)
        } else if t < 0.5 {
            4.0 * t * t * t
        } else {
            1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
        };
        self.current = self.from + (self.to - self.from) * eased;
        if t >= 1.0 {
            self.current = self.to;
            self.running = false;
            self.gen_id.fetch_add(1, Ordering::SeqCst);
            return (self.current, true);
        }
        (self.current, false)
    }
}

struct SharedPrefs {
    download_dir: PathBuf,
    download_connections: u32,
    block_trackers: bool,
    block_popups: bool,
    https_only: bool,
    tab_urls: HashMap<u64, String>,
    https_upgraded: HashSet<String>,
    /// site -> (no_js, mobile_ua) for sites whose rules need webview settings changes
    site_js_ua: HashMap<String, (bool, bool)>,
    /// tab -> (no_js, mobile_ua) currently applied to its webview
    tab_applied: HashMap<u64, (bool, bool)>,
    /// URLs already cleaned once (stops loops with servers that re-add tracking params)
    cleaned: HashSet<String>,
}

struct AppState {
    /// Compact mode: window shrunk to the sidebar, tab views hidden (still alive). Not persisted.
    compact: bool,
    /// Set when leaving compact: the next Resized re-applies bounds and visibility (a view shown before the resize lands stays blank)
    compact_refresh: bool,
    /// Before compact: (window size, was maximized, pinned)
    compact_prev: Option<(tao::dpi::PhysicalSize<u32>, bool, bool)>,
    workspaces: Vec<Workspace>,
    translate_ok: bool,
    translate_lang: String,
    groups: Vec<TabGroup>,
    layout: LayoutMode,
    bar_flip: bool,
    pinned: bool,
    material: MaterialMode,
    theme: ThemePref,
    system_dark: bool,
    dark_shade: DarkShade,
    web_transparency: bool,
    force_web_transparency: bool,
    top_drag: bool,
    ws_tint: bool,
    dl_wave: bool,
    dl_sound: bool,
    newtab_start: bool,
    quick_links: Vec<(String, String)>,
    search_engine: SearchEngine,
    homepage: String,
    restore_session: bool,
    default_zoom: f64,
    block_trackers: bool,
    youtube_lite: bool,
    yt_tweaks: youtube_lite::YouTubeTweaks,
    turbo_mode: bool,
    https_only: bool,
    block_popups: bool,
    auto_sleep_mins: u32,
    space_sleep_mins: u32,
    download_dir: String,
    download_connections: u32,
    bookmarks: Vec<Bookmark>,
    history: Vec<HistoryEntry>,
    downloads: Vec<DownloadItem>,
    next_dl_id: u64,
    detected_browsers: Vec<importer::DetectedBrowser>,
    extensions: Vec<extensions::ExtensionInfo>,
    status_notice: String,
    closed_tabs: Vec<String>,
    overlay: OverlayState,
    anim: BarAnim,
    tabs: Vec<Tab>,
    active_id: u64,
    next_id: u64,
    shared_prefs: Arc<RwLock<SharedPrefs>>,
    native_dl_map: HashMap<u64, u64>,
    autoplay_block: bool,
    auto_pip: bool,
    cookie_reject: bool,
    clear_on_close: bool,
    auto_close_hours: u32,
    doh: String,
    site_rules: HashMap<String, SiteRule>,
    watches: Vec<PageWatch>,
    permissions: Vec<PermDto>,
    split_with: Option<u64>,
    prev_active: u64,
    page_index: Option<Arc<features::PageIndex>>,
    window: Option<WindowGeom>,
    passwords: Vec<passwords::Credential>,
    pw_prompt: Option<PwPrompt>,
    pw_unlocked_until: u64,
    pw_unlocking: bool,
    pw_after_unlock: Option<serde_json::Value>,
    pw_offer: bool,
    pw_never: Vec<String>,
    bm_folders: Vec<String>,
    hidden_icons: HashMap<String, Vec<String>>,
}

impl AppState {
    fn sync_shared_prefs(&self) {
        if let Ok(mut sp) = self.shared_prefs.write() {
            sp.download_dir = if self.download_dir.trim().is_empty() {
                default_downloads_dir()
            } else {
                PathBuf::from(&self.download_dir)
            };
            sp.download_connections = self.download_connections;
            sp.block_trackers = self.block_trackers;
            sp.block_popups = self.block_popups;
            sp.https_only = self.https_only;
            sp.tab_urls.clear();
            for t in &self.tabs {
                sp.tab_urls.insert(t.id, t.url.clone());
            }
            sp.site_js_ua = self
                .site_rules
                .iter()
                .filter(|(_, r)| r.no_js || r.mobile_ua)
                .map(|(s, r)| (s.clone(), (r.no_js, r.mobile_ua)))
                .collect();
        }
    }
    fn is_dark(&self) -> bool {
        match self.theme {
            ThemePref::System => self.system_dark,
            ThemePref::Dark => true,
            ThemePref::Light => false,
        }
    }

    fn resolved_theme_str(&self) -> &'static str {
        if self.is_dark() { "dark" } else { "light" }
    }

    fn active_tab(&self) -> Option<&Tab> {
        self.tabs.iter().find(|t| t.id == self.active_id)
    }

    fn rule_for(&self, url: &str) -> SiteRule {
        self.site_rules
            .get(&features::site_of(url))
            .cloned()
            .unwrap_or_default()
    }

    /// Edits the rule of the active tab's site, dropping it when it is back to defaults.
    fn edit_active_rule(&mut self, f: impl FnOnce(&mut SiteRule)) {
        let site = self.active_tab().map(|t| features::site_of(&t.url)).unwrap_or_default();
        if site.is_empty() {
            return;
        }
        let rule = self.site_rules.entry(site.clone()).or_default();
        f(rule);
        if *rule == SiteRule::default() {
            self.site_rules.remove(&site);
        }
        self.sync_shared_prefs();
    }

    /// Right-hand tab of split view, if split view is on and that tab is awake.
    fn split_partner(&self) -> Option<u64> {
        self.split_with.filter(|p| {
            *p != self.active_id
                && self.tabs.iter().any(|t| t.id == *p && t.webview.is_some())
        })
    }

    fn pw_unlocked(&self) -> bool {
        unix_now() < self.pw_unlocked_until
    }

    fn record_history(&mut self, tab_id: u64, title: &str, url: &str) {
        let is_private = self
            .tabs
            .iter()
            .find(|t| t.id == tab_id)
            .map(|t| t.private)
            .unwrap_or(false);
        if is_private || (!url.starts_with("http://") && !url.starts_with("https://")) {
            return;
        }
        let clean_title = if title.is_empty() { url } else { title };
        self.history.retain(|h| h.url != url);
        self.history.insert(
            0,
            HistoryEntry {
                title: clean_title.to_string(),
                url: url.to_string(),
            },
        );
        self.history.truncate(200);
        save_history(&self.history);
    }
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn main_window_ncactivate_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows_sys::Win32::Foundation::WPARAM,
    lparam: windows_sys::Win32::Foundation::LPARAM,
) -> windows_sys::Win32::Foundation::LRESULT {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, GetForegroundWindow, WM_NCACTIVATE, WNDPROC,
    };

    let mut wp = wparam;
    if msg == WM_NCACTIVATE && wparam == 0 {
        let ui_hwnd = OVERLAY_HWND_GLOBAL.load(Ordering::Relaxed);
        let ext_hwnd = EXT_POPUP_HWND_GLOBAL.load(Ordering::Relaxed);
        let fg = GetForegroundWindow() as isize;
        // Keep main_window visually ACTIVE whenever focus is inside our own overlay or extension popup!
        if (ui_hwnd != 0 && (lparam == ui_hwnd || fg == ui_hwnd))
            || (ext_hwnd != 0 && (lparam == ext_hwnd || fg == ext_hwnd))
        {
            wp = 1;
        }
    }

    let orig = ORIG_MAIN_WNDPROC.load(Ordering::Relaxed);
    let proc: WNDPROC = std::mem::transmute(orig);
    CallWindowProcW(proc, hwnd, msg, wp, lparam)
}

#[cfg(target_os = "windows")]
fn install_active_sync_hook(main_window: &Window, ui_window: &Window) {
    use tao::platform::windows::WindowExtWindows;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowLongPtrW, GWLP_WNDPROC};

    let main_hwnd = main_window.hwnd() as windows_sys::Win32::Foundation::HWND;
    let ui_hwnd = ui_window.hwnd() as isize;
    OVERLAY_HWND_GLOBAL.store(ui_hwnd, Ordering::Relaxed);
    unsafe {
        let prev = SetWindowLongPtrW(
            main_hwnd,
            GWLP_WNDPROC,
            main_window_ncactivate_proc as *const () as isize,
        );
        ORIG_MAIN_WNDPROC.store(prev, Ordering::Relaxed);
    }
}

#[cfg(target_os = "windows")]
fn apply_window_theme(window: &Window, dark: bool, shade: DarkShade) {
    use tao::platform::windows::WindowExtWindows;
    use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
    let hwnd = window.hwnd() as windows_sys::Win32::Foundation::HWND;
    unsafe {
        THEME_RGB.store(
            if dark { match shade { DarkShade::Black => 0x000D0D0D, DarkShade::Gray => 0x00181818 } } else { 0x00F2F5F6 },
            Ordering::Relaxed,
        );
        let flag: i32 = if dark { 1 } else { 0 };
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            &flag as *const _ as *const _,
            std::mem::size_of::<i32>() as u32,
        );
    }
}

/// Closing: DWM's fade snapshots the window after the page views are already gone, so it fades out see-through. Just hide it.
fn hide_for_exit(main_window: &Window, ui_window: &Window) {
    #[cfg(target_os = "windows")]
    {
        use tao::platform::windows::WindowExtWindows;
        use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
        for w in [main_window, ui_window] {
            let off: i32 = 1;
            unsafe { DwmSetWindowAttribute(w.hwnd() as _, 3, &off as *const _ as *const _, 4) }; // DWMWA_TRANSITIONS_FORCEDISABLED
        }
    }
    ui_window.set_visible(false);
    main_window.set_visible(false);
}

/// Window colour chosen by apply_window_theme (BGR): what the main window shows while it is opaque.
#[cfg(target_os = "windows")]
static THEME_RGB: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x00181818);
/// Until the first page has painted the main window is a plain opaque rectangle: tao makes it see-through,
/// and the page views take a moment to exist, so the desktop would show through the content area.
#[cfg(target_os = "windows")]
static MAIN_OPAQUE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

#[cfg(target_os = "windows")]
fn apply_main_backdrop(window: &Window, material: MaterialMode, web_transparency: bool) {
    use tao::platform::windows::WindowExtWindows;
    use windows_sys::Win32::Graphics::Dwm::{DwmExtendFrameIntoClientArea, DwmSetWindowAttribute};
    use windows_sys::Win32::UI::Controls::MARGINS;

    let hwnd = window.hwnd() as windows_sys::Win32::Foundation::HWND;
    let opaque = MAIN_OPAQUE.load(Ordering::Relaxed);
    // Pages paint their own opaque background, so the material only shows where one is see-through (start page)
    let _ = web_transparency;
    let use_glass = material != MaterialMode::Matte;
    let backdrop: i32 = if !use_glass || opaque {
        1 // DWMSBT_NONE
    } else {
        match material {
            MaterialMode::Acrylic => 3, // DWMSBT_TRANSIENTWINDOW
            MaterialMode::Matte => 1,   // DWMSBT_NONE
        }
    };
    const DWMWA_SYSTEMBACKDROP_TYPE: u32 = 38;
    unsafe {
        let e = if opaque { 0 } else { -1 };
        let margins = MARGINS {
            cxLeftWidth: e,
            cxRightWidth: e,
            cyTopHeight: e,
            cyBottomHeight: e,
        };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
        {
            use windows_sys::Win32::Graphics::Dwm::{DwmEnableBlurBehindWindow, DWM_BLURBEHIND, DWM_BB_BLURREGION, DWM_BB_ENABLE};
            use windows_sys::Win32::Graphics::Gdi::{CreateRectRgn, CreateSolidBrush, DeleteObject};
            use windows_sys::Win32::UI::WindowsAndMessaging::{SetClassLongPtrW, GCLP_HBRBACKGROUND};
            if opaque {
                let bb = DWM_BLURBEHIND { dwFlags: DWM_BB_ENABLE, fEnable: 0, hRgnBlur: std::ptr::null_mut(), fTransitionOnMaximized: 0 };
                let _ = DwmEnableBlurBehindWindow(hwnd, &bb);
                let brush = CreateSolidBrush(THEME_RGB.load(Ordering::Relaxed));
                SetClassLongPtrW(hwnd, GCLP_HBRBACKGROUND, brush as isize);
            } else {
                // back to what tao set up: whole window see-through, so the bar's material shows
                let region = CreateRectRgn(0, 0, -1, -1);
                let bb = DWM_BLURBEHIND { dwFlags: DWM_BB_ENABLE | DWM_BB_BLURREGION, fEnable: 1, hRgnBlur: region, fTransitionOnMaximized: 0 };
                let _ = DwmEnableBlurBehindWindow(hwnd, &bb);
                DeleteObject(region as _);
                // The class brush is shared by every window, and GDI paint is added on top of the glass: a light one washes it out.
                let brush = CreateSolidBrush(if use_glass { 0 } else { THEME_RGB.load(Ordering::Relaxed) });
                SetClassLongPtrW(hwnd, GCLP_HBRBACKGROUND, brush as isize);
            }
        }
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &backdrop as *const _ as *const _,
            std::mem::size_of::<i32>() as u32,
        );
    }
}

#[cfg(target_os = "windows")]
fn polish_main_window(window: &Window, dark: bool, shade: DarkShade) {
    use tao::platform::windows::WindowExtWindows;
    use windows_sys::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE,
        DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongW, SetWindowLongW, SetWindowPos, GWL_STYLE, SWP_FRAMECHANGED, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, WS_CLIPCHILDREN,
        WS_CLIPSIBLINGS, WS_SYSMENU,
    };

    apply_window_theme(window, dark, shade);
    let hwnd = window.hwnd() as windows_sys::Win32::Foundation::HWND;
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        // Keep WS_CAPTION so Windows 11 DWM preserves Mica/Acrylic backdrop; strip WS_SYSMENU to remove _/□/× buttons.
        let next = (style & !WS_SYSMENU) | WS_CLIPCHILDREN | WS_CLIPSIBLINGS;
        SetWindowLongW(hwnd, GWL_STYLE, next as i32);
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOACTIVATE,
        );

        let corner: i32 = DWMWCP_ROUND as i32;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            &corner as *const _ as *const _,
            std::mem::size_of::<i32>() as u32,
        );
        let no_border: u32 = DWMWA_COLOR_NONE;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR as u32,
            &no_border as *const _ as *const _,
            std::mem::size_of::<u32>() as u32,
        );

        #[repr(C)]
        struct WtaOptions {
            dw_flags: u32,
            dw_mask: u32,
        }
        #[link(name = "uxtheme")]
        extern "system" {
            fn SetWindowThemeAttribute(
                hwnd: windows_sys::Win32::Foundation::HWND,
                e_attribute: u32,
                pv_attribute: *const std::ffi::c_void,
                cb_attribute: u32,
            ) -> i32;
        }
        const WTA_NONCLIENT: u32 = 1;
        const WTNCA_MASK: u32 = 0x0000_0001 | 0x0000_0002 | 0x0000_0004 | 0x0000_0008;
        let opts = WtaOptions {
            dw_flags: WTNCA_MASK,
            dw_mask: WTNCA_MASK,
        };
        let _ = SetWindowThemeAttribute(
            hwnd,
            WTA_NONCLIENT,
            &opts as *const _ as *const std::ffi::c_void,
            std::mem::size_of::<WtaOptions>() as u32,
        );
    }
}

#[cfg(target_os = "windows")]
fn setup_owned_overlay(main_window: &Window, ui_window: &Window, dark: bool, shade: DarkShade) {
    use tao::platform::windows::WindowExtWindows;
    use windows_sys::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE,
        DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetLayeredWindowAttributes, SetWindowLongPtrW, GWL_EXSTYLE,
        GWLP_HWNDPARENT, LWA_ALPHA, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    };

    let main_hwnd = main_window.hwnd() as windows_sys::Win32::Foundation::HWND;
    let ui_hwnd = ui_window.hwnd() as windows_sys::Win32::Foundation::HWND;
    unsafe {
        SetWindowLongPtrW(ui_hwnd, GWLP_HWNDPARENT, main_hwnd as isize);

        let ex = GetWindowLongPtrW(ui_hwnd, GWL_EXSTYLE);
        SetWindowLongPtrW(
            ui_hwnd,
            GWL_EXSTYLE,
            ex | (WS_EX_NOACTIVATE as isize) | (WS_EX_LAYERED as isize),
        );
        SetLayeredWindowAttributes(ui_hwnd, 0, 0, LWA_ALPHA);

        let corner: i32 = DWMWCP_ROUND as i32;
        let _ = DwmSetWindowAttribute(
            ui_hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            &corner as *const _ as *const _,
            std::mem::size_of::<i32>() as u32,
        );
        let no_border: u32 = DWMWA_COLOR_NONE;
        let _ = DwmSetWindowAttribute(
            ui_hwnd,
            DWMWA_BORDER_COLOR as u32,
            &no_border as *const _ as *const _,
            std::mem::size_of::<u32>() as u32,
        );
    }
    apply_window_theme(ui_window, dark, shade);
    install_active_sync_hook(main_window, ui_window);
}

#[cfg(target_os = "windows")]
fn set_overlay_noactivate(ui_window: &Window, noactivate: bool) {
    use tao::platform::windows::WindowExtWindows;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetWindowLongPtrW, GWL_EXSTYLE, WS_EX_NOACTIVATE,
    };
    let ui_hwnd = ui_window.hwnd() as windows_sys::Win32::Foundation::HWND;
    unsafe {
        let ex = GetWindowLongPtrW(ui_hwnd, GWL_EXSTYLE);
        let next = if noactivate {
            ex | (WS_EX_NOACTIVATE as isize)
        } else {
            ex & !(WS_EX_NOACTIVATE as isize)
        };
        if next != ex {
            SetWindowLongPtrW(ui_hwnd, GWL_EXSTYLE, next);
        }
    }
}

#[cfg(target_os = "windows")]
fn set_overlay_alpha(ui_window: &Window, alpha: u8) {
    use tao::platform::windows::WindowExtWindows;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetLayeredWindowAttributes, LWA_ALPHA};
    let ui_hwnd = ui_window.hwnd() as windows_sys::Win32::Foundation::HWND;
    unsafe {
        SetLayeredWindowAttributes(ui_hwnd, 0, alpha, LWA_ALPHA);
    }
}

#[cfg(target_os = "windows")]
fn show_overlay_win32(ui_window: &Window, x: i32, y: i32, w: i32, h: i32, show: bool, activate: bool) {
    use tao::platform::windows::WindowExtWindows;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, ShowWindow, HWND_TOP, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE,
    };
    let ui_hwnd = ui_window.hwnd() as windows_sys::Win32::Foundation::HWND;
    unsafe {
        if show {
            let mut flags = SWP_SHOWWINDOW;
            if !activate {
                flags |= SWP_NOACTIVATE;
            }
            SetWindowPos(ui_hwnd, HWND_TOP, x, y, w, h, flags);
        } else {
            ShowWindow(ui_hwnd, SW_HIDE);
        }
    }
}

/// Options and the dropdown windows: the system's own Acrylic (not a tinted blur), like the main window.
#[cfg(target_os = "windows")]
fn apply_popup_backdrop(win: &Window, material: MaterialMode, dark: bool, shade: DarkShade) {
    use tao::platform::windows::WindowExtWindows;
    use windows_sys::Win32::Graphics::Dwm::{DwmExtendFrameIntoClientArea, DwmSetWindowAttribute};
    use windows_sys::Win32::UI::Controls::MARGINS;
    // blur-behind accent off: it would paint over the system material
    apply_overlay_backdrop(win, MaterialMode::Matte, dark, shade, false);
    let backdrop: i32 = match material {
        MaterialMode::Acrylic => 3,
        MaterialMode::Matte => 1,
    };
    let hwnd = win.hwnd() as windows_sys::Win32::Foundation::HWND;
    unsafe {
        let m = MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &m);
        let _ = DwmSetWindowAttribute(hwnd, 38, &backdrop as *const _ as *const _, 4);
        // the system material makes DWM draw the caption buttons faintly: drop the system menu, as the main window does
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowLongW, SetWindowLongW, SetWindowPos, GWL_STYLE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WS_SYSMENU};
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        if style & WS_SYSMENU != 0 {
            SetWindowLongW(hwnd, GWL_STYLE, (style & !WS_SYSMENU) as i32);
            SetWindowPos(hwnd, std::ptr::null_mut(), 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }
}

#[cfg(target_os = "windows")]
fn apply_overlay_backdrop(
    ui_window: &Window,
    material: MaterialMode,
    dark: bool,
    shade: DarkShade,
    is_modal: bool,
) {
    use tao::platform::windows::WindowExtWindows;

    #[repr(C)]
    struct AccentPolicy {
        accent_state: u32,
        accent_flags: u32,
        gradient_color: u32,
        animation_id: u32,
    }

    #[repr(C)]
    struct WindowCompositionAttribData {
        attrib: u32,
        pv_data: *mut AccentPolicy,
        cb_data: usize,
    }

    type SetWcaFn = unsafe extern "system" fn(
        windows_sys::Win32::Foundation::HWND,
        *mut WindowCompositionAttribData,
    ) -> i32;

    const WCA_ACCENT_POLICY: u32 = 19;
    const ACCENT_DISABLED: u32 = 0;
    const ACCENT_ENABLE_ACRYLICBLURBEHIND: u32 = 4;

    let _ = is_modal; // modals get the same material as the bar
    let (accent_state, gradient_color) = if dark {
        match (material, shade) {
            (MaterialMode::Acrylic, DarkShade::Black) => (ACCENT_ENABLE_ACRYLICBLURBEHIND, 0x42080808),
            (MaterialMode::Acrylic, DarkShade::Gray) => (ACCENT_ENABLE_ACRYLICBLURBEHIND, 0x4A1A1A1A),
            (MaterialMode::Matte, _) => (ACCENT_DISABLED, 0x00000000),
        }
    } else {
        match material {
            MaterialMode::Acrylic => (ACCENT_ENABLE_ACRYLICBLURBEHIND, 0x58F2F5F6),
            MaterialMode::Matte => (ACCENT_DISABLED, 0x00000000),
        }
    };

    let mut policy = AccentPolicy {
        accent_state,
        accent_flags: 2,
        gradient_color,
        animation_id: 0,
    };

    let mut data = WindowCompositionAttribData {
        attrib: WCA_ACCENT_POLICY,
        pv_data: &mut policy,
        cb_data: std::mem::size_of::<AccentPolicy>(),
    };

    // one key per window: a shared key made the second window with the same material skip its backdrop
    static LAST_BACKDROP: std::sync::Mutex<Vec<(isize, u64)>> = std::sync::Mutex::new(Vec::new());
    static SET_WCA_FN: OnceLock<Option<usize>> = OnceLock::new();

    let ui_hwnd = ui_window.hwnd() as windows_sys::Win32::Foundation::HWND;
    let state_key = ((accent_state as u64) << 32) | (gradient_color as u64);
    {
        let mut last = LAST_BACKDROP.lock().unwrap_or_else(|e| e.into_inner());
        match last.iter_mut().find(|(h, _)| *h == ui_hwnd as isize) {
            Some((_, k)) if *k == state_key => return,
            Some((_, k)) => *k = state_key,
            None => last.push((ui_hwnd as isize, state_key)),
        }
    }

    let fn_addr = *SET_WCA_FN.get_or_init(|| unsafe {
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
        let user32 = GetModuleHandleA(b"user32.dll\0".as_ptr());
        if user32.is_null() {
            None
        } else {
            GetProcAddress(user32, b"SetWindowCompositionAttribute\0".as_ptr())
                .map(|p| p as usize)
        }
    });
    if let Some(addr) = fn_addr {
        unsafe {
            let func: SetWcaFn = std::mem::transmute(addr);
            let _ = func(ui_hwnd, &mut data);
        }
    }
}

fn is_local_host(url_without_scheme: &str) -> bool {
    let authority = url_without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let host = if authority.starts_with('[') {
        authority.split(']').next().unwrap_or("").trim_start_matches('[')
    } else {
        authority.split(':').next().unwrap_or("")
    };
    host == "localhost"
        || host == "127.0.0.1"
        || host == "0.0.0.0"
        || host == "::1"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.starts_with("192.168.")
        || host.starts_with("10.")
        || (host.starts_with("172.")
            && host
                .split('.')
                .nth(1)
                .and_then(|o| o.parse::<u8>().ok())
                .map(|o| (16..=31).contains(&o))
                .unwrap_or(false))
}

fn looks_like_host_or_port(s: &str) -> bool {
    if is_local_host(s) {
        return true;
    }
    let authority = s.split(['/', '?', '#']).next().unwrap_or("");
    if let Some((h, port)) = authority.rsplit_once(':') {
        if !h.is_empty() && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) {
            return true;
        }
    }
    s.contains('.')
}

fn normalize_url(input: &str, engine: SearchEngine, https_only: bool) -> String {
    let s = input.trim();
    if s.is_empty() || s == "qrk://start" {
        return "qrk://start".to_string();
    }
    let lower = s.to_ascii_lowercase();
    for passthrough in [
        "https://",
        "chrome-extension://",
        "edge://",
        "about:",
        "data:",
        "blob:",
        "file://",
        "magnet:",
        "mailto:",
    ] {
        if lower.starts_with(passthrough) {
            return s.to_string();
        }
    }
    if let Some(rest) = s.strip_prefix("http://").or_else(|| s.strip_prefix("HTTP://")) {
        return if https_only && !is_local_host(rest) {
            format!("https://{rest}")
        } else {
            format!("http://{rest}")
        };
    }
    if let Some(url) = features::bang_url(s) {
        return url;
    }
    if !s.contains(' ') && looks_like_host_or_port(s) {
        return if is_local_host(s) {
            format!("http://{s}")
        } else {
            format!("https://{s}")
        };
    }
    let encoded = features::encode_query(s);
    engine.search_url(&encoded)
}

const SPLIT_GAP: f64 = 6.0;

fn logical_rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
    Rect {
        position: LogicalPosition::new(x, y).into(),
        size: LogicalSize::new(w, h).into(),
    }
}

/// Active tab's rect: the whole content area, or its left half in split view.
fn full_content_rect(main_window: &Window, app: &AppState) -> Rect {
    let (x, y, w, h) = content_area(main_window, app);
    if app.split_partner().is_some() {
        logical_rect(x, y, ((w - SPLIT_GAP) / 2.0).max(1.0), h)
    } else {
        logical_rect(x, y, w, h)
    }
}

/// Right half of the content area (split view partner).
fn partner_rect(main_window: &Window, app: &AppState) -> Rect {
    let (x, y, w, h) = content_area(main_window, app);
    let half = ((w - SPLIT_GAP) / 2.0).max(1.0);
    logical_rect(x + half + SPLIT_GAP, y, half, h)
}

fn content_area(main_window: &Window, app: &AppState) -> (f64, f64, f64, f64) {
    // Compact: pages keep their normal size but sit past the window edge (clipped, still "visible" so media keeps playing)
    let size = app.compact_prev.map_or_else(|| main_window.inner_size(), |p| p.0);
    let scale = main_window.scale_factor();
    let total_w = (size.width as f64 / scale).max(1.0);
    let total_h = (size.height as f64 / scale).max(1.0);
    let (x, y, w, h) = if app.pinned {
        match app.layout {
            LayoutMode::Sidebar => (
                if app.bar_flip { 0.0 } else { sidebar_w().min(total_w - 1.0).max(0.0) },
                0.0,
                (total_w - sidebar_w()).max(1.0),
                total_h,
            ),
            LayoutMode::Topbar => (
                0.0,
                // bar at the bottom: on macOS the page still has to clear the titlebar strip
                if !app.bar_flip { TOPBAR_HEIGHT.min(total_h - 1.0).max(0.0) } else if cfg!(target_os = "macos") { MAC_TITLEBAR } else { 0.0 },
                total_w,
                (total_h - TOPBAR_HEIGHT).max(1.0),
            ),
        }
    } else if cfg!(target_os = "macos") {
        // A titlebar strip so the traffic lights never sit on top of the page
        (0.0, MAC_TITLEBAR.min(total_h - 1.0), total_w, (total_h - MAC_TITLEBAR).max(1.0))
    } else {
        (0.0, 0.0, total_w, total_h)
    };
    (x, y, w, h)
}

const MAC_TITLEBAR: f64 = 28.0;

fn focus_active_webview(main_window: &Window, app: &AppState) {
    main_window.set_focus();
    if let Some(wv) = app.active_tab().and_then(|t| t.webview.as_ref()) {
        let _ = wv.focus();
    }
}

fn parse_resize_dir(s: &str) -> Option<ResizeDirection> {
    match s {
        "n" => Some(ResizeDirection::North),
        "s" => Some(ResizeDirection::South),
        "e" => Some(ResizeDirection::East),
        "w" => Some(ResizeDirection::West),
        "ne" => Some(ResizeDirection::NorthEast),
        "nw" => Some(ResizeDirection::NorthWest),
        "se" => Some(ResizeDirection::SouthEast),
        "sw" => Some(ResizeDirection::SouthWest),
        _ => None,
    }
}

struct TabCreateOpts {
    dark: bool,
    shade: DarkShade,
    translucent: bool,
    top_drag: bool,
    block_trackers: bool,
    youtube_lite: bool,
    yt_tweaks: youtube_lite::YouTubeTweaks,
    turbo_mode: bool,
    zoom: f64,
    private: bool,
    shared_prefs: Arc<RwLock<SharedPrefs>>,
    block_autoplay: bool,
    cookie_reject: bool,
}

impl TabCreateOpts {
    fn warm_sig(&self) -> u64 {
        let shade_bit = match self.shade {
            DarkShade::Black => 0u64,
            DarkShade::Gray => 1u64,
        };
        (self.dark as u64)
            | (shade_bit << 1)
            | ((self.translucent as u64) << 2)
            | ((self.top_drag as u64) << 3)
            | ((self.block_trackers as u64) << 4)
            | ((self.youtube_lite as u64) << 5)
            | ((self.turbo_mode as u64) << 6)
            | ((self.block_autoplay as u64) << 7)
            | ((self.cookie_reject as u64) << 8)
            | (self.yt_tweaks.flags_bits() << 9)
    }
}

impl AppState {
    fn tab_opts(&self, zoom: f64, private: bool) -> TabCreateOpts {
        TabCreateOpts {
            dark: self.is_dark(),
            shade: self.dark_shade,
            translucent: self.material != MaterialMode::Matte,
            top_drag: self.top_drag,
            block_trackers: self.block_trackers,
            youtube_lite: self.yt_tweaks.lite_active(),
            yt_tweaks: self.yt_tweaks,
            turbo_mode: self.turbo_mode,
            zoom,
            private,
            shared_prefs: self.shared_prefs.clone(),
            block_autoplay: self.autoplay_block,
            cookie_reject: self.cookie_reject,
        }
    }
}

static NEXT_NATIVE_DL_KEY: AtomicU64 = AtomicU64::new(1);

fn build_tab_webview_raw(
    main_window: &Window,
    web_context: &mut WebContext,
    slot: Arc<AtomicU64>,
    initial_url: Option<&str>,
    visible: bool,
    bounds: Rect,
    opts: TabCreateOpts,
    proxy: EventLoopProxy<UserEvent>,
) -> WebView {
    let proxy_ipc = proxy.clone();
    let proxy_title = proxy.clone();
    let proxy_nav = proxy.clone();
    let proxy_newwin = proxy.clone();
    let proxy_dl_start = proxy.clone();
    #[cfg(target_os = "windows")]
    let proxy_audio = proxy.clone();
    let proxy_source = proxy.clone();
    #[cfg(target_os = "windows")]
    let proxy_native = proxy.clone();
    let proxy_load = proxy.clone();
    let proxy_dl_done = proxy;

    let slot_ipc = slot.clone();
    let slot_title = slot.clone();
    let slot_nav = slot.clone();
    let slot_load = slot.clone();
    
    let slot_newwin = slot.clone();
    let slot_dl = slot.clone();
    #[cfg(target_os = "windows")]
    let slot_audio = slot.clone();
    let slot_source = slot.clone();

    // Solid until the page has painted (then "painted" makes it see-through when translucency is on),
    // so a new or woken tab never shows the window behind it
    let bg = if opts.dark {
        match opts.shade {
            DarkShade::Black => (13, 13, 13, 255),
            DarkShade::Gray => (24, 24, 24, 255),
        }
    } else {
        (246, 245, 242, 255)
    };

    let init_prefs = format!(
        "window.__qrkBlockAutoplay = {}; window.__qrkCookieReject = {}; window.__qrkTopDrag = {}; window.__qrkBlockTrackers = {}; window.__qrkYoutubeLite = {}; window.__qrkYt = {}; window.__qrkTurbo = {}; window.__qrkInitialTheme = '{}'; window.__qrkInitialShade = '{}'; window.__qrkInitialTranslucent = {}; {}\n{}",
        opts.block_autoplay,
        opts.cookie_reject,
        if opts.top_drag { "true" } else { "false" },
        if opts.block_trackers { "true" } else { "false" },
        if opts.youtube_lite { "true" } else { "false" },
        opts.yt_tweaks.to_js_literal(),
        if opts.turbo_mode { "true" } else { "false" },
        if opts.dark { "dark" } else { "light" },
        opts.shade.as_str(),
        if opts.translucent { "true" } else { "false" },
        adblock::allow_js(),
        CONTENT_INIT_SCRIPT.replace("__QRK_GESTURE__", gesture_key())
    );

    let is_private = opts.private;
    SLOTS.lock().unwrap().push(Arc::downgrade(&slot));
    let init_tid = slot.load(Ordering::Acquire);
    if init_tid != 0 {
        // A fresh webview starts with default JS/UA settings
        if let Ok(mut p) = opts.shared_prefs.write() {
            p.tab_applied.remove(&init_tid);
        }
    }
    let prefs_nav = opts.shared_prefs.clone();
    let prefs_newwin = opts.shared_prefs.clone();
    let prefs_dl = opts.shared_prefs;
    let active_native_dls: Arc<std::sync::Mutex<Vec<(String, u64)>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let active_native_dls_done = active_native_dls.clone();

    let mut builder = WebViewBuilder::new_with_web_context(web_context)
        .with_bounds(bounds)
        .with_visible(visible)
        .with_transparent(true)
        .with_background_color(bg)
        .with_devtools(true)
        .with_incognito(is_private)
        .with_initialization_script(&init_prefs)
        .with_ipc_handler(move |req| {
            let tab_id = slot_ipc.load(Ordering::Acquire);
            if tab_id == 0 {
                return;
            }
            if let Ok(cmd) = serde_json::from_str::<ContentIpcCmd>(req.body()) {
                let src = req.uri().to_string();
                let _ = proxy_ipc.send_event(UserEvent::ContentIpc { tab_id, cmd, src });
            }
        })
        .with_document_title_changed_handler(move |title| {
            let tab_id = slot_title.load(Ordering::Acquire);
            if tab_id != 0 {
                let _ = proxy_title.send_event(UserEvent::TitleChanged { tab_id, title });
            }
        })
        .with_on_page_load_handler(move |event, url| {
            // Going back to the Inicio entry under a prerendered page lands on a bare about:blank
            let tab_id = slot_load.load(Ordering::Acquire);
            if tab_id != 0 && url == "about:blank" && matches!(event, wry::PageLoadEvent::Finished) {
                let _ = proxy_load.send_event(UserEvent::ContentIpc { tab_id, cmd: ContentIpcCmd::StartShown, src: url });
            }
        })
        .with_navigation_handler(move |next_url| {
            let tab_id = slot_nav.load(Ordering::Acquire);
            if tab_id == 0 {
                return true;
            }
            if torrent::is_magnet(&next_url) {
                let _ = proxy_nav.send_event(UserEvent::StartDownloadFromTab {
                    tab_id: Some(tab_id),
                    url: next_url,
                });
                return false;
            }
            let (block_trackers, https_only) = prefs_nav
                .read()
                .map(|p| (p.block_trackers, p.https_only))
                .unwrap_or((true, true));
            if block_trackers
                && (adblock::should_block(&next_url, &next_url, "document")
                    || is_blocked_tracker(&next_url))
            {
                return false;
            }
            if let Some(rest) = next_url.strip_prefix("http://") {
                if https_only && !is_local_host(rest) {
                    let host = rest.split('/').next().unwrap_or("").to_ascii_lowercase();
                    let already_tried = prefs_nav
                        .write()
                        .map(|mut p| !p.https_upgraded.insert(host))
                        .unwrap_or(true);
                    if !already_tried {
                        let upgraded = format!("https://{rest}");
                        let _ = proxy_nav.send_event(UserEvent::OpenLinkTab {
                            url: format!("__UPGRADE_IN_PLACE__:{tab_id}:{upgraded}"),
                            private: is_private,
                            opener: None,
                        });
                        return false;
                    }
                }
            }
            if next_url.starts_with("http://") || next_url.starts_with("https://") {
                // Strip tracking params once per URL, and apply per-site JS/UA rules, by
                // cancelling and re-navigating (settings only apply to the next navigation).
                let clean = features::clean_url(&next_url);
                let first_clean = clean != next_url
                    && prefs_nav
                        .write()
                        .map(|mut p| p.cleaned.insert(next_url.clone()))
                        .unwrap_or(false);
                let (want, have) = prefs_nav
                    .read()
                    .map(|p| {
                        (
                            p.site_js_ua
                                .get(&features::site_of(&clean))
                                .copied()
                                .unwrap_or((false, false)),
                            p.tab_applied.get(&tab_id).copied().unwrap_or((false, false)),
                        )
                    })
                    .unwrap_or(((false, false), (false, false)));
                if first_clean || want != have {
                    let target = if first_clean { clean } else { next_url.clone() };
                    let _ = proxy_nav.send_event(UserEvent::OpenLinkTab {
                        url: format!("__UPGRADE_IN_PLACE__:{tab_id}:{target}"),
                        private: is_private,
                        opener: None,
                    });
                    return false;
                }
            }
            if next_url.starts_with("http://")
                || next_url.starts_with("https://")
                || next_url.starts_with("chrome-extension://")
            {
                if let Ok(mut p) = prefs_nav.write() {
                    p.tab_urls.insert(tab_id, next_url.clone());
                }
                let _ = proxy_nav.send_event(UserEvent::UrlChanged {
                    tab_id,
                    url: next_url,
                });
            }
            true
        })
        .with_new_window_req_handler(move |next_url, features| {
            let tab_id = slot_newwin.load(Ordering::Acquire);
            if tab_id == 0 {
                return NewWindowResponse::Deny;
            }
            if next_url.starts_with("chrome-extension://") {
                let _ = proxy_newwin.send_event(UserEvent::OpenLinkTab {
                    url: next_url,
                    private: is_private,
                    opener: Some(tab_id),
                });
                return NewWindowResponse::Deny;
            }
            let block_popups = prefs_newwin
                .read()
                .map(|p| p.block_popups)
                .unwrap_or(false);
            if block_popups {
                return NewWindowResponse::Deny;
            }
            // Keep window.opener alive for OAuth / SSO login popups (sized/positioned or about:blank)
            let is_popup_window = features.size.is_some()
                || features.position.is_some()
                || next_url.is_empty()
                || next_url == "about:blank";
            if is_popup_window {
                return NewWindowResponse::Allow;
            }
            if next_url.starts_with("http://") || next_url.starts_with("https://") {
                let _ = proxy_newwin.send_event(UserEvent::OpenLinkTab {
                    url: next_url,
                    private: is_private,
                    opener: Some(tab_id),
                });
            }
            NewWindowResponse::Deny
        })
        .with_download_started_handler(move |dl_url, path| {
            let tab_id = slot_dl.load(Ordering::Acquire);
            if tab_id == 0 {
                return false;
            }
            let file_name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "descarga".into());
            let (dl_dir, dl_conns, page_url) = prefs_dl
                .read()
                .map(|p| {
                    (
                        p.download_dir.clone(),
                        p.download_connections,
                        p.tab_urls.get(&tab_id).cloned().unwrap_or_default(),
                    )
                })
                .unwrap_or_else(|_| (default_downloads_dir(), 8, String::new()));

            if let Some(store_target) =
                extensions::detect_extension_download(&dl_url, &file_name, &page_url)
            {
                let _ = proxy_dl_start.send_event(UserEvent::ConfirmExtension(store_target));
                return false;
            }
            if dl_url.to_ascii_lowercase().contains("permanently-removed.invalid") {
                return false;
            }
            if torrent::is_magnet(&dl_url) {
                let _ = proxy_dl_start.send_event(UserEvent::StartDownloadFromTab {
                    tab_id: Some(tab_id),
                    url: dl_url,
                });
                return false;
            }
            let is_dot_torrent = file_name.to_ascii_lowercase().ends_with(".torrent")
                || torrent::is_torrent_source(&dl_url);

            if !is_dot_torrent
                && dl_conns > 1
                && (dl_url.starts_with("http://") || dl_url.starts_with("https://"))
            {
                if let Ok(mut l) = DL_NAMES.lock() {
                    l.retain(|(u, _)| *u != dl_url);
                    l.push((dl_url.clone(), file_name.clone()));
                    if l.len() > 32 { l.remove(0); }
                }
                let _ = proxy_dl_start.send_event(UserEvent::StartDownloadFromTab {
                    tab_id: Some(tab_id),
                    url: dl_url,
                });
                return false;
            }
            let _ = std::fs::create_dir_all(&dl_dir);
            let target = downloader::unique_target_path(&dl_dir, &file_name);
            *path = target.clone();
            let native_key = NEXT_NATIVE_DL_KEY.fetch_add(1, Ordering::Relaxed);
            if let Ok(mut list) = active_native_dls.lock() {
                list.push((dl_url.clone(), native_key));
            }
            let _ = proxy_dl_start.send_event(UserEvent::DownloadStarted {
                native_key,
                name: file_name,
                path: target.to_string_lossy().into_owned(),
                url: dl_url,
            });
            true
        })
        .with_download_completed_handler(move |dl_url, path, ok| {
            let native_key = active_native_dls_done
                .lock()
                .ok()
                .and_then(|mut list| {
                    list.iter()
                        .position(|(u, _)| *u == dl_url)
                        .map(|i| list.remove(i).1)
                })
                .unwrap_or(0);
            let _ = proxy_dl_done.send_event(UserEvent::DownloadCompleted {
                native_key,
                url: dl_url,
                path,
                ok,
            });
        });

    #[cfg(target_os = "windows")]
    {
        builder = builder.with_browser_extensions_enabled(true)
            .with_additional_browser_args(browser_args());
    }

    let defer_url = match initial_url {
        None | Some("qrk://start") => {
            builder = builder.with_html(START_HTML);
            None
        }
        Some(u) => Some(u),
    };

    let wv = builder
        .build_as_child(main_window)
        .expect("Failed to create tab webview");
    adblock::attach_to_webview(&wv);
    if let Some(target_url) = defer_url {
        let _ = wv.load_url(target_url);
    }
    #[cfg(target_os = "windows")]
    platform::on_audio_changed(&wv, move |playing| {
        let tab_id = slot_audio.load(Ordering::Acquire);
        if tab_id != 0 {
            let _ = proxy_audio.send_event(UserEvent::AudioChanged { tab_id, playing });
        }
    });
    #[cfg(target_os = "windows")]
    platform::on_download_progress(&wv, move |url, downloaded, total, speed_bps, failed| {
        let _ = proxy_native.send_event(UserEvent::NativeProgress { url, downloaded, total, speed_bps, failed });
    });
    // pushState and #fragment moves skip the navigation handler
    #[cfg(target_os = "windows")]
    platform::on_same_document_nav(&wv, move |url| {
        let tab_id = slot_source.load(Ordering::Acquire);
        if tab_id != 0 && (url.starts_with("http://") || url.starts_with("https://")) {
            let _ = proxy_source.send_event(UserEvent::UrlChanged { tab_id, url });
        }
    });
    if (opts.zoom - 1.0).abs() > 0.001 {
        let _ = wv.zoom(opts.zoom);
    }
    wv
}

fn create_tab_webview(
    main_window: &Window,
    ctxs: &mut Ctxs,
    tab_id: u64,
    url: &str,
    bounds: Rect,
    opts: TabCreateOpts,
    proxy: EventLoopProxy<UserEvent>,
) -> WebView {
    create_tab_webview_vis(main_window, ctxs, tab_id, url, bounds, opts, true, proxy)
}

fn create_tab_webview_vis(
    main_window: &Window,
    ctxs: &mut Ctxs,
    tab_id: u64,
    url: &str,
    bounds: Rect,
    opts: TabCreateOpts,
    show_now: bool,
    proxy: EventLoopProxy<UserEvent>,
) -> WebView {
    let ws = tab_ws(tab_id);
    let sig = opts.warm_sig();

    if show_now {
        if let Some(wv) = adopt_prerender(ctxs, tab_id, url, bounds, &opts, &proxy) {
            return wv;
        }
    }

    if !opts.private
        && ctxs
            .warm
            .as_ref()
            .is_some_and(|w| w.ws == ws && w.sig == sig)
    {
        let warm = ctxs.warm.take().unwrap();
        if let Ok(mut p) = opts.shared_prefs.write() {
            p.tab_applied.remove(&tab_id);
        }
        warm.slot.store(tab_id, Ordering::Release);
        let _ = warm.webview.set_bounds(bounds);
        if url == "qrk://start" {
            let _ = warm
                .webview
                .evaluate_script("const q=document.getElementById('q');if(q)q.focus();");
            let _ = proxy.send_event(UserEvent::ContentIpc {
                tab_id,
                cmd: ContentIpcCmd::Painted,
                src: String::new(),
            });
        } else {
            // Hide pre-rendered start page DOM so only the solid bg shows until the target URL commits
            let _ = warm
                .webview
                .evaluate_script("if(document.getElementById('q')){const s=document.createElement('style');s.textContent='body>*{opacity:0!important}';document.documentElement.appendChild(s);setTimeout(()=>s.remove(),3000);}");
            let _ = warm.webview.load_url(url);
        }
        if (opts.zoom - 1.0).abs() > 0.001 {
            let _ = warm.webview.zoom(opts.zoom);
        }
        if show_now {
            let _ = warm.webview.set_visible(true);
        }
        ctxs.schedule_replenish(&proxy, 600);
        return warm.webview;
    }

    if !opts.private
        && ctxs
            .warm
            .as_ref()
            .is_some_and(|w| w.ws == ws && w.sig != sig)
    {
        ctxs.warm = None;
    }

    let is_private = opts.private;
    let slot = Arc::new(AtomicU64::new(tab_id));
    let web_context = ctxs.get(ws);
    let wv = build_tab_webview_raw(
        main_window,
        web_context,
        slot,
        Some(url),
        show_now,
        bounds,
        opts,
        proxy.clone(),
    );
    if !is_private {
        ctxs.schedule_replenish(&proxy, 650);
    }
    wv
}

#[allow(dead_code)]
const GLASS_DARK_TEXT_CSS: &str = "\n:root { color-scheme: dark !important; }\nbody, p, span, li, h1, h2, h3, h4, h5, h6, td, th, label, dt, dd, blockquote, strong, em, b, i, small, summary, figcaption, legend, div, section, article, header, footer, nav, aside, main { color: rgba(255,255,255,0.95) !important; }\na { color: #bcd4ff !important; }\ninput, textarea, select { color: #fff !important; }\n::placeholder { color: rgba(255,255,255,0.55) !important; }\n";
const FORCE_DARK_CSS: &str = "html { filter: invert(0.9) hue-rotate(180deg) !important; background: #fff !important; } img, video, picture, canvas, iframe, embed, object, [style*=\"background-image\"] { filter: invert(1) hue-rotate(180deg) !important; }";

/// Click-equivalent JS run on the tab being left: floats its playing video.
const AUTO_PIP_JS: &str = "(() => { if (document.pictureInPictureElement) return; const v = [...document.querySelectorAll('video')].find(v => !v.paused && !v.ended && v.readyState > 2 && v.videoWidth > 0 && !v.disablePictureInPicture); if (v) v.requestPictureInPicture().catch(() => {}); })()";

const MAX_QUICK_LINKS: usize = 24;

fn default_quick_links() -> Vec<(String, String)> {
    [("YouTube", "https://www.youtube.com"), ("GitHub", "https://github.com"), ("Disney+", "https://www.disneyplus.com"), ("Reddit", "https://www.reddit.com"), ("ChatGPT", "https://chatgpt.com")]
        .map(|(t, u)| (t.to_string(), u.to_string()))
        .to_vec()
}

/// Only web links, bounded, never untitled (the title falls back to the site name).
fn clean_quick_links(links: Vec<(String, String)>) -> Vec<(String, String)> {
    links
        .into_iter()
        .filter(|(_, u)| (u.starts_with("https://") || u.starts_with("http://")) && u.len() <= 2048)
        .map(|(t, u)| {
            let t: String = t.trim().chars().take(40).collect();
            (if t.is_empty() { features::site_of(&u) } else { t }, u)
        })
        .take(MAX_QUICK_LINKS)
        .collect()
}

fn push_quick_links(wv: &WebView, links: &[(String, String)]) {
    let json = serde_json::to_string(links).unwrap_or_else(|_| "[]".into());
    let _ = wv.evaluate_script(&format!("window.__qrkLinks && window.__qrkLinks({json});"));
}

fn broadcast_quick_links(app: &AppState) {
    for t in app.tabs.iter().filter(|t| t.url == "qrk://start") {
        if let Some(wv) = &t.webview {
            push_quick_links(wv, &app.quick_links);
        }
    }
}

/// CSS injected into a page: forced dark mode for that site wins over the translucent web style.
fn page_css(app: &AppState, host: &str) -> String {
    if app
        .site_rules
        .get(&features::site_of_host(host))
        .is_some_and(|r| r.force_dark)
    {
        return FORCE_DARK_CSS.to_string();
    }
    // Zen Internet styles (per-site and universal "force transparency") are switched off: pages keep their own look.
    // To bring them back: restore web_styles::style_for_host here and web_styles::init_background in main().
    String::new()
}

/// Deletes the site's data when the last tab using it is gone (if enabled and not kept by a rule).
fn clear_site_if_unused(app: &AppState, ui_webview: &WebView, url: &str, private: bool) {
    if !app.clear_on_close || private || !url.starts_with("http") {
        return;
    }
    let site = features::site_of(url);
    if site.is_empty()
        || app.rule_for(url).keep_data
        || app.tabs.iter().any(|t| features::site_of(&t.url) == site)
    {
        return;
    }
    clear_site_data(ui_webview, url);
}

/// Cookies (including parent-domain ones) and storage of url's site, via any webview of the profile.
fn clear_site_data(wv: &WebView, url: &str) {
    let host = features::host_of(url);
    let site = features::site_of(url);
    let mut origins = vec![
        format!("https://{site}"),
        format!("https://www.{site}"),
        format!("https://{host}"),
        format!("http://{host}"),
    ];
    origins.sort();
    origins.dedup();
    for origin in &origins {
        if let Ok(cookies) = wv.cookies_for_url(origin) {
            for c in cookies {
                let _ = wv.delete_cookie(&c);
            }
        }
        #[cfg(target_os = "windows")]
        platform::cdp(
            wv,
            "Storage.clearDataForOrigin",
            &serde_json::json!({ "origin": origin, "storageTypes": "all" }),
        );
    }
}

fn apply_web_style_to_tab(wv: &WebView, url: &str, app: &AppState) {
    let css = page_css(app, &features::host_of(url));
    if let Ok(json_css) = serde_json::to_string(&css) {
        let _ = wv.evaluate_script(&format!(
            "window.__qrkApplyWebCss && window.__qrkApplyWebCss({json_css});"
        ));
    }
}

fn sync_tab_prefs(app: &AppState) {
    let translucent = app.material != MaterialMode::Matte;
    let script = format!(
        "window.__qrkBlockAutoplay = {}; window.__qrkCookieReject = {}; window.__qrkTheme = '{}'; window.__qrkTopDrag = {}; window.__qrkBlockTrackers = {}; window.__qrkYoutubeLite = {}; window.__qrkYt = {}; window.__qrkTurbo = {}; {} if (window.__qrkApplyYtTweaks) window.__qrkApplyYtTweaks(); if (window.__qrkSetTheme) window.__qrkSetTheme('{}', '{}', {});",
        app.autoplay_block,
        app.cookie_reject,
        app.resolved_theme_str(),
        if app.top_drag { "true" } else { "false" },
        if app.block_trackers { "true" } else { "false" },
        if app.yt_tweaks.lite_active() { "true" } else { "false" },
        app.yt_tweaks.to_js_literal(),
        if app.turbo_mode { "true" } else { "false" },
        adblock::allow_js(),
        app.resolved_theme_str(),
        app.dark_shade.as_str(),
        if translucent { "true" } else { "false" },
    );
    for tab in &app.tabs {
        if let Some(wv) = &tab.webview {
            let _ = wv.evaluate_script(&script);
            apply_web_style_to_tab(wv, &tab.url, app);
        }
    }
}

fn overlay_geometry(main_window: &Window, app: &AppState) -> Option<(i32, i32, u32, u32, bool)> {
    let pos = main_window.inner_position().ok()?;
    let size = main_window.inner_size();
    let scale = main_window.scale_factor();
    // On Windows Options is its own window; elsewhere it is still a full-window modal
    let is_modal = app.overlay == OverlayState::PaletteOpen || (cfg!(not(target_os = "windows")) && app.overlay == OverlayState::SettingsOpen);
    let (uw, uh) = if is_modal {
        (size.width.max(1), size.height.max(1))
    } else {
        match app.layout {
            LayoutMode::Sidebar => (
                ((sidebar_w() * scale).round() as u32)
                    .min(size.width)
                    .max(1),
                size.height.max(1),
            ),
            LayoutMode::Topbar => (
                size.width.max(1),
                ((TOPBAR_HEIGHT * scale).round() as u32)
                    .min(size.height)
                    .max(1),
            ),
        }
    };
    let (mut x, mut y) = (pos.x, pos.y);
    if app.bar_flip && !is_modal {
        x += size.width.saturating_sub(uw) as i32;
        y += size.height.saturating_sub(uh) as i32;
    }
    Some((x, y, uw, uh, is_modal))
}

/// Pinned, the bar is square where it meets the page. DWM cannot round single corners, so it rounds
/// none and a window region rounds the two on the window's outline.
#[cfg(target_os = "windows")]
fn shape_bar_corners(main_window: &Window, ui_window: &Window, app: &AppState, w: i32, h: i32, split: bool) {
    use tao::platform::windows::WindowExtWindows;
    use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUND};
    use windows_sys::Win32::Graphics::Gdi::{CombineRgn, CreateRectRgn, CreateRoundRectRgn, DeleteObject, SetWindowRgn, RGN_OR};
    let hwnd = ui_window.hwnd() as windows_sys::Win32::Foundation::HWND;
    // touching a window that was never shaped turns its blur off: leave the floating bar alone
    static SHAPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let was_shaped = SHAPED.swap(split, Ordering::Relaxed);
    if !was_shaped && !split {
        return;
    }
    // unshaping leaves the old paint until the window is shown again (sync_overlay shows it right after)
    if was_shaped && !split {
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(hwnd, windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE) };
    }
    let corner: i32 = if split { DWMWCP_DONOTROUND as i32 } else { DWMWCP_ROUND as i32 };
    unsafe {
        DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE as u32, &corner as *const _ as *const _, 4);
        // With a region Windows paints its classic frame (window icon, title) over the bar: leave it none to paint
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowLongW, SetWindowLongW, SetWindowPos, GWL_STYLE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WS_CAPTION, WS_SYSMENU};
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let wanted = if split { style & !(WS_CAPTION | WS_SYSMENU) } else { style | WS_CAPTION };
        if style != wanted {
            SetWindowLongW(hwnd, GWL_STYLE, wanted as i32);
            SetWindowPos(hwnd, std::ptr::null_mut(), 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
        let rgn = if split && !main_window.is_maximized() {
            let d = (16.0 * main_window.scale_factor()).round() as i32;
            let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, d, d);
            // the half facing the page is a plain rectangle
            let inner = match (app.layout, app.bar_flip) {
                (LayoutMode::Sidebar, false) => CreateRectRgn(w / 2, 0, w, h),
                (LayoutMode::Sidebar, true) => CreateRectRgn(0, 0, w / 2, h),
                (LayoutMode::Topbar, false) => CreateRectRgn(0, h / 2, w, h),
                (LayoutMode::Topbar, true) => CreateRectRgn(0, 0, w, h / 2),
            };
            CombineRgn(rgn, rgn, inner, RGN_OR);
            DeleteObject(inner);
            rgn
        } else {
            std::ptr::null_mut()
        };
        SetWindowRgn(hwnd, rgn, 1);
    }
}

fn pointer_over(w: &Window) -> bool {
    let (Ok(c), Ok(p)) = (w.cursor_position(), w.outer_position()) else { return false };
    let s = w.outer_size();
    let (x, y) = (c.x - p.x as f64, c.y - p.y as f64);
    x >= 0.0 && y >= 0.0 && x < s.width as f64 && y < s.height as f64
}

/// Resizes the window keeping the edge the bar sits on where it was.
fn resize_keep_bar(main_window: &Window, app: &AppState, size: tao::dpi::PhysicalSize<u32>) {
    if app.bar_flip {
        if let Ok(p) = main_window.outer_position() {
            let old = main_window.inner_size();
            let dx = if app.layout == LayoutMode::Sidebar { old.width as i32 - size.width as i32 } else { 0 };
            let dy = if app.layout == LayoutMode::Topbar { old.height as i32 - size.height as i32 } else { 0 };
            let (mut x, mut y) = (p.x + dx, p.y + dy);
            // a compact bar dragged near the top or left edge must not expand off screen
            if let Some(m) = main_window.current_monitor() {
                x = x.max(m.position().x);
                y = y.max(m.position().y);
            }
            main_window.set_outer_position(tao::dpi::PhysicalPosition::new(x, y));
        }
    }
    main_window.set_inner_size(size);
}

fn sync_overlay(
    main_window: &Window,
    ui_window: &Window,
    app: &mut AppState,
    proxy: &EventLoopProxy<UserEvent>,
    animate: bool,
) {
    if main_window.is_minimized() {
        app.anim.snap(0.0);
        #[cfg(target_os = "windows")]
        show_overlay_win32(ui_window, 0, 0, 1, 1, false, false);
        #[cfg(not(target_os = "windows"))]
        ui_window.set_visible(false);
        return;
    }

    let Some((x, y, uw, uh, is_modal)) = overlay_geometry(main_window, app) else {
        return;
    };

    let want_visible = (app.pinned || app.overlay != OverlayState::Hidden) && UI_READY.load(std::sync::atomic::Ordering::Relaxed);
    #[cfg(target_os = "windows")]
    place_settings_win(main_window, app);

    #[cfg(target_os = "windows")]
    {
        let needs_focus = is_modal || app.overlay == OverlayState::BarInput;
        set_overlay_noactivate(ui_window, !needs_focus);
        let split = app.pinned && !app.compact && !is_modal;
        shape_bar_corners(main_window, ui_window, app, uw as i32, uh as i32, split);
        apply_overlay_backdrop(
            ui_window,
            // the blur ignores the window region, and pinned there is nothing to blur behind the bar
            if split { MaterialMode::Matte } else { app.material },
            app.is_dark(),
            app.dark_shade,
            is_modal,
        );

        if needs_focus {
            app.anim.snap(1.0);
            set_overlay_alpha(ui_window, 255);
            show_overlay_win32(ui_window, x, y, uw as i32, uh as i32, true, true);
        } else if animate {
            if want_visible {
                let a = (app.anim.current * 255.0).round() as u8;
                set_overlay_alpha(ui_window, a);
                show_overlay_win32(ui_window, x, y, uw as i32, uh as i32, true, false);
                app.anim.animate_to(1.0, proxy);
            } else {
                app.anim.animate_to(0.0, proxy);
            }
        } else if want_visible {
            app.anim.snap(1.0);
            set_overlay_alpha(ui_window, 255);
            show_overlay_win32(ui_window, x, y, uw as i32, uh as i32, true, false);
        } else {
            app.anim.snap(0.0);
            set_overlay_alpha(ui_window, 0);
            show_overlay_win32(ui_window, x, y, uw as i32, uh as i32, false, false);
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        use tao::dpi::{PhysicalPosition, PhysicalSize};
        let _ = (proxy, animate);
        let (mut x, mut y, mut uw, mut uh) = (x, y, uw, uh);
        // macOS: keep the native traffic lights (top-left of the main window) uncovered
        #[cfg(target_os = "macos")]
        if !is_modal {
            let s = main_window.scale_factor();
            if let Ok(p) = main_window.inner_position() {
                let (dx, dy) = ((x - p.x) as f64 / s, (y - p.y) as f64 / s);
                if dy < 30.0 && dx < 80.0 {
                    if matches!(app.layout, LayoutMode::Topbar) {
                        let cut = ((80.0 - dx) * s) as i32;
                        x += cut;
                        uw = uw.saturating_sub(cut as u32);
                    } else {
                        let cut = ((30.0 - dy) * s) as i32;
                        y += cut;
                        uh = uh.saturating_sub(cut as u32);
                    }
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = is_modal;
        // Repeated native window calls are what make the bar feel sluggish on macOS: only touch what changed
        static LAST: std::sync::Mutex<Option<(i32, i32, u32, u32, bool)>> = std::sync::Mutex::new(None);
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let prev = *last;
        if prev.map(|p| (p.0, p.1)) != Some((x, y)) {
            ui_window.set_outer_position(PhysicalPosition::new(x, y));
        }
        if prev.map(|p| (p.2, p.3)) != Some((uw, uh)) {
            ui_window.set_inner_size(PhysicalSize::new(uw, uh));
        }
        if prev.map(|p| p.4) != Some(want_visible) {
            ui_window.set_visible(want_visible);
        }
        *last = Some((x, y, uw, uh, want_visible));
    }
}

fn sync_theme_everywhere(
    main_window: &Window,
    ui_window: &Window,
    app: &mut AppState,
    proxy: &EventLoopProxy<UserEvent>,
) {
    #[cfg(target_os = "windows")]
    {
        // brush too: it was only set at startup, so light->dark left the sidebar area painted light
        apply_window_theme(main_window, app.is_dark(), app.dark_shade);
        apply_main_backdrop(main_window, app.material, app.web_transparency);
        apply_window_theme(ui_window, app.is_dark(), app.dark_shade);
    }
    sync_overlay(main_window, ui_window, app, proxy, false);
    sync_tab_prefs(app);
}

fn sync_active_bounds_fast(main_window: &Window, app: &AppState) {
    let rect = full_content_rect(main_window, app);
    if let Some(tab) = app.active_tab() {
        if let Some(wv) = &tab.webview {
            let _ = wv.set_bounds(rect);
        }
    }
    if let Some(p) = app.split_partner() {
        let prect = partner_rect(main_window, app);
        if let Some(wv) = app.tabs.iter().find(|t| t.id == p).and_then(|t| t.webview.as_ref()) {
            let _ = wv.set_bounds(prect);
        }
    }
    #[cfg(target_os = "windows")]
    unsafe {
        let _ = windows_sys::Win32::Graphics::Dwm::DwmFlush();
    }
}

fn sync_content_bounds(main_window: &Window, app: &AppState) {
    let rect = full_content_rect(main_window, app);
    let partner = app.split_partner();
    let prect = partner_rect(main_window, app);
    for tab in &app.tabs {
        if let Some(wv) = &tab.webview {
            let is_partner = Some(tab.id) == partner;
            let shown = !app.compact && (tab.id == app.active_id || is_partner);
            let _ = wv.set_bounds(if is_partner { prect } else { rect });
            let _ = wv.set_visible(shown);
            #[cfg(target_os = "windows")]
            set_tab_memory_low(wv, !shown && !tab.audible); // a LOW target can freeze the page: never for one that is playing
        }
    }
}

/// Hidden tabs ask WebView2 to trim caches; the visible tab gets its normal budget back.
#[cfg(target_os = "windows")]
fn set_tab_memory_low(wv: &WebView, low: bool) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2_19, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW,
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
    };
    use windows::core::Interface;
    use wry::WebViewExtWindows;
    if let Ok(w19) = wv.webview().cast::<ICoreWebView2_19>() {
        let level = if low {
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
        } else {
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
        };
        unsafe {
            let _ = w19.SetMemoryUsageTargetLevel(level);
        }
    }
}

/// Freezes a hidden tab (JS/timers paused, memory trimmed) unless it is playing audio.
/// WebView2 resumes it by itself when it becomes visible again.
#[cfg(target_os = "windows")]
fn try_suspend_tab(wv: &WebView) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{ICoreWebView2_3, ICoreWebView2_8};
    use webview2_com::TrySuspendCompletedHandler;
    use windows::core::Interface;
    use wry::WebViewExtWindows;
    let core = wv.webview();
    if let Ok(w8) = core.cast::<ICoreWebView2_8>() {
        let mut playing = windows::core::BOOL(0);
        if unsafe { w8.IsDocumentPlayingAudio(&mut playing) }.is_ok() && playing.as_bool() {
            return;
        }
    }
    if let Ok(w3) = core.cast::<ICoreWebView2_3>() {
        let handler = TrySuspendCompletedHandler::create(Box::new(|_, _| Ok(())));
        unsafe {
            let _ = w3.TrySuspend(&handler);
        }
    }
}

fn push_downloads_fast(ui_webview: &WebView, downloads: &[DownloadItem]) {
    if let Ok(json) = serde_json::to_string(downloads) {
        eval_ui(ui_webview, &format!(
            "window.__qrkSyncDownloads && window.__qrkSyncDownloads({json});"
        ));
    }
}

const BAR_MENU_HTML: &str = r#"<!doctype html><html><head><meta charset="utf-8"><style>
html, body { margin: 0; height: 100%; background: transparent; overflow: hidden; color: var(--text);
  font: 12px "Segoe UI Variable", "Segoe UI", sans-serif; -webkit-font-smoothing: antialiased; user-select: none; }
#m { box-sizing: border-box; height: 100%; overflow-y: auto; padding: 4px; display: flex; flex-direction: column; gap: 1px; background: linear-gradient(color-mix(in srgb, var(--ws, transparent) 18%, transparent) 0 100%), var(--menu-bg, var(--surface)); transition: background .45s ease; }
.ctx-item { border: none; background: transparent; color: inherit; font: inherit; text-align: left; padding: 6px 9px; border-radius: 5px;
  cursor: pointer; display: flex; align-items: center; gap: 8px; min-height: 28px; flex-shrink: 0; }
.ctx-item:hover { background: var(--surface-hover); }
.ctx-item span { flex: 1; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.ctx-item small { color: var(--text-muted); font-size: 10.5px; }
.ctx-sep { height: 1px; background: var(--hairline); margin: 3px 4px; flex-shrink: 0; }
svg { width: 13px; height: 13px; flex-shrink: 0; fill: none; stroke: currentColor; stroke-width: 1.8; opacity: 0.7; }
.bm-empty { padding: 10px; color: var(--text-muted); }
#ws-name { margin: 4px 5px 2px; padding: 5px 7px; border-radius: 6px; border: 1px solid var(--hairline-strong); background: transparent; color: var(--text); font: inherit; outline: none; user-select: text; flex-shrink: 0; }
#ws-name:focus { border-color: var(--text-muted); }
.ws-colors { display: flex; gap: 5px; padding: 6px 9px 4px; align-items: center; flex-shrink: 0; }
.ws-colors button { width: 16px; height: 16px; border-radius: 50%; border: 2px solid transparent; background: var(--c); cursor: pointer; padding: 0; }
.ws-colors button.sel { border-color: var(--text); }
.ws-colors input { width: 18px; height: 18px; padding: 0; border: none; background: none; cursor: pointer; }
#m::-webkit-scrollbar { width: 9px; }
#m::-webkit-scrollbar-track { background: transparent; }
#m::-webkit-scrollbar-thumb { background: transparent; border-radius: 99px; border: 2px solid transparent; background-clip: padding-box; }
#m.scrolling::-webkit-scrollbar-thumb { background-color: rgba(145, 145, 145, 0.45); }
</style></head><body><div id="m"></div><script>
const m = document.getElementById('m');
const post = (o) => window.ipc.postMessage(JSON.stringify(o));
window.__menu = (html, vars) => {
  for (const k in vars) document.documentElement.style.setProperty(k, vars[k]);
  const a = document.activeElement, sel = a && a.id === 'ws-name' ? [a.selectionStart, a.selectionEnd] : null;
  m.innerHTML = html;
  m.scrollTop = 0;
  const n = sel && document.getElementById('ws-name');
  if (n) { n.focus(); n.setSelectionRange(...sel); }
};
m.addEventListener('input', (e) => { if (e.target.id === 'ws-name') post({ name: e.target.value }); });
m.addEventListener('change', (e) => { if (e.target.type === 'color') post({ color: e.target.value }); });
window.addEventListener('keydown', (e) => { if (e.key === 'Enter' || e.key === 'Escape') post({ done: true }); });
m.addEventListener('click', (e) => { const b = e.target.closest('[data-i]'); if (b) post({ i: +b.dataset.i }); });
let t = 0;
m.addEventListener('scroll', () => { m.classList.add('scrolling'); clearTimeout(t); t = setTimeout(() => m.classList.remove('scrolling'), 750); }, { passive: true });
</script></body></html>"#;

/// Top-bar bookmarks dropdown: its own small window so it gets the real acrylic backdrop, corners and shadow.
/// Created on first use and then only shown/hidden.
#[derive(Default)]
struct BarMenuWindow {
    inner: Option<(WebView, Window)>,
    visible: bool,
    /// Shared with the watcher thread that closes the menu on outside clicks / when the pointer leaves
    open: Arc<std::sync::atomic::AtomicBool>,
}

impl BarMenuWindow {
    #[allow(clippy::too_many_arguments)]
    fn show(
        &mut self,
        elwt: &tao::event_loop::EventLoopWindowTarget<UserEvent>,
        ui_window: &Window,
        web_context: &mut WebContext,
        app: &AppState,
        proxy: &EventLoopProxy<UserEvent>,
        r: [f64; 4],
        html: &str,
        vars: &HashMap<String, String>,
        focus: bool,
    ) {
        if self.inner.is_none() {
            let mut wb = WindowBuilder::new()
                .with_title("Qrk Favoritos")
                .with_decorations(false)
                .with_transparent(true)
                .with_resizable(false)
                .with_visible(false);
            #[cfg(target_os = "windows")]
            {
                // No undecorated shadow: tao's invisible resize border would shrink the client area
                wb = wb.with_undecorated_shadow(false).with_skip_taskbar(true);
            }
            let Ok(win) = wb.build(elwt) else { return };
            #[cfg(target_os = "windows")]
            {
                use tao::platform::windows::WindowExtWindows;
                use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND};
                use windows_sys::Win32::UI::WindowsAndMessaging::{
                    GetWindowLongPtrW, SetLayeredWindowAttributes, SetWindowLongPtrW, GWL_EXSTYLE, GWLP_HWNDPARENT, LWA_ALPHA,
                    WS_EX_LAYERED, WS_EX_NOACTIVATE,
                };
                let hwnd = win.hwnd() as windows_sys::Win32::Foundation::HWND;
                unsafe {
                    // Owned by the bar so it always stays above it
                    SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, ui_window.hwnd() as isize);
                    let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                    SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | (WS_EX_NOACTIVATE as isize) | (WS_EX_LAYERED as isize));
                    SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
                    let corner: i32 = DWMWCP_ROUND as i32;
                    DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE as u32, &corner as *const _ as *const _, 4);
                }
            }
            let p = proxy.clone();
            let mut b = WebViewBuilder::new_with_web_context(web_context)
                .with_transparent(true)
                .with_background_color((0, 0, 0, 0))
                .with_html(BAR_MENU_HTML)
                .with_ipc_handler(move |req| {
                    if let Ok(v @ serde_json::Value::Object(_)) = serde_json::from_str::<serde_json::Value>(req.body()) {
                        let _ = p.send_event(UserEvent::BarMenuMsg(v));
                    }
                });
            #[cfg(target_os = "windows")]
            {
                // Must match the other webviews since they share the WebContext
                b = b.with_browser_extensions_enabled(true).with_additional_browser_args(browser_args());
            }
            let Ok(wv) = b.build(&win) else { return };
            self.inner = Some((wv, win));
        }
        let Some((wv, win)) = &self.inner else { return };
        #[cfg(target_os = "windows")]
        {
            apply_window_theme(win, app.is_dark(), app.dark_shade);
            apply_popup_backdrop(win, app.material, app.is_dark(), app.dark_shade);
        }
        #[cfg(target_os = "windows")]
        {
            use tao::platform::windows::WindowExtWindows;
            use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, SetWindowLongPtrW, GWL_EXSTYLE, WS_EX_NOACTIVATE};
            let hwnd = win.hwnd() as windows_sys::Win32::Foundation::HWND;
            unsafe {
                let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                let off = ex & !(WS_EX_NOACTIVATE as isize);
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, if focus { off } else { off | WS_EX_NOACTIVATE as isize });
            }
        }
        #[cfg(not(target_os = "windows"))]
        let _ = focus;
        let html_json = serde_json::to_string(html).unwrap_or_default();
        let vars_json = serde_json::to_string(vars).unwrap_or_default();
        let _ = wv.evaluate_script(&format!("window.__menu({html_json}, {vars_json});"));
        let Ok(pos) = ui_window.inner_position() else { return };
        let s = ui_window.scale_factor();
        let px = |v: f64| (v * s).round() as i32;
        #[cfg(target_os = "windows")]
        {
            use tao::platform::windows::WindowExtWindows;
            let generation = BAR_MENU_ANIM.fetch_add(1, Ordering::Relaxed) + 1;
            let hwnd = win.hwnd() as isize;
            let (x, y) = (pos.x + px(r[0]), pos.y + px(r[1]));
            let lift = if self.visible { 0 } else { px(10.0) };
            set_window_alpha(hwnd, if self.visible { 255 } else { 0 });
            show_overlay_win32(win, x, y - lift, px(r[2]), px(r[3]), true, false);
            if !self.visible {
                slide_in_bar_menu(hwnd, generation, x, y, lift);
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            win.set_outer_position(tao::dpi::PhysicalPosition::new(pos.x + px(r[0]), pos.y + px(r[1])));
            win.set_inner_size(tao::dpi::PhysicalSize::new(px(r[2]) as u32, px(r[3]) as u32));
            win.set_visible(true);
        }
        if !self.visible {
            self.open.store(true, Ordering::Relaxed);
            #[cfg(target_os = "windows")]
            {
                use tao::platform::windows::WindowExtWindows;
                spawn_bar_menu_watch(self.open.clone(), win.hwnd() as isize, ui_window.hwnd() as isize, proxy.clone());
            }
        }
        self.visible = true;
    }

    /// Whether the menu took the keyboard (only menus with a text field can)
    fn has_focus(&self) -> bool {
        #[cfg(target_os = "windows")]
        if let (true, Some((_, win))) = (self.visible, &self.inner) {
            use tao::platform::windows::WindowExtWindows;
            use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
            return unsafe { GetForegroundWindow() } as isize == win.hwnd() as isize;
        }
        false
    }

    /// Returns whether it was visible.
    fn hide(&mut self) -> bool {
        let was = std::mem::take(&mut self.visible);
        self.open.store(false, Ordering::Relaxed);
        #[cfg(target_os = "windows")]
        BAR_MENU_ANIM.fetch_add(1, Ordering::Relaxed);
        if let (true, Some((_, win))) = (was, &self.inner) {
            // Shown with SetWindowPos, so tao's own visibility flag is stale: hide it the same way
            #[cfg(target_os = "windows")]
            show_overlay_win32(win, 0, 0, 1, 1, false, false);
            #[cfg(not(target_os = "windows"))]
            win.set_visible(false);
        }
        was
    }
}

#[cfg(target_os = "windows")]
static BAR_MENU_ANIM: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(target_os = "windows")]
fn set_window_alpha(hwnd: isize, alpha: u8) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetLayeredWindowAttributes, LWA_ALPHA};
    unsafe { SetLayeredWindowAttributes(hwnd as _, 0, alpha, LWA_ALPHA) };
}

/// Fade and short drop of the whole window (content, material and shadow together).
/// Stops as soon as the menu is shown again or hidden.
#[cfg(target_os = "windows")]
fn slide_in_bar_menu(hwnd: isize, generation: u64, x: i32, y: i32, lift: i32) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowPos, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER};
    std::thread::spawn(move || {
        let t0 = std::time::Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(8));
            if BAR_MENU_ANIM.load(Ordering::Relaxed) != generation {
                return;
            }
            let t = (t0.elapsed().as_secs_f64() / 0.2).min(1.0);
            let k = 1.0 - (1.0 - t).powi(3);
            set_window_alpha(hwnd, (255.0 * k).round() as u8);
            let dy = (lift as f64 * (1.0 - k)).round() as i32;
            unsafe { SetWindowPos(hwnd as _, std::ptr::null_mut(), x, y - dy, 0, 0, SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER) };
            if t >= 1.0 {
                return;
            }
        }
    });
}

/// Closes the dropdown when the user clicks outside it and the bar, or keeps the pointer away from both for a moment.
/// The page and other apps never tell the UI about those clicks, so this polls the cursor instead.
#[cfg(target_os = "windows")]
fn spawn_bar_menu_watch(open: Arc<std::sync::atomic::AtomicBool>, menu: isize, bar: isize, proxy: EventLoopProxy<UserEvent>) {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetForegroundWindow, GetParent, GetWindowRect, WindowFromPoint};
    std::thread::spawn(move || {
        let inside = |h: isize, p: &POINT| unsafe {
            let mut r: RECT = std::mem::zeroed();
            GetWindowRect(h as _, &mut r) != 0 && p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom
        };
        // the menu's own popups (the colour picker) stick out of its rectangle
        let popup_of_menu = |p: &POINT| unsafe {
            let mut h = WindowFromPoint(*p);
            while !h.is_null() && h as isize != menu {
                h = GetParent(h);
            }
            !h.is_null()
        };
        let mut away_ms = 0;
        while open.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(40));
            let mut p = POINT { x: 0, y: 0 };
            if unsafe { GetCursorPos(&mut p) } == 0 {
                continue;
            }
            let over = inside(menu, &p) || inside(bar, &p) || popup_of_menu(&p);
            let typing = unsafe { GetForegroundWindow() } as isize == menu;
            let pressed = [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON].iter().any(|&k| unsafe { GetAsyncKeyState(k as i32) } as u16 & 0x8000 != 0);
            away_ms = if over || typing { 0 } else { away_ms + 40 };
            if (pressed && !over) || away_ms >= 600 {
                if open.swap(false, Ordering::Relaxed) {
                    let _ = proxy.send_event(UserEvent::BarMenuMsg(serde_json::json!({ "close": true })));
                }
                break;
            }
        }
    });
}

struct ExtPopup {
    ext_id: String,
    // Drop WebView before Window so WebView2 controller tears down cleanly before HWND destruction
    _webview: WebView,
    window: Window,
}

fn close_ext_popup(ext_popup: &mut Option<ExtPopup>) {
    #[cfg(target_os = "windows")]
    EXT_POPUP_HWND_GLOBAL.store(0, Ordering::Relaxed);
    *ext_popup = None;
}

fn open_ext_popup(
    elwt: &tao::event_loop::EventLoopWindowTarget<UserEvent>,
    main_window: &Window,
    web_context: &mut WebContext,
    app: &AppState,
    ext: &extensions::ExtensionInfo,
    rt_id: &str,
    proxy: &EventLoopProxy<UserEvent>,
) -> Option<ExtPopup> {
    let popup_url = format!("chrome-extension://{}/{}", rt_id, ext.popup_path);
    let scale = main_window.scale_factor();
    let pos = main_window.inner_position().ok()?;
    let size = main_window.inner_size();
    let pop_w_log = 380.0_f64;
    let pop_h_log = 520.0_f64;
    let pop_w_phys = (pop_w_log * scale).round() as i32;

    let (px, py) = match app.layout {
        LayoutMode::Sidebar => (
            if app.bar_flip {
                pos.x + size.width as i32 - ((sidebar_w() + 8.0) * scale).round() as i32 - pop_w_phys
            } else {
                pos.x + ((sidebar_w() + 8.0) * scale).round() as i32
            },
            pos.y + (44.0 * scale).round() as i32,
        ),
        LayoutMode::Topbar => (
            pos.x + (size.width as i32 - pop_w_phys - (12.0 * scale).round() as i32).max(8),
            if app.bar_flip {
                pos.y + size.height as i32 - ((TOPBAR_HEIGHT + 6.0 + pop_h_log) * scale).round() as i32
            } else {
                pos.y + ((TOPBAR_HEIGHT + 6.0) * scale).round() as i32
            },
        ),
    };

    let mut wb = WindowBuilder::new()
        .with_title(&ext.name)
        .with_decorations(false)
        .with_resizable(true)
        .with_visible(false)
        .with_inner_size(LogicalSize::new(pop_w_log, pop_h_log));

    #[cfg(target_os = "windows")]
    {
        wb = wb.with_skip_taskbar(true);
    }

    let win = wb.build(elwt).ok()?;
    win.set_outer_position(tao::dpi::PhysicalPosition::new(px, py));

    #[cfg(target_os = "windows")]
    {
        use tao::platform::windows::WindowExtWindows;
        use windows_sys::Win32::Graphics::Dwm::{
            DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowLongPtrW, GWLP_HWNDPARENT};
        let main_hwnd = main_window.hwnd() as isize;
        let pop_hwnd = win.hwnd() as windows_sys::Win32::Foundation::HWND;
        EXT_POPUP_HWND_GLOBAL.store(pop_hwnd as isize, Ordering::Relaxed);
        unsafe {
            SetWindowLongPtrW(pop_hwnd, GWLP_HWNDPARENT, main_hwnd);
            let corner: i32 = DWMWCP_ROUND as i32;
            let _ = DwmSetWindowAttribute(
                pop_hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                &corner as *const _ as *const _,
                std::mem::size_of::<i32>() as u32,
            );
        }
        apply_window_theme(&win, app.is_dark(), app.dark_shade);
    }

    let active_url = app
        .active_tab()
        .map(|t| t.url.as_str())
        .unwrap_or("qrk://start");
    let active_title = app.active_tab().map(|t| t.title.as_str()).unwrap_or("Qrk");
    let url_json = serde_json::to_string(active_url).unwrap_or_else(|_| "\"\"".into());
    let title_json = serde_json::to_string(active_title).unwrap_or_else(|_| "\"\"".into());

    // Bridge active tab metadata for chrome.tabs.query({ active: true, currentWindow: true }) in WebView2
    let bridge_script = format!(
        r#"(() => {{
  const TARGET = {{ id: 1, windowId: 1, index: 0, active: true, highlighted: true, selected: true, status: 'complete', url: {url_json}, title: {title_json} }};
  const patch = (api) => {{
    if (!api || !api.tabs || typeof api.tabs.query !== 'function' || api.tabs.__qrkPatched) return;
    const orig = api.tabs.query.bind(api.tabs);
    api.tabs.__qrkPatched = true;
    api.tabs.query = function(q, cb) {{
      const fix = (list) => {{
        const arr = Array.isArray(list) ? list : [];
        if (q && q.active) {{
          const real = arr.filter(t => t && t.url && /^https?:/i.test(t.url));
          if (real.length > 0) return real;
          if (TARGET.url && /^https?:/i.test(TARGET.url)) return [TARGET];
        }}
        return arr;
      }};
      if (typeof cb === 'function') return orig(q, (res) => cb(fix(res)));
      const p = orig(q);
      return p && typeof p.then === 'function' ? p.then(fix) : Promise.resolve(fix(p));
    }};
  }};
  patch(window.chrome);
  patch(window.browser);
  const closeMe = () => {{ try {{ window.ipc.postMessage('close'); }} catch (_) {{}} }};
  window.close = closeMe;
  window.addEventListener('keydown', (e) => {{ if (e.key === 'Escape') closeMe(); }}, true);
}})();"#
    );

    let bg = if app.is_dark() {
        (20, 20, 20, 255)
    } else {
        (246, 245, 242, 255)
    };
    let p_ipc = proxy.clone();
    let p_nw = proxy.clone();
    let mut builder = WebViewBuilder::new_with_web_context(web_context)
        .with_background_color(bg)
        .with_devtools(true)
        .with_initialization_script(&bridge_script)
        .with_url(&popup_url)
        .with_ipc_handler(move |req| {
            if req.body() == "close" {
                let _ = p_ipc.send_event(UserEvent::CloseExtPopup);
            }
        })
        .with_new_window_req_handler(move |next_url, _features| {
            if next_url.starts_with("http://")
                || next_url.starts_with("https://")
                || next_url.starts_with("chrome-extension://")
            {
                let _ = p_nw.send_event(UserEvent::OpenLinkTab {
                    url: next_url,
                    private: false,
                    opener: None,
                });
                let _ = p_nw.send_event(UserEvent::CloseExtPopup);
            }
            NewWindowResponse::Deny
        });

    #[cfg(target_os = "windows")]
    {
        builder = builder.with_browser_extensions_enabled(true)
            .with_additional_browser_args(browser_args());
    }

    let wv = builder.build(&win).ok()?;
    win.set_visible(true);
    win.set_focus();
    let _ = wv.focus();
    Some(ExtPopup {
        ext_id: ext.id.clone(),
        _webview: wv,
        window: win,
    })
}

/// "Save password?" card. Its own window, so no web page can draw over its answers or press them.
struct PwCard {
    token: String,
    origin: String,
    username: String,
    password: String,
    // WebView drops before Window, as in ExtPopup
    _webview: WebView,
    window: Window,
}

const PW_CARD_HTML: &str = r#"<!doctype html><meta charset="utf-8"><style>
body{margin:0;padding:12px;background:#1c1c1e;color:rgba(255,255,255,.92);font:13px/1.35 system-ui,sans-serif;user-select:none;overflow:hidden}
.t{margin-bottom:4px;word-break:break-all}.s{margin-bottom:10px;opacity:.55;word-break:break-all}.b{display:flex;flex-wrap:wrap;gap:6px}
button{all:unset;cursor:pointer;padding:5px 10px;border-radius:7px;background:rgba(255,255,255,.08)}
button:hover{background:rgba(255,255,255,.16)}button:focus-visible{outline:2px solid #fff}button.p{background:rgba(255,255,255,.9);color:rgba(0,0,0,.9)}
</style><div class="t" id="t"></div><div class="s" id="s"></div><div class="b"><button class="p" id="save">Guardar</button><button id="never">Nunca en este sitio</button><button id="dismiss">Ahora no</button></div>
<script>const [update, user, origin] = window.__CARD;
t.textContent = (update ? '¿Actualizar la contraseña' : '¿Guardar la contraseña') + (user ? ' de ' + user : '') + ' en Qrk?';
s.textContent = origin;
if (update) save.textContent = 'Actualizar';
for (const b of document.querySelectorAll('button')) b.onclick = () => window.ipc.postMessage(b.id);</script>"#;

#[allow(clippy::too_many_arguments)]
fn open_pw_card(
    elwt: &tao::event_loop::EventLoopWindowTarget<UserEvent>,
    main_window: &Window,
    web_context: &mut WebContext,
    proxy: &EventLoopProxy<UserEvent>,
    update: bool,
    token: String,
    origin: String,
    username: String,
    password: String,
) -> Option<PwCard> {
    let scale = main_window.scale_factor();
    let pos = main_window.inner_position().ok()?;
    let size = main_window.inner_size();
    let (w, h) = (340.0_f64, 124.0_f64);

    let mut wb = WindowBuilder::new()
        .with_title("Qrk")
        .with_decorations(false)
        .with_resizable(false)
        .with_visible(false)
        .with_focused(false)
        .with_inner_size(LogicalSize::new(w, h));
    #[cfg(target_os = "windows")]
    {
        wb = wb.with_skip_taskbar(true);
    }
    let win = wb.build(elwt).ok()?;
    win.set_outer_position(tao::dpi::PhysicalPosition::new(
        pos.x + size.width as i32 - ((w + 12.0) * scale).round() as i32,
        pos.y + (56.0 * scale).round() as i32,
    ));
    #[cfg(target_os = "windows")]
    {
        use tao::platform::windows::WindowExtWindows;
        use windows_sys::Win32::Graphics::Dwm::{
            DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowLongPtrW, GWLP_HWNDPARENT};
        let hwnd = win.hwnd() as windows_sys::Win32::Foundation::HWND;
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, main_window.hwnd() as isize);
            let corner: i32 = DWMWCP_ROUND as i32;
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE as u32, &corner as *const _ as *const _, 4);
        }
    }

    let data = serde_json::to_string(&(update, &username, &origin)).ok()?;
    let p = proxy.clone();
    let t = token.clone();
    let mut builder = WebViewBuilder::new_with_web_context(web_context)
        .with_background_color((28, 28, 30, 255))
        .with_focused(false)
        .with_initialization_script(&format!("window.__CARD = {data};"))
        .with_html(PW_CARD_HTML)
        .with_ipc_handler(move |req| {
            let _ = p.send_event(UserEvent::PwCard { token: t.clone(), action: req.body().clone() });
        });
    #[cfg(target_os = "windows")]
    {
        builder = builder.with_browser_extensions_enabled(true).with_additional_browser_args(browser_args());
    }
    let wv = builder.build(&win).ok()?;
    win.set_visible(true);

    let p = proxy.clone();
    let t = token.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(45));
        let _ = p.send_event(UserEvent::PwCard { token: t, action: "dismiss".into() });
    });
    Some(PwCard { token, origin, username, password, _webview: wv, window: win })
}

fn extract_download_auth(app: &AppState, tab_id: Option<u64>, url: &str) -> downloader::DownloadAuth {
    let tab = tab_id
        .and_then(|id| app.tabs.iter().find(|t| t.id == id))
        .or_else(|| app.active_tab());
    let Some(tab) = tab else {
        return downloader::DownloadAuth::default();
    };
    let cookies = tab
        .webview
        .as_ref()
        .and_then(|wv| wv.cookies_for_url(url).ok())
        .map(|list| {
            list.iter()
                .map(|c| format!("{}={}", c.name(), c.value()))
                .collect::<Vec<_>>()
                .join("; ")
        })
        .filter(|s| !s.is_empty());
    let referer = (tab.url.starts_with("http://") || tab.url.starts_with("https://"))
        .then(|| tab.url.clone());
    downloader::DownloadAuth { cookies, referer }
}

thread_local! {
    static LAST_UI_JSON: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// Snapshots the active tab while it is still on screen, for the hover preview.
fn snap_active(app: &AppState, proxy: &EventLoopProxy<UserEvent>) {
    #[cfg(target_os = "windows")]
    if let Some(t) = app.active_tab().filter(|t| t.url.starts_with("http")) {
        if let Some(wv) = &t.webview {
            let (p, id) = (proxy.clone(), t.id);
            platform::cdp_result(wv, "Page.captureScreenshot", &serde_json::json!({ "format": "webp", "quality": 40 }), move |v| {
                if let Some(d) = v.and_then(|v| v["data"].as_str().map(String::from)) {
                    let _ = p.send_event(UserEvent::TabThumb { id, data: format!("data:image/webp;base64,{d}") });
                }
            });
        }
    }
}

/// The edge a pointer left the window through, when it was near that edge one step earlier and is now within `reach` outside it.
/// `rect` is (left, top, right, bottom).
fn overshoot_edge(prev: (i32, i32), now: (i32, i32), rect: (i32, i32, i32, i32), reach: i32) -> Option<&'static str> {
    let (l, t, r, b) = rect;
    let (in_x, in_y) = (prev.0 >= l && prev.0 < r, prev.1 >= t && prev.1 < b);
    if in_x && now.1 < t && prev.1 - t <= reach && t - now.1 <= reach {
        Some("top")
    } else if in_x && now.1 >= b && b - prev.1 <= reach && now.1 - b <= reach {
        Some("bottom")
    } else if in_y && now.0 < l && prev.0 - l <= reach && l - now.0 <= reach {
        Some("left")
    } else if in_y && now.0 >= r && r - prev.0 <= reach && now.0 - r <= reach {
        Some("right")
    } else {
        None
    }
}

/// Windows: same as the macOS watcher below. A page's script can go silent (dead or hung page process), and the bar must still come.
#[cfg(target_os = "windows")]
fn spawn_edge_watch(main: isize, scale: f64, proxy: EventLoopProxy<UserEvent>) {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetForegroundWindow, GetWindowRect};
    std::thread::spawn(move || {
        let mut prev: Option<(i32, i32)> = None;
        let mut tick = 0u32;
        loop {
            std::thread::sleep(Duration::from_millis(40));
            tick = tick.wrapping_add(1);
            let (mut p, mut r) = (POINT { x: 0, y: 0 }, RECT { left: 0, top: 0, right: 0, bottom: 0 });
            let ok = unsafe { GetForegroundWindow() as isize == main && GetCursorPos(&mut p) != 0 && GetWindowRect(main as _, &mut r) != 0 };
            if !ok {
                prev = None;
                continue;
            }
            let inside = p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom;
            if !inside {
                // Went past an edge right after being near it: the user overshot the bar, tell the loop
                if let Some((px, py)) = prev.take() {
                    let edge = overshoot_edge((px, py), (p.x, p.y), (r.left, r.top, r.right, r.bottom), (200.0 * scale) as i32);
                    if let Some(e) = edge {
                        if proxy.send_event(UserEvent::Ipc(IpcCmd::EdgeOvershoot { edge: e.into() })).is_err() {
                            return;
                        }
                    }
                }
                continue;
            }
            prev = Some((p.x, p.y));
            if tick % 3 != 0 {
                continue;
            }
            // The event handler ignores the edge that does not match the layout, and a pinned bar
            let band = (18.0 * scale) as i32;
            let thin = (3.0 * scale) as i32;
            for (near, edge) in [(p.x - r.left <= band, "left"), (p.y - r.top <= band, "top"), (r.right - p.x <= thin, "right"), (r.bottom - p.y <= thin * 2, "bottom")] {
                if near && proxy.send_event(UserEvent::Ipc(IpcCmd::EdgeHit { edge: edge.into() })).is_err() {
                    return;
                }
            }
        }
    });
}

/// macOS: reveals the hidden bar when the pointer touches the window edge, without relying on the page's own scripts
/// (some pages never deliver the pointer events the bridge script listens for).
#[cfg(target_os = "macos")]
fn spawn_edge_watch(proxy: EventLoopProxy<UserEvent>) {
    use std::ffi::c_void;
    #[repr(C)]
    struct CGPoint {
        x: f64,
        y: f64,
    }
    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn CGEventCreate(source: *const c_void) -> *mut c_void;
        fn CGEventGetLocation(event: *const c_void) -> CGPoint;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(cf: *const c_void);
    }
    std::thread::spawn(move || {
        let mut last = (f64::NAN, f64::NAN);
        loop {
            std::thread::sleep(Duration::from_millis(50));
            let p = unsafe {
                let e = CGEventCreate(std::ptr::null());
                if e.is_null() {
                    continue;
                }
                let p = CGEventGetLocation(e);
                CFRelease(e);
                p
            };
            if (p.x, p.y) != last {
                last = (p.x, p.y);
                if proxy.send_event(UserEvent::MacCursor(p.x, p.y)).is_err() {
                    return;
                }
            }
        }
    });
}

fn snap_later(proxy: &EventLoopProxy<UserEvent>) {
    let p = proxy.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        let _ = p.send_event(UserEvent::SnapActive);
    });
}

/// Hands the hover preview its data (RAM in MB, thumbnail) through the event loop.
fn continue_info(proxy: &EventLoopProxy<UserEvent>, id: u64, mb: Option<f64>, thumb: String) {
    let _ = proxy.send_event(UserEvent::TabInfo(serde_json::json!({ "id": id, "mb": mb, "thumb": thumb })));
}

fn push_ui_state(ui_webview: &WebView, app: &AppState) {
    let active_url = app.active_tab().map(|t| t.url.as_str()).unwrap_or("");
    let current_zoom = app.active_tab().map(|t| t.zoom).unwrap_or(app.default_zoom);
    let is_bookmarked = !active_url.is_empty()
        && active_url != "qrk://start"
        && app.bookmarks.iter().any(|b| b.url == active_url);

    let split = app.split_partner();
    let dto = UiStateDto {
        layout: app.layout.as_str(),
        bar_flip: app.bar_flip,
        pinned: app.pinned,
        compact: app.compact,
        material: app.material.as_str(),
        theme: app.theme.as_str(),
        resolved_theme: app.resolved_theme_str(),
        dark_shade: app.dark_shade.as_str(),
        web_transparency: app.web_transparency,
        force_web_transparency: app.force_web_transparency,
        top_drag: app.top_drag,
        ws_tint: app.ws_tint,
        dl_wave: app.dl_wave,
        dl_sound: app.dl_sound,
        newtab_start: app.newtab_start,
        update: updater::snapshot(),
        search_engine: app.search_engine.as_str(),
        homepage: app.homepage.clone(),
        restore_session: app.restore_session,
        default_zoom: app.default_zoom,
        current_zoom,
        block_trackers: app.block_trackers,
        blocked_count: adblock::blocked_count(),
        youtube_lite: app.yt_tweaks.lite_active(),
        yt_tweaks: app.yt_tweaks,
        turbo_mode: app.turbo_mode,
        is_default_browser: platform::is_default_browser(),
        https_only: app.https_only,
        block_popups: app.block_popups,
        auto_sleep_mins: app.auto_sleep_mins,
        space_sleep_mins: app.space_sleep_mins,
        download_dir: app.download_dir.clone(),
        download_connections: app.download_connections,
        is_bookmarked,
        bookmarks: app.bookmarks.clone(),
        history: app.history.iter().take(100).cloned().collect(),
        downloads: app.downloads.clone(),
        detected_browsers: app.detected_browsers.clone(),
        extensions: app.extensions.clone(),
        status_notice: app.status_notice.clone(),
        active_id: app.active_id,
        tabs: app
            .tabs
            .iter()
            .map(|t| TabDto {
                id: t.id,
                title: t.title.clone(),
                url: t.url.clone(),
                sleeping: t.webview.is_none(),
                ads_allowed: adblock::is_allowed(&t.url),
                pinned_tab: t.pinned_tab,
                private: t.private,
                audible: t.audible,
                muted: t.muted,
                split: Some(t.id) == split,
                opener: t.opener,
                group: t.group,
                ws: t.ws,
                page_lang: t.page_lang.clone(),
                translated: t.translated,
            })
            .collect(),
        workspaces: app.workspaces.clone(),
        active_ws: cur_ws(app),
        translate_ok: app.translate_ok,
        translate_lang: app.translate_lang.clone(),
        translate_target: translate_target(app),
        sidebar_w: sidebar_w() as u32,
        settings_open: app.overlay == OverlayState::SettingsOpen,
        groups: app.groups.iter().filter(|g| app.tabs.iter().any(|t| t.group == Some(g.id))).cloned().collect(),
        autoplay_block: app.autoplay_block,
        auto_pip: app.auto_pip,
        cookie_reject: app.cookie_reject,
        clear_on_close: app.clear_on_close,
        auto_close_hours: app.auto_close_hours,
        doh: app.doh.clone(),
        current_site: features::site_of(active_url),
        site_rule: app.rule_for(active_url),
        site_rules: app.site_rules.clone(),
        permissions: app.permissions.clone(),
        watches: app.watches.clone(),
        split_active: split.is_some(),
        // never the secrets themselves: the UI only lists (origin, username)
        passwords: app.passwords.iter().map(|c| (c.origin.clone(), c.username.clone())).collect(),
        pw_unlocked: app.pw_unlocked(),
        pw_offer: app.pw_offer,
        pw_never: app.pw_never.clone(),
        bm_folders: app.bm_folders.clone(),
        hidden_icons: app.hidden_icons.clone(),
    };
    if let Ok(json) = serde_json::to_string(&dto) {
        // Title/URL churn (e.g. YouTube) often produces identical state: skip the JS round-trip
        let same = LAST_UI_JSON.with(|last| {
            let mut last = last.borrow_mut();
            if *last == json {
                return true;
            }
            *last = json.clone();
            false
        });
        if !same {
            eval_ui(ui_webview, &format!("window.__qrkSync({json});"));
        }
    }
}

const SINGLE_INSTANCE_ADDR: &str = "127.0.0.1:47921";

/// Loopback is reachable by any program and by web pages: only who can read the profile may give orders.
fn instance_key_path() -> Option<PathBuf> {
    data_dir().map(|d| d.join("instance.key"))
}

fn parse_cli_urls() -> Vec<String> {
    let mut out = Vec::new();
    for arg in std::env::args().skip(1) {
        let trimmed = arg.trim();
        if trimmed.is_empty() || trimmed.starts_with('-') {
            continue;
        }
        if trimmed.starts_with("http://")
            || trimmed.starts_with("https://")
            || trimmed.starts_with("file://")
            || trimmed.starts_with("magnet:")
        {
            out.push(trimmed.to_string());
        } else {
            let p = PathBuf::from(trimmed);
            if p.exists() {
                if let Ok(canon) = std::fs::canonicalize(&p) {
                    let s = canon.to_string_lossy();
                    let clean = s.strip_prefix(r"\\?\").unwrap_or(&s).replace('\\', "/");
                    out.push(format!("file:///{clean}"));
                }
            }
        }
    }
    out
}

fn try_forward_to_running_instance(urls: &[String]) -> Option<std::net::TcpListener> {
    use std::io::Write;
    use std::net::{SocketAddr, TcpListener, TcpStream};

    match TcpListener::bind(SINGLE_INSTANCE_ADDR) {
        Ok(listener) => {
            if let Some(p) = instance_key_path() {
                if let Some(dir) = p.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                let _ = std::fs::write(p, passwords::token());
            }
            Some(listener)
        }
        Err(_) => {
            if let Ok(addr) = SINGLE_INSTANCE_ADDR.parse::<SocketAddr>() {
                if let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(400)) {
                    let key = instance_key_path().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
                    let _ = writeln!(stream, "QRK_AUTH\t{key}");
                    if urls.is_empty() {
                        let _ = writeln!(stream, "QRK_FOCUS");
                    } else {
                        for u in urls {
                            let _ = writeln!(stream, "QRK_OPEN\t{u}");
                        }
                    }
                    let _ = stream.flush();
                    return None;
                }
            }
            None
        }
    }
}

/// Hang detector: the event loop must answer a ping every 500 ms. When it stays silent for 3 s, the
/// event it is stuck in goes to hang.log (an empty "idle" means it is stuck outside our handlers).
/// Until this time (unix ms) the bar stays out after the pointer overshot its edge
static BAR_HOLD_UNTIL: AtomicU64 = AtomicU64::new(0);
fn unix_ms() -> u64 {
    std::time::UNIX_EPOCH.elapsed().map(|d| d.as_millis() as u64).unwrap_or(0)
}
static LOOP_ACK: AtomicU64 = AtomicU64::new(0);
static LOOP_NOW: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

fn spawn_hang_watch(proxy: EventLoopProxy<UserEvent>) {
    let t0 = Instant::now();
    LOOP_ACK.store(0, Ordering::Relaxed);
    std::thread::spawn(move || {
        let mut stuck_since: Option<u64> = None;
        loop {
            std::thread::sleep(Duration::from_millis(500));
            if proxy.send_event(UserEvent::Beat).is_err() {
                return;
            }
            let now = t0.elapsed().as_millis() as u64;
            let silent = now.saturating_sub(LOOP_ACK.load(Ordering::Relaxed));
            if silent > 3000 && stuck_since.is_none() {
                stuck_since = Some(now);
                let doing = LOOP_NOW.lock().map(|g| g.clone()).unwrap_or_default();
                log_hang(&format!("stalled {silent} ms in: {doing}"));
            } else if silent < 1500 {
                if let Some(t) = stuck_since.take() {
                    log_hang(&format!("recovered after {} ms", now - t + 3000));
                }
            }
        }
    });
    // the loop stamps this on every event
    LOOP_START.set(t0).ok();
}
static LOOP_START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

fn log_hang(line: &str) {
    if let Some(d) = data_dir() {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(d.join("hang.log")) {
            let secs = std::time::UNIX_EPOCH.elapsed().map(|d| d.as_secs()).unwrap_or(0);
            let _ = writeln!(f, "{secs} {line}");
        }
    }
}

#[cfg(test)]
mod overshoot_tests {
    use super::overshoot_edge;
    #[test]
    fn overshoot_only_counts_near_the_edge_and_just_outside() {
        let win = (0, 100, 1000, 800);
        assert_eq!(overshoot_edge((500, 130), (500, 60), win, 200), Some("top"));
        assert_eq!(overshoot_edge((500, 400), (500, 60), win, 200), None); // was far from the edge
        assert_eq!(overshoot_edge((500, 130), (500, -400), win, 200), None); // went far away
        assert_eq!(overshoot_edge((1900, 130), (1900, 60), win, 200), None); // beside the window
        assert_eq!(overshoot_edge((990, 400), (1040, 400), win, 200), Some("right"));
    }
}

fn main() {
    let cli_urls = parse_cli_urls();
    let instance_listener = try_forward_to_running_instance(&cli_urls);
    if instance_listener.is_none() {
        // Forwarded to an already-running Qrk instance (or couldn't bind); exit cleanly
        if std::net::TcpStream::connect_timeout(
            &SINGLE_INSTANCE_ADDR.parse().unwrap(),
            Duration::from_millis(150),
        )
        .is_ok()
        {
            return;
        }
    }

    std::thread::spawn(platform::register_default_browser);

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    if let Some(listener) = instance_listener {
        let proxy_ext = proxy.clone();
        std::thread::spawn(move || {
            use std::io::{BufRead, BufReader};
            for stream in listener.incoming().flatten() {
                let mut lines = BufReader::new(stream).lines().map_while(Result::ok);
                // The key must be the very first line, so an HTTP request can never carry an order
                let key = instance_key_path().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
                if key.is_empty() || lines.next().and_then(|l| l.strip_prefix("QRK_AUTH\t").map(|k| k == key)) != Some(true) {
                    continue;
                }
                for line in lines {
                    if let Some(url) = line.strip_prefix("QRK_OPEN\t") {
                        let _ = proxy_ext.send_event(UserEvent::ExternalOpen(Some(url.to_string())));
                    } else if line == "QRK_FOCUS" {
                        let _ = proxy_ext.send_event(UserEvent::ExternalOpen(None));
                    }
                }
            }
        });
    }
    let saved = load_settings();
    SIDEBAR_W.store(saved.sidebar_w.clamp(120, 480), std::sync::atomic::Ordering::Relaxed);
    let _ = BROWSER_ARGS.set(build_browser_args(&saved.doh));
    let history = load_history();
    let initial_layout = LayoutMode::from_str(&saved.layout);
    let initial_material = MaterialMode::from_str(&saved.material);
    let initial_theme = ThemePref::from_str(&saved.theme);
    let initial_shade = DarkShade::from_str(&saved.dark_shade);
    let initial_engine = SearchEngine::from_str(&saved.search_engine);

    let mut main_wb = WindowBuilder::new()
        .with_title("Qrk")
        .with_window_icon(tao::window::Icon::from_rgba(include_bytes!("../assets/icon64.rgba").to_vec(), 64, 64).ok())
        .with_decorations(false)
        .with_transparent(true)
        .with_visible(false) // shown once the UI has painted, so the app appears all at once
        .with_inner_size(LogicalSize::new(1280.0, 820.0))
        .with_min_inner_size(LogicalSize::new(480.0, 360.0));
    #[cfg(target_os = "windows")]
    {
        main_wb = main_wb.with_taskbar_icon(tao::window::Icon::from_rgba(include_bytes!("../assets/icon64.rgba").to_vec(), 64, 64).ok());
    }
    if let Some(g) = saved.window {
        if g.w >= 200 && g.h >= 150 {
            // Only reuse the position if its top-left still lies on a connected monitor
            let on_screen = event_loop.available_monitors().any(|m| {
                let (p, s) = (m.position(), m.size());
                g.x + 40 >= p.x && g.y >= p.y && g.x + 40 < p.x + s.width as i32 && g.y + 20 < p.y + s.height as i32
            });
            main_wb = main_wb.with_inner_size(tao::dpi::PhysicalSize::new(g.w, g.h));
            if on_screen {
                main_wb = main_wb.with_position(tao::dpi::PhysicalPosition::new(g.x, g.y));
            }
        }
        main_wb = main_wb.with_maximized(g.maximized);
    }

    #[cfg(target_os = "windows")]
    {
        main_wb = main_wb.with_undecorated_shadow(false);
    }
    // macOS: a real titled window (traffic lights, corners, shadow, resize) whose content runs under the titlebar
    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::WindowBuilderExtMacOS;
        main_wb = main_wb
            .with_decorations(true)
            .with_titlebar_transparent(true)
            .with_title_hidden(true)
            .with_fullsize_content_view(true);
    }

    let main_window = main_wb
        .build(&event_loop)
        .expect("Failed to create main window");
    let system_dark = main_window.theme() == Theme::Dark;
    let initial_dark = match initial_theme {
        ThemePref::System => system_dark,
        ThemePref::Dark => true,
        ThemePref::Light => false,
    };

    #[cfg(target_os = "windows")]
    {
        polish_main_window(&main_window, initial_dark, initial_shade);
        apply_main_backdrop(&main_window, initial_material, saved.web_transparency);
    }
    #[cfg(target_os = "macos")]
    {
        use window_vibrancy::{apply_vibrancy, NSVisualEffectMaterial, NSVisualEffectState};
        let _ = apply_vibrancy(&main_window, NSVisualEffectMaterial::UnderWindowBackground, Some(NSVisualEffectState::Active), None);
    }
    adblock::init_background(data_dir(), saved.block_trackers);
    safety::init_background(data_dir());
    let mut yt_tweaks = saved.yt_tweaks;
    if saved.youtube_lite {
        yt_tweaks.lite_mode = true;
    }
    youtube_lite::apply_tweaks(yt_tweaks);
    let mut ui_wb = WindowBuilder::new()
        .with_title("Qrk UI")
        .with_decorations(false)
        .with_transparent(true)
        .with_resizable(false)
        .with_visible(false)
        .with_inner_size(LogicalSize::new(sidebar_w(), 820.0));

    #[cfg(target_os = "windows")]
    {
        ui_wb = ui_wb
            .with_undecorated_shadow(false)
            .with_skip_taskbar(true);
    }

    // macOS: a child window moves, hides and minimizes along with the main one
    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::{WindowBuilderExtMacOS, WindowExtMacOS};
        ui_wb = ui_wb.with_parent_window(main_window.ns_window()).with_has_shadow(false);
    }

    let ui_window = ui_wb
        .build(&event_loop)
        .expect("Failed to create UI overlay window");

    #[cfg(target_os = "windows")]
    setup_owned_overlay(&main_window, &ui_window, initial_dark, initial_shade);
    let mut ctxs = Ctxs::new(data_dir());
    let mut cleaners: Vec<WebView> = Vec::new();
    let detected_browsers = importer::detect_browsers();
    let installed_exts = data_dir()
        .map(|d| extensions::list_extensions(&d))
        .unwrap_or_default();
    let mut saved_downloads = load_downloads();
    let mut torrents_to_resume: Vec<(u64, String, PathBuf)> = Vec::new();
    for item in &mut saved_downloads {
        if item.status == "downloading" {
            if item.is_torrent && !item.url.is_empty() {
                let out_dir = if item.path.trim().is_empty() {
                    if saved.download_dir.trim().is_empty() {
                        default_downloads_dir()
                    } else {
                        PathBuf::from(&saved.download_dir)
                    }
                } else {
                    PathBuf::from(&item.path)
                };
                item.speed_bps = 0;
                item.connections = 0;
                torrents_to_resume.push((item.id, item.url.clone(), out_dir));
            } else {
                item.status = "failed".into();
                item.speed_bps = 0;
                if item.error.is_empty() {
                    item.error = "Interrumpida al cerrar Qrk".into();
                }
            }
        }
    }
    let next_dl_id = saved_downloads.iter().map(|d| d.id).max().unwrap_or(0) + 1;

    let shared_prefs = Arc::new(RwLock::new(SharedPrefs {
        download_dir: if saved.download_dir.trim().is_empty() {
            default_downloads_dir()
        } else {
            PathBuf::from(&saved.download_dir)
        },
        download_connections: saved.download_connections,
        block_trackers: saved.block_trackers,
        block_popups: saved.block_popups,
        https_only: saved.https_only,
        tab_urls: HashMap::new(),
        https_upgraded: HashSet::new(),
        site_js_ua: HashMap::new(),
        tab_applied: HashMap::new(),
        cleaned: HashSet::new(),
    }));
    let mut app = AppState {
        compact: false,
        compact_refresh: false,
        compact_prev: None,
        layout: initial_layout,
        bar_flip: saved.bar_flip,
        pinned: saved.pinned,
        material: initial_material,
        theme: initial_theme,
        system_dark,
        dark_shade: initial_shade,
        web_transparency: saved.web_transparency,
        force_web_transparency: saved.force_web_transparency,
        top_drag: saved.top_drag,
        ws_tint: saved.ws_tint,
        dl_wave: saved.dl_wave,
        dl_sound: saved.dl_sound,
        newtab_start: saved.newtab_start,
        quick_links: saved.quick_links,
        search_engine: initial_engine,
        homepage: saved.homepage.clone(),
        restore_session: saved.restore_session,
        default_zoom: saved.default_zoom,
        block_trackers: saved.block_trackers,
        youtube_lite: yt_tweaks.lite_active(),
        yt_tweaks,
        turbo_mode: saved.turbo_mode,
        https_only: saved.https_only,
        block_popups: saved.block_popups,
        auto_sleep_mins: saved.auto_sleep_mins,
        space_sleep_mins: saved.space_sleep_mins,
        download_dir: saved.download_dir.clone(),
        download_connections: saved.download_connections,
        bookmarks: saved.bookmarks,
        groups: Vec::new(),
        workspaces: if saved.workspaces.is_empty() {
            vec![Workspace { id: 1, name: "Principal".into(), color: GROUP_COLORS[0].into() }]
        } else { saved.workspaces.clone() },
        translate_ok: saved.translate_on,
        translate_lang: saved.translate_lang.clone(),
        history,
        downloads: saved_downloads,
        next_dl_id,
        detected_browsers,
        extensions: installed_exts,
        status_notice: String::new(),
        closed_tabs: Vec::new(),
        overlay: OverlayState::Hidden,
        anim: BarAnim::new(),
        tabs: Vec::new(),
        active_id: 1,
        next_id: 1,
        shared_prefs,
        native_dl_map: HashMap::new(),
        autoplay_block: saved.autoplay_block,
        auto_pip: saved.auto_pip,
        cookie_reject: saved.cookie_reject,
        clear_on_close: saved.clear_on_close,
        auto_close_hours: saved.auto_close_hours,
        doh: saved.doh.clone(),
        site_rules: saved.site_rules,
        watches: saved.watches,
        permissions: Vec::new(),
        split_with: None,
        prev_active: 0,
        window: saved.window,
        page_index: data_dir()
            .and_then(|d| features::PageIndex::open(&d.join("pages.db")))
            .map(Arc::new),
        passwords: passwords_path().map(|p| passwords::load(&p)).unwrap_or_default(),
        pw_prompt: None,
        pw_unlocked_until: 0,
        pw_unlocking: false,
        pw_after_unlock: None,
        pw_offer: saved.pw_offer,
        pw_never: saved.pw_never,
        bm_folders: saved.bm_folders,
        hidden_icons: saved.hidden_icons,
    };
    save_downloads(&app.downloads);

    // Auto-resume any incomplete torrents from the previous session
    for (id, source, out_dir) in torrents_to_resume {
        let p_prog = proxy.clone();
        let p_done = proxy.clone();
        torrent::start_torrent(
            id,
            source,
            out_dir,
            move |pr| {
                let _ = p_prog.send_event(UserEvent::AccelProgress {
                    id: pr.id,
                    name: pr.name,
                    downloaded: pr.downloaded,
                    total: pr.total,
                    speed_bps: pr.speed_bps,
                    connections: pr.peers,
                });
            },
            move |done_id, ok, err| {
                let _ = p_done.send_event(UserEvent::AccelDone {
                    id: done_id,
                    ok,
                    error: err,
                });
            },
        );
    }

    let rect = full_content_rect(&main_window, &app);
    let blank = |url: String| SavedTab { url, ..Default::default() };
    let restoring = saved.restore_session && (!saved.session_tabs.is_empty() || !saved.session_urls.is_empty());
    let mut startup: Vec<SavedTab> = if restoring && !saved.session_tabs.is_empty() {
        app.groups = saved.session_groups.iter().map(|g| TabGroup {
            id: g.id,
            name: g.name.clone(),
            color: GROUP_COLORS.iter().copied().find(|c| *c == g.color).unwrap_or(GROUP_COLORS[0]),
            collapsed: g.collapsed,
        }).collect();
        saved.session_tabs.clone()
    } else if restoring {
        saved.session_urls.iter().cloned().map(blank).collect()
    } else if !cli_urls.is_empty() {
        Vec::new()
    } else {
        vec![blank(saved.homepage.clone())]
    };
    let mut active_idx = if restoring && !startup.is_empty() {
        saved.session_active.min(startup.len() - 1)
    } else {
        0
    };
    if !cli_urls.is_empty() {
        for u in &cli_urls {
            startup.push(blank(u.clone()));
        }
        active_idx = startup.len() - 1;
    }
    let mut new_ids: Vec<u64> = Vec::new();

    for (i, st) in startup.into_iter().enumerate() {
        let id = app.next_id;
        app.next_id += 1;
        let u = st.url.clone();
        let ws = if app.workspaces.iter().any(|w| w.id == st.ws) { st.ws } else { app.workspaces[0].id };
        let opener = st.opener.and_then(|o| new_ids.get(o).copied());
        let group = st.group.filter(|g| app.groups.iter().any(|x| x.id == *g));
        new_ids.push(id);
        set_tab_ws(id, ws);
        if i == active_idx {
            app.active_id = id;
        }
        let wv = if i == active_idx {
            let opts = app.tab_opts(app.default_zoom, false);
            Some(create_tab_webview(
&main_window, &mut ctxs,
                id,
                &u,
                rect,
                opts,
                proxy.clone(),
            ))
        } else {
            None
        };
        let title = if !st.title.is_empty() { st.title.clone() } else if u == "qrk://start" { "Inicio".into() } else { u.clone() };
        let mut tab = Tab::new(id, title, u, app.default_zoom, false, wv, opener, group, ws);
        tab.pinned_tab = st.pinned;
        app.tabs.push(tab);
    }
    if let Some(m) = app.groups.iter().map(|g| g.id).max() {
        app.next_id = app.next_id.max(m + 1);
    }
    app.sync_shared_prefs();
    // The bar shares the profile of the space being opened: a second profile is a second browser process (~70 MB)
    let ui_ws = cur_ws(&app);
    let mut web_context = match ctxs.dir(ui_ws) {
        Some(d) => WebContext::new(Some(d)),
        None => WebContext::default(),
    };
    // Created after the active tab: that page starts loading while the bar's webview is being built
    let ui_proxy = proxy.clone();
    let mut ui_wv_builder = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_transparent(true)
        .with_background_color((0, 0, 0, 0))
        .with_html(UI_HTML)
        .with_ipc_handler(move |req| {
            if let Ok(cmd) = serde_json::from_str::<IpcCmd>(req.body()) {
                let _ = ui_proxy.send_event(UserEvent::Ipc(cmd));
            }
        });
    #[cfg(target_os = "windows")]
    {
        // Must match tab webviews' extensions setting since they share WebContext
        ui_wv_builder = ui_wv_builder.with_browser_extensions_enabled(true)
            .with_additional_browser_args(browser_args());
    }
    let ui_webview = ui_wv_builder
        .build(&ui_window)
        .expect("Failed to create UI webview");
    // After the webview: on macOS wry swaps the window's content view, which would drop an earlier effect view
    #[cfg(target_os = "macos")]
    {
        use window_vibrancy::{apply_vibrancy, NSVisualEffectMaterial, NSVisualEffectState};
        let _ = apply_vibrancy(&ui_window, NSVisualEffectMaterial::Sidebar, Some(NSVisualEffectState::Active), Some(10.0));
        spawn_edge_watch(proxy.clone());
    }

    if let Some(dd) = data_dir() {
        let p_ext = proxy.clone();
        extensions::init_profile_extensions(&ui_webview, &dd, move || {
            let _ = p_ext.send_event(UserEvent::ExtensionsUpdated);
        });
    }
    let sleep_proxy = proxy.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(60));
        if sleep_proxy.send_event(UserEvent::AutoSleepCheck).is_err() {
            break;
        }
    });

    // WebView2 drops session cookies on exit, which logs the user out on every restart
    #[cfg(target_os = "windows")]
    {
        let cookie_proxy = proxy.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(5));
            if cookie_proxy.send_event(UserEvent::KeepSessionCookies).is_err() {
                break;
            }
        });
    }

    sync_overlay(&main_window, &ui_window, &mut app, &proxy, false);

    let main_id = main_window.id();
    let ui_id = ui_window.id();
    let mut ext_popup: Option<ExtPopup> = None;
    let mut pw_card: Option<PwCard> = None;
    let mut bar_menu = BarMenuWindow::default();
    {
        // Safety net: never stay hidden if the UI page fails to report
        let p = proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(4));
            let _ = p.send_event(UserEvent::Ipc(IpcCmd::UiRendered));
        });
    }
    #[cfg(target_os = "windows")]
    {
        use tao::platform::windows::WindowExtWindows;
        spawn_edge_watch(main_window.hwnd() as isize, main_window.scale_factor(), proxy.clone());
    }

    spawn_hang_watch(proxy.clone());
    {
        let p = proxy.clone();
        updater::start(move || { let _ = p.send_event(UserEvent::UpdateChanged); });
        if let Some(url) = updater::take_changelog() {
            let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::NewTab { input: url }));
        }
    }
    let mut seen_ws = cur_ws(&app);
    let mut space_left: HashMap<u64, Instant> = HashMap::new();
    event_loop.run(move |event, elwt, control_flow| {
        // One place for every way of leaving a workspace (switch, close, delete, move)
        let now_ws = cur_ws(&app);
        if now_ws != seen_ws {
            space_left.insert(seen_ws, Instant::now());
            space_left.remove(&now_ws);
            seen_ws = now_ws;
            if app.space_sleep_mins > 0 {
                schedule_space_sleep(&proxy, app.space_sleep_mins);
            }
        }
        if let Some(t0) = LOOP_START.get() {
            LOOP_ACK.store(t0.elapsed().as_millis() as u64, Ordering::Relaxed);
        }
        if let Ok(mut g) = LOOP_NOW.try_lock() {
            g.clear();
            match &event {
                Event::UserEvent(UserEvent::AnimTick | UserEvent::Beat) => {}
                Event::UserEvent(e) => { let d = format!("{e:?}"); g.push_str(&d[..d.char_indices().nth(120).map_or(d.len(), |(i, _)| i)]); }
                Event::MainEventsCleared | Event::RedrawEventsCleared | Event::NewEvents(_) => {}
                other => g.push_str(&format!("{other:?}").chars().take(120).collect::<String>()),
            }
        }
        if matches!(event, Event::UserEvent(_)) {
            for t in &app.tabs {
                set_tab_ws(t.id, t.ws);
            }
        }
        *control_flow = ControlFlow::Wait;

        match event {
            Event::WindowEvent {
                window_id,
                event: win_event,
                ..
            } => {
                if Some(window_id) == ext_popup.as_ref().map(|p| p.window.id()) {
                    match win_event {
                        WindowEvent::CloseRequested | WindowEvent::Focused(false) => {
                            close_ext_popup(&mut ext_popup);
                        }
                        _ => {}
                    }
                } else if Some(window_id) == pw_card.as_ref().map(|c| c.window.id()) {
                    if let WindowEvent::CloseRequested = win_event {
                        pw_card = None;
                    }
                } else if window_id == main_id {
                    match win_event {
                        WindowEvent::CloseRequested => {
                            close_ext_popup(&mut ext_popup);
                            ctxs.warm = None;
                            if !app.compact { app.window = capture_window(&main_window, app.window); }
                            hide_for_exit(&main_window, &ui_window);
                            save_settings(&app);
                            save_downloads(&app.downloads);
                            *control_flow = ControlFlow::Exit;
                        }
                        WindowEvent::Resized(_) => {
                            if std::mem::take(&mut app.compact_refresh) {
                                sync_content_bounds(&main_window, &app);
                            }
                            sync_active_bounds_fast(&main_window, &app);
                            if app.overlay != OverlayState::Hidden || app.pinned {
                                sync_overlay(&main_window, &ui_window, &mut app, &proxy, false);
                            }
                        }
                        WindowEvent::Moved(_)
                        | WindowEvent::ScaleFactorChanged { .. } => {
                            close_ext_popup(&mut ext_popup);
                            if bar_menu.hide() {
                                let _ = ui_webview.evaluate_script("window.__qrkBmMenu && window.__qrkBmMenu({close:true});");
                            }
                            sync_content_bounds(&main_window, &app);
                            if app.overlay != OverlayState::Hidden || app.pinned {
                                sync_overlay(&main_window, &ui_window, &mut app, &proxy, false);
                            }
                        }
                        WindowEvent::Focused(true) => {
                            #[cfg(target_os = "windows")]
                            apply_main_backdrop(&main_window, app.material, app.web_transparency);
                        }
                        WindowEvent::ThemeChanged(theme) => {
                            app.system_dark = theme == Theme::Dark;
                            if app.theme == ThemePref::System {
                                sync_theme_everywhere(&main_window, &ui_window, &mut app, &proxy);
                                push_ui_state(&ui_webview, &app);
                            }
                        }
                        _ => {}
                    }
                } else if window_id == ui_id {
                    if let WindowEvent::CloseRequested = win_event {
                        close_ext_popup(&mut ext_popup);
                        ctxs.warm = None;
                        if !app.compact { app.window = capture_window(&main_window, app.window); }
                        hide_for_exit(&main_window, &ui_window);
                        save_settings(&app);
                        save_downloads(&app.downloads);
                        *control_flow = ControlFlow::Exit;
                    }
                }
            }

            Event::UserEvent(user_event) => match user_event {
                UserEvent::TabInfo(v) => {
                    let _ = ui_webview.evaluate_script(&format!("window.__qrkTabInfo && window.__qrkTabInfo({v});"));
                }
                UserEvent::Beat => {}
                UserEvent::SnapActive => snap_active(&app, &proxy),
                UserEvent::KeepSessionCookies => {
                    #[cfg(target_os = "windows")]
                    if app.restore_session {
                        // UI webview = default profile; the rest, one per workspace folder is enough but repeats are harmless
                        platform::keep_session_cookies(&ui_webview);
                        for wv in app.tabs.iter().filter(|t| !t.private).filter_map(|t| t.webview.as_ref()) {
                            platform::keep_session_cookies(wv);
                        }
                    }
                }
                #[cfg(target_os = "macos")]
                UserEvent::MacCursor(cx, cy) => {
                    if !app.pinned && app.overlay != OverlayState::Hidden {
                        // bar already open
                    } else if !app.pinned && main_window.is_focused() {
                        if let Ok(p) = main_window.inner_position() {
                            let s = main_window.scale_factor();
                            let size = main_window.inner_size();
                            let (dx, dy) = (cx - p.x as f64 / s, cy - p.y as f64 / s);
                            let (w, h) = (size.width as f64 / s, size.height as f64 / s);
                            if (-30.0..=40.0).contains(&dx) {
                                use std::io::Write;
                                if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open("/tmp/qrk-edge.log") {
                                    let _ = writeln!(f, "cursor=({cx:.0},{cy:.0}) win=({:.0},{:.0} {w:.0}x{h:.0}) d=({dx:.0},{dy:.0}) layout={:?} focused=true", p.x as f64 / s, p.y as f64 / s, app.layout as u8);
                                }
                            }
                            let edge = match app.layout {
                                LayoutMode::Sidebar if app.bar_flip && (w - 3.0..=w).contains(&dx) && (0.0..=h).contains(&dy) => Some("right"),
                                LayoutMode::Topbar if app.bar_flip && (h - 6.0..=h).contains(&dy) && (0.0..=w).contains(&dx) => Some("bottom"),
                                LayoutMode::Sidebar if (0.0..=18.0).contains(&dx) && (0.0..=h).contains(&dy) => Some("left"),
                                LayoutMode::Topbar if (0.0..=18.0).contains(&dy) && (0.0..=w).contains(&dx) => Some("top"),
                                _ => None,
                            };
                            if let Some(edge) = edge {
                                let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::EdgeHit { edge: edge.into() }));
                            }
                        }
                    }
                }
                UserEvent::TabThumb { id, data } => {
                    if let Some(t) = app.tabs.iter_mut().find(|t| t.id == id) {
                        t.thumb = data;
                    }
                }
                UserEvent::BarMenuMsg(msg) => {
                    let _ = ui_webview.evaluate_script(&format!("window.__qrkBmMenu && window.__qrkBmMenu({msg});"));
                }
                UserEvent::ConfirmExtension(id) => {
                    static ASKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                    if !ASKING.swap(true, Ordering::SeqCst) {
                        let p = proxy.clone();
                        let dialog = rfd::MessageDialog::new()
                            .set_parent(&main_window)
                            .set_level(rfd::MessageLevel::Warning)
                            .set_title("Instalar extensión")
                            .set_description(format!("Una página quiere instalar en Qrk esta extensión de Chrome Web Store:\n\n{id}\n\nPodrá actuar según los permisos que declare, incluido leer tus páginas. ¿Instalarla?"))
                            .set_buttons(rfd::MessageButtons::YesNo);
                        std::thread::spawn(move || {
                            if dialog.show() == rfd::MessageDialogResult::Yes {
                                let _ = p.send_event(UserEvent::Ipc(IpcCmd::InstallStoreExtension { input: id }));
                            }
                            ASKING.store(false, Ordering::SeqCst);
                        });
                    }
                }
                UserEvent::PwCard { token, action } => {
                    if pw_card.as_ref().is_some_and(|c| c.token == token) {
                        let c = pw_card.take().unwrap();
                        if action == "save" {
                            passwords::upsert(&mut app.passwords, vec![passwords::Credential {
                                origin: c.origin,
                                username: c.username,
                                password: c.password,
                                last_used: unix_now(),
                            }]);
                            save_passwords(&mut app);
                        } else if action == "never" {
                            let site = features::site_of(&c.origin);
                            if !app.pw_never.contains(&site) {
                                app.pw_never.push(site);
                                save_settings(&app);
                            }
                        }
                        push_ui_state(&ui_webview, &app);
                    }
                }
                UserEvent::CloseExtPopup => {
                    close_ext_popup(&mut ext_popup);
                    focus_active_webview(&main_window, &app);
                }
                UserEvent::WebStylesLoaded => {
                    sync_tab_prefs(&app);
                }
                UserEvent::ExtensionsUpdated => {
                    if let Some(dd) = data_dir() {
                        app.extensions = extensions::list_extensions(&dd);
                        push_ui_state(&ui_webview, &app);
                    }
                }
                UserEvent::ExtensionStatus(msg) => {
                    if let Some(dd) = data_dir() {
                        app.extensions = extensions::list_extensions(&dd);
                    }
                    app.status_notice = msg;
                    push_ui_state(&ui_webview, &app);
                }
                UserEvent::ExtensionInstalled(res) => {
                    match res {
                        Ok((name, path)) => {
                            let fid = path
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            let p_ext = proxy.clone();
                            let name_cb = name.clone();
                            extensions::hot_load_extension(&ui_webview, &path, fid, move |load_res| {
                                let msg = match load_res {
                                    Ok(_) => format!("Extensión '{}' instalada y activada", name_cb),
                                    Err(e) => e,
                                };
                                let _ = p_ext.send_event(UserEvent::ExtensionStatus(msg));
                            });
                            if let Some(dd) = data_dir() {
                                app.extensions = extensions::list_extensions(&dd);
                            }
                            app.status_notice = format!("Activando extensión '{}'...", name);
                        }
                        Err(err) => {
                            app.status_notice = err;
                        }
                    }
                    push_ui_state(&ui_webview, &app);
                }
                UserEvent::AnimTick => {
                    let (val, finished) = app.anim.step();
                    #[cfg(target_os = "windows")]
                    {
                        let alpha = (val * 255.0).round() as u8;
                        set_overlay_alpha(&ui_window, alpha);
                        if finished && val <= 0.001 {
                            show_overlay_win32(&ui_window, 0, 0, 1, 1, false, false);
                        }
                    }
                    #[cfg(not(target_os = "windows"))]
                    let _ = (val, finished);
                }
                UserEvent::DropCleaners => cleaners.clear(),
                UserEvent::UpdateChanged => push_ui_state(&ui_webview, &app),
                UserEvent::ReplenishWarm { seq } => {
                    if seq == ctxs.warm_seq.load(Ordering::Relaxed) && app.overlay == OverlayState::BarInput {
                        // Building a webview blocks the loop for seconds under load (hang.log: 12 s) and freezes the open bar
                        ctxs.schedule_replenish(&proxy, 1500);
                    } else if seq == ctxs.warm_seq.load(Ordering::Relaxed) {
                        let ws = cur_ws(&app);
                        let opts = app.tab_opts(1.0, false);
                        let sig = opts.warm_sig();
                        if !ctxs
                            .warm
                            .as_ref()
                            .is_some_and(|w| w.ws == ws && w.sig == sig)
                        {
                            ctxs.warm = None;
                            let rect = full_content_rect(&main_window, &app);
                            let slot = Arc::new(AtomicU64::new(0));
                            let web_context = ctxs.get(ws);
                            let webview = build_tab_webview_raw(
                                &main_window,
                                web_context,
                                slot.clone(),
                                None,
                                false,
                                rect,
                                opts,
                                proxy.clone(),
                            );
                            ctxs.warm = Some(WarmWebView {
                                ws,
                                sig,
                                slot,
                                webview,
                            });
                        }
                    }
                }
                UserEvent::SpaceSleepCheck => {
                    let limit = Duration::from_secs(app.space_sleep_mins as u64 * 60);
                    let due: HashSet<u64> = space_left
                        .iter()
                        .filter(|(_, left)| app.space_sleep_mins > 0 && left.elapsed() >= limit)
                        .map(|(&ws, _)| ws)
                        .collect();
                    if due.is_empty() {
                    } else if !app.native_dl_map.is_empty() {
                        // closing the page would cancel its download: try again later
                        schedule_space_sleep(&proxy, app.space_sleep_mins);
                    } else {
                        let partner = app.split_partner();
                        let keep: HashSet<u64> = app
                            .tabs
                            .iter()
                            .filter(|t| {
                                t.id == app.active_id
                                    || Some(t.id) == partner
                                    || t.pinned_tab
                                    || t.audible
                                    || app.rule_for(&t.url).never_sleep
                            })
                            .map(|t| t.id)
                            .collect();
                        let mut slept = HashSet::new();
                        for tab in &mut app.tabs {
                            if due.contains(&tab.ws) && !keep.contains(&tab.id) && tab.webview.take().is_some() {
                                slept.insert(tab.id);
                            }
                        }
                        // Spare and back/forward pages would keep that browser process alive
                        ctxs.parked.retain(|p| !slept.contains(&p.tab));
                        if ctxs.pre.as_ref().is_some_and(|p| due.contains(&p.warm.ws)) {
                            ctxs.pre = None;
                        }
                        if ctxs.warm.as_ref().is_some_and(|w| due.contains(&w.ws)) {
                            ctxs.warm = None;
                            ctxs.schedule_replenish(&proxy, 450);
                        }
                        // a playing tab keeps its space due, so look again later
                        if app.tabs.iter().any(|t| due.contains(&t.ws) && t.audible) {
                            schedule_space_sleep(&proxy, app.space_sleep_mins);
                        }
                        if !slept.is_empty() {
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                }
                UserEvent::AutoSleepCheck => {
                    #[cfg(target_os = "windows")]
                    TRANS.with(|t| {
                        let idle = t.borrow().as_ref().is_some_and(|tw| tw.last.elapsed() > Duration::from_secs(120));
                        if idle {
                            *t.borrow_mut() = None; // frees the engine and models (~100+ MB)
                        }
                    });
                    let active = app.active_id;
                    let partner = app.split_partner();
                    // Visible, pinned and "never sleep" tabs are left alone
                    let keep: HashSet<u64> = app
                        .tabs
                        .iter()
                        .filter(|t| {
                            t.id == active
                                || Some(t.id) == partner
                                || t.pinned_tab
                                || app.rule_for(&t.url).never_sleep
                        })
                        .map(|t| t.id)
                        .collect();
                    // last_active means "last seen": visible tabs are always being seen
                    for tab in &mut app.tabs {
                        if tab.id == active || Some(tab.id) == partner {
                            tab.last_active = Instant::now();
                        }
                    }
                    let mut changed = false;
                    let sleep_after = (app.auto_sleep_mins > 0)
                        .then(|| Duration::from_secs(app.auto_sleep_mins as u64 * 60));
                    for tab in &mut app.tabs {
                        if keep.contains(&tab.id) || tab.webview.is_none() {
                            continue;
                        }
                        let idle = tab.last_active.elapsed();
                        if sleep_after.is_some_and(|limit| idle >= limit) {
                            tab.webview = None;
                            changed = true;
                        } else if idle >= Duration::from_secs(120) {
                            #[cfg(target_os = "windows")]
                            if let Some(wv) = &tab.webview {
                                try_suspend_tab(wv);
                            }
                        }
                    }
                    // Temporary tabs: close what has not been looked at for N hours
                    if app.auto_close_hours > 0 {
                        let limit = Duration::from_secs(app.auto_close_hours as u64 * 3600);
                        let stale: Vec<(u64, String, bool)> = app
                            .tabs
                            .iter()
                            .filter(|t| !keep.contains(&t.id) && t.last_active.elapsed() >= limit)
                            .map(|t| (t.id, t.url.clone(), t.private))
                            .collect();
                        for (id, url, private) in stale {
                            if app.tabs.len() <= 1 {
                                break;
                            }
                            app.tabs.retain(|t| t.id != id);
                            if !private && url != "qrk://start" {
                                app.closed_tabs.push(url.clone());
                            }
                            clear_site_if_unused(&app, &ui_webview, &url, private);
                            changed = true;
                        }
                        if app.closed_tabs.len() > 25 {
                            let extra = app.closed_tabs.len() - 25;
                            app.closed_tabs.drain(..extra);
                        }
                        if changed {
                            app.sync_shared_prefs();
                            save_settings(&app);
                        }
                    }
                    // Page watches: re-check every 30 min in the background
                    let now = unix_now();
                    for w in app
                        .watches
                        .iter_mut()
                        .filter(|w| now.saturating_sub(w.last_check) >= 1800)
                    {
                        w.last_check = now;
                        let (url, p) = (w.url.clone(), proxy.clone());
                        std::thread::spawn(move || {
                            let hash = ureq::get(&url)
                                .set("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Qrk")
                                .timeout(Duration::from_secs(20))
                                .call()
                                .ok()
                                .and_then(|r| r.into_string().ok())
                                .map(|html| features::content_hash(&html));
                            let _ = p.send_event(UserEvent::WatchResult { url, hash });
                        });
                    }
                    if changed {
                        push_ui_state(&ui_webview, &app);
                    }
                }
                UserEvent::AudioChanged { tab_id, playing } => {
                    if let Some(tab) = app.tabs.iter_mut().find(|t| t.id == tab_id) {
                        tab.audible = playing;
                        // A re-created (woken) webview starts unmuted
                        #[cfg(target_os = "windows")]
                        if playing && tab.muted {
                            if let Some(wv) = &tab.webview {
                                platform::set_muted(wv, true);
                            }
                        }
                    }
                    push_ui_state(&ui_webview, &app);
                }
                UserEvent::PermissionsListed(list) => {
                    app.permissions = list;
                    push_ui_state(&ui_webview, &app);
                }
                UserEvent::WatchResult { url, hash } => {
                    if let (Some(hash), Some(w)) =
                        (hash, app.watches.iter_mut().find(|w| w.url == url))
                    {
                        if w.hash != 0 && w.hash != hash {
                            w.changed = true;
                            app.status_notice = format!(
                                "Ha cambiado: {}",
                                if w.title.is_empty() { &w.url } else { &w.title }
                            );
                        }
                        w.hash = hash;
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                }
                UserEvent::TitleChanged { tab_id, title } => {
                    let mut url_for_hist = None;
                    if let Some(tab) = app.tabs.iter_mut().find(|t| t.id == tab_id) {
                        if !title.is_empty() {
                            tab.title = title.clone();
                            url_for_hist = Some(tab.url.clone());
                        }
                    }
                    if let Some(u) = url_for_hist {
                        app.record_history(tab_id, &title, &u);
                        push_ui_state(&ui_webview, &app);
                    }
                }
                UserEvent::UrlChanged { tab_id, url } => {
                    // browsing on from the page we went back to drops the Adelante page
                    ctxs.parked.retain(|p| p.back || p.tab != tab_id || same_target(&p.shown_url, &url));
                    ctxs.parked.retain(|p| app.tabs.iter().any(|t| t.id == p.tab && t.webview.is_some()));
                    // the glass backdrop sometimes drops while a page loads; re-asserting it is cheap
                    #[cfg(target_os = "windows")]
                    apply_main_backdrop(&main_window, app.material, app.web_transparency);
                    let mut title_for_hist = String::new();
                    let site_zoom = app.rule_for(&url).zoom.unwrap_or(app.default_zoom);
                    if let Some(tab) = app.tabs.iter_mut().find(|t| t.id == tab_id) {
                        if tab.url != url {
                            tab.page_text.clear();
                            tab.page_lang.clear();
                            tab.translated = false;
                        }
                        if (tab.zoom - site_zoom).abs() > 0.001 {
                            tab.zoom = site_zoom;
                            if let Some(wv) = &tab.webview {
                                let _ = wv.zoom(site_zoom);
                            }
                        }
                        tab.url = url.clone();
                        title_for_hist = tab.title.clone();
                    }
                    app.sync_shared_prefs();
                    app.record_history(tab_id, &title_for_hist, &url);
                    save_settings(&app);
                    push_ui_state(&ui_webview, &app);
                }
                UserEvent::Notice(msg) => {
                    app.status_notice = msg;
                    push_ui_state(&ui_webview, &app);
                }
                UserEvent::TranslateReady { tab_id, seq, texts, models } => {
                    let job = format!(
                        "{{\"tab\":{tab_id},\"seq\":{seq},\"texts\":{},\"models\":{models}}}",
                        serde_json::to_string(&texts).unwrap_or_else(|_| "[]".into())
                    );
                    if let Err(msg) = tr_send(elwt, &mut web_context, &proxy, job) {
                        let _ = proxy.send_event(UserEvent::TranslateFailed { tab_id, msg });
                    }
                }
                UserEvent::TrIpc(m) => match m {
                    TrIpc::TrReady => {
                        #[cfg(target_os = "windows")]
                        TRANS.with(|t| {
                            if let Some(tw) = t.borrow_mut().as_mut() {
                                tw.ready = true;
                                for job in tw.queue.drain(..) {
                                    let _ = tw.wv.evaluate_script(&format!("window.__qrkTrJob({job});"));
                                }
                            }
                        });
                    }
                    TrIpc::TrResult { tab, seq, out } => {
                        #[cfg(target_os = "windows")]
                        TRANS.with(|t| {
                            if let Some(tw) = t.borrow_mut().as_mut() {
                                tw.last = Instant::now();
                            }
                        });
                        let _ = proxy.send_event(UserEvent::TranslateDone { tab_id: tab, seq, out });
                    }
                    TrIpc::TrError { tab, msg } => {
                        let _ = proxy.send_event(UserEvent::TranslateFailed { tab_id: tab, msg });
                    }
                },
                UserEvent::TranslateFailed { tab_id, msg } => {
                    if let Some(tab) = app.tabs.iter_mut().find(|t| t.id == tab_id) {
                        if tab.translated {
                            tab.translated = false;
                            if let Some(wv) = &tab.webview {
                                let _ = wv.evaluate_script(TRANSLATE_JS); // toggles back to the original text
                            }
                            app.status_notice = format!("No se pudo traducir: {msg}");
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                }
                UserEvent::TranslateDone { tab_id, seq, out } => {
                    if let Some(wv) = app.tabs.iter().find(|t| t.id == tab_id).and_then(|t| t.webview.as_ref()) {
                        let json = serde_json::to_string(&out).unwrap_or_else(|_| "[]".into());
                        let _ = wv.evaluate_script(&format!("window.__qrkTrApply&&window.__qrkTrApply({seq},{json});"));
                    }
                }
                UserEvent::ExternalOpen(maybe_url) => {
                    main_window.set_minimized(false);
                    main_window.set_visible(true);
                    main_window.set_focus();
                    if let Some(url) = maybe_url {
                        let _ = proxy.send_event(UserEvent::OpenLinkTab {
                            url,
                            private: false,
                            opener: None,
                        });
                    }
                }
                UserEvent::OpenLinkTab { url, private, opener } => {
                    if let Some(rest) = url.strip_prefix("__UPGRADE_IN_PLACE__:") {
                        if let Some((id_str, upgraded_url)) = rest.split_once(':') {
                            if let Ok(tid) = id_str.parse::<u64>() {
                                if let Some(tab) = app.tabs.iter_mut().find(|t| t.id == tid) {
                                    tab.url = upgraded_url.to_string();
                                    if let Some(wv) = &tab.webview {
                                        #[cfg(target_os = "windows")]
                                        if let Ok(mut p) = app.shared_prefs.write() {
                                            let want = p
                                                .site_js_ua
                                                .get(&features::site_of(upgraded_url))
                                                .copied()
                                                .unwrap_or((false, false));
                                            if p.tab_applied.get(&tid).copied().unwrap_or((false, false)) != want {
                                                platform::set_site_settings(wv, want.0, want.1);
                                                p.tab_applied.insert(tid, want);
                                            }
                                        }
                                        let _ = wv.load_url(upgraded_url);
                                    }
                                }
                                app.sync_shared_prefs();
                            }
                        }
                    } else {
                        let norm = normalize_url(&url, app.search_engine, app.https_only);
                        let id = app.next_id;
                        app.next_id += 1;
                        set_tab_ws(id, cur_ws(&app));
                        let rect = full_content_rect(&main_window, &app);
                        let opts = app.tab_opts(app.default_zoom, private);
                        let wv = create_tab_webview(
&main_window, &mut ctxs,
                            id,
                            &norm,
                            rect,
                            opts,
                            proxy.clone(),
                        );
                        snap_active(&app, &proxy);
                        snap_later(&proxy);
                        let ws = cur_ws(&app);
                        let pos = opener.and_then(|p| child_pos(&app.tabs, p)).unwrap_or(app.tabs.len());
                        let group = opener.and_then(|p| app.tabs.iter().find(|t| t.id == p)).and_then(|t| t.group);
                        let title = if norm == "qrk://start" {
                            if private { "Privada".into() } else { "Inicio".into() }
                        } else {
                            norm.clone()
                        };
                        app.tabs.insert(pos, Tab::new(id, title, norm, app.default_zoom, private, Some(wv), opener, group, ws));
                        app.active_id = id;
                        app.sync_shared_prefs();
                        sync_content_bounds(&main_window, &app);
                        focus_active_webview(&main_window, &app);
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                }
                UserEvent::ContentIpc { tab_id, cmd, src } => match cmd {
                    ContentIpcCmd::Translate { seq, texts } => {
                        if app.translate_ok {
                            let from = app.tabs.iter().find(|t| t.id == tab_id).map(|t| tr_code(&t.page_lang)).unwrap_or_default();
                            let to = tr_code(&translate_target(&app));
                            let p = proxy.clone();
                            if from.is_empty() || from == to {
                                let msg = if from.is_empty() { "no se detecta el idioma de la página" } else { "la página ya está en ese idioma" };
                                let _ = p.send_event(UserEvent::TranslateFailed { tab_id, msg: msg.into() });
                            } else {
                                std::thread::spawn(move || {
                                    let texts: Vec<String> = texts.into_iter().take(40).collect();
                                    let notice = |m: String| {
                                        let _ = p.send_event(UserEvent::Notice(m));
                                    };
                                    let _ = match tr_prepare(&from, &to, &notice) {
                                        Ok(models) => p.send_event(UserEvent::TranslateReady { tab_id, seq, texts, models }),
                                        Err(msg) => p.send_event(UserEvent::TranslateFailed { tab_id, msg }),
                                    };
                                });
                            }
                        }
                    }
                    ContentIpcCmd::Navigate { input } => {
                        let is_start = app
                            .tabs
                            .iter()
                            .find(|t| t.id == tab_id)
                            .map(|t| t.url == "qrk://start")
                            .unwrap_or(false);
                        if is_start && tab_id == app.active_id {
                            let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::Navigate { input }));
                        }
                    }
                    ContentIpcCmd::Prerender { input } => {
                        // Only the start page may ask, and only for one of the user's own links
                        let from_start = tab_id == app.active_id && app.active_tab().is_some_and(|t| t.url == "qrk://start");
                        if from_start && app.quick_links.iter().any(|l| l.1 == input) {
                            let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::Prerender { input }));
                        }
                    }
                    ContentIpcCmd::Preconnect { input } => {
                        if tab_id == app.active_id {
                            if let Some(origin) = preconnect_origin_for_input(
                                &input,
                                app.search_engine,
                                app.https_only,
                            ) {
                                let active_wv =
                                    app.active_tab().and_then(|t| t.webview.as_ref());
                                ctxs.preconnect(cur_ws(&app), &origin, active_wv, &ui_webview);
                            }
                        }
                    }
                    ContentIpcCmd::HotkeyPalette { new_tab } => {
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::HotkeyPalette { new_tab }));
                    }
                    ContentIpcCmd::ReopenClosedTab => {
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::ReopenClosedTab));
                    }
                    ContentIpcCmd::NewPrivateTab => {
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::NewPrivateTab));
                    }
                    ContentIpcCmd::OpenDevtools => {
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::OpenDevtools));
                    }
                    ContentIpcCmd::HotkeySettingsPane { pane } => {
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::HotkeySettingsPane { pane }));
                    }
                    ContentIpcCmd::HotkeyCloseTab => {
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::HotkeyCloseTab));
                    }
                    ContentIpcCmd::ToggleBookmark => {
                        let _ = ui_webview.evaluate_script("window.__qrkStar && window.__qrkStar()");
                    }
                    ContentIpcCmd::ZoomDelta { delta } => {
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::ZoomDelta { delta }));
                    }
                    ContentIpcCmd::ZoomReset => {
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::ZoomReset));
                    }
                    ContentIpcCmd::CycleTab { reverse } => {
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::CycleTab { reverse }));
                    }
                    ContentIpcCmd::SelectTabIndex { index } => {
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::SelectTabIndex { index }));
                    }
                    ContentIpcCmd::ToggleLayout => {
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::ToggleLayout));
                    }
                    ContentIpcCmd::TogglePin => {
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::TogglePin));
                    }
                    ContentIpcCmd::CycleMaterial => {
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::CycleMaterial));
                    }
                    ContentIpcCmd::StartShown => {
                        if swap_parked(&mut ctxs, &mut app, tab_id, true, &proxy) {
                            sync_content_bounds(&main_window, &app);
                            focus_active_webview(&main_window, &app);
                        }
                    }
                    ContentIpcCmd::GoHome => {
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::GoHome));
                    }
                    ContentIpcCmd::EdgeHit { edge } => {
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::EdgeHit { edge }));
                    }
                    ContentIpcCmd::ResizeWindow { direction } => {
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::ResizeWindow { direction }));
                    }
                    ContentIpcCmd::DragWindow => {
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::DragWindow));
                    }
                    ContentIpcCmd::Maximize => {
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::Maximize));
                    }
                    ContentIpcCmd::RequestWebStyle { host } => {
                        let css = page_css(&app, &host);
                        if let Ok(json_css) = serde_json::to_string(&css) {
                            let script = format!(
                                "window.__qrkApplyWebCss && window.__qrkApplyWebCss({json_css});"
                            );
                            if let Some(wv) = app
                                .tabs
                                .iter()
                                .find(|t| t.id == tab_id)
                                .and_then(|t| t.webview.as_ref())
                            {
                                let _ = wv.evaluate_script(&script);
                            }
                        }
                    }
                    ContentIpcCmd::LoginForm => {
                        // Rust decides by the sending document's URL (tab.url already holds where it is going)
                        if let Some(tab) = app.tabs.iter().find(|t| t.id == tab_id) {
                            let mut matches: Vec<&passwords::Credential> = app
                                .passwords
                                .iter()
                                .filter(|c| passwords::origin_matches(&c.origin, &src))
                                .collect();
                            matches.sort_by(|a, b| b.last_used.cmp(&a.last_used));
                            if let (Some(wv), Some(c)) = (tab.webview.as_ref(), matches.first()) {
                                let _ = wv.evaluate_script(&passwords::fill_script(&c.username, &c.password, false, &src));
                                if matches.len() > 1 {
                                    let token = passwords::token();
                                    let users: Vec<&str> = matches.iter().map(|c| c.username.as_str()).collect();
                                    let args = serde_json::to_string(&(&token, users)).unwrap_or_default();
                                    let _ = wv.evaluate_script(&format!(
                                        "window.__qrkPwChoose && window.__qrkPwChoose(...{args});"
                                    ));
                                    app.pw_prompt = Some(PwPrompt { token, tab_id });
                                }
                            }
                        }
                    }
                    ContentIpcCmd::LoginSubmit { username, password } => {
                        let tab = app.tabs.iter().find(|t| t.id == tab_id);
                        let origin = tab.filter(|t| !t.private).and_then(|_| passwords::origin_of(&src));
                        if let (Some(_), Some(origin)) = (tab, origin) {
                            let site = features::site_of(&src);
                            let same_site: Vec<&passwords::Credential> = app
                                .passwords
                                .iter()
                                .filter(|c| passwords::origin_matches(&c.origin, &src))
                                .collect();
                            // Empty username (2-step logins): treat as the only account of the site
                            let existing = same_site.iter().find(|c| c.username == username).or_else(|| {
                                (username.is_empty() && same_site.len() == 1).then(|| &same_site[0])
                            });
                            let skip = !app.pw_offer
                                || password.is_empty()
                                || password.len() > 1024
                                || app.pw_never.contains(&site)
                                || existing.is_some_and(|c| c.password == password);
                            if !skip {
                                let update = existing.is_some();
                                let username = existing.map(|c| c.username.clone()).unwrap_or(username);
                                let token = passwords::token();
                                pw_card = open_pw_card(elwt, &main_window, &mut web_context, &proxy, update, token, origin, username, password);
                            }
                        }
                    }
                    ContentIpcCmd::PwAnswer { token, action } => {
                        let valid = app.pw_prompt.as_ref().is_some_and(|p| p.token == token && p.tab_id == tab_id);
                        if let Some(user) = action.strip_prefix("fill:").filter(|_| valid) {
                            app.pw_prompt = None;
                            if let Some(c) = app
                                .passwords
                                .iter_mut()
                                .find(|c| c.username == user && passwords::origin_matches(&c.origin, &src))
                            {
                                c.last_used = unix_now();
                                let js = passwords::fill_script(&c.username, &c.password, true, &src);
                                if let Some(wv) = app.tabs.iter().find(|t| t.id == tab_id).and_then(|t| t.webview.as_ref()) {
                                    let _ = wv.evaluate_script(&js);
                                }
                                save_passwords(&mut app);
                            }
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                    ContentIpcCmd::CopyCleanLink => {
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::CopyCleanLink));
                    }
                    ContentIpcCmd::OpenBackground { url, key } => {
                        if key == gesture_key() && (url.starts_with("http://") || url.starts_with("https://")) {
                            let url = features::clean_url(&url);
                            let private = app
                                .tabs
                                .iter()
                                .find(|t| t.id == tab_id)
                                .is_some_and(|t| t.private);
                            let pos = child_pos(&app.tabs, tab_id).unwrap_or(app.tabs.len());
                            let group = app.tabs.iter().find(|t| t.id == tab_id).and_then(|t| t.group);
                            let ws = app.tabs.iter().find(|t| t.id == tab_id).map(|t| t.ws).unwrap_or(1);
                            let id = app.next_id;
                            app.next_id += 1;
                            set_tab_ws(id, ws);
                            // Created hidden so it loads in the background right away
                            let rect = full_content_rect(&main_window, &app);
                            let opts = app.tab_opts(app.default_zoom, private);
                            let wv = create_tab_webview_vis(
                                &main_window,
                                &mut ctxs,
                                id,
                                &url,
                                rect,
                                opts,
                                false,
                                proxy.clone(),
                            );
                            let title = features::host_of(&url);
                            app.tabs.insert(pos, Tab::new(id, title, url, app.default_zoom, private, Some(wv), Some(tab_id), group, ws));
                            sync_content_bounds(&main_window, &app);
                            app.sync_shared_prefs();
                            save_settings(&app);
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                    ContentIpcCmd::SetQuickLinks { links } => {
                        // Any page can post IPC: only the start page may edit the links
                        if app.tabs.iter().any(|t| t.id == tab_id && t.url == "qrk://start") {
                            app.quick_links = clean_quick_links(links);
                            save_settings(&app);
                            broadcast_quick_links(&app);
                        }
                    }
                    ContentIpcCmd::Painted => {
                        if tab_id == app.active_id {
                            TAB_PAINTED.store(true, std::sync::atomic::Ordering::Relaxed);
                            try_reveal(&main_window, &ui_window, &mut app, &proxy);
                            if UI_READY.load(std::sync::atomic::Ordering::Relaxed) {
                                release_opaque(&main_window, &app);
                            }
                        }
                        if let Some(tab) = app.tabs.iter().find(|t| t.id == tab_id) {
                            if let Some(wv) = &tab.webview {
                                if tab.url == "qrk://start" {
                                    push_quick_links(wv, &app.quick_links);
                                }
                                if app.material != MaterialMode::Matte && (app.web_transparency || tab.url == "qrk://start") {
                                    let _ = wv.set_background_color((0, 0, 0, 0));
                                } else if tab.url.starts_with("http") {
                                    // like any browser: a page that sets no background is white, not the theme colour
                                    let _ = wv.set_background_color((255, 255, 255, 255));
                                }
                            }
                        }
                    }
                    ContentIpcCmd::PageLang { lang } => {
                        if lang.len() <= 12 && lang.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
                            if let Some(tab) = app.tabs.iter_mut().find(|t| t.id == tab_id) {
                                if tab.page_lang != lang {
                                    tab.page_lang = lang;
                                    if tab_id == app.active_id {
                                        push_ui_state(&ui_webview, &app);
                                    }
                                }
                            }
                        }
                    }
                    ContentIpcCmd::PageText { text } => {
                        let text: String = text.chars().take(20_000).collect();
                        if let Some(tab) = app.tabs.iter_mut().find(|t| t.id == tab_id && same_target(&t.url, &src)) {
                            tab.page_text = text.to_lowercase();
                            if !tab.private && tab.url.starts_with("http") {
                                if let Some(idx) = app.page_index.clone() {
                                    let (url, title) = (tab.url.clone(), tab.title.clone());
                                    std::thread::spawn(move || idx.upsert(&url, &title, &text));
                                }
                            }
                        }
                    }
                },
                UserEvent::DownloadStarted {
                    native_key,
                    name,
                    path,
                    url,
                } => {
                    let id = app.next_dl_id;
                    app.next_dl_id += 1;
                    if native_key != 0 {
                        app.native_dl_map.insert(native_key, id);
                    }
                    app.downloads.insert(
                        0,
                        DownloadItem {
                            id,
                            name,
                            path,
                            url,
                            status: "downloading".into(),
                            downloaded: 0,
                            total: 0,
                            speed_bps: 0,
                            connections: 1,
                            is_torrent: false,
                            error: String::new(),
                            dock_hidden: false,
                        },
                    );
                    trim_downloads(&mut app.downloads);
                    save_downloads(&app.downloads);
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::PeekBar));
                    push_ui_state(&ui_webview, &app);
                }
                UserEvent::DownloadCompleted {
                    native_key,
                    url,
                    path,
                    ok,
                } => {
                    let mapped_id = (native_key != 0)
                        .then(|| app.native_dl_map.remove(&native_key))
                        .flatten();
                    // native_key 0 = the WebView2 download Qrk itself cancelled to run it accelerated: not a failure
                    if native_key == 0 && !ok {
                        return;
                    }
                    let mut saved_path = path;
                    let found = if let Some(did) = mapped_id {
                        app.downloads.iter_mut().find(|d| d.id == did)
                    } else {
                        app.downloads.iter_mut().find(|d| d.url == url)
                    };
                    if !ok && found.as_ref().is_some_and(|i| i.status == "paused") {
                        return;
                    }
                    let mut completed_id = None;
                    if let Some(item) = found {
                        completed_id = Some(item.id);
                        if saved_path.is_none() && !item.path.is_empty() {
                            saved_path = Some(PathBuf::from(&item.path));
                        }
                        item.status = if ok { "done".into() } else { "failed".into() };
                    }
                    if ok && app.dl_wave {
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::PeekBar));
                    }
                    if ok {
                        if let Some(p) = saved_path {
                            if torrent::looks_like_torrent_file(&p) {
                                if let Some(cid) = completed_id {
                                    app.downloads.retain(|d| d.id != cid);
                                } else {
                                    app.downloads.retain(|d| d.url != url);
                                }
                                let _ = proxy.send_event(UserEvent::StartDownloadFromTab {
                                    tab_id: None,
                                    url: p.to_string_lossy().into_owned(),
                                });
                            }
                        }
                    }
                    save_downloads(&app.downloads);
                    push_ui_state(&ui_webview, &app);
                }
                UserEvent::AccelProgress {
                    id,
                    name,
                    downloaded,
                    total,
                    speed_bps,
                    connections,
                } => {
                    if let Some(item) = app.downloads.iter_mut().find(|d| d.id == id) {
                        if let Some(n) = name {
                            if !n.trim().is_empty() {
                                item.name = n;
                            }
                        }
                        item.downloaded = downloaded;
                        item.total = total;
                        if item.status == "paused" {
                            item.speed_bps = 0;
                        } else {
                            item.speed_bps = speed_bps;
                        }
                        item.connections = connections;
                    }
                    push_downloads_fast(&ui_webview, &app.downloads);
                }
                UserEvent::NativeProgress { url, downloaded, total, speed_bps, failed } => {
                    if let Some(item) = app.downloads.iter_mut().find(|d| d.url == url && !d.is_torrent) {
                        item.downloaded = downloaded;
                        item.total = total;
                        item.speed_bps = if item.status == "paused" { 0 } else { speed_bps };
                        if failed {
                            item.status = "failed".into();
                            save_downloads(&app.downloads);
                            push_ui_state(&ui_webview, &app);
                        } else {
                            push_downloads_fast(&ui_webview, &app.downloads);
                        }
                    }
                }
                UserEvent::AccelDone { id, ok, error } => {
                    if let Some(item) = app.downloads.iter_mut().find(|d| d.id == id) {
                        item.status = if ok { "done".into() } else { "failed".into() };
                        item.speed_bps = 0;
                        item.error = error.unwrap_or_default();
                        app.status_notice = if ok {
                            format!("Completada: {}", item.name)
                        } else if !item.error.is_empty() {
                            format!("Error en {}: {}", item.name, item.error)
                        } else {
                            format!("Error en descarga: {}", item.name)
                        };
                    }
                    save_downloads(&app.downloads);
                    if ok && app.dl_wave {
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::PeekBar));
                    }
                    push_ui_state(&ui_webview, &app);
                }
                UserEvent::PickedDownloadDir(dir) => {
                    app.download_dir = dir;
                    app.sync_shared_prefs();
                    app.status_notice = "Carpeta de descargas actualizada".into();
                    save_settings(&app);
                    push_ui_state(&ui_webview, &app);
                }
                UserEvent::PickedTorrentFile(file_path) => {
                    let _ = proxy.send_event(UserEvent::StartDownloadFromTab {
                        tab_id: None,
                        url: file_path,
                    });
                }
                UserEvent::PwUnlocked(ok) => {
                    app.pw_unlocking = false;
                    let then = app.pw_after_unlock.take();
                    if ok {
                        app.pw_unlocked_until = unix_now() + PW_UNLOCK_SECS;
                        if let Some(cmd) = then.and_then(|v| serde_json::from_value::<IpcCmd>(v).ok()) {
                            let _ = proxy.send_event(UserEvent::Ipc(cmd));
                        }
                    } else {
                        app.status_notice = "Verificación cancelada".into();
                    }
                    push_ui_state(&ui_webview, &app);
                }
                UserEvent::ImportedBrowserData(res) => {
                    let folders: HashMap<String, Vec<String>> =
                        res.bookmarks.iter().map(|e| (e.url.clone(), e.folder.clone())).collect();
                    let (bm_new, bm_upd) = upsert_imported(
                        &mut app.bookmarks,
                        res.bookmarks,
                        |b| (&b.url, &mut b.title),
                        |e| Bookmark { title: e.title, url: e.url, folder: e.folder },
                    );
                    // Re-import also moves known bookmarks into their current folder
                    for b in app.bookmarks.iter_mut() {
                        if let Some(f) = folders.get(&b.url) {
                            b.folder = f.clone();
                        }
                    }
                    let (h_new, h_upd) = upsert_imported(
                        &mut app.history,
                        res.history,
                        |h| (&h.url, &mut h.title),
                        |e| HistoryEntry { title: e.title, url: e.url },
                    );
                    app.history.truncate(400);
                    save_settings(&app);
                    save_history(&app.history);
                    app.status_notice = format!(
                        "Importado de {}: favoritos +{} nuevos / {} actualizados, historial +{} / {}",
                        res.browser_name, bm_new, bm_upd, h_new, h_upd
                    );
                    if let Some(err) = &res.password_error {
                        app.status_notice += &format!(" · contraseñas: {err}");
                    } else if !res.passwords.is_empty() {
                        let (p_new, p_upd) = passwords::upsert(&mut app.passwords, res.passwords);
                        let saved = passwords_path().is_some_and(|p| passwords::save(&p, &app.passwords));
                        app.status_notice += &if saved {
                            format!(" · contraseñas: {} guardadas ({p_new} nuevas, {p_upd} actualizadas)", app.passwords.len())
                        } else {
                            " · contraseñas: no se pudieron guardar".to_string()
                        };
                    }
                    push_ui_state(&ui_webview, &app);
                }
                UserEvent::StartDownloadFromTab { tab_id, url } => {
                    let clean_url = url.trim().to_string();
                    if clean_url.to_ascii_lowercase().contains("permanently-removed.invalid") {
                        return;
                    }
                    let page_url = tab_id
                        .and_then(|id| app.tabs.iter().find(|t| t.id == id))
                        .map(|t| t.url.clone())
                        .unwrap_or_default();
                    if let Some(store_target) =
                        extensions::detect_extension_download(&clean_url, "", &page_url)
                    {
                        let _ = proxy.send_event(UserEvent::ConfirmExtension(store_target));
                        return;
                    }
                    let dir = if app.download_dir.trim().is_empty() {
                        default_downloads_dir()
                    } else {
                        PathBuf::from(&app.download_dir)
                    };
                    let _ = std::fs::create_dir_all(&dir);

                    if torrent::is_torrent_source(&clean_url) {
                        let id = app.next_dl_id;
                        app.next_dl_id += 1;
                        let init_name = torrent::infer_torrent_name(&clean_url);
                        app.downloads.insert(
                            0,
                            DownloadItem {
                                id,
                                name: init_name,
                                path: dir.to_string_lossy().into_owned(),
                                url: clean_url.clone(),
                                status: "downloading".into(),
                                downloaded: 0,
                                total: 0,
                                speed_bps: 0,
                                connections: 0,
                                is_torrent: true,
                                error: String::new(),
                                dock_hidden: false,
                            },
                        );
                        trim_downloads(&mut app.downloads);
                        save_downloads(&app.downloads);
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::PeekBar));
                        app.status_notice = "Torrent iniciado en Descargas (Ctrl+J)".into();
                        push_ui_state(&ui_webview, &app);

                        let p_prog = proxy.clone();
                        let p_done = proxy.clone();
                        torrent::start_torrent(
                            id,
                            clean_url,
                            dir,
                            move |pr| {
                                let _ = p_prog.send_event(UserEvent::AccelProgress {
                                    id: pr.id,
                                    name: pr.name,
                                    downloaded: pr.downloaded,
                                    total: pr.total,
                                    speed_bps: pr.speed_bps,
                                    connections: pr.peers,
                                });
                            },
                            move |done_id, ok, err| {
                                let _ = p_done.send_event(UserEvent::AccelDone {
                                    id: done_id,
                                    ok,
                                    error: err,
                                });
                            },
                        );
                    } else if clean_url.starts_with("http://") || clean_url.starts_with("https://")
                    {
                        let auth = extract_download_auth(&app, tab_id, &clean_url);
                        let fname = DL_NAMES.lock().ok()
                            .and_then(|mut l| l.iter().position(|(u, _)| *u == clean_url).map(|i| l.remove(i).1))
                            .unwrap_or_else(|| downloader::infer_filename(&clean_url));
                        let target = downloader::unique_target_path(&dir, &fname);
                        let final_name = target
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or(fname);
                        let id = app.next_dl_id;
                        app.next_dl_id += 1;
                        let conns = app.download_connections;
                        app.downloads.insert(
                            0,
                            DownloadItem {
                                id,
                                name: final_name,
                                path: target.to_string_lossy().into_owned(),
                                url: clean_url.clone(),
                                status: "downloading".into(),
                                downloaded: 0,
                                total: 0,
                                speed_bps: 0,
                                connections: conns,
                                is_torrent: false,
                                error: String::new(),
                                dock_hidden: false,
                            },
                        );
                        trim_downloads(&mut app.downloads);
                        save_downloads(&app.downloads);
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::PeekBar));
                        push_ui_state(&ui_webview, &app);

                        let p = proxy.clone();
                        std::thread::spawn(move || {
                            let p_prog = p.clone();
                            let res = downloader::download_accelerated(
                                id,
                                clean_url,
                                target,
                                conns,
                                auth,
                                move |pr| {
                                    let _ = p_prog.send_event(UserEvent::AccelProgress {
                                        id: pr.id,
                                        name: None,
                                        downloaded: pr.downloaded,
                                        total: pr.total,
                                        speed_bps: pr.speed_bps,
                                        connections: pr.connections,
                                    });
                                },
                            );
                            let _ = p.send_event(UserEvent::AccelDone {
                                id,
                                ok: res.is_ok(),
                                error: res.err(),
                            });
                        });
                    }
                }
                UserEvent::Ipc(cmd) => match cmd {
                    IpcCmd::Ready => {
                            LAST_UI_JSON.with(|l| l.borrow_mut().clear());
                        push_ui_state(&ui_webview, &app);
                        // Hidden bar: show it for 1 s at startup, then hide it again.
                        static PEEKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                        if !app.pinned && app.overlay == OverlayState::Hidden && !PEEKED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                            app.overlay = OverlayState::BarOpen;
                            sync_overlay(&main_window, &ui_window, &mut app, &proxy, true);
                            let p = proxy.clone();
                            std::thread::spawn(move || {
                                std::thread::sleep(std::time::Duration::from_secs(1));
                                let _ = p.send_event(UserEvent::Ipc(IpcCmd::CloseBar));
                            });
                        }
                    }
                    IpcCmd::EdgeOvershoot { edge } => {
                        // The pointer shot past the bar's edge and out of the window: show the bar for a second to let it come back
                        let wants = edge == match (app.layout, app.bar_flip) {
                            (LayoutMode::Sidebar, false) => "left",
                            (LayoutMode::Sidebar, true) => "right",
                            (LayoutMode::Topbar, false) => "top",
                            (LayoutMode::Topbar, true) => "bottom",
                        };
                        if wants && !app.pinned && matches!(app.overlay, OverlayState::Hidden | OverlayState::BarOpen) {
                            BAR_HOLD_UNTIL.store(unix_ms() + 1000, Ordering::Relaxed);
                            if app.overlay == OverlayState::Hidden {
                                app.overlay = OverlayState::BarOpen;
                                sync_overlay(&main_window, &ui_window, &mut app, &proxy, true);
                            }
                            let p = proxy.clone();
                            std::thread::spawn(move || {
                                std::thread::sleep(std::time::Duration::from_millis(1050));
                                let _ = p.send_event(UserEvent::Ipc(IpcCmd::CloseBar));
                            });
                        }
                    }
                    IpcCmd::EdgeHit { edge } => {
                        let matches = edge == match (app.layout, app.bar_flip) {
                            (LayoutMode::Sidebar, false) => "left",
                            (LayoutMode::Sidebar, true) => "right",
                            (LayoutMode::Topbar, false) => "top",
                            (LayoutMode::Topbar, true) => "bottom",
                        };
                        if matches && !app.pinned && app.overlay == OverlayState::Hidden {
                            app.overlay = OverlayState::BarOpen;
                            sync_overlay(&main_window, &ui_window, &mut app, &proxy, true);
                        }
                    }
                    IpcCmd::PeekBar => {
                        // A download started: a hidden bar comes out so its button can show it, then goes back
                        if !app.pinned && app.overlay == OverlayState::Hidden {
                            app.overlay = OverlayState::BarOpen;
                            sync_overlay(&main_window, &ui_window, &mut app, &proxy, true);
                            let p = proxy.clone();
                            std::thread::spawn(move || {
                                std::thread::sleep(std::time::Duration::from_millis(3500));
                                let _ = p.send_event(UserEvent::Ipc(IpcCmd::CloseBar));
                            });
                        }
                    }
                    IpcCmd::CloseBar => {
                        if unix_ms() < BAR_HOLD_UNTIL.load(Ordering::Relaxed) {
                            return;
                        }
                        bar_menu.hide();
                        // never hide from under the pointer, whatever the page's mouse events said
                        if !app.pinned && app.overlay == OverlayState::BarOpen && !pointer_over(&ui_window) {
                            app.overlay = OverlayState::Hidden;
                            sync_overlay(&main_window, &ui_window, &mut app, &proxy, true);
                        }
                    }
                    IpcCmd::FocusPage => {
                        if !matches!(
                            app.overlay,
                            OverlayState::PaletteOpen
                                | OverlayState::SettingsOpen
                                | OverlayState::BarInput
                        ) {
                            focus_active_webview(&main_window, &app);
                        }
                    }
                    IpcCmd::OpenInlineNewTab => {
                        app.overlay = OverlayState::BarInput;
                        sync_overlay(&main_window, &ui_window, &mut app, &proxy, false);
                        ui_window.set_focus();
                        let _ = ui_webview.focus();
                    }
                    IpcCmd::RefocusBar => {
                        // Something took the focus while the user was typing in the new-tab box
                        if app.overlay == OverlayState::BarInput {
                            ui_window.set_focus();
                            let _ = ui_webview.focus();
                        }
                    }
                    IpcCmd::CloseInlineNewTab => {
                        if app.overlay == OverlayState::BarInput {
                            // done typing with the pointer still on the bar: it stays, leaving it hides it
                            app.overlay = if !app.pinned && pointer_over(&ui_window) { OverlayState::BarOpen } else { OverlayState::Hidden };
                            sync_overlay(&main_window, &ui_window, &mut app, &proxy, false);
                            focus_active_webview(&main_window, &app);
                        }
                    }
                    IpcCmd::BarMenu { rect, html, vars, focus } => {
                        match rect.filter(|r| r.iter().all(|v| v.is_finite() && v.abs() < 10000.0)) {
                            Some(r) => bar_menu.show(elwt, &ui_window, &mut web_context, &app, &proxy, r, &html, &vars, focus),
                            None => {
                                let had_focus = bar_menu.has_focus();
                                bar_menu.hide();
                                if had_focus {
                                    focus_active_webview(&main_window, &app);
                                }
                            }
                        }
                    }
                    IpcCmd::OpenPalette => {
                        app.overlay = OverlayState::PaletteOpen;
                        sync_overlay(&main_window, &ui_window, &mut app, &proxy, false);
                        ui_window.set_focus();
                    }
                    IpcCmd::ClosePalette => {
                        app.overlay = OverlayState::Hidden;
                        sync_overlay(&main_window, &ui_window, &mut app, &proxy, false);
                        focus_active_webview(&main_window, &app);
                    }
                    IpcCmd::SettingsHeight { h } => {
                        if h.is_finite() && h > 0.0 && app.overlay == OverlayState::SettingsOpen {
                            let h = h.clamp(120.0, 4000.0);
                            let changed = {
                                let mut cur = SETTINGS_H.lock().unwrap();
                                let c = (*cur - h).abs() > 1.0;
                                *cur = h;
                                c
                            };
                            #[cfg(target_os = "windows")]
                            {
                                let first = !SETTINGS_READY.swap(true, std::sync::atomic::Ordering::Relaxed);
                                if changed || first {
                                    place_settings_win(&main_window, &app);
                                }
                                if first {
                                    SETTINGS_WIN.with(|s| {
                                        if let Some((_, win)) = s.borrow().as_ref() {
                                            win.set_focus();
                                        }
                                    });
                                }
                            }
                            let _ = changed;
                        }
                    }
                    IpcCmd::UiRendered => {
                        if !UI_RENDERED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                            // a page that never paints (PDF, error page) must not keep the window hidden
                            let p = proxy.clone();
                            std::thread::spawn(move || {
                                std::thread::sleep(Duration::from_millis(2500));
                                REVEAL_FORCE.store(true, std::sync::atomic::Ordering::Relaxed);
                                let _ = p.send_event(UserEvent::Ipc(IpcCmd::UiRendered));
                                std::thread::sleep(Duration::from_millis(6000));
                                RELEASE_FORCE.store(true, std::sync::atomic::Ordering::Relaxed);
                                let _ = p.send_event(UserEvent::Ipc(IpcCmd::UiRendered));
                            });
                        }
                        try_reveal(&main_window, &ui_window, &mut app, &proxy);
                        if UI_READY.load(std::sync::atomic::Ordering::Relaxed) {
                            release_opaque(&main_window, &app);
                        }
                    }
                    IpcCmd::OpenSettingsPane { pane } => {
                        #[cfg(target_os = "windows")]
                        {
                            close_ext_popup(&mut ext_popup);
                            bar_menu.hide();
                            app.overlay = OverlayState::SettingsOpen;
                            sync_overlay(&main_window, &ui_window, &mut app, &proxy, false);
                            open_settings_win(elwt, &main_window, &mut web_context, &app, &proxy, &pane);
                            LAST_UI_JSON.with(|l| l.borrow_mut().clear());
                            push_ui_state(&ui_webview, &app);
                        }
                        #[cfg(not(target_os = "windows"))]
                        let _ = pane;
                    }
                    IpcCmd::OpenSettings => {
                        close_ext_popup(&mut ext_popup);
                        app.overlay = OverlayState::SettingsOpen;
                        sync_overlay(&main_window, &ui_window, &mut app, &proxy, false);
                        ui_window.set_focus();
                    }
                    IpcCmd::CloseSettings => {
                        app.overlay = OverlayState::Hidden;
                        sync_overlay(&main_window, &ui_window, &mut app, &proxy, false);
                        push_ui_state(&ui_webview, &app);
                        focus_active_webview(&main_window, &app);
                    }
                    IpcCmd::HotkeyPalette { new_tab } => {
                        if new_tab && app.newtab_start {
                            let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::NewTab { input: "qrk://start".into() }));
                        } else if new_tab {
                            app.overlay = OverlayState::BarInput;
                            sync_overlay(&main_window, &ui_window, &mut app, &proxy, false);
                            ui_window.set_focus();
                            let _ = ui_webview.focus();
                            let _ = ui_webview.evaluate_script(
                                "window.__qrkOpenInlineNewTab && window.__qrkOpenInlineNewTab();",
                            );
                        } else {
                            app.overlay = OverlayState::PaletteOpen;
                            sync_overlay(&main_window, &ui_window, &mut app, &proxy, false);
                            ui_window.set_focus();
                            let _ = ui_webview.evaluate_script("window.__qrkOpenPalette(false);");
                        }
                    }
                    IpcCmd::HotkeySettingsPane { pane } => {
                        #[cfg(target_os = "windows")]
                        {
                            let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::OpenSettingsPane { pane }));
                        }
                        #[cfg(not(target_os = "windows"))]
                        {
                        app.overlay = OverlayState::SettingsOpen;
                        sync_overlay(&main_window, &ui_window, &mut app, &proxy, false);
                        ui_window.set_focus();
                        let safe = match pane.as_str() {
                            "appearance" => "appearance",
                            "privacy" => "privacy",
                            "extensions" => "extensions",
                            "history" => "history",
                            "downloads" => "downloads",
                            _ => "general",
                        };
                        let _ = ui_webview
                            .evaluate_script(&format!("window.__qrkOpenSettings('{safe}');"));
                        }
                    }
                    IpcCmd::HotkeyCloseTab => {
                        let id = app.active_id;
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::CloseTab { id }));
                    }
                    // a compact window was sized for the old position: expand first, then move the bar
                    IpcCmd::SetBarPos { pos } if app.compact => {
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::ToggleCompact));
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::SetBarPos { pos }));
                    }
                    IpcCmd::ToggleLayout if app.compact => {
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::ToggleCompact));
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::ToggleLayout));
                    }
                    IpcCmd::SetBarPos { pos } => {
                        close_ext_popup(&mut ext_popup);
                        bar_menu.hide();
                        (app.layout, app.bar_flip) = match pos.as_str() {
                            "topbar" => (LayoutMode::Topbar, false),
                            "bottom" => (LayoutMode::Topbar, true),
                            "right" => (LayoutMode::Sidebar, true),
                            _ => (LayoutMode::Sidebar, false),
                        };
                        save_settings(&app);
                        sync_content_bounds(&main_window, &app);
                        sync_overlay(&main_window, &ui_window, &mut app, &proxy, false);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::ToggleLayout => {
                        close_ext_popup(&mut ext_popup);
                        bar_menu.hide();
                        app.layout = match app.layout {
                            LayoutMode::Sidebar => LayoutMode::Topbar,
                            LayoutMode::Topbar => LayoutMode::Sidebar,
                        };
                        save_settings(&app);
                        sync_content_bounds(&main_window, &app);
                        sync_overlay(&main_window, &ui_window, &mut app, &proxy, false);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::ToggleCompact => {
                        if app.compact {
                            app.compact = false;
                            app.compact_refresh = true;
                            // show the views first (bounds still full size, clipped by the small window), grow the window after
                            sync_content_bounds(&main_window, &app);
                            let _ = main_window.set_min_inner_size(Some(tao::dpi::LogicalSize::new(480.0, 360.0)));
                            if let Some((size, max, pinned)) = app.compact_prev.take() {
                                app.pinned = pinned;
                                resize_keep_bar(&main_window, &app, size);
                                if max { main_window.set_maximized(true); }
                            }
                            let p = proxy.clone();
                            std::thread::spawn(move || { std::thread::sleep(std::time::Duration::from_millis(250)); let _ = p.send_event(UserEvent::Ipc(IpcCmd::CompactRefresh)); });
                        } else {
                            let max = main_window.is_maximized();
                            if max { main_window.set_maximized(false); }
                            let size = main_window.inner_size();
                            let s = main_window.scale_factor();
                            app.compact_prev = Some((size, max, app.pinned));
                            app.compact = true;
                            app.pinned = true;
                            if app.layout == LayoutMode::Sidebar {
                                let _ = main_window.set_min_inner_size(Some(tao::dpi::LogicalSize::new(sidebar_w(), 120.0)));
                                resize_keep_bar(&main_window, &app, tao::dpi::PhysicalSize::new((sidebar_w() * s) as u32, size.height));
                            } else {
                                let _ = main_window.set_min_inner_size(Some(tao::dpi::LogicalSize::new(200.0, TOPBAR_HEIGHT)));
                                resize_keep_bar(&main_window, &app, tao::dpi::PhysicalSize::new(size.width, (TOPBAR_HEIGHT * s).round() as u32));
                            }
                        }
                        sync_content_bounds(&main_window, &app);
                        sync_overlay(&main_window, &ui_window, &mut app, &proxy, false);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::CompactRefresh => {
                        sync_content_bounds(&main_window, &app);
                        // nudge the active view: a view shown while the window was still small does not repaint at the new size by itself
                        if let Some(wv) = app.active_tab().and_then(|t| t.webview.as_ref()) {
                            let r = full_content_rect(&main_window, &app);
                            let (x, y, w, h) = content_area(&main_window, &app);
                            let _ = (r, wv.set_bounds(logical_rect(x, y, (w - 1.0).max(1.0), h)));
                            let _ = wv.set_bounds(full_content_rect(&main_window, &app));
                            // the old frame stays stale after being hidden: make the page paint again
                            let _ = wv.evaluate_script("(() => { const d = document.documentElement; d.style.visibility = 'hidden'; void d.offsetHeight; requestAnimationFrame(() => { d.style.visibility = ''; }); })()");
                        }
                    }
                    IpcCmd::MediaToggle { id } => {
                        if let Some(wv) = app.tabs.iter().find(|t| t.id == id).and_then(|t| t.webview.as_ref()) {
                            let _ = wv.evaluate_script("(() => { const m = [...document.querySelectorAll('video,audio')]; const p = m.filter(x => !x.paused); if (p.length) p.forEach(x => x.pause()); else if (m[0]) m[0].play(); })()");
                        }
                    }
                    IpcCmd::CompactHeight { h } => {
                        if let Some((prev, _, _)) = app.compact_prev.filter(|_| app.compact && app.layout == LayoutMode::Sidebar) {
                            let s = main_window.scale_factor();
                            let hp = ((h * s) as u32).clamp((120.0 * s) as u32, prev.height.max(1));
                            main_window.set_inner_size(tao::dpi::PhysicalSize::new((sidebar_w() * s) as u32, hp));
                        }
                    }
                    IpcCmd::CompactWidth { w } => {
                        if let Some((prev, _, _)) = app.compact_prev.filter(|_| app.compact && app.layout == LayoutMode::Topbar) {
                            let s = main_window.scale_factor();
                            let wp = ((w * s) as u32).clamp((200.0 * s) as u32, prev.width.max(1));
                            main_window.set_inner_size(tao::dpi::PhysicalSize::new(wp, (TOPBAR_HEIGHT * s).round() as u32));
                        }
                    }
                    IpcCmd::TogglePin => {
                        app.pinned = !app.pinned;
                        if app.overlay != OverlayState::SettingsOpen {
                            app.overlay = if app.pinned {
                                OverlayState::Hidden
                            } else {
                                OverlayState::BarOpen
                            };
                        }
                        save_settings(&app);
                        sync_content_bounds(&main_window, &app);
                        sync_overlay(&main_window, &ui_window, &mut app, &proxy, false);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetMaterial { material } => {
                        app.material = MaterialMode::from_str(&material);
                        #[cfg(target_os = "windows")]
                        apply_main_backdrop(&main_window, app.material, app.web_transparency);
                        save_settings(&app);
                        sync_overlay(&main_window, &ui_window, &mut app, &proxy, false);
                        sync_tab_prefs(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::CycleMaterial => {
                        app.material = app.material.next();
                        #[cfg(target_os = "windows")]
                        apply_main_backdrop(&main_window, app.material, app.web_transparency);
                        save_settings(&app);
                        sync_overlay(&main_window, &ui_window, &mut app, &proxy, false);
                        sync_tab_prefs(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetWebTransparency { enabled } => {
                        app.web_transparency = enabled;
                        #[cfg(target_os = "windows")]
                        apply_main_backdrop(&main_window, app.material, app.web_transparency);
                        save_settings(&app);
                        sync_tab_prefs(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetForceWebTransparency { enabled } => {
                        app.force_web_transparency = enabled;
                        save_settings(&app);
                        sync_tab_prefs(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::RequestWebStyle { host } => {
                        let css = page_css(&app, &host);
                        if let Ok(json_css) = serde_json::to_string(&css) {
                            let script = format!(
                                "window.__qrkApplyWebCss && window.__qrkApplyWebCss({json_css});"
                            );
                            if let Some(tab) = app.active_tab() {
                                if let Some(wv) = &tab.webview {
                                    let _ = wv.evaluate_script(&script);
                                }
                            }
                        }
                    }
                    IpcCmd::SetTheme { theme } => {
                        app.theme = ThemePref::from_str(&theme);
                        save_settings(&app);
                        sync_theme_everywhere(&main_window, &ui_window, &mut app, &proxy);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetDarkShade { shade } => {
                        app.dark_shade = DarkShade::from_str(&shade);
                        save_settings(&app);
                        sync_theme_everywhere(&main_window, &ui_window, &mut app, &proxy);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetTopDrag { enabled } => {
                        app.top_drag = enabled;
                        save_settings(&app);
                        sync_tab_prefs(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetDlWave { enabled } => {
                        app.dl_wave = enabled;
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetAutoUpdate { enabled } => {
                        updater::set_auto(enabled);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::CheckUpdate => {
                        let p = proxy.clone();
                        updater::check_now(move || { let _ = p.send_event(UserEvent::UpdateChanged); });
                    }
                    IpcCmd::DownloadUpdate => {
                        let p = proxy.clone();
                        updater::download_now(move || { let _ = p.send_event(UserEvent::UpdateChanged); });
                    }
                    IpcCmd::ApplyUpdate => {
                        if updater::apply().is_ok() {
                            close_ext_popup(&mut ext_popup);
                            ctxs.warm = None;
                            if !app.compact { app.window = capture_window(&main_window, app.window); }
                            hide_for_exit(&main_window, &ui_window);
                            save_settings(&app);
                            save_downloads(&app.downloads);
                            *control_flow = ControlFlow::Exit;
                        }
                    }
                    IpcCmd::SetDlSound { enabled } => {
                        app.dl_sound = enabled;
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetNewtabStart { enabled } => {
                        app.newtab_start = enabled;
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetWsTint { enabled } => {
                        app.ws_tint = enabled;
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetSearchEngine { engine } => {
                        app.search_engine = SearchEngine::from_str(&engine);
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetHomepage { url } => {
                        let trimmed = url.trim();
                        app.homepage = if trimmed.is_empty() || trimmed == "qrk://start" {
                            "qrk://start".to_string()
                        } else {
                            normalize_url(trimmed, app.search_engine, app.https_only)
                        };
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::AddWorkspace => {
                        let id = app.workspaces.iter().map(|w| w.id).max().unwrap_or(0) + 1;
                        let n = app.workspaces.len();
                        app.workspaces.push(Workspace { id, name: format!("Espacio {}", n + 1), color: GROUP_COLORS[n % GROUP_COLORS.len()].into() });
                        let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::SwitchWorkspace { id }));
                    }
                    IpcCmd::SwitchWorkspace { id } => {
                        if app.workspaces.iter().any(|w| w.id == id) {
                            // Most recently used tab of that workspace, or a fresh start tab
                            let existing = app.tabs.iter().filter(|t| t.ws == id).max_by_key(|t| t.last_active).map(|t| t.id);
                            let tid = existing.unwrap_or_else(|| {
                                let tid = app.next_id;
                                app.next_id += 1;
                                app.tabs.push(Tab::new(tid, "Inicio".into(), "qrk://start".into(), app.default_zoom, false, None, None, None, id));
                                tid
                            });
                            let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::SelectTab { id: tid }));
                        }
                    }
                    IpcCmd::RenameWorkspace { id, name } => {
                        let name: String = name.trim().chars().take(24).collect();
                        if let Some(w) = app.workspaces.iter_mut().find(|w| w.id == id).filter(|_| !name.is_empty()) {
                            w.name = name;
                        }
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::DeleteWorkspace { id } => {
                        if app.workspaces.len() > 1 {
                            app.workspaces.retain(|w| w.id != id);
                            let first = app.workspaces[0].id;
                            // Closing a space closes its tabs (they used to spill into the first space)
                            app.tabs.retain(|t| t.ws != id);
                            if ctxs.warm.as_ref().is_some_and(|w| w.ws == id) {
                                ctxs.warm = None;
                            }
                            ctxs.map.remove(&id);
                            if id == ui_ws {
                                // the bar keeps this folder open: empty it instead of deleting it
                                let _ = ui_webview.clear_all_browsing_data();
                            } else if let Some(d) = ctxs.dir(id) {
                                let _ = std::fs::remove_dir_all(d);
                            }
                            if !app.tabs.iter().any(|t| t.id == app.active_id) {
                                let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::SwitchWorkspace { id: first }));
                            }
                            save_settings(&app);
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                    IpcCmd::MoveToWorkspace { tab, ws } => {
                        if app.workspaces.iter().any(|w| w.id == ws) {
                            if let (Some(idx), Some(end)) = (app.tabs.iter().position(|t| t.id == tab), child_pos(&app.tabs, tab)) {
                                for t in &mut app.tabs[idx..end] {
                                    if t.ws != ws {
                                        t.ws = ws;
                                        t.webview = None; // reloads inside the new workspace's profile
                                    }
                                }
                            }
                            let act = app.active_id;
                            if app.tabs.iter().any(|t| t.id == act && t.webview.is_none()) {
                                let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::SelectTab { id: act }));
                            }
                            save_settings(&app);
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                    IpcCmd::SetWorkspaceColor { id, color } => {
                        let ok = color.len() == 7 && color.starts_with('#') && color[1..].chars().all(|c| c.is_ascii_hexdigit());
                        if let Some(w) = app.workspaces.iter_mut().find(|w| w.id == id).filter(|_| ok) {
                            w.color = color;
                            save_settings(&app);
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                    IpcCmd::SetTranslate { enabled, lang } => {
                        app.translate_ok = enabled;
                        if !lang.is_empty() && lang.len() <= 8 && lang.chars().all(|c| c.is_ascii_alphabetic() || c == '-') {
                            app.translate_lang = lang;
                        }
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetSidebarWidth { w } => {
                        if w.is_finite() {
                            SIDEBAR_W.store(w.round().clamp(120.0, 480.0) as u32, std::sync::atomic::Ordering::Relaxed);
                            sync_overlay(&main_window, &ui_window, &mut app, &proxy, false);
                            sync_content_bounds(&main_window, &app);
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                    IpcCmd::SaveSidebarWidth => save_settings(&app),
                    IpcCmd::TranslatePage => {
                        if !app.translate_ok {
                            app.status_notice = "Activa la traducción en Opciones › General".into();
                            push_ui_state(&ui_webview, &app);
                        } else {
                            let id = app.active_id;
                            if let Some(tab) = app.tabs.iter_mut().find(|t| t.id == id) {
                                if let Some(wv) = &tab.webview {
                                    let _ = wv.evaluate_script(TRANSLATE_JS);
                                    tab.translated = !tab.translated;
                                }
                            }
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                    IpcCmd::SetRestoreSession { enabled } => {
                        app.restore_session = enabled;
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetDefaultZoom { zoom } => {
                        let z = zoom.clamp(0.5, 2.0);
                        app.default_zoom = z;
                        for tab in &mut app.tabs {
                            tab.zoom = z;
                            if let Some(wv) = &tab.webview {
                                let _ = wv.zoom(z);
                            }
                        }
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetBlockTrackers { enabled } => {
                        app.block_trackers = enabled;
                        adblock::set_enabled(enabled);
                        app.sync_shared_prefs();
                        save_settings(&app);
                        sync_tab_prefs(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetYoutubeLite { enabled } => {
                        app.yt_tweaks.lite_mode = enabled;
                        if enabled {
                            app.yt_tweaks.enabled = true;
                        }
                        app.youtube_lite = app.yt_tweaks.lite_active();
                        youtube_lite::apply_tweaks(app.yt_tweaks);
                        ctxs.warm = None;
                        ctxs.schedule_replenish(&proxy, 450);
                        save_settings(&app);
                        sync_tab_prefs(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetYtTweaks { tweaks } => {
                        app.yt_tweaks = tweaks;
                        app.youtube_lite = tweaks.lite_active();
                        youtube_lite::apply_tweaks(tweaks);
                        ctxs.warm = None;
                        ctxs.schedule_replenish(&proxy, 450);
                        save_settings(&app);
                        sync_tab_prefs(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetTurboMode { enabled } => {
                        app.turbo_mode = enabled;
                        ctxs.warm = None;
                        ctxs.schedule_replenish(&proxy, 450);
                        save_settings(&app);
                        sync_tab_prefs(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::Preconnect { input } => {
                        if let Some(origin) = preconnect_origin_for_input(
                            &input,
                            app.search_engine,
                            app.https_only,
                        ) {
                            let active_wv = app.active_tab().and_then(|t| t.webview.as_ref());
                            ctxs.preconnect(cur_ws(&app), &origin, active_wv, &ui_webview);
                        }
                    }
                    IpcCmd::SetDefaultBrowser => {
                        platform::open_default_browser_settings();
                        app.status_notice = "Selecciona Qrk en Aplicaciones predeterminadas de Windows".into();
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetHttpsOnly { enabled } => {
                        app.https_only = enabled;
                        app.sync_shared_prefs();
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetBlockPopups { enabled } => {
                        app.block_popups = enabled;
                        app.sync_shared_prefs();
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetAutoSleep { mins } => {
                        app.auto_sleep_mins = mins;
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetSpaceSleep { mins } => {
                        app.space_sleep_mins = mins;
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetDownloadDir { path } => {
                        let trimmed = path.trim();
                        app.download_dir = if trimmed.is_empty() {
                            default_downloads_dir().to_string_lossy().into_owned()
                        } else {
                            trimmed.to_string()
                        };
                        app.sync_shared_prefs();
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::PickDownloadDir => {
                        let p = proxy.clone();
                        let start_dir = PathBuf::from(&app.download_dir);
                        std::thread::spawn(move || {
                            let mut dlg = rfd::FileDialog::new()
                                .set_title("Elegir carpeta de descargas");
                            if start_dir.exists() {
                                dlg = dlg.set_directory(start_dir);
                            }
                            if let Some(folder) = dlg.pick_folder() {
                                let _ = p.send_event(UserEvent::PickedDownloadDir(
                                    folder.to_string_lossy().into_owned(),
                                ));
                            }
                        });
                    }
                    IpcCmd::SetDownloadConnections { conns } => {
                        app.download_connections = conns.clamp(1, 16);
                        app.sync_shared_prefs();
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::PauseDownload { id } => {
                        if let Some(item) = app.downloads.iter_mut().find(|d| d.id == id) {
                            if item.status == "downloading" {
                                if item.is_torrent {
                                    torrent::pause_torrent(id);
                                } else {
                                    downloader::pause_http(id);
                                    #[cfg(target_os = "windows")]
                                    platform::control_download(&item.url, platform::DownloadAction::Pause);
                                }
                                item.status = "paused".into();
                                item.speed_bps = 0;
                                save_downloads(&app.downloads);
                                push_ui_state(&ui_webview, &app);
                            }
                        }
                    }
                    IpcCmd::ResumeDownload { id } => {
                        let mut restart_info: Option<(String, PathBuf, bool)> = None;
                        if let Some(item) = app.downloads.iter_mut().find(|d| d.id == id) {
                            if item.status == "paused" {
                                let resumed = if item.is_torrent {
                                    torrent::resume_torrent(id)
                                } else {
                                    #[cfg(target_os = "windows")]
                                    let native = platform::control_download(&item.url, platform::DownloadAction::Resume);
                                    #[cfg(not(target_os = "windows"))]
                                    let native = false;
                                    native || downloader::resume_http(id)
                                };
                                item.status = "downloading".into();
                                if !resumed && !item.url.is_empty() {
                                    let dir = if item.path.trim().is_empty() {
                                        if app.download_dir.trim().is_empty() {
                                            default_downloads_dir()
                                        } else {
                                            PathBuf::from(&app.download_dir)
                                        }
                                    } else {
                                        PathBuf::from(&item.path)
                                    };
                                    restart_info = Some((item.url.clone(), dir, item.is_torrent));
                                }
                                save_downloads(&app.downloads);
                                push_ui_state(&ui_webview, &app);
                            }
                        }
                        if let Some((source, out_dir, is_torrent)) = restart_info {
                            if is_torrent {
                                let p_prog = proxy.clone();
                                let p_done = proxy.clone();
                                torrent::start_torrent(
                                    id,
                                    source,
                                    out_dir,
                                    move |pr| {
                                        let _ = p_prog.send_event(UserEvent::AccelProgress {
                                            id: pr.id,
                                            name: pr.name,
                                            downloaded: pr.downloaded,
                                            total: pr.total,
                                            speed_bps: pr.speed_bps,
                                            connections: pr.peers,
                                        });
                                    },
                                    move |done_id, ok, err| {
                                        let _ = p_done.send_event(UserEvent::AccelDone {
                                            id: done_id,
                                            ok,
                                            error: err,
                                        });
                                    },
                                );
                            } else {
                                app.downloads.retain(|d| d.id != id);
                                let _ = proxy.send_event(UserEvent::Ipc(
                                    IpcCmd::StartAcceleratedDownload { url: source },
                                ));
                            }
                        }
                    }
                    IpcCmd::CancelDownload { id } => {
                        if let Some(item) = app.downloads.iter().find(|d| d.id == id) {
                            if item.is_torrent {
                                torrent::cancel_torrent(id);
                            } else {
                                downloader::cancel_http(id);
                                #[cfg(target_os = "windows")]
                                platform::control_download(&item.url, platform::DownloadAction::Cancel);
                            }
                        }
                        app.downloads.retain(|d| d.id != id);
                        save_downloads(&app.downloads);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::RetryDownload { id } => {
                        if let Some(pos) = app.downloads.iter().position(|d| d.id == id) {
                            let url = app.downloads[pos].url.clone();
                            app.downloads.remove(pos);
                            save_downloads(&app.downloads);
                            if !url.is_empty() {
                                let _ = proxy.send_event(UserEvent::Ipc(
                                    IpcCmd::StartAcceleratedDownload { url },
                                ));
                            } else {
                                push_ui_state(&ui_webview, &app);
                            }
                        }
                    }
                    IpcCmd::RemoveDownload { id } => {
                        app.downloads.retain(|d| d.id != id);
                        save_downloads(&app.downloads);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::DismissDockDownload { id } => {
                        if let Some(d) = app.downloads.iter_mut().find(|d| d.id == id) {
                            d.dock_hidden = true;
                        }
                        save_downloads(&app.downloads);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::ClearDownloads => {
                        app.downloads.retain(|d| d.status == "downloading");
                        save_downloads(&app.downloads);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::PickTorrentFile => {
                        let p = proxy.clone();
                        std::thread::spawn(move || {
                            if let Some(file) = rfd::FileDialog::new()
                                .set_title("Seleccionar archivo .torrent")
                                .add_filter("Torrent", &["torrent"])
                                .pick_file()
                            {
                                let _ = p.send_event(UserEvent::PickedTorrentFile(
                                    file.to_string_lossy().into_owned(),
                                ));
                            }
                        });
                    }
                    IpcCmd::StartAcceleratedDownload { url } => {
                        let _ = proxy.send_event(UserEvent::StartDownloadFromTab {
                            tab_id: None,
                            url,
                        });
                    }
                    IpcCmd::ImportBrowser {
                        browser_id,
                        bookmarks,
                        history,
                        passwords,
                    } => {
                        if let Some(browser) = app
                            .detected_browsers
                            .iter()
                            .find(|b| b.id == browser_id)
                            .cloned()
                        {
                            app.status_notice =
                                format!("Importando datos de {}...", browser.name);
                            push_ui_state(&ui_webview, &app);
                            let p = proxy.clone();
                            std::thread::spawn(move || {
                                let res =
                                    importer::import_from_browser(&browser, bookmarks, history, passwords);
                                let _ = p.send_event(UserEvent::ImportedBrowserData(res));
                            });
                        }
                    }
                    IpcCmd::PickExtensionFolder => {
                        let p = proxy.clone();
                        std::thread::spawn(move || {
                            if let Some(folder) = rfd::FileDialog::new()
                                .set_title("Seleccionar carpeta de extensión (con manifest.json)")
                                .pick_folder()
                            {
                                if let Some(dd) = data_dir() {
                                    let res = extensions::install_extension_folder(&dd, &folder);
                                    let _ = p.send_event(UserEvent::ExtensionInstalled(res));
                                }
                            }
                        });
                    }
                    IpcCmd::PickExtensionArchive => {
                        let p = proxy.clone();
                        std::thread::spawn(move || {
                            if let Some(file) = rfd::FileDialog::new()
                                .set_title("Seleccionar extensión (.crx o .zip)")
                                .add_filter("Extensión Chrome", &["crx", "zip"])
                                .pick_file()
                            {
                                if let Some(dd) = data_dir() {
                                    let res = extensions::install_archive(&dd, &file);
                                    let _ = p.send_event(UserEvent::ExtensionInstalled(res));
                                }
                            }
                        });
                    }
                    IpcCmd::InstallStoreExtension { input } => {
                        app.status_notice = "Descargando extensión desde Chrome Web Store...".into();
                        push_ui_state(&ui_webview, &app);
                        let p = proxy.clone();
                        std::thread::spawn(move || {
                            if let Some(dd) = data_dir() {
                                let res = extensions::install_from_store(&dd, &input);
                                let _ = p.send_event(UserEvent::ExtensionInstalled(res));
                            }
                        });
                    }
                    IpcCmd::OpenExtensionPopup { id } => {
                        if ext_popup.as_ref().map(|p| p.ext_id == id).unwrap_or(false) {
                            close_ext_popup(&mut ext_popup);
                            focus_active_webview(&main_window, &app);
                            return;
                        }
                        close_ext_popup(&mut ext_popup);
                        if let Some(dd) = data_dir() {
                            app.extensions = extensions::list_extensions(&dd);
                        }
                        if let Some(ext) = app.extensions.iter().find(|e| e.id == id).cloned() {
                            let rt_id = if !ext.runtime_id.is_empty() {
                                ext.runtime_id.clone()
                            } else if extensions::is_valid_ext_id(&ext.id) {
                                ext.id.clone()
                            } else {
                                String::new()
                            };
                            if !rt_id.is_empty() && !ext.popup_path.is_empty() {
                                if app.overlay == OverlayState::SettingsOpen {
                                    app.overlay = if app.pinned {
                                        OverlayState::BarOpen
                                    } else {
                                        OverlayState::Hidden
                                    };
                                    sync_overlay(&main_window, &ui_window, &mut app, &proxy, false);
                                }
                                ext_popup = open_ext_popup(
                                    elwt,
                                    &main_window,
                                    &mut web_context,
                                    &app,
                                    &ext,
                                    &rt_id,
                                    &proxy,
                                );
                                push_ui_state(&ui_webview, &app);
                            } else if ext.popup_path.is_empty() {
                                app.status_notice = format!(
                                    "«{}» no tiene ventana emergente (actúa automáticamente en las webs)",
                                    ext.name
                                );
                                push_ui_state(&ui_webview, &app);
                            } else {
                                app.status_notice = format!(
                                    "Sincronizando extensión «{}» con WebView2, prueba en un segundo...",
                                    ext.name
                                );
                                if let Some(dd) = data_dir() {
                                    let p_ext = proxy.clone();
                                    extensions::init_profile_extensions(&ui_webview, &dd, move || {
                                        let _ = p_ext.send_event(UserEvent::ExtensionsUpdated);
                                    });
                                }
                                push_ui_state(&ui_webview, &app);
                            }
                        }
                    }
                    IpcCmd::ToggleExtension { id } => {
                        if ext_popup.as_ref().map(|p| p.ext_id == id).unwrap_or(false) {
                            close_ext_popup(&mut ext_popup);
                        }
                        if let Some(dd) = data_dir() {
                            if let Some((now_enabled, en_path, key)) =
                                extensions::toggle_extension(&dd, &id)
                            {
                                app.extensions = extensions::list_extensions(&dd);
                                let p_ext = proxy.clone();
                                if now_enabled {
                                    extensions::hot_load_extension(
                                        &ui_webview,
                                        &en_path,
                                        id,
                                        move |res| {
                                            let msg = match res {
                                                Ok(_) => "Extensión activada".to_string(),
                                                Err(e) => e,
                                            };
                                            let _ = p_ext.send_event(UserEvent::ExtensionStatus(msg));
                                        },
                                    );
                                } else {
                                    extensions::remove_from_webview(&ui_webview, &key, move || {
                                        let _ = p_ext.send_event(UserEvent::ExtensionStatus(
                                            "Extensión desactivada".into(),
                                        ));
                                    });
                                }
                                push_ui_state(&ui_webview, &app);
                            }
                        }
                    }
                    IpcCmd::RemoveExtension { id } => {
                        if ext_popup.as_ref().map(|p| p.ext_id == id).unwrap_or(false) {
                            close_ext_popup(&mut ext_popup);
                        }
                        if let Some(dd) = data_dir() {
                            let key = extensions::remove_extension(&dd, &id);
                            let p_ext = proxy.clone();
                            extensions::remove_from_webview(&ui_webview, &key, move || {
                                let _ = p_ext.send_event(UserEvent::ExtensionsUpdated);
                            });
                            app.extensions = extensions::list_extensions(&dd);
                            app.status_notice = "Extensión eliminada".into();
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                    IpcCmd::OpenExtensionsDir => {
                        if let Some(dd) = data_dir() {
                            let dir = extensions::enabled_dir(&dd);
                            #[cfg(target_os = "windows")]
                            let _ = std::process::Command::new("explorer").arg(dir).spawn();
                            #[cfg(target_os = "macos")]
                            let _ = std::process::Command::new("open").arg(dir).spawn();
                        }
                    }
                    IpcCmd::SleepInactiveTabs => {
                        let active = app.active_id;
                        for tab in &mut app.tabs {
                            if tab.id != active && !tab.pinned_tab {
                                tab.webview = None;
                            }
                        }
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::ToggleBookmark => {
                        if let Some(tab) = app.active_tab() {
                            if tab.url != "qrk://start" {
                                let url = tab.url.clone();
                                let title = tab.title.clone();
                                if let Some(pos) = app.bookmarks.iter().position(|b| b.url == url) {
                                    app.bookmarks.remove(pos);
                                } else {
                                    app.bookmarks.push(Bookmark { title, url, folder: vec![] });
                                }
                                save_settings(&app);
                                push_ui_state(&ui_webview, &app);
                            }
                        }
                    }
                    IpcCmd::RemoveBookmark { url } => {
                        app.bookmarks.retain(|b| b.url != url);
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::UpsertBookmark { url, title, folder } => {
                        let folder: Vec<String> = folder.into_iter().map(|f| f.trim().to_string()).filter(|f| !f.is_empty()).collect();
                        match app.bookmarks.iter_mut().find(|b| b.url == url) {
                            Some(b) => {
                                b.title = title;
                                b.folder = folder;
                            }
                            None if url.starts_with("http") => app.bookmarks.push(Bookmark { title, url, folder }),
                            None => {}
                        }
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::OpenFolder { folder } => {
                        for b in app.bookmarks.iter().filter(|b| b.folder.starts_with(&folder)) {
                            let _ = proxy.send_event(UserEvent::OpenLinkTab { url: b.url.clone(), private: false, opener: None });
                        }
                    }
                    IpcCmd::GroupTab { id, gid } => {
                        let gid = match gid.filter(|g| app.groups.iter().any(|x| x.id == *g)) {
                            Some(g) => g,
                            None => {
                                let g = app.next_id;
                                app.next_id += 1;
                                let n = app.groups.len();
                                app.groups.push(TabGroup { id: g, name: format!("Grupo {}", n + 1), color: GROUP_COLORS[n % GROUP_COLORS.len()], collapsed: false });
                                g
                            }
                        };
                        if let (Some(idx), Some(end)) = (app.tabs.iter().position(|t| t.id == id), child_pos(&app.tabs, id)) {
                            // The tab takes the tabs nested under it along, and a group's tabs stay side by side
                            let mut fam: Vec<Tab> = app.tabs.drain(idx..end).collect();
                            for t in &mut fam {
                                t.group = Some(gid);
                            }
                            let pos = app.tabs.iter().rposition(|t| t.group == Some(gid)).map_or(idx.min(app.tabs.len()), |i| i + 1);
                            app.tabs.splice(pos..pos, fam);
                        }
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::UngroupTab { id } => {
                        if let (Some(idx), Some(end)) = (app.tabs.iter().position(|t| t.id == id), child_pos(&app.tabs, id)) {
                            for t in &mut app.tabs[idx..end] {
                                t.group = None;
                            }
                        }
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::UngroupAll { gid } => {
                        for t in app.tabs.iter_mut().filter(|t| t.group == Some(gid)) {
                            t.group = None;
                        }
                        app.groups.retain(|g| g.id != gid);
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::ToggleGroup { gid } => {
                        if let Some(g) = app.groups.iter_mut().find(|g| g.id == gid) {
                            g.collapsed = !g.collapsed;
                        }
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::RenameGroup { gid, name } => {
                        let name = name.trim().chars().take(40).collect::<String>();
                        if let Some(g) = app.groups.iter_mut().find(|g| g.id == gid).filter(|_| !name.is_empty()) {
                            g.name = name;
                        }
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SaveGroupSession { gid } => {
                        if let Some(name) = app.groups.iter().find(|g| g.id == gid).map(|g| g.name.clone()) {
                            let folder = vec!["Sesiones".to_string(), name.clone()];
                            let members: Vec<(String, String)> = app
                                .tabs
                                .iter()
                                .filter(|t| t.group == Some(gid) && !t.private && t.url.starts_with("http"))
                                .map(|t| (t.title.clone(), t.url.clone()))
                                .collect();
                            // Saving again replaces the previous copy of this session
                            app.bookmarks.retain(|b| b.folder != folder);
                            for (title, url) in members {
                                app.bookmarks.push(Bookmark { title, url, folder: folder.clone() });
                            }
                            app.status_notice = format!("Sesión «{name}» guardada en Favoritos › Sesiones");
                            save_settings(&app);
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                    IpcCmd::TabInfo { id } => {
                        let (thumb, wv) = app.tabs.iter().find(|t| t.id == id).map_or((String::new(), None), |t| (t.thumb.clone(), t.webview.as_ref()));
                        match wv {
                            #[cfg(target_os = "windows")]
                            Some(wv) => {
                                let p = proxy.clone();
                                platform::cdp_result(wv, "Runtime.getHeapUsage", &serde_json::json!({}), move |v| {
                                    let mb = v.and_then(|v| v["totalSize"].as_f64()).map(|b| b / 1_048_576.0);
                                    continue_info(&p, id, mb, thumb);
                                });
                            }
                            _ => continue_info(&proxy, id, None, thumb),
                        }
                    }
                    IpcCmd::RemoveHistoryItem { url } => {
                        app.history.retain(|h| h.url != url);
                        save_history(&app.history);
                        if let Some(idx) = &app.page_index {
                            idx.remove(&url);
                        }
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::ClearHistory => {
                        app.history.clear();
                        save_history(&app.history);
                        if let Some(idx) = &app.page_index {
                            idx.clear();
                        }
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::ClearBrowsingData => {
                        app.history.clear();
                        save_history(&app.history);
                        if let Some(idx) = &app.page_index {
                            idx.clear();
                        }
                        let _ = ui_webview.clear_all_browsing_data();
                        for tab in &app.tabs {
                            if let Some(wv) = &tab.webview {
                                let _ = wv.clear_all_browsing_data();
                            }
                        }
                        // each space has its own profile: reach those with no page loaded through a blank view
                        #[cfg(target_os = "windows")]
                        {
                            // the bar's profile is already cleared above; folder 1 may hold data with no space left
                            let ids = app.workspaces.iter().map(|w| w.id).filter(|&id| id != 1).chain([1]);
                            for ws in ids.filter(|&id| id != ui_ws) {
                                if !ctxs.dir(ws).is_some_and(|d| d.exists()) {
                                    continue;
                                }
                                let blank = WebViewBuilder::new_with_web_context(ctxs.get(ws))
                                    .with_visible(false)
                                    .with_browser_extensions_enabled(true)
                                    .with_additional_browser_args(browser_args())
                                    .build_as_child(&main_window);
                                if let Ok(wv) = blank {
                                    let _ = wv.clear_all_browsing_data();
                                    cleaners.push(wv);
                                }
                            }
                            let p = proxy.clone();
                            std::thread::spawn(move || {
                                std::thread::sleep(Duration::from_secs(10));
                                let _ = p.send_event(UserEvent::DropCleaners);
                            });
                        }
                        app.status_notice = "Datos de navegación borrados".into();
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::ResetDefaults => {
                        let def = SavedSettings::default();
                        app.layout = LayoutMode::from_str(&def.layout);
                        app.bar_flip = def.bar_flip;
                        app.pinned = def.pinned;
                        app.material = MaterialMode::from_str(&def.material);
                        app.theme = ThemePref::from_str(&def.theme);
                        app.dark_shade = DarkShade::from_str(&def.dark_shade);
                        app.web_transparency = def.web_transparency;
                        app.force_web_transparency = def.force_web_transparency;
                        app.top_drag = def.top_drag;
                        app.ws_tint = def.ws_tint;
                        app.dl_wave = def.dl_wave;
                        app.dl_sound = def.dl_sound;
                        app.newtab_start = def.newtab_start;
                        app.search_engine = SearchEngine::from_str(&def.search_engine);
                        app.homepage = def.homepage;
                        app.hidden_icons.clear();
                        app.restore_session = def.restore_session;
                        app.default_zoom = def.default_zoom;
                        app.block_trackers = def.block_trackers;
                        adblock::set_enabled(def.block_trackers);
                        app.yt_tweaks = def.yt_tweaks;
                        app.youtube_lite = app.yt_tweaks.lite_active();
                        youtube_lite::apply_tweaks(app.yt_tweaks);
                        app.turbo_mode = def.turbo_mode;
                        ctxs.warm = None;
                        ctxs.schedule_replenish(&proxy, 450);
                        app.https_only = def.https_only;
                        app.block_popups = def.block_popups;
                        app.auto_sleep_mins = def.auto_sleep_mins;
                        app.space_sleep_mins = def.space_sleep_mins;
                        app.download_dir = def.download_dir;
                        app.download_connections = def.download_connections;
                        app.autoplay_block = def.autoplay_block;
                        app.auto_pip = def.auto_pip;
                        app.cookie_reject = def.cookie_reject;
                        app.clear_on_close = def.clear_on_close;
                        app.auto_close_hours = def.auto_close_hours;
                        app.doh = def.doh;
                        sync_tab_prefs(&app);
                        app.sync_shared_prefs();
                        save_settings(&app);
                        sync_content_bounds(&main_window, &app);
                        sync_theme_everywhere(&main_window, &ui_window, &mut app, &proxy);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::OpenDownloads => {
                        let dir = if app.download_dir.trim().is_empty() {
                            default_downloads_dir()
                        } else {
                            PathBuf::from(&app.download_dir)
                        };
                        #[cfg(target_os = "windows")]
                        let _ = std::process::Command::new("explorer").arg(dir).spawn();
                        #[cfg(target_os = "macos")]
                        let _ = std::process::Command::new("open").arg(dir).spawn();
                    }
                    IpcCmd::OpenFile { path } => {
                        #[cfg(target_os = "windows")]
                        let _ = std::process::Command::new("explorer").arg(&path).spawn();
                        #[cfg(target_os = "macos")]
                        let _ = std::process::Command::new("open").arg(&path).spawn();
                    }
                    IpcCmd::NewPrivateTab => {
                        let id = app.next_id;
                        app.next_id += 1;
                        let rect = full_content_rect(&main_window, &app);
                        set_tab_ws(id, cur_ws(&app));
                        let opts = app.tab_opts(app.default_zoom, true);
                        let wv = create_tab_webview(
&main_window, &mut ctxs,
                            id,
                            "qrk://start",
                            rect,
                            opts,
                            proxy.clone(),
                        );
                        app.tabs.push(Tab {
                            id,
                            title: "Privada".into(),
                            url: "qrk://start".into(),
                            zoom: app.default_zoom,
                            pinned_tab: false,
                            private: true,
                            last_active: Instant::now(),
                            webview: Some(wv),
                            audible: false,
                            muted: false,
                            page_text: String::new(), page_lang: String::new(), translated: false, opener: None, group: None, thumb: String::new(), ws: cur_ws(&app),
                        });
                        app.active_id = id;
                        app.sync_shared_prefs();
                        sync_content_bounds(&main_window, &app);
                        focus_active_webview(&main_window, &app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::ToggleAdAllow { id } => {
                        let site = app.tabs.iter().find(|t| t.id == id && t.url.starts_with("http")).map(|t| features::site_of(&t.url));
                        if let Some(site) = site {
                            app.status_notice = if adblock::toggle_allow(&site) {
                                format!("Anuncios permitidos en {site}")
                            } else {
                                format!("Anuncios bloqueados en {site}")
                            };
                            // The flag is baked into each webview's init script, so its tabs are recreated
                            ctxs.warm = None;
                            for tab in app.tabs.iter_mut().filter(|t| features::site_of(&t.url) == site) {
                                tab.webview = None;
                            }
                            let act = app.active_id;
                            if app.tabs.iter().any(|t| t.id == act && t.webview.is_none()) {
                                let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::SelectTab { id: act }));
                            }
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                    IpcCmd::AddQuickLink { id } => {
                        let found = app.tabs.iter().find(|t| t.id == id && t.url.starts_with("http")).map(|t| (t.title.clone(), t.url.clone()));
                        if let Some(link) = found {
                            let note = if app.quick_links.iter().any(|l| l.1 == link.1) {
                                "Ya está en Inicio"
                            } else if app.quick_links.len() >= MAX_QUICK_LINKS {
                                "Inicio está lleno"
                            } else {
                                app.quick_links.push(link);
                                app.quick_links = clean_quick_links(std::mem::take(&mut app.quick_links));
                                save_settings(&app);
                                broadcast_quick_links(&app);
                                "Añadido a Inicio"
                            };
                            app.status_notice = note.to_string();
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                    IpcCmd::DuplicateTab { id } => {
                        if let Some((url, priv_mode)) = app
                            .tabs
                            .iter()
                            .find(|t| t.id == id)
                            .map(|t| (t.url.clone(), t.private))
                        {
                            let _ = proxy.send_event(UserEvent::OpenLinkTab { opener: None,
                                url,
                                private: priv_mode,
                            });
                        }
                    }
                    IpcCmd::MoveTab { id, target, after } => {
                        let from = app.tabs.iter().position(|t| t.id == id);
                        if let (Some(from), true) = (from, id != target && app.tabs.iter().any(|t| t.id == target)) {
                            let mut tab = app.tabs.remove(from);
                            let to = app.tabs.iter().position(|t| t.id == target).unwrap();
                            for c in app.tabs.iter_mut().filter(|c| c.opener == Some(id)) {
                                c.opener = tab.opener;
                            }
                            tab.opener = None;
                            tab.group = app.tabs[to].group;
                            app.tabs.insert(to + after as usize, tab);
                            app.tabs.sort_by_key(|t| !t.pinned_tab);
                            save_settings(&app);
                        }
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::TogglePinTab { id } => {
                        if let Some(tab) = app.tabs.iter_mut().find(|t| t.id == id) {
                            tab.pinned_tab = !tab.pinned_tab;
                        }
                        app.tabs.sort_by_key(|t| !t.pinned_tab);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::CloseOtherTabs { id } => {
                        for tab in &app.tabs {
                            if tab.id != id
                                && !tab.pinned_tab
                                && !tab.private
                                && tab.url != "qrk://start"
                            {
                                app.closed_tabs.push(tab.url.clone());
                            }
                        }
                        app.tabs.retain(|t| t.id == id || t.pinned_tab);
                        app.active_id = id;
                        app.sync_shared_prefs();
                        sync_content_bounds(&main_window, &app);
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::ReopenClosedTab => {
                        if let Some(url) = app.closed_tabs.pop() {
                            let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::NewTab { input: url }));
                        }
                    }
                    IpcCmd::CycleTab { reverse } => {
                        if app.tabs.len() > 1 {
                            if let Some(idx) = app.tabs.iter().position(|t| t.id == app.active_id) {
                                let next = if reverse {
                                    if idx == 0 { app.tabs.len() - 1 } else { idx - 1 }
                                } else {
                                    (idx + 1) % app.tabs.len()
                                };
                                let id = app.tabs[next].id;
                                let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::SelectTab { id }));
                            }
                        }
                    }
                    IpcCmd::SelectTabIndex { index } => {
                        if let Some(tab) = app.tabs.get(index) {
                            let id = tab.id;
                            let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::SelectTab { id }));
                        }
                    }
                    IpcCmd::ZoomDelta { delta } => {
                        if let Some(tab) = app.tabs.iter_mut().find(|t| t.id == app.active_id) {
                            tab.zoom = (((tab.zoom + delta) * 10.0).round() / 10.0).clamp(0.5, 2.5);
                            if let Some(wv) = &tab.webview {
                                let _ = wv.zoom(tab.zoom);
                            }
                        }
                        // Zoom is remembered per site, like Chrome
                        let (zoom, def) = (
                            app.active_tab().map_or(app.default_zoom, |t| t.zoom),
                            app.default_zoom,
                        );
                        app.edit_active_rule(|r| r.zoom = ((zoom - def).abs() > 0.001).then_some(zoom));
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::ZoomReset => {
                        app.edit_active_rule(|r| r.zoom = None);
                        save_settings(&app);
                        let def = app.default_zoom;
                        if let Some(tab) = app.tabs.iter_mut().find(|t| t.id == app.active_id) {
                            tab.zoom = def;
                            if let Some(wv) = &tab.webview {
                                let _ = wv.zoom(def);
                            }
                        }
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::GoHome => {
                        let home = app.homepage.clone();
                        let private = app.active_tab().is_some_and(|t| t.private);
                        let _ = proxy.send_event(UserEvent::OpenLinkTab { url: home, private, opener: None });
                    }
                    IpcCmd::FindInPage => {
                        if let Some(wv) = app.active_tab().and_then(|t| t.webview.as_ref()) {
                            let _ = wv.evaluate_script("window.__qrkToggleFind && window.__qrkToggleFind();");
                        }
                    }
                    IpcCmd::OpenDevtools => {
                        if let Some(wv) = app.active_tab().and_then(|t| t.webview.as_ref()) {
                            wv.open_devtools();
                        }
                    }
                    IpcCmd::PrintPage => {
                        if let Some(wv) = app.active_tab().and_then(|t| t.webview.as_ref()) {
                            let _ = wv.evaluate_script("window.print();");
                        }
                    }
                    IpcCmd::Navigate { input } => {
                        if torrent::is_magnet(input.trim()) {
                            let _ = proxy.send_event(UserEvent::StartDownloadFromTab {
                                tab_id: Some(app.active_id),
                                url: input,
                            });
                            return;
                        }
                        let url = normalize_url(&input, app.search_engine, app.https_only);
                        if url == "qrk://start" {
                            let id = app.active_id;
                            ctxs.parked.retain(|p| p.tab != id);
                        }
                        let rect = full_content_rect(&main_window, &app);
                        let (zoom, is_priv) = app
                            .active_tab()
                            .map(|t| (t.zoom, t.private))
                            .unwrap_or((app.default_zoom, false));
                        let opts = app.tab_opts(zoom, is_priv);
                        if let Some(tab) = app.tabs.iter_mut().find(|t| t.id == app.active_id) {
                            let from_web = tab.url.starts_with("http");
                            let old_slot = slot_of(tab.id);
                            let ready = if tab.webview.is_some() && (tab.url == "qrk://start" || (from_web && old_slot.is_some())) {
                                adopt_prerender(&mut ctxs, tab.id, &url, rect, &opts, &proxy)
                            } else {
                                None
                            };
                            if ready.is_some() && from_web {
                                if let (Some(old), Some(slot)) = (tab.webview.take(), old_slot) {
                                    park(&mut ctxs, tab.id, true, String::new(), old, slot);
                                }
                            }
                            tab.url = url.clone();
                            tab.last_active = Instant::now();
                            if let Some(wv) = ready {
                                tab.webview = Some(wv);
                            } else if tab.webview.is_none() {
                                tab.webview = Some(create_tab_webview(
&main_window, &mut ctxs,
                                    tab.id,
                                    &url,
                                    rect,
                                    opts,
                                    proxy.clone(),
                                ));
                            } else if let Some(wv) = &tab.webview {
                                if url == "qrk://start" {
                                    tab.title = if is_priv { "Privada".into() } else { "Inicio".into() };
                                    let _ = wv.load_html(START_HTML);
                                } else {
                                    let _ = wv.load_url(&url);
                                }
                            }
                        }
                        app.sync_shared_prefs();
                        focus_active_webview(&main_window, &app);
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::NewTab { input } => {
                        if app.overlay == OverlayState::BarInput {
                            app.overlay = OverlayState::Hidden;
                            sync_overlay(&main_window, &ui_window, &mut app, &proxy, false);
                        }
                        let _ = proxy.send_event(UserEvent::OpenLinkTab {
                            url: input,
                            private: false,
                            opener: None,
                        });
                    }
                    IpcCmd::SelectTab { id } => {
                        close_ext_popup(&mut ext_popup);
                        let old_active = app.active_id;
                        if id != old_active {
                            // Selecting the right-hand pane swaps the split instead of hiding the left one
                            if app.split_partner() == Some(id) {
                                app.split_with = Some(old_active);
                            }
                            app.prev_active = old_active;
                            snap_active(&app, &proxy);
                            snap_later(&proxy);
                            #[cfg(target_os = "windows")]
                            if app.auto_pip && app.split_with != Some(old_active) {
                                if let Some(t) = app.active_tab() {
                                    let is_yt = (t.url.contains("youtube.com") || t.url.contains("youtu.be"))
                                        && app.yt_tweaks.enabled
                                        && app.yt_tweaks.pip_button;
                                    if !is_yt {
                                        if let Some(wv) = t.webview.as_ref() {
                                            platform::eval_with_gesture(wv, AUTO_PIP_JS);
                                        }
                                    }
                                }
                            }
                        }
                        let rect = full_content_rect(&main_window, &app);
                        let (zoom, is_priv) = app
                            .tabs
                            .iter()
                            .find(|t| t.id == id)
                            .map(|t| (t.zoom, t.private))
                            .unwrap_or((app.default_zoom, false));
                        let opts = app.tab_opts(zoom, is_priv);
                        if let Some(tab) = app.tabs.iter_mut().find(|t| t.id == id) {
                            tab.last_active = Instant::now();
                            if tab.webview.is_none() {
                                tab.webview = Some(create_tab_webview(
&main_window, &mut ctxs,
                                    tab.id,
                                    &tab.url,
                                    rect,
                                    opts,
                                    proxy.clone(),
                                ));
                            }
                            if take_woken(id, None) {
                                #[cfg(target_os = "windows")]
                                if let Some(wv) = &tab.webview {
                                    platform::set_muted(wv, tab.muted);
                                }
                            }
                            app.active_id = id;
                        }
                        if let Some(wv) = app.active_tab().and_then(|t| t.webview.as_ref()) {
                            let _ = wv.evaluate_script(
                                "document.pictureInPictureElement && document.exitPictureInPicture().catch(() => {});",
                            );
                        }
                        sync_content_bounds(&main_window, &app);
                        focus_active_webview(&main_window, &app);
                        if !ctxs.warm.as_ref().is_some_and(|w| w.ws == cur_ws(&app)) {
                            ctxs.schedule_replenish(&proxy, 450);
                        }
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SleepTab { id } => {
                        if id != app.active_id {
                            ctxs.parked.retain(|p| p.tab != id);
                            if let Some(tab) = app.tabs.iter_mut().find(|t| t.id == id) {
                                tab.webview = None;
                            }
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                    IpcCmd::Prerender { input } => {
                        let gen = PRE_GEN.fetch_add(1, Ordering::Relaxed) + 1;
                        let url = normalize_url(&input, app.search_engine, app.https_only);
                        let ws = cur_ws(&app);
                        let opts = app.tab_opts(app.default_zoom, false);
                        let sig = opts.warm_sig();
                        let private = app.active_tab().is_some_and(|t| t.private);
                        let already = ctxs.pre.as_ref().is_some_and(|p| p.warm.ws == ws && same_target(&p.url, &url));
                        if !private && !already && prerenderable(&url) {
                            // A wrong guess is thrown away with its webview; the next one gets a fresh start page
                            if ctxs.pre.take().is_some() {
                                ctxs.schedule_replenish(&proxy, 100);
                            }
                            if ctxs.warm.as_ref().is_some_and(|w| w.ws == ws && w.sig == sig) {
                                let warm = ctxs.warm.take().unwrap();
                                let _ = warm.webview.set_bounds(full_content_rect(&main_window, &app));
                                #[cfg(target_os = "windows")]
                                platform::set_muted(&warm.webview, true);
                                let _ = warm.webview.load_url(&url);
                                if app.overlay == OverlayState::BarInput {
                                    let _ = ui_webview.focus();
                                }
                                static SEQ: AtomicU64 = AtomicU64::new(1);
                                let seq = SEQ.fetch_add(1, Ordering::Relaxed);
                                ctxs.pre = Some(Pre { url, seq, warm });
                                ctxs.schedule_replenish(&proxy, 900);
                                let p = proxy.clone();
                                std::thread::spawn(move || {
                                    std::thread::sleep(std::time::Duration::from_secs(15));
                                    let _ = p.send_event(UserEvent::Ipc(IpcCmd::DropPrerender { seq }));
                                });
                            } else {
                                // the spare webview went to the previous guess: make one and try again
                                ctxs.schedule_replenish(&proxy, 0);
                                let p = proxy.clone();
                                std::thread::spawn(move || {
                                    std::thread::sleep(std::time::Duration::from_millis(300));
                                    if PRE_GEN.load(Ordering::Relaxed) == gen {
                                        let _ = p.send_event(UserEvent::Ipc(IpcCmd::Prerender { input }));
                                    }
                                });
                            }
                        }
                    }
                    IpcCmd::DropPrerender { seq } => {
                        if ctxs.pre.as_ref().is_some_and(|p| p.seq == seq) {
                            ctxs.pre = None;
                        }
                    }
                    IpcCmd::WakeTab { id } => {
                        let rect = full_content_rect(&main_window, &app);
                        let found = app.tabs.iter().find(|t| t.id == id && t.webview.is_none() && id != app.active_id && !t.private && t.url.starts_with("http"));
                        if let Some(opts) = found.map(|t| app.tab_opts(t.zoom, false)) {
                            // One guess at a time: sweeping the pointer over the bar must not wake every tab
                            let previous: Vec<u64> = WOKEN.lock().unwrap().drain(..).map(|e| e.0).collect();
                            for t in app.tabs.iter_mut().filter(|t| previous.contains(&t.id) && t.id != app.active_id) {
                                t.webview = None;
                            }
                            if let Some(tab) = app.tabs.iter_mut().find(|t| t.id == id) {
                                let wv = create_tab_webview_vis(&main_window, &mut ctxs, id, &tab.url, rect, opts, false, proxy.clone());
                                let _ = wv.set_visible(false);
                                #[cfg(target_os = "windows")]
                                platform::set_muted(&wv, true);
                                tab.webview = Some(wv);
                                tab.last_active = Instant::now();
                                static SEQ: AtomicU64 = AtomicU64::new(1);
                                let seq = SEQ.fetch_add(1, Ordering::Relaxed);
                                WOKEN.lock().unwrap().push((id, seq));
                                let p = proxy.clone();
                                std::thread::spawn(move || {
                                    std::thread::sleep(std::time::Duration::from_secs(25));
                                    let _ = p.send_event(UserEvent::Ipc(IpcCmd::UnwakeTab { id, seq }));
                                });
                            }
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                    IpcCmd::UnwakeTab { id, seq } => {
                        if take_woken(id, Some(seq)) && id != app.active_id && app.split_partner() != Some(id) {
                            if let Some(tab) = app.tabs.iter_mut().find(|t| t.id == id) {
                                tab.webview = None;
                            }
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                    IpcCmd::CloseTab { id } => {
                        bar_menu.hide();
                        let rect = full_content_rect(&main_window, &app);
                        if app.tabs.len() <= 1 {
                            let closing = app.tabs.first().map(|t| (t.url.clone(), t.private));
                            let opts = app.tab_opts(app.default_zoom, false);
                            if let Some(tab) = app.tabs.first_mut() {
                                if !tab.private && tab.url != "qrk://start" {
                                    app.closed_tabs.push(tab.url.clone());
                                }
                                tab.url = "qrk://start".into();
                                tab.title = "Inicio".into();
                                tab.pinned_tab = false;
                                tab.private = false;
                                tab.last_active = Instant::now();
                                tab.webview = Some(create_tab_webview(
&main_window, &mut ctxs,
                                    tab.id,
                                    "qrk://start",
                                    rect,
                                    opts,
                                    proxy.clone(),
                                ));
                            }
                            if let Some((url, private)) = closing {
                                clear_site_if_unused(&app, &ui_webview, &url, private);
                            }
                        } else if let Some(idx) = app.tabs.iter().position(|t| t.id == id) {
                            let removed = app.tabs.remove(idx);
                            for t in app.tabs.iter_mut().filter(|t| t.opener == Some(id)) {
                                t.opener = removed.opener;
                            }
                            clear_site_if_unused(&app, &ui_webview, &removed.url, removed.private);
                            if app.split_with == Some(id) {
                                app.split_with = None;
                            }
                            if !removed.private && removed.url != "qrk://start" {
                                app.closed_tabs.push(removed.url.clone());
                                if app.closed_tabs.len() > 25 {
                                    app.closed_tabs.remove(0);
                                }
                            }
                            if app.active_id == id {
                                // Prefer the nearest tab of the same workspace
                                let next_idx = (0..app.tabs.len()).filter(|&i| app.tabs[i].ws == removed.ws)
                                    .min_by_key(|&i| (i as i64 - idx as i64).abs())
                                    .unwrap_or(idx.min(app.tabs.len() - 1));
                                let next_id = app.tabs[next_idx].id;
                                let next_priv = app.tabs[next_idx].private;
                                let next_zoom = app.tabs[next_idx].zoom;
                                let opts = app.tab_opts(next_zoom, next_priv);
                                app.active_id = next_id;
                                if let Some(tab) = app.tabs.iter_mut().find(|t| t.id == next_id) {
                                    tab.last_active = Instant::now();
                                    if tab.webview.is_none() {
                                        tab.webview = Some(create_tab_webview(
&main_window, &mut ctxs,
                                            tab.id,
                                            &tab.url,
                                            rect,
                                            opts,
                                            proxy.clone(),
                                        ));
                                    }
                                }
                            }
                        }
                        app.sync_shared_prefs();
                        sync_content_bounds(&main_window, &app);
                        focus_active_webview(&main_window, &app);
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::ToggleMute { id } => {
                        if let Some(tab) = app.tabs.iter_mut().find(|t| t.id == id) {
                            tab.muted = !tab.muted;
                            #[cfg(target_os = "windows")]
                            if let Some(wv) = &tab.webview {
                                platform::set_muted(wv, tab.muted);
                            }
                        }
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::PwUnlock { then } => {
                        if app.pw_unlocked() {
                            if let Some(cmd) = then.and_then(|v| serde_json::from_value::<IpcCmd>(v).ok()) {
                                let _ = proxy.send_event(UserEvent::Ipc(cmd));
                            }
                        } else if !app.pw_unlocking {
                            app.pw_unlocking = true;
                            app.pw_after_unlock = then;
                            #[cfg(target_os = "windows")]
                            let hwnd = { use tao::platform::windows::WindowExtWindows; main_window.hwnd() as isize };
                            #[cfg(not(target_os = "windows"))]
                            let hwnd = 0isize;
                            let p = proxy.clone();
                            std::thread::spawn(move || {
                                let ok = platform::verify_user(hwnd, "Qrk: confirma que eres tú para ver tus contraseñas");
                                let _ = p.send_event(UserEvent::PwUnlocked(ok));
                            });
                        }
                    }
                    IpcCmd::ClearNotice => {
                        if !app.status_notice.is_empty() {
                            app.status_notice.clear();
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                    IpcCmd::PwReveal { origin, username } => {
                        if !app.pw_unlocked() {
                            let then = serde_json::json!({ "cmd": "pw_reveal", "origin": origin, "username": username });
                            let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::PwUnlock { then: Some(then) }));
                        } else if let Some(c) = app.passwords.iter().find(|c| c.origin == origin && c.username == username) {
                            let args = serde_json::to_string(&(&c.origin, &c.username, &c.password)).unwrap_or_default();
                            eval_ui(&ui_webview, &format!("window.__qrkPwReveal && window.__qrkPwReveal(...{args});"));
                        }
                    }
                    IpcCmd::CopyPassword { origin, username } => {
                        if !app.pw_unlocked() {
                            let then = serde_json::json!({ "cmd": "copy_password", "origin": origin, "username": username });
                            let _ = proxy.send_event(UserEvent::Ipc(IpcCmd::PwUnlock { then: Some(then) }));
                        } else if let Some(c) = app.passwords.iter().find(|c| c.origin == origin && c.username == username) {
                            app.status_notice = match platform::set_clipboard_secret(&c.password) {
                                Some(seq) => {
                                    std::thread::spawn(move || {
                                        std::thread::sleep(std::time::Duration::from_secs(30));
                                        platform::clear_clipboard_if(seq);
                                    });
                                    "Contraseña copiada (se borra en 30 s)".into()
                                }
                                None => "No se pudo copiar".into(),
                            };
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                    IpcCmd::CopyTabUrl { id } => {
                        if let Some(url) = app.tabs.iter().find(|t| t.id == id).map(|t| t.url.clone()) {
                            app.status_notice = if platform::set_clipboard(&url) { "Dirección copiada".into() } else { "No se pudo copiar la dirección".into() };
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                    IpcCmd::CopyUsername { username } => {
                        if platform::set_clipboard(&username) {
                            app.status_notice = "Usuario copiado".into();
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                    IpcCmd::SavePassword { site, username, password, old_origin, old_username } => {
                        match passwords::origin_of(&site) {
                            None => app.status_notice = "Sitio no válido".into(),
                            Some(origin) => {
                                let old = old_origin.zip(old_username).and_then(|(o, u)| {
                                    let i = app.passwords.iter().position(|c| c.origin == o && c.username == u)?;
                                    Some(app.passwords.remove(i))
                                });
                                // Editing with an empty password field keeps the stored one
                                let password = if password.is_empty() { old.as_ref().map(|c| c.password.clone()).unwrap_or_default() } else { password };
                                if password.is_empty() {
                                    if let Some(c) = old {
                                        app.passwords.push(c);
                                    }
                                    app.status_notice = "Falta la contraseña".into();
                                } else {
                                    let last_used = old.map(|c| c.last_used).unwrap_or(0);
                                    app.passwords.retain(|c| !(c.origin == origin && c.username == username));
                                    app.passwords.push(passwords::Credential { origin, username, password, last_used });
                                    save_passwords(&mut app);
                                    app.status_notice = "Contraseña guardada".into();
                                }
                            }
                        }
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::RemovePassword { origin, username } => {
                        app.passwords.retain(|c| !(c.origin == origin && c.username == username));
                        save_passwords(&mut app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetHiddenIcons { layout, ids } => {
                        // "collapsed" holds folded sidebar sections (e.g. favorites), not hidden icons
                        if layout == "sidebar" || layout == "topbar" || layout == "collapsed" {
                            let ids: Vec<String> = ids
                                .into_iter()
                                .filter(|i| i.len() < 40 && i.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
                                .take(40)
                                .collect();
                            app.hidden_icons.insert(layout, ids);
                            save_settings(&app);
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                    IpcCmd::SetPwOffer { enabled } => {
                        app.pw_offer = enabled;
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::RemovePwNever { site } => {
                        app.pw_never.retain(|s| *s != site);
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetBmFolders { folders } => {
                        app.bm_folders = folders;
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::CopyCleanLink => {
                        if let Some(url) = app
                            .active_tab()
                            .map(|t| features::clean_url(&t.url))
                            .filter(|u| u.starts_with("http"))
                        {
                            #[cfg(target_os = "windows")]
                            let ok = platform::set_clipboard(&url);
                            #[cfg(not(target_os = "windows"))]
                            let ok = false;
                            app.status_notice = if ok {
                                "Enlace limpio copiado".into()
                            } else {
                                "No se pudo copiar el enlace".into()
                            };
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                    IpcCmd::ToggleSplit { id } => {
                        if app.split_partner().is_some() && (id.is_none() || id == app.split_with) {
                            app.split_with = None;
                        } else {
                            let active = app.active_id;
                            let partner = id
                                .filter(|p| *p != active)
                                .or_else(|| {
                                    Some(app.prev_active).filter(|p| {
                                        *p != active && app.tabs.iter().any(|t| t.id == *p)
                                    })
                                })
                                .or_else(|| {
                                    let i = app.tabs.iter().position(|t| t.id == active)?;
                                    app.tabs
                                        .get(i + 1)
                                        .or_else(|| i.checked_sub(1).and_then(|j| app.tabs.get(j)))
                                        .map(|t| t.id)
                                });
                            if let Some(p) = partner {
                                let rect = full_content_rect(&main_window, &app);
                                let opts = app
                                    .tabs
                                    .iter()
                                    .find(|t| t.id == p)
                                    .map(|t| app.tab_opts(t.zoom, t.private));
                                if let (Some(opts), Some(tab)) =
                                    (opts, app.tabs.iter_mut().find(|t| t.id == p))
                                {
                                    if tab.webview.is_none() {
                                        tab.webview = Some(create_tab_webview(
&main_window, &mut ctxs,
                                            p,
                                            &tab.url,
                                            rect,
                                            opts,
                                            proxy.clone(),
                                        ));
                                    }
                                    tab.last_active = Instant::now();
                                    app.split_with = Some(p);
                                }
                            }
                        }
                        sync_content_bounds(&main_window, &app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::ReaderMode => {
                        if let Some(wv) = app.active_tab().and_then(|t| t.webview.as_ref()) {
                            let _ = wv.evaluate_script("window.__qrkReader && window.__qrkReader();");
                        }
                    }
                    IpcCmd::WatchPage => {
                        if let Some((url, title)) = app
                            .active_tab()
                            .filter(|t| t.url.starts_with("http"))
                            .map(|t| (t.url.clone(), t.title.clone()))
                        {
                            if let Some(i) = app.watches.iter().position(|w| w.url == url) {
                                app.watches.remove(i);
                                app.status_notice = "Página ya no vigilada".into();
                            } else {
                                app.watches.push(PageWatch {
                                    url,
                                    title,
                                    ..Default::default()
                                });
                                app.status_notice = "Vigilando cambios cada 30 min".into();
                            }
                            save_settings(&app);
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                    IpcCmd::RemoveWatch { url } => {
                        app.watches.retain(|w| w.url != url);
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::OpenWatch { url } => {
                        if let Some(w) = app.watches.iter_mut().find(|w| w.url == url) {
                            w.changed = false;
                        }
                        save_settings(&app);
                        let _ = proxy.send_event(UserEvent::OpenLinkTab { opener: None,
                            url,
                            private: false,
                        });
                    }
                    IpcCmd::PaletteQuery { q } => {
                        let content_only = q.trim_start().starts_with('?');
                        let needle = q.trim().trim_start_matches('?').trim().to_lowercase();
                        let cap = if content_only { 20 } else { 6 };
                        let mut tabs = Vec::new();
                        let mut pages = Vec::new();
                        if needle.chars().count() >= 2 {
                            for t in &app.tabs {
                                let in_text = t.page_text.find(&needle);
                                if in_text.is_some()
                                    || t.title.to_lowercase().contains(&needle)
                                    || t.url.to_lowercase().contains(&needle)
                                {
                                    let snippet = in_text
                                        .map(|p| features::snippet_around(&t.page_text, p, 90))
                                        .unwrap_or_default();
                                    tabs.push(serde_json::json!({
                                        "id": t.id, "title": t.title, "url": t.url, "snippet": snippet
                                    }));
                                }
                                if tabs.len() >= cap {
                                    break;
                                }
                            }
                            if let Some(idx) = &app.page_index {
                                for h in idx.search(&needle, cap) {
                                    if !app.tabs.iter().any(|t| t.url == h.url) {
                                        pages.push(serde_json::json!({
                                            "url": h.url, "title": h.title, "snippet": h.snippet
                                        }));
                                    }
                                }
                            }
                        }
                        let res = serde_json::json!({ "q": q, "tabs": tabs, "pages": pages });
                        let _ = ui_webview.evaluate_script(&format!(
                            "window.__qrkPaletteResults && window.__qrkPaletteResults({res});"
                        ));
                    }
                    IpcCmd::ListPermissions => {
                        #[cfg(target_os = "windows")]
                        {
                            let p = proxy.clone();
                            platform::list_permissions(&ui_webview, move |list| {
                                let list = list
                                    .into_iter()
                                    .map(|(origin, kind, state)| PermDto { origin, kind, state })
                                    .collect();
                                let _ = p.send_event(UserEvent::PermissionsListed(list));
                            });
                        }
                    }
                    IpcCmd::SetPermission { origin, kind, state } => {
                        #[cfg(target_os = "windows")]
                        {
                            let p = proxy.clone();
                            platform::set_permission(&ui_webview, &origin, &kind, &state, move || {
                                let _ = p.send_event(UserEvent::Ipc(IpcCmd::ListPermissions));
                            });
                        }
                        #[cfg(not(target_os = "windows"))]
                        let _ = (origin, kind, state);
                    }
                    IpcCmd::SetSiteRule { key, value } => {
                        app.edit_active_rule(|r| match key.as_str() {
                            "no_js" => r.no_js = value,
                            "force_dark" => r.force_dark = value,
                            "mobile_ua" => r.mobile_ua = value,
                            "never_sleep" => r.never_sleep = value,
                            "keep_data" => r.keep_data = value,
                            _ => {}
                        });
                        save_settings(&app);
                        if let Some(tab) = app.active_tab() {
                            if let Some(wv) = &tab.webview {
                                match key.as_str() {
                                    // the navigation handler applies JS/UA rules on reload
                                    "no_js" | "mobile_ua" => {
                                        let _ = wv.load_url(&tab.url);
                                    }
                                    "force_dark" => apply_web_style_to_tab(wv, &tab.url, &app),
                                    _ => {}
                                }
                            }
                        }
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::ResetSiteZoom => {
                        app.edit_active_rule(|r| r.zoom = None);
                        let def = app.default_zoom;
                        if let Some(tab) = app.tabs.iter_mut().find(|t| t.id == app.active_id) {
                            tab.zoom = def;
                            if let Some(wv) = &tab.webview {
                                let _ = wv.zoom(def);
                            }
                        }
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::RemoveSiteRule { site } => {
                        app.site_rules.remove(&site);
                        app.sync_shared_prefs();
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::ClearSiteData => {
                        if let Some(url) = app
                            .active_tab()
                            .map(|t| t.url.clone())
                            .filter(|u| u.starts_with("http"))
                        {
                            clear_site_data(&ui_webview, &url);
                            if let Some(wv) = app.active_tab().and_then(|t| t.webview.as_ref()) {
                                let _ = wv.load_url(&url);
                            }
                            app.status_notice =
                                format!("Datos de {} borrados", features::site_of(&url));
                            push_ui_state(&ui_webview, &app);
                        }
                    }
                    IpcCmd::SetAutoplayBlock { enabled } => {
                        app.autoplay_block = enabled;
                        save_settings(&app);
                        sync_tab_prefs(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetAutoPip { enabled } => {
                        app.auto_pip = enabled;
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetCookieReject { enabled } => {
                        app.cookie_reject = enabled;
                        save_settings(&app);
                        sync_tab_prefs(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetClearOnClose { enabled } => {
                        app.clear_on_close = enabled;
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetAutoCloseHours { hours } => {
                        app.auto_close_hours = hours;
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::SetDoh { provider } => {
                        app.doh = if doh_template(&provider).is_some() {
                            provider
                        } else {
                            "off".into()
                        };
                        app.status_notice = "El DNS cifrado se aplicará al reiniciar Qrk".into();
                        save_settings(&app);
                        push_ui_state(&ui_webview, &app);
                    }
                    IpcCmd::Back => {
                        if let Some(wv) = app.active_tab().and_then(|t| t.webview.as_ref()) {
                            let _ = wv.evaluate_script("history.back()");
                        }
                    }
                    IpcCmd::Forward => {
                        let id = app.active_id;
                        if swap_parked(&mut ctxs, &mut app, id, false, &proxy) {
                            sync_content_bounds(&main_window, &app);
                            focus_active_webview(&main_window, &app);
                        } else if let Some(wv) = app.active_tab().and_then(|t| t.webview.as_ref()) {
                            let _ = wv.evaluate_script("history.forward()");
                        }
                    }
                    IpcCmd::Reload => {
                        if let Some(wv) = app.active_tab().and_then(|t| t.webview.as_ref()) {
                            let _ = wv.evaluate_script("location.reload()");
                        }
                    }
                    IpcCmd::Minimize => {
                        // Windows re-shows owned windows it hid on minimize, before the restore animation and without our state knowing; hide the bar ourselves first
                        if app.overlay == OverlayState::BarOpen { app.overlay = OverlayState::Hidden; }
                        app.anim.snap(0.0);
                        #[cfg(target_os = "windows")]
                        show_overlay_win32(&ui_window, 0, 0, 1, 1, false, false);
                        main_window.set_minimized(true);
                        sync_overlay(&main_window, &ui_window, &mut app, &proxy, false);
                    }
                    IpcCmd::Maximize => {
                        main_window.set_maximized(!main_window.is_maximized());
                    }
                    IpcCmd::DragWindow => {
                        let _ = main_window.drag_window();
                        focus_active_webview(&main_window, &app);
                    }
                    IpcCmd::ResizeWindow { direction } => {
                        if let Some(dir) = parse_resize_dir(&direction) {
                            let _ = main_window.drag_resize_window(dir);
                        }
                    }
                    IpcCmd::Quit => {
                        close_ext_popup(&mut ext_popup);
                        ctxs.warm = None;
                        if !app.compact { app.window = capture_window(&main_window, app.window); }
                        hide_for_exit(&main_window, &ui_window);
                        save_settings(&app);
                        save_downloads(&app.downloads);
                        *control_flow = ControlFlow::Exit;
                    }
                },
            },
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn quick_links_are_web_only_and_titled() {
        let out = super::clean_quick_links(vec![
            ("x".into(), "javascript:alert(1)".into()),
            ("  ".into(), "https://www.example.com/a".into()),
        ]);
        assert_eq!(out.len(), 1);
        assert!(!out[0].0.is_empty());
    }

    use super::*;

    #[test]
    fn normalize_url_handles_bangs() {
        assert_eq!(
            normalize_url("!gh wry", SearchEngine::Ddg, true),
            "https://github.com/search?q=wry"
        );
        assert_eq!(normalize_url("!yt", SearchEngine::Ddg, true), "https://www.youtube.com");
    }

    #[test]
    fn normalize_url_preserves_native_schemes_and_local_dev() {
        assert_eq!(
            normalize_url(
                "chrome-extension://ddkjiahejlhfcafbddmgiahcphecmpfh/popup.html",
                SearchEngine::Ddg,
                true
            ),
            "chrome-extension://ddkjiahejlhfcafbddmgiahcphecmpfh/popup.html"
        );
        assert_eq!(
            normalize_url("localhost:3000/api", SearchEngine::Ddg, true),
            "http://localhost:3000/api"
        );
        assert_eq!(
            normalize_url("http://127.0.0.1:8080", SearchEngine::Ddg, true),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            normalize_url("http://192.168.1.50:9000", SearchEngine::Ddg, true),
            "http://192.168.1.50:9000"
        );
        assert_eq!(
            normalize_url("http://example.com/test", SearchEngine::Ddg, true),
            "https://example.com/test"
        );
        assert_eq!(
            normalize_url("magnet:?xt=urn:btih:1234", SearchEngine::Ddg, true),
            "magnet:?xt=urn:btih:1234"
        );
    }

    #[test]
    fn import_is_idempotent_and_updates_titles() {
        let e = |t: &str, u: &str| importer::ImportedEntry { title: t.into(), url: u.into(), ..Default::default() };
        let mut list: Vec<Bookmark> = vec![];
        fn f(b: &mut Bookmark) -> (&String, &mut String) {
            (&b.url, &mut b.title)
        }
        let mk = |e: importer::ImportedEntry| Bookmark { title: e.title, url: e.url, folder: e.folder };
        let batch = vec![e("A", "https://a"), e("B", "https://b"), e("A2", "https://a")];
        assert_eq!(upsert_imported(&mut list, batch.clone(), f, mk), (2, 1));
        assert_eq!(upsert_imported(&mut list, batch, f, mk), (0, 2));
        assert_eq!(list.len(), 2);
        assert_eq!(upsert_imported(&mut list, vec![e("Z", "https://a")], f, mk), (0, 1));
        assert_eq!(list[0].title, "Z");
    }

    #[test]
    fn content_ipc_rejects_privileged_commands() {
        assert!(serde_json::from_str::<ContentIpcCmd>(
            r#"{"cmd":"open_file","path":"C:\\Windows\\System32\\calc.exe"}"#
        )
        .is_err());
        assert!(serde_json::from_str::<ContentIpcCmd>(
            r#"{"cmd":"set_download_dir","path":"C:\\Startup"}"#
        )
        .is_err());
        assert!(serde_json::from_str::<ContentIpcCmd>(
            r#"{"cmd":"install_store_extension","input":"ddkjiahejlhfcafbddmgiahcphecmpfh"}"#
        )
        .is_err());
        assert!(serde_json::from_str::<ContentIpcCmd>(
            r#"{"cmd":"preconnect","input":"https://www.xataka.com"}"#
        )
        .is_ok());
    }

    #[test]
    fn turbo_mode_enabled_by_default_and_browser_args_merged() {
        let def = SavedSettings::default();
        assert!(def.turbo_mode);
        let parsed: SavedSettings = serde_json::from_str("{}").unwrap();
        assert!(parsed.turbo_mode);

        let args_off = build_browser_args("off");
        assert!(args_off.contains("--enable-quic"));
        assert!(args_off.contains("--disk-cache-size=536870912"));
        assert!(args_off.contains("BackForwardCache,AsyncDns,HappyEyeballsV3,ParallelDownloading"));
        assert_eq!(args_off.matches("--enable-features=").count(), 1);

        let args_doh = build_browser_args("cloudflare");
        assert_eq!(args_doh.matches("--enable-features=").count(), 1);
        assert!(args_doh.contains("BackForwardCache,AsyncDns"));
        assert!(args_doh.contains("DnsOverHttps:Fallback/true/Templates/"));
    }

    #[test]
    fn preconnect_origin_resolves_urls_bangs_and_queries_safely() {
        assert_eq!(
            preconnect_origin_for_input("https://www.xataka.com/analisis/foo", SearchEngine::Ddg, true),
            Some("https://www.xataka.com".into())
        );
        assert_eq!(
            preconnect_origin_for_input("marca.com/futbol", SearchEngine::Ddg, true),
            Some("https://marca.com".into())
        );
        assert_eq!(
            preconnect_origin_for_input("!yt rust", SearchEngine::Ddg, true),
            Some("https://www.youtube.com".into())
        );
        // Incomplete TLD must not leak bogus DNS query
        assert_eq!(
            preconnect_origin_for_input("marca.c", SearchEngine::Ddg, true),
            None
        );
        // Search query preconnects to search engine without leaking query
        assert_eq!(
            preconnect_origin_for_input("como acelerar webview2", SearchEngine::Google, true),
            Some("https://www.google.com".into())
        );
        // Commands & internal schemes never preconnect
        assert_eq!(
            preconnect_origin_for_input(">opciones", SearchEngine::Ddg, true),
            None
        );
        assert_eq!(
            preconnect_origin_for_input("qrk://start", SearchEngine::Ddg, true),
            None
        );
    }
}
