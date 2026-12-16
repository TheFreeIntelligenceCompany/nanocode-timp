use std::{fmt, pin::Pin, sync::Arc};

use nanocode_bytes::Bytes;
use nanocode_platform::{MaybeSend, MaybeSync};
use nanocode_sync::{Stream, StreamExt};

use super::Error;

#[derive(Clone, Debug)]
pub struct BodyPart {
    pub bytes: Bytes,
    pub cache_id: Option<u64>,
}

#[cfg(not(target_family = "wasm"))]
pub type BodyChunks = Pin<Box<dyn Stream<Item = Result<Bytes, Error>> + Send>>;
#[cfg(target_family = "wasm")]
pub type BodyChunks = Pin<Box<dyn Stream<Item = Result<Bytes, Error>>>>;

#[cfg(not(target_family = "wasm"))]
pub type BodyParts = Pin<Box<dyn Stream<Item = Result<BodyPart, Error>> + Send>>;
#[cfg(target_family = "wasm")]
pub type BodyParts = Pin<Box<dyn Stream<Item = Result<BodyPart, Error>>>>;

pub trait BodySource: MaybeSend + MaybeSync + 'static {
    fn length(&self) -> u64;

    fn open(&self) -> BodyChunks;

    fn open_parts(&self) -> BodyParts {
        Box::pin(self.open().map(|chunk| {
            chunk.map(|bytes| BodyPart {
                bytes,
                cache_id: None,
            })
        }))
    }
}

#[derive(Clone)]
pub struct RequestBody(Kind);

#[derive(Clone)]
enum Kind {
    Bytes(Bytes),
    Source(Arc<dyn BodySource>),
}

impl RequestBody {
    #[must_use]
    pub const fn new() -> Self {
        Self(Kind::Bytes(Bytes::new()))
    }

    pub fn source(source: impl BodySource) -> Self {
        Self(Kind::Source(Arc::new(source)))
    }

    #[must_use]
    pub fn shared(source: Arc<dyn BodySource>) -> Self {
        Self(Kind::Source(source))
    }

    #[must_use]
    pub fn length(&self) -> u64 {
        match &self.0 {
            Kind::Bytes(bytes) => bytes.len() as u64,
            Kind::Source(source) => source.length(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.length() == 0
    }

    #[must_use]
    pub const fn as_bytes(&self) -> Option<&Bytes> {
        match &self.0 {
            Kind::Bytes(bytes) => Some(bytes),
            Kind::Source(_) => None,
        }
    }

    #[must_use]
    pub fn open(&self) -> BodyChunks {
        match &self.0 {
            Kind::Bytes(bytes) => Box::pin(nanocode_sync::stream::iter(
                (!bytes.is_empty()).then(|| Ok(bytes.clone())),
            )),
            Kind::Source(source) => source.open(),
        }
    }

    #[must_use]
    pub fn open_parts(&self) -> BodyParts {
        match &self.0 {
            Kind::Bytes(bytes) => Box::pin(nanocode_sync::stream::iter(
                (!bytes.is_empty()).then(|| {
                    Ok(BodyPart {
                        bytes: bytes.clone(),
                        cache_id: None,
                    })
                }),
            )),
            Kind::Source(source) => source.open_parts(),
        }
    }

    pub async fn collect(&self) -> Result<Bytes, Error> {
        if let Kind::Bytes(bytes) = &self.0 {
            return Ok(bytes.clone());
        }
        let length = self.length();
        let capacity = usize::try_from(length)
            .map_err(|error| Error::new(format!("a {length}-byte request body: {error}")))?;
        let mut collected = Vec::with_capacity(capacity);
        let mut chunks = self.open();
        while let Some(chunk) = chunks.next().await {
            collected.extend_from_slice(&chunk?);
            if collected.len() > capacity {
                return Err(overrun(length));
            }
        }
        if collected.len() != capacity {
            return Err(short(length, collected.len() as u64));
        }
        assert_eq!(collected.len() as u64, length);
        Ok(collected.into())
    }

    pub async fn head(&self, bytes_max: u64) -> Result<Bytes, Error> {
        let length = self.length();
        let wanted = usize::try_from(bytes_max.min(length))
            .map_err(|error| Error::new(format!("a {length}-byte request body: {error}")))?;
        if let Kind::Bytes(bytes) = &self.0 {
            return Ok(bytes.slice(..wanted));
        }
        let mut head = Vec::with_capacity(wanted);
        let mut chunks = self.open();
        while head.len() < wanted {
            let Some(chunk) = chunks.next().await else {
                return Err(short(length, head.len() as u64));
            };
            let chunk = chunk?;
            let room = wanted - head.len();
            head.extend_from_slice(chunk.get(..room).unwrap_or(&chunk));
        }
        assert_eq!(head.len(), wanted);
        assert!(head.len() as u64 <= bytes_max);
        Ok(head.into())
    }
}

fn overrun(length: u64) -> Error {
    Error::new(format!(
        "the request body source yielded more than its {length} bytes"
    ))
    .unsent(true)
}

fn short(length: u64, read: u64) -> Error {
    Error::new(format!(
        "the request body source ended after {read} of its {length} bytes"
    ))
    .unsent(true)
}

impl Default for RequestBody {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for RequestBody {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Kind::Bytes(bytes) => formatter
                .debug_tuple("RequestBody")
                .field(&bytes.len())
                .finish(),
            Kind::Source(source) => formatter
                .debug_struct("RequestBody")
                .field("source", &source.length())
                .finish(),
        }
    }
}

impl From<Bytes> for RequestBody {
    fn from(bytes: Bytes) -> Self {
        Self(Kind::Bytes(bytes))
    }
}

impl From<Vec<u8>> for RequestBody {
    fn from(bytes: Vec<u8>) -> Self {
        Self(Kind::Bytes(bytes.into()))
    }
}

impl From<String> for RequestBody {
    fn from(text: String) -> Self {
        Self(Kind::Bytes(text.into()))
    }
}

impl From<&'static str> for RequestBody {
    fn from(text: &'static str) -> Self {
        Self(Kind::Bytes(Bytes::from_static(text.as_bytes())))
    }
}
