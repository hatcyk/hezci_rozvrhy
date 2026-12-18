//! The data the frontend used to read straight from Firestore (definitions, timetables,
//! aggregates, the time of the last prefetch), served from the store. Mounted at `/api/data`
//! by the caller. The contract is in STORAGE.md ("Read API"); routes/data.js is the Node side.
//!
//! Every route needs the ID token of any signed-in user (no user id, no user document); a
//! request body is never looked at. The order of the checks: a path with an empty segment is no
//! route (the 404 page), a parameter that does not decode is the 400 page, then the token (401),
//! then the path parameters (400), then the read.
use crate::auth_middleware::{authenticate, error_response};
use crate::error::AppResult;
use crate::routes::express::{decode_params, not_found};
use crate::routes::validation::{MAX_ID_LENGTH, SCHEDULE_TYPES, TIMETABLE_TYPES};
use crate::state::AppState;
use axum::extract::{MatchedPath, OriginalUri, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use axum::routing::get;
use axum::{Router, middleware};
use chrono::SecondsFormat;
use serde_json::{Value, json};

/// The aggregate documents the prefetch writes (`prefetch::aggregate_docs`).
const AGGREGATE_IDS: [&str; 4] = ["changes_Actual", "changes_Next", "freeRooms_Actual", "freeRooms_Next"];

/// `Cache-Control` of every 200 answer.
const CACHE_CONTROL: &str = "private, no-cache";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/definitions", get(get_definitions))
        // Express (non-strict routing) also matches a trailing slash
        .route("/definitions/", get(get_definitions))
        .route("/timetables/{type}/{id}/{schedule}", get(get_timetable))
        .route("/timetables/{type}/{id}/{schedule}/", get(get_timetable))
        .route("/aggregates/{id}", get(get_aggregate))
        .route("/aggregates/{id}/", get(get_aggregate))
        .route("/last-update", get(get_last_update))
        .route("/last-update/", get(get_last_update))
        // Express has no route for other methods: they end in its 404 page.
        .method_not_allowed_fallback(not_found)
        // a parameter that does not decode is Express' 400 page, before the token check
        .route_layer(middleware::from_fn(decode_params))
        // outermost, so first: an empty segment where a parameter stands is no route at all
        .route_layer(middleware::from_fn(empty_param_is_no_route))
}

/// Express matches no `:param` to an empty segment (`/timetables/Class//Actual`, `/aggregates//`), so
/// such a path is not a route of this API: it gets exactly what any unknown path gets, the 404 page of
/// the app's fallback (`express::not_found`, same method and path), before the parameters are decoded
/// and whatever the token says. axum does match an empty segment, hence this check.
async fn empty_param_is_no_route(request: Request, next: Next) -> Response {
    let template = request.extensions().get::<MatchedPath>().map(|m| m.as_str().to_string());
    let uri = request.extensions().get::<OriginalUri>().map_or_else(|| request.uri().clone(), |original| original.0.clone());
    if let Some(template) = template
        && has_empty_param(&template, uri.path())
    {
        return not_found(request.method().clone(), OriginalUri(uri)).await;
    }
    next.run(request).await
}

/// Whether a `{param}` segment of `template` is empty in `path`.
fn has_empty_param(template: &str, path: &str) -> bool {
    template.split('/').zip(path.split('/')).any(|(segment, raw)| segment.starts_with('{') && raw.is_empty())
}

async fn get_definitions(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = authenticate(&state, &headers).await {
        return response;
    }
    match state.store.get("definitions/current").await {
        Ok(Some(definitions)) => {
            let mut body = json!({
                "classes": array_field(&definitions, "classes"),
                "teachers": array_field(&definitions, "teachers"),
                "rooms": array_field(&definitions, "rooms"),
            });
            convert_timestamps(&mut body);
            answer(StatusCode::OK, body)
        }
        Ok(None) => answer(StatusCode::NOT_FOUND, json!({ "error": "Definitions not available" })),
        Err(e) => read_failed(e),
    }
}

async fn get_timetable(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((kind, id, schedule)): Path<(String, String, String)>,
) -> Response {
    if let Err(response) = authenticate(&state, &headers).await {
        return response;
    }
    if !TIMETABLE_TYPES.contains(&kind.as_str()) || !SCHEDULE_TYPES.contains(&schedule.as_str()) || !valid_id(&id) {
        return answer(StatusCode::BAD_REQUEST, json!({ "error": "Invalid timetable" }));
    }
    match state.store.get(&format!("timetables/{kind}_{id}_{schedule}")).await {
        Ok(Some(timetable)) => {
            let mut body = json!({ "data": array_field(&timetable, "data") });
            convert_timestamps(&mut body);
            answer(StatusCode::OK, body)
        }
        Ok(None) => answer(StatusCode::NOT_FOUND, json!({ "error": "Timetable not available" })),
        Err(e) => read_failed(e),
    }
}

async fn get_aggregate(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Err(response) = authenticate(&state, &headers).await {
        return response;
    }
    if !AGGREGATE_IDS.contains(&id.as_str()) {
        return answer(StatusCode::BAD_REQUEST, json!({ "error": "Invalid aggregate" }));
    }
    match state.store.get(&format!("aggregates/{id}")).await {
        Ok(Some(mut aggregate)) => {
            convert_timestamps(&mut aggregate);
            answer(StatusCode::OK, aggregate)
        }
        Ok(None) => answer(StatusCode::NOT_FOUND, json!({ "error": "Aggregate not available" })),
        Err(e) => read_failed(e),
    }
}

async fn get_last_update(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = authenticate(&state, &headers).await {
        return response;
    }
    match read_last_update(&state).await {
        Ok(timestamp) => answer(StatusCode::OK, json!({ "timestamp": timestamp })),
        Err(e) => read_failed(e),
    }
}

/// The `timestamp` field of `metadata/lastPrefetch` after the conversion, `null` when the
/// document or the field is missing.
async fn read_last_update(state: &AppState) -> AppResult<Value> {
    let Some(last) = state.store.get("metadata/lastPrefetch").await? else {
        return Ok(Value::Null);
    };
    let mut timestamp = last.get("timestamp").cloned().unwrap_or(Value::Null);
    convert_timestamps(&mut timestamp);
    Ok(timestamp)
}

/// A timetable id: non-empty, at most `MAX_ID_LENGTH` characters (Unicode code points, as Node's
/// `Array.from(id).length`: an emoji is one), no `/`, no control character (`char::is_control`: C0,
/// DEL and C1, U+0000-U+001F and U+007F-U+009F), checked after the percent-decoding.
fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.chars().count() <= MAX_ID_LENGTH && !id.contains('/') && !id.chars().any(char::is_control)
}

/// `doc[key]` when it is an array, `[]` otherwise (missing or another type).
fn array_field(doc: &Value, key: &str) -> Value {
    doc.get(key).filter(|value| value.is_array()).cloned().unwrap_or_else(|| json!([]))
}

/// Replaces every `{"$timestamp": "<string>"}` (an object of exactly that key) by the string as
/// RFC 3339 with milliseconds and `Z`, at any depth. A value that does not parse stays as its raw
/// string.
pub fn convert_timestamps(value: &mut Value) {
    if let Some(text) = timestamp_text(value) {
        *value = Value::String(text);
        return;
    }
    match value {
        Value::Object(map) => map.values_mut().for_each(convert_timestamps),
        Value::Array(items) => items.iter_mut().for_each(convert_timestamps),
        _ => {}
    }
}

/// The text of a lone `{"$timestamp": "<string>"}` object, `None` for any other value.
fn timestamp_text(value: &Value) -> Option<String> {
    let Value::Object(map) = value else {
        return None;
    };
    if map.len() != 1 {
        return None;
    }
    let raw = map.get("$timestamp")?.as_str()?;
    Some(match crate::store::as_ts(value) {
        Some(at) => at.to_rfc3339_opts(SecondsFormat::Millis, true),
        None => raw.to_string(),
    })
}

/// A JSON answer; a 200 carries `Cache-Control: private, no-cache`.
fn answer(status: StatusCode, body: Value) -> Response {
    let mut response = error_response(status, body);
    if status == StatusCode::OK {
        response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static(CACHE_CONTROL));
    }
    response
}

/// A store error: logged, answered as 500.
fn read_failed(e: crate::error::AppError) -> Response {
    tracing::error!("Data read error: {e}");
    answer(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "Failed to read data" }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::state::TestState;
    use crate::store::Store;
    use axum::body::Body;
    use axum::http::{Method, Request as HttpRequest};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    const TOKEN: &str = "token-a";
    const UID: &str = "anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f";

    /// The router with fakes; the token `token-a` is valid.
    fn app() -> (TestState, Router) {
        let now = chrono::Utc::now();
        let t = TestState::new(Config::from_map(Default::default()), now);
        t.verifier.allow(TOKEN, UID);
        let router = router().with_state(t.state.clone());
        (t, router)
    }

    fn request(method: Method, uri: &str, token: Option<&str>) -> HttpRequest<Body> {
        let mut builder = HttpRequest::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        builder.body(Body::empty()).expect("request")
    }

    fn get(uri: &str) -> HttpRequest<Body> {
        request(Method::GET, uri, Some(TOKEN))
    }

    async fn call(router: &Router, req: HttpRequest<Body>) -> (StatusCode, axum::http::HeaderMap, String) {
        let response = router.clone().oneshot(req).await.expect("router is infallible");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.expect("body").to_bytes();
        (status, headers, String::from_utf8_lossy(&bytes).into_owned())
    }

    fn json_of(text: &str) -> Value {
        serde_json::from_str(text).expect("json body")
    }

    /// `(status, body as JSON)` of a request that must be JSON.
    async fn json_call(router: &Router, req: HttpRequest<Body>) -> (StatusCode, Value) {
        let (status, _, body) = call(router, req).await;
        (status, json_of(&body))
    }

    const NO_TOKEN: &str = r#"{"error":"Missing Authorization: Bearer <Firebase ID token>"}"#;
    const BAD_TOKEN: &str = r#"{"error":"Invalid or expired ID token"}"#;

    #[tokio::test]
    async fn every_route_needs_a_token() {
        let (t, app) = app();
        t.store.set("definitions/current", json!({ "classes": [] })).await.unwrap();
        t.store.set("timetables/Class_1A_Actual", json!({ "data": [] })).await.unwrap();
        t.store.set("aggregates/changes_Actual", json!({ "days": [] })).await.unwrap();
        t.store.set("metadata/lastPrefetch", json!({ "timestamp": { "$timestamp": "2026-12-17T08:00:00Z" } })).await.unwrap();
        for uri in [
            "/definitions",
            "/timetables/Class/1A/Actual",
            "/aggregates/changes_Actual",
            "/last-update",
        ] {
            let (status, headers, body) = call(&app, request(Method::GET, uri, None)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
            assert_eq!(headers[header::CONTENT_TYPE], "application/json; charset=utf-8", "{uri}");
            assert_eq!(body, NO_TOKEN, "{uri}");

            let (status, _, body) = call(&app, request(Method::GET, uri, Some("forged"))).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
            assert_eq!(body, BAD_TOKEN, "{uri}");
        }
    }

    #[tokio::test]
    async fn token_is_checked_before_the_parameters() {
        let (_t, app) = app();
        let (status, _, body) = call(&app, request(Method::GET, "/timetables/Hacker/1A/Actual", None)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body, NO_TOKEN);
        let (status, _, body) = call(&app, request(Method::GET, "/aggregates/nope", None)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body, NO_TOKEN);
    }

    #[tokio::test]
    async fn definitions_return_the_three_lists() {
        let (t, app) = app();
        t.store
            .set(
                "definitions/current",
                json!({
                    "classes": [{ "id": "1A" }],
                    "teachers": ["NOV"],
                    "rooms": [],
                    "classGroups": { "1A": ["1.sk"] },
                }),
            )
            .await
            .unwrap();
        let (status, headers, body) = call(&app, get("/definitions")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CACHE_CONTROL], "private, no-cache");
        assert_eq!(json_of(&body), json!({ "classes": [{ "id": "1A" }], "teachers": ["NOV"], "rooms": [] }));
    }

    #[tokio::test]
    async fn definitions_missing_or_non_array_fields_are_empty() {
        let (t, app) = app();
        t.store.set("definitions/current", json!({ "classes": "x", "rooms": null })).await.unwrap();
        let (status, body) = json_call(&app, get("/definitions")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "classes": [], "teachers": [], "rooms": [] }));

        t.store.set("definitions/current", json!({})).await.unwrap();
        assert_eq!(json_call(&app, get("/definitions")).await.1, json!({ "classes": [], "teachers": [], "rooms": [] }));
    }

    #[tokio::test]
    async fn definitions_missing_document_is_404() {
        let (_t, app) = app();
        let (status, _, body) = call(&app, get("/definitions")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, r#"{"error":"Definitions not available"}"#);
    }

    #[tokio::test]
    async fn timetable_returns_its_data() {
        let (t, app) = app();
        t.store.set("timetables/Class_1A_Actual", json!({ "data": [{ "day": 1 }], "other": true })).await.unwrap();
        let (status, headers, body) = call(&app, get("/timetables/Class/1A/Actual")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CACHE_CONTROL], "private, no-cache");
        assert_eq!(json_of(&body), json!({ "data": [{ "day": 1 }] }));
    }

    #[tokio::test]
    async fn timetable_missing_or_non_array_data_is_empty() {
        let (t, app) = app();
        t.store.set("timetables/Teacher_NOV_Next", json!({ "lastUpdated": 1 })).await.unwrap();
        assert_eq!(json_call(&app, get("/timetables/Teacher/NOV/Next")).await, (StatusCode::OK, json!({ "data": [] })));

        t.store.set("timetables/Teacher_NOV_Next", json!({ "data": { "a": 1 } })).await.unwrap();
        assert_eq!(json_call(&app, get("/timetables/Teacher/NOV/Next")).await, (StatusCode::OK, json!({ "data": [] })));
    }

    #[tokio::test]
    async fn timetable_missing_document_is_404() {
        let (_t, app) = app();
        let (status, _, body) = call(&app, get("/timetables/Room/A102/Permanent")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, r#"{"error":"Timetable not available"}"#);
    }

    #[tokio::test]
    async fn timetable_invalid_parameters_are_400() {
        let (t, app) = app();
        t.store.set("timetables/Class_1A_Actual", json!({ "data": [] })).await.unwrap();
        let long_64 = "x".repeat(64);
        let long_65 = "x".repeat(65);
        let cases = [
            "/timetables/Group/1A/Actual".to_string(),
            "/timetables/class/1A/Actual".to_string(),
            "/timetables/Class/1A/actual".to_string(),
            "/timetables/Class/1A/Permanent2".to_string(),
            "/timetables/Class/1A/Other".to_string(),
            format!("/timetables/Class/{long_65}/Actual"),
            "/timetables/Class/a%2Fb/Actual".to_string(),
            "/timetables/Class/a%00b/Actual".to_string(),
            "/timetables/Class/a%0Ab/Actual".to_string(),
            "/timetables/Class/a%7Fb/Actual".to_string(),
            // C1 controls are control characters as well (U+0080, U+0085 NEL, U+009F)
            "/timetables/Class/a%C2%80b/Actual".to_string(),
            "/timetables/Class/%C2%85/Actual".to_string(),
            "/timetables/Class/a%C2%9F/Actual".to_string(),
        ];
        for uri in cases {
            let (status, _, body) = call(&app, get(&uri)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(body, r#"{"error":"Invalid timetable"}"#, "{uri}");
        }
        // 64 characters is accepted (the document does not exist: 404, not 400)
        let (status, _, _) = call(&app, get(&format!("/timetables/Class/{long_64}/Actual"))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // the C1 block ends at U+009F: U+00A0 is an ordinary character
        let (status, _, _) = call(&app, get("/timetables/Class/a%C2%A0b/Actual")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn timetable_id_length_counts_code_points() {
        let (_t, app) = app();
        // an emoji is one character (two UTF-16 units): 64 emoji are accepted, 65 are refused
        let pct = |text: &str| text.bytes().map(|b| format!("%{b:02X}")).collect::<String>();
        for n in [33usize, 64] {
            let (status, _, body) = call(&app, get(&format!("/timetables/Class/{}/Actual", pct(&"😀".repeat(n))))).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{n} emoji: {body}");
        }
        let (status, _, body) = call(&app, get(&format!("/timetables/Class/{}/Actual", pct(&"😀".repeat(65))))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, r#"{"error":"Invalid timetable"}"#);
    }

    #[test]
    fn empty_params_are_found_in_their_segments_only() {
        let template = "/timetables/{type}/{id}/{schedule}";
        assert!(has_empty_param(template, "/timetables/Class//Actual"));
        assert!(has_empty_param(template, "/timetables//1A/Actual"));
        assert!(has_empty_param("/timetables/{type}/{id}/{schedule}/", "/timetables/Class//Actual/"));
        assert!(has_empty_param("/aggregates/{id}/", "/aggregates//"));
        assert!(!has_empty_param(template, "/timetables/Class/1A/Actual"));
        assert!(!has_empty_param("/definitions/", "/definitions/"), "a segment that is no parameter");
    }

    #[tokio::test]
    async fn an_empty_segment_is_the_404_page_of_an_unknown_path_before_the_token() {
        let (_t, app) = app();
        for uri in [
            "/timetables/Class//Actual",
            "/timetables/Class//Actual/",
            "/timetables//1A/Actual",
            "/timetables///Actual",
            "/timetables/%ZZ//Actual",
            "/timetables/Class//%ZZ",
            "/timetables/Nope//Never",
            "/aggregates//",
        ] {
            let page = not_found(Method::GET, OriginalUri(uri.parse().expect("uri"))).await;
            let page_headers = page.headers().clone();
            let page_body = page.into_body().collect().await.expect("body").to_bytes();
            for token in [None, Some("forged"), Some(TOKEN)] {
                let (status, mut headers, body) = call(&app, request(Method::GET, uri, token)).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{uri} {token:?}: {body}");
                // the router adds the length of the body
                assert_eq!(headers.remove(header::CONTENT_LENGTH), Some(HeaderValue::from(page_body.len())), "{uri}");
                assert_eq!(headers, page_headers, "{uri} {token:?}: the headers of the fallback's page");
                assert_eq!(body.as_bytes(), page_body.as_ref(), "{uri} {token:?}: the body of the fallback's page");
                // encodeurl: a % that starts no escape is written %25
                assert!(body.contains(&format!("Cannot GET {}", crate::routes::express::encode_url(uri))), "{body}");
            }
        }
        // other methods: the same page with their name
        let (status, _, body) = call(&app, request(Method::POST, "/timetables/Class//Actual", Some(TOKEN))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("Cannot POST /timetables/Class//Actual"), "{body}");
    }

    #[tokio::test]
    async fn timetable_percent_encoded_id_reads_the_right_document() {
        let (t, app) = app();
        t.store.set("timetables/Class_Š1_Actual", json!({ "data": [{ "ok": true }] })).await.unwrap();
        assert_eq!(
            json_call(&app, get("/timetables/Class/%C5%A01/Actual")).await,
            (StatusCode::OK, json!({ "data": [{ "ok": true }] }))
        );
    }

    #[tokio::test]
    async fn timetable_malformed_escape_is_express_400_page() {
        let (_t, app) = app();
        for uri in ["/timetables/Class/%ZZ/Actual", "/timetables/Class/%C5/Actual"] {
            for token in [None, Some(TOKEN)] {
                let (status, headers, body) = call(&app, request(Method::GET, uri, token)).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
                assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8", "{uri}");
                assert!(body.contains("<pre>Bad Request</pre>"), "{body}");
            }
        }
    }

    #[tokio::test]
    async fn aggregate_each_known_id_is_read() {
        let (t, app) = app();
        for id in AGGREGATE_IDS {
            t.store.set(&format!("aggregates/{id}"), json!({ "id": id, "days": [] })).await.unwrap();
            let (status, headers, body) = call(&app, get(&format!("/aggregates/{id}"))).await;
            assert_eq!(status, StatusCode::OK, "{id}");
            assert_eq!(headers[header::CACHE_CONTROL], "private, no-cache");
            assert_eq!(json_of(&body), json!({ "id": id, "days": [] }));
        }
    }

    #[tokio::test]
    async fn aggregate_other_ids_are_400() {
        let (t, app) = app();
        t.store.set("aggregates/changes_Other", json!({})).await.unwrap();
        for id in ["changes_Other", "changes_actual", "freeRooms", "metadata", "%20changes_Actual"] {
            let (status, _, body) = call(&app, get(&format!("/aggregates/{id}"))).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{id}");
            assert_eq!(body, r#"{"error":"Invalid aggregate"}"#, "{id}");
        }
    }

    #[tokio::test]
    async fn aggregate_missing_document_is_404() {
        let (_t, app) = app();
        let (status, _, body) = call(&app, get("/aggregates/freeRooms_Next")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, r#"{"error":"Aggregate not available"}"#);
    }

    #[tokio::test]
    async fn last_update_is_the_timestamp_as_iso_string() {
        let (t, app) = app();
        t.store
            .set("metadata/lastPrefetch", json!({ "timestamp": { "$timestamp": "2026-12-17T08:05:09.1234Z" }, "status": "ok" }))
            .await
            .unwrap();
        let (status, headers, body) = call(&app, get("/last-update")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CACHE_CONTROL], "private, no-cache");
        assert_eq!(json_of(&body), json!({ "timestamp": "2026-12-17T08:05:09.123Z" }));
    }

    #[tokio::test]
    async fn last_update_without_document_or_field_is_null() {
        let (t, app) = app();
        assert_eq!(json_call(&app, get("/last-update")).await, (StatusCode::OK, json!({ "timestamp": null })));
        t.store.set("metadata/lastPrefetch", json!({ "status": "ok" })).await.unwrap();
        assert_eq!(json_call(&app, get("/last-update")).await, (StatusCode::OK, json!({ "timestamp": null })));
    }

    #[tokio::test]
    async fn timestamps_are_converted_at_any_depth() {
        let (t, app) = app();
        let stamp = json!({ "$timestamp": "2026-01-02T03:04:05Z" });
        t.store
            .set(
                "aggregates/changes_Next",
                json!({
                    "generatedAt": stamp,
                    "nested": { "deeper": { "at": stamp } },
                    "list": [ stamp, { "x": [ { "$timestamp": "2026-01-02T03:04:05.5+01:00" } ] } ],
                    "notOnly": { "$timestamp": "2026-01-02T03:04:05Z", "extra": 1 },
                    "broken": { "$timestamp": "not a date" },
                }),
            )
            .await
            .unwrap();
        let (status, body) = json_call(&app, get("/aggregates/changes_Next")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({
                "generatedAt": "2026-01-02T03:04:05.000Z",
                "nested": { "deeper": { "at": "2026-01-02T03:04:05.000Z" } },
                "list": [ "2026-01-02T03:04:05.000Z", { "x": [ "2026-01-02T02:04:05.500Z" ] } ],
                "notOnly": { "$timestamp": "2026-01-02T03:04:05Z", "extra": 1 },
                "broken": "not a date",
            })
        );
    }

    #[tokio::test]
    async fn timestamps_are_converted_in_timetables_and_definitions() {
        let (t, app) = app();
        let stamp = json!({ "$timestamp": "2026-03-04T05:06:07Z" });
        t.store.set("timetables/Room_A1_Actual", json!({ "data": [{ "at": stamp }] })).await.unwrap();
        assert_eq!(
            json_call(&app, get("/timetables/Room/A1/Actual")).await.1,
            json!({ "data": [{ "at": "2026-03-04T05:06:07.000Z" }] })
        );
        t.store.set("definitions/current", json!({ "rooms": [[stamp]] })).await.unwrap();
        assert_eq!(
            json_call(&app, get("/definitions")).await.1,
            json!({ "classes": [], "teachers": [], "rooms": [["2026-03-04T05:06:07.000Z"]] })
        );
    }

    #[tokio::test]
    async fn other_methods_get_the_express_404_page() {
        let (_t, app) = app();
        for uri in ["/definitions", "/timetables/Class/1A/Actual", "/aggregates/changes_Actual", "/last-update"] {
            let (status, _, body) = call(&app, request(Method::POST, uri, Some(TOKEN))).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
            assert!(body.contains(&format!("Cannot POST {uri}")), "{body}");
        }
    }

    #[tokio::test]
    async fn trailing_slash_is_the_same_route() {
        let (t, app) = app();
        t.store.set("definitions/current", json!({ "classes": [1] })).await.unwrap();
        t.store.set("timetables/Class_1A_Actual", json!({ "data": [2] })).await.unwrap();
        t.store.set("aggregates/changes_Actual", json!({ "a": 3 })).await.unwrap();
        t.store.set("metadata/lastPrefetch", json!({ "timestamp": "x" })).await.unwrap();
        assert_eq!(json_call(&app, get("/definitions/")).await.1["classes"], json!([1]));
        assert_eq!(json_call(&app, get("/timetables/Class/1A/Actual/")).await.1, json!({ "data": [2] }));
        assert_eq!(json_call(&app, get("/aggregates/changes_Actual/")).await.1, json!({ "a": 3 }));
        assert_eq!(json_call(&app, get("/last-update/")).await.1, json!({ "timestamp": "x" }));
    }

    #[tokio::test]
    async fn no_handler_writes_to_the_store() {
        let (t, app) = app();
        t.store.set("definitions/current", json!({ "classes": [] })).await.unwrap();
        t.store.set("timetables/Class_1A_Actual", json!({ "data": [] })).await.unwrap();
        t.store.set("aggregates/changes_Actual", json!({ "a": 1 })).await.unwrap();
        t.store.set("metadata/lastPrefetch", json!({ "timestamp": { "$timestamp": "2026-12-17T08:00:00Z" } })).await.unwrap();
        let before = t.store.dump();
        for uri in [
            "/definitions",
            "/timetables/Class/1A/Actual",
            "/timetables/Class/Missing/Next",
            "/aggregates/changes_Actual",
            "/aggregates/freeRooms_Next",
            "/last-update",
        ] {
            call(&app, get(uri)).await;
            call(&app, request(Method::GET, uri, None)).await;
        }
        assert_eq!(t.store.dump(), before);
    }
}
