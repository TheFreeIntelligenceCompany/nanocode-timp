use std::io::{self, Write};

use serde_json::Value;

#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    Str(String),
    Raw(String),
    Array(Vec<Self>),
    Object(Vec<(String, Self)>),
}

impl Json {
    pub fn object<K: Into<String>>(fields: impl IntoIterator<Item = (K, Self)>) -> Self {
        Self::Object(
            fields
                .into_iter()
                .map(|(key, value)| (key.into(), value))
                .collect(),
        )
    }

    pub fn str(text: impl Into<String>) -> Self {
        Self::Str(text.into())
    }

    pub fn int(number: i64) -> Self {
        Self::Number(number.into())
    }

    pub fn sorted(value: &Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Bool(flag) => Self::Bool(*flag),
            Value::Number(number) => Self::Number(number.clone()),
            Value::String(text) => Self::Str(text.clone()),
            Value::Array(items) => Self::Array(items.iter().map(Self::sorted).collect()),
            Value::Object(map) => {
                let mut fields = map
                    .iter()
                    .map(|(key, value)| (key.clone(), Self::sorted(value)))
                    .collect::<Vec<_>>();
                fields.sort_by(|left, right| left.0.cmp(&right.0));
                Self::Object(fields)
            }
        }
    }

    pub fn encode(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    pub fn write(&self, out: &mut String) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(true) => out.push_str("true"),
            Self::Bool(false) => out.push_str("false"),
            Self::Number(number) => out.push_str(&number.to_string()),
            Self::Str(text) => write_str(text, out),
            Self::Raw(raw) => out.push_str(raw),
            Self::Array(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    item.write(out);
                }
                out.push(']');
            }
            Self::Object(fields) => {
                out.push('{');
                for (index, (key, value)) in fields.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    write_str(key, out);
                    out.push(':');
                    value.write(out);
                }
                out.push('}');
            }
        }
    }
}

fn write_str(text: &str, out: &mut String) {
    out.push_str(&serde_json::to_string(text).unwrap_or_default());
}

pub(crate) fn write_text<W: Write>(text: &str, out: &mut W) -> io::Result<()> {
    serde_json::to_writer(out, text).map_err(io::Error::from)
}

enum Frame<'a> {
    Items(std::slice::Iter<'a, Value>),
    Fields(std::vec::IntoIter<(&'a String, &'a Value)>),
}

pub(crate) fn write_sorted<W: Write>(value: &Value, out: &mut W) -> io::Result<()> {
    let mut stack: Vec<(Frame<'_>, bool)> = Vec::new();
    let mut next = Some(value);
    loop {
        if let Some(value) = next.take() {
            match value {
                Value::Null => out.write_all(b"null")?,
                Value::Bool(true) => out.write_all(b"true")?,
                Value::Bool(false) => out.write_all(b"false")?,
                Value::Number(number) => write!(out, "{number}")?,
                Value::String(text) => write_text(text, out)?,
                Value::Array(items) => {
                    out.write_all(b"[")?;
                    stack.push((Frame::Items(items.iter()), true));
                }
                Value::Object(map) => {
                    out.write_all(b"{")?;
                    let mut fields = map.iter().collect::<Vec<_>>();
                    fields.sort_by(|left, right| left.0.cmp(right.0));
                    stack.push((Frame::Fields(fields.into_iter()), true));
                }
            }
        }
        let Some((frame, first)) = stack.last_mut() else {
            return Ok(());
        };
        let separate = !std::mem::replace(first, false);
        match frame {
            Frame::Items(items) => match items.next() {
                Some(item) => {
                    if separate {
                        out.write_all(b", ")?;
                    }
                    next = Some(item);
                }
                None => {
                    out.write_all(b"]")?;
                    stack.pop();
                }
            },
            Frame::Fields(fields) => match fields.next() {
                Some((key, item)) => {
                    if separate {
                        out.write_all(b", ")?;
                    }
                    write_text(key, out)?;
                    out.write_all(b":")?;
                    next = Some(item);
                }
                None => {
                    out.write_all(b"}")?;
                    stack.pop();
                }
            },
        }
    }
}
