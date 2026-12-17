//! Port of routes/auth.js (contract S1): `POST /api/auth`, mounted under `/api` by the caller.
//!
//! - `anon-<uuid>` + ID token of that uid      → a new custom token for it
//! - `anonymous-<ms>` + ID token of that uid   → one-time move of users/{legacy}
//!   to a new ID (see [`migrate_legacy_user`])
//! - anything else: no ID, unknown format, or an ID the caller cannot prove
//!   → a fresh, empty `anon-<uuid>`
//!
//! The user id always comes from the verified token or from a new id; the
//! requested id is only compared with the token's uid, never trusted.
//!
//! Local stand-in: there is no custom-token port yet, so [`create_custom_token`]
//! signs the Firebase custom token itself with the service account key
//! (the claims of the Admin SDK `createCustomToken`).
use crate::auth_middleware::{authenticate, is_legacy_user_id, is_valid_user_id, new_user_id};
use crate::error::{AppError, AppResult};
use crate::google_auth::load_service_account;
use crate::state::AppState;
use crate::store::{Precondition, Write};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::Serialize;
use serde_json::{Value, json};

/// userMigrations/{legacyId} = { migratedTo, migratedAt, authTime, moved }: which new ID a
/// legacy one became. Server-only (the deny-all rule in firestore.rules).
const MIGRATIONS_COLLECTION: &str = "userMigrations";
/// Audience of every Firebase custom token.
const CUSTOM_TOKEN_AUDIENCE: &str = "https://identitytoolkit.googleapis.com/google.identity.identitytoolkit.v1.IdentityToolkit";
/// Lifetime of a custom token (the Admin SDK maximum is one hour).
const CUSTOM_TOKEN_LIFETIME_SECS: i64 = 3600;
/// `runTransaction` retries of the Node code.
const MIGRATION_ATTEMPTS: usize = 5;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/auth", post(post_auth))
        // Express (non-strict routing) also matches a trailing slash
        .route("/auth/", post(post_auth))
}

#[derive(Serialize)]
struct CustomTokenClaims<'a> {
    iss: &'a str,
    sub: &'a str,
    aud: &'a str,
    iat: i64,
    exp: i64,
    uid: &'a str,
}

/// Firebase custom token for `uid`, signed RS256 with the service account key.
fn create_custom_token(state: &AppState, uid: &str) -> AppResult<String> {
    let account = load_service_account(&state.config)?;
    let iat = state.clock.now().timestamp();
    let claims = CustomTokenClaims {
        iss: &account.client_email,
        sub: &account.client_email,
        aud: CUSTOM_TOKEN_AUDIENCE,
        iat,
        exp: iat + CUSTOM_TOKEN_LIFETIME_SECS,
        uid,
    };
    let key = EncodingKey::from_rsa_pem(account.private_key.as_bytes())
        .map_err(|_| AppError::Config("invalid service account private key".to_string()))?;
    jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &key)
        .map_err(|_| AppError::Config("cannot sign custom token".to_string()))
}

/// Result of [`migrate_legacy_user`].
#[derive(Debug, Clone, PartialEq)]
struct MigrationOutcome {
    user_id: String,
    moved: bool,
    repeated: bool,
}

/// Move users/{legacyId} to users/{newId} in one transaction (copy + delete +
/// migration record), so a crash cannot leave the settings in both places or in neither.
///
/// Repeatable: when the response of the first call is lost, the browser still holds the
/// legacy ID and asks again. The recorded ID is handed out again, but only to the very
/// Firebase session that did the migration (same `auth_time`). Another session of the
/// legacy uid gets a fresh empty identity.
///
/// Device tokens are NOT moved: the owner's browser registers its token again.
async fn migrate_legacy_user(
    state: &AppState,
    legacy_id: &str,
    new_id: &str,
    auth_time: Option<i64>,
) -> AppResult<MigrationOutcome> {
    let store = state.store.as_ref();
    let legacy_path = format!("users/{legacy_id}");
    let new_path = format!("users/{new_id}");
    let record_path = format!("{MIGRATIONS_COLLECTION}/{legacy_id}");

    // One attempt = the body of runTransaction: read, decide, commit.
    for _ in 0..MIGRATION_ATTEMPTS {
        let record = store.get_doc(&record_path).await?;
        let legacy = store.get_doc(&legacy_path).await?;

        if let Some(record) = record {
            let repeated_id = record
                .data
                .get("migratedTo")
                .and_then(Value::as_str)
                .filter(|id| is_valid_user_id(id))
                .filter(|_| auth_time.is_some() && record.data.get("authTime").and_then(Value::as_i64) == auth_time)
                .map(str::to_string);
            return Ok(match repeated_id {
                Some(user_id) => MigrationOutcome { user_id, moved: false, repeated: true },
                None => MigrationOutcome { user_id: new_id.to_string(), moved: false, repeated: false },
            });
        }

        let moved = legacy.is_some();
        let now = state.clock.now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
        let mut writes = Vec::new();
        if let Some(legacy_doc) = &legacy {
            writes.push(Write::Create {
                path: new_path.clone(),
                data: migrated_settings(&legacy_doc.data, legacy_id, &now),
            });
            writes.push(Write::Delete { path: legacy_path.clone() });
        }
        writes.push(Write::Create {
            path: record_path.clone(),
            data: json!({
                "migratedTo": new_id,
                "migratedAt": now,
                "authTime": auth_time,
                "moved": moved,
            }),
        });
        let preconditions = vec![
            Precondition { path: record_path.clone(), version: None },
            Precondition { path: legacy_path.clone(), version: legacy.as_ref().map(|d| d.version.clone()) },
        ];
        if store.commit(writes, preconditions).await? {
            return Ok(MigrationOutcome { user_id: new_id.to_string(), moved, repeated: false });
        }
    }
    Err(AppError::Store(format!("migration of {legacy_id} lost the race {MIGRATION_ATTEMPTS} times")))
}

/// The document written under the new ID: the old settings without device tokens.
fn migrated_settings(legacy: &Value, legacy_id: &str, now: &str) -> Value {
    let mut settings = legacy.as_object().cloned().unwrap_or_default();
    let tokens = settings.remove("tokens");
    // 1.x had no such flag: "has a token" meant "notifications on".
    let notifications = settings
        .get("notificationsEnabled")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| json!(matches!(&tokens, Some(Value::Array(list)) if !list.is_empty())));
    settings.insert("tokens".to_string(), json!([]));
    settings.insert("notificationsEnabled".to_string(), notifications);
    settings.insert("migratedFrom".to_string(), json!(legacy_id));
    settings.insert("migratedAt".to_string(), json!(now));
    settings.insert("lastUpdated".to_string(), json!(now));
    Value::Object(settings)
}

/// `req.body.userId` as a string. Like `express.json()`: only `application/json`
/// bodies are parsed, an empty body means no user id, and a body that is not a JSON
/// object or array is a 400.
fn requested_user_id(headers: &HeaderMap, body: &[u8]) -> Result<Option<String>, Response> {
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"));
    if !is_json || body.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(parsed @ (Value::Object(_) | Value::Array(_))) => {
            Ok(parsed.get("userId").and_then(Value::as_str).map(str::to_string))
        }
        _ => Err(json_response(StatusCode::BAD_REQUEST, json!({ "error": "Invalid JSON body" }))),
    }
}

async fn post_auth(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let requested = match requested_user_id(&headers, &body) {
        Ok(requested) => requested,
        Err(response) => return response,
    };
    match issue_identity(&state, &headers, requested).await {
        Ok(response_body) => json_response(StatusCode::OK, response_body),
        Err(e) => {
            tracing::error!("Auth error: {e}");
            json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "Failed to generate auth token" }))
        }
    }
}

/// The response body `{ token, userId [, migratedFrom] }`.
async fn issue_identity(state: &AppState, headers: &HeaderMap, requested: Option<String>) -> AppResult<Value> {
    let known_format = requested.as_deref().is_some_and(|id| is_valid_user_id(id) || is_legacy_user_id(id));
    // An invalid or expired token is not an error here: the caller just proves nothing.
    let session = if known_format { authenticate(state, headers).await.ok() } else { None };

    let mut migrated_from = None;
    let user_id = match (session, requested) {
        // The verified uid is the requested id: the caller owns it.
        (Some(session), Some(requested)) if session.uid == requested => {
            if is_valid_user_id(&requested) {
                requested
            } else {
                let result = migrate_legacy_user(state, &requested, &new_user_id(), session.token.auth_time).await?;
                let how = if result.repeated {
                    "repeated request"
                } else if result.moved {
                    "settings moved"
                } else {
                    "no stored settings"
                };
                tracing::info!("🔁 Legacy user {requested} → {} ({how})", result.user_id);
                migrated_from = Some(requested);
                result.user_id
            }
        }
        _ => new_user_id(),
    };

    let token = create_custom_token(state, &user_id)?;
    Ok(match migrated_from {
        Some(legacy) => json!({ "token": token, "userId": user_id, "migratedFrom": legacy }),
        None => json!({ "token": token, "userId": user_id }),
    })
}

/// JSON response with the Express `res.json()` content type.
fn json_response(status: StatusCode, body: Value) -> Response {
    let mut res = (status, Json(body)).into_response();
    res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"));
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::ports::VerifiedToken;
    use crate::state::TestState;
    use crate::store::Store;
    use axum::body::Body;
    use axum::http::Request;
    use base64::Engine as _;
    use chrono::{DateTime, TimeZone, Utc};
    use http_body_util::BodyExt;
    use std::collections::HashMap;
    use std::sync::Arc;
    use tower::ServiceExt;

    const LEGACY: &str = "anonymous-1733212345678";
    const A: &str = "anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f";
    const B: &str = "anon-1c8e7d2f-9b2e-4d4c-8a3f-2b3c4d5e6f70";
    /// Test-only RSA 2048 key (same as in id_token.rs tests).
    const TEST_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----\nMIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQDIrXZqSraFqChH\nfzG+mUqUMXdNeitauvPbWVZGEZomLi6Ha63GJfiX8ov7UG0fZcRzE2Q2pi/7TysX\nNM583Yvf8BQfQ1jGOg2gAwgaowloxoDylGua8gNTc4uNcs48Su/hbVx3bsipOhVO\nOiUGLQfzIK6RX8FXAqexjCyUXff7+n22DDKGOywoeldLD9QQwt5ZQRWykTWuw+aN\nnfa9BJuHbkdJJGFYlQ5BOYfm07fjWmnAMXEjF8iu5RXi84skMr7f88cWV6r8TjvD\nyXNLEG++dIUgwYPvUbHGWGevfPJrUSsGXagPWVYzIZjI5ziF99Sp8723nLRDaHP5\nwEahbj/lAgMBAAECggEAXD9Qxb+ec4Y/Lc6MYV855zFt9BGKyGRUIKrKe98viwmD\nngCjmwhtY/u82UO5RcuUKInrcSunttBHsJ03pjJ5T/GebliZAFZDWSDLouL7Oky1\njc0oQcuqN7xPlDAIGbMg3fFVphko6JGopZMY3ePpWZvWY0EvMP4pc/ZJr9IaYpuL\nU6Z84yOvBEF1vUthouAacCl7I/tsN6YuiUd1aOwtrsesCh1UZhT1x7iPElT0MJZT\nCm4u4jyuvhsE2L/43at0S+qKoILatpDuI6R6upuYq8E88h6jsipcCBUJaKhiakRA\n59mn63Z+XthDgn4EiUJc0FBfWYDmXPI/lLHLXwDr6QKBgQD+bA7j9qWjH6PjX9Pa\nd+gOFmUKz3bdkRSmjA8IuAhqNPn4E6iSfYeT+T1peuqbD2+bp4UlcTLHjPMtJJ+C\nK/G2gg7SlnqTIse5cHsQN5MxIUWK9zrw8to0sQsUFKCLfwNxYDgTGd3AxHB9xRIy\n4hdeCIUrFQhGUYJC6fdNn6bMRwKBgQDJ7BM56i5fYSzXAxGzJkH7Ee5IzjX+bDdl\nzuU52WVNqX4gL01908AIBB6p3DtzSWa4ijmiYmCV+Hp9/3+L1iRLP6K4RraA4rBc\ny4Iz1kT6tNMg827mu2zhwnDikmYoHrS5QdpUJXlTI6+sxvEoURFxdVGvBKyqd2ix\nqC/lRMWkcwKBgFaRN+PS+XruehoUcgYkxF1+uzSZcK1k/uzIPRlPXPWePuts7O+j\nLK1pob6xJwBJmUUSE9iwkoGZcOiMTIXDJARgbmCy+NP1gpWTMxxKfJe75WiqRHDV\ngO9qygU0G4g7WFWMUqgVJgHAFTKGCnIrwZ2qMn19M4qRk0vnRdEwoFVjAoGAOksV\nIdshmBeNwmT4byfUVI9Qo2Qk4laLh7C7LIA+ZrVP3CrLzE+dWLMXxyH1Z8sBBLWi\n/eY4zBL4CfgA8nXX9IFikKCZf4vyLlfyNtTdBSO+7/xXP/VL8cEYpdBt/ZcfxXvl\nc/V9mSrsRI0KggElcAPWmRhYYL4oU2GisiWwiVECgYBlQ16QH72EBqyVVRtPkgBK\nasBJNUtliB26vxvWNfNXSYtlf1/NfwqaQ3OPPAefyFjKJl2najHVINAT6oj/iK/O\nXnhgx4Nx21ZMLZP29jq1NmazPI/OtFlEGVoZH18OJqFRNJJlRHPUGZK1K3zZmlEk\nVWM0U1CZmPgn1USG1fNJkA==\n-----END PRIVATE KEY-----\n";

    fn service_account_json() -> String {
        json!({
            "project_id": "test-project",
            "client_email": "firebase-adminsdk@test-project.iam.gserviceaccount.com",
            "private_key": TEST_KEY_PEM,
        })
        .to_string()
    }

    fn test_state() -> TestState {
        let now: DateTime<Utc> = Utc.with_ymd_and_hms(2026, 12, 17, 8, 0, 0).unwrap();
        let mut raw = HashMap::new();
        raw.insert("FIREBASE_SERVICE_ACCOUNT".to_string(), service_account_json());
        TestState::new(Config::from_map(raw), now)
    }

    /// Registers `uid` as the signed-in session behind a token and returns the header value.
    fn session(t: &TestState, uid: &str, auth_time: Option<i64>) -> String {
        let token = format!("tok-{uid}-{}", auth_time.unwrap_or(0));
        t.verifier.allow_token(
            &token,
            VerifiedToken {
                uid: uid.to_string(),
                auth_time,
                sign_in_provider: Some("anonymous".into()),
                claims: Value::Null,
            },
        );
        format!("Bearer {token}")
    }

    /// POST /auth with a JSON body and an optional Authorization header.
    async fn post_json(state: &AppState, body: &str, authorization: Option<&str>) -> (StatusCode, Value) {
        let app = router().with_state(state.clone());
        let mut req = Request::builder().method("POST").uri("/auth").header(header::CONTENT_TYPE, "application/json");
        if let Some(value) = authorization {
            req = req.header(header::AUTHORIZATION, value);
        }
        let res = app.oneshot(req.body(Body::from(body.to_string())).unwrap()).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    /// Payload of a JWT (no signature check; the signature is checked by the Firebase side).
    fn jwt_claims(token: &str) -> Value {
        let payload = token.split('.').nth(1).expect("jwt payload");
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload).expect("base64url");
        serde_json::from_slice(&bytes).expect("json claims")
    }

    fn assert_custom_token(token: &Value, uid: &str) {
        let token = token.as_str().expect("token string");
        assert_eq!(token.split('.').count(), 3);
        let claims = jwt_claims(token);
        assert_eq!(claims["uid"], uid);
        assert_eq!(claims["aud"], CUSTOM_TOKEN_AUDIENCE);
        assert_eq!(claims["iss"], "firebase-adminsdk@test-project.iam.gserviceaccount.com");
        assert_eq!(claims["exp"].as_i64().unwrap() - claims["iat"].as_i64().unwrap(), CUSTOM_TOKEN_LIFETIME_SECS);
    }

    fn assert_fresh_id(body: &Value) -> String {
        let user_id = body["userId"].as_str().expect("userId").to_string();
        assert!(is_valid_user_id(&user_id), "fresh id {user_id}");
        assert_custom_token(&body["token"], &user_id);
        assert!(body.get("migratedFrom").is_none());
        user_id
    }

    async fn users_with_migrated_from(t: &TestState, legacy: &str) -> usize {
        t.store.dump().iter().filter(|(path, data)| path.starts_with("users/") && data["migratedFrom"] == legacy).count()
    }

    #[tokio::test]
    async fn without_body_a_new_identity_and_its_token() {
        let t = test_state();
        let (status, body) = post_json(&t.state, "{}", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_fresh_id(&body);
        assert_eq!(body.as_object().unwrap().len(), 2, "only token and userId");
    }

    #[tokio::test]
    async fn content_type_and_body_follow_express_json() {
        let t = test_state();
        // Not a JSON content type: the body is ignored, as Express does.
        let app = router().with_state(t.state.clone());
        let req = Request::builder().method("POST").uri("/auth").header(header::CONTENT_TYPE, "text/plain").body(Body::from(format!(r#"{{"userId":"{A}"}}"#))).unwrap();
        let res = app.oneshot(req).await.unwrap();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_ne!(body["userId"], A);
        // Empty body is fine, a malformed JSON body is a 400.
        assert_eq!(post_json(&t.state, "", None).await.0, StatusCode::OK);
        assert_eq!(post_json(&t.state, "{not json", None).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(post_json(&t.state, "\"text\"", None).await.0, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn own_anon_id_with_its_token_gets_a_token_for_it() {
        let t = test_state();
        let auth = session(&t, A, Some(1762500000));
        let (status, body) = post_json(&t.state, &format!(r#"{{"userId":"{A}"}}"#), Some(&auth)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["userId"], A);
        assert_custom_token(&body["token"], A);
        assert!(body.get("migratedFrom").is_none());
    }

    #[tokio::test]
    async fn knowing_a_foreign_anon_id_is_not_enough() {
        let t = test_state();
        let b_auth = session(&t, B, None);
        let forged = "Bearer forged".to_string();
        for auth in [None, Some(b_auth.as_str()), Some(forged.as_str()), Some("Basic x")] {
            let (status, body) = post_json(&t.state, &format!(r#"{{"userId":"{A}"}}"#), auth).await;
            assert_eq!(status, StatusCode::OK);
            let user_id = assert_fresh_id(&body);
            assert_ne!(user_id, A);
        }
    }

    #[tokio::test]
    async fn arbitrary_user_ids_in_the_body_are_never_signed() {
        let t = test_state();
        for body in [r#"{"userId":"admin"}"#, r#"{"userId":"anon-x"}"#, r#"{"userId":"users/../x"}"#, r#"{"userId":42}"#, r#"{"userId":{"a":1}}"#] {
            let (status, response) = post_json(&t.state, body, None).await;
            assert_eq!(status, StatusCode::OK);
            assert_fresh_id(&response);
        }
    }

    #[tokio::test]
    async fn guessed_legacy_id_without_its_owner_moves_nothing() {
        let t = test_state();
        t.store.set(&format!("users/{LEGACY}"), json!({ "tokens": ["fcm-1"], "preferences": { "watchedTimetables": [] } })).await.unwrap();
        let a_auth = session(&t, A, None);
        let body_text = format!(r#"{{"userId":"{LEGACY}"}}"#);
        for auth in [None, Some(a_auth.as_str()), Some("Bearer forged")] {
            let (status, body) = post_json(&t.state, &body_text, auth).await;
            assert_eq!(status, StatusCode::OK);
            let user_id = assert_fresh_id(&body);
            assert!(t.store.get(&format!("users/{user_id}")).await.unwrap().is_none(), "new identity is empty");
        }
        // The owner's session is the only one that may migrate; here it is not presented.
        assert_eq!(t.store.get(&format!("users/{LEGACY}")).await.unwrap().unwrap()["tokens"], json!(["fcm-1"]));
        assert!(t.store.get(&format!("userMigrations/{LEGACY}")).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn legacy_id_with_its_session_moves_settings_but_not_device_tokens() {
        let t = test_state();
        t.store.set(&format!("users/{LEGACY}"), json!({
            "tokens": ["fcm-1"],
            "preferences": { "watchedTimetables": [{ "type": "Class", "id": "ZL", "scheduleType": "Actual" }] },
        })).await.unwrap();
        let auth = session(&t, LEGACY, Some(1762500000));
        let (status, body) = post_json(&t.state, &format!(r#"{{"userId":"{LEGACY}"}}"#), Some(&auth)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["migratedFrom"], LEGACY);
        let new_id = body["userId"].as_str().unwrap().to_string();
        assert!(is_valid_user_id(&new_id));
        assert_custom_token(&body["token"], &new_id);

        assert!(t.store.get(&format!("users/{LEGACY}")).await.unwrap().is_none(), "old document deleted");
        let moved = t.store.get(&format!("users/{new_id}")).await.unwrap().unwrap();
        assert_eq!(moved["preferences"]["watchedTimetables"][0]["id"], "ZL");
        assert_eq!(moved["migratedFrom"], LEGACY);
        assert_eq!(moved["tokens"], json!([]));
        assert_eq!(moved["notificationsEnabled"], true);
        let record = t.store.get(&format!("userMigrations/{LEGACY}")).await.unwrap().unwrap();
        assert_eq!(record["migratedTo"], new_id.as_str());
        assert_eq!(record["moved"], true);
        assert_eq!(record["authTime"], 1762500000);
    }

    #[tokio::test]
    async fn explicit_notifications_flag_is_kept_and_none_defaults_to_off() {
        let t = test_state();
        t.store.set(&format!("users/{LEGACY}"), json!({ "tokens": [], "notificationsEnabled": false })).await.unwrap();
        let auth = session(&t, LEGACY, Some(1762500000));
        let (_, body) = post_json(&t.state, &format!(r#"{{"userId":"{LEGACY}"}}"#), Some(&auth)).await;
        let moved = t.store.get(&format!("users/{}", body["userId"].as_str().unwrap())).await.unwrap().unwrap();
        assert_eq!(moved["notificationsEnabled"], false);
    }

    #[tokio::test]
    async fn repeated_request_of_the_same_session_gets_the_same_id() {
        let t = test_state();
        let old = "anonymous-1733299999001";
        t.store.set(&format!("users/{old}"), json!({
            "tokens": ["fcm-9"],
            "preferences": { "watchedTimetables": [{ "type": "Class", "id": "ZK", "scheduleType": "Actual" }] },
        })).await.unwrap();
        let auth = session(&t, old, Some(1762500000));
        let body_text = format!(r#"{{"userId":"{old}"}}"#);

        let (_, first) = post_json(&t.state, &body_text, Some(&auth)).await;
        // The response got lost: the browser still has the old ID and asks again.
        let (_, again) = post_json(&t.state, &body_text, Some(&auth)).await;
        let (_, third) = post_json(&t.state, &body_text, Some(&auth)).await;

        assert_eq!(again["userId"], first["userId"]);
        assert_eq!(third["userId"], first["userId"]);
        assert_eq!(again["migratedFrom"], old);
        assert_custom_token(&again["token"], first["userId"].as_str().unwrap());
        let new_id = first["userId"].as_str().unwrap();
        let moved = t.store.get(&format!("users/{new_id}")).await.unwrap().unwrap();
        assert_eq!(moved["preferences"]["watchedTimetables"][0]["id"], "ZK");
        assert_eq!(users_with_migrated_from(&t, old).await, 1);
    }

    #[tokio::test]
    async fn failing_token_signature_after_migration_keeps_the_settings_for_the_retry() {
        let t = test_state();
        let old = "anonymous-1733299999002";
        t.store.set(&format!("users/{old}"), json!({
            "tokens": [],
            "preferences": { "watchedTimetables": [{ "type": "Room", "id": "R7", "scheduleType": "Actual" }] },
        })).await.unwrap();
        let auth = session(&t, old, Some(1762500000));
        let body_text = format!(r#"{{"userId":"{old}"}}"#);

        // Same store and verifier, but no service account: the token cannot be signed.
        let mut broken = t.state.clone();
        broken.config = Arc::new(Config::from_map(HashMap::new()));
        assert_eq!(post_json(&broken, &body_text, Some(&auth)).await.0, StatusCode::INTERNAL_SERVER_ERROR);

        let (status, body) = post_json(&t.state, &body_text, Some(&auth)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["migratedFrom"], old);
        let moved = t.store.get(&format!("users/{}", body["userId"].as_str().unwrap())).await.unwrap().unwrap();
        assert_eq!(moved["preferences"]["watchedTimetables"][0]["id"], "R7");
        assert_eq!(moved["notificationsEnabled"], false, "no token before, so notifications stay off");
    }

    #[tokio::test]
    async fn another_session_of_a_migrated_legacy_id_gets_a_fresh_identity() {
        let t = test_state();
        let old = "anonymous-1733299999003";
        t.store.set(&format!("users/{old}"), json!({ "tokens": ["fcm-3"], "preferences": { "watchedTimetables": [] } })).await.unwrap();
        let owner_auth = session(&t, old, Some(1762500100));
        let body_text = format!(r#"{{"userId":"{old}"}}"#);
        let (_, owner) = post_json(&t.state, &body_text, Some(&owner_auth)).await;
        let owner_id = owner["userId"].as_str().unwrap().to_string();

        // Another Firebase session of the same legacy uid, signed in at another time.
        let other_auth = session(&t, old, Some(1762400000));
        let (_, other) = post_json(&t.state, &body_text, Some(&other_auth)).await;
        assert_ne!(other["userId"], owner_id.as_str());
        let other_id = other["userId"].as_str().unwrap().to_string();
        assert!(is_valid_user_id(&other_id));
        assert_custom_token(&other["token"], &other_id);
        assert_eq!(other["migratedFrom"], old, "the caller did prove the legacy uid");
        assert!(t.store.get(&format!("users/{other_id}")).await.unwrap().is_none(), "new identity is empty");
        let record = t.store.get(&format!("userMigrations/{old}")).await.unwrap().unwrap();
        assert_eq!(record["migratedTo"], owner_id.as_str(), "the migration record is not overwritten");
        // Without a proof of the legacy identity nothing is handed out either.
        for auth in [None, Some("Bearer forged")] {
            let (_, body) = post_json(&t.state, &body_text, auth).await;
            assert_ne!(body["userId"], owner_id.as_str());
            assert!(body.get("migratedFrom").is_none());
        }
    }

    #[tokio::test]
    async fn legacy_user_without_stored_settings_gets_the_same_id_on_repeat() {
        let t = test_state();
        let old = "anonymous-1733299999004";
        let auth = session(&t, old, Some(1762500000));
        let body_text = format!(r#"{{"userId":"{old}"}}"#);
        let (_, first) = post_json(&t.state, &body_text, Some(&auth)).await;
        let (_, again) = post_json(&t.state, &body_text, Some(&auth)).await;
        assert_eq!(first["migratedFrom"], old);
        assert_eq!(again["userId"], first["userId"]);
        assert!(t.store.get(&format!("users/{}", first["userId"].as_str().unwrap())).await.unwrap().is_none(), "nothing is created");
    }

    #[tokio::test]
    async fn legacy_id_from_session_without_auth_time_is_not_recognised_on_repeat() {
        // The Node code compares authTime with ===; a missing auth_time never matches.
        let t = test_state();
        let old = "anonymous-1733299999005";
        let auth = session(&t, old, None);
        let body_text = format!(r#"{{"userId":"{old}"}}"#);
        let (_, first) = post_json(&t.state, &body_text, Some(&auth)).await;
        let (_, again) = post_json(&t.state, &body_text, Some(&auth)).await;
        assert_eq!(first["migratedFrom"], old);
        assert_ne!(again["userId"], first["userId"]);
    }
}
