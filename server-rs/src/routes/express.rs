//! Express 5 behaviour that every route shares, in one place:
//! - the pages of the final handler (`finalhandler`): the 404 page and the error pages;
//! - `express.json({ limit: '50kb' })` (body-parser 2.4 with type-is, content-type, raw-body
//!   and iconv-lite), app-wide in front of the static files and the routes;
//! - the weak ETag `res.send`/`res.json` adds to every answer, and `req.fresh` (304);
//! - the decoding of route parameters (`decodeURIComponent`, 400 when it throws).

use axum::body::{Body, Bytes};
use axum::extract::{FromRequestParts, MatchedPath, OriginalUri, Request};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use futures::StreamExt;
use axum::body::HttpBody as _;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use std::convert::Infallible;
use std::future::{Ready, ready};
use std::task::{Context, Poll};
use tower::Service;
use tower_http::decompression::{DecompressionBody, RequestDecompression};

// ───────────────────────────────────────────────────────────────────────────
// pages of the final handler
// ───────────────────────────────────────────────────────────────────────────

/// `escape-html`.
pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// The error page of Express' final handler (production form: the message, not a stack).
pub fn error_page(status: StatusCode, message: &str) -> Response {
    let body = escape_html(message).replace('\n', "<br>").replace("  ", " &nbsp;");
    let html = format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>Error</title>\n</head>\n<body>\n<pre>{body}</pre>\n</body>\n</html>\n"
    );
    (
        status,
        [
            (header::CONTENT_SECURITY_POLICY, "default-src 'none'"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
        ],
        html,
    )
        .into_response()
}

/// The error page of an error with only a status (`createError(status)`): its status text.
pub fn status_page(status: StatusCode) -> Response {
    error_page(status, status.canonical_reason().unwrap_or_default())
}

/// `encodeurl`: percent-encodes what may not stand in a URL, keeping valid escapes; a `%` that
/// starts no escape becomes `%25`.
pub fn encode_url(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        let allowed = matches!(b, 0x21 | 0x23..=0x3B | 0x3D | 0x3F..=0x5F | 0x61..=0x7A | 0x7C | 0x7E);
        if b == b'%' {
            // `%(?:[^0-9A-Fa-f]|[0-9A-Fa-f][^0-9A-Fa-f]|$)`: a `%` and one hex digit at the very
            // end is left as it is
            let broken = match (bytes.get(i + 1), bytes.get(i + 2)) {
                (None, _) => true,
                (Some(first), _) if !first.is_ascii_hexdigit() => true,
                (Some(_), Some(second)) => !second.is_ascii_hexdigit(),
                (Some(_), None) => false,
            };
            out.push_str(if broken { "%25" } else { "%" });
        } else if allowed {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
        i += 1;
    }
    out
}

/// The final handler's 404: `Cannot GET /path` (the encoded path of the original URL).
pub async fn not_found(method: Method, OriginalUri(uri): OriginalUri) -> Response {
    error_page(StatusCode::NOT_FOUND, &format!("Cannot {} {}", method, encode_url(uri.path())))
}

// ───────────────────────────────────────────────────────────────────────────
// express.json
// ───────────────────────────────────────────────────────────────────────────

/// `limit: '50kb'` of the app-wide parser.
pub const JSON_LIMIT: usize = 50 * 1024;

/// The options of one `express.json(...)`: the media types it parses and its size limit.
#[derive(Debug, Clone, Copy)]
pub struct JsonParser {
    pub types: &'static [&'static str],
    pub limit: usize,
}

/// `express.json({ limit: '50kb' })` of routes/index.js.
pub const APP_JSON: JsonParser = JsonParser { types: &["application/json"], limit: JSON_LIMIT };

/// What the app-wide parser left: `req.body` (`None` = undefined) and whether it read the
/// request body (then a second parser skips it, as body-parser does for a finished request).
/// Stored as a request extension by [`express_json`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedBody {
    pub value: Option<Value>,
    pub consumed: bool,
}

/// `req.body` of the request, as the app-wide parser left it.
pub fn request_body(extensions: &axum::http::Extensions) -> Option<&Value> {
    extensions.get::<ParsedBody>().and_then(|parsed| parsed.value.as_ref())
}

/// `req.body` as an extractor: what the app-wide `express.json` parsed, `None` for undefined
/// (no body, another media type). The routers that read it carry [`express_json`] themselves
/// too, so they parse before any check also on their own (in the app it ran already).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReqBody(pub Option<Value>);

impl<S: Send + Sync> FromRequestParts<S> for ReqBody {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(request_body(&parts.extensions).cloned()))
    }
}

/// The app-wide `express.json`: runs once (a second layer sees the extension and passes), reads
/// and parses the body, and answers the error page itself (400, 413, 415) before any route.
pub async fn express_json(request: Request, next: Next) -> Response {
    if request.extensions().get::<ParsedBody>().is_some() {
        return next.run(request).await;
    }
    let (mut parts, body) = request.into_parts();
    match APP_JSON.read(&parts.headers, body).await {
        Ok((parsed, body)) => {
            parts.extensions.insert(parsed);
            next.run(Request::from_parts(parts, body)).await
        }
        Err(page) => page,
    }
}

impl JsonParser {
    /// body-parser's `read` + the strict JSON parser. `Ok` with the request body to hand on
    /// (empty when it was read); `Err` with the error page.
    pub async fn read(&self, headers: &HeaderMap, body: Body) -> Result<(ParsedBody, Body), Response> {
        // type-is `hasBody`: a Transfer-Encoding or a Content-Length (a request built in a test
        // has neither, its body tells)
        let has_body = headers.contains_key(header::TRANSFER_ENCODING)
            || headers.contains_key(header::CONTENT_LENGTH)
            || body.size_hint().exact() != Some(0);
        if !has_body {
            return Ok((ParsedBody::default(), body));
        }
        let content_type = headers.get(header::CONTENT_TYPE).map(|value| latin1(value.as_bytes()));
        let Some(content_type) = content_type.filter(|ct| media_type(ct).is_some_and(|t| self.types.contains(&t.as_str()))) else {
            return Ok((ParsedBody::default(), body));
        };
        // `getCharset(req) || 'utf-8'`; only utf-* charsets (isValidCharset)
        let charset = parameter(&content_type, "charset").map(|c| c.to_lowercase()).filter(|c| !c.is_empty());
        let charset = charset.unwrap_or_else(|| "utf-8".to_string());
        if !charset.starts_with("utf-") {
            return Err(status_page(StatusCode::UNSUPPORTED_MEDIA_TYPE));
        }
        let encoding = joined(headers, header::CONTENT_ENCODING).filter(|e| !e.is_empty()).map(|e| e.to_lowercase());
        let encoding = encoding.unwrap_or_else(|| "identity".to_string());
        let (stream, declared) = match encoding.as_str() {
            "identity" => {
                let declared = joined(headers, header::CONTENT_LENGTH).and_then(|len| len.trim().parse::<u64>().ok());
                (body, declared)
            }
            "gzip" => (inflate(body, "gzip").await, None),
            "deflate" => (inflate(body, "deflate").await, None),
            // br and zstd: body-parser inflates them, this port has no decoder (PORTING.md)
            _ => return Err(status_page(StatusCode::UNSUPPORTED_MEDIA_TYPE)),
        };
        // raw-body: a declared length over the limit is refused unread, then the charset must exist
        if declared.is_some_and(|len| len > self.limit as u64) {
            return Err(status_page(StatusCode::PAYLOAD_TOO_LARGE));
        }
        let Some(decoder) = Charset::named(&charset) else {
            return Err(status_page(StatusCode::UNSUPPORTED_MEDIA_TYPE));
        };
        let bytes = match read_limited(stream, self.limit).await {
            Ok(bytes) => bytes,
            Err(ReadFailure::TooLarge) => return Err(status_page(StatusCode::PAYLOAD_TOO_LARGE)),
            Err(ReadFailure::Broken) => return Err(status_page(StatusCode::BAD_REQUEST)),
        };
        let text = decoder.decode(&bytes);
        match parse_strict(&text) {
            Some(value) => Ok((ParsedBody { value: Some(value), consumed: true }, Body::empty())),
            None => Err(status_page(StatusCode::BAD_REQUEST)),
        }
    }
}

/// A header value as Node sees it: every byte one character (latin1).
fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| b as char).collect()
}

/// A request header as Node reads it: repeated fields joined with ", ".
pub fn joined(headers: &HeaderMap, name: header::HeaderName) -> Option<String> {
    let values: Vec<String> = headers.get_all(name).iter().map(|v| latin1(v.as_bytes())).collect();
    (!values.is_empty()).then(|| values.join(", "))
}

fn is_ows(c: char) -> bool {
    c == ' ' || c == '\t'
}

/// type-is `normalizeType`: the media type of a Content-Type header (content-type 2.1 `parse`,
/// lower-cased), if media-typer accepts it.
pub fn media_type(content_type: &str) -> Option<String> {
    let start = content_type.trim_start_matches(is_ows);
    let end = start.find(';').unwrap_or(start.len());
    let media = start[..end].trim_end_matches(is_ows).to_lowercase();
    let (kind, subtype) = media.split_once('/')?;
    let first_ok = |s: &str| s.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let type_char = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "!#$&^_-".contains(c);
    let subtype_char = |c: char| type_char(c) || c == '.' || c == '+';
    let ok = first_ok(kind)
        && first_ok(subtype)
        && kind.len() <= 127
        && subtype.len() <= 127
        && kind.chars().all(type_char)
        && subtype.chars().all(subtype_char);
    ok.then_some(media)
}

/// A parameter of a Content-Type header as content-type 2.1 `parse` reads it (first one wins,
/// quoted values unescaped); the name is compared lower-cased.
pub fn parameter(content_type: &str, name: &str) -> Option<String> {
    let chars: Vec<char> = content_type.chars().collect();
    let len = chars.len();
    let skip_ows = |mut i: usize| {
        while i < len && is_ows(chars[i]) {
            i += 1;
        }
        i
    };
    let trailing_ows = |start: usize, mut end: usize| {
        while end > start && is_ows(chars[end - 1]) {
            end -= 1;
        }
        end
    };
    let skip_value = |mut i: usize| {
        while i < len && chars[i] != ';' {
            i += 1;
        }
        i
    };
    let text = |from: usize, to: usize| chars[from..to].iter().collect::<String>();
    let mut index = skip_value(skip_ows(0));
    let mut found: Option<String> = None;
    'parameter: while index < len {
        index = skip_ows(index + 1);
        let key_start = index;
        while index < len {
            let c = chars[index];
            if c == ';' {
                continue 'parameter;
            }
            if c == '=' {
                let key = text(key_start, trailing_ows(key_start, index)).to_lowercase();
                index = skip_ows(index + 1);
                if index < len && chars[index] == '"' {
                    index += 1;
                    let mut value = String::new();
                    while index < len {
                        let c = chars[index];
                        index += 1;
                        if c == '"' {
                            index = skip_value(index);
                            if key == name && found.is_none() {
                                found = Some(value);
                            }
                            break;
                        }
                        if c == '\\' && index < len {
                            value.push(chars[index]);
                            index += 1;
                            continue;
                        }
                        value.push(c);
                    }
                    continue 'parameter;
                }
                let value_start = index;
                index = skip_value(index);
                if key == name && found.is_none() {
                    found = Some(text(value_start, trailing_ows(value_start, index)));
                }
                continue 'parameter;
            }
            index += 1;
        }
    }
    found
}

/// The charsets iconv-lite decodes whose name starts with `utf-` (utf-7 is not ported).
#[derive(Debug, Clone, Copy, PartialEq)]
enum Charset {
    Utf8,
    Utf16Le,
    Utf16Be,
    Utf16,
    Utf32Le,
    Utf32Be,
    Utf32,
}

impl Charset {
    /// iconv-lite's `_canonicalizeEncoding`: lower case, without a `:1234` suffix and without
    /// anything but letters and digits.
    fn named(name: &str) -> Option<Self> {
        let lower = name.to_lowercase();
        let trimmed = match lower.rsplit_once(':') {
            Some((head, tail)) if tail.len() == 4 && tail.bytes().all(|b| b.is_ascii_digit()) => head,
            _ => lower.as_str(),
        };
        let canonical: String = trimmed.chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit()).collect();
        Some(match canonical.as_str() {
            "utf8" => Self::Utf8,
            "utf16le" => Self::Utf16Le,
            "utf16be" => Self::Utf16Be,
            "utf16" => Self::Utf16,
            "utf32le" => Self::Utf32Le,
            "utf32be" => Self::Utf32Be,
            "utf32" => Self::Utf32,
            _ => return None,
        })
    }

    /// The text, without a leading byte order mark (iconv-lite strips it); malformed input and
    /// lone surrogates become U+FFFD.
    fn decode(self, bytes: &[u8]) -> String {
        let text = match self {
            Self::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
            Self::Utf16Le => utf16(bytes, true),
            Self::Utf16Be => utf16(bytes, false),
            Self::Utf16 => utf16(bytes, utf16_is_le(bytes)),
            Self::Utf32Le => utf32(bytes, true),
            Self::Utf32Be => utf32(bytes, false),
            Self::Utf32 => utf32(bytes, utf32_is_le(bytes)),
        };
        match text.strip_prefix('\u{FEFF}') {
            Some(rest) => rest.to_string(),
            None => text,
        }
    }
}

fn utf16(bytes: &[u8], le: bool) -> String {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| if le { u16::from_le_bytes(pair) } else { u16::from_be_bytes(pair) })
        .collect();
    String::from_utf16_lossy(&units)
}

/// iconv-lite's `utf-16` detection: the BOM, else which byte of the first 100 pairs is zero.
fn utf16_is_le(bytes: &[u8]) -> bool {
    match bytes {
        [0xFF, 0xFE, ..] => return true,
        [0xFE, 0xFF, ..] => return false,
        _ => {}
    }
    let (mut le, mut be) = (0, 0);
    for pair in bytes.as_chunks::<2>().0.iter().take(100) {
        if pair[0] == 0 && pair[1] != 0 {
            be += 1;
        }
        if pair[0] != 0 && pair[1] == 0 {
            le += 1;
        }
    }
    be <= le
}

fn utf32(bytes: &[u8], le: bool) -> String {
    let mut out = String::with_capacity(bytes.len() / 4);
    for &word in bytes.as_chunks::<4>().0 {
        // JS `|` and `<<` work on signed 32-bit integers: the top bit makes it negative
        let code = if le { i32::from_le_bytes(word) } else { i32::from_be_bytes(word) };
        let c = u32::try_from(code).ok().and_then(char::from_u32).unwrap_or('\u{FFFD}');
        out.push(c);
    }
    out
}

/// iconv-lite's `utf-32` detection: the BOM, else which reading of the first 100 words gives
/// more BMP characters and fewer invalid ones.
fn utf32_is_le(bytes: &[u8]) -> bool {
    match bytes {
        [0xFF, 0xFE, 0, 0, ..] => return true,
        [0, 0, 0xFE, 0xFF, ..] => return false,
        _ => {}
    }
    let (mut invalid_le, mut invalid_be, mut bmp_le, mut bmp_be) = (0i32, 0i32, 0i32, 0i32);
    for b in bytes.as_chunks::<4>().0.iter().take(100) {
        if b[0] != 0 || b[1] > 0x10 {
            invalid_be += 1;
        }
        if b[3] != 0 || b[2] > 0x10 {
            invalid_le += 1;
        }
        if b[0] == 0 && b[1] == 0 && (b[2] != 0 || b[3] != 0) {
            bmp_be += 1;
        }
        if (b[0] != 0 || b[1] != 0) && b[2] == 0 && b[3] == 0 {
            bmp_le += 1;
        }
    }
    bmp_be - invalid_be <= bmp_le - invalid_le
}

/// body-parser's strict JSON parser: an empty body is `{}`, the first character that is not
/// JSON white space must open an object or an array, then `JSON.parse`.
pub fn parse_strict(text: &str) -> Option<Value> {
    if text.is_empty() {
        return Some(json!({}));
    }
    let first = text.chars().find(|c| !matches!(c, ' ' | '\t' | '\n' | '\r'));
    if !matches!(first, Some('{' | '[')) {
        return None;
    }
    serde_json::from_str(text).ok()
}

enum ReadFailure {
    /// More than the limit (413).
    TooLarge,
    /// The stream (or the decompression) failed (400).
    Broken,
}

/// raw-body with `limit`: the whole body, refused as soon as it grows past the limit (so an
/// inflated body is never held beyond it).
async fn read_limited(body: Body, limit: usize) -> Result<Vec<u8>, ReadFailure> {
    let mut stream = body.into_data_stream();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| ReadFailure::Broken)?;
        if out.len() + chunk.len() > limit {
            return Err(ReadFailure::TooLarge);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Hands the decompressed body out of `RequestDecompression`.
struct TakeBody(Option<tokio::sync::oneshot::Sender<Body>>);

impl Service<axum::http::Request<DecompressionBody<Body>>> for TakeBody {
    type Response = axum::http::Response<Body>;
    type Error = Infallible;
    type Future = Ready<Result<Self::Response, Infallible>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: axum::http::Request<DecompressionBody<Body>>) -> Self::Future {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(Body::new(request.into_body()));
        }
        ready(Ok(axum::http::Response::new(Body::empty())))
    }
}

/// zlib's `createGunzip` / `createInflate` over the body (`encoding` is `gzip` or `deflate`).
async fn inflate(body: Body, encoding: &'static str) -> Body {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let mut service = RequestDecompression::new(TakeBody(Some(sender)));
    let mut request = axum::http::Request::new(body);
    request.headers_mut().insert(header::CONTENT_ENCODING, HeaderValue::from_static(encoding));
    let _ = service.call(request).await;
    receiver.await.unwrap_or_else(|_| Body::empty())
}

// ───────────────────────────────────────────────────────────────────────────
// res.send: ETag and req.fresh
// ───────────────────────────────────────────────────────────────────────────

/// Express' weak ETag of a body (the `etag` package):
/// `W/"<byte length in hex>-<first 27 characters of the base64 SHA-1>"`.
pub fn etag_of(body: &[u8]) -> String {
    let hash = base64::engine::general_purpose::STANDARD.encode(Sha1::digest(body));
    format!("W/\"{:x}-{}\"", body.len(), &hash[..27])
}

/// `parseTokenList` of `fresh`: split on commas, dropping spaces (only U+0020) around tokens.
pub fn token_list(value: &str) -> Vec<&str> {
    let mut list = Vec::new();
    let (mut start, mut end) = (0, 0);
    for (i, byte) in value.bytes().enumerate() {
        match byte {
            b' ' => {
                if start == end {
                    start = i + 1;
                    end = i + 1;
                }
            }
            b',' => {
                list.push(&value[start..end]);
                start = i + 1;
                end = i + 1;
            }
            _ => end = i + 1,
        }
    }
    list.push(&value[start..end]);
    list
}

/// `Date.parse` of an HTTP date header; `None` for NaN.
pub fn parse_http_date(value: &str) -> Option<i64> {
    crate::js_date::parse(value)
}

/// The `fresh` package: is the cached copy the client names (`If-None-Match`,
/// `If-Modified-Since`) still the answer (`etag`, `last_modified`)?
pub fn fresh(request_headers: &HeaderMap, etag: Option<&str>, last_modified: Option<&str>) -> bool {
    // Node keeps the first If-Modified-Since and joins repeated If-None-Match fields
    let modified_since = request_headers.get(header::IF_MODIFIED_SINCE).map(|v| latin1(v.as_bytes())).filter(|v| !v.is_empty());
    let none_match = joined(request_headers, header::IF_NONE_MATCH).filter(|v| !v.is_empty());
    if modified_since.is_none() && none_match.is_none() {
        return false;
    }
    let no_cache = joined(request_headers, header::CACHE_CONTROL).is_some_and(|cc| has_no_cache(&cc));
    if no_cache {
        return false;
    }
    if let Some(none_match) = none_match {
        if none_match == "*" {
            return true;
        }
        let Some(etag) = etag else {
            return false;
        };
        let weak = format!("W/{etag}");
        return token_list(&none_match).into_iter().any(|tag| tag == etag || tag == weak || format!("W/{tag}") == etag);
    }
    if let Some(modified_since) = modified_since {
        let stale = match (last_modified.and_then(parse_http_date), parse_http_date(&modified_since)) {
            (Some(last), Some(since)) => last > since,
            _ => true,
        };
        if stale {
            return false;
        }
    }
    true
}

/// `/(?:^|,)\s*?no-cache\s*?(?:,|$)/` of `fresh`.
fn has_no_cache(cache_control: &str) -> bool {
    cache_control.split(',').any(|directive| directive.trim_matches(|c: char| c.is_whitespace()) == "no-cache")
}

/// `req.fresh`: GET or HEAD, a 2xx or 304 status, and `fresh`.
pub fn request_is_fresh(method: &Method, status: StatusCode, request_headers: &HeaderMap, response_headers: &HeaderMap) -> bool {
    if *method != Method::GET && *method != Method::HEAD {
        return false;
    }
    if !(status.is_success() || status == StatusCode::NOT_MODIFIED) {
        return false;
    }
    let text = |name: header::HeaderName| response_headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
    fresh(request_headers, text(header::ETAG).as_deref(), text(header::LAST_MODIFIED).as_deref())
}

/// A body of unknown size that is empty: axum then adds no `Content-Length: 0`, as Express
/// sends none with a 304.
pub fn no_body() -> Body {
    Body::from_stream(futures::stream::empty::<Result<Bytes, Infallible>>())
}

/// The 304 Express makes of an answer: no Content-Type, Content-Length or Transfer-Encoding.
pub fn not_modified(mut response: Response) -> Response {
    *response.status_mut() = StatusCode::NOT_MODIFIED;
    let headers = response.headers_mut();
    headers.remove(header::CONTENT_TYPE);
    headers.remove(header::CONTENT_LENGTH);
    headers.remove(header::TRANSFER_ENCODING);
    let (parts, _) = response.into_parts();
    Response::from_parts(parts, no_body())
}

/// `res.json` of every handler: the weak ETag of the body (any status), and a 304 when the
/// request is fresh. Answers that already carry an ETag (the iCal route sets its own) and
/// answers that are not JSON (pages of the final handler, `res.end()`) are left alone.
pub async fn express_send(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let request_headers = request.headers().clone();
    let response = next.run(request).await;
    let is_json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("application/json"));
    if !is_json || response.headers().contains_key(header::ETAG) {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        return status_page(StatusCode::INTERNAL_SERVER_ERROR);
    };
    if let Ok(etag) = HeaderValue::from_str(&etag_of(&bytes)) {
        parts.headers.insert(header::ETAG, etag);
    }
    let response = Response::from_parts(parts, Body::from(bytes));
    if request_is_fresh(&method, response.status(), &request_headers, response.headers()) {
        return not_modified(response);
    }
    response
}

/// Node never sends `Allow` (cors answers every OPTIONS, Express' 404 has none); axum adds it
/// to the answers of a method fallback.
pub async fn without_allow(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().remove(header::ALLOW);
    response
}

// ───────────────────────────────────────────────────────────────────────────
// route parameters
// ───────────────────────────────────────────────────────────────────────────

/// `decodeURIComponent`: `None` where it throws (a `%` without two hex digits, or escapes that
/// are not UTF-8).
pub fn decode_uri_component(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = text.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok().filter(|_| hex.bytes().all(|b| b.is_ascii_hexdigit()))?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Express decodes every parameter of the matched route with `decodeURIComponent`; one that does
/// not decode is a 400 (URIError) before the route's own middleware. `route_layer` this on the
/// routers with parameters.
pub async fn decode_params(request: Request, next: Next) -> Response {
    let template = request.extensions().get::<MatchedPath>().map(|m| m.as_str().to_string());
    let path = request
        .extensions()
        .get::<OriginalUri>()
        .map_or_else(|| request.uri().path().to_string(), |uri| uri.0.path().to_string());
    if let Some(template) = template
        && !params_decode(&template, &path)
    {
        return status_page(StatusCode::BAD_REQUEST);
    }
    next.run(request).await
}

/// Whether every `{param}` segment of `template` decodes in `path`.
pub fn params_decode(template: &str, path: &str) -> bool {
    template
        .split('/')
        .zip(path.split('/'))
        .filter(|(segment, _)| segment.starts_with('{'))
        .all(|(_, raw)| decode_uri_component(raw).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_url_like_encodeurl() {
        assert_eq!(encode_url("/api/nope"), "/api/nope");
        assert_eq!(encode_url("/%ZZ"), "/%25ZZ");
        assert_eq!(encode_url("/%C0%AE"), "/%C0%AE");
        assert_eq!(encode_url("/a b<\"x\">`{}"), "/a%20b%3C%22x%22%3E%60%7B%7D");
        assert_eq!(encode_url("/%4"), "/%4", "encodeurl leaves a % and one digit at the end");
        assert_eq!(encode_url("/%4Z"), "/%254Z");
        assert_eq!(encode_url("/50%"), "/50%25");
    }

    #[test]
    fn decode_uri_component_throws_where_js_throws() {
        assert_eq!(decode_uri_component("4A").as_deref(), Some("4A"));
        assert_eq!(decode_uri_component("a%2Fb%20c").as_deref(), Some("a/b c"));
        assert_eq!(decode_uri_component("%C5%BE").as_deref(), Some("ž"));
        for bad in ["%ZZ", "%", "%4", "%C0%AE", "%ED%A0%80", "%FF", "%E2%82"] {
            assert_eq!(decode_uri_component(bad), None, "{bad}");
        }
        assert!(params_decode("/api/groups/{classId}", "/api/groups/4A"));
        assert!(!params_decode("/api/groups/{classId}", "/api/groups/%ZZ"));
        assert!(params_decode("/api/groups/{classId}", "/api/%ZZ/4A"), "only parameters are decoded");
    }

    #[test]
    fn media_types_like_type_is() {
        assert_eq!(media_type("application/json").as_deref(), Some("application/json"));
        assert_eq!(media_type(" APPLICATION/JSON ; charset=utf-8").as_deref(), Some("application/json"));
        assert_eq!(media_type("application/json, text/plain"), None);
        assert_eq!(media_type("application/vnd.api+json").as_deref(), Some("application/vnd.api+json"));
        assert_eq!(media_type("json"), None);
        assert_eq!(media_type(""), None);
    }

    #[test]
    fn parameters_like_content_type() {
        assert_eq!(parameter("application/json; charset=UTF-8", "charset").as_deref(), Some("UTF-8"));
        assert_eq!(parameter("application/json;charset=\"utf-16\"", "charset").as_deref(), Some("utf-16"));
        assert_eq!(parameter("application/json; Charset = latin1 ; charset=utf-8", "charset").as_deref(), Some("latin1"));
        assert_eq!(parameter("application/json; charset=", "charset").as_deref(), Some(""));
        assert_eq!(parameter("application/json; foo", "charset"), None);
        assert_eq!(parameter("application/json; charset=\"a\\\"b\"", "charset").as_deref(), Some("a\"b"));
        assert_eq!(parameter("application/json; charset=\"utf-16", "charset"), None, "unterminated quote");
        assert_eq!(parameter("application/json; foo; charset=utf-16", "charset").as_deref(), Some("utf-16"));
        assert_eq!(parameter("application/json;charset=utf-16 x", "charset").as_deref(), Some("utf-16 x"));
        assert_eq!(parameter("application/json; charset=\"x\" y; charset=utf-16", "charset").as_deref(), Some("x"));
    }

    #[test]
    fn charsets_like_iconv_lite() {
        assert_eq!(Charset::named("utf-8"), Some(Charset::Utf8));
        assert_eq!(Charset::named("UTF-16LE"), Some(Charset::Utf16Le));
        assert_eq!(Charset::named("utf-1-6-b-e"), Some(Charset::Utf16Be));
        assert_eq!(Charset::named("utf-32:2000"), Some(Charset::Utf32));
        assert_eq!(Charset::named("utf-9"), None);
        assert_eq!(Charset::named("utf-7"), None);
        // "{}" in UTF-16LE read as such; as UTF-8 bytes read as UTF-16LE it is U+7D7B
        assert_eq!(Charset::Utf16Le.decode(b"{\0}\0"), "{}");
        assert_eq!(Charset::Utf16Le.decode(b"{}"), "\u{7D7B}");
        assert_eq!(Charset::Utf16.decode(b"\xFE\xFF\0{\0}"), "{}");
        assert_eq!(Charset::Utf16.decode(b"\0{\0}"), "{}", "zero bytes first: big endian");
        assert_eq!(Charset::Utf32.decode(b"{\0\0\0}\0\0\0"), "{}");
        assert_eq!(Charset::Utf8.decode(b"\xEF\xBB\xBF{}"), "{}");
        assert_eq!(Charset::Utf8.decode(b"{\xFF}"), "{\u{FFFD}}");
    }

    #[test]
    fn strict_json_like_body_parser() {
        assert_eq!(parse_strict(""), Some(json!({})));
        assert_eq!(parse_strict(" \n{}"), Some(json!({})));
        assert_eq!(parse_strict("[]"), Some(json!([])));
        for bad in ["   ", "5", "null", "\"x\"", "{", "{} x", "{'a':1}"] {
            assert_eq!(parse_strict(bad), None, "{bad:?}");
        }
    }

    /// `JsonParser::read` of the app parser: the outcome (body or page status).
    async fn read(headers: &[(&str, &str)], body: Vec<u8>) -> Result<Option<Value>, StatusCode> {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.append(header::HeaderName::from_bytes(name.as_bytes()).unwrap(), HeaderValue::from_str(value).unwrap());
        }
        match APP_JSON.read(&map, Body::from(body)).await {
            Ok((parsed, _)) => Ok(parsed.value),
            Err(page) => Err(page.status()),
        }
    }

    #[tokio::test]
    async fn codings_like_body_parser() {
        const JSON: (&str, &str) = ("content-type", "application/json");
        // zlib.gzipSync('{"a":1}') and zlib.deflateSync('{"a":1}')
        let gzip = vec![31, 139, 8, 0, 0, 0, 0, 0, 0, 19, 171, 86, 74, 84, 178, 50, 172, 5, 0, 175, 172, 27, 86, 7, 0, 0, 0];
        let deflate = vec![120, 156, 171, 86, 74, 84, 178, 50, 172, 5, 0, 8, 42, 2, 9];
        assert_eq!(read(&[JSON, ("content-encoding", "gzip")], gzip.clone()).await, Ok(Some(json!({"a": 1}))));
        assert_eq!(read(&[JSON, ("content-encoding", "GZip")], gzip).await, Ok(Some(json!({"a": 1}))));
        assert_eq!(read(&[JSON, ("content-encoding", "deflate")], deflate).await, Ok(Some(json!({"a": 1}))));
        assert_eq!(read(&[JSON, ("content-encoding", "gzip")], b"{}".to_vec()).await, Err(StatusCode::BAD_REQUEST));
        assert_eq!(read(&[JSON, ("content-encoding", "identity")], b"{}".to_vec()).await, Ok(Some(json!({}))));
        for coding in ["foo", "br", "zstd", "identity, gzip"] {
            assert_eq!(read(&[JSON, ("content-encoding", coding)], b"{}".to_vec()).await, Err(StatusCode::UNSUPPORTED_MEDIA_TYPE), "{coding}");
        }
        // zlib.gzipSync(Buffer.alloc(60 * 1024, 32)): 95 bytes that inflate past the limit
        let mut bomb = vec![31, 139, 8, 0, 0, 0, 0, 0, 0, 19, 237, 193, 129, 0, 0, 0, 0, 195, 32, 149, 249, 83, 30, 225, 2, 85, 1];
        bomb.extend(std::iter::repeat_n(0u8, 58));
        bomb.extend([192, 55, 33, 58, 157, 82, 0, 240, 0, 0]);
        assert_eq!(bomb.len(), 95);
        assert_eq!(read(&[JSON, ("content-encoding", "gzip")], bomb).await, Err(StatusCode::PAYLOAD_TOO_LARGE));
    }

    #[tokio::test]
    async fn charsets_and_limits_like_body_parser() {
        let ct = |value: &'static str| ("content-type", value);
        let utf16: Vec<u8> = "{\"a\":\"ž\"}".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(read(&[ct("application/json; charset=utf-16le")], utf16.clone()).await, Ok(Some(json!({"a": "ž"}))));
        assert_eq!(read(&[ct("application/json; charset=UTF-16")], utf16).await, Ok(Some(json!({"a": "ž"}))));
        for charset in ["latin1", "utf8", "iso-8859-1"] {
            let header = format!("application/json; charset={charset}");
            let mut map = HeaderMap::new();
            map.insert(header::CONTENT_TYPE, HeaderValue::from_str(&header).unwrap());
            let status = APP_JSON.read(&map, Body::from("{}")).await.err().map(|page| page.status());
            assert_eq!(status, Some(StatusCode::UNSUPPORTED_MEDIA_TYPE), "{charset}");
        }
        // utf-9 starts with utf- but iconv does not know it: 415, unless the declared length is
        // over the limit already (413 comes first)
        assert_eq!(read(&[ct("application/json; charset=utf-9")], b"{}".to_vec()).await, Err(StatusCode::UNSUPPORTED_MEDIA_TYPE));
        assert_eq!(
            read(&[ct("application/json; charset=utf-9"), ("content-length", "60000")], b"{}".to_vec()).await,
            Err(StatusCode::PAYLOAD_TOO_LARGE)
        );
        let exact = format!("{{\"p\":\"{}\"}}", "x".repeat(JSON_LIMIT - 8));
        assert_eq!(exact.len(), JSON_LIMIT);
        assert!(read(&[ct("application/json")], exact.clone().into_bytes()).await.is_ok());
        assert_eq!(read(&[ct("application/json")], format!("{exact} ").into_bytes()).await, Err(StatusCode::PAYLOAD_TOO_LARGE));
        // other media types are not read, and a request without a body is no body at all
        assert_eq!(read(&[ct("text/plain")], b"{".to_vec()).await, Ok(None));
        assert_eq!(read(&[ct("application/json")], Vec::new()).await, Ok(None));
        assert_eq!(read(&[ct("application/json"), ("content-length", "0")], Vec::new()).await, Ok(Some(json!({}))));
    }

    #[test]
    fn etag_and_fresh_like_express() {
        assert_eq!(etag_of(b""), "W/\"0-2jmj7l5rSw0yVb/vlWAYkK/YBwk\"");
        let etag = etag_of(b"{\"a\":1}");
        let headers = |pairs: &[(&str, &str)]| {
            let mut map = HeaderMap::new();
            for (k, v) in pairs {
                map.append(header::HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
            }
            map
        };
        assert!(fresh(&headers(&[("if-none-match", &etag)]), Some(&etag), None));
        assert!(fresh(&headers(&[("if-none-match", &format!("\"x\", {etag}"))]), Some(&etag), None));
        assert!(fresh(&headers(&[("if-none-match", "*")]), None, None));
        assert!(!fresh(&headers(&[("if-none-match", &etag), ("cache-control", "max-age=0, no-cache")]), Some(&etag), None));
        assert!(!fresh(&headers(&[("if-none-match", "\"other\"")]), Some(&etag), None));
        let lm = "Wed, 04 Nov 2026 08:00:00 GMT";
        assert!(fresh(&headers(&[("if-modified-since", lm)]), None, Some(lm)));
        assert!(!fresh(&headers(&[("if-modified-since", "Wed, 04 Nov 2026 07:59:59 GMT")]), None, Some(lm)));
        assert!(!fresh(&headers(&[("if-modified-since", lm)]), None, None), "no Last-Modified: stale");
        assert!(!fresh(&headers(&[]), Some(&etag), Some(lm)));
    }
}
