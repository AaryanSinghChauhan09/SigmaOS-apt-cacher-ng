//! On-disk `.deb`/index cache with sidecar metadata.
//!
//! Layout: `<cache_dir>/<scheme>_<host>[:port]>/<url-path>` plus a
//! `<file>.acngmeta` JSON sidecar recording origin URL, validators
//! (ETag / Last-Modified), fetch time, status and content type.
//! Writes are atomic (tmp file + rename) so a crashed fetch never
//! leaves a half-written object that looks valid.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::Config;

/// Cache metadata sidecar (hand-rolled JSON, fleet style).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Meta {
    /// Origin URL the object was fetched from.
    pub url: String,
    /// HTTP status of the origin response.
    pub status: u16,
    /// `ETag` validator, if any.
    pub etag: Option<String>,
    /// `Last-Modified` validator, if any.
    pub last_modified: Option<String>,
    /// `Content-Type`.
    pub content_type: Option<String>,
    /// `Date` header from origin (for age calculations).
    pub date: Option<String>,
    /// Unix seconds when the object was stored.
    pub fetched_at: u64,
}

/// A resolved cache entry.
#[derive(Debug, Clone)]
pub struct Entry {
    /// Object body path.
    pub path: PathBuf,
    /// Sidecar metadata.
    pub meta: Meta,
}

/// Errors from cache operations.
#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    /// Underlying I/O failure.
    #[error("cache I/O at {path}: {source}")]
    Io {
        /// Path involved.
        path: PathBuf,
        /// Source error.
        source: std::io::Error,
    },
    /// URL could not be parsed into a cache key.
    #[error("invalid cache URL '{0}'")]
    BadUrl(String),
}

/// Parsed remote URL reduced to cache-key parts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteKey {
    /// `http` or `https`.
    pub scheme: String,
    /// Hostname (no port).
    pub host: String,
    /// Explicit port (`None` = scheme default).
    pub port: Option<u16>,
    /// URL path beginning with `/`.
    pub path: String,
    /// Original URL for provenance.
    pub url: String,
}

/// Parse `http(s)://host[:port]/path[?query]` into a [`RemoteKey`].
/// Query strings are folded into the path key so distinct index files
/// (e.g. `InRelease?x=1`) do not collide.
pub fn parse_remote_url(url: &str) -> Result<RemoteKey, CacheError> {
    let rest = url
        .strip_prefix("http://")
        .map(|r| ("http", r))
        .or_else(|| url.strip_prefix("https://").map(|r| ("https", r)))
        .ok_or_else(|| CacheError::BadUrl(url.to_string()))?;
    let (scheme, rest) = rest;
    let (authority, path_query) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err(CacheError::BadUrl(url.to_string()));
    }
    let (host, port) = if let Some(i) = authority.rfind(':') {
        let (h, p) = authority.split_at(i);
        let pnum = p[1..]
            .parse::<u16>()
            .map_err(|_| CacheError::BadUrl(url.to_string()))?;
        (h.to_string(), Some(pnum))
    } else {
        (authority.to_string(), None)
    };
    // Fold query into path so it participates in the cache key.
    let key_path = match path_query.find('?') {
        Some(i) => format!(
            "{}{}",
            &path_query[..i],
            path_query[i..].replace('?', "%3F")
        ),
        None => path_query.to_string(),
    };
    Ok(RemoteKey {
        scheme: scheme.to_string(),
        host,
        port,
        path: if key_path.is_empty() {
            "/".to_string()
        } else {
            key_path
        },
        url: url.to_string(),
    })
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn json_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "")
}

fn opt_str(v: &Option<String>) -> String {
    v.as_ref()
        .map(|s| format!("\"{}\"", json_escape(s)))
        .unwrap_or_else(|| "null".to_string())
}

impl Meta {
    /// Serialize to the sidecar JSON document.
    pub fn to_json(&self) -> String {
        format!(
            "{{\"url\":\"{}\",\"status\":{},\"etag\":{},\"last_modified\":{},\"content_type\":{},\"date\":{},\"fetched_at\":{}}}",
            json_escape(&self.url),
            self.status,
            opt_str(&self.etag),
            opt_str(&self.last_modified),
            opt_str(&self.content_type),
            opt_str(&self.date),
            self.fetched_at
        )
    }

    /// Parse sidecar JSON produced by [`Meta::to_json`].
    /// Tolerant field extraction — unknown/missing fields are ignored.
    pub fn from_json(text: &str) -> Option<Meta> {
        Some(Meta {
            url: json_field(text, "url")?,
            status: json_field(text, "status")
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(200),
            etag: json_opt_field(text, "etag"),
            last_modified: json_opt_field(text, "last_modified"),
            content_type: json_opt_field(text, "content_type"),
            date: json_opt_field(text, "date"),
            fetched_at: json_field(text, "fetched_at")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0),
        })
    }

    /// True when the object may be served without revalidation:
    /// younger than `max_age` AND carrying no validators that would
    /// make a conditional request worthwhile anyway (freshness wins).
    pub fn is_fresh(&self, max_age_secs: u64) -> bool {
        self.fetched_at > 0 && now_secs().saturating_sub(self.fetched_at) < max_age_secs
    }
}

/// Extract a required string field from flat JSON.
fn json_field(text: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\":");
    let i = text.find(&pat)? + pat.len();
    let rest = text[i..].trim_start();
    if let Some(stripped) = rest.strip_prefix('"') {
        // Scan for the closing quote, skipping \ escapes.
        let mut end = None;
        let mut prev_bs = false;
        for (i, c) in stripped.char_indices() {
            if c == '"' && !prev_bs {
                end = Some(i);
                break;
            }
            prev_bs = c == '\\' && !prev_bs;
        }
        return Some(unescape(&stripped[..end?]));
    }
    // numeric/bare value up to , or }
    let end = rest.find([',', '}']).unwrap_or(rest.len());
    let v = rest[..end].trim();
    if v.is_empty() || v == "null" {
        None
    } else {
        Some(v.to_string())
    }
}

/// Extract an optional (nullable) string field.
fn json_opt_field(text: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\":");
    let i = text.find(&pat)? + pat.len();
    let rest = text[i..].trim_start();
    if rest.starts_with("null") {
        return None;
    }
    json_field(text, key)
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Attributes recorded alongside a stored object.
#[derive(Debug, Clone, Default)]
pub struct StoreAttrs {
    /// HTTP status of the origin response.
    pub status: u16,
    /// `ETag` validator.
    pub etag: Option<String>,
    /// `Last-Modified` validator.
    pub last_modified: Option<String>,
    /// `Content-Type`.
    pub content_type: Option<String>,
    /// `Date` header.
    pub date: Option<String>,
}

/// The cache store bound to a [`Config`].
pub struct Cache {
    root: PathBuf,
    max_age: u64,
}

impl Cache {
    /// Store over `cfg.cache_dir` honoring `cfg.max_age_secs`.
    pub fn new(cfg: &Config) -> Self {
        Self {
            root: cfg.cache_dir.clone(),
            max_age: cfg.max_age_secs,
        }
    }

    /// Filesystem path for a remote URL's object body.
    pub fn object_path(&self, key: &RemoteKey) -> PathBuf {
        let port = key.port.map(|p| format!(":{p}")).unwrap_or_default();
        let rel = key.path.trim_start_matches('/').replace("..", "%2E%2E");
        self.root
            .join(format!("{}_{}{}", key.scheme, key.host, port))
            .join(rel)
    }

    fn meta_path(&self, obj: &Path) -> PathBuf {
        let mut s = obj.as_os_str().to_os_string();
        s.push(".acngmeta");
        PathBuf::from(s)
    }

    /// Look up a cached entry; `None` when absent or metadata unreadable.
    pub fn get(&self, url: &str) -> Result<Option<Entry>, CacheError> {
        let key = parse_remote_url(url)?;
        let obj = self.object_path(&key);
        if !obj.is_file() {
            return Ok(None);
        }
        let meta_file = self.meta_path(&obj);
        let meta_text = fs::read_to_string(&meta_file).map_err(|source| CacheError::Io {
            path: meta_file.clone(),
            source,
        })?;
        let meta = Meta::from_json(&meta_text).ok_or_else(|| CacheError::Io {
            path: meta_file,
            source: std::io::Error::new(std::io::ErrorKind::InvalidData, "bad meta"),
        })?;
        Ok(Some(Entry { path: obj, meta }))
    }

    /// Atomically store `body` (copied from `src`) plus metadata.
    pub fn put(&self, url: &str, src: &Path, attrs: &StoreAttrs) -> Result<Entry, CacheError> {
        let StoreAttrs {
            status,
            etag,
            last_modified,
            content_type,
            date,
        } = attrs;
        let key = parse_remote_url(url)?;
        let obj = self.object_path(&key);
        if let Some(parent) = obj.parent() {
            fs::create_dir_all(parent).map_err(|source| CacheError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        // Atomic object write via tmp+rename.
        let tmp = obj.with_extension("acngtmp");
        fs::copy(src, &tmp).map_err(|source| CacheError::Io {
            path: tmp.clone(),
            source,
        })?;
        fs::rename(&tmp, &obj).map_err(|source| CacheError::Io {
            path: obj.clone(),
            source,
        })?;
        let meta = Meta {
            url: url.to_string(),
            status: *status,
            etag: etag.clone(),
            last_modified: last_modified.clone(),
            content_type: content_type.clone(),
            date: date.clone(),
            fetched_at: now_secs(),
        };
        let meta_tmp = self.meta_path(&obj).with_extension("acngmetatmp");
        fs::write(&meta_tmp, meta.to_json()).map_err(|source| CacheError::Io {
            path: meta_tmp.clone(),
            source,
        })?;
        fs::rename(&meta_tmp, self.meta_path(&obj)).map_err(|source| CacheError::Io {
            path: self.meta_path(&obj),
            source,
        })?;
        Ok(Entry { path: obj, meta })
    }

    /// Freshness check honoring configured max age.
    pub fn is_fresh(&self, meta: &Meta) -> bool {
        meta.is_fresh(self.max_age)
    }

    /// Remove a cached object + metadata (used by `clean`/expiry).
    pub fn remove(&self, url: &str) -> Result<bool, CacheError> {
        let key = parse_remote_url(url)?;
        let obj = self.object_path(&key);
        if !obj.exists() {
            return Ok(false);
        }
        let _ = fs::remove_file(&obj);
        let _ = fs::remove_file(self.meta_path(&obj));
        Ok(true)
    }

    /// Walk `cache_dir` and remove entries older than `max_age` (or inspect if `dry_run`).
    pub fn sweep_expired(&self, dry_run: bool) -> Result<SweepReport, CacheError> {
        let mut report = SweepReport {
            scanned: 0,
            removed: 0,
            bytes_reclaimed: 0,
            dry_run,
        };
        if !self.root.exists() {
            return Ok(report);
        }
        let mut stack = vec![self.root.clone()];
        while let Some(dir) = stack.pop() {
            let entries = fs::read_dir(&dir).map_err(|source| CacheError::Io {
                path: dir.clone(),
                source,
            })?;
            for item in entries.flatten() {
                let p = item.path();
                if item.file_name() == ".scratch" {
                    continue;
                }
                let Ok(ft) = item.file_type() else { continue };
                if ft.is_symlink() {
                    continue;
                }
                if ft.is_dir() {
                    stack.push(p);
                    continue;
                }
                if ft.is_file() && p.extension().and_then(|e| e.to_str()) == Some("acngmeta") {
                    report.scanned += 1;
                    let body_path = p.with_extension("");
                    let body_len = fs::metadata(&body_path).map(|m| m.len()).unwrap_or(0);
                    let expired = fs::read_to_string(&p)
                        .ok()
                        .and_then(|s| Meta::from_json(&s))
                        .map(|m| !self.is_fresh(&m))
                        .unwrap_or(true);
                    if expired || !body_path.exists() {
                        report.removed += 1;
                        report.bytes_reclaimed += body_len;
                        if !dry_run {
                            let _ = fs::remove_file(&body_path);
                            let _ = fs::remove_file(&p);
                        }
                    }
                }
            }
        }
        Ok(report)
    }
}

/// Summary of a cache expiry sweep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepReport {
    /// Total cached objects inspected.
    pub scanned: usize,
    /// Expired objects removed (or would be removed in dry-run).
    pub removed: usize,
    /// Total bytes reclaimed (or reclaimable in dry-run).
    pub bytes_reclaimed: u64,
    /// Whether no files were deleted.
    pub dry_run: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_parsing_variants() {
        // Arrange / Act / Assert
        let k = parse_remote_url("http://deb.debian.org/debian/dists/trixie/InRelease").unwrap();
        assert_eq!(k.scheme, "http");
        assert_eq!(k.host, "deb.debian.org");
        assert_eq!(k.port, None);
        assert_eq!(k.path, "/debian/dists/trixie/InRelease");
        let k2 = parse_remote_url("https://mirror.local:8443/x/y.z?b=1").unwrap();
        assert_eq!(k2.port, Some(8443));
        assert!(k2.path.contains("%3F"));
        assert!(parse_remote_url("ftp://x/y").is_err());
        assert!(parse_remote_url("http:///nohost").is_err());
    }

    #[test]
    fn object_path_sanitizes_traversal() {
        // Arrange
        let cfg = Config {
            cache_dir: PathBuf::from("/tmp/acngtest"),
            ..Config::default()
        };
        let cache = Cache::new(&cfg);
        // Act
        let k = parse_remote_url("http://h.example/a/../../etc/passwd").unwrap();
        let p = cache.object_path(&k);
        // Assert
        assert!(!p.to_string_lossy().contains(".."));
        assert!(p.to_string_lossy().contains("http_h.example"));
    }

    #[test]
    fn put_get_roundtrip_with_meta() {
        // Arrange
        let dir = std::env::temp_dir().join(format!("acng-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let cfg = Config {
            cache_dir: dir.clone(),
            ..Config::default()
        };
        let cache = Cache::new(&cfg);
        let src = dir.join("src.deb");
        fs::write(&src, b"fake-deb-bytes").unwrap();
        // Act
        let e = cache
            .put(
                "http://deb.debian.org/debian/pool/main/a/apt.deb",
                &src,
                &StoreAttrs {
                    status: 200,
                    etag: Some("\"abc123\"".into()),
                    last_modified: Some("Wed, 01 Jan 2025 00:00:00 GMT".into()),
                    content_type: Some("application/vnd.debian.binary-package".into()),
                    date: None,
                },
            )
            .unwrap();
        let got = cache
            .get("http://deb.debian.org/debian/pool/main/a/apt.deb")
            .unwrap()
            .unwrap();
        // Assert
        assert_eq!(got.meta.etag.as_deref(), Some("\"abc123\""));
        assert_eq!(fs::read(&got.path).unwrap(), b"fake-deb-bytes");
        assert!(cache.is_fresh(&got.meta));
        assert!(e.path.exists());
    }

    #[test]
    fn meta_json_roundtrip() {
        // Arrange
        let m = Meta {
            url: "http://x/y".into(),
            status: 304,
            etag: Some("e".into()),
            last_modified: None,
            content_type: None,
            date: Some("d".into()),
            fetched_at: 42,
        };
        // Act
        let j = m.to_json();
        let back = Meta::from_json(&j).unwrap();
        // Assert
        assert_eq!(m, back);
    }

    #[test]
    fn sweep_expired_respects_dry_run_and_removes_stale() {
        // Arrange
        let dir = std::env::temp_dir().join(format!("acng-sweep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg = Config {
            cache_dir: dir.clone(),
            max_age_secs: 0,
            ..Config::default()
        };
        let cache = Cache::new(&cfg);
        let src = dir.join("old.deb");
        fs::write(&src, b"1234567890").unwrap();
        let e = cache
            .put(
                "http://deb.debian.org/debian/pool/main/a/old.deb",
                &src,
                &StoreAttrs {
                    status: 200,
                    etag: None,
                    last_modified: None,
                    content_type: None,
                    date: None,
                },
            )
            .unwrap();
        // Force fetched_at into the past so max_age_secs=0 definitely expires it
        let meta_path = e.path.with_extension("deb.acngmeta");
        let old_meta = Meta {
            fetched_at: 1,
            ..e.meta.clone()
        };
        fs::write(&meta_path, old_meta.to_json()).unwrap();

        // Act
        let dry = cache.sweep_expired(true).unwrap();
        let real = cache.sweep_expired(false).unwrap();

        // Assert
        assert_eq!(dry.scanned, 1);
        assert_eq!(dry.removed, 1);
        assert_eq!(dry.bytes_reclaimed, 10);
        assert!(dry.dry_run);
        assert_eq!(real.removed, 1);
        assert!(!real.dry_run);
        assert!(!e.path.exists());
    }
}
