//! Firebase custom tokens: `createCustomToken` of `backend/firebase-admin-init.js`
//! (firebase-admin `auth().createCustomToken(uid)`), the production [`CustomTokens`].
//!
//! With a service account credential the Admin SDK signs the token itself (RS256 with
//! the account's private key) and sends nothing over the network; so does this signer.
//! The key is parsed once, when the signer is built, not on every request.
use crate::error::{AppError, AppResult};
use crate::google_auth::ServiceAccount;
use crate::ports::{Clock, CustomTokens};
use async_trait::async_trait;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::Serialize;
use std::sync::Arc;

/// Audience of every Firebase custom token.
pub const CUSTOM_TOKEN_AUDIENCE: &str =
    "https://identitytoolkit.googleapis.com/google.identity.identitytoolkit.v1.IdentityToolkit";
/// Lifetime of a custom token (one hour, the Admin SDK value).
pub const CUSTOM_TOKEN_LIFETIME_SECS: i64 = 3600;
/// Longest uid the Admin SDK accepts, in UTF-16 code units (JavaScript `length`).
pub const MAX_UID_LENGTH: usize = 128;

/// Claims of the Admin SDK custom token, in its order (no developer claims, no tenant).
#[derive(Serialize)]
struct CustomTokenClaims<'a> {
    aud: &'a str,
    iat: i64,
    exp: i64,
    iss: &'a str,
    sub: &'a str,
    uid: &'a str,
}

/// Signs custom tokens with the service account key. No `Debug`: it holds the key.
pub struct FirebaseCustomTokens {
    client_email: String,
    /// `None` when the PEM in the service account cannot be parsed; every call then fails.
    key: Option<EncodingKey>,
    clock: Arc<dyn Clock>,
}

impl FirebaseCustomTokens {
    pub fn new(account: ServiceAccount, clock: Arc<dyn Clock>) -> Self {
        let key = EncodingKey::from_rsa_pem(account.private_key.as_bytes()).ok();
        Self { client_email: account.client_email, key, clock }
    }

    fn sign(&self, uid: &str) -> AppResult<String> {
        validate_uid(uid)?;
        let key = self
            .key
            .as_ref()
            .ok_or_else(|| AppError::Config("invalid service account private key".to_string()))?;
        let iat = self.clock.now().timestamp();
        let claims = CustomTokenClaims {
            aud: CUSTOM_TOKEN_AUDIENCE,
            iat,
            exp: iat + CUSTOM_TOKEN_LIFETIME_SECS,
            iss: &self.client_email,
            sub: &self.client_email,
            uid,
        };
        jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, key)
            .map_err(|e| AppError::Config(format!("cannot sign custom token: {e}")))
    }
}

/// The Admin SDK check: a non-empty string of at most 128 characters (UTF-16 code units).
fn validate_uid(uid: &str) -> AppResult<()> {
    if uid.is_empty() {
        return Err(AppError::BadRequest("`uid` argument must be a non-empty string uid.".to_string()));
    }
    if uid.encode_utf16().count() > MAX_UID_LENGTH {
        return Err(AppError::BadRequest(
            "`uid` argument must a uid with less than or equal to 128 characters.".to_string(),
        ));
    }
    Ok(())
}

#[async_trait]
impl CustomTokens for FirebaseCustomTokens {
    async fn create_custom_token(&self, uid: &str) -> AppResult<String> {
        self.sign(uid).inspect_err(|e| tracing::error!("Failed to create custom token: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::FixedClock;
    use chrono::{TimeZone, Utc};
    use jsonwebtoken::{DecodingKey, Validation, decode, decode_header};
    use serde_json::Value;

    const EMAIL: &str = "firebase-adminsdk@test-project.iam.gserviceaccount.com";

    // THROW-AWAY TEST KEY. Generated for the tests of this crate only (the same key is in
    // the id_token.rs tests); it belongs to no Google project and grants nothing.
    const TEST_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----\nMIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQDIrXZqSraFqChH\nfzG+mUqUMXdNeitauvPbWVZGEZomLi6Ha63GJfiX8ov7UG0fZcRzE2Q2pi/7TysX\nNM583Yvf8BQfQ1jGOg2gAwgaowloxoDylGua8gNTc4uNcs48Su/hbVx3bsipOhVO\nOiUGLQfzIK6RX8FXAqexjCyUXff7+n22DDKGOywoeldLD9QQwt5ZQRWykTWuw+aN\nnfa9BJuHbkdJJGFYlQ5BOYfm07fjWmnAMXEjF8iu5RXi84skMr7f88cWV6r8TjvD\nyXNLEG++dIUgwYPvUbHGWGevfPJrUSsGXagPWVYzIZjI5ziF99Sp8723nLRDaHP5\nwEahbj/lAgMBAAECggEAXD9Qxb+ec4Y/Lc6MYV855zFt9BGKyGRUIKrKe98viwmD\nngCjmwhtY/u82UO5RcuUKInrcSunttBHsJ03pjJ5T/GebliZAFZDWSDLouL7Oky1\njc0oQcuqN7xPlDAIGbMg3fFVphko6JGopZMY3ePpWZvWY0EvMP4pc/ZJr9IaYpuL\nU6Z84yOvBEF1vUthouAacCl7I/tsN6YuiUd1aOwtrsesCh1UZhT1x7iPElT0MJZT\nCm4u4jyuvhsE2L/43at0S+qKoILatpDuI6R6upuYq8E88h6jsipcCBUJaKhiakRA\n59mn63Z+XthDgn4EiUJc0FBfWYDmXPI/lLHLXwDr6QKBgQD+bA7j9qWjH6PjX9Pa\nd+gOFmUKz3bdkRSmjA8IuAhqNPn4E6iSfYeT+T1peuqbD2+bp4UlcTLHjPMtJJ+C\nK/G2gg7SlnqTIse5cHsQN5MxIUWK9zrw8to0sQsUFKCLfwNxYDgTGd3AxHB9xRIy\n4hdeCIUrFQhGUYJC6fdNn6bMRwKBgQDJ7BM56i5fYSzXAxGzJkH7Ee5IzjX+bDdl\nzuU52WVNqX4gL01908AIBB6p3DtzSWa4ijmiYmCV+Hp9/3+L1iRLP6K4RraA4rBc\ny4Iz1kT6tNMg827mu2zhwnDikmYoHrS5QdpUJXlTI6+sxvEoURFxdVGvBKyqd2ix\nqC/lRMWkcwKBgFaRN+PS+XruehoUcgYkxF1+uzSZcK1k/uzIPRlPXPWePuts7O+j\nLK1pob6xJwBJmUUSE9iwkoGZcOiMTIXDJARgbmCy+NP1gpWTMxxKfJe75WiqRHDV\ngO9qygU0G4g7WFWMUqgVJgHAFTKGCnIrwZ2qMn19M4qRk0vnRdEwoFVjAoGAOksV\nIdshmBeNwmT4byfUVI9Qo2Qk4laLh7C7LIA+ZrVP3CrLzE+dWLMXxyH1Z8sBBLWi\n/eY4zBL4CfgA8nXX9IFikKCZf4vyLlfyNtTdBSO+7/xXP/VL8cEYpdBt/ZcfxXvl\nc/V9mSrsRI0KggElcAPWmRhYYL4oU2GisiWwiVECgYBlQ16QH72EBqyVVRtPkgBK\nasBJNUtliB26vxvWNfNXSYtlf1/NfwqaQ3OPPAefyFjKJl2najHVINAT6oj/iK/O\nXnhgx4Nx21ZMLZP29jq1NmazPI/OtFlEGVoZH18OJqFRNJJlRHPUGZK1K3zZmlEk\nVWM0U1CZmPgn1USG1fNJkA==\n-----END PRIVATE KEY-----\n";
    /// Modulus of `TEST_KEY_PEM` (base64url, no padding); the exponent is `AQAB`.
    const TEST_KEY_MODULUS: &str = "yK12akq2hagoR38xvplKlDF3TXorWrrz21lWRhGaJi4uh2utxiX4l_KL-1BtH2XEcxNkNqYv-08rFzTOfN2L3_AUH0NYxjoNoAMIGqMJaMaA8pRrmvIDU3OLjXLOPErv4W1cd27IqToVTjolBi0H8yCukV_BVwKnsYwslF33-_p9tgwyhjssKHpXSw_UEMLeWUEVspE1rsPmjZ32vQSbh25HSSRhWJUOQTmH5tO341ppwDFxIxfIruUV4vOLJDK-3_PHFleq_E47w8lzSxBvvnSFIMGD71Gxxlhnr3zya1ErBl2oD1lWMyGYyOc4hffUqfO9t5y0Q2hz-cBGoW4_5Q";

    fn account(private_key: &str) -> ServiceAccount {
        ServiceAccount {
            project_id: "test-project".to_string(),
            client_email: EMAIL.to_string(),
            private_key: private_key.to_string(),
            token_uri: "https://oauth2.googleapis.com/token".to_string(),
        }
    }

    fn signer(clock: Arc<FixedClock>) -> FirebaseCustomTokens {
        FirebaseCustomTokens::new(account(TEST_KEY_PEM), clock)
    }

    fn clock_at(secs: i64) -> Arc<FixedClock> {
        Arc::new(FixedClock::new(Utc.timestamp_opt(secs, 0).single().expect("valid time")))
    }

    /// Claims of `token` after checking its RS256 signature with the test key's public part.
    fn verified_claims(token: &str) -> Value {
        let key = DecodingKey::from_rsa_components(TEST_KEY_MODULUS, "AQAB").expect("public key");
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_audience(&[CUSTOM_TOKEN_AUDIENCE]);
        validation.set_issuer(&[EMAIL]);
        // The pinned clock is not the real time; exp is checked by hand below.
        validation.validate_exp = false;
        decode::<Value>(token, &key, &validation).expect("valid signature and claims").claims
    }

    #[tokio::test]
    async fn signs_the_claims_of_the_admin_sdk_with_rs256() {
        let iat = 1_797_000_000;
        let tokens = signer(clock_at(iat));
        let uid = "anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f";
        let token = tokens.create_custom_token(uid).await.expect("token");

        let header = decode_header(&token).expect("header");
        assert_eq!(header.alg, Algorithm::RS256);
        assert_eq!(header.typ.as_deref(), Some("JWT"));
        assert_eq!(header.kid, None);

        let claims = verified_claims(&token);
        let mut names: Vec<&str> = claims.as_object().expect("object").keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, ["aud", "exp", "iat", "iss", "sub", "uid"]);
        assert_eq!(claims["aud"], CUSTOM_TOKEN_AUDIENCE);
        assert_eq!(claims["iss"], EMAIL);
        assert_eq!(claims["sub"], EMAIL);
        assert_eq!(claims["uid"], uid);
        assert_eq!(claims["iat"], iat);
        assert_eq!(claims["exp"], iat + CUSTOM_TOKEN_LIFETIME_SECS);
    }

    #[tokio::test]
    async fn iat_follows_the_clock() {
        let clock = clock_at(1_797_000_000);
        let tokens = signer(clock.clone());
        let first = verified_claims(&tokens.create_custom_token("u").await.expect("token"));
        clock.set(Utc.timestamp_opt(1_797_000_500, 0).single().expect("valid time"));
        let later = verified_claims(&tokens.create_custom_token("u").await.expect("token"));
        assert_eq!(first["iat"], 1_797_000_000);
        assert_eq!(later["iat"], 1_797_000_500);
        assert_eq!(later["exp"], 1_797_000_500 + CUSTOM_TOKEN_LIFETIME_SECS);
    }

    #[tokio::test]
    async fn uid_must_be_non_empty_and_at_most_128_utf16_units() {
        let tokens = signer(clock_at(1_797_000_000));
        assert!(matches!(tokens.create_custom_token("").await, Err(AppError::BadRequest(_))));
        assert!(tokens.create_custom_token(&"a".repeat(128)).await.is_ok());
        assert!(matches!(tokens.create_custom_token(&"a".repeat(129)).await, Err(AppError::BadRequest(_))));
        // JavaScript counts UTF-16 code units, not bytes and not chars.
        assert!(tokens.create_custom_token(&"€".repeat(128)).await.is_ok(), "384 bytes, 128 units");
        assert!(
            matches!(tokens.create_custom_token(&"😀".repeat(65)).await, Err(AppError::BadRequest(_))),
            "65 chars, 130 units"
        );
    }

    #[tokio::test]
    async fn unusable_key_is_a_config_error_on_every_call() {
        let tokens = FirebaseCustomTokens::new(account("-----BEGIN PRIVATE KEY-----\nnot-a-key\n-----END PRIVATE KEY-----\n"), clock_at(0));
        for _ in 0..2 {
            match tokens.create_custom_token("anon-x").await {
                Err(AppError::Config(message)) => assert!(!message.contains("not-a-key"), "{message}"),
                other => panic!("expected a configuration error, got {other:?}"),
            }
        }
    }
}
