use serde_json::Value;

use super::{Fields, Section};
use crate::probe::{FfprobeMembers, FfprobeValue, member};

/// A section of every member of `object`, as ffprobe printed them. `None`
/// without an object
pub(super) fn ffprobe_section(
    title: &'static str,
    object: Option<&FfprobeMembers>,
) -> Option<Section> {
    let mut fields = Fields::default();
    member_fields(&mut fields, object?.iter());

    Some(fields.section(title))
}

/// Adds each of `members`, the keys and values of an object. An object or
/// an array of objects heads a group of its members. A side data object is
/// named by its type, which it leaves out of its members
fn member_fields<'a>(
    fields: &mut Fields,
    members: impl Iterator<Item = &'a (String, FfprobeValue)>,
) {
    for (key, value) in members {
        match value {
            FfprobeValue::Object(inner) => {
                fields.open(key.as_str());
                member_fields(fields, inner.iter());
                fields.close();
            }
            FfprobeValue::Array(items) if items.iter().any(holds_values) => {
                fields.open(key.as_str());
                for (at, item) in items.iter().enumerate() {
                    item_fields(fields, at, item);
                }
                fields.close();
            }
            FfprobeValue::Array(items) if items.is_empty() => fields.text(key.as_str(), "none"),
            FfprobeValue::Array(items) => {
                let texts: Vec<String> = items.iter().map(item_text).collect();
                fields.text(key.as_str(), texts.join(", "));
            }
            FfprobeValue::Scalar(scalar) => fields.text(key.as_str(), scalar_text(scalar)),
        }
    }
}

/// Adds the item at `at` of an array that holds objects or arrays
fn item_fields(fields: &mut Fields, at: usize, item: &FfprobeValue) {
    match item {
        FfprobeValue::Object(inner) => {
            let side_data = match member(inner, "side_data_type") {
                Some(FfprobeValue::Scalar(Value::String(kind))) => Some(kind.as_str()),
                _ => None,
            };
            fields.open(side_data.map_or_else(|| at.to_string(), str::to_owned));
            let members =
                (inner.iter()).filter(|(key, _)| side_data.is_none() || key != "side_data_type");
            member_fields(fields, members);
            fields.close();
        }
        FfprobeValue::Array(inner) => {
            fields.open(at.to_string());
            for (inner_at, inner_item) in inner.iter().enumerate() {
                item_fields(fields, inner_at, inner_item);
            }
            fields.close();
        }
        FfprobeValue::Scalar(scalar) => fields.text(at.to_string(), scalar_text(scalar)),
    }
}

/// Whether `value` holds other values
fn holds_values(value: &FfprobeValue) -> bool {
    matches!(value, FfprobeValue::Object(_) | FfprobeValue::Array(_))
}

/// An item of an array of scalars
fn item_text(item: &FfprobeValue) -> String {
    match item {
        FfprobeValue::Scalar(scalar) => scalar_text(scalar),
        // the array holds scalars alone
        FfprobeValue::Object(_) | FfprobeValue::Array(_) => item.to_json().to_string(),
    }
}

/// A value that holds no other values, as ffprobe printed it. A string
/// shows without its quotes, but for an empty one
fn scalar_text(value: &Value) -> String {
    match value {
        Value::String(text) if text.is_empty() => "\"\"".to_owned(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}
