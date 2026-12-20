//! WebView2 / Win32 helpers that wry does not expose.

use std::sync::OnceLock;

use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    take_pwstr, BytesReceivedChangedEventHandler, CallDevToolsProtocolMethodCompletedHandler,
    DownloadStartingEventHandler, StateChangedEventHandler,
    GetNonDefaultPermissionSettingsCompletedHandler, IsDocumentPlayingAudioChangedEventHandler,
    SetPermissionStateCompletedHandler, SourceChangedEventHandler,
};
use windows::core::{Interface, BOOL, HSTRING, PWSTR};
use wry::{WebView, WebViewExtWindows};

const MOBILE_UA: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36";
static DEFAULT_UA: OnceLock<String> = OnceLock::new();

/// Calls f(playing) whenever the tab starts or stops producing audio.
pub fn on_audio_changed(wv: &WebView, f: impl Fn(bool) + 'static) {
    let Ok(w8) = wv.webview().cast::<ICoreWebView2_8>() else { return };
    let handler = IsDocumentPlayingAudioChangedEventHandler::create(Box::new(move |sender, _| {
        if let Some(s) = sender.and_then(|s| s.cast::<ICoreWebView2_8>().ok()) {
            let mut playing = BOOL(0);
            unsafe {
                let _ = s.IsDocumentPlayingAudio(&mut playing);
            }
            f(playing.as_bool());
        }
        Ok(())
    }));
    let mut token = 0i64;
    unsafe {
        let _ = w8.add_IsDocumentPlayingAudioChanged(&handler, &mut token);
    }
}

thread_local! {
    /// Downloads the engine itself is running, by URL, so the list can pause and cancel them
    static NATIVE_DOWNLOADS: std::cell::RefCell<Vec<(String, ICoreWebView2DownloadOperation)>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub enum DownloadAction {
    Pause,
    Resume,
    Cancel,
}

/// False when the engine is not running a download for that URL.
pub fn control_download(url: &str, action: DownloadAction) -> bool {
    // cloned out first: the call can re-enter the handlers below
    let op = NATIVE_DOWNLOADS.with(|d| d.borrow().iter().rev().find(|(u, _)| u == url).map(|(_, op)| op.clone()));
    let Some(op) = op else { return false };
    unsafe {
        match action {
            DownloadAction::Pause => op.Pause(),
            DownloadAction::Resume => op.Resume(),
            DownloadAction::Cancel => op.Cancel(),
        }
        .is_ok()
    }
}

/// Calls f(url, received, total, bytes_per_second, failed) for the downloads the engine runs itself
/// (wry only reports their start and end). Register after wry's own handler, which may cancel them.
pub fn on_download_progress(wv: &WebView, f: impl Fn(String, u64, u64, u64, bool) + 'static) {
    let Ok(w4) = wv.webview().cast::<ICoreWebView2_4>() else { return };
    let f = std::rc::Rc::new(f);
    let handler = DownloadStartingEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else { return Ok(()) };
        let mut cancelled = BOOL(0);
        let mut uri = PWSTR::null();
        let op = unsafe {
            args.Cancel(&mut cancelled)?;
            let op = args.DownloadOperation()?;
            op.Uri(&mut uri)?;
            op
        };
        let url = take_pwstr(uri);
        if cancelled.as_bool() {
            return Ok(());
        }
        NATIVE_DOWNLOADS.with(|d| d.borrow_mut().push((url.clone(), op.clone())));
        let report = {
            let (f, url) = (f.clone(), url.clone());
            move |op: &ICoreWebView2DownloadOperation, speed: u64, failed: bool| {
                let (mut got, mut total) = (0i64, 0i64);
                unsafe {
                    let _ = op.BytesReceived(&mut got);
                    let _ = op.TotalBytesToReceive(&mut total);
                }
                f(url.clone(), got.max(0) as u64, total.max(0) as u64, speed, failed);
            }
        };
        let report = std::rc::Rc::new(report);
        let mut last = (std::time::Instant::now(), 0i64);
        let on_bytes = report.clone();
        let bytes = BytesReceivedChangedEventHandler::create(Box::new(move |op, _| {
            let Some(op) = op else { return Ok(()) };
            let secs = last.0.elapsed().as_secs_f64();
            let mut got = 0i64;
            unsafe { op.BytesReceived(&mut got)? };
            if secs >= 0.25 {
                let speed = ((got - last.1).max(0) as f64 / secs) as u64;
                last = (std::time::Instant::now(), got);
                on_bytes(&op, speed, false);
            }
            Ok(())
        }));
        let state = StateChangedEventHandler::create(Box::new(move |op, _| {
            let Some(op) = op else { return Ok(()) };
            let mut state = COREWEBVIEW2_DOWNLOAD_STATE::default();
            let mut reason = COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON::default();
            unsafe {
                op.State(&mut state)?;
                op.InterruptReason(&mut reason)?;
            }
            let paused = reason == COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_PAUSED;
            if state == COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS || paused {
                return Ok(());
            }
            NATIVE_DOWNLOADS.with(|d| d.borrow_mut().retain(|(u, _)| *u != url));
            report(&op, 0, state != COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED);
            Ok(())
        }));
        let mut token = 0i64;
        unsafe {
            op.add_BytesReceivedChanged(&bytes, &mut token)?;
            op.add_StateChanged(&state, &mut token)?;
        }
        Ok(())
    }));
    let mut token = 0i64;
    unsafe {
        let _ = w4.add_DownloadStarting(&handler, &mut token);
    }
}

/// Calls f(url) when the address changes without loading a new document.
pub fn on_same_document_nav(wv: &WebView, f: impl Fn(String) + 'static) {
    let handler = SourceChangedEventHandler::create(Box::new(move |sender, args| {
        let (Some(s), Some(args)) = (sender, args) else { return Ok(()) };
        let mut new_document = BOOL(0);
        let mut url = PWSTR::null();
        unsafe {
            args.IsNewDocument(&mut new_document)?;
            if !new_document.as_bool() {
                s.Source(&mut url)?;
                f(take_pwstr(url));
            }
        }
        Ok(())
    }));
    let mut token = 0i64;
    unsafe {
        let _ = wv.webview().add_SourceChanged(&handler, &mut token);
    }
}

pub fn set_muted(wv: &WebView, muted: bool) {
    if let Ok(w8) = wv.webview().cast::<ICoreWebView2_8>() {
        unsafe {
            let _ = w8.SetIsMuted(muted);
        }
    }
}

/// Fire-and-forget Chrome DevTools Protocol call.
pub fn cdp(wv: &WebView, method: &str, params: &serde_json::Value) {
    let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(|_, _| Ok(())));
    unsafe {
        let _ = wv.webview().CallDevToolsProtocolMethod(
            &HSTRING::from(method),
            &HSTRING::from(params.to_string()),
            &handler,
        );
    }
}

/// CDP call whose JSON result (None on failure) goes to `done`.
pub fn cdp_result(wv: &WebView, method: &str, params: &serde_json::Value, done: impl FnOnce(Option<serde_json::Value>) + 'static) {
    let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |res, json| {
        done(res.ok().and_then(|_| serde_json::from_str(&json).ok()));
        Ok(())
    }));
    unsafe {
        let _ = wv.webview().CallDevToolsProtocolMethod(
            &HSTRING::from(method),
            &HSTRING::from(params.to_string()),
            &handler,
        );
    }
}

/// Gives session cookies an expiry so WebView2 keeps them across restarts (Chrome's "continue where you left off").
pub fn keep_session_cookies(wv: &WebView) {
    let core = wv.webview();
    cdp_result(wv, "Network.getAllCookies", &serde_json::json!({}), move |res| {
        let now = std::time::UNIX_EPOCH.elapsed().map(|d| d.as_secs()).unwrap_or(0);
        let cookies = res.map(|r| persistable(&r, now + 30 * 24 * 3600)).unwrap_or_default();
        if cookies.is_empty() {
            return;
        }
        let params = serde_json::json!({ "cookies": cookies }).to_string();
        let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(|_, _| Ok(())));
        unsafe {
            let _ = core.CallDevToolsProtocolMethod(&HSTRING::from("Network.setCookies"), &HSTRING::from(params), &handler);
        }
    });
}

fn persistable(res: &serde_json::Value, expires: u64) -> Vec<serde_json::Value> {
    let all = res["cookies"].as_array().into_iter().flatten();
    all.filter(|c| c["session"] == true)
        .cloned()
        .map(|mut c| {
            c["expires"] = expires.into();
            c
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_session_cookies_get_an_expiry() {
        let res = serde_json::json!({"cookies": [{"name": "a", "session": true, "expires": -1}, {"name": "b", "session": false, "expires": 5}]});
        let out = super::persistable(&res, 100);
        assert_eq!(out.len(), 1);
        assert_eq!((out[0]["name"].as_str(), out[0]["expires"].as_u64()), (Some("a"), Some(100)));
    }
}

/// Runs JS as if the user had clicked (needed for requestPictureInPicture).
pub fn eval_with_gesture(wv: &WebView, js: &str) {
    cdp(
        wv,
        "Runtime.evaluate",
        &serde_json::json!({ "expression": js, "userGesture": true }),
    );
}

/// Per-site JS / user-agent rules. Takes effect on the next navigation.
pub fn set_site_settings(wv: &WebView, no_js: bool, mobile_ua: bool) {
    let Ok(settings) = (unsafe { wv.webview().Settings() }) else { return };
    unsafe {
        let _ = settings.SetIsScriptEnabled(!no_js);
    }
    let Ok(s2) = settings.cast::<ICoreWebView2Settings2>() else { return };
    let default_ua = DEFAULT_UA.get_or_init(|| {
        let mut raw = PWSTR::null();
        if unsafe { s2.UserAgent(&mut raw) }.is_ok() {
            take_pwstr(raw)
        } else {
            String::new()
        }
    });
    let ua = if mobile_ua { MOBILE_UA } else { default_ua.as_str() };
    if !ua.is_empty() {
        unsafe {
            let _ = s2.SetUserAgent(&HSTRING::from(ua));
        }
    }
}

const PERMISSION_KINDS: &[(&str, COREWEBVIEW2_PERMISSION_KIND)] = &[
    ("camera", COREWEBVIEW2_PERMISSION_KIND_CAMERA),
    ("microphone", COREWEBVIEW2_PERMISSION_KIND_MICROPHONE),
    ("geolocation", COREWEBVIEW2_PERMISSION_KIND_GEOLOCATION),
    ("notifications", COREWEBVIEW2_PERMISSION_KIND_NOTIFICATIONS),
    ("clipboard", COREWEBVIEW2_PERMISSION_KIND_CLIPBOARD_READ),
    ("sensors", COREWEBVIEW2_PERMISSION_KIND_OTHER_SENSORS),
    ("downloads", COREWEBVIEW2_PERMISSION_KIND_MULTIPLE_AUTOMATIC_DOWNLOADS),
    ("files", COREWEBVIEW2_PERMISSION_KIND_FILE_READ_WRITE),
    ("autoplay", COREWEBVIEW2_PERMISSION_KIND_AUTOPLAY),
    ("fonts", COREWEBVIEW2_PERMISSION_KIND_LOCAL_FONTS),
    ("midi", COREWEBVIEW2_PERMISSION_KIND_MIDI_SYSTEM_EXCLUSIVE_MESSAGES),
    ("windows", COREWEBVIEW2_PERMISSION_KIND_WINDOW_MANAGEMENT),
];

fn profile4(wv: &WebView) -> Option<ICoreWebView2Profile4> {
    let core13 = wv.webview().cast::<ICoreWebView2_13>().ok()?;
    let profile = unsafe { core13.Profile() }.ok()?;
    profile.cast::<ICoreWebView2Profile4>().ok()
}

/// (origin, kind, state) for every permission the user has decided on in this profile.
pub fn list_permissions(wv: &WebView, done: impl FnOnce(Vec<(String, String, String)>) + 'static) {
    let Some(p4) = profile4(wv) else {
        done(vec![]);
        return;
    };
    let handler = GetNonDefaultPermissionSettingsCompletedHandler::create(Box::new(
        move |_, coll| {
            let mut out = Vec::new();
            if let Some(coll) = coll {
                let mut count = 0u32;
                unsafe {
                    let _ = coll.Count(&mut count);
                }
                for i in 0..count {
                    let Ok(item) = (unsafe { coll.GetValueAtIndex(i) }) else { continue };
                    let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
                    let mut state = COREWEBVIEW2_PERMISSION_STATE::default();
                    let mut origin = PWSTR::null();
                    unsafe {
                        let _ = item.PermissionKind(&mut kind);
                        let _ = item.PermissionState(&mut state);
                        let _ = item.PermissionOrigin(&mut origin);
                    }
                    let Some((name, _)) = PERMISSION_KINDS.iter().find(|(_, k)| *k == kind) else {
                        continue;
                    };
                    let state = match state {
                        COREWEBVIEW2_PERMISSION_STATE_ALLOW => "allow",
                        COREWEBVIEW2_PERMISSION_STATE_DENY => "deny",
                        _ => "default",
                    };
                    out.push((take_pwstr(origin), name.to_string(), state.to_string()));
                }
            }
            out.sort();
            done(out);
            Ok(())
        },
    ));
    unsafe {
        let _ = p4.GetNonDefaultPermissionSettings(&handler);
    }
}

/// state: "allow" | "deny" | "default" (ask again).
pub fn set_permission(wv: &WebView, origin: &str, kind: &str, state: &str, done: impl FnOnce() + 'static) {
    let Some(p4) = profile4(wv) else { return };
    let Some((_, kind)) = PERMISSION_KINDS.iter().find(|(n, _)| *n == kind) else { return };
    let state = match state {
        "allow" => COREWEBVIEW2_PERMISSION_STATE_ALLOW,
        "deny" => COREWEBVIEW2_PERMISSION_STATE_DENY,
        _ => COREWEBVIEW2_PERMISSION_STATE_DEFAULT,
    };
    let handler = SetPermissionStateCompletedHandler::create(Box::new(move |_| {
        done();
        Ok(())
    }));
    unsafe {
        let _ = p4.SetPermissionState(*kind, &HSTRING::from(origin), state, &handler);
    }
}

/// Plain-text clipboard write (works whichever window has focus, unlike navigator.clipboard).
/// Windows Hello check (PIN / face / fingerprint) owned by `hwnd`.
/// shortcut: without Hello configured we fall back to the Windows session (DPAPI) as the only gate; add a master password if that is not enough.
pub fn verify_user(hwnd: isize, message: &str) -> bool {
    use windows::Security::Credentials::UI::{
        UserConsentVerificationResult, UserConsentVerifier, UserConsentVerifierAvailability,
    };
    use windows::Win32::System::WinRT::IUserConsentVerifierInterop;
    let available = UserConsentVerifier::CheckAvailabilityAsync().and_then(|op| op.join());
    if !matches!(available, Ok(UserConsentVerifierAvailability::Available)) {
        return true;
    }
    let Ok(interop) = windows::core::factory::<UserConsentVerifier, IUserConsentVerifierInterop>() else {
        return false;
    };
    let op: windows::core::Result<windows_future::IAsyncOperation<UserConsentVerificationResult>> = unsafe {
        interop.RequestVerificationForWindowAsync(
            windows::Win32::Foundation::HWND(hwnd as _),
            &HSTRING::from(message),
        )
    };
    matches!(op.and_then(|o| o.join()), Ok(UserConsentVerificationResult::Verified))
}

/// Copies a secret kept out of clipboard history / cloud sync; returns the clipboard sequence number to clear it later.
pub fn set_clipboard_secret(text: &str) -> Option<u32> {
    use windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber;
    clipboard_put(text, true).then(|| unsafe { GetClipboardSequenceNumber() })
}

/// Empties the clipboard only if nothing was copied since `seq`.
pub fn clear_clipboard_if(seq: u32) {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardSequenceNumber, OpenClipboard,
    };
    unsafe {
        if GetClipboardSequenceNumber() == seq && OpenClipboard(std::ptr::null_mut()) != 0 {
            EmptyClipboard();
            CloseClipboard();
        }
    }
}

pub fn set_clipboard(text: &str) -> bool {
    clipboard_put(text, false)
}

fn clipboard_put(text: &str, secret: bool) -> bool {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return false;
        }
        EmptyClipboard();
        let mem = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2);
        let ptr = if mem.is_null() { std::ptr::null_mut() } else { GlobalLock(mem) as *mut u16 };
        if ptr.is_null() {
            if !mem.is_null() {
                GlobalFree(mem);
            }
            CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        GlobalUnlock(mem);
        let ok = !SetClipboardData(CF_UNICODETEXT as u32, mem).is_null();
        if !ok {
            GlobalFree(mem);
        } else if secret {
            use windows_sys::Win32::System::DataExchange::RegisterClipboardFormatW;
            for name in ["ExcludeClipboardContentFromMonitorProcessing", "CanIncludeInClipboardHistory", "CanUploadToCloudClipboard"] {
                let wname: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
                let fmt = RegisterClipboardFormatW(wname.as_ptr());
                let m = GlobalAlloc(GMEM_MOVEABLE, 4);
                let p = if m.is_null() { std::ptr::null_mut() } else { GlobalLock(m) as *mut u32 };
                if p.is_null() {
                    continue;
                }
                *p = 0; // DWORD 0 = "do not include"
                GlobalUnlock(m);
                if SetClipboardData(fmt, m).is_null() {
                    GlobalFree(m);
                }
            }
        }
        CloseClipboard();
        ok
    }
}

// ---------------------------------------------------------------------------
// Default Browser Registration & Detection (Windows HKCU — no admin required)
// ---------------------------------------------------------------------------

#[link(name = "advapi32")]
extern "system" {
    fn RegCreateKeyExW(
        hkey: isize,
        subkey: *const u16,
        reserved: u32,
        class: *const u16,
        options: u32,
        sam: u32,
        sec: *const std::ffi::c_void,
        result: *mut isize,
        disposition: *mut u32,
    ) -> i32;
    fn RegSetValueExW(
        hkey: isize,
        name: *const u16,
        reserved: u32,
        kind: u32,
        data: *const u8,
        cb_data: u32,
    ) -> i32;
    fn RegGetValueW(
        hkey: isize,
        subkey: *const u16,
        value: *const u16,
        flags: u32,
        kind: *mut u32,
        data: *mut u8,
        cb_data: *mut u32,
    ) -> i32;
    fn RegCloseKey(hkey: isize) -> i32;
}

#[link(name = "shell32")]
extern "system" {
    fn SHChangeNotify(event_id: i32, flags: u32, item1: *const std::ffi::c_void, item2: *const std::ffi::c_void);
    fn ShellExecuteW(
        hwnd: isize,
        op: *const u16,
        file: *const u16,
        params: *const u16,
        dir: *const u16,
        show: i32,
    ) -> isize;
}

const HKEY_CURRENT_USER: isize = 0x80000001u32 as isize;
const KEY_WRITE: u32 = 0x20006;
const REG_SZ: u32 = 1;
const RRF_RT_REG_SZ: u32 = 0x00000002;
const SHCNE_ASSOCCHANGED: i32 = 0x08000000;

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn reg_set_sz(subkey: &str, name: Option<&str>, value: &str) {
    let wkey = to_wide(subkey);
    let wname = name.map(to_wide);
    let wval = to_wide(value);
    let mut hkey: isize = 0;
    unsafe {
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            wkey.as_ptr(),
            0,
            std::ptr::null(),
            0,
            KEY_WRITE,
            std::ptr::null(),
            &mut hkey,
            std::ptr::null_mut(),
        ) == 0
        {
            let name_ptr = wname.as_ref().map_or(std::ptr::null(), |v| v.as_ptr());
            let _ = RegSetValueExW(
                hkey,
                name_ptr,
                0,
                REG_SZ,
                wval.as_ptr() as *const u8,
                (wval.len() * 2) as u32,
            );
            let _ = RegCloseKey(hkey);
        }
    }
}

fn reg_get_sz(subkey: &str, name: &str) -> Option<String> {
    let wkey = to_wide(subkey);
    let wname = to_wide(name);
    let mut buf = [0u16; 256];
    let mut cb = (buf.len() * 2) as u32;
    unsafe {
        if RegGetValueW(
            HKEY_CURRENT_USER,
            wkey.as_ptr(),
            wname.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut u8,
            &mut cb,
        ) == 0
        {
            let len = (cb as usize / 2).saturating_sub(1);
            return Some(String::from_utf16_lossy(&buf[..len]));
        }
    }
    None
}

/// Registers Qrk in HKCU so Windows 10/11 lists it in Default Apps for http/https/html.
pub fn register_default_browser() {
    let Ok(exe_path) = std::env::current_exe() else {
        return;
    };
    let exe = exe_path.to_string_lossy().to_string();
    let icon = format!("\"{exe}\",0");
    let open_cmd = format!("\"{exe}\" \"%1\"");
    let launch_cmd = format!("\"{exe}\"");

    // ProgID for URLs & HTML files
    reg_set_sz(r"Software\Classes\QrkHTML", None, "Qrk HTML Document");
    reg_set_sz(r"Software\Classes\QrkHTML", Some("URL Protocol"), "");
    reg_set_sz(r"Software\Classes\QrkHTML\DefaultIcon", None, &icon);
    reg_set_sz(r"Software\Classes\QrkHTML\shell\open\command", None, &open_cmd);

    // StartMenuInternet client registration & Capabilities
    reg_set_sz(r"Software\Clients\StartMenuInternet\Qrk", None, "Qrk");
    reg_set_sz(r"Software\Clients\StartMenuInternet\Qrk\DefaultIcon", None, &icon);
    reg_set_sz(r"Software\Clients\StartMenuInternet\Qrk\shell\open\command", None, &launch_cmd);

    let cap = r"Software\Clients\StartMenuInternet\Qrk\Capabilities";
    reg_set_sz(cap, Some("ApplicationName"), "Qrk");
    reg_set_sz(cap, Some("ApplicationDescription"), "Navegador web rápido y minimalista");
    reg_set_sz(cap, Some("ApplicationIcon"), &icon);

    let url_assoc = r"Software\Clients\StartMenuInternet\Qrk\Capabilities\URLAssociations";
    reg_set_sz(url_assoc, Some("http"), "QrkHTML");
    reg_set_sz(url_assoc, Some("https"), "QrkHTML");

    let file_assoc = r"Software\Clients\StartMenuInternet\Qrk\Capabilities\FileAssociations";
    for ext in [".htm", ".html", ".shtml", ".xhtml", ".xht", ".webp", ".svg"] {
        reg_set_sz(file_assoc, Some(ext), "QrkHTML");
    }

    // RegisteredApplications entry (makes Qrk visible in Windows Default Apps)
    reg_set_sz(r"Software\RegisteredApplications", Some("Qrk"), cap);

    // App Paths
    reg_set_sz(
        r"Software\Microsoft\Windows\CurrentVersion\App Paths\qrk.exe",
        None,
        &exe,
    );

    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED, 0, std::ptr::null(), std::ptr::null());
    }
}

/// Returns true if Qrk (`QrkHTML`) is currently Windows' default handler for https:// links.
pub fn is_default_browser() -> bool {
    reg_get_sz(
        r"Software\Microsoft\Windows\Shell\Associations\UrlAssociations\https\UserChoice",
        "ProgId",
    )
    .is_some_and(|id| id.eq_ignore_ascii_case("QrkHTML"))
}

/// Ensures Qrk is registered and opens Windows Default Apps directly to Qrk's page.
pub fn open_default_browser_settings() {
    register_default_browser();
    let uri = to_wide("ms-settings:defaultapps?registeredAppUser=Qrk");
    let open = to_wide("open");
    unsafe {
        ShellExecuteW(0, open.as_ptr(), uri.as_ptr(), std::ptr::null(), std::ptr::null(), 1);
    }
}
