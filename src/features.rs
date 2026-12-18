//! Pure browsing-feature helpers: tracking-param cleaning, !bangs, site keys,
//! page-change hashing and the full-text page index.

use std::path::Path;
use std::sync::Mutex;

const TRACKING_PARAMS: &[&str] = &[
    "fbclid", "gclid", "dclid", "gbraid", "wbraid", "msclkid", "mc_cid", "mc_eid", "igshid",
    "igsh", "yclid", "twclid", "ttclid", "li_fat_id", "_hsenc", "_hsmi", "mkt_tok", "oly_anon_id",
    "oly_enc_id", "vero_id", "rb_clickid", "s_cid", "ref_src", "si", "spm", "_ga", "_gl",
    "wt_mc", "srsltid", "__s",
];

/// Removes well-known tracking query params (utm_*, fbclid, gclid...). Returns the input
/// unchanged when there is nothing to strip, so callers can compare by equality.
pub fn clean_url(url: &str) -> String {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return url.to_string();
    }
    let (base, frag) = match url.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (url, None),
    };
    let Some((path, query)) = base.split_once('?') else {
        return url.to_string();
    };
    let params: Vec<&str> = query.split('&').collect();
    let kept: Vec<&str> = params
        .iter()
        .copied()
        .filter(|kv| {
            let k = kv.split('=').next().unwrap_or("").to_ascii_lowercase();
            !(k.starts_with("utm_") || TRACKING_PARAMS.contains(&k.as_str()))
        })
        .collect();
    if kept.len() == params.len() {
        return url.to_string();
    }
    let mut out = path.to_string();
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    if let Some(f) = frag {
        out.push('#');
        out.push_str(f);
    }
    out
}

/// Form-style query encoding (spaces as '+').
pub fn encode_query(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            b' ' => "+".to_string(),
            _ => format!("%{:02X}", b),
        })
        .collect()
}

// (bang, home, search template)
const BANGS: &[(&str, &str, &str)] = &[
    ("w", "https://es.wikipedia.org", "https://es.wikipedia.org/w/index.php?search={}"),
    ("wen", "https://en.wikipedia.org", "https://en.wikipedia.org/w/index.php?search={}"),
    ("yt", "https://www.youtube.com", "https://www.youtube.com/results?search_query={}"),
    ("gh", "https://github.com", "https://github.com/search?q={}"),
    ("g", "https://www.google.com", "https://www.google.com/search?q={}"),
    ("i", "https://www.google.com/imghp", "https://www.google.com/search?tbm=isch&q={}"),
    ("d", "https://duckduckgo.com", "https://duckduckgo.com/?q={}"),
    ("b", "https://www.bing.com", "https://www.bing.com/search?q={}"),
    ("a", "https://www.amazon.es", "https://www.amazon.es/s?k={}"),
    ("r", "https://www.reddit.com", "https://www.reddit.com/search/?q={}"),
    ("m", "https://www.google.com/maps", "https://www.google.com/maps/search/?api=1&query={}"),
    ("tr", "https://translate.google.com", "https://translate.google.com/?sl=auto&tl=es&text={}"),
    ("so", "https://stackoverflow.com", "https://stackoverflow.com/search?q={}"),
    ("mdn", "https://developer.mozilla.org", "https://developer.mozilla.org/es/search?q={}"),
    ("rs", "https://docs.rs", "https://docs.rs/releases/search?query={}"),
    ("cr", "https://crates.io", "https://crates.io/search?q={}"),
    ("npm", "https://www.npmjs.com", "https://www.npmjs.com/search?q={}"),
    ("imdb", "https://www.imdb.com", "https://www.imdb.com/find/?q={}"),
    ("wa", "https://www.wolframalpha.com", "https://www.wolframalpha.com/input?i={}"),
    ("x", "https://x.com", "https://x.com/search?q={}"),
];

/// "!yt lofi" or "lofi !yt" -> search URL; "!yt" alone -> site home.
pub fn bang_url(input: &str) -> Option<String> {
    let s = input.trim();
    let (bang, query) = if let Some(rest) = s.strip_prefix('!') {
        let (b, q) = rest.split_once(' ').unwrap_or((rest, ""));
        (b, q.trim())
    } else if let Some((q, b)) = s.rsplit_once(" !") {
        if b.contains(' ') {
            return None;
        }
        (b, q.trim())
    } else {
        return None;
    };
    let bang = bang.to_ascii_lowercase();
    let (_, home, search) = BANGS.iter().find(|(b, _, _)| *b == bang)?;
    Some(if query.is_empty() {
        home.to_string()
    } else {
        search.replace("{}", &encode_query(query))
    })
}

/// Lowercased host of an http(s) URL, without port or userinfo ("" otherwise).
pub fn host_of(url: &str) -> String {
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return String::new();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit('@').next().unwrap_or("");
    let host = if authority.starts_with('[') {
        authority.split(']').next().unwrap_or("").to_string() + "]"
    } else {
        authority.split(':').next().unwrap_or("").to_string()
    };
    host.to_ascii_lowercase()
}

/// Site key used for per-site rules and data clearing ("www.bbc.co.uk" -> "bbc.co.uk").
// shortcut: approximates eTLD+1 with a few common 2-level suffixes, upgrade to the Public Suffix List if rules leak across sites.
pub fn site_of_host(host: &str) -> String {
    let host = host.trim_start_matches("www.");
    if host.parse::<std::net::IpAddr>().is_ok() || host.starts_with('[') {
        return host.to_string();
    }
    let labels: Vec<&str> = host.split('.').filter(|l| !l.is_empty()).collect();
    if labels.len() <= 2 {
        return labels.join(".");
    }
    let n = labels.len();
    let second = labels[n - 2];
    let take = if labels[n - 1].len() == 2
        && ["co", "com", "org", "net", "gob", "gov", "edu", "ac"].contains(&second)
    {
        3
    } else {
        2
    };
    labels[n - take..].join(".")
}

pub fn site_of(url: &str) -> String {
    site_of_host(&host_of(url))
}

/// Stable hash of a page's visible text (scripts/styles/tags stripped, whitespace collapsed).
pub fn content_hash(html: &str) -> u64 {
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let mut text: Vec<u8> = Vec::with_capacity(bytes.len() / 2);
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            text.push(bytes[i]);
            i += 1;
            continue;
        }
        for tag in ["script", "style", "noscript", "svg"] {
            if lower[i + 1..].starts_with(tag) {
                let close = format!("</{tag}");
                i = lower[i..].find(&close).map(|p| i + p).unwrap_or(bytes.len());
                break;
            }
        }
        i = lower[i..].find('>').map(|p| i + p + 1).unwrap_or(bytes.len());
        text.push(b' ');
    }
    let text = String::from_utf8_lossy(&text);
    // FNV-1a: stable across Rust versions, unlike DefaultHasher
    let mut h: u64 = 0xcbf29ce484222325;
    for (n, word) in text.split_whitespace().enumerate() {
        if n > 0 {
            h = (h ^ b' ' as u64).wrapping_mul(0x100000001b3);
        }
        for b in word.bytes() {
            h = (h ^ b as u64).wrapping_mul(0x100000001b3);
        }
    }
    h
}

/// FTS5 MATCH expression with prefix matching per word; None when there is nothing to search.
pub fn fts_query(q: &str) -> Option<String> {
    let terms: Vec<String> = q
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.chars().count() >= 2)
        .map(|t| format!("\"{t}\"*"))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

/// Full-text index of visited pages (non-private), stored in SQLite FTS5.
pub struct PageIndex(Mutex<rusqlite::Connection>);

pub struct PageHit {
    pub url: String,
    pub title: String,
    pub snippet: String,
}

const MAX_PAGES: i64 = 3000;

impl PageIndex {
    pub fn open(path: &Path) -> Option<Self> {
        let conn = rusqlite::Connection::open(path).ok()?;
        conn.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS pages USING fts5(url UNINDEXED, title, body, ts UNINDEXED);",
        )
        .ok()?;
        Some(Self(Mutex::new(conn)))
    }

    pub fn upsert(&self, url: &str, title: &str, body: &str) {
        let Ok(conn) = self.0.lock() else { return };
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let _ = conn.execute("DELETE FROM pages WHERE url = ?1", [url]);
        let _ = conn.execute(
            "INSERT INTO pages (url, title, body, ts) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![url, title, body, ts],
        );
        let _ = conn.execute(
            "DELETE FROM pages WHERE rowid IN (SELECT rowid FROM pages ORDER BY ts DESC LIMIT -1 OFFSET ?1)",
            [MAX_PAGES],
        );
    }

    pub fn search(&self, q: &str, limit: usize) -> Vec<PageHit> {
        let Some(expr) = fts_query(q) else { return vec![] };
        let Ok(conn) = self.0.lock() else { return vec![] };
        let Ok(mut stmt) = conn.prepare(
            "SELECT url, title, snippet(pages, 2, '', '', '…', 12) FROM pages WHERE pages MATCH ?1 ORDER BY rank LIMIT ?2",
        ) else {
            return vec![];
        };
        stmt.query_map(rusqlite::params![expr, limit as i64], |r| {
            Ok(PageHit {
                url: r.get(0)?,
                title: r.get(1)?,
                snippet: r.get(2)?,
            })
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }

    pub fn remove(&self, url: &str) {
        if let Ok(conn) = self.0.lock() {
            let _ = conn.execute("DELETE FROM pages WHERE url = ?1", [url]);
        }
    }

    pub fn clear(&self) {
        if let Ok(conn) = self.0.lock() {
            let _ = conn.execute("DELETE FROM pages", []);
        }
    }
}

/// Up to ~len chars of context around byte offset pos, on char boundaries.
pub fn snippet_around(text: &str, pos: usize, len: usize) -> String {
    let mut start = pos.saturating_sub(len / 2);
    while start > 0 && !text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (pos + len).min(text.len());
    while end < text.len() && !text.is_char_boundary(end) {
        end += 1;
    }
    let s = text[start..end].split_whitespace().collect::<Vec<_>>().join(" ");
    if start > 0 { format!("…{s}") } else { s }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_url_strips_only_tracking() {
        assert_eq!(
            clean_url("https://a.com/p?utm_source=x&id=5&fbclid=abc#top"),
            "https://a.com/p?id=5#top"
        );
        assert_eq!(clean_url("https://a.com/p?utm_medium=x"), "https://a.com/p");
        assert_eq!(clean_url("https://a.com/p?q=1&ref=2"), "https://a.com/p?q=1&ref=2");
        assert_eq!(clean_url("https://youtu.be/abc?si=XYZ"), "https://youtu.be/abc");
        assert_eq!(clean_url("about:blank?utm_x=1"), "about:blank?utm_x=1");
    }

    #[test]
    fn bangs_prefix_suffix_and_home() {
        assert_eq!(
            bang_url("!yt lofi beats").as_deref(),
            Some("https://www.youtube.com/results?search_query=lofi+beats")
        );
        assert_eq!(
            bang_url("rust async !gh").as_deref(),
            Some("https://github.com/search?q=rust+async")
        );
        assert_eq!(bang_url("!w").as_deref(), Some("https://es.wikipedia.org"));
        assert_eq!(bang_url("!nope x"), None);
        assert_eq!(bang_url("hola mundo"), None);
    }

    #[test]
    fn site_keys() {
        assert_eq!(site_of("https://www.bbc.co.uk/news"), "bbc.co.uk");
        assert_eq!(site_of("https://music.youtube.com/x"), "youtube.com");
        assert_eq!(site_of("http://user@localhost:3000/"), "localhost");
        assert_eq!(site_of("https://192.168.1.10:8080/"), "192.168.1.10");
        assert_eq!(site_of("https://elpais.com.es"), "elpais.com.es");
        assert_eq!(site_of("qrk://start"), "");
    }

    #[test]
    fn content_hash_ignores_markup_and_scripts() {
        let a = "<html><script>var t=1</script><p>Precio: 10 €</p></html>";
        let b = "<html>\n<script>var t=99</script>\n<div><p>Precio:   10 €</p></div></html>";
        let c = "<html><p>Precio: 12 €</p></html>";
        assert_eq!(content_hash(a), content_hash(b));
        assert_ne!(content_hash(a), content_hash(c));
    }

    #[test]
    fn page_index_roundtrip() {
        let path = std::env::temp_dir().join(format!("qrk_fts_test_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let idx = PageIndex::open(&path).expect("open");
        idx.upsert("https://a.com", "Receta", "la mejor tortilla de patatas del mundo");
        idx.upsert("https://b.com", "Otra", "nada que ver aquí");
        let hits = idx.search("tortil", 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].url, "https://a.com");
        idx.remove("https://a.com");
        assert!(idx.search("tortilla", 5).is_empty());
        // operators and quotes from user input end up quoted, never as FTS syntax
        assert_eq!(fts_query("\" OR *").as_deref(), Some("\"OR\"*"));
        assert!(idx.search("\" OR *", 5).is_empty());
        assert!(fts_query("* \"").is_none());
        drop(idx);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn snippet_is_char_safe() {
        let t = "ñandú ".repeat(30);
        let s = snippet_around(&t, 7, 20);
        assert!(s.contains("ñandú") || s.contains("andú"));
    }
}
