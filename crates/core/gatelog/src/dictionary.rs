use std::borrow::Cow;
use std::cell::RefCell;

use std::sync::OnceLock;

use nanocode_zstd::{
    DecoderOptions, FrameHeader, PreparedDictionary, StreamingDecoder, parse_frame_header,
};

use crate::wire::WireError;

pub const NONE: u64 = 0;
pub const GATELOG_V1: u64 = 1;
pub const TEMPLATE_V1: u64 = 2;
pub const LEVEL_MIN: i32 = 1;
pub const LEVEL_MAX: i32 = 3;

const DICT_GATELOG_V1: &[u8] = concat!(
    "crates/ bin/ src/ tests/ target/ Cargo.toml package.json tsconfig.json ",
    ".rs .ts .tsx .js .jsx .json .md .toml .yaml .sql .sh .py ",
    "https:// http:// localhost 127.0.0.1 UTF-8 application/json ",
    "function return const let mut struct enum impl trait pub fn async await ",
    "match if else for while loop break continue Result Option Error Ok( Err( Some( None ",
    "import export default interface type class extends implements Promise ",
    "SELECT FROM WHERE JOIN ORDER BY LIMIT INSERT INTO VALUES UPDATE SET DELETE ",
    "exec_command apply_patch read_file write_file list_dir search grep glob bash ",
    "\"exit_code\":0,\"stdout\":\"\",\"stderr\":\"\",\"wall_time_seconds\":",
    "\"file_path\":\"\",\"old_string\":\"\",\"new_string\":\"\",\"workdir\":\"",
    "\"offset\":0,\"limit\":100,\"timeout\":30000,\"files\":[],\"lines\":[]",
    "\"path\":\"src/\",\"command\":\"\",\"query\":\"\",\"pattern\":\"\",\"glob\":\"",
    "\"is_error\":false,\"is_error\":true,\"stop_reason\":\"tool_use\",\"stop_reason\":\"end_turn\"",
    "\"role\":\"assistant\",\"role\":\"user\",\"role\":\"system\",\"message\":\"",
    "\"thinking\":\"\",\"signature\":\"\",\"redacted_thinking\":\"",
    "\"status\":\"ok\",\"status\":\"error\",\"error\":\"\",\"result\":\"\",\"output\":\"",
    "Summary: Turn batch settled notes output input file line error status completed failed\n",
    "true false null 0 1 2 3 4 5 6 7 8 9 ",
    "{\"type\":\"tool_result\",\"tool_use_id\":\"toolu_\",\"content\":\"",
    "{\"type\":\"tool_use\",\"id\":\"toolu_\",\"name\":\"",
    "\",\"input\":{",
    "{\"type\":\"text\",\"text\":\"",
    "\"id\":\"call_\"id\":\"msg_\"id\":\"toolu_",
).as_bytes();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Level(i32);

impl Level {
    pub(crate) const MIN: Self = Self(LEVEL_MIN);

    #[must_use]
    pub const fn new(level: i32) -> Option<Self> {
        if level >= LEVEL_MIN && level <= LEVEL_MAX {
            Some(Self(level))
        } else {
            None
        }
    }

    #[must_use]
    pub const fn get(self) -> i32 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dictionary {
    id: u64,
    bytes: &'static [u8],
}

impl Dictionary {
    pub const NONE: Self = Self {
        id: NONE,
        bytes: &[],
    };

    pub const GATELOG_V1: Self = Self {
        id: GATELOG_V1,
        bytes: DICT_GATELOG_V1,
    };

    pub const TEMPLATE_V1: Self = Self {
        id: TEMPLATE_V1,
        bytes: include_bytes!("../dict/template-v1.json"),
    };

    #[must_use]
    pub const fn id(self) -> u64 {
        self.id
    }

    #[must_use]
    pub const fn bytes(self) -> &'static [u8] {
        self.bytes
    }
}

const SHIPPED: [Dictionary; 3] = [
    Dictionary::NONE,
    Dictionary::GATELOG_V1,
    Dictionary::TEMPLATE_V1,
];

#[must_use]
pub fn shipped(id: u64) -> Option<Dictionary> {
    if id == TEMPLATE_V1 && crate::sim::mutated(crate::sim::Mutation::TemplateDictUnshipped) {
        return None;
    }
    SHIPPED
        .iter()
        .copied()
        .find(|dictionary| dictionary.id == id)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Plain,
    Zstd {
        level: Level,
        dictionary: Dictionary,
    },
}

fn prepared(dictionary: Dictionary) -> Option<&'static PreparedDictionary> {
    static GATELOG: OnceLock<PreparedDictionary> = OnceLock::new();
    static TEMPLATE: OnceLock<PreparedDictionary> = OnceLock::new();
    match dictionary.id {
        GATELOG_V1 => Some(GATELOG.get_or_init(|| PreparedDictionary::new(Dictionary::GATELOG_V1.bytes))),
        TEMPLATE_V1 => Some(TEMPLATE.get_or_init(|| PreparedDictionary::new(Dictionary::TEMPLATE_V1.bytes))),
        _ => None,
    }
}

pub(crate) fn compress(
    plain: &[u8],
    dictionary: Dictionary,
    level: Level,
) -> Result<Vec<u8>, WireError> {
    let result = match prepared(dictionary) {
        Some(dict) => dict.compress(plain, level.get()),
        None => nanocode_zstd::compress_with_dictionary(plain, dictionary.bytes(), level.get()),
    };
    result.map_err(|error| WireError::Codec(error.to_string()))
}

pub(crate) fn streaming(dictionary: Dictionary, size: u64) -> Result<StreamingDecoder, WireError> {
    let capacity = usize::try_from(size).map_err(|_| WireError::Truncated)?;
    let options = DecoderOptions {
        max_output_size: Some(capacity),
        single_frame: true,
        ..DecoderOptions::default()
    };
    Ok(match dictionary.bytes.is_empty() {
        true => StreamingDecoder::new(options),
        false => StreamingDecoder::with_dictionary(options, Cow::Borrowed(dictionary.bytes)),
    })
}

pub fn decompress(
    frame: &[u8],
    dictionary: Dictionary,
    expected: Option<u64>,
) -> Result<Vec<u8>, WireError> {
    decompress_bytes(frame, Cow::Borrowed(dictionary.bytes), expected)
}

pub(crate) fn decompress_bytes(
    frame: &[u8],
    dictionary: Cow<'static, [u8]>,
    expected: Option<u64>,
) -> Result<Vec<u8>, WireError> {
    let size = match parse_frame_header(frame) {
        Ok(FrameHeader::Zstandard(header)) => header.content_size,
        Ok(_) => None,
        Err(error) => return Err(codec_error(error)),
    }
    .ok_or(WireError::Truncated)?;
    if let Some(declared) = expected.filter(|declared| *declared != size) {
        return Err(WireError::Length {
            declared,
            actual: size,
        });
    }
    let capacity = usize::try_from(size).map_err(|_| WireError::Truncated)?;
    let options = DecoderOptions {
        max_output_size: Some(capacity),
        single_frame: true,
        ..DecoderOptions::default()
    };
    thread_local! {
        static DECODER: RefCell<StreamingDecoder> = RefCell::new(StreamingDecoder::default());
    }
    let dict = (!dictionary.is_empty()).then_some(dictionary);
    DECODER.with_borrow_mut(|decoder| decoder.decompress_reuse(frame, options, dict).map_err(codec_error))
}

#[cfg(not(nanocode_gates_only))]
fn codec_error(error: nanocode_zstd::Error) -> WireError {
    WireError::Codec(error.to_string())
}

#[cfg(nanocode_gates_only)]
fn codec_error(_error: nanocode_zstd::Error) -> WireError {
    WireError::Codec(String::from("zstd"))
}
