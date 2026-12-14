//! Serde adapters for types that have one text form.
//!
//! `hr-core` and `hr-common` carry no serialization framework. Their ids
//! (`Oid`, `WorktreeId`, `View`, `Slot`, `Tier`, `WorktreeState`) all
//! implement `Display` and `FromStr`, and cross every JSON boundary of
//! this crate as that text: `#[serde(with = "text")]`. No other crate
//! defines a JSON message, so the module is private to this one.

use std::fmt::Display;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serializer, de::Error};

/// Serialize a value as its `Display` text.
pub(crate) fn serialize<T: Display, S: Serializer>(
    value: &T,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_str(value)
}

/// Deserialize a value from its `FromStr` text.
pub(crate) fn deserialize<'de, T, D>(deserializer: D) -> Result<T, D::Error>
where
    T: FromStr,
    T::Err: Display,
    D: Deserializer<'de>,
{
    let text = String::deserialize(deserializer)?;
    text.parse().map_err(D::Error::custom)
}

/// The same for an optional value: absent or `null` is `None`.
pub(crate) mod option {
    use std::fmt::Display;
    use std::str::FromStr;

    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    /// Serialize `Some` as text and `None` as `null`.
    pub(crate) fn serialize<T: Display, S: Serializer>(
        value: &Option<T>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(value) => serializer.collect_str(value),
            None => serializer.serialize_none(),
        }
    }

    /// Deserialize text as `Some` and `null` as `None`.
    pub(crate) fn deserialize<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
    where
        T: FromStr,
        T::Err: Display,
        D: Deserializer<'de>,
    {
        match Option::<String>::deserialize(deserializer)? {
            Some(text) => text.parse().map(Some).map_err(D::Error::custom),
            None => Ok(None),
        }
    }
}

/// The same for a list: a JSON array of texts.
pub(crate) mod list {
    use std::fmt::Display;
    use std::str::FromStr;

    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    /// Serialize each item as its `Display` text.
    pub(crate) fn serialize<T: Display, S: Serializer>(
        values: &[T],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(values.iter().map(ToString::to_string))
    }

    /// Deserialize each item from its `FromStr` text.
    pub(crate) fn deserialize<'de, T, D>(deserializer: D) -> Result<Vec<T>, D::Error>
    where
        T: FromStr,
        T::Err: Display,
        D: Deserializer<'de>,
    {
        Vec::<String>::deserialize(deserializer)?
            .iter()
            .map(|text| text.parse().map_err(D::Error::custom))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use hr_common::WorktreeId;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Ids {
        #[serde(with = "super::list", default)]
        ids: Vec<WorktreeId>,
    }

    #[test]
    fn lists_are_arrays_of_texts() {
        let ids = Ids { ids: vec!["01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap()] };
        let json = serde_json::to_string(&ids).unwrap();
        assert_eq!(json, r#"{"ids":["01ARZ3NDEKTSV4RRFFQ69G5FAV"]}"#);
        assert_eq!(serde_json::from_str::<Ids>(&json).unwrap(), ids);
        assert_eq!(serde_json::from_str::<Ids>("{}").unwrap(), Ids { ids: Vec::new() });
        assert!(serde_json::from_str::<Ids>(r#"{"ids":["short"]}"#).is_err());
    }
}
