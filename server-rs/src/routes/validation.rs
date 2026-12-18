//! Request body validation shared by the user routes (port of routes/validation.js).
//!
//! Everything here ends up in the user's Firestore document and is read back by
//! the notification jobs, so malformed input is rejected before it is stored
//! (the 50 kB body limit only caps the size, not the shape).
//!
//! The validators return `None` when the input is valid and `Some(message)` with
//! the same error text as the Node code otherwise.

use crate::js_compat::{js_length, js_trim};
use crate::store::{nests_deeper_than, MAX_DEPTH};
use serde_json::Value;

pub const TIMETABLE_TYPES: [&str; 3] = ["Class", "Teacher", "Room"];
pub const SCHEDULE_TYPES: [&str; 3] = ["Actual", "Next", "Permanent"];

/// 3 schedule types × all timetables a person plausibly follows.
pub const MAX_WATCHED: usize = 200;
pub const MAX_FAVORITES: usize = 50;
pub const MAX_ID_LENGTH: usize = 64;
pub const MAX_NAME_LENGTH: usize = 200;
pub const MAX_GROUP_FILTERS: usize = 30;
pub const MAX_FCM_TOKEN_LENGTH: usize = 4096;
/// How deep maps and arrays may nest in one item of a list, the item itself counted. Unknown
/// fields of an item are kept, so the client chooses this depth. A list is stored at
/// `preferences.<list>` of `users/{uid}`, two levels below the document, and the store refuses
/// a document nested deeper than `store::MAX_DEPTH`: that would end in a 500, so such an item
/// is invalid here (400). Node has no such rule (Firestore there refuses depth 20 with a 500).
pub const MAX_ITEM_DEPTH: usize = MAX_DEPTH - 2;

/// `v !== null && typeof v === 'object' && !Array.isArray(v)`.
pub fn is_plain_object(v: &Value) -> bool {
    v.is_object()
}

/// `typeof v === 'string' && v.trim() !== '' && v.length <= max`.
fn is_short_string(v: &Value, max: usize) -> bool {
    match v {
        Value::String(s) => !js_trim(s).is_empty() && js_length(s) <= max,
        _ => false,
    }
}

/// `value` is one of `set` (JS `Set.has`: only strings can match).
fn is_in(value: Option<&Value>, set: &[&str]) -> bool {
    value.and_then(Value::as_str).is_some_and(|s| set.contains(&s))
}

/// `undefined` or `null` in JS (a missing key or a JSON null).
fn is_absent(value: Option<&Value>) -> bool {
    matches!(value, None | Some(Value::Null))
}

pub fn validate_fcm_token(token: &Value) -> Option<String> {
    if is_short_string(token, MAX_FCM_TOKEN_LENGTH) {
        None
    } else {
        Some("token must be a non-empty string".to_string())
    }
}

pub fn validate_watched_timetables(list: &Value) -> Option<String> {
    let Some(items) = list.as_array() else {
        return Some("watchedTimetables must be an array".to_string());
    };
    if items.len() > MAX_WATCHED {
        return Some(format!("Too many watched timetables (max {MAX_WATCHED})"));
    }
    items.iter().find_map(validate_watched_item)
}

fn validate_watched_item(item: &Value) -> Option<String> {
    if !is_plain_object(item) {
        return Some("Invalid watchedTimetables item".to_string());
    }
    let invalid = |field: &str| Some(format!("Invalid watchedTimetables item {field}"));
    if !is_in(item.get("type"), &TIMETABLE_TYPES) {
        return invalid("type");
    }
    if !item.get("id").is_some_and(|v| is_short_string(v, MAX_ID_LENGTH)) {
        return invalid("id");
    }
    if !is_in(item.get("scheduleType"), &SCHEDULE_TYPES) {
        return invalid("scheduleType");
    }
    match item.get("name") {
        // name is optional; a present one must be a string of bounded length
        v if is_absent(v) => {}
        Some(Value::String(s)) if js_length(s) <= MAX_NAME_LENGTH => {}
        _ => return invalid("name"),
    }
    match item.get("groupFilters") {
        v if is_absent(v) => {}
        Some(Value::Array(filters))
            if filters.len() <= MAX_GROUP_FILTERS
                && filters.iter().all(|g| match g {
                    Value::String(s) => js_length(s) <= MAX_ID_LENGTH,
                    _ => false,
                }) => {}
        _ => return invalid("groupFilters"),
    }
    match item.get("notificationTypes") {
        v if is_absent(v) => {}
        Some(v) if is_plain_object(v) => {}
        _ => return invalid("notificationTypes"),
    }
    // last, so an item Node refuses gets Node's message
    if nests_deeper_than(item, MAX_ITEM_DEPTH) {
        return Some("Invalid watchedTimetables item".to_string());
    }
    None
}

pub fn validate_favorites(list: &Value) -> Option<String> {
    let Some(items) = list.as_array() else {
        return Some("favoriteTimetables must be an array".to_string());
    };
    if items.len() > MAX_FAVORITES {
        return Some(format!("Too many favorites (max {MAX_FAVORITES})"));
    }
    items.iter().find_map(|item| {
        let valid = is_plain_object(item)
            && is_in(item.get("type"), &TIMETABLE_TYPES)
            && item.get("id").is_some_and(|v| is_short_string(v, MAX_ID_LENGTH))
            && !nests_deeper_than(item, MAX_ITEM_DEPTH);
        (!valid).then(|| "Invalid favoriteTimetables item format".to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn watched(item: Value) -> Value {
        json!([item])
    }

    fn base_item() -> Value {
        json!({ "type": "Class", "id": "3.A", "scheduleType": "Actual" })
    }

    #[test]
    fn constants_match_node() {
        assert_eq!(TIMETABLE_TYPES, ["Class", "Teacher", "Room"]);
        assert_eq!(SCHEDULE_TYPES, ["Actual", "Next", "Permanent"]);
        assert_eq!(MAX_WATCHED, 200);
        assert_eq!(MAX_FAVORITES, 50);
        assert_eq!(MAX_ID_LENGTH, 64);
        assert_eq!(MAX_NAME_LENGTH, 200);
        assert_eq!(MAX_GROUP_FILTERS, 30);
        assert_eq!(MAX_FCM_TOKEN_LENGTH, 4096);
    }

    #[test]
    fn plain_object() {
        assert!(is_plain_object(&json!({})));
        assert!(!is_plain_object(&json!([])));
        assert!(!is_plain_object(&Value::Null));
        assert!(!is_plain_object(&json!("x")));
        assert!(!is_plain_object(&json!(1)));
    }

    #[test]
    fn fcm_token() {
        assert_eq!(validate_fcm_token(&json!("abc")), None);
        assert_eq!(validate_fcm_token(&json!("  a  ")), None);
        let msg = Some("token must be a non-empty string".to_string());
        assert_eq!(validate_fcm_token(&json!("")), msg);
        assert_eq!(validate_fcm_token(&json!("   ")), msg);
        assert_eq!(validate_fcm_token(&json!("\u{FEFF}")), msg);
        assert_eq!(validate_fcm_token(&json!(null)), msg);
        assert_eq!(validate_fcm_token(&json!(["a"])), msg);
        assert_eq!(validate_fcm_token(&json!(12)), msg);
        assert_eq!(validate_fcm_token(&json!("a".repeat(4096))), None);
        assert_eq!(validate_fcm_token(&json!("a".repeat(4097))), msg);
    }

    #[test]
    fn js_trim_rules() {
        // NEL is not trimmed by JS, so it counts as content
        assert_eq!(validate_fcm_token(&json!("\u{0085}")), None);
        // BOM is trimmed by JS
        assert!(!is_short_string(&json!("\u{FEFF}"), 10));
        // length is counted in UTF-16 code units: an emoji is 2
        assert!(is_short_string(&json!("😀".repeat(32)), MAX_ID_LENGTH));
        assert!(!is_short_string(&json!("😀".repeat(33)), MAX_ID_LENGTH));
    }

    #[test]
    fn watched_list_shape() {
        let err = Some("watchedTimetables must be an array".to_string());
        assert_eq!(validate_watched_timetables(&json!({})), err);
        assert_eq!(validate_watched_timetables(&json!("x")), err);
        assert_eq!(validate_watched_timetables(&json!([])), None);
        let many = Value::Array(vec![base_item(); MAX_WATCHED]);
        assert_eq!(validate_watched_timetables(&many), None);
        let too_many = Value::Array(vec![base_item(); MAX_WATCHED + 1]);
        assert_eq!(
            validate_watched_timetables(&too_many),
            Some("Too many watched timetables (max 200)".to_string())
        );
    }

    #[test]
    fn watched_item_fields() {
        assert_eq!(validate_watched_timetables(&watched(base_item())), None);
        let check = |item: Value| validate_watched_timetables(&watched(item));
        let item = |what: &str| Some(format!("Invalid watchedTimetables item {what}"));

        assert_eq!(check(json!("Class")), Some("Invalid watchedTimetables item".to_string()));
        assert_eq!(check(json!([])), Some("Invalid watchedTimetables item".to_string()));
        assert_eq!(check(json!({ "type": "Class", "id": "x", "scheduleType": "Next" })), None);

        let mut i = base_item();
        i["type"] = json!("Student");
        assert_eq!(check(i), item("type"));

        let mut i = base_item();
        i["type"] = json!(1);
        assert_eq!(check(i), item("type"));

        let mut i = base_item();
        i["id"] = json!("  ");
        assert_eq!(check(i), item("id"));

        assert_eq!(check(json!({ "type": "Class", "scheduleType": "Actual" })), item("id"));

        let mut i = base_item();
        i["scheduleType"] = json!("Old");
        assert_eq!(check(i), item("scheduleType"));
    }

    #[test]
    fn watched_item_name() {
        let check = |name: Value| {
            let mut i = base_item();
            i["name"] = name;
            validate_watched_timetables(&watched(i))
        };
        let err = Some("Invalid watchedTimetables item name".to_string());
        assert_eq!(check(json!("3.A")), None);
        assert_eq!(check(Value::Null), None);
        assert_eq!(check(json!("n".repeat(200))), None);
        assert_eq!(check(json!("n".repeat(201))), err);
        assert_eq!(check(json!(5)), err);
        assert_eq!(check(json!(["x"])), err);
        // name may be missing entirely
        assert_eq!(validate_watched_timetables(&watched(base_item())), None);
    }

    #[test]
    fn watched_item_group_filters() {
        let check = |gf: Value| {
            let mut i = base_item();
            i["groupFilters"] = gf;
            validate_watched_timetables(&watched(i))
        };
        let err = Some("Invalid watchedTimetables item groupFilters".to_string());
        assert_eq!(check(json!(["a", "b"])), None);
        assert_eq!(check(Value::Null), None);
        assert_eq!(check(json!([])), None);
        assert_eq!(check(json!(vec!["g"; 30])), None);
        assert_eq!(check(json!(vec!["g"; 31])), err);
        assert_eq!(check(json!(["a".repeat(64)])), None);
        assert_eq!(check(json!(["a".repeat(65)])), err);
        assert_eq!(check(json!(["a", 1])), err);
        assert_eq!(check(json!("a")), err);
    }

    #[test]
    fn watched_item_notification_types() {
        let check = |nt: Value| {
            let mut i = base_item();
            i["notificationTypes"] = nt;
            validate_watched_timetables(&watched(i))
        };
        let err = Some("Invalid watchedTimetables item notificationTypes".to_string());
        assert_eq!(check(json!({ "lesson": true })), None);
        assert_eq!(check(Value::Null), None);
        assert_eq!(check(json!([])), err);
        assert_eq!(check(json!(true)), err);
    }

    #[test]
    fn first_invalid_item_wins() {
        let mut bad = base_item();
        bad["type"] = json!("nope");
        let list = json!([base_item(), bad, { "type": "bogus" }]);
        assert_eq!(
            validate_watched_timetables(&list),
            Some("Invalid watchedTimetables item type".to_string())
        );
    }

    /// An item nesting exactly `levels` deep (its own map counted) through an unknown field.
    fn deep_item(mut item: Value, levels: usize) -> Value {
        item["extra"] = (1..levels).fold(json!(1), |v, _| json!([v]));
        assert!(nests_deeper_than(&item, levels - 1) && !nests_deeper_than(&item, levels));
        item
    }

    #[test]
    fn items_nested_deeper_than_the_store_can_hold_are_invalid() {
        assert_eq!(MAX_ITEM_DEPTH, MAX_DEPTH - 2);
        let fav = json!({ "type": "Class", "id": "x" });
        assert_eq!(validate_favorites(&json!([deep_item(fav.clone(), MAX_ITEM_DEPTH)])), None);
        assert_eq!(
            validate_favorites(&json!([deep_item(fav, MAX_ITEM_DEPTH + 1)])),
            Some("Invalid favoriteTimetables item format".to_string())
        );
        assert_eq!(validate_watched_timetables(&json!([deep_item(base_item(), MAX_ITEM_DEPTH)])), None);
        assert_eq!(
            validate_watched_timetables(&json!([deep_item(base_item(), MAX_ITEM_DEPTH + 1)])),
            Some("Invalid watchedTimetables item".to_string())
        );
        // deep inside notificationTypes, which only has to be an object
        let mut item = base_item();
        item["notificationTypes"] = json!({ "lesson": (1..MAX_ITEM_DEPTH).fold(json!(true), |v, _| json!({ "x": v })) });
        assert_eq!(validate_watched_timetables(&json!([item])), Some("Invalid watchedTimetables item".to_string()));
        // Node's own checks come first
        let mut item = deep_item(base_item(), MAX_ITEM_DEPTH + 1);
        item["type"] = json!("Student");
        assert_eq!(validate_watched_timetables(&json!([item])), Some("Invalid watchedTimetables item type".to_string()));
    }

    #[test]
    fn favorites() {
        let err = Some("favoriteTimetables must be an array".to_string());
        assert_eq!(validate_favorites(&json!({})), err);
        assert_eq!(validate_favorites(&json!([])), None);
        assert_eq!(validate_favorites(&json!([{ "type": "Room", "id": "A1" }])), None);
        let item_err = Some("Invalid favoriteTimetables item format".to_string());
        assert_eq!(validate_favorites(&json!([{ "type": "Next", "id": "A1" }])), item_err);
        assert_eq!(validate_favorites(&json!([{ "type": "Class" }])), item_err);
        assert_eq!(validate_favorites(&json!(["Class"])), item_err);
        assert_eq!(validate_favorites(&json!([{ "type": "Class", "id": " " }])), item_err);
        let full = Value::Array(vec![json!({ "type": "Class", "id": "x" }); MAX_FAVORITES]);
        assert_eq!(validate_favorites(&full), None);
        let over = Value::Array(vec![json!({ "type": "Class", "id": "x" }); MAX_FAVORITES + 1]);
        assert_eq!(
            validate_favorites(&over),
            Some("Too many favorites (max 50)".to_string())
        );
    }
}
