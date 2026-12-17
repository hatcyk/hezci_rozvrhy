//! Backup and restore of the `users` collection, before the 2.0 release
//! (scripts/backup-users.js).
//!
//! The 1.x -> 2.0 migration copies users/{anonymous-...} to users/{anon-...} and
//! deletes the old document (routes/auth.js). Without a copy taken beforehand that
//! cannot be undone.
//!
//!   backup-users export <file.json>
//!   backup-users restore <file.json>          # dry run: counts only
//!   backup-users restore <file.json> --yes    # writes missing documents
//!
//! The file holds device tokens: it is created with mode 0600, keep it outside the
//! repository and delete it once the rollback window is over. Export never overwrites
//! an existing file. Restore only creates documents that do not exist (it never
//! overwrites a user who has changed settings since); timestamps survive the round trip.
use chrono::{DateTime, SecondsFormat, Utc};
use lepsi_rozvrh_server::bootstrap;
use lepsi_rozvrh_server::error::{AppError, AppResult};
use lepsi_rozvrh_server::state::AppState;
use lepsi_rozvrh_server::store::{Query, Store, as_ts, ts};
use serde_json::{Map, Value, json};
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

const COLLECTION: &str = "users";
const FORMAT: &str = "lepsi-rozvrh/users-backup@1";
/// Key of a timestamp in the backup file (the store's `$timestamp` is not used there).
const TS_KEY: &str = "__timestamp__";
/// Documents per `get_many` call (Firestore `getAll` chunk size of the Node script).
const CHUNK: usize = 300;
const USAGE: &str = "Použití: node scripts/backup-users.js export|restore <soubor.json> [--yes]";

/// Counts of a restore, as the Node script returns them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RestoreResult {
    pub total: usize,
    pub missing: usize,
    pub created: usize,
    pub existing: usize,
}

fn fail(message: &str) -> AppError {
    AppError::Other(anyhow::anyhow!("{message}"))
}

/// `Date.toISOString()`: milliseconds and `Z`.
fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// JavaScript `String(value)` for the values shown in the messages.
fn js_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Firestore timestamps (the store's `$timestamp`) become `{"__timestamp__": iso}`.
fn encode_value(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(encode_value).collect()),
        Value::Object(map) => match as_ts(value) {
            Some(at) if map.len() == 1 => json!({ TS_KEY: iso(at) }),
            _ => Value::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), encode_value(v)))
                    .collect(),
            ),
        },
        other => other.clone(),
    }
}

/// The inverse of `encode_value`: `{"__timestamp__": iso}` becomes a store timestamp.
fn decode_value(value: &Value) -> AppResult<Value> {
    match value {
        Value::Array(items) => items
            .iter()
            .map(decode_value)
            .collect::<AppResult<Vec<_>>>()
            .map(Value::Array),
        Value::Object(map) => {
            if let (1, Some(raw)) = (map.len(), map.get(TS_KEY)) {
                let at = raw
                    .as_str()
                    .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                    .ok_or_else(|| fail("Invalid time value"))?;
                return Ok(ts(at.with_timezone(&Utc)));
            }
            let mut out = Map::new();
            for (k, v) in map {
                out.insert(k.clone(), decode_value(v)?);
            }
            Ok(Value::Object(out))
        }
        other => Ok(other.clone()),
    }
}

/// Every users document in one query (the backup holds all of them in memory anyway,
/// and the store has no document-id cursor for paging).
pub async fn export_users(store: &dyn Store, now: DateTime<Utc>) -> AppResult<Value> {
    let docs = store.list(COLLECTION, Query::new()).await?;
    let mut out = Map::new();
    for doc in &docs {
        out.insert(doc.id.clone(), encode_value(&doc.data));
    }
    Ok(json!({
        "format": FORMAT,
        "collection": COLLECTION,
        "exportedAt": iso(now),
        "count": out.len(),
        "docs": out,
    }))
}

/// Checks the header and returns the (id, document) pairs of a backup.
fn parse_backup(backup: &Value) -> AppResult<Vec<(String, &Value)>> {
    let well_formed = backup.get("format").and_then(Value::as_str) == Some(FORMAT)
        && backup.get("collection").and_then(Value::as_str) == Some(COLLECTION);
    // Node: `typeof docs === 'object'`, which accepts arrays too (their ids are the indexes).
    let entries: Vec<(String, &Value)> = match backup.get("docs") {
        Some(Value::Object(map)) if well_formed => {
            map.iter().map(|(k, v)| (k.clone(), v)).collect()
        }
        Some(Value::Array(items)) if well_formed => items
            .iter()
            .enumerate()
            .map(|(i, v)| (i.to_string(), v))
            .collect(),
        _ => return Err(fail(&format!("Soubor není záloha {FORMAT}"))),
    };
    if backup.get("count").and_then(Value::as_f64) != Some(entries.len() as f64) {
        let shown = backup
            .get("count")
            .map_or_else(|| "undefined".to_string(), js_string);
        return Err(fail(&format!(
            "Záloha je neúplná: {} dokumentů, hlavička uvádí {shown}",
            entries.len()
        )));
    }
    if entries
        .iter()
        .any(|(id, _)| id.is_empty() || id.contains('/'))
    {
        return Err(fail("Invalid document reference"));
    }
    Ok(entries)
}

fn doc_path(id: &str) -> String {
    format!("{COLLECTION}/{id}")
}

/// Puts back the documents that are missing now. `write: false` only counts.
/// Existing documents are never touched.
pub async fn restore_users(
    store: &dyn Store,
    backup: &Value,
    write: bool,
) -> AppResult<RestoreResult> {
    let entries = parse_backup(backup)?;
    let mut result = RestoreResult {
        total: entries.len(),
        ..Default::default()
    };
    for chunk in entries.chunks(CHUNK) {
        let paths: Vec<String> = chunk.iter().map(|(id, _)| doc_path(id)).collect();
        let snaps = store.get_many(&paths).await?;
        for ((id, data), snap) in chunk.iter().zip(snaps) {
            if snap.is_some() {
                result.existing += 1;
                continue;
            }
            result.missing += 1;
            if !write {
                continue;
            }
            // `create` is false when the app wrote the document in the meantime: keep it.
            if store.create(&doc_path(id), decode_value(data)?).await? {
                result.created += 1;
            } else {
                result.existing += 1;
            }
        }
    }
    Ok(result)
}

/// Resolves like Node's `path.resolve`: absolute, with `.` and `..` removed.
fn resolve(file: &str) -> std::io::Result<PathBuf> {
    let mut out = PathBuf::new();
    for component in std::path::absolute(file)?.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    Ok(out)
}

/// The message Node prints for a failed file operation (`error.message`).
fn io_message(error: &std::io::Error, target: &Path) -> String {
    match error.kind() {
        ErrorKind::NotFound => format!(
            "ENOENT: no such file or directory, open '{}'",
            target.display()
        ),
        ErrorKind::AlreadyExists => {
            format!("EEXIST: file already exists, open '{}'", target.display())
        }
        _ => error.to_string(),
    }
}

/// Creates the file with mode 0600 and fails if it exists (Node flag `wx`).
fn write_backup(target: &Path, backup: &Value) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(backup).map_err(std::io::Error::other)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(target)?;
    file.write_all(&bytes)
}

/// Exit code 2 with the usage text when the arguments are not `export|restore <file>`.
fn usage_error(args: &[String]) -> Option<i32> {
    let command = args.first().map_or("", String::as_str);
    let file = args.get(1).map_or("", String::as_str);
    if matches!(command, "export" | "restore") && !file.is_empty() {
        return None;
    }
    eprintln!("{USAGE}");
    Some(2)
}

/// The whole script after the state exists: `args` are the command-line arguments
/// without the program name. Returns the exit code.
pub async fn run_with(state: &AppState, args: &[String]) -> i32 {
    if let Some(code) = usage_error(args) {
        return code;
    }
    let command = args[0].as_str();
    let target = match resolve(&args[1]) {
        Ok(path) => path,
        Err(error) => {
            eprintln!("❌ Záloha users selhala: {error}");
            return 1;
        }
    };

    if command == "export" {
        if target.exists() {
            eprintln!("❌ {} už existuje, zálohu nepřepíšu.", target.display());
            return 1;
        }
        let backup = match export_users(state.store.as_ref(), state.clock.now()).await {
            Ok(backup) => backup,
            Err(error) => {
                eprintln!("❌ Záloha users selhala: {error}");
                return 1;
            }
        };
        if let Err(error) = write_backup(&target, &backup) {
            eprintln!("❌ Záloha users selhala: {}", io_message(&error, &target));
            return 1;
        }
        println!(
            "✅ Záloha {} dokumentů {COLLECTION} → {}",
            js_string(&backup["count"]),
            target.display()
        );
        println!(
            "   Obsahuje tokeny zařízení: nenechávej ji v repozitáři a po skončení okna pro návrat ji smaž."
        );
        return 0;
    }

    let text = match std::fs::read(&target) {
        // Node decodes the file as UTF-8 with replacement characters.
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) => {
            eprintln!("❌ Záloha users selhala: {}", io_message(&error, &target));
            return 1;
        }
    };
    let backup: Value = match serde_json::from_str(&text) {
        Ok(backup) => backup,
        Err(error) => {
            eprintln!("❌ Záloha users selhala: {error}");
            return 1;
        }
    };
    let write = args.get(2).map(String::as_str) == Some("--yes");
    let result = match restore_users(state.store.as_ref(), &backup, write).await {
        Ok(result) => result,
        Err(error) => {
            eprintln!("❌ Záloha users selhala: {error}");
            return 1;
        }
    };
    let exported_at = backup
        .get("exportedAt")
        .map_or_else(|| "undefined".to_string(), js_string);
    println!(
        "Záloha z {exported_at}: {} dokumentů, {} existuje, {} chybí.",
        result.total, result.existing, result.missing
    );
    if write {
        println!(
            "✅ Obnoveno {} chybějících dokumentů (existující beze změny).",
            result.created
        );
    } else {
        println!("Nic se nezapsalo. Chybějící dokumenty obnovíš s --yes.");
    }
    0
}

async fn run() -> i32 {
    let config = bootstrap::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = usage_error(&args) {
        return code;
    }
    let state = match bootstrap::state_from_env(config).await {
        Ok(state) => state,
        Err(error) => {
            eprintln!("❌ Záloha users selhala: {error}");
            return 1;
        }
    };
    run_with(&state, &args).await
}

#[tokio::main]
async fn main() {
    std::process::exit(run().await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use lepsi_rozvrh_server::config::Config;
    use lepsi_rozvrh_server::ports::Clock;
    use lepsi_rozvrh_server::state::TestState;
    use std::os::unix::fs::PermissionsExt;

    fn test_state() -> TestState {
        TestState::new(
            Config::default(),
            Utc.with_ymd_and_hms(2026, 11, 20, 18, 0, 0).unwrap(),
        )
    }

    fn legacy_user() -> Value {
        json!({
            "tokens": ["device-token-1"],
            "watchedTimetables": [{
                "type": "Class", "id": "C2A", "schedule": "Actual",
                "preferences": { "changes": { "substitution": true } }
            }],
            "notificationsEnabled": true,
            "createdAt": ts(Utc.with_ymd_and_hms(2025, 9, 1, 7, 0, 0).unwrap()),
        })
    }

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[tokio::test]
    async fn export_then_restore_brings_back_a_deleted_document_timestamps_included() {
        let source = test_state();
        source
            .store
            .set("users/anonymous-1700000000000", legacy_user())
            .await
            .unwrap();
        source
            .store
            .set("users/anon-1111", json!({ "tokens": [] }))
            .await
            .unwrap();
        let backup = export_users(source.store.as_ref(), source.clock.now())
            .await
            .unwrap();
        // Through the JSON text, as the file holds it.
        let backup: Value = serde_json::from_str(&serde_json::to_string(&backup).unwrap()).unwrap();

        assert_eq!(backup["format"], FORMAT);
        assert_eq!(backup["count"], 2);
        assert_eq!(backup["exportedAt"], "2026-11-20T18:00:00.000Z");
        assert_eq!(
            backup["docs"]["anonymous-1700000000000"]["createdAt"],
            json!({ TS_KEY: "2025-09-01T07:00:00.000Z" })
        );

        // After the release: the legacy document is gone, the migrated one exists.
        let after = test_state();
        after
            .store
            .set("users/anon-1111", json!({ "tokens": ["changed-since"] }))
            .await
            .unwrap();
        let result = restore_users(after.store.as_ref(), &backup, true)
            .await
            .unwrap();

        assert_eq!(
            result,
            RestoreResult {
                total: 2,
                missing: 1,
                created: 1,
                existing: 1
            }
        );
        let restored = after
            .store
            .get("users/anonymous-1700000000000")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            restored["createdAt"],
            ts(Utc.with_ymd_and_hms(2025, 9, 1, 7, 0, 0).unwrap())
        );
        assert_eq!(
            restored["watchedTimetables"],
            legacy_user()["watchedTimetables"]
        );
        // A document that exists is never overwritten.
        assert_eq!(
            after.store.get("users/anon-1111").await.unwrap(),
            Some(json!({ "tokens": ["changed-since"] }))
        );
    }

    #[tokio::test]
    async fn restore_without_yes_only_counts() {
        let source = test_state();
        source
            .store
            .set("users/anonymous-1", legacy_user())
            .await
            .unwrap();
        let backup = export_users(source.store.as_ref(), source.clock.now())
            .await
            .unwrap();
        let empty = test_state();
        let result = restore_users(empty.store.as_ref(), &backup, false)
            .await
            .unwrap();
        assert_eq!(
            result,
            RestoreResult {
                total: 1,
                missing: 1,
                created: 0,
                existing: 0
            }
        );
        assert!(empty.store.dump().is_empty());
    }

    #[tokio::test]
    async fn restore_refuses_a_file_that_is_not_a_complete_users_backup() {
        let state = test_state();
        let error = restore_users(state.store.as_ref(), &json!({ "docs": {} }), false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("není záloha"), "{error}");

        let source = test_state();
        source.store.set("users/a", json!({})).await.unwrap();
        source.store.set("users/b", json!({})).await.unwrap();
        let mut backup = export_users(source.store.as_ref(), source.clock.now())
            .await
            .unwrap();
        backup["docs"].as_object_mut().unwrap().remove("b");
        let error = restore_users(state.store.as_ref(), &backup, true)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("neúplná"), "{error}");
        assert!(state.store.dump().is_empty());
    }

    #[tokio::test]
    async fn usage_errors_exit_with_2() {
        let state = test_state();
        for case in [
            vec![],
            args(&["export"]),
            args(&["copy", "x.json"]),
            args(&["export", ""]),
        ] {
            assert_eq!(run_with(&state.state, &case).await, 2, "{case:?}");
        }
    }

    #[tokio::test]
    async fn export_writes_a_private_file_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("zaloha.json");
        let source = test_state();
        source
            .store
            .set("users/anon-1", legacy_user())
            .await
            .unwrap();
        let file_arg = file.to_str().unwrap();

        assert_eq!(
            run_with(&source.state, &args(&["export", file_arg])).await,
            0
        );
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(written["count"], 1);
        assert_eq!(
            written["docs"]["anon-1"]["createdAt"],
            json!({ TS_KEY: "2025-09-01T07:00:00.000Z" })
        );

        std::fs::write(&file, "puvodni").unwrap();
        assert_eq!(
            run_with(&source.state, &args(&["export", file_arg])).await,
            1
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "puvodni");
    }

    #[tokio::test]
    async fn restore_dry_run_writes_nothing_and_only_the_exact_flag_writes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("zaloha.json");
        let file_arg = file.to_str().unwrap().to_string();
        let source = test_state();
        source
            .store
            .set("users/anon-1", legacy_user())
            .await
            .unwrap();
        assert_eq!(
            run_with(&source.state, &args(&["export", &file_arg])).await,
            0
        );

        let target = test_state();
        assert_eq!(
            run_with(&target.state, &args(&["restore", &file_arg])).await,
            0
        );
        assert_eq!(
            run_with(&target.state, &args(&["restore", &file_arg, "--no"])).await,
            0
        );
        assert!(target.store.dump().is_empty());

        assert_eq!(
            run_with(&target.state, &args(&["restore", &file_arg, "--yes"])).await,
            0
        );
        let restored = target.store.get("users/anon-1").await.unwrap().unwrap();
        assert_eq!(
            restored["createdAt"],
            ts(Utc.with_ymd_and_hms(2025, 9, 1, 7, 0, 0).unwrap())
        );
    }

    #[tokio::test]
    async fn restore_reports_missing_and_invalid_files_with_exit_1() {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state();
        let missing = dir.path().join("neexistuje.json");
        assert_eq!(
            run_with(&state.state, &args(&["restore", missing.to_str().unwrap()])).await,
            1
        );

        let garbage = dir.path().join("garbage.json");
        std::fs::write(&garbage, "{ tohle neni json").unwrap();
        assert_eq!(
            run_with(&state.state, &args(&["restore", garbage.to_str().unwrap()])).await,
            1
        );

        let other = dir.path().join("other.json");
        std::fs::write(&other, r#"{"format":"jiny","docs":{}}"#).unwrap();
        assert_eq!(
            run_with(
                &state.state,
                &args(&["restore", other.to_str().unwrap(), "--yes"])
            )
            .await,
            1
        );
        assert!(state.store.dump().is_empty());
    }

    #[test]
    fn timestamps_round_trip_through_the_backup_encoding() {
        let stored = ts(Utc.with_ymd_and_hms(2025, 9, 1, 7, 0, 0).unwrap());
        let encoded = encode_value(&json!({ "a": [stored.clone()], "b": 1 }));
        assert_eq!(
            encoded,
            json!({ "a": [{ TS_KEY: "2025-09-01T07:00:00.000Z" }], "b": 1 })
        );
        assert_eq!(
            decode_value(&encoded).unwrap(),
            json!({ "a": [stored], "b": 1 })
        );
        assert!(decode_value(&json!({ TS_KEY: "neni datum" })).is_err());
    }

    #[test]
    fn resolve_removes_dot_segments() {
        let resolved = resolve("/tmp/x/./y/../z.json").unwrap();
        assert_eq!(resolved, PathBuf::from("/tmp/x/z.json"));
    }
}
