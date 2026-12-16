use std::{borrow::Cow, collections::HashMap, fmt, sync::Arc};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::value::RawValue;

use super::ResponsesError;

pub struct EncodedRequest {
    json: Arc<String>,
    responses_lite: bool,
    #[expect(
        dead_code,
        reason = "a WebSocket message holds its budget reservation until it is sent"
    )]
    reservation: Option<nanocode_sync::Reservation>,
}

struct Shared(Arc<String>);

impl AsRef<[u8]> for Shared {
    fn as_ref(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

impl EncodedRequest {
    pub fn new<T: Serialize + ?Sized>(request: &T) -> Result<Self, ResponsesError> {
        serde_json::to_string(request)
            .map(|json| Self {
                json: Arc::new(json),
                responses_lite: false,
                reservation: None,
            })
            .map_err(ResponsesError::EncodeRequest)
    }

    pub(crate) fn create(
        request: &crate::client::responses::ResponseCreate<'_>,
    ) -> Result<Self, ResponsesError> {
        request
            .encode()
            .map(|json| Self {
                json: Arc::new(json),
                responses_lite: request.responses_lite(),
                reservation: None,
            })
            .map_err(ResponsesError::EncodeRequest)
    }

    #[must_use]
    pub fn json(&self) -> &str {
        &self.json
    }

    #[must_use]
    pub const fn responses_lite(&self) -> bool {
        self.responses_lite
    }

    #[must_use]
    pub fn into_string(self) -> String {
        Arc::unwrap_or_clone(self.json)
    }

    pub(crate) fn request_body(&self) -> nanocode_http::layer::RequestBody {
        nanocode_bytes::Bytes::from_owner(Shared(Arc::clone(&self.json))).into()
    }
}

pub(crate) enum OutgoingRequest {
    Text(EncodedRequest),
    Plan {
        plan: Arc<crate::client::responses::RequestPlan>,
        responses_lite: bool,
    },
}

impl OutgoingRequest {
    pub(crate) fn planned(
        request: &crate::client::responses::ResponseCreate<'_>,
    ) -> Result<Self, ResponsesError> {
        match request.plan().map_err(ResponsesError::EncodeRequest)? {
            Some(plan) => Ok(Self::Plan {
                plan: Arc::new(plan),
                responses_lite: request.responses_lite(),
            }),
            None => EncodedRequest::create(request).map(Self::Text),
        }
    }

    pub(crate) fn into_encoded(
        self,
        reservation: nanocode_sync::Reservation,
    ) -> Result<EncodedRequest, ResponsesError> {
        let (json, responses_lite) = match self {
            Self::Text(encoded) => (encoded.json, encoded.responses_lite),
            Self::Plan {
                plan,
                responses_lite,
            } => (
                Arc::new(plan.materialize().map_err(ResponsesError::EncodeRequest)?),
                responses_lite,
            ),
        };
        Ok(EncodedRequest {
            json,
            responses_lite,
            reservation: Some(reservation),
        })
    }

    pub(crate) fn bytes(&self) -> u64 {
        match self {
            Self::Text(encoded) => encoded.json().len() as u64,
            Self::Plan { plan, .. } => plan.length(),
        }
    }

    pub(crate) const fn responses_lite(&self) -> bool {
        match self {
            Self::Text(encoded) => encoded.responses_lite(),
            Self::Plan { responses_lite, .. } => *responses_lite,
        }
    }

    pub(crate) fn text(&self) -> Result<Cow<'_, str>, ResponsesError> {
        match self {
            Self::Text(encoded) => Ok(Cow::Borrowed(encoded.json())),
            Self::Plan { plan, .. } => plan
                .materialize()
                .map(Cow::Owned)
                .map_err(ResponsesError::EncodeRequest),
        }
    }

    pub(crate) fn head_str(&self) -> Option<&str> {
        match self {
            Self::Text(encoded) => Some(encoded.json()),
            Self::Plan { plan, .. } => std::str::from_utf8(plan.head()).ok(),
        }
    }

    pub(crate) fn input_text(&self) -> Result<Option<Cow<'_, str>>, ResponsesError> {
        match self {
            Self::Text(encoded) => {
                Ok(crate::client::attempt::encoded_input(encoded.json()).map(Cow::Borrowed))
            }
            Self::Plan { plan, .. } => plan
                .input_json()
                .map(|input| Some(Cow::Owned(input)))
                .map_err(ResponsesError::EncodeRequest),
        }
    }

    pub(crate) fn request_body(&self) -> nanocode_http::layer::RequestBody {
        match self {
            Self::Text(encoded) => encoded.request_body(),
            Self::Plan { plan, .. } => nanocode_http::layer::RequestBody::source(
                crate::client::responses::PlanSource(Arc::clone(plan)),
            ),
        }
    }
}

impl fmt::Display for OutgoingRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let plan = match self {
            Self::Text(encoded) => return formatter.write_str(encoded.json()),
            Self::Plan { plan, .. } => plan,
        };
        for chunk in plan.chunks() {
            let chunk = chunk.map_err(|_| fmt::Error)?;
            formatter.write_str(std::str::from_utf8(&chunk).map_err(|_| fmt::Error)?)?;
        }
        Ok(())
    }
}

pub(crate) struct DecodedEvent<'a, T> {
    pub(crate) raw: &'a str,
    pub(crate) decoded: Result<T, ResponsesError>,
}

pub(crate) fn decode_event<T: DeserializeOwned>(
    text: &str,
) -> Result<DecodedEvent<'_, T>, ResponsesError> {
    let raw = text.trim_matches([' ', '\t', '\n', '\r']);
    let decoded = match serde_json::from_str(raw) {
        Ok(event) => Ok(event),
        Err(source) => {
            serde_json::from_str::<&RawValue>(text).map_err(ResponsesError::InvalidJson)?;
            Err(ResponsesError::InvalidPayload {
                source,
                event: raw.to_owned(),
            })
        }
    };
    Ok(DecodedEvent { raw, decoded })
}

pub(crate) fn turn_state_from_event(text: &str) -> Option<String> {
    if text.starts_with(r#"{"type":""#) && !text.starts_with(r#"{"type":"response.metadata""#) {
        return None;
    }
    let Ok(MetadataEvent::Metadata { headers }) = serde_json::from_str(text) else {
        return None;
    };
    headers.into_iter().find_map(|(name, value)| {
        name.eq_ignore_ascii_case(TURN_STATE_HEADER)
            .then_some(value)
    })
}

const TURN_STATE_HEADER: &str = "x-codex-turn-state";
pub(crate) const EXCLUDE_HEADER: &str = "x-codex-exclude";
pub(crate) const EXCLUDED_FIELDS: &str = "tools,usage.attribution";
pub(crate) const EXCLUDE_STREAM_FIELDS_HEADER: &str = "x-codex-exclude-stream-fields";
pub(crate) const EXCLUDED_STREAM_FIELDS: &str =
    "delta.sequence_number,reasoning.added.encrypted_content";
pub(crate) const BETA_FEATURES_HEADER: &str = "x-codex-beta-features";
pub(crate) const REMOTE_COMPACTION_V2_FEATURE: &str = "remote_compaction_v2";

#[derive(Deserialize)]
#[serde(tag = "type")]
enum MetadataEvent {
    #[serde(rename = "response.metadata")]
    Metadata {
        #[serde(default)]
        headers: HashMap<String, String>,
    },
    #[serde(other)]
    Other,
}
