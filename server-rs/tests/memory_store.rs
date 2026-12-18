//! `MemoryStore` must behave like Firestore: every other test relies on it.
//! The store tests live in `common/contract_body.rs` and are shared with `sqlite_store.rs`;
//! here they run against `MemoryStore`.
use lepsi_rozvrh_server::store::*;
use serde_json::{json, Value};

mod contract {
    use lepsi_rozvrh_server::store::MemoryStore as S;

    fn fresh() -> S {
        S::new()
    }
    fn set_clock(s: &S, at: chrono::DateTime<chrono::Utc>) {
        *s.now.lock().unwrap() = Some(at);
    }
    async fn dump(s: &S) -> Vec<(String, serde_json::Value)> {
        s.dump()
    }
    include!("common/contract_body.rs");
}

#[test]
fn field_helper_reads_dotted_paths() {
    let d = json!({ "a": { "b": { "c": 1 } }, "x": null });
    assert_eq!(field(&d, "a.b.c"), Some(&json!(1)));
    assert_eq!(field(&d, "a.b"), Some(&json!({ "c": 1 })));
    assert_eq!(field(&d, "a.z"), None);
    assert_eq!(field(&d, "x"), Some(&Value::Null));
    assert_eq!(field(&d, "x.y"), None);
}

#[test]
fn compare_orders_types_like_firestore() {
    use std::cmp::Ordering::*;
    assert_eq!(compare(&json!(null), &json!(false)), Less);
    assert_eq!(compare(&json!(true), &json!(0)), Less);
    assert_eq!(compare(&json!(100), &json!("a")), Less);
    assert_eq!(compare(&json!("z"), &json!([1])), Less);
    assert_eq!(compare(&json!([1]), &json!({ "a": 1 })), Less);
    assert_eq!(compare(&json!(1), &json!(1.0)), Equal);
    assert_eq!(compare(&json!(2), &json!(1.5)), Greater);
}
