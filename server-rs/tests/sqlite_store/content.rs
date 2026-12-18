//! Odd paths, big and deep documents, number extremes, many documents.
use crate::support::*;
use lepsi_rozvrh_server::store::*;
use serde_json::{json, Value};
use std::time::Instant;

fn stores() -> Vec<(&'static str, Fx)> {
    vec![("file", Fx::file()), ("memory", Fx::memory())]
}

fn plain(docs: Vec<Doc>) -> Vec<(String, String, Value)> {
    docs.into_iter().map(|d| (d.path, d.id, d.data)).collect()
}

// ------------------------------------------------------------------ paths and ids

fn odd_ids() -> Vec<String> {
    vec![
        "with space".into(),
        "it's".into(),
        "say \"hi\"".into(),
        "100%".into(),
        "a_b".into(),
        "a%_b".into(),
        "back\\slash".into(),
        "čeština-é-日本語-😀".into(),
        "nul\0inside".into(),
        "\0".into(),
        "tab\there".into(),
        "new\nline".into(),
        "a.b.c".into(),
        "$dollar".into(),
        "x".repeat(10_000),
        "y".repeat(300_000),
        " ".into(),
        "..".into(),
        "".into(),
    ]
}

#[tokio::test]
async fn odd_ids_roundtrip_and_list_like_memory_store() {
    for (label, fx) in stores() {
        let mem = MemoryStore::new();
        for (i, id) in odd_ids().iter().enumerate() {
            let path = format!("users/{id}");
            let data = json!({ "i": i, "id": id });
            for s in [&fx as &dyn Store, &mem as &dyn Store] {
                s.set(&path, data.clone()).await.unwrap_or_else(|e| panic!("{label}: set of id #{i} ({} chars): {e:?}", id.len()));
            }
            let got = fx.get_doc(&path).await.unwrap().unwrap_or_else(|| panic!("{label}: id #{i} ({:?}) not found again", id.chars().take(20).collect::<String>()));
            assert_eq!(got.path, path, "{label} #{i}");
            assert_eq!(got.id, *id, "{label} #{i}");
            assert_eq!(got.data, data, "{label} #{i}");
        }
        let a = plain(fx.list("users", Query::new()).await.unwrap());
        let b = plain(mem.list("users", Query::new()).await.unwrap());
        assert_eq!(a.len(), odd_ids().len(), "{label}");
        assert_eq!(a, b, "{label}: list differs from MemoryStore");
        for (i, id) in odd_ids().iter().enumerate() {
            fx.update(&format!("users/{id}"), json!({ "n": increment(1) })).await.unwrap();
            assert_eq!(fx.get(&format!("users/{id}")).await.unwrap().unwrap()["n"], 1, "{label} #{i}");
            fx.delete(&format!("users/{id}")).await.unwrap();
            assert!(fx.get_doc(&format!("users/{id}")).await.unwrap().is_none(), "{label} #{i} not deleted");
        }
        assert_eq!(fx.count("users", Query::new()).await.unwrap(), 0, "{label}");
    }
}

#[tokio::test]
async fn ids_that_differ_only_by_nul_or_case_or_normalization_stay_apart() {
    for (label, fx) in stores() {
        let ids = ["a", "a\0", "a\0b", "A", "e\u{301}", "\u{e9}", "a ", " a"];
        for (i, id) in ids.iter().enumerate() {
            fx.set(&format!("c/{id}"), json!({ "i": i })).await.unwrap();
        }
        for (i, id) in ids.iter().enumerate() {
            assert_eq!(fx.get(&format!("c/{id}")).await.unwrap().unwrap()["i"], i, "{label}: {id:?}");
        }
        assert_eq!(fx.count("c", Query::new()).await.unwrap(), ids.len(), "{label}");
    }
}

#[tokio::test]
async fn odd_collection_names_and_deep_paths() {
    for (label, fx) in stores() {
        let mem = MemoryStore::new();
        let paths = [
            "a b/c d",
            "it's/x",
            "q\"q/x",
            "100%/x",
            "u_s/x",
            "back\\slash/x",
            "日本/ž",
            "nul\0/x",
            "/x",
            "x//y",
            "a/b/c/d/e/f/g",
            "lonely",
            "",
            "trailing/",
        ];
        for (i, p) in paths.iter().enumerate() {
            for s in [&fx as &dyn Store, &mem as &dyn Store] {
                s.set(p, json!({ "i": i })).await.unwrap();
            }
        }
        for p in paths {
            let a = fx.get_doc(p).await.unwrap();
            let b = mem.get_doc(p).await.unwrap();
            assert_eq!(a.as_ref().map(|d| (&d.path, &d.id, &d.data)), b.as_ref().map(|d| (&d.path, &d.id, &d.data)), "{label}: get_doc({p:?})");
            assert!(a.is_some(), "{label}: {p:?}");
        }
        for c in ["a b", "it's", "q\"q", "100%", "u_s", "back\\slash", "日本", "nul\0", "", "x/", "x", "a/b/c/d/e/f", "a/b/c/d/e", "lonely", "trailing", "100", "u", "%", "_", "nul"] {
            let a = plain(fx.list(c, Query::new()).await.unwrap());
            let b = plain(mem.list(c, Query::new()).await.unwrap());
            assert_eq!(a, b, "{label}: list({c:?})");
        }
    }
}

#[tokio::test]
async fn collections_that_are_prefixes_of_each_other_stay_apart() {
    for (label, fx) in stores() {
        let docs = [
            "users/a",
            "users/b",
            "users2/c",
            "users2/d",
            "user/e",
            "usersx/f",
            "users/x/tokens/t1",
            "users/x/tokens/t2",
            "users/x/tokens2/t3",
            "users/x",
            "users_/g",
            "users%/h",
            "Users/i",
            "users /j",
        ];
        for p in docs {
            fx.set(p, json!({ "p": p })).await.unwrap();
        }
        let ids = |docs: Vec<Doc>| docs.into_iter().map(|d| d.path).collect::<Vec<_>>();
        assert_eq!(ids(fx.list("users", Query::new()).await.unwrap()), vec!["users/a", "users/b", "users/x"], "{label}");
        assert_eq!(ids(fx.list("users2", Query::new()).await.unwrap()), vec!["users2/c", "users2/d"], "{label}");
        assert_eq!(ids(fx.list("users/x/tokens", Query::new()).await.unwrap()), vec!["users/x/tokens/t1", "users/x/tokens/t2"], "{label}");
        assert_eq!(ids(fx.list("users/x/tokens2", Query::new()).await.unwrap()), vec!["users/x/tokens2/t3"], "{label}");
        assert_eq!(ids(fx.list("users_", Query::new()).await.unwrap()), vec!["users_/g"], "{label}");
        assert_eq!(ids(fx.list("users%", Query::new()).await.unwrap()), vec!["users%/h"], "{label}");
        assert_eq!(ids(fx.list("user", Query::new()).await.unwrap()), vec!["user/e"], "{label}");
        assert_eq!(fx.count("users", Query::new()).await.unwrap(), 3, "{label}");
        assert!(fx.list("use", Query::new()).await.unwrap().is_empty(), "{label}");
        assert!(fx.list("users/", Query::new()).await.unwrap().is_empty(), "{label}");
        assert!(fx.list("users/x/tokens/t1", Query::new()).await.unwrap().is_empty(), "{label}");
        // deleting a parent keeps the subcollection
        fx.delete("users/x").await.unwrap();
        assert_eq!(fx.count("users/x/tokens", Query::new()).await.unwrap(), 2, "{label}");
    }
}

// ------------------------------------------------------------------ sizes

#[tokio::test]
async fn a_document_of_two_megabytes_roundtrips() {
    for (label, fx) in stores() {
        let big = "é€😀x".repeat(210_000); // about 2 MB of UTF-8
        assert!(big.len() > 2_000_000);
        let data = json!({ "blob": big, "list": (0..20_000).collect::<Vec<i32>>(), "n": 1 });
        fx.set("big/doc", data.clone()).await.unwrap();
        assert_eq!(fx.get("big/doc").await.unwrap().unwrap(), data, "{label}");
        fx.update("big/doc", json!({ "n": increment(1) })).await.unwrap();
        let again = fx.get("big/doc").await.unwrap().unwrap();
        assert_eq!(again["n"], 2, "{label}");
        assert_eq!(again["blob"], data["blob"], "{label}");
        let listed = fx.list("big", Query::new().filter("n", Op::Eq, json!(2))).await.unwrap();
        assert_eq!(listed.len(), 1, "{label}");
        let projected = fx.list("big", Query::new().select(&["n"])).await.unwrap();
        assert_eq!(projected[0].data, json!({ "n": 2 }), "{label}");
    }
}

fn nested(levels: usize) -> Value {
    let mut v = json!({ "leaf": 1 });
    for _ in 0..levels {
        v = json!({ "k": v });
    }
    v
}

#[tokio::test]
async fn nesting_of_100_levels_roundtrips() {
    for (label, fx) in stores() {
        let data = nested(100);
        fx.set("deep/a", data.clone()).await.unwrap();
        assert_eq!(fx.get("deep/a").await.unwrap().unwrap(), data, "{label}");
    }
}

/// serde_json refuses to parse deeper than 128 levels, so a document the store accepted can come
/// back as an error. Either the write must be refused, or the document must read back.
/// `MemoryStore` refuses it as well (STORAGE.md: both stores apply `MAX_DEPTH` in `stage_writes`).
#[tokio::test]
async fn nesting_of_200_levels_is_refused_or_reads_back() {
    for (label, fx) in stores() {
        let data = nested(200);
        let mem = MemoryStore::new();
        let refused = mem.set("deep/a", data.clone()).await;
        assert!(matches!(refused, Err(lepsi_rozvrh_server::error::AppError::BadRequest(_))), "{refused:?}");
        assert_eq!(mem.get("deep/a").await.unwrap(), None);
        match fx.set("deep/a", data.clone()).await {
            Err(e) => eprintln!("INFO {label}: a 200 level document is refused on write: {e:?}"),
            Ok(()) => {
                let got = fx.get_doc("deep/a").await;
                assert!(matches!(got, Ok(Some(ref d)) if d.data == data), "{label}: the write of a 200 level document succeeded but reading it gives {:?}", got.map(|d| d.map(|_| "doc")));
            }
        }
    }
}

/// One unreadable row must not take the neighbours with it when the store itself wrote it.
#[tokio::test]
async fn a_deep_document_does_not_break_the_collection() {
    for (label, fx) in stores() {
        fx.set("deep/ok", json!({ "n": 1 })).await.unwrap();
        let _ = fx.set("deep/bad", nested(200)).await;
        let listed = fx.list("deep", Query::new()).await;
        assert!(listed.is_ok(), "{label}: after storing a 200 level document list(\"deep\") fails: {:?}", listed.map(|d| d.len()));
        assert!(fx.get_doc("deep/ok").await.unwrap().is_some());
        let count = fx.count("deep", Query::new()).await;
        assert!(count.is_ok(), "{label}: count fails: {count:?}");
    }
}

// ------------------------------------------------------------------ numbers and values

#[tokio::test]
async fn number_extremes_roundtrip_like_memory_store() {
    for (label, fx) in stores() {
        let mem = MemoryStore::new();
        let data = json!({
            "imax": i64::MAX, "imin": i64::MIN, "umax": u64::MAX, "above": 9223372036854775808u64, "zero": 0,
            "f1e308": 1e308, "fmax": f64::MAX, "fmin": f64::MIN, "tiny": 5e-324, "minpos": f64::MIN_POSITIVE,
            "negzero": -0.0, "pi": std::f64::consts::PI, "sum": 0.1 + 0.2, "two": 2.0, "big_float_int": 1e15, "e": 1.7976931348623157e308,
            "list": [i64::MAX, 1.0, -0.0, u64::MAX],
        });
        for s in [&fx as &dyn Store, &mem as &dyn Store] {
            s.set("n/a", data.clone()).await.unwrap();
        }
        let got = fx.get("n/a").await.unwrap().unwrap();
        assert_eq!(got, data, "{label}");
        for k in ["imax", "imin", "umax", "above", "zero"] {
            assert_eq!(got[k].as_i64(), data[k].as_i64(), "{label} {k}");
            assert_eq!(got[k].as_u64(), data[k].as_u64(), "{label} {k}");
            assert!(!got[k].is_f64(), "{label}: {k} became a float");
        }
        for k in ["f1e308", "fmax", "fmin", "tiny", "minpos", "negzero", "pi", "sum", "two", "big_float_int", "e"] {
            assert!(got[k].is_f64(), "{label}: {k} is not a float after the roundtrip: {}", got[k]);
            assert_eq!(got[k].as_f64().unwrap().to_bits(), data[k].as_f64().unwrap().to_bits(), "{label}: {k} changed bits");
        }
        assert!(got["negzero"].as_f64().unwrap().is_sign_negative(), "{label}: -0.0 lost its sign");
        // queries and sentinels on the extremes give what MemoryStore gives
        for q in [
            Query::new().order("imax", Dir::Desc),
            Query::new().filter("umax", Op::Gt, json!(i64::MAX)),
            Query::new().filter("above", Op::Eq, json!(9223372036854775808u64)),
            Query::new().filter("tiny", Op::Gt, json!(0)),
            Query::new().filter("negzero", Op::Eq, json!(0)),
            Query::new().filter("two", Op::Eq, json!(2)),
            Query::new().filter("list", Op::ArrayContains, json!(1)),
        ] {
            assert_eq!(plain(fx.list("n", q.clone()).await.unwrap()), plain(mem.list("n", q.clone()).await.unwrap()), "{label}: {q:?}");
        }
        for s in [&fx as &dyn Store, &mem as &dyn Store] {
            s.update("n/a", json!({ "imax": increment(1), "imin": increment(-1), "umax": increment(1), "two": { "$increment": 0.5 }, "tiny": increment(1) })).await.unwrap();
        }
        assert_eq!(fx.get("n/a").await.unwrap().unwrap(), mem.get("n/a").await.unwrap().unwrap(), "{label}");
    }
}

#[tokio::test]
async fn keys_with_dots_dollars_and_unicode_roundtrip() {
    for (label, fx) in stores() {
        let mem = MemoryStore::new();
        let data = json!({
            "a.b": 1, "$set": 2, "$foo": { "$bar": 3 }, "": 4, " ": 5, "ключ": 6, "k\"q": 7, "k'q": 8, "k\\": 9, "k\0n": 10,
            "$increment": "not a number", "m": { "$increment": "x" }, "n": { "$delete": true, "other": 1 }, "o": { "$timestamp": 5 },
            "p": { "$serverTimestamp": true, "x": 1 }, "q": { "$arrayUnion": "no" }, "r": { "$unknown": [1, 2] },
        });
        for s in [&fx as &dyn Store, &mem as &dyn Store] {
            s.set("k/a", data.clone()).await.unwrap();
            s.set_merge("k/b", data.clone()).await.unwrap();
        }
        for p in ["k/a", "k/b"] {
            assert_eq!(fx.get(p).await.unwrap(), mem.get(p).await.unwrap(), "{label} {p}");
        }
        assert_eq!(fx.get("k/a").await.unwrap().unwrap()["$set"], 2, "{label}");
        let q = Query::new().filter("$foo.$bar", Op::Eq, json!(3));
        assert_eq!(plain(fx.list("k", q.clone()).await.unwrap()), plain(mem.list("k", q).await.unwrap()), "{label}");
        let q = Query::new().filter("a.b", Op::Eq, json!(1));
        assert_eq!(plain(fx.list("k", q.clone()).await.unwrap()), plain(mem.list("k", q).await.unwrap()), "{label}");
        for s in [&fx as &dyn Store, &mem as &dyn Store] {
            s.update("k/a", json!({ "ключ": 66, "$set": delete_field(), "x.$y": 1 })).await.unwrap();
        }
        assert_eq!(fx.get("k/a").await.unwrap(), mem.get("k/a").await.unwrap(), "{label}");
    }
}

#[tokio::test]
async fn strings_with_every_kind_of_character_roundtrip() {
    for (label, fx) in stores() {
        let all: String = (0u32..0x3000).filter_map(char::from_u32).collect::<String>() + "\u{10000}\u{1F600}\u{10FFFF}\u{FEFF}\u{2028}\u{2029}";
        let data = json!({ "all": all, "ctl": "\u{0}\u{1}\u{1f}\u{7f}", "quote": "\"'\\/", "empty": "" });
        fx.set("s/a", data.clone()).await.unwrap();
        assert_eq!(fx.get("s/a").await.unwrap().unwrap(), data, "{label}");
        let q = Query::new().filter("ctl", Op::Eq, json!("\u{0}\u{1}\u{1f}\u{7f}"));
        assert_eq!(fx.list("s", q).await.unwrap().len(), 1, "{label}");
    }
}

#[tokio::test]
async fn timestamps_roundtrip_and_order_by_instant() {
    for (label, fx) in stores() {
        fx.set("t/a", json!({ "at": { "$timestamp": "2026-01-01T00:00:00Z" } })).await.unwrap();
        fx.set("t/b", json!({ "at": { "$timestamp": "2026-01-01T00:00:00.500Z" } })).await.unwrap();
        fx.set("t/c", json!({ "at": { "$timestamp": "2025-12-31T23:59:59.999Z" } })).await.unwrap();
        let ids: Vec<String> = fx.list("t", Query::new().order("at", Dir::Asc)).await.unwrap().into_iter().map(|d| d.id).collect();
        assert_eq!(ids, vec!["c", "a", "b"], "{label}");
        assert_eq!(fx.get("t/a").await.unwrap().unwrap()["at"], json!({ "$timestamp": "2026-01-01T00:00:00Z" }), "{label}: stored as written");
    }
}

// ------------------------------------------------------------------ many documents

#[tokio::test]
async fn five_thousand_documents_list_with_a_limit_returns_the_right_ten() {
    for (label, fx) in stores() {
        let mem = MemoryStore::new();
        let t = Instant::now();
        for chunk in 0..10 {
            let writes: Vec<Write> = (0..500)
                .map(|i| {
                    let n = chunk * 500 + i;
                    Write::Set { path: format!("big/d{n:05}"), data: json!({ "n": n, "even": n % 2 == 0, "s": format!("s{}", 4999 - n), "pad": "x".repeat(100) }), merge: false }
                })
                .collect();
            fx.batch(writes.clone()).await.unwrap();
            mem.batch(writes).await.unwrap();
        }
        // another collection with a similar name must not leak in
        fx.set("big2/zz", json!({ "n": -1 })).await.unwrap();
        fx.set("big/d00000/sub/x", json!({ "n": -1 })).await.unwrap();
        let written = t.elapsed();

        let t = Instant::now();
        let first = fx.list("big", Query::new().limit(10)).await.unwrap();
        let t_limit = t.elapsed();
        assert_eq!(first.iter().map(|d| d.id.clone()).collect::<Vec<_>>(), (0..10).map(|n| format!("d{n:05}")).collect::<Vec<_>>(), "{label}");

        let t = Instant::now();
        let ordered = fx.list("big", Query::new().order("n", Dir::Desc).limit(10)).await.unwrap();
        let t_order = t.elapsed();
        assert_eq!(ordered.iter().map(|d| d.data["n"].as_i64().unwrap()).collect::<Vec<_>>(), (4990..5000).rev().collect::<Vec<_>>(), "{label}");

        let after = fx.list("big", Query::new().order("n", Dir::Asc).start_after(vec![json!(2499)]).limit(10)).await.unwrap();
        assert_eq!(after.iter().map(|d| d.data["n"].as_i64().unwrap()).collect::<Vec<_>>(), (2500..2510).collect::<Vec<_>>(), "{label}");

        let filtered = fx.list("big", Query::new().filter("even", Op::Eq, json!(true)).filter("n", Op::Ge, json!(1000)).limit(10)).await.unwrap();
        assert_eq!(filtered.iter().map(|d| d.data["n"].as_i64().unwrap()).collect::<Vec<_>>(), (0..10).map(|i| 1000 + 2 * i).collect::<Vec<_>>(), "{label}");

        assert_eq!(fx.count("big", Query::new()).await.unwrap(), 5000, "{label}");
        let t = Instant::now();
        let one = fx.get_doc("big/d02500").await.unwrap().unwrap();
        let t_get = t.elapsed();
        assert_eq!(one.data["n"], 2500);

        for q in [Query::new().limit(10), Query::new().order("s", Dir::Asc).limit(10), Query::new().filter("n", Op::Lt, json!(30)).order("n", Dir::Desc)] {
            assert_eq!(plain(fx.list("big", q.clone()).await.unwrap()), plain(mem.list("big", q.clone()).await.unwrap()), "{label}: {q:?}");
        }
        eprintln!("INFO {label}: 5000 docs written in {written:?}; list(limit 10) {t_limit:?}; ordered limit 10 {t_order:?}; get_doc {t_get:?}");
    }
}

#[tokio::test]
async fn writing_1000_documents_one_commit_each_is_not_slow_on_a_file() {
    let fx = Fx::file();
    let t = Instant::now();
    for i in 0..1000 {
        fx.set(&format!("log/{i}"), json!({ "i": i })).await.unwrap();
    }
    let took = t.elapsed();
    eprintln!("INFO 1000 single-document commits on a file: {took:?}");
    assert_eq!(fx.count("log", Query::new()).await.unwrap(), 1000);
    assert!(took.as_secs() < 30, "{took:?}");
}
