//! One-off copy of the data from Firestore into the SQLite file (STORAGE.md, "Moving the data").
//!
//!   import_firestore [--dry-run] [--only a,b,c] [--force]
//!
//! Firestore is only read; the SQLite file (`DATABASE_PATH`) is written. Stop the server first.
//! Without `--force` the copy refuses to write when the database already holds users. `--dry-run`
//! reads and counts, writes nothing, does not need `--force` and does not open the SQLite file.
//!
//! Exit code: 0 when the copy (or the dry run) finished, 2 for a usage error or a refusal,
//! 1 when the copy failed.

use lepsi_rozvrh_server::bootstrap::{self, DATABASE_PATH_VAR, DEFAULT_DATABASE_PATH};
use lepsi_rozvrh_server::config::Config;
use lepsi_rozvrh_server::error::{AppError, AppResult};
use lepsi_rozvrh_server::firestore_rest::FirestoreRest;
use lepsi_rozvrh_server::google_auth::{GoogleAuth, load_service_account};
use lepsi_rozvrh_server::http_client::ReqwestHttp;
use lepsi_rozvrh_server::ports::{AccessTokens, Clock, HttpFetch, SystemClock};
use lepsi_rozvrh_server::store::{MemoryStore, Query, Store};
use lepsi_rozvrh_server::store_copy::{self, COLLECTIONS, CopyReport};
use std::path::PathBuf;
use std::sync::Arc;

const USERS: &str = "users";
const USAGE: &str = "Usage: import_firestore [--dry-run] [--only a,b,c] [--force]
  --dry-run   read and count the documents of Firestore, write nothing
  --only      copy only these collections (comma-separated; default: all of them)
  --force     write even when the database already holds users
Stop the server before the import. DATABASE_PATH sets the SQLite file (default data/lepsi-rozvrh.db).";

/// What the arguments ask for. `help` is set by `--help`, which ignores the other arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    pub dry_run: bool,
    pub force: bool,
    /// The collections to copy; `None` = all of `COLLECTIONS`.
    pub only: Option<Vec<String>>,
    pub help: bool,
}

/// Reads the command-line arguments (without the program name).
pub fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--help" => return Ok(Options { help: true, ..Options::default() }),
            "--dry-run" => options.dry_run = true,
            "--force" => options.force = true,
            "--only" => {
                let value = iter
                    .next()
                    .filter(|value| !value.starts_with("--"))
                    .ok_or_else(|| "--only needs a list of collections".to_string())?;
                options.only = Some(parse_only(value)?);
            }
            other => match other.strip_prefix("--only=") {
                Some(value) => options.only = Some(parse_only(value)?),
                None => return Err(format!("unknown argument: {other}")),
            },
        }
    }
    Ok(options)
}

/// `a, b,,c ` -> `["a", "b", "c"]`: items are trimmed, empty items skipped, repeats dropped.
fn parse_only(list: &str) -> Result<Vec<String>, String> {
    let mut names: Vec<String> = Vec::new();
    for item in list.split(',').map(str::trim).filter(|item| !item.is_empty()) {
        if !names.iter().any(|name| name == item) {
            names.push(item.to_string());
        }
    }
    if names.is_empty() {
        return Err("--only needs at least one collection name".into());
    }
    Ok(names)
}

/// Why `run_copy` did not copy: a refusal (exit 2) or a failure (exit 1).
#[derive(Debug)]
pub enum CopyFailure {
    Refused(String),
    Failed(AppError),
}

/// The copy itself, without printing: the refusal check, then `store_copy::copy_collections`.
pub async fn run_copy(source: &dyn Store, target: &dyn Store, options: &Options) -> Result<CopyReport, CopyFailure> {
    if !options.dry_run && !options.force {
        let users = target.count(USERS, Query::new()).await.map_err(CopyFailure::Failed)?;
        if users > 0 {
            return Err(CopyFailure::Refused(
                "the database already has users; stop the server and pass --force to overwrite".into(),
            ));
        }
    }
    let collections: Vec<String> =
        options.only.clone().unwrap_or_else(|| COLLECTIONS.iter().map(|name| name.to_string()).collect());
    store_copy::copy_collections(source, target, &collections, options.dry_run).await.map_err(CopyFailure::Failed)
}

/// The whole run against given stores: prints one line per collection and the total, and
/// returns the exit code.
pub async fn run_with(source: &dyn Store, target: &dyn Store, options: &Options) -> i32 {
    match run_copy(source, target, options).await {
        Ok(report) => {
            let (mut read, mut written) = (0, 0);
            for copy in &report.collections {
                println!("{}: read {}, written {}", copy.collection, copy.read, copy.written);
                read += copy.read;
                written += copy.written;
            }
            let dry = if options.dry_run { " (dry run, nothing written)" } else { "" };
            println!("Total: read {read}, written {written}{dry}");
            0
        }
        Err(CopyFailure::Refused(message)) => {
            eprintln!("import_firestore: {message}");
            2
        }
        Err(CopyFailure::Failed(error)) => {
            eprintln!("import_firestore failed: {error}");
            if !options.dry_run {
                eprintln!("Part of the data may already be in the database; after fixing the cause, run it again with --force.");
            }
            1
        }
    }
}

/// The source: Firestore with the service account of the environment (as `production_state`).
fn firestore_source(config: &Config) -> AppResult<FirestoreRest> {
    let http: Arc<dyn HttpFetch> = Arc::new(ReqwestHttp::new()?);
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let account = load_service_account(config)?;
    let tokens: Arc<dyn AccessTokens> = Arc::new(GoogleAuth::new(account, http.clone(), clock));
    Ok(FirestoreRest::new(http, tokens))
}

async fn run() -> i32 {
    let config = bootstrap::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let options = match parse_args(&args) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("import_firestore: {message}\n{USAGE}");
            return 2;
        }
    };
    if options.help {
        println!("{USAGE}");
        return 0;
    }
    if bootstrap::is_dev_backend(&config) {
        eprintln!("import_firestore: DEV_FAKE_BACKEND=1 is set; the import reads the real Firestore. Unset it.");
        return 2;
    }
    let source = match firestore_source(&config) {
        Ok(source) => source,
        Err(error) => {
            eprintln!("import_firestore failed: {error}");
            return 1;
        }
    };
    if options.dry_run {
        // Nothing is written, so the SQLite file is not opened: an empty memory store stands in.
        return run_with(&source, &MemoryStore::new(), &options).await;
    }
    let path = config
        .var(DATABASE_PATH_VAR)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DATABASE_PATH));
    let target = match bootstrap::open_sqlite(&path) {
        Ok(target) => target,
        Err(error) => {
            eprintln!("import_firestore failed: {error}");
            return 1;
        }
    };
    run_with(&source, target.as_ref(), &options).await
}

#[tokio::main]
async fn main() {
    std::process::exit(run().await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn only(names: &[&str]) -> Option<Vec<String>> {
        Some(names.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn no_arguments_copy_everything() {
        assert_eq!(parse_args(&args(&[])).unwrap(), Options::default());
    }

    #[test]
    fn every_flag() {
        assert_eq!(parse_args(&args(&["--dry-run"])).unwrap(), Options { dry_run: true, ..Options::default() });
        assert_eq!(parse_args(&args(&["--force"])).unwrap(), Options { force: true, ..Options::default() });
        assert_eq!(
            parse_args(&args(&["--dry-run", "--force", "--only", "users,runs"])).unwrap(),
            Options { dry_run: true, force: true, only: only(&["users", "runs"]), help: false }
        );
        assert_eq!(parse_args(&args(&["--only=runs"])).unwrap().only, only(&["runs"]));
        // repeated flags are fine
        assert_eq!(parse_args(&args(&["--force", "--force"])).unwrap(), Options { force: true, ..Options::default() });
    }

    #[test]
    fn only_trims_skips_empty_items_and_drops_repeats() {
        let parsed = |list: &str| parse_args(&args(&["--only", list])).unwrap().only;
        assert_eq!(parsed(" users , runs "), only(&["users", "runs"]));
        assert_eq!(parsed("users,,runs,"), only(&["users", "runs"]));
        assert_eq!(parsed(",users,"), only(&["users"]));
        assert_eq!(parsed("runs,users,runs"), only(&["runs", "users"]));
        assert_eq!(parsed("no_such_collection"), only(&["no_such_collection"]));
        assert!(parse_args(&args(&["--only", " users", "--force"])).unwrap().force);
    }

    #[test]
    fn only_without_a_name_is_an_error() {
        for list in ["", " ", ",", " , ,"] {
            assert!(parse_args(&args(&["--only", list])).is_err(), "{list:?}");
            assert!(parse_args(&args(&[&format!("--only={list}")])).is_err(), "{list:?}");
        }
        assert!(parse_args(&args(&["--only"])).is_err());
        assert!(parse_args(&args(&["--only", "--force"])).is_err());
    }

    #[test]
    fn unknown_and_positional_arguments_are_errors() {
        for bad in ["--bogus", "--dry_run", "--dry-run=1", "users", "-f", "--only-runs"] {
            let error = parse_args(&args(&[bad])).unwrap_err();
            assert!(error.contains(bad), "{error}");
        }
        assert!(parse_args(&args(&["--bogus", "--help"])).is_err());
    }

    #[test]
    fn help_ends_the_parsing_with_success() {
        let options = parse_args(&args(&["--force", "--help", "anything-after"])).unwrap();
        assert!(options.help);
        assert!(parse_args(&args(&["--help"])).unwrap().help);
        assert!(USAGE.contains("--dry-run") && USAGE.contains("--only") && USAGE.contains("--force"));
    }

    async fn source_with_users() -> MemoryStore {
        let source = MemoryStore::new();
        source.set("users/anon-1", json!({ "tokens": ["fcm-1"] })).await.unwrap();
        source.set("runs/r-1", json!({ "ok": true })).await.unwrap();
        source
    }

    #[tokio::test]
    async fn refuses_without_force_when_the_target_has_a_user() {
        let source = source_with_users().await;
        let target = MemoryStore::new();
        target.set("users/anon-existing", json!({ "tokens": [] })).await.unwrap();
        let before = target.dump();
        let result = run_copy(&source, &target, &Options::default()).await;
        assert!(matches!(&result, Err(CopyFailure::Refused(m)) if m.contains("--force")), "{result:?}");
        assert_eq!(target.dump(), before);
        assert_eq!(run_with(&source, &target, &Options::default()).await, 2);
        assert_eq!(target.dump(), before);
    }

    #[tokio::test]
    async fn runs_with_force_when_the_target_has_a_user() {
        let source = source_with_users().await;
        let target = MemoryStore::new();
        target.set("users/anon-existing", json!({ "tokens": [] })).await.unwrap();
        let options = Options { force: true, ..Options::default() };
        assert_eq!(run_with(&source, &target, &options).await, 0);
        assert_eq!(target.get("users/anon-1").await.unwrap(), Some(json!({ "tokens": ["fcm-1"] })));
        assert_eq!(target.get("users/anon-existing").await.unwrap(), Some(json!({ "tokens": [] })));
    }

    #[tokio::test]
    async fn an_empty_target_needs_no_force() {
        let source = source_with_users().await;
        let target = MemoryStore::new();
        let report = run_copy(&source, &target, &Options::default()).await.unwrap();
        assert_eq!(report.collections.iter().find(|c| c.collection == "users").map(|c| c.written), Some(1));
        assert_eq!(target.count("runs", Query::new()).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn dry_run_writes_nothing_and_needs_no_force() {
        let source = source_with_users().await;
        let target = MemoryStore::new();
        target.set("users/anon-existing", json!({})).await.unwrap();
        let before = target.dump();
        let options = Options { dry_run: true, ..Options::default() };
        let report = run_copy(&source, &target, &options).await.unwrap();
        let users = report.collections.iter().find(|c| c.collection == "users").unwrap();
        assert_eq!((users.read, users.written), (1, 0));
        assert_eq!(target.dump(), before);
        assert_eq!(run_with(&source, &target, &options).await, 0);
        assert_eq!(target.dump(), before);
    }

    #[tokio::test]
    async fn only_copies_the_named_collections() {
        let source = source_with_users().await;
        let target = MemoryStore::new();
        let options = Options { only: only(&["runs", "no_such_collection"]), ..Options::default() };
        let report = run_copy(&source, &target, &options).await.unwrap();
        let names: Vec<&str> = report.collections.iter().map(|c| c.collection.as_str()).collect();
        assert_eq!(names, vec!["runs", "no_such_collection"]);
        assert!(target.get("users/anon-1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_failing_source_is_a_failure_with_exit_1() {
        struct Broken;
        #[async_trait::async_trait]
        impl Store for Broken {
            async fn get_doc(&self, _: &str) -> AppResult<Option<lepsi_rozvrh_server::store::Doc>> {
                Err(AppError::Store("unreachable".into()))
            }
            async fn list(&self, _: &str, _: Query) -> AppResult<Vec<lepsi_rozvrh_server::store::Doc>> {
                Err(AppError::Store("unreachable".into()))
            }
            async fn count(&self, _: &str, _: Query) -> AppResult<usize> {
                Err(AppError::Store("unreachable".into()))
            }
            async fn commit(&self, _: Vec<lepsi_rozvrh_server::store::Write>, _: Vec<lepsi_rozvrh_server::store::Precondition>) -> AppResult<bool> {
                Err(AppError::Store("unreachable".into()))
            }
            async fn add(&self, _: &str, _: serde_json::Value) -> AppResult<String> {
                Err(AppError::Store("unreachable".into()))
            }
        }
        let target = MemoryStore::new();
        assert_eq!(run_with(&Broken, &target, &Options::default()).await, 1);
        assert_eq!(run_with(&Broken, &target, &Options { dry_run: true, ..Options::default() }).await, 1);
    }
}
