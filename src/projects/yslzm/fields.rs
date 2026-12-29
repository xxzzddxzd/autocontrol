//! Careful reading of what a worker printed: nothing about its shape is taken for granted.

use serde_json::{Map, Value};

use super::words::has;

pub type Fields = Map<String, Value>;

pub fn set(fields: &mut Fields, key: &str, value: impl Into<Value>) {
    fields.insert(key.to_owned(), value.into());
}

/// A field that is text.
pub fn text<'a>(source: &'a Fields, key: &str) -> Option<&'a str> {
    source.get(key)?.as_str()
}

/// Whether a field is this very word.
pub fn is(source: &Fields, key: &str, word: &str) -> bool {
    text(source, key) == Some(word)
}

/// A field that is one of the words.
pub fn allowed<'a>(source: &'a Fields, key: &str, words: &[&str]) -> Option<&'a str> {
    text(source, key).filter(|word| has(words, word))
}

/// A field that is there and not null.
pub fn present<'a>(source: &'a Fields, key: &str) -> Option<&'a Value> {
    source.get(key).filter(|value| !value.is_null())
}

/// The first of two fields that is there, even when it is null.
pub fn either<'a>(source: &'a Fields, keys: [&str; 2]) -> Option<&'a Value> {
    source.get(keys[0]).or_else(|| source.get(keys[1]))
}

/// The entries of a list; none for anything else.
pub fn rows(value: Option<&Value>) -> &[Value] {
    value.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// The entries that are objects.
pub fn objects(rows: &[Value]) -> impl DoubleEndedIterator<Item = &Fields> {
    rows.iter().filter_map(Value::as_object)
}

/// Whether a value is a whole number between two bounds.
pub fn within(value: &Value, low: i64, high: i64) -> bool {
    value
        .as_i64()
        .is_some_and(|number| (low..=high).contains(&number))
}

/// A whole number between two bounds.
pub fn whole(value: Option<&Value>, low: i64, high: i64) -> Option<i64> {
    value?
        .as_i64()
        .filter(|number| (low..=high).contains(number))
}

/// A plausible count.
pub fn number(value: Option<&Value>) -> Option<i64> {
    whole(value, 0, 100_000)
}

/// The plausible counts among some fields.
pub fn counts<'k>(source: &Fields, keys: impl IntoIterator<Item = &'k str>) -> Fields {
    keys.into_iter()
        .filter_map(|key| Some((key.to_owned(), number(source.get(key))?.into())))
        .collect()
}

/// Whether Python would take the value for true.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}
