//! The export file of `scripts/export-firestore.js` (JSON Lines), imported by
//! `import_firestore --from-file` (STORAGE.md, "Moving the data"):
//!
//! ```text
//! line 1      {"format":"lepsi-rozvrh/firestore-export@1","exportedAt":"<ISO>","collections":[...]}
//! per doc     {"path":"<collection>/<id>","data":{...}}
//! last line   {"end":true,"documents":N,"counts":{"<collection>":n,...}}
//! ```
//!
//! `ExportReader` reads the file line by line (one line in memory at a time) and checks every
//! rule as it goes; an error names the line and the reason, never the content of the file.
//! `validate_file` is the first pass over the whole file; `import_file` is the second, which
//! writes. A file that fails the first pass writes nothing.
use crate::bootstrap::DEV_MARKER_PATH;
use crate::error::AppError;
use crate::store::{Query, Store, Write};
use crate::store_copy::{BATCH_WRITES, COLLECTIONS, CollectionCopy, CopyReport, check_document};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

pub const FORMAT: &str = "lepsi-rozvrh/firestore-export@1";
/// The longest line accepted. A Firestore document holds at most 1 MiB, which JSON escaping
/// can grow a few times; a longer line is a broken file, not a document.
pub const MAX_LINE_BYTES: usize = 16 << 20;

/// What is wrong with the file: the line (1-based; 0 = the file as a whole) and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileError {
    pub line: usize,
    pub reason: String,
}

impl std::fmt::Display for FileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.line {
            0 => write!(f, "{}", self.reason),
            line => write!(f, "line {line}: {}", self.reason),
        }
    }
}

/// The first line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub exported_at: String,
    /// The collections the export holds, each one of `COLLECTIONS`.
    pub collections: Vec<String>,
}

/// One document line that passed every check.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportDoc {
    pub line: usize,
    pub path: String,
    pub collection: String,
    pub data: Value,
}

/// Reads an export and checks it line by line: the header, then `next_document` until it
/// returns `None`, which it does only after a footer whose counts match what was read and
/// with nothing after it.
pub struct ExportReader {
    reader: BufReader<File>,
    max_line: usize,
    /// Number of the line in `buf`.
    line: usize,
    buf: Vec<u8>,
    header: Header,
    /// path -> the line it was first seen on
    seen: HashMap<String, usize>,
    counts: BTreeMap<String, usize>,
    documents: usize,
    finished: bool,
}

impl ExportReader {
    /// Opens the file and reads its header.
    pub fn open(path: &Path) -> Result<Self, FileError> {
        Self::open_with_limit(path, MAX_LINE_BYTES)
    }

    fn open_with_limit(path: &Path, max_line: usize) -> Result<Self, FileError> {
        let file = File::open(path)
            .map_err(|e| FileError { line: 0, reason: format!("cannot open {}: {}", path.display(), e.kind()) })?;
        let mut reader = Self {
            reader: BufReader::with_capacity(1 << 16, file),
            max_line,
            line: 0,
            buf: Vec::new(),
            header: Header { exported_at: String::new(), collections: Vec::new() },
            seen: HashMap::new(),
            counts: BTreeMap::new(),
            documents: 0,
            finished: false,
        };
        reader.header = reader.read_header()?;
        reader.counts = reader.header.collections.iter().map(|c| (c.clone(), 0)).collect();
        Ok(reader)
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    /// Documents per collection of the header, read so far (all of them once `next_document`
    /// returned `None`).
    pub fn counts(&self) -> &BTreeMap<String, usize> {
        &self.counts
    }

    pub fn documents(&self) -> usize {
        self.documents
    }

    /// The next document, or `None` after the footer.
    pub fn next_document(&mut self) -> Result<Option<ExportDoc>, FileError> {
        if self.finished {
            return Ok(None);
        }
        if !self.read_line()? {
            return Err(FileError { line: self.line + 1, reason: "the file ends without its footer: it is truncated".into() });
        }
        let object = self.parse_object()?;
        if object.contains_key("end") {
            self.check_footer(&object)?;
            if self.read_line()? {
                return Err(self.error("a line after the footer".into()));
            }
            self.finished = true;
            return Ok(None);
        }
        self.document(object).map(Some)
    }

    fn error(&self, reason: String) -> FileError {
        FileError { line: self.line, reason }
    }

    /// The next line into `buf`, without its `\n`; `false` at the end of the file.
    fn read_line(&mut self) -> Result<bool, FileError> {
        self.buf.clear();
        let limit = u64::try_from(self.max_line).unwrap_or(u64::MAX).saturating_add(1);
        let read = (&mut self.reader)
            .take(limit)
            .read_until(b'\n', &mut self.buf)
            .map_err(|e| FileError { line: self.line + 1, reason: format!("cannot read the file: {}", e.kind()) })?;
        if read == 0 {
            return Ok(false);
        }
        self.line += 1;
        if self.buf.last() == Some(&b'\n') {
            self.buf.pop();
        } else if self.buf.len() > self.max_line {
            return Err(self.error(format!("longer than {} bytes", self.max_line)));
        }
        Ok(true)
    }

    fn parse_object(&self) -> Result<Map<String, Value>, FileError> {
        if self.buf.is_empty() {
            return Err(self.error("an empty line".into()));
        }
        match serde_json::from_slice::<Value>(&self.buf) {
            Ok(Value::Object(map)) => Ok(map),
            Ok(_) => Err(self.error("not a JSON object".into())),
            // the position only: serde_json's messages could quote the line
            Err(e) => Err(self.error(format!("not valid JSON (column {})", e.column()))),
        }
    }

    fn read_header(&mut self) -> Result<Header, FileError> {
        if !self.read_line()? {
            return Err(FileError { line: 1, reason: "the file is empty: no header".into() });
        }
        let map = self.parse_object()?;
        if map.get("format").and_then(Value::as_str) != Some(FORMAT) {
            return Err(self.error(format!("not a header of the format {FORMAT}")));
        }
        if !has_exactly(&map, &["format", "exportedAt", "collections"]) {
            return Err(self.error("the header must hold exactly format, exportedAt and collections".into()));
        }
        let exported_at = map["exportedAt"]
            .as_str()
            .filter(|at| chrono::DateTime::parse_from_rfc3339(at).is_ok())
            .ok_or_else(|| self.error("exportedAt is not an RFC 3339 time".into()))?
            .to_string();
        let list = map["collections"].as_array().ok_or_else(|| self.error("collections is not a list".into()))?;
        let mut collections: Vec<String> = Vec::new();
        for item in list {
            let name = item.as_str().ok_or_else(|| self.error("collections holds something that is not a name".into()))?;
            if !COLLECTIONS.contains(&name) {
                return Err(self.error(format!("collection {name} is not one this server keeps (store_copy::COLLECTIONS)")));
            }
            if collections.iter().any(|c| c == name) {
                return Err(self.error(format!("collection {name} is listed twice")));
            }
            collections.push(name.to_string());
        }
        Ok(Header { exported_at, collections })
    }

    fn document(&mut self, mut map: Map<String, Value>) -> Result<ExportDoc, FileError> {
        if !has_exactly(&map, &["path", "data"]) {
            return Err(self.error("a document line must hold exactly path and data".into()));
        }
        let Some(Value::String(path)) = map.remove("path") else {
            return Err(self.error("path is not a string".into()));
        };
        let (collection, _) = path
            .split_once('/')
            .filter(|(collection, id)| !collection.is_empty() && !id.is_empty() && !id.contains('/'))
            .ok_or_else(|| self.error("the path is not <collection>/<id>".into()))?;
        if !COLLECTIONS.contains(&collection) {
            return Err(self.error(format!("collection {collection} is not one this server keeps (store_copy::COLLECTIONS)")));
        }
        if !self.header.collections.iter().any(|c| c == collection) {
            return Err(self.error(format!("collection {collection} is not listed in the header")));
        }
        let collection = collection.to_string();
        let data = map.remove("data").unwrap_or_default();
        if !data.is_object() {
            return Err(self.error(format!("{path}: data is not a JSON object")));
        }
        check_document(&data).map_err(|reason| self.error(format!("{path}: {reason}")))?;
        if let Some(first) = self.seen.get(&path) {
            return Err(self.error(format!("{path} appears twice (first on line {first})")));
        }
        self.seen.insert(path.clone(), self.line);
        *self.counts.entry(collection.clone()).or_default() += 1;
        self.documents += 1;
        Ok(ExportDoc { line: self.line, path, collection, data })
    }

    fn check_footer(&self, map: &Map<String, Value>) -> Result<(), FileError> {
        let shape = || self.error(r#"the footer must be {"end":true,"documents":N,"counts":{...}}"#.into());
        if !has_exactly(map, &["end", "documents", "counts"]) || map["end"] != Value::Bool(true) {
            return Err(shape());
        }
        let (Some(documents), Some(counts)) = (map["documents"].as_u64(), map["counts"].as_object()) else {
            return Err(shape());
        };
        if documents != self.documents as u64 {
            return Err(self.error(format!("the footer counts {documents} documents, the file holds {}", self.documents)));
        }
        if counts.len() != self.counts.len() || !counts.keys().all(|name| self.counts.contains_key(name)) {
            return Err(self.error("the footer's counts do not name the collections of the header".into()));
        }
        for name in &self.header.collections {
            let read = self.counts.get(name).copied().unwrap_or(0);
            let Some(counted) = counts[name].as_u64() else {
                return Err(shape());
            };
            if counted != read as u64 {
                return Err(self.error(format!("the footer counts {counted} documents of {name}, the file holds {read}")));
            }
        }
        Ok(())
    }
}

fn has_exactly(map: &Map<String, Value>, keys: &[&str]) -> bool {
    map.len() == keys.len() && keys.iter().all(|key| map.contains_key(*key))
}

/// What the first pass found in a valid file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSummary {
    pub exported_at: String,
    pub collections: Vec<String>,
    /// Documents per collection of the header.
    pub counts: BTreeMap<String, usize>,
    pub documents: usize,
    /// The file holds `system/devBackend`, the mark of a database of the fake backend.
    pub holds_dev_marker: bool,
}

/// The first pass: reads the whole file and checks every rule (and that it holds every
/// collection of `wanted`). Writes nothing.
pub fn validate_file(path: &Path, wanted: &[String]) -> Result<FileSummary, FileError> {
    let mut reader = ExportReader::open(path)?;
    missing_collection(reader.header(), wanted)?;
    let mut holds_dev_marker = false;
    while let Some(doc) = reader.next_document()? {
        holds_dev_marker |= doc.path == DEV_MARKER_PATH;
    }
    Ok(FileSummary {
        exported_at: reader.header().exported_at.clone(),
        collections: reader.header().collections.clone(),
        counts: reader.counts().clone(),
        documents: reader.documents(),
        holds_dev_marker,
    })
}

fn missing_collection(header: &Header, wanted: &[String]) -> Result<(), FileError> {
    match wanted.iter().find(|name| !header.collections.contains(name)) {
        Some(name) => Err(FileError { line: 1, reason: format!("the export holds no collection {name}") }),
        None => Ok(()),
    }
}

/// Why the second pass stopped.
#[derive(Debug)]
pub enum ImportError {
    /// The file broke a rule (it changed since the first pass).
    File(FileError),
    /// Writing (or counting) in the target failed.
    Store(AppError),
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImportError::File(error) => write!(f, "the export file: {error}"),
            ImportError::Store(error) => write!(f, "{error}"),
        }
    }
}

/// The second pass: writes every document of `wanted` (whole documents, replacing documents
/// of the same path) into `target`, `BATCH_WRITES` per commit, checking the file again as it
/// reads it. Run `validate_file` first. Documents of the other collections are skipped; the
/// mark of the fake backend is never written. Reports per collection of `wanted`.
pub async fn import_file(path: &Path, target: &dyn Store, wanted: &[String]) -> Result<CopyReport, ImportError> {
    let mut reader = ExportReader::open(path).map_err(ImportError::File)?;
    missing_collection(reader.header(), wanted).map_err(ImportError::File)?;
    let mut read: HashMap<String, usize> = HashMap::new();
    let mut written: HashMap<String, usize> = HashMap::new();
    let mut batch: Vec<(String, Write)> = Vec::with_capacity(BATCH_WRITES);
    while let Some(doc) = reader.next_document().map_err(ImportError::File)? {
        if doc.path == DEV_MARKER_PATH {
            let reason = format!("{DEV_MARKER_PATH}: the mark of the fake backend's database is never imported");
            return Err(ImportError::File(FileError { line: doc.line, reason }));
        }
        if !wanted.contains(&doc.collection) {
            continue;
        }
        *read.entry(doc.collection.clone()).or_default() += 1;
        batch.push((doc.collection, Write::Set { path: doc.path, data: doc.data, merge: false }));
        if batch.len() == BATCH_WRITES {
            commit(target, &mut batch, &mut written).await?;
        }
    }
    commit(target, &mut batch, &mut written).await?;

    let mut report = CopyReport::default();
    for collection in wanted {
        let read = read.get(collection).copied().unwrap_or(0);
        let in_target = target.count(collection, Query::new()).await.map_err(ImportError::Store)?;
        if in_target < read {
            return Err(ImportError::Store(AppError::Store(format!(
                "{collection}: the target holds {in_target} documents after the import, {read} were read"
            ))));
        }
        let written = written.get(collection).copied().unwrap_or(0);
        report.collections.push(CollectionCopy { collection: collection.clone(), read, written });
    }
    Ok(report)
}

async fn commit(target: &dyn Store, batch: &mut Vec<(String, Write)>, written: &mut HashMap<String, usize>) -> Result<(), ImportError> {
    if batch.is_empty() {
        return Ok(());
    }
    let (collections, writes): (Vec<String>, Vec<Write>) = std::mem::take(batch).into_iter().unzip();
    target.batch(writes).await.map_err(ImportError::Store)?;
    for collection in collections {
        *written.entry(collection).or_default() += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemoryStore;
    use serde_json::json;
    use std::io::Write as _;

    const SECRET: &str = "secret-token-value";

    fn header() -> String {
        json!({ "format": FORMAT, "exportedAt": "2026-12-18T09:30:00.000Z", "collections": COLLECTIONS }).to_string()
    }

    fn doc(path: &str, data: Value) -> String {
        json!({ "path": path, "data": data }).to_string()
    }

    fn footer(counts: &[(&str, usize)]) -> String {
        let mut all: BTreeMap<String, usize> = COLLECTIONS.iter().map(|c| (c.to_string(), 0)).collect();
        all.extend(counts.iter().map(|(c, n)| (c.to_string(), *n)));
        let documents: usize = all.values().sum();
        json!({ "end": true, "documents": documents, "counts": all }).to_string()
    }

    /// The lines joined with `\n`, ending with one, in a file of a fresh directory.
    fn file(lines: &[String]) -> (tempfile::TempDir, std::path::PathBuf) {
        let mut text = lines.join("\n");
        text.push('\n');
        raw_file(text.as_bytes())
    }

    fn raw_file(bytes: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("export.jsonl");
        std::fs::File::create(&path).unwrap().write_all(bytes).unwrap();
        (dir, path)
    }

    fn all() -> Vec<String> {
        COLLECTIONS.iter().map(|c| c.to_string()).collect()
    }

    fn valid_lines() -> Vec<String> {
        vec![
            header(),
            doc("users/anon-1", json!({ "tokens": [SECRET], "at": { "$timestamp": "2026-01-01T00:00:00.000Z" } })),
            doc("users/anon-2", json!({})),
            doc("system/health", json!({ "ok": true })),
            footer(&[("users", 2), ("system", 1)]),
        ]
    }

    /// The error of the first pass over these lines; it never quotes the file.
    fn refused(lines: &[String]) -> FileError {
        let (_dir, path) = file(lines);
        let error = validate_file(&path, &all()).expect_err("the file must be refused");
        assert!(!error.to_string().contains(SECRET), "{error}");
        error
    }

    #[test]
    fn a_valid_file_is_summed_up() {
        let (_dir, path) = file(&valid_lines());
        let summary = validate_file(&path, &all()).unwrap();
        assert_eq!(summary.exported_at, "2026-12-18T09:30:00.000Z");
        assert_eq!(summary.collections, all());
        assert_eq!(summary.documents, 3);
        assert_eq!(summary.counts["users"], 2);
        assert_eq!(summary.counts["system"], 1);
        assert_eq!(summary.counts["audit"], 0);
        assert!(!summary.holds_dev_marker);
        // the footer may end the file without a newline
        let (_dir, path) = raw_file(valid_lines().join("\n").as_bytes());
        assert_eq!(validate_file(&path, &all()).unwrap().documents, 3);
    }

    #[test]
    fn the_mark_of_the_fake_backend_is_reported() {
        let mut lines = valid_lines();
        lines[3] = doc(DEV_MARKER_PATH, json!({ "fake": true }));
        let (_dir, path) = file(&lines);
        assert!(validate_file(&path, &all()).unwrap().holds_dev_marker);
    }

    #[test]
    fn the_header() {
        let cases: Vec<(Vec<String>, usize, &str)> = vec![
            (vec![], 1, "empty"),
            (vec![String::new()], 1, "an empty line"),
            (vec![format!("{{\"format\":\"{SECRET}\"")], 1, "not valid JSON"),
            (vec![json!([FORMAT]).to_string()], 1, "not a JSON object"),
            (vec![json!({ "format": "lepsi-rozvrh/users-backup@1", "collections": [] }).to_string()], 1, "not a header"),
            (vec![json!({ "format": FORMAT, "exportedAt": "2026-12-18T09:30:00Z", "collections": [], "x": SECRET }).to_string()], 1, "exactly"),
            (vec![json!({ "format": FORMAT, "exportedAt": SECRET, "collections": [] }).to_string()], 1, "exportedAt"),
            (vec![json!({ "format": FORMAT, "exportedAt": "2026-12-18T09:30:00Z", "collections": "users" }).to_string()], 1, "not a list"),
            (vec![json!({ "format": FORMAT, "exportedAt": "2026-12-18T09:30:00Z", "collections": [1] }).to_string()], 1, "not a name"),
            (vec![json!({ "format": FORMAT, "exportedAt": "2026-12-18T09:30:00Z", "collections": ["users", "notes"] }).to_string()], 1, "collection notes is not one this server keeps"),
            (vec![json!({ "format": FORMAT, "exportedAt": "2026-12-18T09:30:00Z", "collections": ["users", "users"] }).to_string()], 1, "listed twice"),
        ];
        for (lines, line, reason) in cases {
            let error = if lines.is_empty() {
                let (_dir, path) = raw_file(b"");
                validate_file(&path, &all()).unwrap_err()
            } else {
                refused(&lines)
            };
            assert_eq!(error.line, line, "{error}");
            assert!(error.reason.contains(reason), "{reason}: {error}");
        }
    }

    #[test]
    fn every_document_line() {
        let cases: Vec<(String, &str)> = vec![
            (String::new(), "an empty line"),
            (format!("{{\"path\":\"users/a\",\"data\":{{\"t\":\"{SECRET}\""), "not valid JSON (column"),
            (json!([SECRET]).to_string(), "not a JSON object"),
            (json!({ "data": { "t": SECRET } }).to_string(), "exactly path and data"),
            (json!({ "path": "users/a", "data": {}, "extra": SECRET }).to_string(), "exactly path and data"),
            (json!({ "path": 5, "data": {} }).to_string(), "path is not a string"),
            (doc("users", json!({})), "<collection>/<id>"),
            (doc("users/", json!({})), "<collection>/<id>"),
            (doc("/a", json!({})), "<collection>/<id>"),
            (doc("users/a/tokens/t", json!({})), "<collection>/<id>"),
            (doc("notes/a", json!({ "t": SECRET })), "collection notes is not one this server keeps"),
            (json!({ "path": "users/a", "data": [SECRET] }).to_string(), "users/a: data is not a JSON object"),
            (json!({ "path": "users/a", "data": null }).to_string(), "users/a: data is not a JSON object"),
            (doc("users/a", json!({ "t": SECRET, "m": { "$increment": 1 } })), "users/a: field m: an object with the single key $increment"),
            (doc("users/a", json!({ "at": { "$timestamp": SECRET } })), "users/a: field at: a $timestamp that is not an RFC 3339 time"),
        ];
        for (line, reason) in cases {
            let mut lines = valid_lines();
            lines.insert(2, line);
            let error = refused(&lines);
            assert_eq!(error.line, 3, "{reason}: {error}");
            assert!(error.reason.contains(reason), "{reason}: {error}");
        }
    }

    #[test]
    fn a_collection_of_the_server_that_the_header_does_not_list() {
        let header = json!({ "format": FORMAT, "exportedAt": "2026-12-18T09:30:00Z", "collections": ["users"] }).to_string();
        let lines = vec![header, doc("users/a", json!({})), doc("runs/r", json!({})), json!({ "end": true, "documents": 2, "counts": { "users": 1 } }).to_string()];
        let (_dir, path) = file(&lines);
        let error = validate_file(&path, &["users".to_string()]).unwrap_err();
        assert_eq!((error.line, error.reason.as_str()), (3, "collection runs is not listed in the header"));
        // and what is to be imported must be in the header
        let (_dir, path) = file(&[lines[0].clone(), lines[1].clone(), lines[3].replace("2", "1")]);
        assert!(validate_file(&path, &["users".to_string()]).is_ok());
        let error = validate_file(&path, &all()).unwrap_err();
        assert_eq!((error.line, error.reason.as_str()), (1, "the export holds no collection userMigrations"));
    }

    #[test]
    fn a_path_twice() {
        let mut lines = valid_lines();
        lines.insert(4, doc("users/anon-1", json!({})));
        let error = refused(&lines);
        assert_eq!((error.line, error.reason.as_str()), (5, "users/anon-1 appears twice (first on line 2)"));
    }

    #[test]
    fn the_footer() {
        let shape: &str = "the footer must be";
        let cases: Vec<(String, &str)> = vec![
            (json!({ "end": false, "documents": 3, "counts": {} }).to_string(), shape),
            (json!({ "end": true, "documents": 3 }).to_string(), shape),
            (json!({ "end": true, "documents": "3", "counts": {} }).to_string(), shape),
            (json!({ "end": true, "documents": 3, "counts": [] }).to_string(), shape),
            (json!({ "end": true, "documents": 3, "counts": {}, "x": 1 }).to_string(), shape),
            (footer(&[("users", 2), ("system", 1), ("runs", 1)]), "the footer counts 4 documents, the file holds 3"),
            (footer(&[("users", 1), ("system", 2)]), "the footer counts 1 documents of users, the file holds 2"),
            (json!({ "end": true, "documents": 3, "counts": { "users": 2, "system": 1 } }).to_string(), "do not name the collections"),
        ];
        for (line, reason) in cases {
            let mut lines = valid_lines();
            lines[4] = line;
            let error = refused(&lines);
            assert_eq!(error.line, 5, "{reason}: {error}");
            assert!(error.reason.contains(reason), "{reason}: {error}");
        }
        // a count that is not a number
        let mut counts: BTreeMap<String, Value> = COLLECTIONS.iter().map(|c| (c.to_string(), json!(0))).collect();
        counts.insert("users".into(), json!(2));
        counts.insert("system".into(), json!("1"));
        let mut lines = valid_lines();
        lines[4] = json!({ "end": true, "documents": 3, "counts": counts }).to_string();
        assert!(refused(&lines).reason.contains(shape));
    }

    #[test]
    fn a_truncated_file_and_lines_after_the_footer() {
        let lines = valid_lines();
        // the footer is missing
        let error = refused(&lines[..4]);
        assert_eq!((error.line, error.reason.as_str()), (5, "the file ends without its footer: it is truncated"));
        // cut in the middle of a line
        let text = lines.join("\n");
        let (_dir, path) = raw_file(&text.as_bytes()[..text.len() - 20]);
        let error = validate_file(&path, &all()).unwrap_err();
        assert_eq!(error.line, 5);
        assert!(error.reason.starts_with("not valid JSON"), "{error}");
        // only the header
        let error = refused(&lines[..1]);
        assert_eq!(error.line, 2);
        // anything after the footer, even an empty line or another document
        for after in [String::new(), doc("users/anon-9", json!({ "t": SECRET })), lines[4].clone()] {
            let mut more = lines.clone();
            more.push(after);
            let error = refused(&more);
            assert_eq!((error.line, error.reason.as_str()), (6, "a line after the footer"));
        }
    }

    #[test]
    fn a_line_longer_than_the_limit() {
        let mut lines = valid_lines();
        lines[2] = doc("users/anon-2", json!({ "t": "x".repeat(300) }));
        let (_dir, path) = file(&lines);
        let mut reader = ExportReader::open_with_limit(&path, 256).unwrap();
        assert!(reader.next_document().unwrap().is_some());
        let error = reader.next_document().unwrap_err();
        assert_eq!((error.line, error.reason.as_str()), (3, "longer than 256 bytes"));
        assert!(ExportReader::open_with_limit(&path, 400).is_ok());
    }

    #[test]
    fn a_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let error = validate_file(&dir.path().join("nope.jsonl"), &all()).unwrap_err();
        assert_eq!(error.line, 0);
        assert!(error.to_string().starts_with("cannot open"), "{error}");
    }

    #[tokio::test]
    async fn the_second_pass_writes_the_wanted_collections_in_batches() {
        let mut lines = vec![header()];
        for i in 0..(2 * BATCH_WRITES + 7) {
            lines.push(doc(&format!("users/u{i:04}"), json!({ "n": i })));
        }
        lines.push(doc("runs/r1", json!({ "ok": true })));
        lines.push(footer(&[("users", 2 * BATCH_WRITES + 7), ("runs", 1)]));
        let (_dir, path) = file(&lines);
        let target = MemoryStore::new();
        let wanted = vec!["users".to_string(), "audit".to_string()];
        validate_file(&path, &wanted).unwrap();
        let report = import_file(&path, &target, &wanted).await.unwrap();
        assert_eq!(
            report.collections,
            vec![
                CollectionCopy { collection: "users".into(), read: 2 * BATCH_WRITES + 7, written: 2 * BATCH_WRITES + 7 },
                CollectionCopy { collection: "audit".into(), read: 0, written: 0 },
            ]
        );
        assert_eq!(target.count("users", Query::new()).await.unwrap(), 2 * BATCH_WRITES + 7);
        assert_eq!(target.get("users/u0400").await.unwrap(), Some(json!({ "n": 400 })));
        assert_eq!(target.count("runs", Query::new()).await.unwrap(), 0, "not wanted");
    }

    #[tokio::test]
    async fn the_second_pass_never_writes_the_mark_of_the_fake_backend() {
        let mut lines = valid_lines();
        lines[3] = doc(DEV_MARKER_PATH, json!({ "fake": true }));
        let (_dir, path) = file(&lines);
        let target = MemoryStore::new();
        let error = import_file(&path, &target, &all()).await.unwrap_err().to_string();
        assert!(error.contains("line 4") && error.contains(DEV_MARKER_PATH), "{error}");
        assert_eq!(target.get(DEV_MARKER_PATH).await.unwrap(), None);
    }
}
