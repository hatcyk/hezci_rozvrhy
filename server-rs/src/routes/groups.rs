//! Port of routes/groups.js: the group list (1.sk, 2.sk, TVk1, ...) of a class,
//! read from the cached `definitions/current` document. Mounted under `/api` by the caller.
use crate::error::{AppError, AppResult};
use crate::routes::csp_report::{error_page, not_found};
use crate::state::AppState;
use axum::extract::State;
use axum::http::{header, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/groups/{classId}", get(get_groups))
        // Express (non-strict routing) also matches a trailing slash
        .route("/groups/{classId}/", get(get_groups))
        // Express has no route for other methods: they end in its 404 page like an
        // unknown path, not in a 405. (Set after the routes it applies to.)
        .method_not_allowed_fallback(not_found)
}

/// The raw (still percent-encoded) `classId`: the last segment of the matched path
/// `/groups/{classId}` or `/groups/{classId}/`, whatever prefix the router is nested under.
fn raw_class_id(uri: &Uri) -> &str {
    let path = uri.path();
    let path = path.strip_suffix('/').unwrap_or(path);
    path.rsplit('/').next().unwrap_or("")
}

/// JavaScript `decodeURIComponent`, which Express applies to route parameters:
/// every `%` must start two hex digits and the decoded bytes must be valid UTF-8,
/// otherwise None (Express answers 400). `+` stays `+`.
fn decode_uri_component(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let (high, low) = (bytes.get(i + 1)?, bytes.get(i + 2)?);
            let digit = |b: &u8| char::from(*b).to_digit(16);
            out.push(u8::try_from(digit(high)? * 16 + digit(low)?).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

async fn get_groups(State(state): State<AppState>, uri: Uri) -> Response {
    // Express: "Failed to decode param" -> 400 from its default error handler
    let Some(class_id) = decode_uri_component(raw_class_id(&uri)) else {
        return error_page(StatusCode::BAD_REQUEST, "Bad Request");
    };
    if class_id.is_empty() {
        return json_response(StatusCode::BAD_REQUEST, json!({ "error": "classId is required" }));
    }
    match read_groups(&state, &class_id).await {
        Ok(Some(groups)) => json_response(StatusCode::OK, json!({ "groups": groups })),
        Ok(None) => json_response(StatusCode::NOT_FOUND, json!({ "error": "Definitions not found in cache" })),
        Err(e) => {
            tracing::error!("Get groups error: {e}");
            json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": raw_message(&e) }))
        }
    }
}

/// `Ok(None)` when the definitions document does not exist.
async fn read_groups(state: &AppState, class_id: &str) -> AppResult<Option<Value>> {
    let Some(definitions) = state.store.get("definitions/current").await? else {
        return Ok(None);
    };
    // JS: `data.classGroups || {}` and `classGroups[classId] || []`
    let groups = definitions
        .get("classGroups")
        .filter(|v| is_truthy(v))
        .and_then(|class_groups| class_groups.get(class_id))
        .filter(|v| is_truthy(v))
        .cloned()
        .unwrap_or_else(|| json!([]));
    Ok(Some(groups))
}

/// JavaScript truthiness of a JSON value (`||` in the Node code).
fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// The message without the `Display` prefix ("store error: "), as Node sends `e.message`.
fn raw_message(e: &AppError) -> String {
    match e {
        AppError::NotFound(m)
        | AppError::BadRequest(m)
        | AppError::Unauthorized(m)
        | AppError::Forbidden(m)
        | AppError::Conflict(m)
        | AppError::TooManyRequests(m)
        | AppError::Upstream(m)
        | AppError::Store(m)
        | AppError::Config(m) => m.clone(),
        AppError::Other(err) => err.to_string(),
    }
}

/// `res.json()` in Express: JSON body with `application/json; charset=utf-8`.
fn json_response(status: StatusCode, body: Value) -> Response {
    let mut res = (status, Json(body)).into_response();
    res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"));
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::state::TestState;
    use crate::store::{Doc, Precondition, Query, Store, Write};
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request;
    use chrono::{DateTime, TimeZone};
    use http_body_util::BodyExt;
    use std::collections::HashMap;
    use std::sync::Arc;
    use tower::ServiceExt;

    fn test_state() -> TestState {
        let now: DateTime<chrono::Utc> = chrono::Utc.with_ymd_and_hms(2026, 12, 17, 8, 0, 0).unwrap();
        TestState::new(Config::from_map(HashMap::new()), now)
    }

    /// Calls `GET uri` and returns status, content type and the JSON body.
    async fn get_json(state: &AppState, uri: &str) -> (StatusCode, Option<String>, Value) {
        let app = router().with_state(state.clone());
        let res = app.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
        let status = res.status();
        let content_type = res.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(str::to_string);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, content_type, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    /// Store whose every call fails, for the 500 branch.
    struct FailingStore;

    #[async_trait]
    impl Store for FailingStore {
        async fn get_doc(&self, _path: &str) -> AppResult<Option<Doc>> {
            Err(AppError::Store("boom".into()))
        }
        async fn list(&self, _collection: &str, _query: Query) -> AppResult<Vec<Doc>> {
            Err(AppError::Store("boom".into()))
        }
        async fn count(&self, _collection: &str, _query: Query) -> AppResult<usize> {
            Err(AppError::Store("boom".into()))
        }
        async fn commit(&self, _writes: Vec<Write>, _preconditions: Vec<Precondition>) -> AppResult<bool> {
            Err(AppError::Store("boom".into()))
        }
        async fn add(&self, _collection: &str, _data: Value) -> AppResult<String> {
            Err(AppError::Store("boom".into()))
        }
    }

    #[tokio::test]
    async fn returns_groups_of_the_class() {
        let t = test_state();
        t.store.set("definitions/current", json!({ "classGroups": { "4A": ["1.sk", "2.sk", "TVk1"], "4B": ["1.sk"] } })).await.unwrap();
        let (status, ctype, body) = get_json(&t.state, "/groups/4A").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ctype.as_deref(), Some("application/json; charset=utf-8"));
        assert_eq!(body, json!({ "groups": ["1.sk", "2.sk", "TVk1"] }));
    }

    #[tokio::test]
    async fn unknown_class_or_missing_class_groups_give_empty_list() {
        let t = test_state();
        t.store.set("definitions/current", json!({ "classGroups": { "4B": ["1.sk"] } })).await.unwrap();
        assert_eq!(get_json(&t.state, "/groups/4C").await, (StatusCode::OK, Some("application/json; charset=utf-8".into()), json!({ "groups": [] })));

        t.store.set("definitions/current", json!({ "other": 1 })).await.unwrap();
        let (status, _, body) = get_json(&t.state, "/groups/4A").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "groups": [] }));
    }

    #[tokio::test]
    async fn missing_definitions_give_404() {
        let t = test_state();
        let (status, _, body) = get_json(&t.state, "/groups/4A").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, json!({ "error": "Definitions not found in cache" }));
    }

    #[tokio::test]
    async fn class_id_is_percent_decoded_and_trailing_slash_works() {
        let t = test_state();
        t.store.set("definitions/current", json!({ "classGroups": { "1 A": ["2.sk"] } })).await.unwrap();
        assert_eq!(get_json(&t.state, "/groups/1%20A").await.2, json!({ "groups": ["2.sk"] }));
        assert_eq!(get_json(&t.state, "/groups/1%20A/").await.2, json!({ "groups": ["2.sk"] }));
    }

    #[test]
    fn decode_uri_component_is_as_strict_as_javascript() {
        assert_eq!(decode_uri_component("1%20A").as_deref(), Some("1 A"));
        assert_eq!(decode_uri_component("a+b").as_deref(), Some("a+b"));
        assert_eq!(decode_uri_component("%C4%9b").as_deref(), Some("ě"));
        assert_eq!(decode_uri_component("").as_deref(), Some(""));
        for bad in ["%", "%2", "%ZZ", "%+1", "%E0%A4%A", "%C0%80", "%ED%A0%80", "%FF", "a%"] {
            assert_eq!(decode_uri_component(bad), None, "{bad}");
        }
    }

    #[tokio::test]
    async fn malformed_class_id_is_express_400_page() {
        let t = test_state();
        t.store.set("definitions/current", json!({ "classGroups": { "%ZZ": ["x"] } })).await.unwrap();
        let app = router().with_state(t.state.clone());
        let res = app.oneshot(Request::builder().uri("/groups/%ZZ").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert_eq!(res.headers().get(header::CONTENT_TYPE).unwrap(), "text/html; charset=utf-8");
        let page = res.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&page).contains("<pre>Bad Request</pre>"));
    }

    #[tokio::test]
    async fn other_methods_get_the_express_404_page() {
        let t = test_state();
        let app = router().with_state(t.state.clone());
        for method in ["POST", "PUT", "DELETE", "PATCH", "OPTIONS"] {
            let req = Request::builder().method(method).uri("/groups/4A/?x=1").body(Body::empty()).unwrap();
            let res = app.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{method}");
            let page = res.into_body().collect().await.unwrap().to_bytes();
            assert!(String::from_utf8_lossy(&page).contains(&format!("<pre>Cannot {method} /groups/4A/</pre>")), "{method}");
        }
    }

    #[tokio::test]
    async fn store_failure_gives_500_with_message() {
        let mut t = test_state();
        t.state.store = Arc::new(FailingStore);
        let (status, _, body) = get_json(&t.state, "/groups/4A").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body, json!({ "error": "boom" }));
    }
}
