//! Port of routes/ical.js: `GET /api/ical/:type/:id.ics` with the iCalendar export
//! of one timetable. Public like the app itself (see the Node file header).
//! Mounted under `/api` by the caller.
use crate::bakalari_parser::{js_number_to_string, lenient};
use crate::error::{AppError, AppResult, app_error_message};
use crate::ical::{build_calendar, is_ical_enabled, parse_schedule_param, Schedule, ScheduleSource, TimetableRef, TimetableSnapshot};
use crate::routes::express::{decode_uri_component, etag_of, not_found, not_modified, request_is_fresh, status_page};
use crate::routes::validation::TIMETABLE_TYPES;
use crate::state::AppState;
use axum::extract::{OriginalUri, RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::LazyLock;

const MAX_GROUPS: usize = 10;

// Prefetch refreshes the data every 15 min on school days; calendar clients
// poll far less often. The CDN may serve a copy for 15 min and a stale one
// for an hour while it revalidates.
pub const CACHE_CONTROL: &str = "public, max-age=900, s-maxage=900, stale-while-revalidate=3600";
const CONTENT_TYPE_ICAL: &str = "text/calendar; charset=utf-8";

static ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-][A-Za-z0-9._-]{0,63}$").expect("constant regex"));
static GROUP_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\p{L}\p{N} ._-]{1,40}$").expect("constant regex"));

pub fn router() -> Router<AppState> {
    Router::new()
        // Express `/ical/:type/:id.ics` (the `.ics` suffix is checked in the handler)
        .route("/ical/{kind}/{file}", get(get_ical))
        // Express (non-strict routing) also matches a trailing slash
        .route("/ical/{kind}/{file}/", get(get_ical))
        // Express has no other method on these paths: "Cannot POST ..." (404), not 405
        .method_not_allowed_fallback(not_found)
}

async fn get_ical(
    State(state): State<AppState>,
    method: Method,
    request_headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    RawQuery(query): RawQuery,
) -> Response {
    // Express matches `/ical/:type/:id.ics` on the raw path: the id must be followed by `.ics`
    // and not be empty; anything else is no route (its 404 page)
    let path = uri.path();
    let mut segments = path.strip_suffix('/').unwrap_or(path).rsplit('/');
    let (raw_file, raw_kind) = (segments.next().unwrap_or_default(), segments.next().unwrap_or_default());
    let Some(raw_id) = raw_file.strip_suffix(".ics").filter(|id| !id.is_empty()) else {
        return not_found(method, OriginalUri(uri)).await;
    };
    // then both parameters are decoded (`decodeURIComponent`; 400 page when that throws)
    let (Some(kind), Some(id)) = (decode_uri_component(raw_kind), decode_uri_component(raw_id)) else {
        return status_page(StatusCode::BAD_REQUEST);
    };
    let id = id.as_str();
    if !is_ical_enabled(state.config.var("ICAL_ENABLED")) {
        return json_response(StatusCode::NOT_FOUND, json!({ "error": "iCal export je vypnutý" }));
    }
    if !TIMETABLE_TYPES.contains(&kind.as_str()) || !ID_RE.is_match(id) {
        return json_response(StatusCode::BAD_REQUEST, json!({ "error": "Invalid timetable type or id" }));
    }

    let params = query_params(query.as_deref());
    // Express turns a repeated `schedule` into an array; String(array) joins it with commas.
    let schedule_values = query_values(&params, "schedule");
    let schedule_param = (!schedule_values.is_empty()).then(|| schedule_values.join(","));
    let schedules = match parse_schedule_param(schedule_param.as_deref()) {
        Ok(schedules) => schedules,
        Err(message) => return json_response(StatusCode::BAD_REQUEST, json!({ "error": message })),
    };
    let groups = parse_group_param(&params);
    if groups.len() > MAX_GROUPS || !groups.iter().all(|g| GROUP_RE.is_match(g)) {
        return json_response(StatusCode::BAD_REQUEST, json!({ "error": "Invalid group" }));
    }

    match build_ics(&state, &kind, id, &schedules, &groups).await {
        Ok(Some(ics)) => calendar_response(&method, &request_headers, &kind, id, ics),
        Ok(None) => json_response(StatusCode::NOT_FOUND, json!({ "error": "Timetable not found" })),
        Err(e) => {
            tracing::error!("iCal export error: {}", app_error_message(&e));
            json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "Failed to build calendar" }))
        }
    }
}

/// The calendar text, or `Ok(None)` when none of the requested schedules exists.
async fn build_ics(state: &AppState, kind: &str, id: &str, schedules: &[Schedule], groups: &[String]) -> AppResult<Option<String>> {
    let paths: Vec<String> = schedules
        .iter()
        .map(|schedule| format!("timetables/{kind}_{id}_{}", schedule.doc_name()))
        .collect();
    let docs = state.store.get_many(&paths).await?;

    let found: Vec<(Schedule, Value)> = schedules
        .iter()
        .zip(docs)
        .filter_map(|(schedule, doc)| doc.map(|doc| (*schedule, doc.data)))
        .collect();
    // JS: `sources[0].snapshot` is the first existing document; its name is the title.
    let Some((_, first)) = found.first() else {
        return Ok(None);
    };
    // `first.name || id`, used in a template string: `String(name)` of a truthy name
    let name = first.get("name").filter(|name| lenient::is_truthy(name)).map(js_string);

    let typed = found
        .iter()
        .map(|(_, data)| TimetableSnapshot::deserialize(data).map_err(|e| AppError::Other(anyhow::Error::from(e))))
        .collect::<AppResult<Vec<TimetableSnapshot>>>()?;
    let sources: Vec<ScheduleSource<'_>> = found
        .iter()
        .zip(typed.iter())
        .map(|((schedule, _), snapshot)| ScheduleSource { schedule: *schedule, snapshot })
        .collect();

    let timetable = TimetableRef { kind, id, name: name.as_deref() };
    let ics = build_calendar(&timetable, &sources, groups, state.clock.now(), state.config.var("SEMESTER_END"));
    Ok(Some(ics))
}

/// `res.send(ics)`: 200 with the calendar and Express' ETag, or 304 when the client already has
/// this exact text.
fn calendar_response(method: &Method, request_headers: &HeaderMap, kind: &str, id: &str, ics: String) -> Response {
    let etag = etag_of(ics.as_bytes());
    let disposition = format!("inline; filename=\"rozvrh-{kind}-{id}.ics\"");
    let (Ok(etag_value), Ok(disposition_value)) = (HeaderValue::from_str(&etag), HeaderValue::from_str(&disposition)) else {
        return json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "Failed to build calendar" }));
    };
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(CONTENT_TYPE_ICAL));
    headers.insert(header::CONTENT_DISPOSITION, disposition_value);
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(CACHE_CONTROL));
    headers.insert(header::ETAG, etag_value);

    let response = (StatusCode::OK, headers, ics).into_response();
    if request_is_fresh(method, response.status(), request_headers, response.headers()) {
        return not_modified(response);
    }
    response
}

/// `String(value)` of a JSON value, as a template string writes it.
fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.as_f64().map_or_else(|| n.to_string(), js_number_to_string),
        Value::String(text) => text.clone(),
        // Array.prototype.join: null elements are empty
        Value::Array(items) => items
            .iter()
            .map(|item| if item.is_null() { String::new() } else { js_string(item) })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

/// Decoded query pairs, as `application/x-www-form-urlencoded` (what Express parses).
fn query_params(query: Option<&str>) -> Vec<(String, String)> {
    query
        .map(|q| url::form_urlencoded::parse(q.as_bytes()).into_owned().collect())
        .unwrap_or_default()
}

/// All values of one query key.
fn query_values<'a>(params: &'a [(String, String)], key: &str) -> Vec<&'a str> {
    params
        .iter()
        .filter(|(k, _)| k.as_str() == key)
        .map(|(_, v)| v.as_str())
        .collect()
}

/// `?group=` as Express reads it: a single string, split on commas. A repeated
/// parameter is an array in Express, which is not a string and is ignored.
fn parse_group_param(params: &[(String, String)]) -> Vec<String> {
    let values = query_values(params, "group");
    let [raw] = values.as_slice() else {
        return Vec::new();
    };
    if raw.is_empty() {
        return Vec::new();
    }
    raw.split(',')
        .map(crate::js_compat::js_trim)
        .filter(|g| !g.is_empty())
        .map(str::to_string)
        .collect()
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
    use chrono::{DateTime, TimeZone, Utc};
    use http_body_util::BodyExt;
    use std::collections::HashMap;
    use std::sync::Arc;
    use tower::ServiceExt;

    /// Monday 2026-11-02 is the current week, 2026-11-09 the next one.
    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 4, 9, 0, 0).unwrap()
    }

    fn lesson(day: i64, day_name: &str, hour: i64, subject: &str, date: Option<&str>, group: Option<&str>) -> Value {
        json!({
            "day": day, "dayName": day_name, "date": date, "hour": hour, "subject": subject,
            "teacher": "Ing. Synt. Učitelka", "room": format!("U{}", 100 + hour), "group": group,
            "theme": null, "type": "atom", "changed": false, "changeInfo": null,
        })
    }

    /// Synthetic Monday: one whole-class lesson and two lessons of different groups.
    /// `monday` is the date of the lessons (`None` for the permanent schedule).
    fn week(monday: Option<&str>) -> Vec<Value> {
        vec![
            lesson(0, "po", 1, "Matematika", monday, None),
            lesson(0, "po", 2, "Programování", monday, Some("1.sk")),
            lesson(0, "po", 2, "Databázové systémy", monday, Some("2.sk")),
        ]
    }

    fn snapshot(week_start: &str, schedule_type: &str, data: Vec<Value>) -> Value {
        json!({
            "type": "Class", "id": "SYN", "name": "SYN.A", "scheduleType": schedule_type,
            "weekStart": week_start, "data": data,
            "daysOff": [{ "day": 2, "date": "2026-11-04", "name": "ředitelské volno" }],
            "lastUpdate": "2026-11-04T08:15:00.000Z",
        })
    }

    /// State with the three documents of the Node test: this week, next week, permanent.
    async fn seeded(raw: HashMap<String, String>) -> TestState {
        let t = TestState::new(Config::from_map(raw), now());
        let this_week = snapshot("2026-11-02", "Actual", week(Some("2026-11-02")));
        let next_week = snapshot("2026-11-09", "Next", week(Some("2026-11-09")));
        let permanent = json!({
            "type": "Class", "id": "SYN", "name": "SYN.A", "scheduleType": "Permanent",
            "weekStart": null, "data": week(None), "lastUpdate": "2026-09-01T05:00:00.000Z",
        });
        t.store.set("timetables/Class_SYN_Actual", this_week).await.unwrap();
        t.store.set("timetables/Class_SYN_Next", next_week).await.unwrap();
        t.store.set("timetables/Class_SYN_Permanent", permanent).await.unwrap();
        t
    }

    /// Calls `GET uri` with extra request headers; returns status, headers and body text.
    async fn send(state: &AppState, uri: &str, extra: &[(&str, &str)]) -> (StatusCode, HeaderMap, String) {
        let mut builder = Request::builder().uri(uri);
        for (name, value) in extra {
            builder = builder.header(*name, *value);
        }
        let app = router().with_state(state.clone());
        let res = app.oneshot(builder.body(Body::empty()).unwrap()).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, headers, String::from_utf8_lossy(&bytes).into_owned())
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
    async fn current_and_next_week_with_etag_revalidation() {
        let t = seeded(HashMap::new()).await;
        let (status, headers, body) = send(&t.state, "/ical/Class/SYN.ics", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], CONTENT_TYPE_ICAL);
        assert_eq!(headers[header::CACHE_CONTROL], CACHE_CONTROL);
        assert_eq!(headers[header::CONTENT_DISPOSITION], "inline; filename=\"rozvrh-Class-SYN.ics\"");
        assert!(body.starts_with("BEGIN:VCALENDAR\r\n"));
        assert!(body.contains("NAME:Rozvrh SYN.A (tento týden + příští týden)"));
        assert!(body.contains("DTSTART;TZID=Europe/Prague:20261102T080000"));
        assert!(body.contains("DTSTART;TZID=Europe/Prague:20261109T080000"));

        let etag = headers[header::ETAG].to_str().unwrap().to_string();
        assert!(etag.starts_with("W/\""));
        let (status, headers, body) = send(&t.state, "/ical/Class/SYN.ics", &[("if-none-match", &etag)]).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);
        assert!(body.is_empty());
        assert_eq!(headers[header::ETAG], etag.as_str());
        assert!(headers.get(header::CONTENT_TYPE).is_none());

        // a no-cache request always gets the full response
        let (status, _, _) = send(&t.state, "/ical/Class/SYN.ics", &[("if-none-match", &etag), ("cache-control", "no-cache")]).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn trailing_slash_is_the_same_route() {
        let t = seeded(HashMap::new()).await;
        let (status, _, _) = send(&t.state, "/ical/Class/SYN.ics/", &[]).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn permanent_schedule_with_group_filter() {
        let t = seeded(HashMap::new()).await;
        let (status, _, body) = send(&t.state, "/ical/Class/SYN.ics?schedule=permanent&group=2.sk", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("RRULE:FREQ=WEEKLY;UNTIL="));
        assert!(body.contains("Databázové systémy (2.sk)"));
        assert!(!body.contains("(1.sk)"));
    }

    #[tokio::test]
    async fn input_errors_and_missing_timetable() {
        let t = seeded(HashMap::new()).await;
        let cases = [
            ("/ical/Hacker/SYN.ics", StatusCode::BAD_REQUEST, Some("Invalid timetable type or id")),
            ("/ical/Class/SYN.ics?schedule=permanent,next", StatusCode::BAD_REQUEST, Some("permanent cannot be combined with actual/next")),
            ("/ical/Class/SYN.ics?schedule=tomorrow", StatusCode::BAD_REQUEST, Some("schedule must be permanent, actual, next or actual,next")),
            ("/ical/Class/SYN.ics?group=%3Cscript%3E", StatusCode::BAD_REQUEST, Some("Invalid group")),
            ("/ical/Class/NOPE.ics", StatusCode::NOT_FOUND, Some("Timetable not found")),
            // without the .ics suffix there is no route at all: Express' 404 page
            ("/ical/Class/SYN", StatusCode::NOT_FOUND, None),
            ("/ical/Class/SYN%2Eics", StatusCode::NOT_FOUND, None),
            ("/ical/Class/.ics", StatusCode::NOT_FOUND, None),
        ];
        for (uri, expected, error) in cases {
            let (status, headers, body) = send(&t.state, uri, &[]).await;
            assert_eq!(status, expected, "{uri}");
            match error {
                Some(message) => {
                    assert_eq!(headers[header::CONTENT_TYPE], "application/json; charset=utf-8", "{uri}");
                    let json: Value = serde_json::from_str(&body).unwrap();
                    assert_eq!(json, json!({ "error": message }), "{uri}");
                }
                None => {
                    assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8", "{uri}");
                    assert!(body.contains(&format!("<pre>Cannot GET {uri}</pre>")), "{uri}: {body}");
                }
            }
        }
        // a parameter that does not decode is Express' 400 page (URIError), after the match
        for uri in ["/ical/Class/%ZZ.ics", "/ical/Cl%C0%AEss/SYN.ics"] {
            let (status, headers, body) = send(&t.state, uri, &[]).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8", "{uri}");
            assert!(body.contains("<pre>Bad Request</pre>"), "{uri}: {body}");
        }
        // ... but a path that is no route stays the 404 page
        assert_eq!(send(&t.state, "/ical/Class/%ZZ", &[]).await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn too_many_groups_is_invalid() {
        let t = seeded(HashMap::new()).await;
        let groups = ["1.sk"; MAX_GROUPS + 1].join(",");
        let (status, _, body) = send(&t.state, &format!("/ical/Class/SYN.ics?group={groups}"), &[]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, r#"{"error":"Invalid group"}"#);
    }

    #[tokio::test]
    async fn disabled_export_is_404() {
        let t = seeded(HashMap::from([("ICAL_ENABLED".to_string(), "false".to_string())])).await;
        let (status, _, body) = send(&t.state, "/ical/Class/SYN.ics", &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, r#"{"error":"iCal export je vypnutý"}"#);
    }

    #[tokio::test]
    async fn store_failure_is_500() {
        let t = seeded(HashMap::new()).await;
        let state = AppState { store: Arc::new(FailingStore), ..t.state.clone() };
        let (status, _, body) = send(&state, "/ical/Class/SYN.ics", &[]).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body, r#"{"error":"Failed to build calendar"}"#);
    }

    #[test]
    fn group_param_follows_express() {
        let params = |query: &str| query_params(Some(query));
        assert!(parse_group_param(&params("")).is_empty());
        assert!(parse_group_param(&params("group=")).is_empty());
        assert_eq!(parse_group_param(&params("group=1.sk,%202.sk%20,")), vec!["1.sk", "2.sk"]);
        // a repeated parameter is an array in Express, so it is ignored
        assert!(parse_group_param(&params("group=1.sk&group=2.sk")).is_empty());
        // JS trims the BOM too, Rust's str::trim does not
        assert_eq!(parse_group_param(&params("group=%EF%BB%BF1.sk")), vec!["1.sk"]);
    }

    #[test]
    fn etag_and_freshness() {
        let etag = etag_of(b"BEGIN:VCALENDAR\r\n");
        assert!(etag.starts_with("W/\"11-"), "{etag}");
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_str(&format!("\"x\", {etag}")).unwrap());
        let response = calendar_response(&Method::GET, &headers, "Class", "C2", "BEGIN:VCALENDAR\r\n".to_string());
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(response.headers()[header::ETAG], etag.as_str());
        assert!(!response.headers().contains_key(header::CONTENT_TYPE));
        let response = calendar_response(&Method::POST, &headers, "Class", "C2", "BEGIN:VCALENDAR\r\n".to_string());
        assert_eq!(response.status(), StatusCode::OK);
        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static("*"));
        let response = calendar_response(&Method::HEAD, &headers, "Class", "C2", "BEGIN:VCALENDAR\r\n".to_string());
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    }
}
