//! HTTP pull-through proxy core: request parsing, cache validation,
//! upstream fetch abstraction, and a minimal HTTP/1.1 server.
//!
//! Transport is deliberately small: one request per connection,
//! `Connection: close`, bodies streamed from the cache file. apt's
//! acquire methods cope with this fine.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::cache::{Cache, CacheError, Entry, StoreAttrs};
use crate::config::Config;

/// Maximum request head size (headers).
const MAX_HEAD: usize = 64 * 1024;
/// Upstream fetch timeout.
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);

/// A parsed HTTP request.
#[derive(Debug, Clone)]
pub struct Request {
    /// `GET`, `HEAD`, …
    pub method: String,
    /// Absolute URL when proxy-style, else origin-form path.
    pub target: String,
    /// `Host` header value.
    pub host: Option<String>,
    /// All headers, names lowercased.
    pub headers: BTreeMap<String, String>,
}

/// Response produced by the handler.
#[derive(Debug)]
pub struct Response {
    /// HTTP status code.
    pub status: u16,
    /// Reason phrase.
    pub reason: &'static str,
    /// Headers to emit (names as given).
    pub headers: Vec<(String, String)>,
    /// Body source: file path to stream, or inline bytes.
    pub body: Body,
    /// Whether the request method was HEAD (suppress body bytes).
    pub head_only: bool,
}

/// Where response bytes come from.
#[derive(Debug)]
pub enum Body {
    /// Stream this file.
    File(PathBuf),
    /// Stream a byte slice `[offset .. offset + len)` from a file.
    FileRange {
        /// Backing file path.
        path: PathBuf,
        /// Byte offset to seek to.
        offset: u64,
        /// Number of bytes to stream.
        len: u64,
    },
    /// Inline bytes (errors, tiny replies).
    Inline(Vec<u8>),
    /// No body.
    Empty,
}

impl Response {
    fn simple(status: u16, reason: &'static str, text: &str) -> Self {
        Self {
            status,
            reason,
            headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
            body: Body::Inline(text.as_bytes().to_vec()),
            head_only: false,
        }
    }
}

/// Upstream fetch result.
#[derive(Debug)]
pub struct Fetched {
    /// HTTP status.
    pub status: u16,
    /// Response headers (lowercased names).
    pub headers: BTreeMap<String, String>,
    /// Body written to this file by the fetcher.
    pub body_path: PathBuf,
}

/// Upstream fetch abstraction — production impl shells out to `curl`,
/// tests inject fixtures.
pub trait Fetcher: Send + Sync {
    /// Fetch `url`, sending `req_headers` (e.g. conditional validators).
    /// Must write the body to a fresh temp file and return its path.
    fn fetch(&self, url: &str, req_headers: &[(String, String)]) -> Result<Fetched, String>;
}

/// curl-backed fetcher: `curl -sS -D <hdrfile> -o <bodyfile>`.
pub struct CurlFetcher {
    /// curl binary path.
    pub curl_bin: String,
    /// Scratch dir for body/header files.
    pub scratch: PathBuf,
    /// Per-fetch timeout seconds.
    pub timeout_secs: u64,
}

impl CurlFetcher {
    /// Fetcher with defaults under `scratch`.
    pub fn new(scratch: PathBuf) -> Self {
        Self {
            curl_bin: "curl".to_string(),
            scratch,
            timeout_secs: FETCH_TIMEOUT.as_secs(),
        }
    }
}

impl Fetcher for CurlFetcher {
    fn fetch(&self, url: &str, req_headers: &[(String, String)]) -> Result<Fetched, String> {
        fs::create_dir_all(&self.scratch).map_err(|e| e.to_string())?;
        let id = format!(
            "{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let hdr = self.scratch.join(format!("{id}.hdr"));
        let body = self.scratch.join(format!("{id}.body"));
        let mut cmd = std::process::Command::new(&self.curl_bin);
        cmd.arg("--silent")
            .arg("--show-error")
            .arg("--location")
            .arg("--max-redirs")
            .arg("3")
            .arg("--connect-timeout")
            .arg("15")
            .arg("--max-time")
            .arg(self.timeout_secs.to_string())
            .arg("--dump-header")
            .arg(&hdr)
            .arg("--output")
            .arg(&body);
        for (k, v) in req_headers {
            cmd.arg("--header").arg(format!("{k}: {v}"));
        }
        cmd.arg(url);
        let out = cmd
            .output()
            .map_err(|e| format!("curl spawn failed: {e}"))?;
        if !out.status.success() {
            let _ = fs::remove_file(&body);
            let _ = fs::remove_file(&hdr);
            return Err(format!(
                "curl exited {:?}: {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        // Parse the (possibly multi-block, redirects) header dump: use
        // the LAST block — curl -L concatenates header blocks.
        let text = fs::read_to_string(&hdr).map_err(|e| e.to_string())?;
        let mut status = 0u16;
        let mut headers = BTreeMap::new();
        let mut block: Vec<&str> = Vec::new();
        for line in text.lines() {
            if line.starts_with("HTTP/") {
                if !block.is_empty() {
                    status = parse_status_line(block[0]).unwrap_or(status);
                    collect_headers(&block[1..], &mut headers);
                }
                block.clear();
            }
            block.push(line);
        }
        if !block.is_empty() {
            status = parse_status_line(block[0]).unwrap_or(status);
            collect_headers(&block[1..], &mut headers);
        }
        if status == 0 {
            return Err("curl produced no HTTP status".to_string());
        }
        Ok(Fetched {
            status,
            headers,
            body_path: body,
        })
    }
}

fn parse_status_line(line: &str) -> Option<u16> {
    // "HTTP/1.1 200 OK"
    line.split_whitespace().nth(1)?.parse::<u16>().ok()
}

fn collect_headers(lines: &[&str], out: &mut BTreeMap<String, String>) {
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            out.insert(k.trim().to_lowercase(), v.trim().to_string());
        }
    }
}

/// Runtime cache traffic counters.
#[derive(Debug, Default)]
pub struct Stats {
    /// Fresh cache hits.
    pub hits: AtomicU64,
    /// Cache misses fetched upstream.
    pub misses: AtomicU64,
    /// Conditional revalidations (304/refreshed).
    pub revalidated: AtomicU64,
    /// HTTP 206 Partial Content responses served.
    pub partial_responses: AtomicU64,
    /// Total payload bytes served to clients.
    pub bytes_served: AtomicU64,
}

/// Snapshot of runtime cache counters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatsSnapshot {
    /// Fresh cache hits.
    pub hits: u64,
    /// Cache misses fetched upstream.
    pub misses: u64,
    /// Conditional revalidations.
    pub revalidated: u64,
    /// HTTP 206 Partial Content responses served.
    pub partial_responses: u64,
    /// Total payload bytes served.
    pub bytes_served: u64,
}

impl Stats {
    fn snapshot(&self) -> StatsSnapshot {
        StatsSnapshot {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            revalidated: self.revalidated.load(Ordering::Relaxed),
            partial_responses: self.partial_responses.load(Ordering::Relaxed),
            bytes_served: self.bytes_served.load(Ordering::Relaxed),
        }
    }
}

impl StatsSnapshot {
    /// Render stats as JSON.
    pub fn to_json(&self) -> String {
        format!(
            "{{\"hits\":{},\"misses\":{},\"revalidated\":{},\"partial_responses\":{},\"bytes_served\":{}}}",
            self.hits, self.misses, self.revalidated, self.partial_responses, self.bytes_served
        )
    }
}

/// The proxy engine: cache + fetcher + config.
pub struct Proxy {
    /// Cache store.
    pub cache: Cache,
    /// Fetcher implementation.
    pub fetcher: Box<dyn Fetcher>,
    /// Config snapshot.
    pub cfg: Config,
    /// Runtime traffic statistics.
    pub stats: Stats,
}

impl Proxy {
    /// Engine over `cfg` with `fetcher`.
    pub fn new(cfg: Config, fetcher: Box<dyn Fetcher>) -> Self {
        let cache = Cache::new(&cfg);
        Self {
            cache,
            fetcher,
            cfg,
            stats: Stats::default(),
        }
    }

    /// Return a snapshot of runtime statistics.
    pub fn stats(&self) -> StatsSnapshot {
        self.stats.snapshot()
    }

    /// Resolve the effective upstream URL for a request target,
    /// honoring `Remap` host rewrites.
    fn upstream_url(&self, req: &Request) -> Result<String, String> {
        let url = if req.target.starts_with("http://") || req.target.starts_with("https://") {
            req.target.clone()
        } else {
            let host = req
                .host
                .clone()
                .ok_or_else(|| "missing Host header".to_string())?;
            format!("http://{host}{}", req.target)
        };
        // Remap: http://host/... -> configured base + path
        if let Ok(key) = crate::cache::parse_remote_url(&url) {
            if let Some(base) = self.cfg.remap.get(&key.host) {
                let suffix = key.path.trim_start_matches('/');
                return Ok(format!("{base}/{suffix}"));
            }
        }
        Ok(url)
    }

    /// Host allow-list check.
    fn host_allowed(&self, url: &str) -> bool {
        if self.cfg.allowed_hosts.is_empty() {
            return true;
        }
        crate::cache::parse_remote_url(url)
            .map(|k| self.cfg.allowed_hosts.iter().any(|h| h == &k.host))
            .unwrap_or(false)
    }

    /// Handle one request → response (no socket I/O).
    pub fn handle(&self, req: &Request) -> Response {
        if req.method != "GET" && req.method != "HEAD" {
            return Response::simple(405, "Method Not Allowed", "only GET/HEAD supported\n");
        }
        let head_only = req.method == "HEAD";
        if req.target == "/_stats" {
            let body = self.stats().to_json();
            return Response {
                status: 200,
                reason: "OK",
                headers: vec![("Content-Type".to_string(), "application/json".to_string())],
                body: Body::Inline(body.into_bytes()),
                head_only,
            };
        }
        if req.target == "/acng-report.html" {
            let s = self.stats();
            let html = format!(
                "<!doctype html><html><head><title>SigmaOS APT Cache Report</title></head>\
                 <body><h1>SigmaOS APT Cache</h1><ul>\
                 <li>Hits: {}</li><li>Misses: {}</li><li>Revalidated: {}</li>\
                 <li>Partial (206): {}</li><li>Bytes served: {}</li>\
                 </ul></body></html>\n",
                s.hits, s.misses, s.revalidated, s.partial_responses, s.bytes_served
            );
            return Response {
                status: 200,
                reason: "OK",
                headers: vec![(
                    "Content-Type".to_string(),
                    "text/html; charset=utf-8".to_string(),
                )],
                body: Body::Inline(html.into_bytes()),
                head_only,
            };
        }

        let url = match self.upstream_url(req) {
            Ok(u) => u,
            Err(e) => return Response::simple(400, "Bad Request", &format!("{e}\n")),
        };
        if !self.host_allowed(&url) {
            return Response::simple(403, "Forbidden", "host not in AllowedHosts\n");
        }
        let range_hdr = if head_only {
            None
        } else {
            req.headers.get("range").map(String::as_str)
        };

        // Cache lookup.
        let cached = match self.cache.get(&url) {
            Ok(e) => e,
            Err(e) => {
                return Response::simple(500, "Internal Server Error", &format!("cache: {e}\n"));
            }
        };

        if let Some(entry) = &cached {
            if self.cache.is_fresh(&entry.meta) {
                self.stats.hits.fetch_add(1, Ordering::Relaxed);
                return self.serve_cached(entry, 200, "HIT", head_only, range_hdr);
            }
            // Stale: conditional revalidation.
            match self.revalidate(&url, entry, head_only, range_hdr) {
                Ok(resp) => return resp,
                Err(e) => {
                    // Upstream unreachable: serve stale rather than fail
                    // (apt-cacher-ng stale-if-error posture).
                    self.stats.hits.fetch_add(1, Ordering::Relaxed);
                    let mut r = self.serve_cached(entry, 200, "STALE", head_only, range_hdr);
                    r.headers.push((
                        "X-ACNG-Warning".to_string(),
                        format!("revalidate failed: {e}"),
                    ));
                    return r;
                }
            }
        }

        // Cache miss: fetch and store.
        self.stats.misses.fetch_add(1, Ordering::Relaxed);
        match self.fetcher.fetch(&url, &[]) {
            Ok(f) if f.status == 200 => {
                match self.store_fetched(&url, &f) {
                    Ok(entry) => self.serve_cached(&entry, 200, "MISS", head_only, range_hdr),
                    Err(e) => {
                        // Store failed — still serve the fetched body.
                        let mut headers = origin_headers(&f.headers);
                        headers.push(("X-ACNG-Cache".to_string(), "NOSTORE".to_string()));
                        Response {
                            status: 200,
                            reason: "OK",
                            headers,
                            body: Body::File(f.body_path.clone()),
                            head_only,
                        }
                        .with_note(&e)
                    }
                }
            }
            Ok(f) => {
                // Non-200: pass through without caching.
                let mut headers = origin_headers(&f.headers);
                headers.push(("X-ACNG-Cache".to_string(), "PASS".to_string()));
                Response {
                    status: f.status,
                    reason: reason_for(f.status),
                    headers,
                    body: Body::File(f.body_path),
                    head_only,
                }
            }
            Err(e) => Response::simple(502, "Bad Gateway", &format!("upstream: {e}\n")),
        }
    }

    fn revalidate(
        &self,
        url: &str,
        entry: &Entry,
        head_only: bool,
        range_hdr: Option<&str>,
    ) -> Result<Response, String> {
        let mut cond = Vec::new();
        if let Some(et) = &entry.meta.etag {
            cond.push(("If-None-Match".to_string(), et.clone()));
        }
        if let Some(lm) = &entry.meta.last_modified {
            cond.push(("If-Modified-Since".to_string(), lm.clone()));
        }
        let f = self.fetcher.fetch(url, &cond)?;
        if f.status == 304 {
            // Refresh freshness timestamp without touching the body.
            let _ = self.cache.put(
                url,
                &entry.path,
                &StoreAttrs {
                    status: entry.meta.status,
                    etag: entry.meta.etag.clone(),
                    last_modified: entry.meta.last_modified.clone(),
                    content_type: entry.meta.content_type.clone(),
                    date: entry.meta.date.clone(),
                },
            );
            self.stats.revalidated.fetch_add(1, Ordering::Relaxed);
            return Ok(self.serve_cached(entry, 304, "REVALIDATED", head_only, None));
        }
        if f.status == 200 {
            let new_entry = self.store_fetched(url, &f).map_err(|e| e.to_string())?;
            self.stats.revalidated.fetch_add(1, Ordering::Relaxed);
            return Ok(self.serve_cached(&new_entry, 200, "REFRESHED", head_only, range_hdr));
        }
        // Other statuses: pass through.
        Ok(Response {
            status: f.status,
            reason: reason_for(f.status),
            headers: {
                let mut h = origin_headers(&f.headers);
                h.push(("X-ACNG-Cache".to_string(), "PASS".to_string()));
                h
            },
            body: Body::File(f.body_path),
            head_only,
        })
    }

    fn store_fetched(&self, url: &str, f: &Fetched) -> Result<Entry, CacheError> {
        self.cache.put(
            url,
            &f.body_path,
            &StoreAttrs {
                status: f.status,
                etag: f.headers.get("etag").cloned(),
                last_modified: f.headers.get("last-modified").cloned(),
                content_type: f.headers.get("content-type").cloned(),
                date: f.headers.get("date").cloned(),
            },
        )
    }

    fn serve_cached(
        &self,
        entry: &Entry,
        status: u16,
        via: &str,
        head_only: bool,
        range_hdr: Option<&str>,
    ) -> Response {
        let mut headers = Vec::new();
        if let Some(ct) = &entry.meta.content_type {
            headers.push(("Content-Type".to_string(), ct.clone()));
        }
        if let Some(et) = &entry.meta.etag {
            headers.push(("ETag".to_string(), et.clone()));
        }
        if let Some(lm) = &entry.meta.last_modified {
            headers.push(("Last-Modified".to_string(), lm.clone()));
        }
        headers.push(("Accept-Ranges".to_string(), "bytes".to_string()));
        headers.push(("X-ACNG-Cache".to_string(), via.to_string()));

        let total_len = fs::metadata(&entry.path).map(|m| m.len()).ok();
        if status == 200 {
            if let (Some(rh), Some(total)) = (range_hdr, total_len) {
                if let Some((start, end)) = parse_byte_range(rh, total) {
                    let slice_len = end - start + 1;
                    headers.push(("Content-Length".to_string(), slice_len.to_string()));
                    headers.push((
                        "Content-Range".to_string(),
                        format!("bytes {start}-{end}/{total}"),
                    ));
                    self.stats.partial_responses.fetch_add(1, Ordering::Relaxed);
                    self.stats
                        .bytes_served
                        .fetch_add(slice_len, Ordering::Relaxed);
                    return Response {
                        status: 206,
                        reason: reason_for(206),
                        headers,
                        body: Body::FileRange {
                            path: entry.path.clone(),
                            offset: start,
                            len: slice_len,
                        },
                        head_only,
                    };
                }
                headers.push(("Content-Range".to_string(), format!("bytes */{total}")));
                return Response {
                    status: 416,
                    reason: reason_for(416),
                    headers,
                    body: Body::Empty,
                    head_only: false,
                };
            }
        }

        if let Some(len) = total_len {
            headers.push(("Content-Length".to_string(), len.to_string()));
            if status != 304 && !head_only {
                self.stats.bytes_served.fetch_add(len, Ordering::Relaxed);
            }
        }
        Response {
            status,
            reason: reason_for(status),
            headers,
            body: if status == 304 {
                Body::Empty
            } else {
                Body::File(entry.path.clone())
            },
            head_only,
        }
    }
}

/// Parse an HTTP `Range: bytes=...` header against `total_len`.
/// Returns inclusive `(start, end)` if satisfiable, or `None` for 416.
pub fn parse_byte_range(header: &str, total_len: u64) -> Option<(u64, u64)> {
    if total_len == 0 {
        return None;
    }
    let spec = header.trim().strip_prefix("bytes=")?;
    // Reject multi-range for simplicity; single range covers all APT resume needs.
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let a = a.trim();
    let b = b.trim();
    if a.is_empty() {
        let suffix: u64 = b.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total_len.saturating_sub(suffix);
        return Some((start, total_len - 1));
    }
    let start: u64 = a.parse().ok()?;
    if start >= total_len {
        return None;
    }
    let end = if b.is_empty() {
        total_len - 1
    } else {
        let e: u64 = b.parse().ok()?;
        if e < start {
            return None;
        }
        e.min(total_len - 1)
    };
    Some((start, end))
}

trait WithNote {
    fn with_note(self, note: &CacheError) -> Self;
}

impl WithNote for Response {
    fn with_note(mut self, note: &CacheError) -> Self {
        self.headers
            .push(("X-ACNG-Warning".to_string(), note.to_string()));
        self
    }
}

fn origin_headers(h: &BTreeMap<String, String>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (k, v) in h {
        let lk = k.to_lowercase();
        if matches!(
            lk.as_str(),
            "content-type" | "etag" | "last-modified" | "content-length" | "accept-ranges"
        ) {
            out.push((k.clone(), v.clone()));
        }
    }
    out
}

fn reason_for(status: u16) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        416 => "Range Not Satisfiable",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        _ => "Status",
    }
}

/// Parse a request head (`METHOD target HTTP/x\r\nHeaders\r\n\r\n`).
pub fn parse_request(head: &str) -> Result<Request, String> {
    let mut lines = head.split("\r\n");
    let req_line = lines.next().ok_or("empty request")?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next().ok_or("missing method")?.to_string();
    let target = parts.next().ok_or("missing target")?.to_string();
    if parts.next().is_none() {
        return Err("malformed request line".to_string());
    }
    let mut headers = BTreeMap::new();
    let mut host = None;
    for l in lines {
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            let k = k.trim().to_lowercase();
            let v = v.trim().to_string();
            if k == "host" {
                host = Some(v.clone());
            }
            headers.insert(k, v);
        }
    }
    Ok(Request {
        method,
        target,
        host,
        headers,
    })
}

/// Read one request head from the stream (up to MAX_HEAD).
fn read_head(stream: &mut TcpStream) -> Result<String, String> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        let n = stream.read(&mut chunk).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if buf.len() > MAX_HEAD {
            return Err("request head too large".to_string());
        }
    }
    String::from_utf8(buf).map_err(|_| "non-UTF8 request head".to_string())
}

fn write_response(stream: &mut TcpStream, resp: &Response) -> Result<(), String> {
    let mut out = format!("HTTP/1.1 {} {}\r\n", resp.status, resp.reason);
    out.push_str("Connection: close\r\n");
    let mut has_len = false;
    for (k, v) in &resp.headers {
        if k.eq_ignore_ascii_case("content-length") {
            has_len = true;
        }
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    // Determine body length for File bodies.
    let file_len = match &resp.body {
        Body::File(p) => fs::metadata(p).ok().map(|m| m.len()),
        Body::FileRange { len, .. } => Some(*len),
        Body::Inline(b) => Some(b.len() as u64),
        Body::Empty => Some(0),
    };
    if !has_len {
        if let Some(l) = file_len {
            out.push_str(&format!("Content-Length: {l}\r\n"));
        }
    }
    out.push_str("\r\n");
    stream
        .write_all(out.as_bytes())
        .map_err(|e| e.to_string())?;
    if resp.head_only {
        return Ok(());
    }
    match &resp.body {
        Body::File(p) => {
            let mut f = fs::File::open(p).map_err(|e| e.to_string())?;
            std::io::copy(&mut f, stream).map_err(|e| e.to_string())?;
        }
        Body::FileRange { path, offset, len } => {
            let mut f = fs::File::open(path).map_err(|e| e.to_string())?;
            f.seek(SeekFrom::Start(*offset))
                .map_err(|e| e.to_string())?;
            let mut limited = f.take(*len);
            std::io::copy(&mut limited, stream).map_err(|e| e.to_string())?;
        }
        Body::Inline(b) => stream.write_all(b).map_err(|e| e.to_string())?,
        Body::Empty => {}
    }
    Ok(())
}

/// Serve one accepted connection (used by tests and the accept loop).
pub fn handle_connection(stream: TcpStream, proxy: &Proxy) -> Result<(), String> {
    stream.set_read_timeout(Some(Duration::from_secs(30))).ok();
    stream
        .set_write_timeout(Some(Duration::from_secs(120)))
        .ok();
    let mut s = stream.try_clone().map_err(|e| e.to_string())?;
    let head = read_head(&mut s)?;
    let req = parse_request(&head)?;
    let resp = proxy.handle(&req);
    write_response(&mut s, &resp)
}

/// Blocking accept loop — one thread per connection.
pub fn serve(listener: TcpListener, proxy: Arc<Proxy>) -> std::io::Result<()> {
    for conn in listener.incoming() {
        match conn {
            Ok(stream) => {
                let p = Arc::clone(&proxy);
                std::thread::spawn(move || {
                    let _ = handle_connection(stream, &p);
                });
            }
            Err(e) => {
                if e.kind() != std::io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Fake fetcher serving fixture bodies keyed by URL.
    struct FakeFetcher {
        hits: Mutex<Vec<String>>,
        bodies: BTreeMap<String, (u16, Vec<u8>)>,
        dir: PathBuf,
    }

    impl FakeFetcher {
        fn new(dir: PathBuf) -> Self {
            Self {
                hits: Mutex::new(Vec::new()),
                bodies: BTreeMap::new(),
                dir,
            }
        }
        fn with(mut self, url: &str, status: u16, body: &[u8]) -> Self {
            self.bodies.insert(url.to_string(), (status, body.to_vec()));
            self
        }
    }

    impl Fetcher for FakeFetcher {
        fn fetch(&self, url: &str, _h: &[(String, String)]) -> Result<Fetched, String> {
            self.hits.lock().unwrap().push(url.to_string());
            let (status, body) = self
                .bodies
                .get(url)
                .cloned()
                .unwrap_or((404, b"nf".to_vec()));
            let p = self
                .dir
                .join(format!("f{}", self.hits.lock().unwrap().len()));
            fs::write(&p, &body).map_err(|e| e.to_string())?;
            let mut headers = BTreeMap::new();
            headers.insert("content-type".to_string(), "text/plain".to_string());
            Ok(Fetched {
                status,
                headers,
                body_path: p,
            })
        }
    }

    fn test_proxy(dir: &std::path::Path, fetcher: FakeFetcher) -> Proxy {
        let cfg = Config {
            cache_dir: dir.join("cache"),
            ..Config::default()
        };
        Proxy::new(cfg, Box::new(fetcher))
    }

    fn req(target: &str, host: Option<&str>) -> Request {
        Request {
            method: "GET".to_string(),
            target: target.to_string(),
            host: host.map(String::from),
            headers: BTreeMap::new(),
        }
    }

    #[test]
    fn cache_miss_fetches_and_stores_then_hit() {
        // Arrange
        let dir = std::env::temp_dir().join(format!("acng-p-{}", std::process::id()));
        let fxdir = dir.join("fx");
        fs::create_dir_all(&fxdir).unwrap();
        let url = "http://deb.debian.org/debian/dists/trixie/InRelease";
        let f = FakeFetcher::new(fxdir).with(url, 200, b"inrelease-body");
        let proxy = test_proxy(&dir, f);
        // Act — first request (miss)
        let r1 = proxy.handle(&req(
            "/debian/dists/trixie/InRelease",
            Some("deb.debian.org"),
        ));
        // Assert miss stored + served
        assert_eq!(r1.status, 200);
        assert!(r1
            .headers
            .iter()
            .any(|(k, v)| k == "X-ACNG-Cache" && v == "MISS"));
        // Act — second request (hit, fresh)
        let r2 = proxy.handle(&req(
            "/debian/dists/trixie/InRelease",
            Some("deb.debian.org"),
        ));
        // Assert
        assert_eq!(r2.status, 200);
        assert!(r2
            .headers
            .iter()
            .any(|(k, v)| k == "X-ACNG-Cache" && v == "HIT"));
    }

    #[test]
    fn absolute_uri_target_works() {
        // Arrange
        let dir = std::env::temp_dir().join(format!("acng-a-{}", std::process::id()));
        let fxdir = dir.join("fx");
        fs::create_dir_all(&fxdir).unwrap();
        let url = "http://deb.debian.org/debian/x";
        let f = FakeFetcher::new(fxdir).with(url, 200, b"x");
        let proxy = test_proxy(&dir, f);
        // Act
        let r = proxy.handle(&req(url, None));
        // Assert
        assert_eq!(r.status, 200);
    }

    #[test]
    fn method_not_allowed_and_missing_host() {
        // Arrange
        let dir = std::env::temp_dir().join(format!("acng-m-{}", std::process::id()));
        let fxdir = dir.join("fx");
        fs::create_dir_all(&fxdir).unwrap();
        let proxy = test_proxy(&dir, FakeFetcher::new(fxdir));
        // Act / Assert
        let mut post = req("/x", Some("h"));
        post.method = "POST".to_string();
        assert_eq!(proxy.handle(&post).status, 405);
        assert_eq!(proxy.handle(&req("/x", None)).status, 400);
    }

    #[test]
    fn parse_request_head() {
        // Arrange
        let head = "GET http://h/p?q=1 HTTP/1.1\r\nHost: h\r\nX-A: b\r\n\r\n";
        // Act
        let r = parse_request(head).unwrap();
        // Assert
        assert_eq!(r.method, "GET");
        assert_eq!(r.target, "http://h/p?q=1");
        assert_eq!(r.host.as_deref(), Some("h"));
        assert_eq!(r.headers.get("x-a").map(String::as_str), Some("b"));
    }

    #[test]
    fn allowed_hosts_enforced() {
        // Arrange
        let dir = std::env::temp_dir().join(format!("acng-h-{}", std::process::id()));
        let fxdir = dir.join("fx");
        fs::create_dir_all(&fxdir).unwrap();
        let cfg = Config {
            cache_dir: dir.join("cache"),
            allowed_hosts: vec!["deb.debian.org".to_string()],
            ..Config::default()
        };
        let proxy = Proxy::new(cfg, Box::new(FakeFetcher::new(fxdir)));
        // Act / Assert
        assert_eq!(proxy.handle(&req("/x", Some("evil.example"))).status, 403);
        assert_eq!(
            proxy.handle(&req("/x", Some("deb.debian.org"))).status,
            404 // allowed through; fake fetcher has no fixture → upstream 404 pass-through
        );
    }

    #[test]
    fn range_206_416_and_stats_endpoint() {
        // Arrange
        let dir = std::env::temp_dir().join(format!("acng-rng-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let fxdir = dir.join("fx");
        fs::create_dir_all(&fxdir).unwrap();
        let url = "http://deb.debian.org/debian/pool/pkg.deb";
        let f = FakeFetcher::new(fxdir).with(url, 200, b"0123456789");
        let proxy = test_proxy(&dir, f);

        // Act
        let r_full = proxy.handle(&req(url, None));
        let mut r_part_req = req(url, None);
        r_part_req
            .headers
            .insert("range".to_string(), "bytes=2-5".to_string());
        let r_part = proxy.handle(&r_part_req);
        let mut r_bad_req = req(url, None);
        r_bad_req
            .headers
            .insert("range".to_string(), "bytes=99-120".to_string());
        let r_bad = proxy.handle(&r_bad_req);
        let stats_resp = proxy.handle(&req("/_stats", None));

        // Assert
        assert_eq!(r_full.status, 200);
        assert_eq!(r_part.status, 206);
        assert!(r_part
            .headers
            .iter()
            .any(|(k, v)| k == "Content-Range" && v == "bytes 2-5/10"));
        assert_eq!(r_bad.status, 416);
        assert_eq!(stats_resp.status, 200);
        let stats_body = match stats_resp.body {
            Body::Inline(b) => String::from_utf8(b).unwrap(),
            _ => panic!("expected inline stats json"),
        };
        assert!(stats_body.contains("\"misses\":1"));
        assert!(stats_body.contains("\"hits\":2"));
        assert!(stats_body.contains("\"partial_responses\":1"));
        assert_eq!(parse_byte_range("bytes=-4", 10), Some((6, 9)));
    }
}
