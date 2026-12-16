use nanocode::claude::transport::HttpError;
use serde_json::{Value, json};

use crate::rng::{FNV_OFFSET, fnv};

const DELTA_BYTES: usize = 8 << 10;
const THINKING_SALT: u64 = 0x7468_696e_6b00_0000;
const DATA_SALT: u64 = 0x6461_7461_0000_0000;
const SIGNATURE_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Thought {
    pub(crate) thinking: (usize, usize),
    pub(crate) signature: (usize, usize),
    pub(crate) input: (usize, usize),
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Sizes {
    pub(super) thinking: usize,
    pub(super) signature: usize,
    pub(super) input: usize,
}

pub(super) enum Block {
    Tool { id: String, input: Value },
    Text(String),
}

enum Phase {
    Start,
    Thinking { left: usize, line: u64 },
    Opened,
    Input { left: usize, line: u64 },
    Ending,
    Done,
}

pub(super) struct Events {
    id: String,
    input_tokens: u64,
    sizes: Sizes,
    salt: u64,
    block: Block,
    phase: Phase,
}

fn event(name: &str, data: &Value) -> String {
    format!("event: {name}\ndata: {data}\n\n")
}

fn delta(index: u64, delta: &Value) -> String {
    event(
        "content_block_delta",
        &json!({"type": "content_block_delta", "index": index, "delta": delta}),
    )
}

fn words(bytes: usize, salt: u64, line: &mut u64, separator: char) -> String {
    let mut text = String::with_capacity(bytes + 96);
    while text.len() < bytes {
        let word = fnv(fnv(FNV_OFFSET, &salt.to_le_bytes()), &line.to_le_bytes());
        text.push_str(&format!(
            "s{salt:x} l{line} {word:016x} lorem ipsum dolor sit amet{separator}"
        ));
        *line += 1;
    }
    text.truncate(bytes);
    assert_eq!(
        text.len(),
        bytes,
        "generated text is ASCII and fills its size"
    );
    text
}

fn signature(bytes: usize, salt: u64) -> String {
    let mut text = String::with_capacity(bytes);
    let mut state = fnv(FNV_OFFSET, &salt.to_le_bytes());
    while text.len() < bytes {
        state = fnv(state, &(text.len() as u64).to_le_bytes());
        let at = usize::try_from(state % SIGNATURE_ALPHABET.len() as u64).expect("an index fits");
        text.push(char::from(SIGNATURE_ALPHABET[at]));
    }
    assert_eq!(text.len(), bytes, "a signature fills its size");
    text
}

impl Events {
    pub(super) fn new(
        id: String,
        input_tokens: u64,
        sizes: Sizes,
        salt: u64,
        block: Block,
    ) -> Self {
        assert!(sizes.signature > 0, "a thinking block carries a signature");
        Self {
            id,
            input_tokens,
            sizes,
            salt,
            block,
            phase: Phase::Start,
        }
    }

    fn start(&self) -> String {
        let message = json!({"type": "message_start", "message": {"id": format!("msg_{}", self.id), "type": "message", "role": "assistant", "model": super::CLAUDE_MODEL, "content": [], "stop_reason": null, "stop_sequence": null, "usage": {"input_tokens": self.input_tokens, "output_tokens": 0}}});
        let block = json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}});
        event("message_start", &message) + &event("content_block_start", &block)
    }

    fn opened(&mut self) -> String {
        match &self.block {
            Block::Tool { id, input } => {
                let block = json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": format!("toolu_{id}"), "name": super::TOOL, "input": {}}});
                let mut prefix = input.to_string();
                assert_eq!(prefix.pop(), Some('}'), "a tool input is an object");
                prefix.push_str(",\"data\":\"");
                self.phase = Phase::Input {
                    left: self.sizes.input,
                    line: 0,
                };
                event("content_block_start", &block)
                    + &delta(
                        1,
                        &json!({"type": "input_json_delta", "partial_json": prefix}),
                    )
            }
            Block::Text(text) => {
                let block = json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}});
                self.phase = Phase::Ending;
                event("content_block_start", &block)
                    + &delta(1, &json!({"type": "text_delta", "text": text}))
            }
        }
    }

    fn ending(&self) -> String {
        let stop = match self.block {
            Block::Tool { .. } => "tool_use",
            Block::Text(_) => "end_turn",
        };
        event(
            "content_block_stop",
            &json!({"type": "content_block_stop", "index": 1}),
        ) + &event(
            "message_delta",
            &json!({"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": null}, "usage": {"output_tokens": 1}}),
        ) + &event("message_stop", &json!({"type": "message_stop"}))
    }

    fn advance(&mut self) -> Option<String> {
        let (text, next) = match self.phase {
            Phase::Start => (
                self.start(),
                Phase::Thinking {
                    left: self.sizes.thinking,
                    line: 0,
                },
            ),
            Phase::Thinking { left: 0, .. } => {
                let signed = json!({"type": "signature_delta", "signature": signature(self.sizes.signature, self.salt)});
                let stop = json!({"type": "content_block_stop", "index": 0});
                (
                    delta(0, &signed) + &event("content_block_stop", &stop),
                    Phase::Opened,
                )
            }
            Phase::Thinking { left, mut line } => {
                let text = words(
                    left.min(DELTA_BYTES),
                    self.salt ^ THINKING_SALT,
                    &mut line,
                    '\n',
                );
                let left = left - text.len();
                let thinking = json!({"type": "thinking_delta", "thinking": text});
                (delta(0, &thinking), Phase::Thinking { left, line })
            }
            Phase::Opened => return Some(self.opened()),
            Phase::Input { left: 0, .. } => {
                let closing = json!({"type": "input_json_delta", "partial_json": "\"}"});
                (delta(1, &closing), Phase::Ending)
            }
            Phase::Input { left, mut line } => {
                let text = words(left.min(DELTA_BYTES), self.salt ^ DATA_SALT, &mut line, ' ');
                let left = left - text.len();
                let partial = json!({"type": "input_json_delta", "partial_json": text});
                (delta(1, &partial), Phase::Input { left, line })
            }
            Phase::Ending => (self.ending(), Phase::Done),
            Phase::Done => return None,
        };
        self.phase = next;
        Some(text)
    }
}

impl Iterator for Events {
    type Item = Result<Vec<u8>, HttpError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.advance().map(|text| Ok(text.into_bytes()))
    }
}
