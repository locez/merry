//! Shared full-width decimal-string serialization for `u64` wire counters.

use super::TrajectoryTurnId;
use serde::de;

fn parse_u64_str<Error: de::Error>(value: String) -> Result<u64, Error> {
    value.parse().map_err(de::Error::custom)
}

pub(super) mod u64_as_string {
    use super::parse_u64_str;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<Output>(value: &u64, serializer: Output) -> Result<Output::Ok, Output::Error>
    where
        Output: Serializer,
    {
        serializer.collect_str(value)
    }

    pub fn deserialize<'de, Input>(deserializer: Input) -> Result<u64, Input::Error>
    where
        Input: Deserializer<'de>,
    {
        parse_u64_str(String::deserialize(deserializer)?)
    }
}

pub(super) mod optional_u64_as_string {
    use super::parse_u64_str;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<Output>(
        value: &Option<u64>,
        serializer: Output,
    ) -> Result<Output::Ok, Output::Error>
    where
        Output: Serializer,
    {
        match value {
            Some(value) => serializer.serialize_some(&value.to_string()),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, Input>(deserializer: Input) -> Result<Option<u64>, Input::Error>
    where
        Input: Deserializer<'de>,
    {
        Option::<String>::deserialize(deserializer)?
            .map(parse_u64_str)
            .transpose()
    }
}

pub(super) mod optional_turn_id_as_string {
    use super::{TrajectoryTurnId, parse_u64_str};
    use serde::{Deserialize, Deserializer, Serializer, de};

    pub fn serialize<Output>(
        value: &Option<TrajectoryTurnId>,
        serializer: Output,
    ) -> Result<Output::Ok, Output::Error>
    where
        Output: Serializer,
    {
        match value {
            Some(value) => serializer.serialize_some(&value.value().to_string()),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, Input>(
        deserializer: Input,
    ) -> Result<Option<TrajectoryTurnId>, Input::Error>
    where
        Input: Deserializer<'de>,
    {
        Option::<String>::deserialize(deserializer)?
            .map(|value| TrajectoryTurnId::new(parse_u64_str(value)?).map_err(de::Error::custom))
            .transpose()
    }
}
