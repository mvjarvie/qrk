use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, SystemTime};

const ZEN_STYLES_URL: &str = "https://sameerasw.github.io/my-internet/styles.json";
const UNIVERSAL_FALLBACK: &str = r#"
:root, html, body {
  background: transparent !important;
  background-color: transparent !important;
  background-image: none !important;
}
"#;

struct StylesStore {
    sites: HashMap<String, String>,
    tld_wildcards: HashMap<String, String>, // e.g. "-amazon.com.css" -> key "amazon" matches amazon.es, amazon.fr, etc.
    fallback: String,
    loaded: bool,
}

static STORE: OnceLock<RwLock<StylesStore>> = OnceLock::new();

fn store() -> &'static RwLock<StylesStore> {
    STORE.get_or_init(|| {
        RwLock::new(StylesStore {
            sites: HashMap::new(),
            tld_wildcards: HashMap::new(),
            fallback: UNIVERSAL_FALLBACK.to_string(),
            loaded: false,
        })
    })
}

fn domain_base(norm_host: &str) -> Option<&str> {
    let parts: Vec<&str> = norm_host.split('.').collect();
    if parts.len() >= 3 && (parts[parts.len() - 2] == "co" || parts[parts.len() - 2] == "com") {
        Some(parts[parts.len() - 3])
    } else if parts.len() >= 2 {
        Some(parts[parts.len() - 2])
    } else {
        None
    }
}

fn normalize_host(host: &str) -> String {
    let h = host.trim().trim_start_matches('+').trim_start_matches('-').to_ascii_lowercase();
    h.strip_prefix("www.").unwrap_or(&h).to_string()
}

fn should_enable_feature(fname: &str) -> bool {
    let lower = fname.to_ascii_lowercase();
    // Skip opt-in layout-breaking / darkreader / third-party addon tweaks
    const SKIP: &[&str] = &[
        "darkreader",
        "no footer",
        "toggle side guide",
        "no distractions",
        "yt tv",
        "addon :",
        "comments solid",
        "comments on left",
        "zen view comments",
        "zen view",
        "hide filter chips",
        "mini guide",
    ];
    !SKIP.iter().any(|s| lower.contains(s))
}

fn parse_styles_json(raw: &str) -> Option<(HashMap<String, String>, HashMap<String, String>, String)> {
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    let website = val
        .get("website")
        .or_else(|| val.get("styles").and_then(|s| s.get("website")))?
        .as_object()?;
    let mut sites = HashMap::with_capacity(website.len());
    let mut tld_wildcards = HashMap::new();
    let mut fallback = UNIVERSAL_FALLBACK.to_string();

    for (key, features) in website {
        let Some(feat_obj) = features.as_object() else {
            continue;
        };
        let mut combined = String::new();
        for (fname, css_val) in feat_obj {
            if !should_enable_feature(fname) {
                continue;
            }
            if let Some(css) = css_val.as_str() {
                combined.push_str(css);
                combined.push('\n');
            }
        }
        if combined.is_empty() {
            continue;
        }
        let is_tld_wildcard = key.starts_with('-');
        let site_key = normalize_host(key.strip_suffix(".css").unwrap_or(key));
        if site_key == "example.com" {
            fallback = format!("{UNIVERSAL_FALLBACK}\n{combined}");
        } else {
            if is_tld_wildcard {
                if let Some(base) = domain_base(&site_key) {
                    tld_wildcards.entry(base.to_string()).or_insert_with(|| combined.clone());
                }
            }
            sites.insert(site_key, combined);
        }
    }

    // Apply optional mapping aliases (if present in styles.json)
    if let Some(mapping) = val
        .get("mapping")
        .and_then(|m| m.as_object())
        .or_else(|| val.get("styles").and_then(|s| s.get("mapping")).and_then(|m| m.as_object()))
    {
        for (src, targets) in mapping {
            let src_key = normalize_host(src.strip_suffix(".css").unwrap_or(src));
            if let Some(css) = sites.get(&src_key).cloned() {
                if let Some(arr) = targets.as_array() {
                    for t in arr {
                        if let Some(ts) = t.as_str() {
                            sites.entry(normalize_host(ts)).or_insert_with(|| css.clone());
                        }
                    }
                }
            }
        }
    }

    Some((sites, tld_wildcards, fallback))
}

fn apply_parsed(raw: &str) -> bool {
    let Some((sites, tld_wildcards, fallback)) = parse_styles_json(raw) else {
        return false;
    };
    if let Ok(mut s) = store().write() {
        s.sites = sites;
        s.tld_wildcards = tld_wildcards;
        s.fallback = fallback;
        s.loaded = true;
    }
    true
}

/// Loads cached Zen Internet styles immediately and refreshes from GitHub in the background if stale.
pub fn init_background<F: Fn() + Send + 'static>(cache_dir: Option<PathBuf>, on_loaded: F) {
    let cache_path = cache_dir.map(|d| d.join("zen_internet_styles.json"));

    let mut need_fetch = true;
    if let Some(p) = &cache_path {
        if let Ok(raw) = std::fs::read_to_string(p) {
            if apply_parsed(&raw) {
                on_loaded();
                if let Ok(meta) = std::fs::metadata(p) {
                    if let Ok(modified) = meta.modified() {
                        if SystemTime::now()
                            .duration_since(modified)
                            .map(|age| age < Duration::from_secs(24 * 3600))
                            .unwrap_or(false)
                        {
                            need_fetch = false;
                        }
                    }
                }
            }
        }
    }

    if !need_fetch {
        return;
    }

    std::thread::spawn(move || {
        let Ok(resp) = ureq::get(ZEN_STYLES_URL)
            .timeout(Duration::from_secs(20))
            .call()
        else {
            return;
        };
        let Ok(raw) = resp.into_string() else {
            return;
        };
        if apply_parsed(&raw) {
            if let Some(p) = cache_path {
                if let Some(parent) = p.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(p, raw);
            }
            on_loaded();
        }
    });
}

pub fn style_for_host(host: &str, force_all: bool) -> Option<String> {
    let norm = normalize_host(host);
    if norm.is_empty() {
        return None;
    }
    let Ok(s) = store().read() else {
        return None;
    };

    if let Some(css) = s.sites.get(&norm) {
        return Some(format!("{UNIVERSAL_FALLBACK}\n{css}"));
    }

    // Subdomain fallback (e.g. music.youtube.com -> youtube.com)
    let mut rest = norm.as_str();
    while let Some((_, parent)) = rest.split_once('.') {
        if parent.contains('.') {
            if let Some(css) = s.sites.get(parent) {
                return Some(format!("{UNIVERSAL_FALLBACK}\n{css}"));
            }
        }
        rest = parent;
    }

    // TLD-wildcard fallback (e.g. amazon.es -> -amazon.com.css)
    if let Some(base) = domain_base(&norm) {
        if let Some(css) = s.tld_wildcards.get(base) {
            return Some(format!("{UNIVERSAL_FALLBACK}\n{css}"));
        }
    }

    if force_all {
        Some(s.fallback.clone())
    } else {
        None
    }
}
