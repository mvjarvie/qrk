//! Phishing/malware warning. Domain lists are downloaded in the background and checked locally,
//! so no visited URL ever leaves the machine.
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, SystemTime};

const LISTS: &[&str] = &[
    "https://malware-filter.gitlab.io/malware-filter/phishing-filter-domains.txt",
    "https://malware-filter.gitlab.io/malware-filter/urlhaus-filter-domains.txt",
];
const HOUR: Duration = Duration::from_secs(3600);

static BAD: RwLock<Option<HashSet<String>>> = RwLock::new(None);
static ALLOWED: RwLock<Vec<String>> = RwLock::new(Vec::new());

fn parse(text: &str) -> HashSet<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with(['#', '!']))
        .map(str::to_ascii_lowercase)
        .collect()
}

fn listed(set: &HashSet<String>, host: &str) -> bool {
    let mut h = host;
    loop {
        if set.contains(h) {
            return true;
        }
        match h.split_once('.') {
            Some((_, rest)) if rest.contains('.') => h = rest,
            _ => return false,
        }
    }
}

pub fn init_background(dir: Option<PathBuf>) {
    std::thread::spawn(move || {
        let cache = dir.map(|d| d.join("unsafe_domains.txt"));
        if let Some(t) = cache.as_ref().and_then(|p| std::fs::read_to_string(p).ok()) {
            *BAD.write().unwrap() = Some(parse(&t));
        }
        let mut last: Option<SystemTime> = cache.as_ref().and_then(|p| p.metadata().ok()?.modified().ok());
        loop {
            if !last.is_some_and(|t| t.elapsed().is_ok_and(|age| age < HOUR)) {
                // All lists or nothing: a partial download must not replace a full one
                let all: Option<Vec<String>> = LISTS
                    .iter()
                    .map(|u| ureq::get(u).timeout(Duration::from_secs(30)).call().ok()?.into_string().ok())
                    .collect();
                if let Some(text) = all.map(|v| v.join("\n")) {
                    let set = parse(&text);
                    if set.len() > 1000 {
                        if let Some(p) = &cache {
                            let _ = std::fs::write(p, &text);
                        }
                        *BAD.write().unwrap() = Some(set);
                        last = Some(SystemTime::now());
                    }
                }
            }
            std::thread::sleep(Duration::from_secs(300));
        }
    });
}

fn token() -> &'static str {
    static T: OnceLock<String> = OnceLock::new();
    // RandomState is seeded by the OS, so a web page cannot guess the bypass link
    T.get_or_init(|| {
        use std::hash::{BuildHasher, Hasher};
        let r = || std::collections::hash_map::RandomState::new().build_hasher().finish();
        format!("__qrk_allow={:016x}{:016x}", r(), r())
    })
}

fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map_or("", |x| x.1);
    let auth = rest.split(['/', '?', '#', '\\']).next().unwrap_or("");
    let hp = auth.rsplit('@').next().unwrap_or("");
    hp.split(':').next().unwrap_or("").trim_end_matches('.').to_ascii_lowercase()
}

pub enum Verdict {
    Ok,
    Warn(String),
    Continue(String),
}

/// Decision for a document request.
pub fn check(url: &str) -> Verdict {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Verdict::Ok;
    }
    let host = host_of(url);
    if let Some(clean) = url.strip_suffix(token()).and_then(|u| u.strip_suffix(['?', '&'])) {
        ALLOWED.write().unwrap().push(host);
        return Verdict::Continue(clean.to_string());
    }
    let bad = BAD.read().unwrap().as_ref().is_some_and(|s| listed(s, &host));
    if !bad || ALLOWED.read().unwrap().contains(&host) {
        return Verdict::Ok;
    }
    let base = url.split('#').next().unwrap_or(url);
    let sep = if base.contains('?') { '&' } else { '?' };
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    Verdict::Warn(format!(
        r#"<!doctype html><meta charset="utf-8"><title>Página peligrosa</title>
<style>body{{margin:0;min-height:100vh;display:grid;place-items:center;background:#161214;color:#ece6e8;font:15px/1.6 system-ui}}
main{{max-width:460px;padding:24px}}h1{{font-size:22px;margin:0 0 12px;color:#ff7a84}}code{{color:#fff;overflow-wrap:anywhere}}
button{{margin:20px 12px 0 0;padding:9px 18px;border:0;border-radius:8px;background:#ece6e8;color:#161214;font:inherit;cursor:pointer}}
a{{color:#8d8387;font-size:13px}}</style>
<main><h1>Esta página puede ser peligrosa</h1>
<p><code>{}</code> aparece en listas de phishing o malware. Podría intentar robarte contraseñas o datos de pago, o instalarte algo.</p>
<button onclick="history.length>1?history.back():location.replace('about:blank')">Volver</button>
<a href="{}{}{}">Entrar igualmente</a></main>"#,
        esc(&host),
        esc(base),
        sep,
        token()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warns_on_listed_hosts_and_only_the_token_bypasses() {
        *BAD.write().unwrap() = Some(parse("# c\nevil.example\n"));
        assert!(matches!(check("https://login.evil.example/x"), Verdict::Warn(_)));
        assert!(matches!(check("https://ok.example@EVIL.example:8443/"), Verdict::Warn(_)));
        assert!(matches!(check("https://notevil.example/"), Verdict::Ok));
        assert!(matches!(check("https://evil.example/?__qrk_allow=guess"), Verdict::Warn(_)));
        let url = format!("https://evil.example/a?{}", token());
        assert!(matches!(check(&url), Verdict::Continue(u) if u == "https://evil.example/a"));
        assert!(matches!(check("https://evil.example/b"), Verdict::Ok));
    }
}
