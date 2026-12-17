//! The files of `public/`: `app.get(['/admin', '/admin/'], res.sendFile('admin.html'))` and
//! `express.static(staticDir, { setHeaders: staticCacheHeaders })` of routes/index.js, ported
//! from serve-static 2.2 and send 1.2 (fallthrough mode):
//! - only GET and HEAD; the path is decoded, `.`/`..` segments are resolved, and a path that
//!   leaves the directory, names a dot-file or does not exist falls through to the API routes
//!   (and then the 404 page); so does a path that does not decode;
//! - a directory without the trailing slash is redirected (301), with one its `index.html` is sent;
//! - ETag (weak, size and mtime), Last-Modified, Accept-Ranges, Cache-Control, the Content-Type of
//!   mime-types, conditional requests (304, 412) and single byte ranges (206, 416);
//! - an error after the file was found (412, 416, a read error) is the error page of Express.
//!
//! `/api/...` paths skip the disk when `public/` has no `api` entry (checked at start-up): the
//! lookup could only fall through there.

use crate::routes::express::{decode_uri_component, encode_url, escape_html, fresh, joined, parse_http_date, status_page, token_list};
use crate::routes::mime_types;
use crate::security_headers::is_admin_request_path;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::fs::Metadata;
use std::io::{ErrorKind, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

/// Cache-Control values of `staticCacheHeaders` (the JS `IMMUTABLE` and `ICONS`).
pub(crate) const IMMUTABLE: &str = "public, max-age=31536000, immutable";
pub(crate) const ICONS: &str = "public, max-age=3600, stale-while-revalidate=86400";
/// send's default (`maxAge` 0).
pub(crate) const DEFAULT_CACHE: &str = "public, max-age=0";
/// Size of the chunks a file is sent in.
const CHUNK: u64 = 64 * 1024;

/// The directory served, resolved once at start-up.
#[derive(Debug, Clone)]
pub struct StaticSite {
    /// `path.resolve(staticDir)`.
    root: PathBuf,
    /// Whether the directory has an entry named `api`.
    has_api: bool,
}

impl StaticSite {
    pub fn new(dir: &Path) -> Self {
        let root = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
        let has_api = std::fs::symlink_metadata(root.join("api")).is_ok();
        Self { root, has_api }
    }
}

/// The admin route and express.static, as one middleware in front of the API routes.
pub async fn serve(State(site): State<Arc<StaticSite>>, request: Request, next: Next) -> Response {
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return next.run(request).await;
    }
    // the parts send reads (a `&Request` is not `Send`, its body is not `Sync`)
    let asked = Asked { method: request.method().clone(), uri: request.uri().clone(), headers: request.headers().clone() };
    let outcome = if is_admin_route(asked.uri.path()) {
        site.admin_page(&asked).await
    } else {
        site.lookup(&asked).await
    };
    match outcome {
        Outcome::Answer(response) => response,
        Outcome::FallThrough => next.run(request).await,
    }
}

/// The request line and headers of a GET or HEAD.
struct Asked {
    method: Method,
    uri: axum::http::Uri,
    headers: HeaderMap,
}

enum Outcome {
    Answer(Response),
    /// `next()`: the file service has no answer.
    FallThrough,
}

/// Express' `app.get(['/admin', '/admin/'])`: matched case-insensitively on the raw path, with
/// one more trailing slash allowed (non-strict routing).
fn is_admin_route(raw_path: &str) -> bool {
    matches!(raw_path.to_ascii_lowercase().as_str(), "/admin" | "/admin/" | "/admin//")
}

/// What a request names in the directory.
struct Target {
    /// The full path (with a trailing separator when the decoded path had one).
    path: PathBuf,
    /// The raw path ends with `/`: send `index.html` of the directory.
    index: bool,
}

impl StaticSite {
    /// `res.sendFile('admin.html', { root })`: every error is the error page (`next(err)`); a
    /// directory of that name passes on (EISDIR).
    async fn admin_page(&self, request: &Asked) -> Outcome {
        let path = self.root.join("admin.html");
        match tokio::fs::metadata(&path).await {
            Err(error) => Outcome::Answer(status_page(stat_error_status(&error))),
            Ok(metadata) if metadata.is_dir() => Outcome::FallThrough,
            Ok(metadata) => Outcome::Answer(self.send(request, &path, &metadata).await),
        }
    }

    /// serve-static + send's `pipe`, `sendIndex` and `sendFile`.
    async fn lookup(&self, request: &Asked) -> Outcome {
        let Some(target) = self.target(request.uri.path()) else {
            return Outcome::FallThrough;
        };
        if target.index {
            let path = target.path.join("index.html");
            return match tokio::fs::metadata(&path).await {
                Ok(metadata) if metadata.is_dir() => Outcome::FallThrough,
                Ok(metadata) => Outcome::Answer(self.send(request, &path, &metadata).await),
                Err(error) => before_file(stat_error_status(&error)),
            };
        }
        let ends_with_separator = target.path.as_os_str().as_encoded_bytes().ends_with(b"/");
        match tokio::fs::metadata(&target.path).await {
            Err(error) => before_file(stat_error_status(&error)),
            Ok(metadata) if metadata.is_dir() => Outcome::Answer(redirect_to_directory(request)),
            Ok(_) if ends_with_separator => Outcome::FallThrough,
            Ok(metadata) => Outcome::Answer(self.send(request, &target.path, &metadata).await),
        }
    }

    /// The file a raw request path names, or `None` where send gives up before the disk (a path
    /// that does not decode, has a NUL, leaves the directory or names a dot-file) and where
    /// only `/api/...` of a directory without `api` could be meant.
    fn target(&self, raw_path: &str) -> Option<Target> {
        let decoded = decode_uri_component(raw_path)?;
        if decoded.contains('\0') {
            return None;
        }
        let normalized = normalize_relative(&format!("./{decoded}"));
        // UP_PATH_REGEXP: a `..` segment, with `/` or `\` as separator
        if normalized.split(['/', '\\']).any(|segment| segment == "..") {
            return None;
        }
        let parts: Vec<&str> = normalized.split('/').collect();
        if parts.iter().any(|part| part.len() > 1 && part.starts_with('.')) {
            return None;
        }
        if !self.has_api && parts.first() == Some(&"api") {
            return None;
        }
        // `normalize(join(root, path))`: `.` is the directory itself, `./` the same with a separator
        let path = match normalized.as_str() {
            "." => self.root.clone(),
            "./" => self.root.join(""),
            relative => self.root.join(relative),
        };
        Some(Target { path, index: raw_path.ends_with('/') })
    }

    /// send's `send(path, stat)`: headers, conditional request, range, body.
    async fn send(&self, request: &Asked, path: &Path, metadata: &Metadata) -> Response {
        let request_headers = &request.headers;
        let mut headers = HeaderMap::new();
        // `headers` event: staticCacheHeaders; then the defaults send sets where nothing is set.
        // An admin path keeps the `no-cache` the security headers set before (added on the way out).
        let relative = path.strip_prefix(&self.root).ok().map(|p| p.to_string_lossy().replace('\\', "/"));
        let rule = relative.as_deref().and_then(|relative| cache_rule(relative, has_version_query(request.uri.query())));
        let admin = is_admin_request_path(request.uri.path());
        if let Some(value) = rule.or((!admin).then_some(DEFAULT_CACHE)) {
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(value));
        }
        headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        let modified = metadata.modified().ok();
        let last_modified = modified.map(httpdate);
        if let Some(value) = last_modified.as_deref().and_then(|v| HeaderValue::from_str(v).ok()) {
            headers.insert(header::LAST_MODIFIED, value);
        }
        let etag = stat_etag(metadata.len(), modified);
        if let Ok(value) = HeaderValue::from_str(&etag) {
            headers.insert(header::ETAG, value);
        }
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let content_type = mime_types::content_type(&name).unwrap_or("application/octet-stream");
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));

        if is_conditional(request_headers) {
            if precondition_fails(request_headers, &etag, last_modified.as_deref()) {
                return error_after_file(headers, StatusCode::PRECONDITION_FAILED, None);
            }
            if fresh(request_headers, Some(&etag), last_modified.as_deref()) {
                return not_modified(headers);
            }
        }

        let size = metadata.len();
        let mut status = StatusCode::OK;
        let (mut offset, mut length) = (0, size);
        let range = joined(request_headers, header::RANGE).filter(|r| r.trim_start_matches(' ').starts_with("bytes="));
        if let Some(range) = range {
            let mut ranges = parse_range(size, &range);
            if !range_is_fresh(request_headers, &etag, last_modified.as_deref()) {
                ranges = Ranges::Ignore;
            }
            match ranges {
                Ranges::Unsatisfiable => {
                    let content_range = format!("bytes */{size}");
                    return error_after_file(headers, StatusCode::RANGE_NOT_SATISFIABLE, Some(content_range));
                }
                Ranges::List(list) if list.len() == 1 => {
                    let (start, end) = list[0];
                    status = StatusCode::PARTIAL_CONTENT;
                    if let Ok(value) = HeaderValue::from_str(&format!("bytes {start}-{end}/{size}")) {
                        headers.insert(header::CONTENT_RANGE, value);
                    }
                    offset = start;
                    length = end - start + 1;
                }
                _ => {}
            }
        }
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
        let body = if request.method == Method::HEAD {
            Body::empty()
        } else {
            match open_at(path, offset).await {
                Ok(file) => file_body(file, length),
                Err(error) => return error_after_file(headers, stat_error_status(&error), None),
            }
        };
        let mut response = (status, body).into_response();
        response.headers_mut().extend(headers);
        response
    }
}

/// An error of send before a file was found: below 500 serve-static passes on (`next()`),
/// otherwise it is the error page (`next(err)`).
fn before_file(status: StatusCode) -> Outcome {
    if status.as_u16() < 500 {
        Outcome::FallThrough
    } else {
        Outcome::Answer(status_page(status))
    }
}

/// `onStatError`: 404 for a missing path (ENOENT, ENOTDIR, ENAMETOOLONG), 500 for the rest.
fn stat_error_status(error: &std::io::Error) -> StatusCode {
    match error.kind() {
        ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::InvalidFilename => StatusCode::NOT_FOUND,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// An error after the file was found: the final handler's page, which keeps the headers send
/// had set (Cache-Control, ETag, ...) but not Content-Range, except the one of the error (416).
fn error_after_file(file_headers: HeaderMap, status: StatusCode, content_range: Option<String>) -> Response {
    let mut response = status_page(status);
    for (name, value) in &file_headers {
        let content = *name == header::CONTENT_RANGE || *name == header::CONTENT_LENGTH;
        if !content && !response.headers().contains_key(name) {
            response.headers_mut().insert(name.clone(), value.clone());
        }
    }
    if let Some(value) = content_range.and_then(|v| HeaderValue::from_str(&v).ok()) {
        response.headers_mut().insert(header::CONTENT_RANGE, value);
    }
    response
}

/// send's `notModified`: 304 without the content headers.
fn not_modified(mut headers: HeaderMap) -> Response {
    for name in [header::CONTENT_ENCODING, header::CONTENT_LANGUAGE, header::CONTENT_LENGTH, header::CONTENT_RANGE, header::CONTENT_TYPE] {
        headers.remove(name);
    }
    let mut response = (StatusCode::NOT_MODIFIED, crate::routes::express::no_body()).into_response();
    response.headers_mut().extend(headers);
    response
}

/// serve-static's redirect of a directory: `<original path>/` (leading slashes collapsed) with
/// the query, as a small HTML page.
fn redirect_to_directory(request: &Asked) -> Response {
    let original = &request.uri;
    let mut path = format!("{}/", original.path());
    let slashes = path.bytes().take_while(|&b| b == b'/').count();
    if slashes > 1 {
        path = format!("/{}", &path[slashes..]);
    }
    let location = encode_url(&match original.query() {
        Some(query) => format!("{path}?{query}"),
        None => path,
    });
    let body = format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>Redirecting</title>\n</head>\n<body>\n<pre>Redirecting to {}</pre>\n</body>\n</html>\n",
        escape_html(&location)
    );
    let mut response = (StatusCode::MOVED_PERMANENTLY, body).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=UTF-8"));
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("default-src 'none'"));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    if let Ok(value) = HeaderValue::from_str(&location) {
        headers.insert(header::LOCATION, value);
    }
    response
}

/// `path.normalize` (posix) of a relative path: `.` and empty segments dropped, `..` removes the
/// segment before it or stays at the start; a trailing `/` is kept.
pub fn normalize_relative(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let trailing = path.ends_with('/');
    let mut out = parts.join("/");
    if out.is_empty() {
        return if trailing { "./".to_string() } else { ".".to_string() };
    }
    if trailing {
        out.push('/');
    }
    out
}

/// JS `staticCacheHeaders`: the Cache-Control a file of `public/` gets, given its path
/// relative to that directory. `None` keeps what is set already (send's default).
pub fn cache_rule(relative: &str, versioned: bool) -> Option<&'static str> {
    match relative {
        // long-lived only with the content hash (?v=…)
        "css/app.css" | "js/app.js" => versioned.then_some(IMMUTABLE),
        "firebase-messaging-sw.js" | "js/app.js.map" => Some("no-cache"),
        _ if relative.ends_with(".webmanifest") => Some("no-cache"),
        _ if relative.ends_with(".png") || relative.ends_with(".ico") => Some(ICONS),
        _ => None,
    }
}

/// `req.query.v !== undefined`: the query string has a `v` key, with or without a value.
pub fn has_version_query(query: Option<&str>) -> bool {
    query.is_some_and(|query| {
        query.split('&').any(|pair| {
            let key = pair.split('=').next().unwrap_or_default();
            urlencoding::decode(key).is_ok_and(|key| key == "v")
        })
    })
}

/// `etag(stat)`: `W/"<size in hex>-<mtime in ms, hex>"`.
fn stat_etag(size: u64, modified: Option<SystemTime>) -> String {
    let ms = modified.map_or(0, mtime_ms);
    let mtime = if ms < 0 { format!("-{:x}", -ms) } else { format!("{ms:x}") };
    format!("W/\"{size:x}-{mtime}\"")
}

/// `stats.mtime.getTime()`: Node rounds the nanosecond time to the nearest millisecond
/// (`Math.round(mtimeMs)`, half up), it does not cut it.
fn mtime_ms(at: SystemTime) -> i128 {
    let nanos: i128 = match at.duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_nanos() as i128,
        Err(before) => -(before.duration().as_nanos() as i128),
    };
    (nanos + 500_000).div_euclid(1_000_000)
}

/// `Date.prototype.toUTCString()` of a file time: the rounded milliseconds, then the second.
fn httpdate(at: SystemTime) -> String {
    let seconds = mtime_ms(at).div_euclid(1000);
    match i64::try_from(seconds).ok().and_then(|s| chrono::DateTime::<chrono::Utc>::from_timestamp(s, 0)) {
        Some(at) => at.format("%a, %d %b %Y %H:%M:%S GMT").to_string(),
        None => String::new(),
    }
}

/// send's `isConditionalGET`.
fn is_conditional(headers: &HeaderMap) -> bool {
    [header::IF_MATCH, header::IF_UNMODIFIED_SINCE, header::IF_NONE_MATCH, header::IF_MODIFIED_SINCE]
        .into_iter()
        .any(|name| first(headers, name).is_some_and(|v| !v.is_empty()))
}

/// A request header Node keeps only once (the first of repeated fields).
fn first(headers: &HeaderMap, name: HeaderName) -> Option<String> {
    headers.get(name).map(|v| v.as_bytes().iter().map(|&b| b as char).collect())
}

/// send's `isPreconditionFailure`: If-Match, else If-Unmodified-Since.
fn precondition_fails(headers: &HeaderMap, etag: &str, last_modified: Option<&str>) -> bool {
    if let Some(matches) = joined(headers, header::IF_MATCH).filter(|v| !v.is_empty()) {
        let weak = format!("W/{etag}");
        return matches != "*"
            && token_list(&matches).into_iter().all(|tag| tag != etag && tag != weak && format!("W/{tag}") != etag);
    }
    let since = first(headers, header::IF_UNMODIFIED_SINCE).filter(|v| !v.is_empty()).and_then(|v| parse_http_date(&v));
    match since {
        Some(since) => last_modified.and_then(parse_http_date).is_none_or(|last| last > since),
        None => false,
    }
}

/// send's `isRangeFresh`: no If-Range, or one that names the current ETag or a date not before
/// Last-Modified.
fn range_is_fresh(headers: &HeaderMap, etag: &str, last_modified: Option<&str>) -> bool {
    let Some(if_range) = joined(headers, header::IF_RANGE).filter(|v| !v.is_empty()) else {
        return true;
    };
    if if_range.contains('"') {
        return if_range.contains(etag);
    }
    match (last_modified.and_then(parse_http_date), parse_http_date(&if_range)) {
        (Some(last), Some(since)) => last <= since,
        _ => false,
    }
}

#[derive(Debug, PartialEq)]
enum Ranges {
    /// range-parser `-1`.
    Unsatisfiable,
    /// `-2` (stale If-Range): the whole file.
    Ignore,
    /// The combined ranges, inclusive, in the order of the request.
    List(Vec<(u64, u64)>),
}

/// JS `parseInt(text, 10)`: leading white space, a sign and the digits that follow; `None`
/// for NaN.
fn parse_int(text: &str) -> Option<f64> {
    let trimmed = text.trim_start_matches(crate::js_compat::is_js_whitespace);
    let (sign, rest) = match trimmed.as_bytes().first() {
        Some(b'-') => (-1.0, &trimmed[1..]),
        Some(b'+') => (1.0, &trimmed[1..]),
        _ => (1.0, trimmed),
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<f64>().ok().map(|value| sign * value)
}

/// range-parser 1.2 with `combine: true`.
fn parse_range(size: u64, header: &str) -> Ranges {
    let Some((_, specs)) = header.split_once('=') else {
        return Ranges::Ignore;
    };
    let size = size as f64;
    let mut ranges: Vec<(f64, f64, usize)> = Vec::new();
    for spec in specs.split(',') {
        let mut bounds = spec.split('-');
        let start = parse_int(bounds.next().unwrap_or_default());
        let end = parse_int(bounds.next().unwrap_or_default());
        let (start, mut end) = match (start, end) {
            (None, Some(end)) => (size - end, size - 1.0),
            (None, None) => continue,
            (Some(start), None) => (start, size - 1.0),
            (Some(start), Some(end)) => (start, end),
        };
        if end > size - 1.0 {
            end = size - 1.0;
        }
        if start > end || start < 0.0 {
            continue;
        }
        let index = ranges.len();
        ranges.push((start, end, index));
    }
    if ranges.is_empty() {
        return Ranges::Unsatisfiable;
    }
    // combineRanges: merge overlapping and adjacent ranges, keep the first index of each
    ranges.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut combined: Vec<(f64, f64, usize)> = Vec::new();
    for range in ranges {
        match combined.last_mut() {
            Some(current) if range.0 <= current.1 + 1.0 => {
                if range.1 > current.1 {
                    current.1 = range.1;
                    current.2 = current.2.min(range.2);
                }
            }
            _ => combined.push(range),
        }
    }
    combined.sort_by_key(|range| range.2);
    Ranges::List(combined.into_iter().map(|(start, end, _)| (start as u64, end as u64)).collect())
}

async fn open_at(path: &Path, offset: u64) -> std::io::Result<tokio::fs::File> {
    let mut file = tokio::fs::File::open(path).await?;
    if offset > 0 {
        file.seek(SeekFrom::Start(offset)).await?;
    }
    Ok(file)
}

/// `length` bytes of the file from where it stands, in chunks.
fn file_body(file: tokio::fs::File, length: u64) -> Body {
    let chunks = futures::stream::unfold((file, length), |(mut file, remaining)| async move {
        if remaining == 0 {
            return None;
        }
        let mut buffer = vec![0u8; remaining.min(CHUNK) as usize];
        match file.read(&mut buffer).await {
            Ok(0) => None,
            Ok(read) => {
                buffer.truncate(read);
                Some((Ok::<_, std::io::Error>(Bytes::from(buffer)), (file, remaining - read as u64)))
            }
            Err(error) => Some((Err(error), (file, 0))),
        }
    });
    Body::from_stream(chunks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_like_node_path() {
        assert_eq!(normalize_relative(".//js/app.js"), "js/app.js");
        assert_eq!(normalize_relative(".//js/./app.js"), "js/app.js");
        assert_eq!(normalize_relative(".//css/../js/app.js"), "js/app.js");
        assert_eq!(normalize_relative(".//"), "./");
        assert_eq!(normalize_relative(".//."), ".");
        assert_eq!(normalize_relative("./"), "./");
        assert_eq!(normalize_relative("."), ".");
        assert_eq!(normalize_relative(".//../secret"), "../secret");
        assert_eq!(normalize_relative(".//a/../../b/"), "../b/");
        assert_eq!(normalize_relative(".//../../x"), "../../x");
        assert_eq!(normalize_relative(".//a//b/"), "a/b/");
        assert_eq!(normalize_relative(".//.../x"), ".../x");
    }

    #[test]
    fn ranges_like_range_parser() {
        let list = |v: Vec<(u64, u64)>| Ranges::List(v);
        assert_eq!(parse_range(100, "bytes=0-9"), list(vec![(0, 9)]));
        assert_eq!(parse_range(100, "bytes=-10"), list(vec![(90, 99)]));
        assert_eq!(parse_range(100, "bytes=90-"), list(vec![(90, 99)]));
        assert_eq!(parse_range(100, "bytes=90-500"), list(vec![(90, 99)]));
        assert_eq!(parse_range(100, "bytes=0-4,5-9"), list(vec![(0, 9)]), "adjacent ranges combine");
        assert_eq!(parse_range(100, "bytes=50-59,0-4"), list(vec![(50, 59), (0, 4)]));
        assert_eq!(parse_range(100, "bytes=200-300"), Ranges::Unsatisfiable);
        assert_eq!(parse_range(100, "bytes=x"), Ranges::Unsatisfiable);
        assert_eq!(parse_range(0, "bytes=0-"), Ranges::Unsatisfiable);
        assert_eq!(parse_range(100, "bytes= 5x-7"), list(vec![(5, 7)]), "parseInt reads the leading digits");
        assert_eq!(parse_range(100, "bytes=-0"), Ranges::Unsatisfiable);
    }

    #[test]
    fn stat_etags_like_the_etag_package() {
        let at = UNIX_EPOCH + std::time::Duration::from_millis(1_793_746_800_123);
        assert_eq!(stat_etag(255, Some(at)), format!("W/\"ff-{:x}\"", 1_793_746_800_123u64));
        assert_eq!(httpdate(at), "Tue, 03 Nov 2026 23:00:00 GMT");
        // Node: Math.round(mtimeMs), so 1700000000.9996 s is ...001000 ms and the next second
        let late = UNIX_EPOCH + std::time::Duration::from_nanos(1_700_000_000_999_599_000);
        assert_eq!(stat_etag(1, Some(late)), format!("W/\"1-{:x}\"", 1_700_000_001_000u64));
        assert_eq!(httpdate(late), "Tue, 14 Nov 2023 22:13:21 GMT");
        let early = UNIX_EPOCH + std::time::Duration::from_nanos(1_700_000_000_000_400_000);
        assert_eq!(stat_etag(1, Some(early)), format!("W/\"1-{:x}\"", 1_700_000_000_000u64));
        let half = UNIX_EPOCH + std::time::Duration::from_nanos(1_700_000_000_000_500_000);
        assert_eq!(stat_etag(1, Some(half)), format!("W/\"1-{:x}\"", 1_700_000_000_001u64));
    }

    #[test]
    fn admin_route_like_express() {
        for path in ["/admin", "/admin/", "/ADMIN", "/Admin/", "/admin//"] {
            assert!(is_admin_route(path), "{path}");
        }
        for path in ["/admin///", "/admin.html", "/admin/x", "/%61dmin"] {
            assert!(!is_admin_route(path), "{path}");
        }
    }
}
