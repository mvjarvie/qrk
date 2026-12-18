//! Minimal password vault: Chromium import, DPAPI-encrypted storage, autofill script.
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Credential {
    pub origin: String,
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub last_used: u64,
}

/// "https://host/" for http(s) URLs or bare hosts typed by the user; None if there is no host.
pub fn origin_of(url: &str) -> Option<String> {
    let url = url.trim();
    let full = if url.contains("://") {
        url.to_string()
    } else {
        // "javascript:…", "data:…" have no "://"; a bare "host:port" is still allowed
        if url.split_once(':').is_some_and(|(_, rest)| !rest.starts_with(|c: char| c.is_ascii_digit())) {
            return None;
        }
        format!("https://{url}")
    };
    let scheme = full.split("://").next()?.to_ascii_lowercase();
    if scheme != "https" && scheme != "http" {
        return None;
    }
    let host = crate::features::host_of(&full);
    (!host.is_empty()).then(|| format!("{scheme}://{host}/"))
}

/// True when both URLs have the same scheme and host.
pub fn same_origin(a: &str, b: &str) -> bool {
    let o = origin_of(a);
    o.is_some() && o == origin_of(b)
}

/// Unguessable id that binds an in-page prompt to the pending request.
pub fn token() -> String {
    use aes_gcm::aead::{rand_core::RngCore, OsRng};
    format!("{:016x}{:016x}", OsRng.next_u64(), OsRng.next_u64())
}

/// Adds new (origin, username) pairs and refreshes changed passwords. Returns (added, updated).
pub fn upsert(list: &mut Vec<Credential>, items: Vec<Credential>) -> (usize, usize) {
    let (mut added, mut updated) = (0, 0);
    for c in items {
        match list
            .iter_mut()
            .find(|x| x.origin == c.origin && x.username == c.username)
        {
            Some(x) if x.password != c.password => {
                x.password = c.password;
                x.last_used = x.last_used.max(c.last_used);
                updated += 1;
            }
            Some(_) => {}
            None => {
                list.push(c);
                added += 1;
            }
        }
    }
    (added, updated)
}

/// Same scheme and host (ignoring "www."), so http pages never get https passwords.
pub fn origin_matches(origin: &str, page_url: &str) -> bool {
    let scheme = |u: &str| u.split("://").next().unwrap_or("").to_ascii_lowercase();
    let host = |u: &str| crate::features::host_of(u).trim_start_matches("www.").to_string();
    let h = host(page_url);
    !h.is_empty() && scheme(origin) == scheme(page_url) && host(origin) == h
}

pub fn load(path: &Path) -> Vec<Credential> {
    std::fs::read(path)
        .ok()
        .and_then(|b| dpapi::unprotect(&b))
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn save(path: &Path, list: &[Credential]) -> bool {
    let Ok(json) = serde_json::to_vec(list) else { return false };
    let Some(enc) = dpapi::protect(&json) else { return false };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    std::fs::write(path, enc).is_ok()
}

/// Reads "Login Data" of a Chromium profile. Works for v10/v11 (DPAPI key); v20 (Chrome app-bound) is skipped.
pub fn import_chromium(profile: &Path) -> Result<Vec<Credential>, String> {
    use aes_gcm::aead::{Aead, KeyInit};
    use base64::Engine;
    let local_state = [profile.join("Local State"), profile.join("..").join("Local State")]
        .into_iter()
        .find(|p| p.exists())
        .ok_or("no se encontró Local State")?;
    let ls: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&local_state).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    let key = ls["os_crypt"]["encrypted_key"]
        .as_str()
        .and_then(|s| base64::engine::general_purpose::STANDARD.decode(s).ok())
        .filter(|k| k.starts_with(b"DPAPI"))
        .and_then(|k| dpapi::unprotect(&k[5..]))
        .ok_or("no se pudo descifrar la clave del navegador")?;
    let cipher = aes_gcm::Aes256Gcm::new_from_slice(&key).map_err(|e| e.to_string())?;

    let tmp = std::env::temp_dir().join(format!("qrk_pw_{}.sqlite", token()));
    std::fs::copy(profile.join("Login Data"), &tmp).map_err(|e| format!("Login Data: {e}"))?;
    let rows: Result<Vec<(String, String, Vec<u8>)>, String> = (|| {
        let conn = rusqlite::Connection::open(&tmp).map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare("SELECT origin_url, username_value, password_value FROM logins WHERE blacklisted_by_user = 0")
            .map_err(|e| e.to_string())?;
        let it = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(|e| e.to_string())?;
        Ok(it.flatten().collect())
    })();
    let _ = std::fs::remove_file(&tmp);

    let mut out = Vec::new();
    let mut app_bound = 0;
    for (origin, username, blob) in rows? {
        if !origin.starts_with("http") {
            continue;
        }
        let plain = if blob.starts_with(b"v10") || blob.starts_with(b"v11") {
            if blob.len() < 15 {
                continue;
            }
            cipher
                .decrypt(aes_gcm::Nonce::from_slice(&blob[3..15]), &blob[15..])
                .ok()
        } else if blob.starts_with(b"v20") {
            app_bound += 1;
            None
        } else {
            dpapi::unprotect(&blob)
        };
        if let Some(pw) = plain.and_then(|p| String::from_utf8(p).ok()).filter(|p| !p.is_empty()) {
            out.push(Credential { origin, username, password: pw, last_used: 0 });
        }
    }
    if out.is_empty() && app_bound > 0 {
        return Err("este navegador usa cifrado app-bound (no exportable)".into());
    }
    Ok(out)
}

const FILL_JS: &str = r#"(() => {
  const [U, P, F] = __ARGS__;
  const vis = (el) => el.getClientRects().length > 0 && !el.disabled && !el.readOnly;
  const pws = [...document.querySelectorAll('input[type=password]')].filter(vis);
  const pw = pws[0];
  if (!pw) return;
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set;
  const put = (el, v) => {
    setter.call(el, v);
    el.dispatchEvent(new Event('input', { bubbles: true }));
    el.dispatchEvent(new Event('change', { bubbles: true }));
  };
  const scope = pw.form || document;
  let user = null;
  for (const c of scope.querySelectorAll('input[type=email],input[type=text],input[type=tel],input:not([type])')) {
    if (vis(c) && (c.compareDocumentPosition(pw) & Node.DOCUMENT_POSITION_FOLLOWING)) user = c;
  }
  if (user && U && (F || !user.value)) put(user, U);
  if (F || !pw.value) put(pw, P);
})();"#;

/// Script that fills the first visible login form (force: overwrite typed values). Values go in as one JSON array (no injection).
pub fn fill_script(username: &str, password: &str, force: bool) -> String {
    let args = serde_json::to_string(&(username, password, force)).unwrap_or_else(|_| "[]".into());
    FILL_JS.replace("__ARGS__", &args)
}

#[cfg(target_os = "windows")]
mod dpapi {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPT_INTEGER_BLOB,
    };

    fn run(data: &[u8], protect: bool) -> Option<Vec<u8>> {
        let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
        let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        // SAFETY: input points at a live slice; on success out is LocalAlloc'd by the API and freed below.
        unsafe {
            let ok = if protect {
                CryptProtectData(&input, std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(), 0, &mut out)
            } else {
                CryptUnprotectData(&input, std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), std::ptr::null(), 0, &mut out)
            };
            if ok == 0 || out.pbData.is_null() {
                return None;
            }
            let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
            LocalFree(out.pbData as _);
            Some(v)
        }
    }
    pub fn protect(d: &[u8]) -> Option<Vec<u8>> { run(d, true) }
    pub fn unprotect(d: &[u8]) -> Option<Vec<u8>> { run(d, false) }
}

#[cfg(not(target_os = "windows"))]
mod dpapi {
    // shortcut: no keychain backend outside Windows, vault is disabled there.
    pub fn protect(_: &[u8]) -> Option<Vec<u8>> { None }
    pub fn unprotect(_: &[u8]) -> Option<Vec<u8>> { None }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn c(o: &str, u: &str, p: &str) -> Credential {
        Credential { origin: o.into(), username: u.into(), password: p.into(), last_used: 0 }
    }

    #[test]
    fn upsert_dedups_and_updates() {
        let mut l = vec![];
        assert_eq!(upsert(&mut l, vec![c("https://a.com/", "x", "1"), c("https://a.com/", "y", "2")]), (2, 0));
        assert_eq!(upsert(&mut l, vec![c("https://a.com/", "x", "1"), c("https://a.com/", "y", "3")]), (0, 1));
        assert_eq!(l.len(), 2);
        assert_eq!(l[1].password, "3");
    }

    #[test]
    fn origin_matching_is_strict() {
        assert!(origin_matches("https://www.a.com/login", "https://a.com/x"));
        assert!(!origin_matches("https://a.com/", "http://a.com/"));
        assert!(!origin_matches("https://a.com/", "https://evil-a.com/"));
        assert!(!origin_matches("https://a.com/", "https://a.com.evil.net/"));
        assert!(!origin_matches("https://a.com/", "about:blank"));
        assert_eq!(origin_of("github.com").as_deref(), Some("https://github.com/"));
        assert_eq!(origin_of("http://x.org/login?a=1").as_deref(), Some("http://x.org/"));
        assert_eq!(origin_of("javascript:alert(1)"), None);
        assert_eq!(origin_of(""), None);
    }

    #[test]
    fn spa_url_cannot_pose_as_another_site() {
        assert!(same_origin("https://a.com/x/y", "https://a.com/login"));
        assert!(!same_origin("https://bank.com/", "https://evil.net/page"));
        assert!(!same_origin("http://a.com/", "https://a.com/"));
        assert!(!same_origin("https://a.com.evil.net/", "https://a.com/"));
        assert!(!same_origin("about:blank", "about:blank"));
    }

    #[test]
    fn fill_script_escapes_values() {
        let s = fill_script("a\"]; alert(1); //", "__ARGS__</script>", false);
        assert!(s.contains(r#"const [U, P, F] = ["a\"]; alert(1); //","#));
        assert_eq!(s.matches("__ARGS__").count(), 1);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn vault_roundtrip() {
        let p = std::env::temp_dir().join(format!("qrk_vault_test_{}.dat", std::process::id()));
        let l = vec![c("https://a.com/", "x", "secret")];
        assert!(save(&p, &l));
        assert!(!std::fs::read(&p).unwrap().windows(6).any(|w| w == b"secret"));
        assert_eq!(load(&p), l);
        let _ = std::fs::remove_file(p);
    }
}
