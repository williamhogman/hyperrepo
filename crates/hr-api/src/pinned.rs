//! Test support: one message against its pinned JSON text. Compiled for
//! tests only; the tests of [`crate::control`] and [`crate::snapfs`]
//! share it.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `text` with a field no build knows added to every object in it, at
/// every depth. The values under the keys in `not_structs` are left as
/// they are: a map (of counters, of gauges) reads every key as an entry,
/// and an enum written as a one-key object takes no second key.
pub(crate) fn with_unknown_fields(text: &str, not_structs: &[&str]) -> String {
    fn add(value: &mut Value, not_structs: &[&str]) {
        match value {
            Value::Object(object) => {
                for (key, inner) in object.iter_mut() {
                    if !not_structs.contains(&key.as_str()) {
                        add(inner, not_structs);
                    }
                }
                object.insert("zz_unknown".into(), serde_json::json!({"a": [1, null]}));
            }
            Value::Array(items) => items.iter_mut().for_each(|item| add(item, not_structs)),
            _ => {}
        }
    }
    let mut value: Value = serde_json::from_str(text).unwrap();
    add(&mut value, not_structs);
    value.to_string()
}

/// Check one message against its pinned text: it encodes to exactly that
/// text, the text decodes to it, and so does the text with an unknown
/// field in every struct of it, the nested ones too (what an older reader
/// sees of a newer writer).
pub(crate) fn pinned<T>(value: &T, text: &str, not_structs: &[&str])
where
    T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
{
    assert_eq!(serde_json::to_string(value).unwrap(), text);
    assert_eq!(&serde_json::from_str::<T>(text).unwrap(), value, "{text}");
    let newer = with_unknown_fields(text, not_structs);
    match serde_json::from_str::<T>(&newer) {
        Ok(read) => assert_eq!(&read, value, "{newer}"),
        Err(error) => panic!("an unknown field was refused: {error}: {newer}"),
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Outer {
    inner: Vec<Inner>,
    count: std::collections::BTreeMap<String, u8>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Inner {
    a: u8,
}

#[test]
fn the_check_reaches_every_depth_and_fails_for_a_struct_that_refuses_a_field() {
    let text = r#"{"inner":[{"a":1},{"a":2}],"count":{"x":3}}"#;
    let value =
        Outer { inner: vec![Inner { a: 1 }, Inner { a: 2 }], count: [("x".to_owned(), 3)].into() };
    // One field in the outer object and one in each inner one; none in
    // the map, and none below a key that is named as no struct.
    assert_eq!(with_unknown_fields(text, &["count"]).matches("zz_unknown").count(), 3);
    assert_eq!(with_unknown_fields(text, &["count", "inner"]).matches("zz_unknown").count(), 1);
    pinned(&value, text, &["count", "inner"]);
    // The known-bad cases: a nested struct that refuses unknown fields,
    // a map that was not named, and a text that is not the encoding.
    let fails = |not_structs: &'static [&'static str], text: &'static str| {
        let value = Outer { inner: vec![Inner { a: 1 }], count: [("x".to_owned(), 3)].into() };
        std::panic::catch_unwind(move || pinned(&value, text, not_structs)).is_err()
    };
    let one = r#"{"inner":[{"a":1}],"count":{"x":3}}"#;
    assert!(fails(&["count"], one));
    assert!(fails(&["inner"], one));
    assert!(!fails(&["count", "inner"], one));
    assert!(fails(&["count", "inner"], r#"{"count":{"x":3},"inner":[{"a":1}]}"#));
}
