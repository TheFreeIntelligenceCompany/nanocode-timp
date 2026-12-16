use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, value::RawValue};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Trigger {
    pub filter: BTreeMap<String, Vec<Value>>,
    pub heard_max: u64,
    pub topic: String,
}

impl Trigger {
    #[must_use]
    pub fn matches(&self, topic: &str, fields: &Map<String, Value>) -> bool {
        self.topic == topic
            && self.filter.iter().all(|(field, values)| {
                fields
                    .get(field)
                    .is_some_and(|value| values.contains(value))
            })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Wake {
    pub due_at: Option<u64>,
    pub on: Option<Trigger>,
    pub payload: Box<RawValue>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Unfit {
    Deaf,
    Unawaited,
    UnheardField(String),
    UnheardTopic,
}

impl std::fmt::Display for Unfit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Deaf => formatter.write_str("a trigger needs room for at least one event"),
            Self::Unawaited => formatter.write_str("a wake needs a due time, a trigger or both"),
            Self::UnheardField(field) => {
                write!(formatter, "filter field {field} lists no value to match")
            }
            Self::UnheardTopic => formatter.write_str("a trigger needs a topic"),
        }
    }
}

impl std::error::Error for Unfit {}

impl Wake {
    pub fn fit(&self) -> Result<(), Unfit> {
        let Some(on) = &self.on else {
            return match self.due_at {
                Some(_) => Ok(()),
                None => Err(Unfit::Unawaited),
            };
        };
        if on.topic.is_empty() {
            return Err(Unfit::UnheardTopic);
        }
        if on.heard_max == 0 {
            return Err(Unfit::Deaf);
        }
        match on.filter.iter().find(|(_, values)| values.is_empty()) {
            Some((field, _)) => Err(Unfit::UnheardField(field.clone())),
            None => Ok(()),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ArmedWake {
    pub generation: u64,
    pub heard: Vec<Box<RawValue>>,
    pub wake: Wake,
}

impl ArmedWake {
    #[must_use]
    pub const fn due_at(&self) -> Option<u64> {
        if self.heard.is_empty() {
            self.wake.due_at
        } else {
            Some(0)
        }
    }

    #[must_use]
    pub fn due(&self, now: u64) -> bool {
        self.due_at().is_some_and(|at| at <= now)
    }

    #[must_use]
    pub fn hears(&self, topic: &str, fields: &Map<String, Value>) -> bool {
        self.wake
            .on
            .as_ref()
            .is_some_and(|on| on.matches(topic, fields))
    }

    #[must_use]
    pub fn full(&self) -> bool {
        self.wake
            .on
            .as_ref()
            .is_some_and(|on| self.heard.len() as u64 >= on.heard_max)
    }
}
