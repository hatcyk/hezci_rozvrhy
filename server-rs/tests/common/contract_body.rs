use chrono::{TimeZone, Utc};
use lepsi_rozvrh_server::error::AppError;
use lepsi_rozvrh_server::store::*;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::Arc;

fn ids(docs: &[Doc]) -> Vec<String> {
    docs.iter().map(|d| d.id.clone()).collect()
}

async fn seed(s: &S, items: &[(&str, Value)]) {
    for (p, v) in items {
        s.set(p, v.clone()).await.unwrap();
    }
}

// ------------------------------------------------------------------ set / get

#[tokio::test]
async fn get_missing_is_none() {
    let s = fresh();
    assert!(s.get("users/x").await.unwrap().is_none());
    assert!(s.get_doc("users/x").await.unwrap().is_none());
}

#[tokio::test]
async fn doc_has_path_id_and_data() {
    let s = fresh();
    s.set("users/a/tokens/t1", json!({ "k": 1 })).await.unwrap();
    let d = s.get_doc("users/a/tokens/t1").await.unwrap().unwrap();
    assert_eq!(d.path, "users/a/tokens/t1");
    assert_eq!(d.id, "t1");
    assert_eq!(d.data, json!({ "k": 1 }));
}

#[tokio::test]
async fn set_replaces_the_whole_document() {
    let s = fresh();
    s.set("c/a", json!({ "x": 1, "n": { "p": 1, "q": 2 } })).await.unwrap();
    s.set("c/a", json!({ "y": 2, "n": { "p": 9 } })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "y": 2, "n": { "p": 9 } }));
}

#[tokio::test]
async fn set_merge_on_missing_document_creates_it() {
    let s = fresh();
    s.set_merge("c/a", json!({ "x": 1 })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "x": 1 }));
}

#[tokio::test]
async fn set_merge_keeps_other_top_level_fields() {
    let s = fresh();
    s.set("c/a", json!({ "x": 1, "y": 2 })).await.unwrap();
    s.set_merge("c/a", json!({ "y": 3, "z": 4 })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "x": 1, "y": 3, "z": 4 }));
}

#[tokio::test]
async fn set_merge_merges_nested_maps_deeply_like_firestore() {
    // Firestore set(..., {merge: true}) merges nested maps: siblings are kept.
    let s = fresh();
    s.set("c/a", json!({ "nested": { "a": 1, "b": 2, "deep": { "m": 1, "n": 2 } } })).await.unwrap();
    s.set_merge("c/a", json!({ "nested": { "b": 3, "c": 4, "deep": { "n": 9 } } })).await.unwrap();
    assert_eq!(
        s.get("c/a").await.unwrap().unwrap(),
        json!({ "nested": { "a": 1, "b": 3, "c": 4, "deep": { "m": 1, "n": 9 } } })
    );
}

#[tokio::test]
async fn set_merge_replaces_arrays_instead_of_merging() {
    let s = fresh();
    s.set("c/a", json!({ "arr": [1, 2, 3] })).await.unwrap();
    s.set_merge("c/a", json!({ "arr": [9] })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "arr": [9] }));
}

#[tokio::test]
async fn set_merge_with_nested_increment_keeps_siblings() {
    let s = fresh();
    s.set("c/a", json!({ "stats": { "n": 1, "other": "keep" } })).await.unwrap();
    s.set_merge("c/a", json!({ "stats": { "n": increment(2) } })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "stats": { "n": 3, "other": "keep" } }));
}

#[tokio::test]
async fn set_merge_with_delete_field_removes_only_that_field() {
    let s = fresh();
    s.set("c/a", json!({ "x": 1, "y": 2 })).await.unwrap();
    s.set_merge("c/a", json!({ "x": delete_field() })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "y": 2 }));
}

#[tokio::test]
async fn set_merge_with_nested_delete_field_removes_nested_field() {
    let s = fresh();
    s.set("c/a", json!({ "n": { "x": 1, "y": 2 } })).await.unwrap();
    s.set_merge("c/a", json!({ "n": { "x": delete_field() } })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "n": { "y": 2 } }));
}

#[tokio::test]
async fn set_merge_deep_scenario_matches_rest_encoding() {
    // Same data as firestore_rest::set_merge_deep_mask_with_nested_sentinels_and_empty_map:
    // mask a.b.c, a.b.d, a.f, a.t, g; transforms a.e, only.n.
    let s = fresh();
    let at = Utc.with_ymd_and_hms(2026, 3, 4, 5, 6, 7).unwrap();
    set_clock(&s, at);
    s.set(
        "c/a",
        json!({
            "a": { "b": { "c": 0, "d": { "old": 1 }, "keep": 1 }, "e": 5, "f": 1, "keep": 2 },
            "g": [1, 2],
            "only": { "n": 1, "keep": 3 },
            "top": 4
        }),
    )
    .await
    .unwrap();
    s.set_merge(
        "c/a",
        json!({
            "a": { "b": { "c": 1, "d": {} }, "e": increment(2), "f": delete_field(), "t": { "$timestamp": "2026-01-01T00:00:00Z" } },
            "g": [{ "x": 1 }],
            "only": { "n": server_timestamp() }
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        s.get("c/a").await.unwrap().unwrap(),
        json!({
            "a": { "b": { "c": 1, "d": {}, "keep": 1 }, "e": 7, "keep": 2, "t": { "$timestamp": "2026-01-01T00:00:00Z" } },
            "g": [{ "x": 1 }],
            "only": { "n": ts(at), "keep": 3 },
            "top": 4
        })
    );
}

#[tokio::test]
async fn set_merge_into_a_non_map_field_replaces_it_with_a_map() {
    let s = fresh();
    s.set("c/a", json!({ "n": "text" })).await.unwrap();
    s.set_merge("c/a", json!({ "n": { "k": 1 } })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "n": { "k": 1 } }));
}

#[tokio::test]
async fn set_resolves_server_timestamp_nested() {
    let s = fresh();
    let at = Utc.with_ymd_and_hms(2026, 5, 6, 7, 8, 9).unwrap();
    set_clock(&s, at);
    s.set("c/a", json!({ "created": server_timestamp(), "inner": { "t": server_timestamp() } })).await.unwrap();
    let d = s.get("c/a").await.unwrap().unwrap();
    assert_eq!(d["created"], ts(at));
    assert_eq!(d["inner"]["t"], ts(at));
    assert_eq!(as_ts(&d["created"]), Some(at));
}

#[tokio::test]
async fn timestamps_roundtrip_and_as_ts_rejects_other_values() {
    let at = Utc.with_ymd_and_hms(2026, 5, 6, 7, 8, 9).unwrap();
    assert_eq!(ts(at), json!({ "$timestamp": "2026-05-06T07:08:09.000Z" }));
    assert_eq!(as_ts(&json!("2026-05-06T07:08:09.000Z")), None);
    assert_eq!(as_ts(&json!({ "$timestamp": 5 })), None);
    assert_eq!(as_ts(&json!({ "$timestamp": "garbage" })), None);
    let s = fresh();
    s.set("c/a", json!({ "t": ts(at) })).await.unwrap();
    assert_eq!(as_ts(&s.get("c/a").await.unwrap().unwrap()["t"]), Some(at));
}

// ------------------------------------------------------------------ update

#[tokio::test]
async fn update_of_missing_document_fails_and_creates_nothing() {
    let s = fresh();
    let err = s.update("c/missing", json!({ "x": 1 })).await.unwrap_err();
    assert!(matches!(err, AppError::NotFound(_)), "{err:?}");
    assert!(s.get("c/missing").await.unwrap().is_none());
    assert!(dump(&s).await.is_empty());
}

#[tokio::test]
async fn update_changes_only_given_fields() {
    let s = fresh();
    s.set("c/a", json!({ "x": 1, "y": 2 })).await.unwrap();
    s.update("c/a", json!({ "y": 5, "z": 6 })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "x": 1, "y": 5, "z": 6 }));
}

#[tokio::test]
async fn update_with_dotted_path_changes_nested_field_only() {
    let s = fresh();
    s.set("c/a", json!({ "n": { "a": 1, "b": 2 } })).await.unwrap();
    s.update("c/a", json!({ "n.b": 3, "n.c": 4 })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "n": { "a": 1, "b": 3, "c": 4 } }));
}

#[tokio::test]
async fn update_with_dotted_path_creates_missing_parents() {
    let s = fresh();
    s.set("c/a", json!({ "x": 1 })).await.unwrap();
    s.update("c/a", json!({ "a.b.c": 1 })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "x": 1, "a": { "b": { "c": 1 } } }));
}

#[tokio::test]
async fn update_with_map_value_replaces_the_map() {
    let s = fresh();
    s.set("c/a", json!({ "n": { "a": 1, "b": 2 } })).await.unwrap();
    s.update("c/a", json!({ "n": { "c": 3 } })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "n": { "c": 3 } }));
}

#[tokio::test]
async fn update_sentinels_on_dotted_paths() {
    let s = fresh();
    s.set("c/a", json!({ "stats": { "n": 1 }, "tags": { "list": ["a"] } })).await.unwrap();
    s.update(
        "c/a",
        json!({ "stats.n": increment(4), "stats.fresh": increment(2), "tags.list": array_union(vec![json!("b")]) }),
    )
    .await
    .unwrap();
    assert_eq!(
        s.get("c/a").await.unwrap().unwrap(),
        json!({ "stats": { "n": 5, "fresh": 2 }, "tags": { "list": ["a", "b"] } })
    );
}

#[tokio::test]
async fn update_delete_field_top_level_and_nested() {
    let s = fresh();
    s.set("c/a", json!({ "x": 1, "n": { "a": 1, "b": 2 } })).await.unwrap();
    s.update("c/a", json!({ "x": delete_field(), "n.a": delete_field() })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "n": { "b": 2 } }));
}

#[tokio::test]
async fn update_delete_of_absent_field_is_fine() {
    let s = fresh();
    s.set("c/a", json!({ "x": 1 })).await.unwrap();
    s.update("c/a", json!({ "nope": delete_field(), "p.q": delete_field() })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap()["x"], 1);
}

// ------------------------------------------------------------------ create / delete

#[tokio::test]
async fn create_conflict_returns_false_and_keeps_data() {
    let s = fresh();
    assert!(s.create("c/a", json!({ "v": 1 })).await.unwrap());
    assert!(!s.create("c/a", json!({ "v": 2 })).await.unwrap());
    assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "v": 1 }));
}

#[tokio::test]
async fn commit_create_conflict_is_a_conflict_error() {
    let s = fresh();
    s.set("c/a", json!({})).await.unwrap();
    let err = s.commit(vec![Write::Create { path: "c/a".into(), data: json!({}) }], vec![]).await.unwrap_err();
    assert!(matches!(err, AppError::Conflict(_)));
}

#[tokio::test]
async fn create_resolves_sentinels() {
    let s = fresh();
    let at = Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap();
    set_clock(&s, at);
    s.create("c/a", json!({ "t": server_timestamp(), "n": increment(3), "a": array_union(vec![json!(1)]) })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "t": ts(at), "n": 3, "a": [1] }));
}

#[tokio::test]
async fn create_after_delete_succeeds() {
    let s = fresh();
    assert!(s.create("c/a", json!({ "v": 1 })).await.unwrap());
    s.delete("c/a").await.unwrap();
    assert!(s.create("c/a", json!({ "v": 2 })).await.unwrap());
}

#[tokio::test]
async fn delete_of_missing_document_is_ok() {
    let s = fresh();
    s.delete("c/none").await.unwrap();
    s.set("c/a", json!({})).await.unwrap();
    s.delete("c/a").await.unwrap();
    s.delete("c/a").await.unwrap();
    assert!(s.get("c/a").await.unwrap().is_none());
}

#[tokio::test]
async fn delete_keeps_subcollection_documents() {
    // Firestore does not delete subcollections with their parent.
    let s = fresh();
    seed(&s, &[("users/a", json!({})), ("users/a/tokens/t1", json!({}))]).await;
    s.delete("users/a").await.unwrap();
    assert!(s.get("users/a/tokens/t1").await.unwrap().is_some());
}

// ------------------------------------------------------------------ sentinels

#[tokio::test]
async fn increment_on_missing_field_starts_from_zero() {
    let s = fresh();
    s.set("c/a", json!({})).await.unwrap();
    s.update("c/a", json!({ "n": increment(5), "neg": increment(-2) })).await.unwrap();
    let d = s.get("c/a").await.unwrap().unwrap();
    assert_eq!(d["n"], 5);
    assert_eq!(d["neg"], -2);
    assert!(d["n"].is_i64(), "integer stays an integer");
}

#[tokio::test]
async fn increment_accumulates_and_can_go_negative() {
    let s = fresh();
    s.set("c/a", json!({ "n": 10 })).await.unwrap();
    s.update("c/a", json!({ "n": increment(-3) })).await.unwrap();
    s.update("c/a", json!({ "n": increment(-10) })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap()["n"], -3);
}

#[tokio::test]
async fn increment_on_non_numeric_field_treats_it_as_zero() {
    let s = fresh();
    s.set("c/a", json!({ "n": "text" })).await.unwrap();
    s.update("c/a", json!({ "n": increment(2) })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap()["n"], 2);
}

#[tokio::test]
async fn increment_on_float_adds_numerically() {
    let s = fresh();
    s.set("c/a", json!({ "n": 1.5 })).await.unwrap();
    s.update("c/a", json!({ "n": increment(1) })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap()["n"].as_f64(), Some(2.5));
}

#[tokio::test]
async fn array_union_adds_only_missing_items_and_dedups_argument() {
    let s = fresh();
    s.set("c/a", json!({ "t": ["x", "y"] })).await.unwrap();
    s.update("c/a", json!({ "t": array_union(vec![json!("y"), json!("z"), json!("z")]) })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap()["t"], json!(["x", "y", "z"]));
}

#[tokio::test]
async fn array_union_on_missing_or_non_array_field_creates_array() {
    let s = fresh();
    s.set("c/a", json!({ "bad": "str" })).await.unwrap();
    s.update("c/a", json!({ "t": array_union(vec![json!(1), json!(1)]), "bad": array_union(vec![json!(2)]) })).await.unwrap();
    let d = s.get("c/a").await.unwrap().unwrap();
    assert_eq!(d["t"], json!([1]));
    assert_eq!(d["bad"], json!([2]));
}

#[tokio::test]
async fn array_union_compares_objects_by_value() {
    let s = fresh();
    s.set("c/a", json!({ "t": [{ "k": 1 }] })).await.unwrap();
    s.update("c/a", json!({ "t": array_union(vec![json!({ "k": 1 }), json!({ "k": 2 })]) })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap()["t"], json!([{ "k": 1 }, { "k": 2 }]));
}

#[tokio::test]
async fn array_remove_removes_all_occurrences() {
    let s = fresh();
    s.set("c/a", json!({ "t": ["a", "b", "a", "c", "a"] })).await.unwrap();
    s.update("c/a", json!({ "t": array_remove(vec![json!("a"), json!("zz")]) })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap()["t"], json!(["b", "c"]));
}

#[tokio::test]
async fn array_remove_on_missing_field_gives_empty_array() {
    let s = fresh();
    s.set("c/a", json!({})).await.unwrap();
    s.update("c/a", json!({ "t": array_remove(vec![json!(1)]) })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap()["t"], json!([]));
}

#[tokio::test]
async fn server_timestamp_uses_clock_and_changes_between_writes() {
    let s = fresh();
    let a = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let b = Utc.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).unwrap();
    s.set("c/a", json!({})).await.unwrap();
    set_clock(&s, a);
    s.update("c/a", json!({ "t": server_timestamp() })).await.unwrap();
    assert_eq!(as_ts(&s.get("c/a").await.unwrap().unwrap()["t"]), Some(a));
    set_clock(&s, b);
    s.update("c/a", json!({ "t": server_timestamp() })).await.unwrap();
    assert_eq!(as_ts(&s.get("c/a").await.unwrap().unwrap()["t"]), Some(b));
}

#[tokio::test]
async fn server_timestamp_without_fixed_clock_is_recent() {
    let s = fresh();
    let before = Utc::now();
    s.set("c/a", json!({ "t": server_timestamp() })).await.unwrap();
    let got = as_ts(&s.get("c/a").await.unwrap().unwrap()["t"]).unwrap();
    assert!(got >= before - chrono::Duration::seconds(1) && got <= Utc::now() + chrono::Duration::seconds(1));
}

#[tokio::test]
async fn sentinels_inside_nested_set_value_resolve() {
    let s = fresh();
    s.set("c/a", json!({ "n": { "count": increment(1), "tags": array_union(vec![json!("a")]) } })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "n": { "count": 1, "tags": ["a"] } }));
}

// ------------------------------------------------------------------ versions

#[tokio::test]
async fn version_changes_on_every_kind_of_write() {
    let s = fresh();
    s.set("c/a", json!({ "v": 1 })).await.unwrap();
    let mut seen = BTreeSet::new();
    seen.insert(s.get_doc("c/a").await.unwrap().unwrap().version);
    let steps: Vec<Write> = vec![
        Write::Set { path: "c/a".into(), data: json!({ "v": 1 }), merge: false },
        Write::Set { path: "c/a".into(), data: json!({ "v": 1 }), merge: true },
        Write::Update { path: "c/a".into(), fields: json!({ "v": 1 }) },
        Write::Update { path: "c/a".into(), fields: json!({ "w": 2 }) },
    ];
    for w in steps {
        s.commit(vec![w], vec![]).await.unwrap();
        let v = s.get_doc("c/a").await.unwrap().unwrap().version;
        assert!(seen.insert(v.clone()), "version {v} repeated");
    }
    // delete + recreate also yields a version never used before
    s.delete("c/a").await.unwrap();
    s.set("c/a", json!({ "v": 1 })).await.unwrap();
    assert!(seen.insert(s.get_doc("c/a").await.unwrap().unwrap().version));
}

#[tokio::test]
async fn version_is_stable_without_writes_and_per_document() {
    let s = fresh();
    s.set("c/a", json!({})).await.unwrap();
    s.set("c/b", json!({})).await.unwrap();
    let a1 = s.get_doc("c/a").await.unwrap().unwrap().version;
    let a2 = s.get_doc("c/a").await.unwrap().unwrap().version;
    let b = s.get_doc("c/b").await.unwrap().unwrap().version;
    assert_eq!(a1, a2);
    assert_ne!(a1, b);
    s.set("c/b", json!({ "x": 1 })).await.unwrap();
    assert_eq!(s.get_doc("c/a").await.unwrap().unwrap().version, a1, "writing b does not touch a");
}

#[tokio::test]
async fn list_returns_the_same_version_as_get_doc() {
    let s = fresh();
    s.set("c/a", json!({ "x": 1 })).await.unwrap();
    let listed = s.list("c", Query::new()).await.unwrap();
    assert_eq!(listed[0].version, s.get_doc("c/a").await.unwrap().unwrap().version);
}

// ------------------------------------------------------------------ preconditions and atomicity

#[tokio::test]
async fn precondition_with_matching_version_applies() {
    let s = fresh();
    s.set("c/a", json!({ "v": 1 })).await.unwrap();
    let v = s.get_doc("c/a").await.unwrap().unwrap().version;
    let ok = s
        .commit(
            vec![Write::Set { path: "c/a".into(), data: json!({ "v": 2 }), merge: false }],
            vec![Precondition { path: "c/a".into(), version: Some(v) }],
        )
        .await
        .unwrap();
    assert!(ok);
    assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "v": 2 }));
}

#[tokio::test]
async fn precondition_with_stale_version_writes_nothing() {
    let s = fresh();
    s.set("c/a", json!({ "v": 1 })).await.unwrap();
    let v = s.get_doc("c/a").await.unwrap().unwrap().version;
    s.update("c/a", json!({ "v": 2 })).await.unwrap();
    let ok = s
        .commit(
            vec![
                Write::Set { path: "c/a".into(), data: json!({ "v": 3 }), merge: false },
                Write::Set { path: "c/other".into(), data: json!({}), merge: false },
            ],
            vec![Precondition { path: "c/a".into(), version: Some(v) }],
        )
        .await
        .unwrap();
    assert!(!ok);
    assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "v": 2 }));
    assert!(s.get("c/other").await.unwrap().is_none());
}

#[tokio::test]
async fn precondition_must_not_exist() {
    let s = fresh();
    let pre = || vec![Precondition { path: "c/a".into(), version: None }];
    let w = || vec![Write::Set { path: "c/a".into(), data: json!({ "v": 1 }), merge: false }];
    assert!(s.commit(w(), pre()).await.unwrap(), "missing document: precondition holds");
    assert!(!s.commit(w(), pre()).await.unwrap(), "existing document: precondition fails");
}

#[tokio::test]
async fn precondition_on_deleted_document_requires_none() {
    let s = fresh();
    s.set("c/a", json!({})).await.unwrap();
    let v = s.get_doc("c/a").await.unwrap().unwrap().version;
    s.delete("c/a").await.unwrap();
    let stale = vec![Precondition { path: "c/a".into(), version: Some(v) }];
    assert!(!s.commit(vec![Write::Set { path: "c/a".into(), data: json!({}), merge: false }], stale).await.unwrap());
    assert!(s.get("c/a").await.unwrap().is_none());
}

#[tokio::test]
async fn precondition_on_another_document_than_the_written_one() {
    let s = fresh();
    s.set("c/lock", json!({})).await.unwrap();
    let v = s.get_doc("c/lock").await.unwrap().unwrap().version;
    let pre = vec![Precondition { path: "c/lock".into(), version: Some(v) }];
    assert!(s.commit(vec![Write::Set { path: "c/data".into(), data: json!({ "x": 1 }), merge: false }], pre).await.unwrap());
    assert!(s.get("c/data").await.unwrap().is_some());
}

#[tokio::test]
async fn multiple_preconditions_all_must_hold() {
    let s = fresh();
    s.set("c/a", json!({})).await.unwrap();
    s.set("c/b", json!({})).await.unwrap();
    let va = s.get_doc("c/a").await.unwrap().unwrap().version;
    let pre = vec![
        Precondition { path: "c/a".into(), version: Some(va) },
        Precondition { path: "c/b".into(), version: Some("stale".into()) },
    ];
    assert!(!s.commit(vec![Write::Delete { path: "c/a".into() }], pre).await.unwrap());
    assert!(s.get("c/a").await.unwrap().is_some());
}

#[tokio::test]
async fn commit_with_failing_update_leaves_nothing_written() {
    let s = fresh();
    s.set("c/keep", json!({ "v": 1 })).await.unwrap();
    let err = s
        .commit(
            vec![
                Write::Set { path: "c/new".into(), data: json!({ "v": 1 }), merge: false },
                Write::Set { path: "c/keep".into(), data: json!({ "v": 2 }), merge: false },
                Write::Delete { path: "c/keep".into() },
                Write::Update { path: "c/missing".into(), fields: json!({ "x": 1 }) },
            ],
            vec![],
        )
        .await;
    assert!(err.is_err());
    assert!(s.get("c/new").await.unwrap().is_none());
    assert_eq!(s.get("c/keep").await.unwrap().unwrap(), json!({ "v": 1 }));
}

#[tokio::test]
async fn commit_with_failing_create_leaves_nothing_written() {
    let s = fresh();
    s.set("c/exists", json!({ "v": 1 })).await.unwrap();
    let before = s.get_doc("c/exists").await.unwrap().unwrap().version;
    let err = s
        .commit(
            vec![
                Write::Set { path: "c/first".into(), data: json!({}), merge: false },
                Write::Create { path: "c/exists".into(), data: json!({ "v": 2 }) },
            ],
            vec![],
        )
        .await;
    assert!(matches!(err, Err(AppError::Conflict(_))));
    assert!(s.get("c/first").await.unwrap().is_none());
    assert_eq!(s.get_doc("c/exists").await.unwrap().unwrap().version, before);
}

#[tokio::test]
async fn batch_applies_in_order() {
    let s = fresh();
    s.batch(vec![
        Write::Set { path: "c/a".into(), data: json!({ "v": 1 }), merge: false },
        Write::Set { path: "c/a".into(), data: json!({ "v": 2 }), merge: false },
        Write::Set { path: "c/b".into(), data: json!({}), merge: false },
        Write::Delete { path: "c/b".into() },
    ])
    .await
    .unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "v": 2 }));
    assert!(s.get("c/b").await.unwrap().is_none());
}

#[tokio::test]
async fn update_of_document_created_earlier_in_the_same_batch_works() {
    // Firestore evaluates batch writes in order against the pending state.
    let s = fresh();
    let r = s
        .commit(
            vec![
                Write::Set { path: "c/a".into(), data: json!({ "v": 1 }), merge: false },
                Write::Update { path: "c/a".into(), fields: json!({ "v": 2 }) },
            ],
            vec![],
        )
        .await;
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "v": 2 }));
}

#[tokio::test]
async fn two_creates_of_the_same_path_in_one_batch_fail_atomically() {
    let s = fresh();
    let r = s
        .commit(
            vec![
                Write::Create { path: "c/a".into(), data: json!({ "v": 1 }) },
                Write::Create { path: "c/a".into(), data: json!({ "v": 2 }) },
            ],
            vec![],
        )
        .await;
    assert!(r.is_err());
    assert!(s.get("c/a").await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_creates_have_one_winner() {
    let s = Arc::new(fresh());
    let mut tasks = Vec::new();
    for i in 0..50 {
        let s = s.clone();
        tasks.push(tokio::spawn(async move { s.create("c/one", json!({ "i": i })).await.unwrap() }));
    }
    let mut wins = 0;
    for t in tasks {
        wins += t.await.unwrap() as usize;
    }
    assert_eq!(wins, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_precondition_commits_have_one_winner() {
    let s = Arc::new(fresh());
    s.set("c/a", json!({ "n": 0 })).await.unwrap();
    let v = s.get_doc("c/a").await.unwrap().unwrap().version;
    let mut tasks = Vec::new();
    for i in 0..40 {
        let s = s.clone();
        let v = v.clone();
        tasks.push(tokio::spawn(async move {
            s.commit(
                vec![Write::Set { path: "c/a".into(), data: json!({ "n": i }), merge: false }],
                vec![Precondition { path: "c/a".into(), version: Some(v) }],
            )
            .await
            .unwrap()
        }));
    }
    let mut wins = 0;
    for t in tasks {
        wins += t.await.unwrap() as usize;
    }
    assert_eq!(wins, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_increments_do_not_lose_updates() {
    let s = Arc::new(fresh());
    s.set("c/a", json!({ "n": 0 })).await.unwrap();
    let mut tasks = Vec::new();
    for _ in 0..100 {
        let s = s.clone();
        tasks.push(tokio::spawn(async move { s.update("c/a", json!({ "n": increment(1) })).await.unwrap() }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    assert_eq!(s.get("c/a").await.unwrap().unwrap()["n"], 100);
}

// ------------------------------------------------------------------ add

#[tokio::test]
async fn add_creates_unique_ids_in_the_collection() {
    let s = fresh();
    let mut seen = BTreeSet::new();
    for i in 0..200 {
        let p = s.add("logs", json!({ "i": i })).await.unwrap();
        assert!(p.starts_with("logs/"), "{p}");
        assert_eq!(p.matches('/').count(), 1);
        assert!(seen.insert(p.clone()), "duplicate id {p}");
        assert_eq!(s.get(&p).await.unwrap().unwrap()["i"], i);
    }
    assert_eq!(s.count("logs", Query::new()).await.unwrap(), 200);
}

#[tokio::test]
async fn add_in_a_nested_collection_and_with_sentinels() {
    let s = fresh();
    let at = Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap();
    set_clock(&s, at);
    let p = s.add("users/a/events", json!({ "t": server_timestamp() })).await.unwrap();
    assert!(p.starts_with("users/a/events/"));
    assert_eq!(s.get(&p).await.unwrap().unwrap()["t"], ts(at));
    assert_eq!(s.count("users", Query::new()).await.unwrap(), 0);
}

#[tokio::test]
async fn get_many_keeps_order_and_gaps() {
    let s = fresh();
    seed(&s, &[("c/a", json!({ "x": 1 })), ("c/c", json!({ "x": 3 }))]).await;
    let got = s.get_many(&["c/c".to_string(), "c/b".to_string(), "c/a".to_string()]).await.unwrap();
    assert_eq!(got.len(), 3);
    assert_eq!(got[0].as_ref().unwrap().data["x"], 3);
    assert!(got[1].is_none());
    assert_eq!(got[2].as_ref().unwrap().data["x"], 1);
}

// ------------------------------------------------------------------ depth limit

/// `levels` maps nested in each other, the innermost holding `leaf`: `{"k": {"k": leaf}}` for 2.
fn maps(levels: usize, leaf: Value) -> Value {
    (0..levels).fold(leaf, |v, _| json!({ "k": v }))
}

/// `levels` arrays nested in each other around `leaf`.
fn arrays(levels: usize, leaf: Value) -> Value {
    (0..levels).fold(leaf, |v, _| json!([v]))
}

fn is_too_deep<T: std::fmt::Debug>(r: &Result<T, AppError>) -> bool {
    matches!(r, Err(AppError::BadRequest(m)) if m.contains(&MAX_DEPTH.to_string()))
}

#[tokio::test]
async fn a_document_nested_up_to_the_limit_is_stored_and_one_level_more_is_refused() {
    let s = fresh();
    // (name, a document nesting exactly `MAX_DEPTH` deep below its own map, one nesting a level more)
    let cases = [
        ("maps", maps(MAX_DEPTH + 1, json!(1)), maps(MAX_DEPTH + 2, json!(1))),
        ("arrays", json!({ "d": arrays(MAX_DEPTH, json!("x")) }), json!({ "d": arrays(MAX_DEPTH + 1, json!("x")) })),
        ("mixed", json!({ "d": maps(50, arrays(MAX_DEPTH - 50, json!(null))) }), json!({ "d": maps(50, arrays(MAX_DEPTH - 49, json!(null))) })),
        ("empty innermost", json!({ "d": maps(MAX_DEPTH - 1, json!({})) }), json!({ "d": maps(MAX_DEPTH - 1, json!({ "e": [] })) })),
    ];
    for (name, fits, deeper) in cases {
        let path = format!("deep/{name}");
        s.set(&path, fits.clone()).await.unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(s.get(&path).await.unwrap().unwrap(), fits, "{name}");
        let r = s.set(&format!("{path} 2"), deeper).await;
        assert!(is_too_deep(&r), "{name}: {r:?}");
        assert!(s.get(&format!("{path} 2")).await.unwrap().is_none(), "{name}");
    }
    assert_eq!(s.list("deep", Query::new()).await.unwrap().len(), 4);
}

#[tokio::test]
async fn a_refused_deep_write_leaves_the_whole_commit_unwritten_and_names_only_the_path() {
    let s = fresh();
    // `{"d": maps(MAX_DEPTH + 1, ..)}` nests one level more than allowed
    s.set("c/keep", json!({ "v": 1 })).await.unwrap();
    let before = s.get_doc("c/keep").await.unwrap().unwrap();
    let r = s
        .commit(
            vec![
                Write::Set { path: "c/new".into(), data: json!({ "v": 1 }), merge: false },
                Write::Update { path: "c/keep".into(), fields: json!({ "v": 2 }) },
                Write::Set { path: "c/deep".into(), data: json!({ "token": "secret-push-token", "d": maps(MAX_DEPTH + 1, json!(1)) }), merge: false },
            ],
            vec![],
        )
        .await;
    assert!(is_too_deep(&r), "{r:?}");
    let Err(AppError::BadRequest(message)) = r else { unreachable!() };
    assert!(message.contains("c/deep") && !message.contains("secret") && !message.contains("token"), "{message}");
    assert!(s.get("c/new").await.unwrap().is_none());
    assert_eq!(s.get_doc("c/keep").await.unwrap().unwrap(), before);
    // the same write deleted later in the commit is still refused: every write is checked
    let r = s
        .commit(
            vec![
                Write::Set { path: "c/deep".into(), data: json!({ "d": maps(MAX_DEPTH + 1, json!(1)) }), merge: false },
                Write::Delete { path: "c/deep".into() },
            ],
            vec![],
        )
        .await;
    assert!(is_too_deep(&r), "{r:?}");
    let r = s.create("c/deep", json!({ "d": maps(MAX_DEPTH + 1, json!(1)) })).await;
    assert!(is_too_deep(&r), "{r:?}");
    let r = s.add("c", json!({ "d": arrays(MAX_DEPTH + 1, json!(1)) })).await;
    assert!(is_too_deep(&r), "{r:?}");
    assert_eq!(s.count("c", Query::new()).await.unwrap(), 1);
}

#[tokio::test]
async fn the_depth_limit_holds_for_the_result_of_update_merge_and_sentinels() {
    let s = fresh();
    // `MAX_DEPTH - 1` maps below the document's map; `last` is the field inside the innermost
    // one: a map or an array there is the last level that fits
    let base = maps(MAX_DEPTH, json!(1));
    let last = vec!["k"; MAX_DEPTH].join(".");
    s.set("c/a", base.clone()).await.unwrap();
    // update: a dotted path adds its levels to those of the value
    s.update("c/a", json!({ last.clone(): [] })).await.unwrap();
    assert!(is_too_deep(&s.update("c/a", json!({ last.clone(): [[]] })).await));
    s.update("c/a", json!({ format!("{last}.x"): 1 })).await.unwrap();
    assert!(is_too_deep(&s.update("c/a", json!({ format!("{last}.x.y"): 1 })).await));
    assert_eq!(s.get("c/a").await.unwrap().unwrap(), maps(MAX_DEPTH, json!({ "x": 1 })));
    s.set("c/b", json!({})).await.unwrap();
    s.update("c/b", json!({ vec!["p"; MAX_DEPTH + 1].join("."): 1 })).await.unwrap();
    assert!(is_too_deep(&s.update("c/b", json!({ vec!["q"; MAX_DEPTH + 2].join("."): 1 })).await));
    // merge into the stored maps
    s.set("c/m", base.clone()).await.unwrap();
    s.set_merge("c/m", maps(MAX_DEPTH, json!({ "x": 1 }))).await.unwrap();
    let r = s.set_merge("c/m", maps(MAX_DEPTH, json!({ "x": { "y": 1 } }))).await;
    assert!(is_too_deep(&r), "{r:?}");
    assert_eq!(s.get("c/m").await.unwrap().unwrap(), maps(MAX_DEPTH, json!({ "x": 1 })));
    // sentinels are resolved first: what counts is the value they leave
    s.set("c/s", base.clone()).await.unwrap();
    s.update("c/s", json!({ last.clone(): array_union(vec![json!(1)]) })).await.unwrap();
    assert!(is_too_deep(&s.update("c/s", json!({ last.clone(): array_union(vec![json!([1])]) })).await));
    s.update("c/s", json!({ last.clone(): server_timestamp() })).await.unwrap();
    assert!(is_too_deep(&s.update("c/s", json!({ format!("{last}.t"): server_timestamp() })).await));
    // (the innermost of the `MAX_DEPTH` maps holds the sentinel)
    assert!(is_too_deep(&s.set("c/t", maps(MAX_DEPTH + 1, server_timestamp())).await));
    s.set("c/t", maps(MAX_DEPTH + 1, increment(1))).await.unwrap();
    assert_eq!(s.get("c/t").await.unwrap().unwrap(), maps(MAX_DEPTH + 1, json!(1)));
    // a stored timestamp counts as the map it is
    assert!(is_too_deep(&s.set("c/u", maps(MAX_DEPTH + 1, json!({ "$timestamp": "2026-01-01T00:00:00Z" }))).await));
    s.set("c/u", maps(MAX_DEPTH, json!({ "$timestamp": "2026-01-01T00:00:00Z" }))).await.unwrap();
}

// ------------------------------------------------------------------ collections

#[tokio::test]
async fn nested_collection_does_not_match_parent_and_vice_versa() {
    let s = fresh();
    seed(
        &s,
        &[
            ("users/a", json!({ "n": 1 })),
            ("users/b", json!({ "n": 2 })),
            ("users/a/tokens/t1", json!({ "n": 3 })),
            ("users/a/tokens/t2", json!({ "n": 4 })),
            ("users/b/tokens/t3", json!({ "n": 5 })),
            ("users2/x", json!({ "n": 6 })),
            ("usersx/a/tokens/t9", json!({ "n": 7 })),
        ],
    )
    .await;
    assert_eq!(ids(&s.list("users", Query::new()).await.unwrap()), vec!["a", "b"]);
    assert_eq!(ids(&s.list("users/a/tokens", Query::new()).await.unwrap()), vec!["t1", "t2"]);
    assert_eq!(ids(&s.list("users/b/tokens", Query::new()).await.unwrap()), vec!["t3"]);
    assert_eq!(s.count("users", Query::new()).await.unwrap(), 2);
    assert_eq!(s.count("users/a/tokens", Query::new()).await.unwrap(), 2);
    assert!(s.list("users/c/tokens", Query::new()).await.unwrap().is_empty());
    assert!(s.list("nothing", Query::new()).await.unwrap().is_empty());
}

#[tokio::test]
async fn list_without_order_is_sorted_by_id() {
    let s = fresh();
    seed(&s, &[("c/b", json!({})), ("c/a", json!({})), ("c/c", json!({}))]).await;
    assert_eq!(ids(&s.list("c", Query::new()).await.unwrap()), vec!["a", "b", "c"]);
}

// ------------------------------------------------------------------ filters

async fn numbers() -> S {
    let s = fresh();
    seed(
        &s,
        &[
            ("c/a", json!({ "n": 1, "t": ["x", "y"], "s": "A" })),
            ("c/b", json!({ "n": 2, "t": ["y"], "s": "B" })),
            ("c/c", json!({ "n": 3, "t": [], "s": "C" })),
            ("c/d", json!({ "n": null, "s": "D" })),
            ("c/e", json!({ "s": "E" })),
        ],
    )
    .await;
    s
}

#[tokio::test]
async fn filter_eq() {
    let s = numbers().await;
    assert_eq!(ids(&s.list("c", Query::new().filter("n", Op::Eq, json!(2))).await.unwrap()), vec!["b"]);
    assert_eq!(ids(&s.list("c", Query::new().filter("n", Op::Eq, Value::Null)).await.unwrap()), vec!["d"]);
    assert!(s.list("c", Query::new().filter("n", Op::Eq, json!("2"))).await.unwrap().is_empty());
}

#[tokio::test]
async fn filter_eq_compares_numbers_by_value_not_representation() {
    // Firestore: 1 == 1.0.
    let s = numbers().await;
    assert_eq!(ids(&s.list("c", Query::new().filter("n", Op::Eq, json!(2.0))).await.unwrap()), vec!["b"]);
}

#[tokio::test]
async fn filter_ne_excludes_missing_and_null() {
    // Firestore `!=` returns documents where the field exists with a value other than the
    // operand or null (the SDKs' local matching checks `nullValue === undefined` too).
    let s = numbers().await;
    let got = s.list("c", Query::new().filter("n", Op::Ne, json!(2))).await.unwrap();
    assert_eq!(ids(&got), vec!["a", "c"], "missing field e and null d are excluded");
}

#[tokio::test]
async fn filter_lt_le_gt_ge() {
    let s = numbers().await;
    let q = |op, v| Query::new().filter("n", op, json!(v));
    assert_eq!(ids(&s.list("c", q(Op::Lt, 2)).await.unwrap()), vec!["a"]);
    assert_eq!(ids(&s.list("c", q(Op::Le, 2)).await.unwrap()), vec!["a", "b"]);
    assert_eq!(ids(&s.list("c", q(Op::Gt, 2)).await.unwrap()), vec!["c"]);
    assert_eq!(ids(&s.list("c", q(Op::Ge, 2)).await.unwrap()), vec!["b", "c"]);
    assert!(s.list("c", q(Op::Gt, 3)).await.unwrap().is_empty());
}

#[tokio::test]
async fn inequality_ignores_null_and_missing() {
    let s = numbers().await;
    let got = s.list("c", Query::new().filter("n", Op::Ge, json!(0))).await.unwrap();
    assert_eq!(ids(&got), vec!["a", "b", "c"]);
}

#[tokio::test]
async fn inequality_only_matches_values_of_the_same_type() {
    // Firestore: `n > 3` never returns strings, `s < "z"` never numbers.
    let s = fresh();
    seed(&s, &[("c/num", json!({ "v": 5 })), ("c/str", json!({ "v": "text" })), ("c/bool", json!({ "v": true }))]).await;
    assert_eq!(ids(&s.list("c", Query::new().filter("v", Op::Gt, json!(3))).await.unwrap()), vec!["num"]);
    assert_eq!(ids(&s.list("c", Query::new().filter("v", Op::Lt, json!("zzz"))).await.unwrap()), vec!["str"]);
    assert_eq!(ids(&s.list("c", Query::new().filter("v", Op::Ge, json!(0))).await.unwrap()), vec!["num"]);
}

#[tokio::test]
async fn string_inequality_compares_iso_timestamps_lexicographically() {
    let s = fresh();
    seed(
        &s,
        &[
            ("c/a", json!({ "at": "2026-12-01T00:00:00.000Z" })),
            ("c/b", json!({ "at": "2026-12-10T12:00:00.000Z" })),
            ("c/c", json!({ "at": "2026-12-10T12:00:00.001Z" })),
        ],
    )
    .await;
    let got = s.list("c", Query::new().filter("at", Op::Lt, json!("2026-12-10T12:00:00.000Z"))).await.unwrap();
    assert_eq!(ids(&got), vec!["a"]);
}

#[tokio::test]
async fn timestamp_inequality_compares_instants() {
    let s = fresh();
    let t = |h| Utc.with_ymd_and_hms(2026, 1, 1, h, 0, 0).unwrap();
    seed(&s, &[("c/a", json!({ "at": ts(t(1)) })), ("c/b", json!({ "at": ts(t(2)) })), ("c/c", json!({ "at": ts(t(3)) }))]).await;
    let got = s.list("c", Query::new().filter("at", Op::Gt, ts(t(1))).filter("at", Op::Le, ts(t(3)))).await.unwrap();
    assert_eq!(ids(&got), vec!["b", "c"]);
}

#[tokio::test]
async fn filter_array_contains() {
    let s = numbers().await;
    assert_eq!(ids(&s.list("c", Query::new().filter("t", Op::ArrayContains, json!("y"))).await.unwrap()), vec!["a", "b"]);
    assert_eq!(ids(&s.list("c", Query::new().filter("t", Op::ArrayContains, json!("x"))).await.unwrap()), vec!["a"]);
    assert!(s.list("c", Query::new().filter("s", Op::ArrayContains, json!("A"))).await.unwrap().is_empty(), "not an array");
}

#[tokio::test]
async fn filter_in() {
    let s = numbers().await;
    assert_eq!(ids(&s.list("c", Query::new().filter("s", Op::In, json!(["A", "C", "Z"]))).await.unwrap()), vec!["a", "c"]);
    assert!(s.list("c", Query::new().filter("s", Op::In, json!([]))).await.unwrap().is_empty());
    assert!(s.list("c", Query::new().filter("n", Op::In, json!([5]))).await.unwrap().is_empty());
}

#[tokio::test]
async fn filters_are_anded_and_dotted_paths_work() {
    let s = fresh();
    seed(
        &s,
        &[
            ("c/a", json!({ "o": { "k": 1 }, "z": 1 })),
            ("c/b", json!({ "o": { "k": 1 }, "z": 2 })),
            ("c/c", json!({ "o": { "k": 2 }, "z": 2 })),
        ],
    )
    .await;
    let q = Query::new().filter("o.k", Op::Eq, json!(1)).filter("z", Op::Eq, json!(2));
    assert_eq!(ids(&s.list("c", q).await.unwrap()), vec!["b"]);
}

#[tokio::test]
async fn equality_on_nested_map_value_requires_exact_map() {
    let s = fresh();
    seed(&s, &[("c/a", json!({ "o": { "k": 1 } })), ("c/b", json!({ "o": { "k": 1, "j": 2 } }))]).await;
    assert_eq!(ids(&s.list("c", Query::new().filter("o", Op::Eq, json!({ "k": 1 }))).await.unwrap()), vec!["a"]);
}

// ------------------------------------------------------------------ ordering

#[tokio::test]
async fn order_asc_and_desc_by_number() {
    let s = numbers().await;
    let asc = s.list("c", Query::new().order("n", Dir::Asc)).await.unwrap();
    assert_eq!(ids(&asc), vec!["d", "a", "b", "c"], "null first, document without the field left out");
    let desc = s.list("c", Query::new().order("n", Dir::Desc)).await.unwrap();
    assert_eq!(ids(&desc), vec!["c", "b", "a", "d"]);
}

#[tokio::test]
async fn order_leaves_out_documents_without_the_field() {
    let s = numbers().await;
    let got = s.list("c", Query::new().order("t", Dir::Asc)).await.unwrap();
    // d and e have no `t`; Firestore sorts arrays element by element, then by length:
    // [] < ["x", "y"] < ["y"]
    assert_eq!(ids(&got), vec!["c", "a", "b"]);
}

#[tokio::test]
async fn order_mixed_types_follows_firestore_type_order() {
    // null < boolean < number < timestamp < string < array < map
    let s = fresh();
    let at = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    seed(
        &s,
        &[
            ("c/map", json!({ "v": { "k": 1 } })),
            ("c/arr", json!({ "v": [1] })),
            ("c/str", json!({ "v": "a" })),
            ("c/ts", json!({ "v": ts(at) })),
            ("c/num", json!({ "v": 7 })),
            ("c/bool", json!({ "v": false })),
            ("c/null", json!({ "v": null })),
        ],
    )
    .await;
    let asc = ids(&s.list("c", Query::new().order("v", Dir::Asc)).await.unwrap());
    assert_eq!(asc, vec!["null", "bool", "num", "ts", "str", "arr", "map"]);
    let desc = ids(&s.list("c", Query::new().order("v", Dir::Desc)).await.unwrap());
    assert_eq!(desc, vec!["map", "arr", "str", "ts", "num", "bool", "null"]);
}

#[tokio::test]
async fn order_numbers_mix_of_int_and_float() {
    let s = fresh();
    seed(&s, &[("c/a", json!({ "v": 2 })), ("c/b", json!({ "v": 1.5 })), ("c/c", json!({ "v": -3 })), ("c/d", json!({ "v": 10 }))]).await;
    assert_eq!(ids(&s.list("c", Query::new().order("v", Dir::Asc)).await.unwrap()), vec!["c", "b", "a", "d"]);
}

#[tokio::test]
async fn order_strings_bytewise_and_booleans_false_first() {
    let s = fresh();
    seed(&s, &[("c/a", json!({ "v": "b" })), ("c/b", json!({ "v": "B" })), ("c/c", json!({ "v": "a" }))]).await;
    assert_eq!(ids(&s.list("c", Query::new().order("v", Dir::Asc)).await.unwrap()), vec!["b", "c", "a"]);
    seed(&s, &[("d/a", json!({ "v": true })), ("d/b", json!({ "v": false }))]).await;
    assert_eq!(ids(&s.list("d", Query::new().order("v", Dir::Asc)).await.unwrap()), vec!["b", "a"]);
}

#[tokio::test]
async fn order_by_timestamps_compares_instants() {
    let s = fresh();
    let t = |h| Utc.with_ymd_and_hms(2026, 1, 1, h, 0, 0).unwrap();
    seed(&s, &[("c/a", json!({ "at": ts(t(3)) })), ("c/b", json!({ "at": ts(t(1)) })), ("c/c", json!({ "at": ts(t(2)) }))]).await;
    assert_eq!(ids(&s.list("c", Query::new().order("at", Dir::Asc)).await.unwrap()), vec!["b", "c", "a"]);
}

#[tokio::test]
async fn order_by_two_fields_and_ties_break_by_id_in_the_last_direction() {
    // Firestore appends `__name__` with the direction of the last order:
    // `ORDER BY a DESC` becomes `ORDER BY a DESC, __name__ DESC`.
    let s = fresh();
    seed(
        &s,
        &[
            ("c/a", json!({ "g": 1, "v": 2 })),
            ("c/b", json!({ "g": 1, "v": 1 })),
            ("c/c", json!({ "g": 2, "v": 1 })),
            ("c/d", json!({ "g": 1, "v": 1 })),
        ],
    )
    .await;
    let q = Query::new().order("g", Dir::Asc).order("v", Dir::Desc);
    assert_eq!(ids(&s.list("c", q).await.unwrap()), vec!["a", "d", "b", "c"]);
    let q = Query::new().order("v", Dir::Asc);
    assert_eq!(ids(&s.list("c", q).await.unwrap()), vec!["b", "c", "d", "a"]);
    let q = Query::new().order("g", Dir::Desc).order("v", Dir::Desc);
    assert_eq!(ids(&s.list("c", q).await.unwrap()), vec!["c", "a", "d", "b"]);
    let q = Query::new().order("v", Dir::Desc).order("g", Dir::Asc);
    assert_eq!(ids(&s.list("c", q).await.unwrap()), vec!["a", "b", "d", "c"], "last order ascending: ids ascending");
}

#[tokio::test]
async fn order_on_nested_field() {
    let s = fresh();
    seed(&s, &[("c/a", json!({ "o": { "k": 2 } })), ("c/b", json!({ "o": { "k": 1 } })), ("c/c", json!({ "o": {} }))]).await;
    assert_eq!(ids(&s.list("c", Query::new().order("o.k", Dir::Asc)).await.unwrap()), vec!["b", "a"]);
}

#[tokio::test]
async fn filter_and_order_together() {
    let s = numbers().await;
    let q = Query::new().filter("n", Op::Ge, json!(2)).order("n", Dir::Desc);
    assert_eq!(ids(&s.list("c", q).await.unwrap()), vec!["c", "b"]);
}

// ------------------------------------------------------------------ limit / cursor / select / count

#[tokio::test]
async fn limit_applies_after_ordering() {
    let s = numbers().await;
    let got = s.list("c", Query::new().order("n", Dir::Desc).limit(2)).await.unwrap();
    assert_eq!(ids(&got), vec!["c", "b"]);
    assert!(s.list("c", Query::new().limit(0)).await.unwrap().is_empty());
    assert_eq!(s.list("c", Query::new().limit(100)).await.unwrap().len(), 5);
}

async fn five() -> S {
    let s = fresh();
    for i in 1..=5 {
        s.set(&format!("c/d{i}"), json!({ "n": i, "g": i % 2 })).await.unwrap();
    }
    s
}

#[tokio::test]
async fn start_after_one_field_ascending() {
    let s = five().await;
    let got = s.list("c", Query::new().order("n", Dir::Asc).start_after(vec![json!(2)])).await.unwrap();
    assert_eq!(ids(&got), vec!["d3", "d4", "d5"]);
    let got = s.list("c", Query::new().order("n", Dir::Asc).start_after(vec![json!(5)])).await.unwrap();
    assert!(got.is_empty());
    let got = s.list("c", Query::new().order("n", Dir::Asc).start_after(vec![json!(0)])).await.unwrap();
    assert_eq!(got.len(), 5);
    let got = s.list("c", Query::new().order("n", Dir::Asc).start_after(vec![json!(2.5)])).await.unwrap();
    assert_eq!(ids(&got), vec!["d3", "d4", "d5"], "cursor between two values");
}

#[tokio::test]
async fn start_after_one_field_descending() {
    let s = five().await;
    let got = s.list("c", Query::new().order("n", Dir::Desc).start_after(vec![json!(4)])).await.unwrap();
    assert_eq!(ids(&got), vec!["d3", "d2", "d1"]);
}

#[tokio::test]
async fn start_after_with_limit_pages_through_everything() {
    let s = five().await;
    let mut cursor: Option<Value> = None;
    let mut all = Vec::new();
    loop {
        let mut q = Query::new().order("n", Dir::Asc).limit(2);
        if let Some(c) = &cursor {
            q = q.start_after(vec![c.clone()]);
        }
        let page = s.list("c", q).await.unwrap();
        if page.is_empty() {
            break;
        }
        cursor = Some(page.last().unwrap().data["n"].clone());
        all.extend(ids(&page));
    }
    assert_eq!(all, vec!["d1", "d2", "d3", "d4", "d5"]);
}

#[tokio::test]
async fn start_after_two_fields() {
    let s = five().await;
    // order g asc, n asc: g=0: d2,d4 ; g=1: d1,d3,d5
    let q = Query::new().order("g", Dir::Asc).order("n", Dir::Asc);
    assert_eq!(ids(&s.list("c", q.clone()).await.unwrap()), vec!["d2", "d4", "d1", "d3", "d5"]);
    assert_eq!(ids(&s.list("c", q.clone().start_after(vec![json!(0), json!(2)])).await.unwrap()), vec!["d4", "d1", "d3", "d5"]);
    assert_eq!(ids(&s.list("c", q.clone().start_after(vec![json!(0), json!(4)])).await.unwrap()), vec!["d1", "d3", "d5"]);
    assert_eq!(ids(&s.list("c", q.clone().start_after(vec![json!(1), json!(3)])).await.unwrap()), vec!["d5"]);
    assert!(s.list("c", q.clone().start_after(vec![json!(1), json!(5)])).await.unwrap().is_empty());
    // only the first field in the cursor: everything strictly after that group... Firestore treats a
    // shorter cursor as a prefix, startAfter(g=0) skips all documents whose g equals 0.
    assert_eq!(ids(&s.list("c", q.start_after(vec![json!(0)])).await.unwrap()), vec!["d1", "d3", "d5"]);
}

#[tokio::test]
async fn start_after_two_fields_mixed_directions() {
    let s = five().await;
    // g asc, n desc: g=0: d4,d2 ; g=1: d5,d3,d1
    let q = Query::new().order("g", Dir::Asc).order("n", Dir::Desc);
    assert_eq!(ids(&s.list("c", q.clone()).await.unwrap()), vec!["d4", "d2", "d5", "d3", "d1"]);
    assert_eq!(ids(&s.list("c", q.start_after(vec![json!(0), json!(4)])).await.unwrap()), vec!["d2", "d5", "d3", "d1"]);
}

#[tokio::test]
async fn start_after_with_duplicate_order_values_uses_id_tie_break() {
    // Documents with equal order values: the cursor holds only values, so equal-valued documents
    // are all skipped (same as Firestore when the cursor is a bare value list).
    let s = fresh();
    seed(&s, &[("c/a", json!({ "v": 1 })), ("c/b", json!({ "v": 1 })), ("c/c", json!({ "v": 2 }))]).await;
    let got = s.list("c", Query::new().order("v", Dir::Asc).start_after(vec![json!(1)])).await.unwrap();
    assert_eq!(ids(&got), vec!["c"]);
}

#[tokio::test]
async fn select_returns_only_listed_fields_including_nested() {
    let s = fresh();
    s.set("c/a", json!({ "x": 1, "y": 2, "o": { "p": 1, "q": 2 }, "z": 3 })).await.unwrap();
    let got = s.list("c", Query::new().select(&["x", "o.q", "missing"])).await.unwrap();
    assert_eq!(got[0].data, json!({ "x": 1, "o": { "q": 2 } }));
    assert_eq!(got[0].id, "a");
    // the stored document is untouched
    assert_eq!(s.get("c/a").await.unwrap().unwrap()["y"], 2);
}

#[tokio::test]
async fn select_with_no_fields_gives_empty_objects() {
    let s = fresh();
    seed(&s, &[("c/a", json!({ "x": 1 })), ("c/b", json!({ "x": 2 }))]).await;
    let got = s.list("c", Query::new().select(&[])).await.unwrap();
    assert_eq!(got.len(), 2);
    assert!(got.iter().all(|d| d.data == json!({})));
}

#[tokio::test]
async fn select_can_filter_on_a_field_it_does_not_return() {
    let s = numbers().await;
    let got = s.list("c", Query::new().filter("n", Op::Eq, json!(2)).select(&["s"])).await.unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].data, json!({ "s": "B" }));
}

#[tokio::test]
async fn count_respects_filters_and_nested_collections() {
    let s = numbers().await;
    assert_eq!(s.count("c", Query::new()).await.unwrap(), 5);
    assert_eq!(s.count("c", Query::new().filter("n", Op::Ge, json!(2))).await.unwrap(), 2);
    assert_eq!(s.count("c", Query::new().filter("n", Op::Eq, json!(99))).await.unwrap(), 0);
    assert_eq!(s.count("empty", Query::new()).await.unwrap(), 0);
    s.set("c/a/sub/x", json!({ "n": 2 })).await.unwrap();
    assert_eq!(s.count("c", Query::new()).await.unwrap(), 5, "subcollection documents are not counted");
}

#[tokio::test]
async fn dump_lists_every_document_sorted_by_path() {
    let s = fresh();
    seed(&s, &[("b/1", json!({ "v": 1 })), ("a/2", json!({ "v": 2 })), ("a/1/x/y", json!({ "v": 3 }))]).await;
    let paths: Vec<String> = dump(&s).await.into_iter().map(|(p, _)| p).collect();
    assert_eq!(paths, vec!["a/1/x/y", "a/2", "b/1"]);
}
