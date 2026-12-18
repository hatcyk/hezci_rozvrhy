//! SQL in paths, collections, field names and values is data.
use crate::support::*;
use lepsi_rozvrh_server::sqlite_store::SqliteStore;
use lepsi_rozvrh_server::store::*;
use rusqlite::Connection;
use serde_json::{json, Value};

const EVIL: &[&str] = &[
    "'; DROP TABLE docs; --",
    "\"; DROP TABLE meta; --",
    "x' OR '1'='1",
    "x'); DELETE FROM docs; --",
    "?1",
    ":name",
    "$x",
    "@v",
    "%",
    "_",
    "' || (SELECT data FROM docs LIMIT 1) || '",
    "\\'; DROP TABLE docs; --",
    "Robert'); DROP TABLE docs;--",
];

fn tables_survive(path: &std::path::Path, expected_docs: i64) {
    let raw = Connection::open(path).unwrap();
    for t in ["docs", "meta"] {
        let n: i64 = raw.query_row("SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?1", [t], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "table {t} is gone");
    }
    let n: i64 = raw.query_row("SELECT count(*) FROM docs", [], |r| r.get(0)).unwrap();
    assert_eq!(n, expected_docs);
}

#[tokio::test]
async fn sql_fragments_in_paths_collections_and_values_are_stored_literally() {
    let fx = Fx::file();
    let mem = MemoryStore::new();
    let mut n = 0;
    for (i, evil) in EVIL.iter().enumerate() {
        for path in [format!("users/{evil}"), format!("{evil}/doc{i}"), format!("c{i}/{evil}/sub/{evil}")] {
            let data = json!({ "name": evil, "nested": { *evil: evil }, "list": [evil], evil.to_string(): 1 });
            for s in [&fx as &dyn Store, &mem as &dyn Store] {
                s.set(&path, data.clone()).await.unwrap();
                s.update(&path, json!({ "touched": evil, "n": increment(1) })).await.unwrap();
            }
            n += 1;
            let got = fx.get_doc(&path).await.unwrap().unwrap();
            assert_eq!(got.path, path);
            assert_eq!(got.data, mem.get(&path).await.unwrap().unwrap());
            assert_eq!(got.data["name"], json!(evil));
            assert_eq!(got.data["touched"], json!(evil));
            assert_eq!(got.data["n"], json!(1));
        }
    }
    let evil_collection = "users'; DROP TABLE docs; --";
    let added = fx.add(evil_collection, json!({ "x": 1 })).await.unwrap();
    assert!(added.starts_with(&format!("{evil_collection}/")));
    n += 1;
    assert_eq!(fx.count(evil_collection, Query::new()).await.unwrap(), 1);
    assert_eq!(fx.list("users", Query::new()).await.unwrap().len(), EVIL.len(), "list(users) must only give users/*");
    for evil in EVIL {
        let q = Query::new().filter("name", Op::Eq, json!(evil)).filter(evil, Op::Ne, json!(evil)).order(evil, Dir::Desc).select(&[evil]);
        let a = fx.list("users", q.clone()).await.unwrap();
        let b = mem.list("users", q).await.unwrap();
        assert_eq!(a.len(), b.len());
        let q = Query::new().filter("name", Op::Eq, json!(evil));
        let hit = fx.list("users", q.clone()).await.unwrap();
        assert_eq!(hit.len(), 1, "{evil}");
        assert_eq!(hit.len(), mem.list("users", q).await.unwrap().len());
        // a fragment as a collection that does not exist
        let as_collection = fx.list(evil, Query::new()).await.unwrap();
        assert_eq!(as_collection.len(), mem.list(evil, Query::new()).await.unwrap().len());
        assert!(as_collection.iter().all(|d| d.path.starts_with(&format!("{evil}/"))), "{evil}");
        assert!(fx.get_doc(&format!("{evil}")).await.unwrap().is_none());
    }
    fx.delete("users/'; DROP TABLE docs; --").await.unwrap();
    n -= 1;
    let precondition = Precondition { path: "users/x' OR '1'='1".into(), version: Some("1' OR '1'='1".into()) };
    assert!(!fx.commit(vec![Write::Delete { path: "users/x' OR '1'='1".into() }], vec![precondition]).await.unwrap());
    assert!(fx.get_doc("users/x' OR '1'='1").await.unwrap().is_some());
    let _: Value = json!(null);
    tables_survive(&fx.db_path().unwrap(), n);
}

#[tokio::test]
async fn sql_fragments_survive_reopening_and_in_memory_stores() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    {
        let s = SqliteStore::open(&path).unwrap();
        s.set("users/'; DROP TABLE docs; --", json!({ "v": "'; DROP TABLE meta; --" })).await.unwrap();
    }
    let s = SqliteStore::open(&path).unwrap();
    assert_eq!(s.get("users/'; DROP TABLE docs; --").await.unwrap().unwrap(), json!({ "v": "'; DROP TABLE meta; --" }));
    tables_survive(&path, 1);
    let m = SqliteStore::open_in_memory().unwrap();
    m.set("a'; DROP TABLE docs; --/b", json!({ "x": 1 })).await.unwrap();
    assert_eq!(m.count("a'; DROP TABLE docs; --", Query::new()).await.unwrap(), 1);
    m.set("later/ok", json!({})).await.unwrap();
}
