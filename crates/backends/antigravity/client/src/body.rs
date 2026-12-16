use std::io::{self, Write};
use std::sync::Arc;

use nanocode_bytes::Bytes;
use nanocode_http::layer::{self, BodyChunks, BodySource, RequestBody};

use crate::wire::Content;

const CONTENTS_OPEN: &str = "{\"contents\":[";
const SEPARATOR: &[u8] = b", ";

#[derive(Clone)]
pub struct ContentsBody {
    head: String,
    contents: Arc<Vec<Content>>,
    extra: Option<Content>,
    tail: String,
}

impl ContentsBody {
    pub fn new(contents: Arc<Vec<Content>>, extra: Option<Content>, tail: String) -> Self {
        assert!(tail.starts_with(']'));
        assert!(tail.ends_with('}'));
        Self {
            head: CONTENTS_OPEN.to_owned(),
            contents,
            extra,
            tail,
        }
    }

    pub(crate) fn settings(&self) -> Result<serde_json::Value, serde_json::Error> {
        serde_json::from_str(&format!("{CONTENTS_OPEN}{}", self.tail))
    }

    pub(crate) fn wrapped(mut self, prefix: &str, field: &str, suffix: &str) -> Self {
        assert!(self.tail.ends_with('}'));
        self.head.insert_str(0, prefix);
        self.tail.pop();
        self.tail.push_str(field);
        self.tail.push('}');
        self.tail.push_str(suffix);
        self
    }

    fn items(&self) -> impl Iterator<Item = &Content> {
        self.contents.iter().chain(self.extra.as_ref())
    }

    fn count(&self) -> usize {
        self.contents.len() + usize::from(self.extra.is_some())
    }

    fn item(&self, index: usize) -> Option<&Content> {
        self.contents.get(index).or_else(|| {
            (index == self.contents.len())
                .then_some(self.extra.as_ref())
                .flatten()
        })
    }

    fn write<W: Write>(&self, out: &mut W) -> io::Result<()> {
        out.write_all(self.head.as_bytes())?;
        for (index, content) in self.items().enumerate() {
            if index > 0 {
                out.write_all(SEPARATOR)?;
            }
            content.write_json(out)?;
        }
        out.write_all(self.tail.as_bytes())
    }

    pub fn length(&self) -> io::Result<u64> {
        let mut length = Measure(0);
        self.write(&mut length)?;
        Ok(length.0)
    }

    pub fn encode(&self) -> io::Result<String> {
        let mut out = Vec::new();
        self.write(&mut out)?;
        assert!(out.starts_with(self.head.as_bytes()));
        assert!(out.ends_with(self.tail.as_bytes()));
        String::from_utf8(out).map_err(io::Error::other)
    }

    pub fn into_request_body(self, stream: bool) -> io::Result<RequestBody> {
        if !stream {
            return self.encode().map(RequestBody::from);
        }
        let length = self.length()?;
        Ok(RequestBody::source(ContentsSource {
            body: Arc::new(self),
            length,
        }))
    }
}

struct Measure(u64);

impl Write for Measure {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct ContentsSource {
    body: Arc<ContentsBody>,
    length: u64,
}

impl BodySource for ContentsSource {
    fn length(&self) -> u64 {
        self.length
    }

    fn open(&self) -> BodyChunks {
        Box::pin(nanocode_sync::stream::iter(Chunks {
            body: Arc::clone(&self.body),
            next: Some(0),
            written: 0,
            length: self.length,
        }))
    }
}

struct Chunks {
    body: Arc<ContentsBody>,
    next: Option<usize>,
    written: u64,
    length: u64,
}

impl Chunks {
    fn chunk(&self, index: usize) -> io::Result<Option<Vec<u8>>> {
        let body = &self.body;
        let count = body.count().max(1);
        if index >= count {
            return Ok(None);
        }
        let mut out = Vec::new();
        if index == 0 {
            out.extend_from_slice(body.head.as_bytes());
        } else {
            out.extend_from_slice(SEPARATOR);
        }
        if let Some(content) = body.item(index) {
            content.write_json(&mut out)?;
        }
        if index + 1 == count {
            out.extend_from_slice(body.tail.as_bytes());
        }
        Ok(Some(out))
    }
}

impl Iterator for Chunks {
    type Item = Result<Bytes, layer::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        let index = self.next?;
        let chunk = match self.chunk(index) {
            Ok(Some(chunk)) => chunk,
            Ok(None) => {
                self.next = None;
                assert_eq!(self.written, self.length);
                return None;
            }
            Err(error) => {
                self.next = None;
                return Some(Err(layer::Error::new(format!(
                    "encode a Gemini request: {error}"
                ))));
            }
        };
        self.next = Some(index + 1);
        self.written += chunk.len() as u64;
        assert!(self.written <= self.length);
        Some(Ok(Bytes::from(chunk)))
    }
}
