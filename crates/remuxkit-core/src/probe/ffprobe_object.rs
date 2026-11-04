use std::fmt;
use std::sync::Arc;

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};

/// An object as ffprobe printed it, such as a stream or a frame
pub type FfprobeObject = Arc<FfprobeMembers>;

/// The members of an object as ffprobe printed them, in its order. ffprobe
/// repeats a key for each value of a list in HDR10+ metadata, and each of
/// them stays
pub type FfprobeMembers = Vec<(String, FfprobeValue)>;

/// A value as ffprobe printed it
#[derive(Debug, Clone, PartialEq)]
pub enum FfprobeValue {
    /// A string, a number, a bool or null
    Scalar(serde_json::Value),
    Array(Vec<FfprobeValue>),
    Object(FfprobeMembers),
}

impl FfprobeValue {
    /// The value as JSON. Of a repeated key, the last value stays, as
    /// serde_json keeps it
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            FfprobeValue::Scalar(value) => value.clone(),
            FfprobeValue::Array(items) => {
                serde_json::Value::Array(items.iter().map(FfprobeValue::to_json).collect())
            }
            FfprobeValue::Object(members) => serde_json::Value::Object(
                (members.iter())
                    .map(|(key, value)| (key.clone(), value.to_json()))
                    .collect(),
            ),
        }
    }
}

/// The value of `key` among `members`, the first one when ffprobe repeats
/// the key
pub(crate) fn member<'a>(members: &'a FfprobeMembers, key: &str) -> Option<&'a FfprobeValue> {
    members
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, value)| value)
}

impl<'de> Deserialize<'de> for FfprobeValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(ValueVisitor)
    }
}

struct ValueVisitor;

impl<'de> Visitor<'de> for ValueVisitor {
    type Value = FfprobeValue;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<FfprobeValue, E> {
        Ok(FfprobeValue::Scalar(value.into()))
    }

    fn visit_i64<E>(self, value: i64) -> Result<FfprobeValue, E> {
        Ok(FfprobeValue::Scalar(value.into()))
    }

    fn visit_u64<E>(self, value: u64) -> Result<FfprobeValue, E> {
        Ok(FfprobeValue::Scalar(value.into()))
    }

    fn visit_f64<E>(self, value: f64) -> Result<FfprobeValue, E> {
        Ok(FfprobeValue::Scalar(value.into()))
    }

    fn visit_str<E>(self, value: &str) -> Result<FfprobeValue, E> {
        Ok(FfprobeValue::Scalar(value.into()))
    }

    fn visit_string<E>(self, value: String) -> Result<FfprobeValue, E> {
        Ok(FfprobeValue::Scalar(value.into()))
    }

    fn visit_unit<E>(self) -> Result<FfprobeValue, E> {
        Ok(FfprobeValue::Scalar(serde_json::Value::Null))
    }

    fn visit_none<E>(self) -> Result<FfprobeValue, E> {
        Ok(FfprobeValue::Scalar(serde_json::Value::Null))
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<FfprobeValue, D::Error> {
        FfprobeValue::deserialize(deserializer)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<FfprobeValue, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }

        Ok(FfprobeValue::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<FfprobeValue, A::Error> {
        let mut members = Vec::new();
        while let Some(member) = map.next_entry()? {
            members.push(member);
        }

        Ok(FfprobeValue::Object(members))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repeated_key_keeps_each_value_in_its_place() {
        let printed =
            r#"{"num": 2, "maxscl": 10, "maxscl": 20, "tags": {"a": "x"}, "list": [1, null]}"#;
        let FfprobeValue::Object(members) = serde_json::from_str(printed).unwrap() else {
            panic!("an object")
        };
        let keys: Vec<&str> = members.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(keys, ["num", "maxscl", "maxscl", "tags", "list"]);
        assert_eq!(
            member(&members, "maxscl"),
            Some(&FfprobeValue::Scalar(10.into()))
        );

        let json = FfprobeValue::Object(members).to_json();
        assert_eq!(json["maxscl"], 20, "serde_json keeps the last");
        assert_eq!(json["list"], serde_json::json!([1, null]));
    }
}
