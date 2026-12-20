use base64::Engine as _;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

#[derive(Debug, Clone, Serialize)]
pub struct ExtensionInfo {
    pub id: String,
    pub runtime_id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub enabled: bool,
    pub icon_data: String,
    pub popup_path: String,
    pub from_store: bool,
}

static RUNTIME_IDS: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();

fn runtime_ids() -> &'static RwLock<HashMap<String, String>> {
    RUNTIME_IDS.get_or_init(|| RwLock::new(HashMap::new()))
}

// Compact FIPS 180-4 SHA-256 for Chromium CRX3 key -> 32-char extension ID (a..p) derivation.
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64) * 8;
    let mut padded = Vec::with_capacity(((data.len() + 9 + 63) / 64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (dst, add) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *dst = dst.wrapping_add(add);
        }
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn mpdecimal_id(first16: &[u8]) -> String {
    let mut out = String::with_capacity(32);
    for &b in first16.iter().take(16) {
        out.push((b'a' + (b >> 4)) as char);
        out.push((b'a' + (b & 0x0f)) as char);
    }
    out
}

fn ext_id_from_der_pubkey(der: &[u8]) -> String {
    let digest = sha256(der);
    mpdecimal_id(&digest[..16])
}

fn compute_manifest_key_id(json: &serde_json::Value) -> Option<String> {
    let key_b64 = json.get("key")?.as_str()?.trim();
    let der = base64::engine::general_purpose::STANDARD.decode(key_b64).ok()?;
    if der.is_empty() {
        return None;
    }
    Some(ext_id_from_der_pubkey(&der))
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut val = 0u64;
    let mut shift = 0u32;
    while *pos < buf.len() && shift < 64 {
        let b = buf[*pos];
        *pos += 1;
        val |= ((b & 0x7f) as u64) << shift;
        if (b & 0x80) == 0 {
            return Some(val);
        }
        shift += 7;
    }
    None
}

/// Extracts the extension's SubjectPublicKeyInfo (base64) from a CRX2 or CRX3 binary header
/// so injecting `"key"` into `manifest.json` preserves the official Chrome Web Store 32-char ID.
fn extract_crx_public_key_b64(bytes: &[u8], expected_id: Option<&str>) -> Option<String> {
    debug_assert_eq!(
        sha256(b"abc")[..4],
        [0xba, 0x78, 0x16, 0xbf],
        "sha256 self-check"
    );
    if bytes.len() < 16 || &bytes[0..4] != b"Cr24" {
        return None;
    }
    let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if version == 2 {
        let pk_len = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
        if pk_len == 0 || 16 + pk_len > bytes.len() {
            return None;
        }
        return Some(base64::engine::general_purpose::STANDARD.encode(&bytes[16..16 + pk_len]));
    }
    if version != 3 {
        return None;
    }
    let header_len = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    if header_len == 0 || 12 + header_len > bytes.len() {
        return None;
    }
    let hdr = &bytes[12..12 + header_len];
    let mut pos = 0usize;
    let mut keys: Vec<&[u8]> = Vec::new();
    let mut signed_crx_id: Option<String> = None;

    while pos < hdr.len() {
        let tag = read_varint(hdr, &mut pos)?;
        let wire = tag & 7;
        let field = tag >> 3;
        match wire {
            0 => {
                let _ = read_varint(hdr, &mut pos)?;
            }
            1 => pos = pos.checked_add(8)?,
            5 => pos = pos.checked_add(4)?,
            2 => {
                let len = read_varint(hdr, &mut pos)? as usize;
                let end = pos.checked_add(len)?;
                if end > hdr.len() {
                    break;
                }
                let sub = &hdr[pos..end];
                if field == 2 || field == 3 {
                    // AsymmetricKeyProof: field 1 = public_key
                    let mut sp = 0usize;
                    while sp < sub.len() {
                        let Some(stag) = read_varint(sub, &mut sp) else { break };
                        let swire = stag & 7;
                        let sfield = stag >> 3;
                        if swire == 2 {
                            let Some(slen) = read_varint(sub, &mut sp) else { break };
                            let send = sp + slen as usize;
                            if send > sub.len() {
                                break;
                            }
                            if sfield == 1 && slen > 0 {
                                keys.push(&sub[sp..send]);
                            }
                            sp = send;
                        } else if swire == 0 {
                            let _ = read_varint(sub, &mut sp);
                        } else {
                            break;
                        }
                    }
                } else if field == 10000 {
                    // SignedData: field 1 = crx_id (16 bytes)
                    let mut sp = 0usize;
                    while sp < sub.len() {
                        let Some(stag) = read_varint(sub, &mut sp) else { break };
                        if (stag & 7) == 2 {
                            let Some(slen) = read_varint(sub, &mut sp) else { break };
                            let send = sp + slen as usize;
                            if send <= sub.len() && (stag >> 3) == 1 && slen == 16 {
                                signed_crx_id = Some(mpdecimal_id(&sub[sp..send]));
                            }
                            sp = send;
                        } else if (stag & 7) == 0 {
                            let _ = read_varint(sub, &mut sp);
                        } else {
                            break;
                        }
                    }
                }
                pos = end;
            }
            _ => break,
        }
    }

    let want = expected_id
        .map(|s| s.to_ascii_lowercase())
        .or(signed_crx_id);
    if let Some(ref target_id) = want {
        for pk in &keys {
            if ext_id_from_der_pubkey(pk) == *target_id {
                return Some(base64::engine::general_purpose::STANDARD.encode(pk));
            }
        }
    }
    keys.first()
        .map(|pk| base64::engine::general_purpose::STANDARD.encode(pk))
}

fn ensure_manifest_key(target: &Path, key_b64: Option<&str>) {
    let Some(key_b64) = key_b64 else { return };
    let manifest_path = target.join("manifest.json");
    let Ok(raw) = std::fs::read_to_string(&manifest_path) else { return };
    let clean = raw.trim_start_matches('\u{feff}');
    let Ok(mut val) = serde_json::from_str::<serde_json::Value>(clean) else { return };
    if let Some(obj) = val.as_object_mut() {
        if !obj.contains_key("key") {
            obj.insert("key".to_string(), serde_json::Value::String(key_b64.to_string()));
            if let Ok(pretty) = serde_json::to_string_pretty(&val) {
                let _ = std::fs::write(&manifest_path, pretty);
            }
        }
    }
}

pub fn enabled_dir(data_dir: &Path) -> PathBuf {
    let p = data_dir.join("extensions");
    let _ = std::fs::create_dir_all(&p);
    p
}

pub fn disabled_dir(data_dir: &Path) -> PathBuf {
    let p = data_dir.join("extensions_disabled");
    let _ = std::fs::create_dir_all(&p);
    p
}

fn load_locale_messages(folder: &Path, default_locale: Option<&str>) -> HashMap<String, String> {
    let mut candidates: Vec<&str> = vec!["es", "es_419", "en", "en_US", "en_GB"];
    if let Some(dl) = default_locale {
        if !candidates.contains(&dl) {
            candidates.push(dl);
        }
    }
    for loc in candidates {
        let p = folder.join("_locales").join(loc).join("messages.json");
        if let Ok(raw) = std::fs::read_to_string(&p) {
            let clean = raw.trim_start_matches('\u{feff}');
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(clean) {
                if let Some(obj) = val.as_object() {
                    let mut map = HashMap::new();
                    for (k, v) in obj {
                        if let Some(msg) = v.get("message").and_then(|m| m.as_str()) {
                            map.insert(k.to_ascii_lowercase(), msg.to_string());
                        }
                    }
                    if !map.is_empty() {
                        return map;
                    }
                }
            }
        }
    }
    HashMap::new()
}

/// Collects all possible localized names for an extension so WebView2's `ext.Name()`
/// matches reliably even when WebView2's UI locale differs from Qrk's locale.
fn all_localized_names(folder: &Path, raw_name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Some(msg_key) = raw_name
        .strip_prefix("__MSG_")
        .and_then(|s| s.strip_suffix("__"))
        .map(|s| s.to_ascii_lowercase())
    else {
        if !raw_name.is_empty() {
            out.push(raw_name.to_ascii_lowercase());
        }
        return out;
    };
    let Ok(entries) = std::fs::read_dir(folder.join("_locales")) else {
        return out;
    };
    for e in entries.flatten() {
        let p = e.path().join("messages.json");
        if let Ok(raw) = std::fs::read_to_string(&p) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}')) {
                if let Some(obj) = val.as_object() {
                    for (k, v) in obj {
                        if k.eq_ignore_ascii_case(&msg_key) {
                            if let Some(m) = v.get("message").and_then(|x| x.as_str()) {
                                let low = m.to_ascii_lowercase();
                                if !low.is_empty() && !out.contains(&low) {
                                    out.push(low);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

fn resolve_msg(raw: &str, msgs: &HashMap<String, String>) -> String {
    if let Some(inner) = raw.strip_prefix("__MSG_").and_then(|s| s.strip_suffix("__")) {
        if let Some(found) = msgs.get(&inner.to_ascii_lowercase()) {
            return found.clone();
        }
    }
    raw.to_string()
}

fn pick_icon_rel(json: &serde_json::Value) -> Option<String> {
    let check_obj = |obj: &serde_json::Map<String, serde_json::Value>| -> Option<String> {
        for size in ["32", "48", "64", "128", "16", "24", "96", "256"] {
            if let Some(s) = obj.get(size).and_then(|v| v.as_str()) {
                return Some(s.to_string());
            }
        }
        obj.values().find_map(|v| v.as_str().map(|s| s.to_string()))
    };

    for section in ["action", "browser_action"] {
        if let Some(ico) = json.get(section).and_then(|a| a.get("default_icon")) {
            if let Some(s) = ico.as_str() {
                return Some(s.to_string());
            }
            if let Some(obj) = ico.as_object() {
                if let Some(p) = check_obj(obj) {
                    return Some(p);
                }
            }
        }
    }
    if let Some(obj) = json.get("icons").and_then(|i| i.as_object()) {
        return check_obj(obj);
    }
    None
}

fn read_icon_data_url(folder: &Path, rel: &str) -> String {
    let clean = rel.trim_start_matches('/').trim_start_matches('\\');
    let path = folder.join(clean);
    let Ok(bytes) = std::fs::read(&path) else {
        return String::new();
    };
    if bytes.is_empty() || bytes.len() > 256 * 1024 {
        return String::new();
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("png")
        .to_ascii_lowercase();
    let mime = match ext.as_str() {
        "svg" => "image/svg+xml",
        "webp" => "image/webp",
        "jpg" | "jpeg" => "image/jpeg",
        _ => "image/png",
    };
    let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
    format!("data:{mime};base64,{b64}")
}

fn pick_popup_path(json: &serde_json::Value) -> String {
    let candidates = [
        json.get("action").and_then(|a| a.get("default_popup")),
        json.get("browser_action").and_then(|a| a.get("default_popup")),
        json.get("options_ui").and_then(|o| o.get("page")),
        json.get("options_page"),
    ];
    for c in candidates.into_iter().flatten() {
        if let Some(s) = c.as_str() {
            let trimmed = s.trim().trim_start_matches('/');
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    String::new()
}

fn read_ext_info(folder: &Path, enabled: bool) -> Option<ExtensionInfo> {
    let manifest_path = folder.join("manifest.json");
    if !manifest_path.exists() {
        return None;
    }
    let id = folder.file_name()?.to_string_lossy().into_owned();
    let raw = std::fs::read_to_string(&manifest_path).ok()?;
    let clean = raw.trim_start_matches('\u{feff}');
    let json: serde_json::Value = serde_json::from_str(clean).ok()?;
    let default_locale = json.get("default_locale").and_then(|v| v.as_str());
    let msgs = load_locale_messages(folder, default_locale);

    let raw_name = json.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let name = Some(resolve_msg(raw_name, &msgs))
        .filter(|s| !s.is_empty() && !s.starts_with("__MSG_"))
        .unwrap_or_else(|| id.clone());
    let version = json
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("1.0")
        .to_string();
    let description = json
        .get("description")
        .and_then(|v| v.as_str())
        .map(|s| resolve_msg(s, &msgs))
        .filter(|s| !s.starts_with("__MSG_"))
        .unwrap_or_default();

    let icon_data = pick_icon_rel(&json)
        .map(|rel| read_icon_data_url(folder, &rel))
        .unwrap_or_default();
    let popup_path = pick_popup_path(&json);
    // Store CRXs carry Google's update_url; folder/zip loads don't.
    let from_store = json.get("update_url").and_then(|v| v.as_str()).is_some_and(|u| u.contains("google.com"))
        || folder.join(".store").exists();

    let key_id = compute_manifest_key_id(&json);
    let runtime_id = runtime_ids()
        .read()
        .ok()
        .and_then(|m| {
            m.get(&id.to_ascii_lowercase())
                .or_else(|| m.get(&name.to_ascii_lowercase()))
                .or_else(|| {
                    all_localized_names(folder, raw_name)
                        .iter()
                        .find_map(| cand| m.get(cand))
                })
                .cloned()
        })
        .or(key_id)
        .unwrap_or_default();

    Some(ExtensionInfo {
        id,
        runtime_id,
        name,
        version,
        description,
        enabled,
        icon_data,
        popup_path,
        from_store,
    })
}

pub fn list_extensions(data_dir: &Path) -> Vec<ExtensionInfo> {
    let mut list = Vec::new();
    for (dir, enabled) in [(enabled_dir(data_dir), true), (disabled_dir(data_dir), false)] {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for e in entries.flatten() {
                if e.path().is_dir() {
                    if let Some(info) = read_ext_info(&e.path(), enabled) {
                        list.push(info);
                    }
                }
            }
        }
    }
    list.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    list
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_path = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &dst_path)?;
        } else {
            std::fs::copy(entry.path(), dst_path)?;
        }
    }
    Ok(())
}

pub fn install_extension_folder(data_dir: &Path, src_folder: &Path) -> Result<(String, PathBuf), String> {
    if !src_folder.join("manifest.json").exists() {
        return Err("La carpeta seleccionada no contiene manifest.json".into());
    }
    let folder_name = src_folder
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("extension")
        .to_string();
    let target = enabled_dir(data_dir).join(&folder_name);
    if target.exists() {
        let _ = std::fs::remove_dir_all(&target);
    }
    copy_dir_recursive(src_folder, &target).map_err(|e| e.to_string())?;
    let name = read_ext_info(&target, true)
        .map(|i| i.name)
        .unwrap_or(folder_name);
    Ok((name, target))
}

fn extract_zip_bytes(bytes: &[u8], target: &Path, expected_id: Option<&str>) -> Result<(), String> {
    let crx_key = extract_crx_public_key_b64(bytes, expected_id);

    // CRX2/CRX3 files embed a standard ZIP starting at PK\x03\x04
    let zip_start = bytes
        .windows(4)
        .position(|w| w == [0x50, 0x4B, 0x03, 0x04])
        .ok_or_else(|| "El archivo no contiene un paquete ZIP/CRX válido".to_string())?;

    let cursor = Cursor::new(&bytes[zip_start..]);
    let mut archive = zip::ZipArchive::new(cursor).map_err(|e| format!("Error leyendo ZIP/CRX: {e}"))?;

    if target.exists() {
        let _ = std::fs::remove_dir_all(target);
    }
    std::fs::create_dir_all(target).map_err(|e| e.to_string())?;

    const MAX_EXT_BYTES: u64 = 200 * 1024 * 1024;
    let mut written = 0u64;
    if archive.len() > 20_000 {
        let _ = std::fs::remove_dir_all(target);
        return Err("La extensión tiene demasiados archivos".into());
    }
    for i in 0..archive.len() {
        let mut file = archive.by_index(i).map_err(|e| e.to_string())?;
        let Some(rel_path) = file.enclosed_name().map(|p| p.to_path_buf()) else {
            continue;
        };
        let out_path = target.join(&rel_path);
        if file.is_dir() {
            let _ = std::fs::create_dir_all(&out_path);
        } else {
            if let Some(parent) = out_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let mut out = std::fs::File::create(&out_path).map_err(|e| e.to_string())?;
            // Real size counted while copying: the size a zip header declares can lie
            let n = std::io::copy(&mut (&mut file).take(MAX_EXT_BYTES - written), &mut out).map_err(|e| e.to_string())?;
            written += n;
            if written >= MAX_EXT_BYTES {
                let _ = std::fs::remove_dir_all(target);
                return Err("La extensión es demasiado grande (máx. 200 MB)".into());
            }
        }
    }

    // Handle archives wrapped in a single top-level directory
    if !target.join("manifest.json").exists() {
        if let Ok(mut entries) = std::fs::read_dir(target) {
            if let Some(Ok(first)) = entries.next() {
                if first.path().is_dir() && first.path().join("manifest.json").exists() {
                    let tmp = target.with_extension("tmp_unwrap");
                    let _ = std::fs::remove_dir_all(&tmp);
                    copy_dir_recursive(&first.path(), &tmp).map_err(|e| e.to_string())?;
                    let _ = std::fs::remove_dir_all(target);
                    std::fs::rename(&tmp, target).map_err(|e| e.to_string())?;
                }
            }
        }
    }

    if !target.join("manifest.json").exists() {
        let _ = std::fs::remove_dir_all(target);
        return Err("El paquete no contiene manifest.json".into());
    }
    ensure_manifest_key(target, crx_key.as_deref());
    Ok(())
}

pub fn install_archive(data_dir: &Path, archive_path: &Path) -> Result<(String, PathBuf), String> {
    let bytes = std::fs::read(archive_path).map_err(|e| format!("No se pudo leer el archivo: {e}"))?;
    let derived_id = extract_crx_public_key_b64(&bytes, None)
        .and_then(|b64| base64::engine::general_purpose::STANDARD.decode(b64).ok())
        .map(|der| ext_id_from_der_pubkey(&der));
    let stem = derived_id.unwrap_or_else(|| {
        archive_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("extension")
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect::<String>()
    });
    let target = enabled_dir(data_dir).join(&stem);
    extract_zip_bytes(&bytes, &target, None)?;
    let name = read_ext_info(&target, true)
        .map(|i| i.name)
        .unwrap_or(stem);
    Ok((name, target))
}

pub fn is_valid_ext_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| (b'a'..=b'p').contains(&b))
}

pub fn parse_chrome_store_id(input: &str) -> Option<String> {
    let trimmed = input.trim().to_ascii_lowercase();
    if is_valid_ext_id(&trimmed) {
        return Some(trimmed);
    }
    let decoded = trimmed
        .replace("%3d", "=")
        .replace("%26", "&")
        .replace("%2f", "/");
    for raw_part in decoded.split(|c| matches!(c, '/' | '?' | '&' | '=' | '#' | '_' | '-')) {
        let part = raw_part.strip_suffix(".crx").unwrap_or(raw_part);
        if is_valid_ext_id(part) {
            return Some(part.to_string());
        }
    }
    None
}

/// Detects whether a WebView2 download is a Chrome Web Store / `.crx` extension install,
/// returning either the 32-char Store ID or direct `.crx` URL to pass to `install_from_store`.
pub fn detect_extension_download(dl_url: &str, file_name: &str, page_url: &str) -> Option<String> {
    let lower = dl_url.to_ascii_lowercase();
    let page_lower = page_url.to_ascii_lowercase();
    let on_webstore = page_lower.contains("chromewebstore.google.com")
        || page_lower.contains("chrome.google.com/webstore")
        || page_lower.contains("microsoftedge.microsoft.com/addons");

    if lower.contains("permanently-removed.invalid")
        || lower.contains("clients2.google.com/service/update2/crx")
        || lower.contains("chromewebstore.google.com/detail/")
        || lower.contains("chrome.google.com/webstore/detail/")
    {
        if let Some(id) = parse_chrome_store_id(dl_url).or_else(|| parse_chrome_store_id(page_url)) {
            return Some(id);
        }
    }

    let is_crx_file = file_name.to_ascii_lowercase().ends_with(".crx")
        || lower.split('?').next().unwrap_or(&lower).ends_with(".crx")
        || lower.contains("googleusercontent.com/crx/blobs/");

    if is_crx_file {
        // A .crx from anywhere else is just a file: only the store's own id ever auto-installs
        return parse_chrome_store_id(dl_url).or_else(|| on_webstore.then(|| parse_chrome_store_id(page_url)).flatten());
    }

    if on_webstore && lower.contains("permanently-removed.invalid") {
        return parse_chrome_store_id(page_url);
    }
    None
}

pub fn install_from_store(data_dir: &Path, input: &str) -> Result<(String, PathBuf), String> {
    let trimmed = input.trim();
    let ext_id_opt = parse_chrome_store_id(trimmed);
    let download_url = if let Some(ref ext_id) = ext_id_opt {
        format!(
            "https://clients2.google.com/service/update2/crx?response=redirect&os=win&arch=x64&os_arch=x86_64&nacl_arch=x86-64&prod=chromiumcrx&prodchannel=unknown&prodversion=131.0.6778.205&acceptformat=crx2,crx3&x=id%3D{ext_id}%26installsource%3Dondemand%26uc"
        )
    } else if (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
        && (trimmed.to_ascii_lowercase().contains(".crx")
            || trimmed.to_ascii_lowercase().contains("/crx/"))
    {
        trimmed.to_string()
    } else {
        return Err("Pega una URL de Chrome Web Store o un ID de 32 letras válido".into());
    };

    let resp = ureq::get(&download_url)
        .set(
            "User-Agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        )
        .timeout(Duration::from_secs(35))
        .call()
        .map_err(|e| format!("Error descargando extensión: {e}"))?;

    if resp.status() == 204 {
        return Err("Chrome Web Store devolvió una respuesta vacía (204) para esta extensión".into());
    }

    let mut bytes = Vec::new();
    resp.into_reader()
        .take(80 * 1024 * 1024)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Error leyendo .crx: {e}"))?;

    if bytes.is_empty() {
        return Err("El archivo .crx descargado está vacío".into());
    }

    let folder_id = ext_id_opt
        .clone()
        .or_else(|| {
            extract_crx_public_key_b64(&bytes, None)
                .and_then(|b64| base64::engine::general_purpose::STANDARD.decode(b64).ok())
                .map(|der| ext_id_from_der_pubkey(&der))
        })
        .unwrap_or_else(|| "crx_extension".to_string());

    let target = enabled_dir(data_dir).join(&folder_id);
    extract_zip_bytes(&bytes, &target, ext_id_opt.as_deref())?;
    if ext_id_opt.is_some() {
        let _ = std::fs::write(target.join(".store"), "");
    }
    let name = read_ext_info(&target, true)
        .map(|i| i.name)
        .unwrap_or(folder_id);
    Ok((name, target))
}

/// Moves extension between enabled/disabled folders and returns `(now_enabled, enabled_path, runtime_id_or_name)`.
pub fn toggle_extension(data_dir: &Path, id: &str) -> Option<(bool, PathBuf, String)> {
    let en = enabled_dir(data_dir).join(id);
    let dis = disabled_dir(data_dir).join(id);
    if en.exists() {
        let info = read_ext_info(&en, true);
        let key = info
            .as_ref()
            .filter(|i| !i.runtime_id.is_empty())
            .map(|i| i.runtime_id.clone())
            .or_else(|| info.map(|i| i.name))
            .unwrap_or_else(|| id.to_string());
        std::fs::rename(&en, &dis).ok()?;
        Some((false, en, key))
    } else if dis.exists() {
        std::fs::rename(&dis, &en).ok()?;
        let info = read_ext_info(&en, true);
        let key = info
            .and_then(|i| (!i.runtime_id.is_empty()).then_some(i.runtime_id))
            .unwrap_or_else(|| id.to_string());
        Some((true, en, key))
    } else {
        None
    }
}

pub fn remove_extension(data_dir: &Path, id: &str) -> String {
    let en = enabled_dir(data_dir).join(id);
    let dis = disabled_dir(data_dir).join(id);
    let info = read_ext_info(&en, true).or_else(|| read_ext_info(&dis, false));
    let key = info
        .as_ref()
        .filter(|i| !i.runtime_id.is_empty())
        .map(|i| i.runtime_id.clone())
        .or_else(|| info.map(|i| i.name))
        .unwrap_or_else(|| id.to_string());
    let _ = std::fs::remove_dir_all(en);
    let _ = std::fs::remove_dir_all(dis);
    key
}

#[cfg(target_os = "windows")]
fn get_profile7(
    wv: &wry::WebView,
) -> Option<webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Profile7> {
    use webview2_com::Microsoft::Web::WebView2::Win32::{ICoreWebView2Profile7, ICoreWebView2_13};
    use windows::core::Interface;
    use wry::WebViewExtWindows;

    let core13 = wv.webview().cast::<ICoreWebView2_13>().ok()?;
    let profile = unsafe { core13.Profile() }.ok()?;
    profile.cast::<ICoreWebView2Profile7>().ok()
}

/// Initializes WebView2 profile extensions ONCE at startup:
/// 1) Repairs any existing CWS folder lacking `"key"` in `manifest.json` by re-fetching or matching.
/// 2) Removes stale/disabled extensions from WebView2's persistent profile.
/// 3) Loads all enabled folders from `%APPDATA%\Qrk\extensions` and populates `RUNTIME_IDS`.
#[cfg(target_os = "windows")]
pub fn init_profile_extensions<F: Fn() + Send + Sync + 'static>(
    wv: &wry::WebView,
    data_dir: &Path,
    on_updated: F,
) {
    use webview2_com::{
        take_pwstr, BrowserExtensionRemoveCompletedHandler,
        ProfileAddBrowserExtensionCompletedHandler, ProfileGetBrowserExtensionsCompletedHandler,
    };
    use windows::core::{HSTRING, PWSTR};

    let Some(profile7) = get_profile7(wv) else { return };
    let en_dir = enabled_dir(data_dir);

    // Collect valid enabled folders and all their localized names -> folder_id
    let mut enabled_folders: Vec<(String, PathBuf)> = Vec::new();
    let mut allowed_keys: HashSet<String> = HashSet::new();
    if let Ok(entries) = std::fs::read_dir(&en_dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() && p.join("manifest.json").exists() {
                let fid = p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if let Ok(raw) = std::fs::read_to_string(p.join("manifest.json")) {
                    if let Ok(json) =
                        serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}'))
                    {
                        if let Some(kid) = compute_manifest_key_id(&json) {
                            allowed_keys.insert(kid.to_ascii_lowercase());
                        }
                        if let Some(rn) = json.get("name").and_then(|v| v.as_str()) {
                            for ln in all_localized_names(&p, rn) {
                                allowed_keys.insert(ln);
                            }
                        }
                    }
                }
                if let Some(info) = read_ext_info(&p, true) {
                    allowed_keys.insert(info.name.to_ascii_lowercase());
                }
                allowed_keys.insert(fid.to_ascii_lowercase());
                enabled_folders.push((fid, p));
            }
        }
    }

    let on_updated = Arc::new(on_updated);
    let profile_for_add = profile7.clone();

    let handler = ProfileGetBrowserExtensionsCompletedHandler::create(Box::new(move |res, list| {
        let mut discovered = HashMap::new();
        let mut already_loaded_names_or_ids = HashSet::new();

        if res.is_ok() {
            if let Some(list) = list {
                let mut count = 0u32;
                if unsafe { list.Count(&mut count) }.is_ok() {
                    for i in 0..count {
                        if let Ok(ext) = unsafe { list.GetValueAtIndex(i) } {
                            let mut id_raw = PWSTR::null();
                            let mut name_raw = PWSTR::null();
                            if unsafe { ext.Id(&mut id_raw) }.is_ok()
                                && unsafe { ext.Name(&mut name_raw) }.is_ok()
                            {
                                let rt_id = take_pwstr(id_raw);
                                let rt_name = take_pwstr(name_raw);
                                let id_low = rt_id.to_ascii_lowercase();
                                let name_low = rt_name.to_ascii_lowercase();
                                // Skip internal Edge/WebView2 built-in component extensions while pruning user-disabled ones
                                let is_builtin = name_low.contains("microsoft")
                                    || name_low.contains("edge")
                                    || name_low.contains("pdf")
                                    || name_low.is_empty();
                                if !allowed_keys.contains(&id_low)
                                    && !allowed_keys.contains(&name_low)
                                    && !is_builtin
                                {
                                    let rm_h = BrowserExtensionRemoveCompletedHandler::create(
                                        Box::new(|_| Ok(())),
                                    );
                                    unsafe {
                                        let _ = ext.Remove(&rm_h);
                                    }
                                    continue;
                                }
                                if !rt_id.is_empty() {
                                    if !name_low.is_empty() {
                                        discovered.insert(name_low.clone(), rt_id.clone());
                                        already_loaded_names_or_ids.insert(name_low);
                                    }
                                    discovered.insert(id_low.clone(), rt_id);
                                    already_loaded_names_or_ids.insert(id_low);
                                }
                            }
                        }
                    }
                }
            }
        }

        if !discovered.is_empty() {
            if let Ok(mut guard) = runtime_ids().write() {
                for (k, v) in discovered {
                    guard.insert(k, v);
                }
            }
            on_updated();
        }

        // Load every enabled folder (safe & idempotent; updates runtime_id keyed by folder_id)
        for (fid, folder) in &enabled_folders {
            let fid_low = fid.to_ascii_lowercase();
            let path_hs = HSTRING::from(folder.to_string_lossy().as_ref());
            let cb = on_updated.clone();
            let add_h = ProfileAddBrowserExtensionCompletedHandler::create(Box::new(
                move |add_res, ext| {
                    if add_res.is_ok() {
                        if let Some(ext) = ext {
                            let mut id_raw = PWSTR::null();
                            let mut name_raw = PWSTR::null();
                            if unsafe { ext.Id(&mut id_raw) }.is_ok()
                                && unsafe { ext.Name(&mut name_raw) }.is_ok()
                            {
                                let rt_id = take_pwstr(id_raw);
                                let rt_name = take_pwstr(name_raw);
                                if !rt_id.is_empty() {
                                    if let Ok(mut guard) = runtime_ids().write() {
                                        guard.insert(fid_low.clone(), rt_id.clone());
                                        if !rt_name.is_empty() {
                                            guard.insert(rt_name.to_ascii_lowercase(), rt_id.clone());
                                        }
                                        guard.insert(rt_id.to_ascii_lowercase(), rt_id);
                                    }
                                    cb();
                                }
                            }
                        }
                    }
                    Ok(())
                },
            ));
            unsafe {
                let _ = profile_for_add.AddBrowserExtension(&path_hs, &add_h);
            }
        }

        Ok(())
    }));
    unsafe {
        let _ = profile7.GetBrowserExtensions(&handler);
    }
}

#[cfg(not(target_os = "windows"))]
pub fn init_profile_extensions<F: Fn() + Send + Sync + 'static>(
    _wv: &wry::WebView,
    _data_dir: &Path,
    _on_updated: F,
) {
}

#[cfg(target_os = "windows")]
pub fn hot_load_extension<F: Fn(Result<String, String>) + Send + 'static>(
    wv: &wry::WebView,
    folder: &Path,
    folder_id: String,
    on_done: F,
) {
    use webview2_com::{take_pwstr, ProfileAddBrowserExtensionCompletedHandler};
    use windows::core::{HSTRING, PWSTR};

    let Some(profile7) = get_profile7(wv) else {
        on_done(Err("El perfil WebView2 no soporta extensiones".into()));
        return;
    };
    let path_hs = HSTRING::from(folder.to_string_lossy().as_ref());
    let fid_low = folder_id.to_ascii_lowercase();
    let handler = ProfileAddBrowserExtensionCompletedHandler::create(Box::new(move |res, ext| {
        if let Err(e) = res {
            on_done(Err(format!(
                "WebView2 rechazó la extensión (verifica que sea Manifest V3): {e}"
            )));
            return Ok(());
        }
        let mut out_id = String::new();
        if let Some(ext) = ext {
            let mut id_raw = PWSTR::null();
            let mut name_raw = PWSTR::null();
            if unsafe { ext.Id(&mut id_raw) }.is_ok() && unsafe { ext.Name(&mut name_raw) }.is_ok()
            {
                let rt_id = take_pwstr(id_raw);
                let rt_name = take_pwstr(name_raw);
                if !rt_id.is_empty() {
                    out_id = rt_id.clone();
                    if let Ok(mut guard) = runtime_ids().write() {
                        guard.insert(fid_low.clone(), rt_id.clone());
                        if !rt_name.is_empty() {
                            guard.insert(rt_name.to_ascii_lowercase(), rt_id.clone());
                        }
                        guard.insert(rt_id.to_ascii_lowercase(), rt_id);
                    }
                }
            }
        }
        on_done(Ok(out_id));
        Ok(())
    }));
    unsafe {
        let _ = profile7.AddBrowserExtension(&path_hs, &handler);
    }
}

#[cfg(not(target_os = "windows"))]
pub fn hot_load_extension<F: Fn(Result<String, String>) + Send + 'static>(
    _wv: &wry::WebView,
    _folder: &Path,
    _folder_id: String,
    on_done: F,
) {
    on_done(Ok(String::new()));
}

#[cfg(target_os = "windows")]
pub fn remove_from_webview<F: Fn() + Send + Sync + 'static>(
    wv: &wry::WebView,
    key: &str,
    on_done: F,
) {
    use webview2_com::{
        take_pwstr, BrowserExtensionRemoveCompletedHandler,
        ProfileGetBrowserExtensionsCompletedHandler,
    };
    use windows::core::PWSTR;

    let Some(profile7) = get_profile7(wv) else {
        on_done();
        return;
    };
    let target = key.to_ascii_lowercase();
    let on_done = Arc::new(on_done);
    let handler = ProfileGetBrowserExtensionsCompletedHandler::create(Box::new(move |res, list| {
        if res.is_err() {
            on_done();
            return Ok(());
        }
        let Some(list) = list else {
            on_done();
            return Ok(());
        };
        let mut count = 0u32;
        if unsafe { list.Count(&mut count) }.is_ok() {
            for i in 0..count {
                if let Ok(ext) = unsafe { list.GetValueAtIndex(i) } {
                    let mut id_raw = PWSTR::null();
                    let mut name_raw = PWSTR::null();
                    if unsafe { ext.Id(&mut id_raw) }.is_ok()
                        && unsafe { ext.Name(&mut name_raw) }.is_ok()
                    {
                        let rt_id = take_pwstr(id_raw);
                        let rt_name = take_pwstr(name_raw);
                        if rt_id.eq_ignore_ascii_case(&target)
                            || rt_name.eq_ignore_ascii_case(&target)
                        {
                            let cb = on_done.clone();
                            let rm_h = BrowserExtensionRemoveCompletedHandler::create(Box::new(
                                move |_| {
                                    cb();
                                    Ok(())
                                },
                            ));
                            unsafe {
                                let _ = ext.Remove(&rm_h);
                            }
                            return Ok(());
                        }
                    }
                }
            }
        }
        on_done();
        Ok(())
    }));
    unsafe {
        let _ = profile7.GetBrowserExtensions(&handler);
    }
}

#[cfg(not(target_os = "windows"))]
pub fn remove_from_webview<F: Fn() + Send + Sync + 'static>(
    _wv: &wry::WebView,
    _key: &str,
    on_done: F,
) {
    on_done();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_and_store_detection_work() {
        assert_eq!(
            &sha256(b"abc")[..8],
            &[0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea]
        );
        // Fake CRX2 header with 4-byte DER key -> verifies CRX key extraction & ID match
        let fake_key = b"test_der_pubkey";
        let mut crx2 = Vec::new();
        crx2.extend_from_slice(b"Cr24");
        crx2.extend_from_slice(&2u32.to_le_bytes());
        crx2.extend_from_slice(&(fake_key.len() as u32).to_le_bytes());
        crx2.extend_from_slice(&0u32.to_le_bytes());
        crx2.extend_from_slice(fake_key);
        let b64 = extract_crx_public_key_b64(&crx2, None).expect("crx2 key");
        assert_eq!(
            base64::engine::general_purpose::STANDARD.decode(b64).unwrap(),
            fake_key
        );

        // Permanently-removed.invalid without query params falls back to CWS page URL!
        assert_eq!(
            detect_extension_download(
                "https://permanently-removed.invalid/",
                "descarga.bin",
                "https://chromewebstore.google.com/detail/ublock-origin-lite/ddkjiahejlhfcafbddmgiahcphecmpfh"
            )
            .as_deref(),
            Some("ddkjiahejlhfcafbddmgiahcphecmpfh")
        );
        // A .crx that is not from the store is an ordinary download, never an install
        assert_eq!(
            detect_extension_download("https://evil.example/x.crx", "x.crx", "https://evil.example/"),
            None
        );
        // CDN .crx filename with 32-char ID
        assert_eq!(
            parse_chrome_store_id(
                "https://clients2.googleusercontent.com/crx/blobs/abc/ddkjiahejlhfcafbddmgiahcphecmpfh.crx"
            )
            .as_deref(),
            Some("ddkjiahejlhfcafbddmgiahcphecmpfh")
        );
    }
}
