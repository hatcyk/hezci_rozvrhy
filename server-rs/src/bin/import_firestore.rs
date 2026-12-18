//! One-off move of the data from Firestore into the SQLite file (STORAGE.md, "Moving the data").
//!
//!   import_firestore --from-file <export.jsonl> [--dry-run] [--only a,b,c] [--force]
//!   import_firestore [--dry-run] [--only a,b,c] [--force]
//!   import_firestore --check [--only a,b,c]
//!
//! `--from-file` (recommended) imports the file of `scripts/export-firestore.js`, which read
//! Firestore through the Admin SDK of the Node server: the whole file is checked before the
//! database is opened, so a bad file writes nothing. Without it the documents are read from
//! Firestore through `FirestoreRest`. `--check` reads every collection from Firestore through
//! `FirestoreRest` and from the existing database, writes nothing, and compares them document by
//! document. Firestore is never written; stop the server (and its jobs) before an import.
//!
//! An import refuses (before anything is written) when the database already holds users
//! (unless `--force`), when the database carries the mark of the fake backend, and when the
//! source holds that mark. `--dry-run` checks and counts, writes nothing and does not open the
//! database.
//!
//! Exit code: 0 done (`--check`: everything equal), 1 failed, 2 usage error or refusal,
//! 3 `--check` found differences.

use lepsi_rozvrh_server::bootstrap::{self, DATABASE_PATH_VAR, DEFAULT_DATABASE_PATH, DEV_MARKER_PATH};
use lepsi_rozvrh_server::config::Config;
use lepsi_rozvrh_server::error::{AppError, AppResult};
use lepsi_rozvrh_server::firestore_export::{self, FileSummary};
use lepsi_rozvrh_server::firestore_rest::FirestoreRest;
use lepsi_rozvrh_server::google_auth::{GoogleAuth, load_service_account};
use lepsi_rozvrh_server::http_client::ReqwestHttp;
use lepsi_rozvrh_server::ports::{AccessTokens, Clock, HttpFetch, SystemClock};
use lepsi_rozvrh_server::sqlite_store::SqliteStore;
use lepsi_rozvrh_server::store::{MemoryStore, Query, Store};
use lepsi_rozvrh_server::store_copy::{self, COLLECTIONS, CollectionCheck, CollectionCopy, CopyReport};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const USERS: &str = "users";
const USAGE: &str = "Usage: import_firestore --from-file <export.jsonl> [--dry-run] [--only a,b,c] [--force]
       import_firestore [--dry-run] [--only a,b,c] [--force]
       import_firestore --check [--only a,b,c]
  --from-file  import the file of `node scripts/export-firestore.js` (recommended); without it
               the documents are read from Firestore directly
  --dry-run    check and count the documents, write nothing (the database is not opened)
  --only       only these collections (comma-separated; default: all of them)
  --force      write even when the database already holds users
  --check      compare Firestore with the database document by document; writes nothing
Stop the server before the import. DATABASE_PATH sets the SQLite file (default data/lepsi-rozvrh.db).
Exit code: 0 done (--check: all equal), 1 failed, 2 usage error or refusal, 3 --check: differences.";
const SOURCE_MARKED: &str = "the source holds system/devBackend, the mark of a database of the fake backend: \
     it is not the production data, nothing was written";
const PARTIAL: &str = "The database may hold part of the import. After fixing the cause, run the same command \
     again with --force: it writes every document again, which gives the same result as a clean import.";

/// What the arguments ask for. `help` is set by `--help`, which ignores the other arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    pub dry_run: bool,
    pub force: bool,
    /// The collections to copy; `None` = all of `COLLECTIONS`.
    pub only: Option<Vec<String>>,
    /// Import this export file instead of reading Firestore.
    pub from_file: Option<PathBuf>,
    /// Compare Firestore with the database instead of importing.
    pub check: bool,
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
            "--check" => options.check = true,
            "--only" => {
                let value = iter
                    .next()
                    .filter(|value| !value.starts_with("--"))
                    .ok_or_else(|| "--only needs a list of collections".to_string())?;
                options.only = Some(parse_only(value)?);
            }
            "--from-file" => {
                let value = iter.next().filter(|value| !value.starts_with("--"));
                set_file(&mut options, value.map(String::as_str))?;
            }
            other => {
                if let Some(value) = other.strip_prefix("--only=") {
                    options.only = Some(parse_only(value)?);
                } else if let Some(value) = other.strip_prefix("--from-file=") {
                    set_file(&mut options, Some(value))?;
                } else {
                    return Err(format!("unknown argument: {other}"));
                }
            }
        }
    }
    if options.check && (options.dry_run || options.force || options.from_file.is_some()) {
        return Err("--check only reads: it takes no --dry-run, --force or --from-file".into());
    }
    Ok(options)
}

fn set_file(options: &mut Options, value: Option<&str>) -> Result<(), String> {
    let value = value.filter(|value| !value.is_empty()).ok_or_else(|| "--from-file needs the export file".to_string())?;
    if options.from_file.is_some() {
        return Err("--from-file given twice".into());
    }
    options.from_file = Some(PathBuf::from(value));
    Ok(())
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

/// The collections of the run: `--only`, else all of `COLLECTIONS`.
fn selected(options: &Options) -> Vec<String> {
    options.only.clone().unwrap_or_else(|| COLLECTIONS.iter().map(|name| name.to_string()).collect())
}

/// Why an import did not finish.
#[derive(Debug)]
pub enum CopyFailure {
    /// Refused by a safety rule before anything was written: exit 2.
    Refused(String),
    /// Failed: exit 1. `partial`: writing had begun, the database may hold part of the import.
    Failed { message: String, partial: bool },
}

fn failed(partial: bool) -> impl Fn(AppError) -> CopyFailure {
    move |error| CopyFailure::Failed { message: error.to_string(), partial }
}

/// The checks of the target before an import writes: not a database of the fake backend
/// (`bootstrap::refuse_dev_database`), and no users there unless `--force`.
async fn refuse_target(target: &dyn Store, options: &Options) -> Result<(), CopyFailure> {
    match bootstrap::refuse_dev_database(target).await {
        Ok(()) => {}
        Err(AppError::Config(message)) => {
            return Err(CopyFailure::Refused(format!("{message}; real users are never imported into it")));
        }
        Err(error) => return Err(failed(false)(error)),
    }
    if !options.force {
        let users = target.count(USERS, Query::new()).await.map_err(failed(false))?;
        if users > 0 {
            return Err(CopyFailure::Refused(
                "the database already has users; stop the server and pass --force to overwrite".into(),
            ));
        }
    }
    Ok(())
}

/// The import from Firestore itself, without printing: the refusals, then
/// `store_copy::copy_collections`.
pub async fn run_copy(source: &dyn Store, target: &dyn Store, options: &Options) -> Result<CopyReport, CopyFailure> {
    // also in a dry run, which should refuse what the import would refuse
    if source.get(DEV_MARKER_PATH).await.map_err(failed(false))?.is_some() {
        return Err(CopyFailure::Refused(SOURCE_MARKED.into()));
    }
    if !options.dry_run {
        refuse_target(target, options).await?;
    }
    store_copy::copy_collections(source, target, &selected(options), options.dry_run)
        .await
        .map_err(failed(!options.dry_run))
}

/// The import of an export file, without printing: the first pass over the whole file, the
/// refusals, then the second pass, which writes. `open` opens the database; it is not called
/// in a dry run or when the file is refused.
pub async fn file_import<F>(file: &Path, options: &Options, open: F) -> Result<(FileSummary, CopyReport), CopyFailure>
where
    F: FnOnce() -> AppResult<Arc<dyn Store>>,
{
    let wanted = selected(options);
    let summary = firestore_export::validate_file(file, &wanted).map_err(|error| CopyFailure::Failed {
        message: format!("{} is not a valid export: {error}", file.display()),
        partial: false,
    })?;
    if summary.holds_dev_marker {
        return Err(CopyFailure::Refused(SOURCE_MARKED.into()));
    }
    if options.dry_run {
        let collections = wanted
            .iter()
            .map(|c| CollectionCopy { collection: c.clone(), read: summary.counts.get(c).copied().unwrap_or(0), written: 0 })
            .collect();
        return Ok((summary, CopyReport { collections }));
    }
    let target = open().map_err(failed(false))?;
    refuse_target(target.as_ref(), options).await?;
    let report = firestore_export::import_file(file, target.as_ref(), &wanted)
        .await
        .map_err(|error| CopyFailure::Failed { message: error.to_string(), partial: true })?;
    Ok((summary, report))
}

fn print_report(report: &CopyReport, dry_run: bool) {
    let (mut read, mut written) = (0, 0);
    for copy in &report.collections {
        println!("{}: read {}, written {}", copy.collection, copy.read, copy.written);
        read += copy.read;
        written += copy.written;
    }
    let dry = if dry_run { " (dry run, nothing written)" } else { "" };
    println!("Total: read {read}, written {written}{dry}");
}

/// The exit code of a failure, after printing it.
fn report_failure(failure: CopyFailure) -> i32 {
    match failure {
        CopyFailure::Refused(message) => {
            eprintln!("import_firestore: {message}");
            2
        }
        CopyFailure::Failed { message, partial } => {
            eprintln!("import_firestore failed: {message}");
            eprintln!("{}", if partial { PARTIAL } else { "Nothing was written." });
            1
        }
    }
}

/// The whole import from Firestore against given stores: prints one line per collection and
/// the total, and returns the exit code.
pub async fn run_with(source: &dyn Store, target: &dyn Store, options: &Options) -> i32 {
    match run_copy(source, target, options).await {
        Ok(report) => {
            print_report(&report, options.dry_run);
            0
        }
        Err(failure) => report_failure(failure),
    }
}

/// The whole import of an export file: prints the export's time and one line per collection,
/// and returns the exit code.
pub async fn run_file<F>(file: &Path, options: &Options, open: F) -> i32
where
    F: FnOnce() -> AppResult<Arc<dyn Store>>,
{
    match file_import(file, options, open).await {
        Ok((summary, report)) => {
            println!("Export of {}: {} documents, every line checked", summary.exported_at, summary.documents);
            print_report(&report, options.dry_run);
            0
        }
        Err(failure) => report_failure(failure),
    }
}

/// Document paths listed per category, field paths per different document.
const LISTED: usize = 20;
const FIELDS_LISTED: usize = 10;

/// The lines `--check` prints: counts per collection and in total, then up to `LISTED` paths
/// per category, with the field paths of the different documents. Names only, never values.
pub fn check_report(checks: &[CollectionCheck]) -> Vec<String> {
    let counts = |source: usize, target: usize, different: usize, equal: usize| {
        format!("only in Firestore {source}, only in the database {target}, different {different}, equal {equal}")
    };
    let mut lines = Vec::new();
    let mut total = (0, 0, 0, 0);
    for c in checks {
        lines.push(format!("{}: {}", c.collection, counts(c.only_in_source.len(), c.only_in_target.len(), c.different.len(), c.equal)));
        total = (
            total.0 + c.only_in_source.len(),
            total.1 + c.only_in_target.len(),
            total.2 + c.different.len(),
            total.3 + c.equal,
        );
    }
    lines.push(format!("Total: {}", counts(total.0, total.1, total.2, total.3)));
    let title = |name: &str, n: usize| format!("{name} ({n}, up to {LISTED} listed):");
    if total.0 > 0 {
        lines.push(title("Only in Firestore", total.0));
        lines.extend(checks.iter().flat_map(|c| &c.only_in_source).take(LISTED).map(|path| format!("  {path}")));
    }
    if total.1 > 0 {
        lines.push(title("Only in the database", total.1));
        lines.extend(checks.iter().flat_map(|c| &c.only_in_target).take(LISTED).map(|path| format!("  {path}")));
    }
    if total.2 > 0 {
        lines.push(title("Different", total.2));
        for (path, fields) in checks.iter().flat_map(|c| &c.different).take(LISTED) {
            let mut named = fields.iter().take(FIELDS_LISTED).cloned().collect::<Vec<_>>().join(", ");
            if fields.len() > FIELDS_LISTED {
                named.push_str(&format!(" and {} more", fields.len() - FIELDS_LISTED));
            }
            lines.push(format!("  {path}: {named}"));
        }
    }
    lines.push(
        if total.0 + total.1 + total.2 == 0 {
            "Everything is equal: the Rust reader of Firestore reads what the database holds."
        } else {
            "Differences: documents changed in Firestore since the export (another deployment still writes \
             to it), or values the Rust reader of Firestore reads differently (STORAGE.md, \"Moving the data\")."
        }
        .to_string(),
    );
    lines
}

/// `--check` against given stores, which are only read: prints `check_report`, returns 0 when
/// everything is equal, 3 when there are differences, 1 on an error.
pub async fn run_check(source: &dyn Store, target: &dyn Store, options: &Options) -> i32 {
    match store_copy::check_collections(source, target, &selected(options)).await {
        Ok(checks) => {
            for line in check_report(&checks) {
                println!("{line}");
            }
            if checks.iter().all(CollectionCheck::is_equal) { 0 } else { 3 }
        }
        Err(error) => {
            eprintln!("import_firestore --check failed: {error}");
            1
        }
    }
}

/// The database of `--check`: it must exist and be a database of this server; nothing is
/// created (the file is looked at without SQLite creating it, then opened as the server does).
fn open_existing(path: &Path) -> AppResult<Arc<SqliteStore>> {
    use rusqlite::{Connection, OpenFlags};
    let refuse = |why: String| {
        AppError::Store(format!("{}: {why}; --check reads the database of an import, it does not create one", path.display()))
    };
    let metadata = std::fs::metadata(path).map_err(|e| refuse(e.kind().to_string()))?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(refuse("not a database file".into()));
    }
    let has_docs = {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)
            .map_err(|e| refuse(e.to_string()))?;
        conn.query_row("SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'docs')", [], |r| r.get::<_, bool>(0))
            .map_err(|e| refuse(e.to_string()))?
    };
    if !has_docs {
        return Err(refuse("not a database of this server".into()));
    }
    Ok(Arc::new(SqliteStore::open(path)?))
}

/// The source: Firestore with the service account of the environment (as `production_state`).
fn firestore_source(config: &Config) -> AppResult<FirestoreRest> {
    let http: Arc<dyn HttpFetch> = Arc::new(ReqwestHttp::new()?);
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let account = load_service_account(config)?;
    let tokens: Arc<dyn AccessTokens> = Arc::new(GoogleAuth::new(account, http.clone(), clock));
    Ok(FirestoreRest::new(http, tokens))
}

fn database_path(config: &Config) -> PathBuf {
    config
        .var(DATABASE_PATH_VAR)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DATABASE_PATH))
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
        eprintln!("import_firestore: DEV_FAKE_BACKEND=1 is set; the import is for the real server and its data. Unset it.");
        return 2;
    }
    let path = database_path(&config);
    if options.check {
        // the database first: a missing one ends the check before Firestore is asked anything
        let target = match open_existing(&path) {
            Ok(target) => target,
            Err(error) => {
                eprintln!("import_firestore --check failed: {error}");
                return 1;
            }
        };
        return match firestore_source(&config) {
            Ok(source) => run_check(&source, target.as_ref(), &options).await,
            Err(error) => {
                eprintln!("import_firestore --check failed: {error}");
                1
            }
        };
    }
    if let Some(file) = &options.from_file {
        let open = || bootstrap::open_sqlite(&path).map(|store| -> Arc<dyn Store> { store });
        return run_file(file, &options, open).await;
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
    use serde_json::{Value, json};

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
            Options { dry_run: true, force: true, only: only(&["users", "runs"]), ..Options::default() }
        );
        assert_eq!(parse_args(&args(&["--only=runs"])).unwrap().only, only(&["runs"]));
        // repeated flags are fine
        assert_eq!(parse_args(&args(&["--force", "--force"])).unwrap(), Options { force: true, ..Options::default() });
        assert_eq!(parse_args(&args(&["--check"])).unwrap(), Options { check: true, ..Options::default() });
        assert_eq!(
            parse_args(&args(&["--check", "--only", "users"])).unwrap(),
            Options { check: true, only: only(&["users"]), ..Options::default() }
        );
    }

    #[test]
    fn from_file_takes_a_path() {
        let file = |list: &[&str]| parse_args(&args(list)).unwrap().from_file;
        assert_eq!(file(&["--from-file", "/x/export.jsonl"]), Some(PathBuf::from("/x/export.jsonl")));
        assert_eq!(file(&["--from-file=../e x.jsonl"]), Some(PathBuf::from("../e x.jsonl")));
        let options = parse_args(&args(&["--from-file", "e.jsonl", "--dry-run", "--only", "users", "--force"])).unwrap();
        assert_eq!(
            options,
            Options { from_file: Some("e.jsonl".into()), dry_run: true, force: true, only: only(&["users"]), ..Options::default() }
        );
        for bad in [&["--from-file"][..], &["--from-file="], &["--from-file", "--dry-run"], &["--from-file", "a", "--from-file", "b"]] {
            assert!(parse_args(&args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn check_only_reads() {
        for bad in [&["--check", "--dry-run"][..], &["--check", "--force"], &["--from-file", "e.jsonl", "--check"]] {
            let error = parse_args(&args(bad)).unwrap_err();
            assert!(error.contains("--check only reads"), "{bad:?}: {error}");
        }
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
        for bad in ["--bogus", "--dry_run", "--dry-run=1", "users", "-f", "--only-runs", "--check=1", "--from_file"] {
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
        for flag in ["--dry-run", "--only", "--force", "--from-file", "--check", "Exit code"] {
            assert!(USAGE.contains(flag), "{flag}");
        }
    }

    async fn source_with_users() -> MemoryStore {
        let source = MemoryStore::new();
        source.set("users/anon-1", json!({ "tokens": ["fcm-1"] })).await.unwrap();
        source.set("runs/r-1", json!({ "ok": true })).await.unwrap();
        source
    }

    async fn marked() -> MemoryStore {
        let store = MemoryStore::new();
        store.set(DEV_MARKER_PATH, json!({ "fake": true })).await.unwrap();
        store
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
        assert_eq!(target.get(DEV_MARKER_PATH).await.unwrap(), None);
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
    async fn a_database_marked_by_the_fake_backend_is_refused_even_with_force() {
        let source = source_with_users().await;
        for force in [false, true] {
            let target = marked().await;
            target.set("users/fake-user", json!({ "tokens": ["made-up"] })).await.unwrap();
            let before = target.dump();
            let options = Options { force, ..Options::default() };
            let result = run_copy(&source, &target, &options).await;
            assert!(matches!(&result, Err(CopyFailure::Refused(m)) if m.contains("fake backend")), "{result:?}");
            assert_eq!(run_with(&source, &target, &options).await, 2);
            assert_eq!(target.dump(), before, "nothing was written");
        }
        // a dry run does not look at the database
        assert_eq!(run_with(&source, &marked().await, &Options { dry_run: true, ..Options::default() }).await, 0);
    }

    #[tokio::test]
    async fn a_source_with_the_mark_of_the_fake_backend_is_refused_before_anything_is_written() {
        let source = marked().await;
        source.set("users/anon-1", json!({ "tokens": ["t"] })).await.unwrap();
        for options in [Options::default(), Options { force: true, ..Options::default() }, Options { dry_run: true, ..Options::default() }] {
            let target = MemoryStore::new();
            let result = run_copy(&source, &target, &options).await;
            assert!(matches!(&result, Err(CopyFailure::Refused(m)) if m.contains("system/devBackend")), "{result:?}");
            assert_eq!(run_with(&source, &target, &options).await, 2);
            assert!(target.dump().is_empty(), "{options:?}");
        }
        // with --only and without system as well: the source is not the production data
        let target = MemoryStore::new();
        assert_eq!(run_with(&source, &target, &Options { only: only(&["users"]), ..Options::default() }).await, 2);
        assert!(target.dump().is_empty());
    }

    /// A store whose every call fails.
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
        async fn add(&self, _: &str, _: Value) -> AppResult<String> {
            Err(AppError::Store("unreachable".into()))
        }
    }

    #[tokio::test]
    async fn a_failing_source_is_a_failure_with_exit_1() {
        let target = MemoryStore::new();
        assert_eq!(run_with(&Broken, &target, &Options::default()).await, 1);
        assert_eq!(run_with(&Broken, &target, &Options { dry_run: true, ..Options::default() }).await, 1);
        assert!(target.dump().is_empty());
    }

    // ---- --from-file

    const SECRET: &str = "secret-token-value";

    /// An export with two users, one run, and optionally one more document.
    fn export(extra: Option<(&str, Value)>) -> (tempfile::TempDir, PathBuf) {
        let mut docs = vec![
            ("users/anon-1".to_string(), json!({ "tokens": [SECRET], "at": { "$timestamp": "2026-01-01T00:00:00.000Z" } })),
            ("users/anon-2".to_string(), json!({ "tokens": [] })),
            ("runs/r-1".to_string(), json!({ "ok": true })),
        ];
        docs.extend(extra.map(|(path, data)| (path.to_string(), data)));
        export_of(docs)
    }

    fn export_of(docs: Vec<(String, Value)>) -> (tempfile::TempDir, PathBuf) {
        let mut counts: serde_json::Map<String, Value> = COLLECTIONS.iter().map(|c| (c.to_string(), json!(0))).collect();
        let mut lines = vec![json!({ "format": firestore_export::FORMAT, "exportedAt": "2026-12-18T09:30:00.000Z", "collections": COLLECTIONS }).to_string()];
        for (path, data) in &docs {
            let collection = path.split('/').next().unwrap();
            counts[collection] = json!(counts[collection].as_u64().unwrap() + 1);
            lines.push(json!({ "path": path, "data": data }).to_string());
        }
        lines.push(json!({ "end": true, "documents": docs.len(), "counts": counts }).to_string());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("export.jsonl");
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        (dir, path)
    }

    fn opener(store: &Arc<MemoryStore>) -> impl FnOnce() -> AppResult<Arc<dyn Store>> + use<> {
        let store = store.clone();
        move || Ok(store as Arc<dyn Store>)
    }

    fn never_opened() -> AppResult<Arc<dyn Store>> {
        panic!("the database was opened")
    }

    #[tokio::test]
    async fn the_file_is_imported_whole() {
        let (_dir, file) = export(None);
        let target = Arc::new(MemoryStore::new());
        let (summary, report) = file_import(&file, &Options::default(), opener(&target)).await.unwrap();
        assert_eq!((summary.documents, summary.exported_at.as_str()), (3, "2026-12-18T09:30:00.000Z"));
        assert_eq!(report.collections.len(), COLLECTIONS.len());
        assert_eq!(report.collections[0], CollectionCopy { collection: "users".into(), read: 2, written: 2 });
        assert_eq!(target.get("users/anon-1").await.unwrap(), Some(json!({ "tokens": [SECRET], "at": { "$timestamp": "2026-01-01T00:00:00.000Z" } })));
        assert_eq!(target.count("runs", Query::new()).await.unwrap(), 1);
        assert_eq!(target.get(DEV_MARKER_PATH).await.unwrap(), None);
        assert!(bootstrap::refuse_dev_database(target.as_ref()).await.is_ok());
        assert_eq!(run_file(&file, &Options { force: true, ..Options::default() }, opener(&target)).await, 0);
    }

    #[tokio::test]
    async fn a_dry_run_checks_and_counts_without_opening_the_database() {
        let (_dir, file) = export(None);
        let options = Options { dry_run: true, only: only(&["runs", "users"]), ..Options::default() };
        let (_, report) = file_import(&file, &options, never_opened).await.unwrap();
        assert_eq!(
            report.collections,
            vec![
                CollectionCopy { collection: "runs".into(), read: 1, written: 0 },
                CollectionCopy { collection: "users".into(), read: 2, written: 0 },
            ]
        );
        assert_eq!(run_file(&file, &options, never_opened).await, 0);
    }

    #[tokio::test]
    async fn the_file_import_refuses_like_the_direct_one() {
        let (_dir, file) = export(None);
        // users in the database, without --force
        let target = Arc::new(MemoryStore::new());
        target.set("users/anon-existing", json!({})).await.unwrap();
        let before = target.dump();
        let result = file_import(&file, &Options::default(), opener(&target)).await;
        assert!(matches!(&result, Err(CopyFailure::Refused(m)) if m.contains("--force")), "{result:?}");
        assert_eq!(target.dump(), before);
        assert_eq!(run_file(&file, &Options { force: true, ..Options::default() }, opener(&target)).await, 0);
        assert_eq!(target.count("users", Query::new()).await.unwrap(), 3);
        // a database of the fake backend, with --force as well
        let target = Arc::new(marked().await);
        let before = target.dump();
        assert_eq!(run_file(&file, &Options { force: true, ..Options::default() }, opener(&target)).await, 2);
        assert_eq!(target.dump(), before);
    }

    #[tokio::test]
    async fn a_file_with_the_mark_of_the_fake_backend_is_refused_without_opening_the_database() {
        let (_dir, file) = export(Some((DEV_MARKER_PATH, json!({ "fake": true }))));
        for options in [Options::default(), Options { force: true, ..Options::default() }, Options { dry_run: true, ..Options::default() }, Options { only: only(&["users"]), ..Options::default() }] {
            let result = file_import(&file, &options, never_opened).await;
            assert!(matches!(&result, Err(CopyFailure::Refused(m)) if m.contains("system/devBackend")), "{result:?}");
            assert_eq!(run_file(&file, &options, never_opened).await, 2);
        }
    }

    #[tokio::test]
    async fn a_bad_file_writes_nothing_and_does_not_open_the_database() {
        // a document the store would change, in the last collection of the file
        let (_dir, file) = export(Some(("audit/a-1", json!({ "x": { "$delete": true }, "t": SECRET }))));
        let result = file_import(&file, &Options::default(), never_opened).await;
        let Err(CopyFailure::Failed { message, partial: false }) = &result else { panic!("{result:?}") };
        assert!(message.contains("line 5") && message.contains("audit/a-1") && message.contains("field x"), "{message}");
        assert!(!message.contains(SECRET), "{message}");
        assert_eq!(run_file(&file, &Options::default(), never_opened).await, 1);
        // a truncated file
        let text = std::fs::read_to_string(export(None).1).unwrap();
        let cut = text.lines().take(3).collect::<Vec<_>>().join("\n") + "\n";
        std::fs::write(&file, cut).unwrap();
        let result = file_import(&file, &Options { dry_run: true, ..Options::default() }, never_opened).await;
        assert!(matches!(&result, Err(CopyFailure::Failed { message, partial: false }) if message.contains("line 4") && message.contains("truncated")), "{result:?}");
        // --only with a collection the export does not hold
        let (_dir, file) = export(None);
        let result = file_import(&file, &Options { only: only(&["no_such_collection"]), ..Options::default() }, never_opened).await;
        assert!(matches!(&result, Err(CopyFailure::Failed { message, .. }) if message.contains("no collection no_such_collection")), "{result:?}");
    }

    /// A database whose commits fail after the first `ok` ones (a full disk).
    struct FailsAfter(MemoryStore, std::sync::atomic::AtomicUsize);

    #[async_trait::async_trait]
    impl Store for FailsAfter {
        async fn get_doc(&self, path: &str) -> AppResult<Option<lepsi_rozvrh_server::store::Doc>> {
            self.0.get_doc(path).await
        }
        async fn list(&self, collection: &str, query: Query) -> AppResult<Vec<lepsi_rozvrh_server::store::Doc>> {
            self.0.list(collection, query).await
        }
        async fn count(&self, collection: &str, query: Query) -> AppResult<usize> {
            self.0.count(collection, query).await
        }
        async fn commit(&self, writes: Vec<lepsi_rozvrh_server::store::Write>, pre: Vec<lepsi_rozvrh_server::store::Precondition>) -> AppResult<bool> {
            if self.1.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                return Err(AppError::Store("database or disk is full".into()));
            }
            self.0.commit(writes, pre).await
        }
        async fn add(&self, _: &str, _: Value) -> AppResult<String> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn a_failure_while_writing_says_that_the_import_is_partial_and_a_forced_run_completes_it() {
        let docs: Vec<(String, Value)> = (0..450).map(|i| (format!("users/u{i:03}"), json!({ "n": i }))).collect();
        let (_dir, file) = export_of(docs);
        let target = Arc::new(FailsAfter(MemoryStore::new(), std::sync::atomic::AtomicUsize::new(1)));
        let open = {
            let target = target.clone();
            move || Ok(target as Arc<dyn Store>)
        };
        let result = file_import(&file, &Options::default(), open).await;
        let Err(CopyFailure::Failed { message, partial: true }) = &result else { panic!("{result:?}") };
        assert!(message.contains("disk is full"), "{message}");
        assert_eq!(target.0.count("users", Query::new()).await.unwrap(), store_copy::BATCH_WRITES, "the first batch is in");
        assert!(PARTIAL.contains("--force"));
        // the same command with --force on the repaired database gives the whole import
        target.1.store(usize::MAX / 2, std::sync::atomic::Ordering::SeqCst);
        let open = {
            let target = target.clone();
            move || Ok(target as Arc<dyn Store>)
        };
        assert_eq!(run_file(&file, &Options { force: true, ..Options::default() }, open).await, 0);
        assert_eq!(target.0.count("users", Query::new()).await.unwrap(), 450);

        // a failure before anything is written is not partial
        let (_dir, file) = export(None);
        let result = file_import(&file, &Options::default(), || Ok(Arc::new(Broken) as Arc<dyn Store>)).await;
        assert!(matches!(&result, Err(CopyFailure::Failed { partial: false, .. })), "{result:?}");
        let result = file_import(&file, &Options::default(), || Err(AppError::Store("cannot open".into()))).await;
        assert!(matches!(&result, Err(CopyFailure::Failed { partial: false, .. })), "{result:?}");
    }

    // ---- --check

    fn check(collection: &str) -> CollectionCheck {
        CollectionCheck { collection: collection.into(), ..CollectionCheck::default() }
    }

    #[test]
    fn the_check_report_names_paths_and_fields_only() {
        let mut users = check("users");
        users.equal = 3;
        users.only_in_source = (0..25).map(|i| format!("users/s{i:02}")).collect();
        users.only_in_target = vec!["users/t1".into()];
        users.different = vec![
            ("users/d1".into(), vec!["tokens[0]".into(), "createdAt".into()]),
            ("users/d2".into(), (0..12).map(|i| format!("f{i}")).collect()),
        ];
        let mut runs = check("runs");
        runs.equal = 2;
        let lines = check_report(&[users, runs]);
        assert_eq!(lines[0], "users: only in Firestore 25, only in the database 1, different 2, equal 3");
        assert_eq!(lines[1], "runs: only in Firestore 0, only in the database 0, different 0, equal 2");
        assert_eq!(lines[2], "Total: only in Firestore 25, only in the database 1, different 2, equal 5");
        assert_eq!(lines[3], "Only in Firestore (25, up to 20 listed):");
        assert_eq!(lines[4], "  users/s00");
        assert_eq!(lines[23], "  users/s19");
        assert_eq!(lines[24], "Only in the database (1, up to 20 listed):");
        assert_eq!(lines[25], "  users/t1");
        assert_eq!(lines[26], "Different (2, up to 20 listed):");
        assert_eq!(lines[27], "  users/d1: tokens[0], createdAt");
        assert_eq!(lines[28], "  users/d2: f0, f1, f2, f3, f4, f5, f6, f7, f8, f9 and 2 more");
        assert!(lines[29].starts_with("Differences:"), "{}", lines[29]);
        assert_eq!(lines.len(), 30);

        let equal = check_report(&[check("users")]);
        assert_eq!(equal.len(), 3);
        assert!(equal[2].starts_with("Everything is equal"));
    }

    #[tokio::test]
    async fn the_exit_code_of_the_check() {
        let source = MemoryStore::new();
        let target = MemoryStore::new();
        for store in [&source, &target] {
            store.set("users/a", json!({ "n": 2, "at": { "$timestamp": "2026-01-01T00:00:00.000Z" } })).await.unwrap();
        }
        target.set("users/a", json!({ "n": 2.0, "at": { "$timestamp": "2026-01-01T00:00:00Z" } })).await.unwrap();
        let options = Options { check: true, ..Options::default() };
        assert_eq!(run_check(&source, &target, &options).await, 0);
        source.set("runs/r", json!({})).await.unwrap();
        assert_eq!(run_check(&source, &target, &options).await, 3);
        assert_eq!(run_check(&source, &target, &Options { only: only(&["users"]), ..options.clone() }).await, 0);
        assert_eq!(run_check(&Broken, &target, &options).await, 1);
        assert_eq!(run_check(&source, &Broken, &options).await, 1);
    }

    #[tokio::test]
    async fn the_check_never_creates_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.db");
        assert!(open_existing(&missing).is_err());
        assert!(!missing.exists());
        let empty = dir.path().join("empty.db");
        std::fs::write(&empty, b"").unwrap();
        assert!(open_existing(&empty).is_err());
        assert_eq!(std::fs::metadata(&empty).unwrap().len(), 0, "left as it was");
        let other = dir.path().join("other.db");
        rusqlite::Connection::open(&other).unwrap().execute_batch("CREATE TABLE t (x INTEGER);").unwrap();
        let error = open_existing(&other).err().unwrap().to_string();
        assert!(error.contains("not a database of this server"), "{error}");
        let not_sqlite = dir.path().join("text.db");
        std::fs::write(&not_sqlite, "not a database at all, with some length to it").unwrap();
        assert!(open_existing(&not_sqlite).is_err());
        // a database of the server opens
        let db = dir.path().join("server.db");
        SqliteStore::open(&db).unwrap().set("users/a", json!({})).await.unwrap();
        let store = open_existing(&db).unwrap();
        assert_eq!(store.count("users", Query::new()).await.unwrap(), 1);
    }
}
