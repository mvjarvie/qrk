//! Commands an untrusted web page may send to the browser. Anything not listed here is rejected.
use serde::Deserialize;

/// Strict, non-privileged IPC command whitelist accepted from untrusted web content tabs.
#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ContentIpcCmd {
    Translate { seq: usize, texts: Vec<String> },
    Navigate { input: String },
    StartShown,
    Prerender { input: String },
    Preconnect { input: String },
    HotkeyPalette { new_tab: bool },
    ReopenClosedTab,
    SetQuickLinks { links: Vec<(String, String)> },
    NewPrivateTab,
    OpenDevtools,
    HotkeySettingsPane { pane: String },
    HotkeyCloseTab,
    ToggleBookmark,
    ZoomDelta { delta: f64 },
    ZoomReset,
    CycleTab { reverse: bool },
    SelectTabIndex { index: usize },
    ToggleLayout,
    TogglePin,
    CycleMaterial,
    GoHome,
    EdgeHit { edge: String },
    ResizeWindow { direction: String },
    DragWindow,
    Maximize,
    RequestWebStyle { host: String },
    SpaUrlChanged { url: String },
    CopyCleanLink,
    OpenBackground { url: String },
    PageText { text: String },
    PageLang { lang: String },
    Painted,
    LoginForm,
    LoginSubmit { username: String, password: String },
    PwAnswer { token: String, action: String },
}

#[cfg(test)]
mod tests {
    use super::ContentIpcCmd;

    fn camel_to_snake(s: &str) -> String {
        let mut o = String::new();
        for (i, c) in s.chars().enumerate() {
            if c.is_ascii_uppercase() && i > 0 {
                o.push('_');
            }
            o.push(c.to_ascii_lowercase());
        }
        o
    }

    fn variants(src: &str, header: &str) -> Vec<String> {
        let src = &src.replace("\r\n", "\n");
        let start = src.find(header).expect("enum not found") + header.len();
        let body = &src[start..src[start..].find("\n}\n").unwrap() + start];
        body.lines()
            .filter(|l| l.starts_with("    ") && !l.starts_with("     ") && l.trim_start().starts_with(|c: char| c.is_ascii_uppercase()))
            .map(|l| camel_to_snake(l.trim_start().split(|c: char| !c.is_alphanumeric()).next().unwrap()))
            .collect()
    }

    /// Whatever the privileged UI enum gains, a web page must not be able to send it.
    #[test]
    fn web_pages_cannot_send_any_ui_command() {
        let content = variants(include_str!("ipc.rs"), "pub enum ContentIpcCmd {");
        let ui = variants(include_str!("main.rs"), "enum IpcCmd {");
        assert!(content.len() > 20 && ui.len() > 50, "parsed {} / {}", content.len(), ui.len());
        for name in ui.iter().filter(|n| !content.contains(n)) {
            let json = format!(r#"{{"cmd":"{name}"}}"#);
            let err = serde_json::from_str::<ContentIpcCmd>(&json).unwrap_err().to_string();
            assert!(err.contains("unknown variant"), "{name} reachable from web pages: {err}");
        }
    }

    #[test]
    fn content_commands_that_touch_passwords_or_navigation_need_their_fields() {
        for json in [
            r#"{"cmd":"login_submit"}"#,
            r#"{"cmd":"login_submit","username":"u"}"#,
            r#"{"cmd":"pw_answer","token":"t"}"#,
            r#"{"cmd":"navigate"}"#,
            r#"{"cmd":"open_background","url":5}"#,
            r#"{"cmd":"spa_url_changed"}"#,
        ] {
            assert!(serde_json::from_str::<ContentIpcCmd>(json).is_err(), "{json}");
        }
        assert!(serde_json::from_str::<ContentIpcCmd>(r#"{"cmd":"login_form"}"#).is_ok());
        assert!(serde_json::from_str::<ContentIpcCmd>(r#"{"cmd":"pw_answer","token":"t","action":"never"}"#).is_ok());
    }
}
