//! macOS versions of the few platform helpers the password manager needs.
use std::io::Write;
use std::process::{Command, Stdio};

/// Asks for the Mac account password (or Touch ID where macOS offers it) through the system dialog.
pub fn verify_user(_hwnd: isize, message: &str) -> bool {
    let msg = message.replace('\\', "").replace('"', "'");
    let script = format!("do shell script \"true\" with prompt \"{msg}\" with administrator privileges");
    Command::new("osascript").args(["-e", &script]).status().is_ok_and(|s| s.success())
}

pub fn set_clipboard(text: &str) -> bool {
    let Ok(mut child) = Command::new("pbcopy").stdin(Stdio::piped()).spawn() else { return false };
    let wrote = child.stdin.take().is_some_and(|mut i| i.write_all(text.as_bytes()).is_ok());
    wrote && child.wait().is_ok_and(|s| s.success())
}

fn hash(text: &str) -> u32 {
    text.bytes().fold(2166136261u32, |h, b| (h ^ b as u32).wrapping_mul(16777619))
}

/// Returns a fingerprint of the secret so it can be cleared later only if still there.
pub fn set_clipboard_secret(text: &str) -> Option<u32> {
    set_clipboard(text).then(|| hash(text))
}

pub fn clear_clipboard_if(seq: u32) {
    let Ok(out) = Command::new("pbpaste").output() else { return };
    if hash(&String::from_utf8_lossy(&out.stdout)) == seq {
        set_clipboard("");
    }
}

pub fn register_default_browser() {}

pub fn is_default_browser() -> bool {
    false
}

pub fn open_default_browser_settings() {
    let _ = Command::new("open")
        .arg("x-apple.systempreferences:com.apple.Desktop-Settings.extension")
        .spawn();
}
