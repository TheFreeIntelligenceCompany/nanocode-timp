use nanocode_durability_core::{AgentMessageInput, Input, InputKind};
use nanocode_gatelog::{ClientId, ID_BYTES, InputClass, VARINT_MAX, hash, put_var};
use serde_json::value::RawValue;

const VARINT_PAYLOAD_BITS: u32 = 7;
const VARINT_MORE: u8 = 1 << VARINT_PAYLOAD_BITS;
const VARINT_LOW: u8 = VARINT_MORE - 1;
const ABSENT: u64 = 0;
const PENDING: &[u8] = b"pending";

pub(crate) struct Framed {
    pub class: InputClass,
    pub id: ClientId,
    pub bytes: Vec<u8>,
    pub keyed: bool,
}

fn put_text(out: &mut Vec<u8>, text: &str) {
    put_var(out, text.len() as u64);
    out.extend_from_slice(text.as_bytes());
}

fn put_maybe(out: &mut Vec<u8>, text: Option<&str>) {
    match text {
        None => put_var(out, ABSENT),
        Some(text) => {
            put_var(out, text.len() as u64 + 1);
            out.extend_from_slice(text.as_bytes());
        }
    }
}

fn client_id(class: InputClass, parts: &[&[u8]]) -> ClientId {
    let mut keyed = vec![class.byte()];
    for part in parts {
        put_var(&mut keyed, part.len() as u64);
        keyed.extend_from_slice(part);
    }
    let mut id = [0; ID_BYTES];
    id.copy_from_slice(&hash(&keyed)[..ID_BYTES]);
    id
}

#[must_use]
pub fn prompt_id(turn: &str) -> ClientId {
    client_id(InputClass::Prompt, &[turn.as_bytes()])
}

pub(crate) fn steer_id(message_id: &str) -> ClientId {
    client_id(InputClass::Steer, &[message_id.as_bytes()])
}

pub(crate) fn keyed_id(kind: &InputKind) -> Option<ClientId> {
    match kind {
        InputKind::Steer {
            message_id: Some(message),
        } => Some(client_id(InputClass::Steer, &[message.as_bytes()])),
        InputKind::Edit { edit_id } => Some(client_id(InputClass::Edit, &[edit_id.as_bytes()])),
        InputKind::AgentMessage(message) => {
            let AgentMessageInput { from, message_id } = &**message;
            message_id.as_ref().map(|message| {
                client_id(
                    InputClass::AgentMessage,
                    &[from.as_bytes(), message.as_bytes()],
                )
            })
        }
        InputKind::Prompt | InputKind::Steer { message_id: None } | InputKind::Harness => None,
    }
}

pub(crate) fn framed(input: &Input<Box<RawValue>>, unkeyed: u64) -> Framed {
    let mut bytes = Vec::new();
    put_text(&mut bytes, &input.turn);
    put_maybe(&mut bytes, input.hand.as_deref());
    put_var(&mut bytes, input.first.map_or(ABSENT, |first| first + 1));
    let turn = input.turn.as_bytes();
    let ordinal = unkeyed.to_le_bytes();
    let (class, id, keyed) = match &input.kind {
        InputKind::Prompt => (InputClass::Prompt, prompt_id(&input.turn), true),
        InputKind::Steer { message_id } => {
            put_maybe(&mut bytes, message_id.as_deref());
            match message_id {
                Some(message) if nanocode_durability_core::pending_after(&input.metadata).is_some() => (
                    InputClass::Steer,
                    client_id(InputClass::Steer, &[message.as_bytes(), PENDING]),
                    true,
                ),
                Some(message) => (
                    InputClass::Steer,
                    client_id(InputClass::Steer, &[message.as_bytes()]),
                    true,
                ),
                None => (
                    InputClass::Steer,
                    client_id(InputClass::Steer, &[turn, &ordinal]),
                    false,
                ),
            }
        }
        InputKind::Edit { edit_id } => {
            put_text(&mut bytes, edit_id);
            (
                InputClass::Edit,
                client_id(InputClass::Edit, &[edit_id.as_bytes()]),
                true,
            )
        }
        InputKind::Harness => (
            InputClass::Harness,
            if crate::sim::mutated(crate::sim::Mutation::HarnessDeduplicated) {
                client_id(InputClass::Harness, &[turn, &ordinal])
            } else {
                client_id(InputClass::Harness, &[turn, input.value.get().as_bytes()])
            },
            !crate::sim::mutated(crate::sim::Mutation::HarnessDeduplicated),
        ),
        InputKind::AgentMessage(message) => {
            let AgentMessageInput { from, message_id } = &**message;
            put_text(&mut bytes, from);
            put_maybe(&mut bytes, message_id.as_deref());
            match message_id {
                Some(message) => (
                    InputClass::AgentMessage,
                    client_id(
                        InputClass::AgentMessage,
                        &[from.as_bytes(), message.as_bytes()],
                    ),
                    true,
                ),
                None => (
                    InputClass::AgentMessage,
                    client_id(InputClass::AgentMessage, &[turn, &ordinal]),
                    false,
                ),
            }
        }
    };
    put_text(&mut bytes, input.metadata.get());
    bytes.extend_from_slice(input.value.get().as_bytes());
    Framed {
        class,
        id,
        bytes,
        keyed,
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn var(&mut self) -> Result<u64, String> {
        let mut value = 0_u64;
        for index in 0..VARINT_MAX {
            let byte = *self
                .bytes
                .get(self.at)
                .ok_or("an input frame ends inside a varint")?;
            self.at += 1;
            value |= u64::from(byte & VARINT_LOW) << (index as u32 * VARINT_PAYLOAD_BITS);
            if byte & VARINT_MORE == 0 {
                return Ok(value);
            }
        }
        Err("an input frame holds an overlong varint".to_owned())
    }

    fn take(&mut self, len: u64) -> Result<&'a [u8], String> {
        let len = usize::try_from(len).map_err(|error| error.to_string())?;
        let end = self
            .at
            .checked_add(len)
            .filter(|end| *end <= self.bytes.len())
            .ok_or("an input frame ends inside a field")?;
        let taken = &self.bytes[self.at..end];
        self.at = end;
        Ok(taken)
    }

    fn text(&mut self) -> Result<String, String> {
        let len = self.var()?;
        let bytes = self.take(len)?;
        String::from_utf8(bytes.to_vec()).map_err(|error| error.to_string())
    }

    fn text_slice(&mut self) -> Result<&'a str, String> {
        let len = self.var()?;
        let bytes = self.take(len)?;
        std::str::from_utf8(bytes).map_err(|error| error.to_string())
    }

    fn skip_maybe(&mut self) -> Result<(), String> {
        match self.var()? {
            ABSENT => Ok(()),
            len => {
                let bytes = self.take(len - 1)?;
                std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
                Ok(())
            }
        }
    }

    fn maybe(&mut self) -> Result<Option<String>, String> {
        match self.var()? {
            ABSENT => Ok(None),
            len => {
                let bytes = self.take(len - 1)?;
                String::from_utf8(bytes.to_vec())
                    .map(Some)
                    .map_err(|error| error.to_string())
            }
        }
    }

    fn rest(&self) -> &'a [u8] {
        &self.bytes[self.at..]
    }
}

fn json(bytes: &[u8]) -> Result<Box<RawValue>, String> {
    let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
    RawValue::from_string(text.to_owned()).map_err(|error| error.to_string())
}

pub fn framed_turn(bytes: &[u8]) -> Result<String, String> {
    Reader { bytes, at: 0 }.text()
}

pub fn unframed_slices(class: InputClass, bytes: &[u8]) -> Result<(&str, &[u8]), String> {
    let mut reader = Reader { bytes, at: 0 };
    let turn = reader.text_slice()?;
    reader.skip_maybe()?;
    let _ = reader.var()?;
    match class {
        InputClass::Prompt | InputClass::Harness => {}
        InputClass::Steer => reader.skip_maybe()?,
        InputClass::Edit => {
            let _ = reader.text_slice()?;
        }
        InputClass::AgentMessage => {
            let _ = reader.text_slice()?;
            reader.skip_maybe()?;
        }
    }
    let _ = reader.text_slice()?;
    Ok((turn, reader.rest()))
}

pub fn unframed(class: InputClass, bytes: &[u8]) -> Result<(Input<Box<RawValue>>, bool), String> {
    let mut reader = Reader { bytes, at: 0 };
    let turn = reader.text()?;
    let hand = reader.maybe()?;
    let first = reader.var()?.checked_sub(1);
    let (kind, keyed) = match class {
        InputClass::Prompt => (InputKind::Prompt, true),
        InputClass::Steer => {
            let message_id = reader.maybe()?;
            let keyed = message_id.is_some();
            (InputKind::Steer { message_id }, keyed)
        }
        InputClass::Edit => (
            InputKind::Edit {
                edit_id: reader.text()?,
            },
            true,
        ),
        InputClass::Harness => (
            InputKind::Harness,
            !crate::sim::mutated(crate::sim::Mutation::HarnessDeduplicated),
        ),
        InputClass::AgentMessage => {
            let from = reader.text()?;
            let message_id = reader.maybe()?;
            let keyed = message_id.is_some();
            (
                InputKind::AgentMessage(Box::new(AgentMessageInput { from, message_id })),
                keyed,
            )
        }
    };
    let meta_len = reader.var()?;
    let metadata = json(reader.take(meta_len)?)?;
    let value = json(reader.rest())?;
    Ok((
        Input {
            turn,
            kind,
            value,
            metadata,
            hand,
            first,
            session_id: None,
            item_id: None,
        },
        keyed,
    ))
}
