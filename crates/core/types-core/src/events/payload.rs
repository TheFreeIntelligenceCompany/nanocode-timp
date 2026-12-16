use std::{
    fmt,
    ops::{Deref, Range},
    sync::{Arc, OnceLock},
};

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

struct Counted(usize);

impl std::io::Write for Counted {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// An event's JSON. A spliced payload holds its JSON as a head, a slice of text it shares
/// with its owner (a recorded model response holding a tool call's input, say) and a tail, so
/// publishing a large call does not copy its arguments; it joins them once, on the first read
/// of the whole JSON, and keeps the join while the payload lives.
#[derive(Clone)]
pub struct EventPayload(Arc<Repr>);

enum Repr {
    Raw(Box<RawValue>),
    Spliced(Spliced),
}

struct Spliced {
    head: Box<str>,
    shared: Arc<str>,
    range: Range<usize>,
    tail: Box<str>,
    joined: OnceLock<Box<RawValue>>,
}

impl Spliced {
    fn pieces(&self) -> [&str; 3] {
        [&self.head, &self.shared[self.range.clone()], &self.tail]
    }

    fn len(&self) -> usize {
        self.head.len() + self.range.len() + self.tail.len()
    }

    fn join(&self) -> String {
        let mut json = String::with_capacity(self.len());
        for piece in self.pieces() {
            json.push_str(piece);
        }
        json
    }

    fn joined(&self) -> &RawValue {
        self.joined.get_or_init(|| {
            RawValue::from_string(self.join()).expect("a spliced payload joins into its JSON")
        })
    }
}

impl EventPayload {
    #[must_use]
    pub fn get(&self) -> &str {
        self.raw().get()
    }

    #[must_use]
    pub fn raw(&self) -> &RawValue {
        match &*self.0 {
            Repr::Raw(raw) => raw,
            Repr::Spliced(spliced) => spliced.joined(),
        }
    }

    /// The JSON's length in bytes, without joining a spliced payload.
    #[must_use]
    pub fn len(&self) -> usize {
        match &*self.0 {
            Repr::Raw(raw) => raw.get().len(),
            Repr::Spliced(spliced) => spliced.len(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn encode<T: Serialize + ?Sized>(value: &T) -> Result<Self, serde_json::Error> {
        exact_raw_value(value).map(Self::from)
    }

    /// The JSON head, then the bytes of range within shared, then tail, sharing shared rather
    /// than copying it. It refuses a range off shared's char boundaries, a slice that is not one
    /// JSON value, and a head and tail that do not hold a value between them (outside any
    /// string, since two adjacent strings never parse), so the pieces always join into JSON.
    pub fn spliced(
        head: Box<str>,
        shared: Arc<str>,
        range: Range<usize>,
        tail: Box<str>,
    ) -> Result<Self, serde_json::Error> {
        use serde::de::Error as _;
        if range.start > range.end
            || range.end > shared.len()
            || !shared.is_char_boundary(range.start)
            || !shared.is_char_boundary(range.end)
        {
            return Err(serde_json::Error::custom(
                "a spliced payload's range lies within its shared text",
            ));
        }
        let spliced = Spliced {
            head,
            shared,
            range,
            tail,
            joined: OnceLock::new(),
        };
        let [head, shared, tail] = spliced.pieces();
        serde_json::from_str::<serde::de::IgnoredAny>(shared)?;
        serde_json::from_str::<serde::de::IgnoredAny>(&format!("{head}\"\"{tail}"))?;
        Ok(Self(Arc::new(Repr::Spliced(spliced))))
    }
}

/// A value's JSON in a buffer of exactly its length: measured first, then written once, so a
/// large value never holds a doubling buffer's slack or a second copy while it is encoded.
pub fn exact_json<T: Serialize + ?Sized>(value: &T) -> Result<String, serde_json::Error> {
    let mut counted = Counted(0);
    serde_json::to_writer(&mut counted, value)?;
    let mut json = Vec::with_capacity(counted.0);
    serde_json::to_writer(&mut json, value)?;
    assert_eq!(
        json.len(),
        counted.0,
        "an encoding fills its measured length"
    );
    let json = String::from_utf8(json).expect("serde_json writes UTF-8");
    assert_eq!(json.capacity(), json.len(), "an encoding holds no slack");
    Ok(json)
}

/// [`exact_json`] as a raw value, which keeps the buffer.
pub fn exact_raw_value<T: Serialize + ?Sized>(
    value: &T,
) -> Result<Box<RawValue>, serde_json::Error> {
    RawValue::from_string(exact_json(value)?)
}

impl From<Box<RawValue>> for EventPayload {
    fn from(raw: Box<RawValue>) -> Self {
        Self(Arc::new(Repr::Raw(raw)))
    }
}

impl From<&RawValue> for EventPayload {
    fn from(raw: &RawValue) -> Self {
        Self::from(raw.to_owned())
    }
}

impl From<Arc<RawValue>> for EventPayload {
    fn from(raw: Arc<RawValue>) -> Self {
        Self::from(&*raw)
    }
}

impl Deref for EventPayload {
    type Target = RawValue;

    fn deref(&self) -> &RawValue {
        self.raw()
    }
}

impl AsRef<RawValue> for EventPayload {
    fn as_ref(&self) -> &RawValue {
        self.raw()
    }
}

impl fmt::Debug for EventPayload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &*self.0 {
            Repr::Raw(raw) => fmt::Debug::fmt(&**raw, formatter),
            Repr::Spliced(spliced) => {
                let [head, shared, tail] = spliced.pieces();
                formatter
                    .debug_tuple("RawValue")
                    .field(&format_args!("{head}{shared}{tail}"))
                    .finish()
            }
        }
    }
}

impl fmt::Display for EventPayload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &*self.0 {
            Repr::Raw(raw) => fmt::Display::fmt(&**raw, formatter),
            Repr::Spliced(spliced) => spliced
                .pieces()
                .into_iter()
                .try_for_each(|piece| formatter.write_str(piece)),
        }
    }
}

impl Serialize for EventPayload {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &*self.0 {
            Repr::Raw(raw) => raw.serialize(serializer),
            Repr::Spliced(spliced) => match spliced.joined.get() {
                Some(joined) => joined.serialize(serializer),
                None => RawValue::from_string(spliced.join())
                    .map_err(serde::ser::Error::custom)?
                    .serialize(serializer),
            },
        }
    }
}

impl<'de> Deserialize<'de> for EventPayload {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Box::<RawValue>::deserialize(deserializer).map(Self::from)
    }
}
