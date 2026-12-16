use nanocode_types_core::responses::ResponseItem;
pub use nanocode_types_core::tools::*;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, OnceLock},
    time::Duration,
};

pub const EFFECT_KEY_BYTES: usize = 16;

pub type EffectKey = [u8; EFFECT_KEY_BYTES];

#[cfg(not(target_family = "wasm"))]
pub type ToolCallFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[cfg(target_family = "wasm")]
pub type ToolCallFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

pub trait CellGate: Send + Sync {
    fn needs_row(&self, tool: &str) -> bool;

    fn gated(&self) -> bool;

    fn gate(&self) -> ToolCallFuture<'_, Result<(), String>>;
}

pub trait HistorySource: Send + Sync {
    fn items(&self) -> Vec<ResponseItem>;
}

#[derive(Default)]
pub struct SharedHistory {
    items: OnceLock<Arc<Vec<ResponseItem>>>,
    source: Option<Box<dyn HistorySource>>,
}

impl SharedHistory {
    #[must_use]
    pub fn new(items: Arc<Vec<ResponseItem>>) -> Self {
        Self {
            items: OnceLock::from(items),
            source: None,
        }
    }

    #[must_use]
    pub fn from_source(source: impl HistorySource + 'static) -> Self {
        Self {
            items: OnceLock::new(),
            source: Some(Box::new(source)),
        }
    }

    pub fn items(&self) -> &Arc<Vec<ResponseItem>> {
        self.items.get_or_init(|| {
            Arc::new(
                self.source
                    .as_ref()
                    .map_or_else(Vec::new, |source| source.items()),
            )
        })
    }
}

#[derive(Clone, Copy)]
enum History<'a> {
    Borrowed(&'a [ResponseItem]),
    Shared(&'a Arc<SharedHistory>),
}

#[derive(Clone, Copy)]
pub struct ToolContext<'a> {
    model: &'a str,
    session_id: &'a str,
    root_session_id: Option<&'a str>,
    call_id: &'a str,
    turn_id: Option<&'a str>,
    deferred_output: bool,
    history: History<'a>,
    output_token_budget: usize,
    host_context: Option<&'a str>,
    instruction_revision: Option<u64>,
    run_time: Option<Duration>,
    directory: Option<&'a std::path::Path>,
    tool_settings: ToolSettings,
    effect_key: Option<EffectKey>,
    cell_gate: Option<&'a Arc<dyn CellGate>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolSettings {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lenient_patches: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_wait_ms: Option<u64>,
}

impl ToolSettings {
    pub const DEFAULT: Self = Self {
        lenient_patches: false,
        min_wait_ms: None,
    };

    #[must_use]
    pub const fn is_default(&self) -> bool {
        !self.lenient_patches && self.min_wait_ms.is_none()
    }
}

impl<'a> ToolContext<'a> {
    #[must_use]
    pub const fn new(
        model: &'a str,
        session_id: &'a str,
        call_id: &'a str,
        history: &'a [ResponseItem],
        output_token_budget: usize,
    ) -> Self {
        Self {
            model,
            session_id,
            root_session_id: None,
            call_id,
            turn_id: None,
            deferred_output: false,
            history: History::Borrowed(history),
            output_token_budget,
            host_context: None,
            instruction_revision: None,
            run_time: None,
            directory: None,
            tool_settings: ToolSettings::DEFAULT,
            effect_key: None,
            cell_gate: None,
        }
    }

    #[must_use]
    pub const fn with_shared_history(mut self, history: &'a Arc<SharedHistory>) -> Self {
        self.history = History::Shared(history);
        self
    }

    #[must_use]
    pub const fn shared_history(self) -> Option<&'a Arc<SharedHistory>> {
        match self.history {
            History::Shared(history) => Some(history),
            History::Borrowed(_) => None,
        }
    }

    #[must_use]
    pub const fn with_instruction_revision(mut self, revision: Option<u64>) -> Self {
        self.instruction_revision = revision;
        self
    }

    #[must_use]
    pub const fn instruction_revision(self) -> Option<u64> {
        self.instruction_revision
    }

    #[must_use]
    pub const fn with_run_time(mut self, run_time: Option<Duration>) -> Self {
        self.run_time = run_time;
        self
    }

    #[must_use]
    pub const fn run_time(self) -> Option<Duration> {
        self.run_time
    }

    #[must_use]
    pub const fn with_directory(mut self, directory: Option<&'a std::path::Path>) -> Self {
        self.directory = directory;
        self
    }

    #[must_use]
    pub const fn directory(self) -> Option<&'a std::path::Path> {
        self.directory
    }

    #[must_use]
    pub const fn with_effect_key(mut self, effect_key: Option<EffectKey>) -> Self {
        self.effect_key = effect_key;
        self
    }

    #[must_use]
    pub const fn effect_key(self) -> Option<EffectKey> {
        self.effect_key
    }

    #[must_use]
    pub const fn with_cell_gate(mut self, cell_gate: Option<&'a Arc<dyn CellGate>>) -> Self {
        if cell_gate.is_some() {
            self.cell_gate = cell_gate;
        }
        self
    }

    #[must_use]
    pub const fn cell_gate(self) -> Option<&'a Arc<dyn CellGate>> {
        self.cell_gate
    }

    #[must_use]
    pub const fn with_tool_settings(mut self, tool_settings: ToolSettings) -> Self {
        self.tool_settings = tool_settings;
        self
    }

    #[must_use]
    pub const fn tool_settings(self) -> ToolSettings {
        self.tool_settings
    }

    #[doc(hidden)]
    #[must_use]
    pub const fn with_host_context(mut self, host_context: Option<&'a str>) -> Self {
        self.host_context = host_context;
        self
    }

    #[doc(hidden)]
    #[must_use]
    pub const fn host_context(self) -> Option<&'a str> {
        self.host_context
    }

    #[must_use]
    pub const fn model(self) -> &'a str {
        self.model
    }

    #[must_use]
    pub const fn session_id(self) -> &'a str {
        self.session_id
    }

    #[must_use]
    pub const fn with_root_session_id(mut self, root_session_id: Option<&'a str>) -> Self {
        self.root_session_id = root_session_id;
        self
    }

    #[must_use]
    pub const fn root_session_id(self) -> &'a str {
        match self.root_session_id {
            Some(root_session_id) => root_session_id,
            None => self.session_id,
        }
    }

    #[must_use]
    pub const fn call_id(self) -> &'a str {
        self.call_id
    }

    #[must_use]
    pub const fn with_session_id(mut self, session_id: &'a str) -> Self {
        self.session_id = session_id;
        self
    }

    #[must_use]
    pub const fn with_turn_id(mut self, turn_id: Option<&'a str>) -> Self {
        self.turn_id = turn_id;
        self
    }

    #[must_use]
    pub const fn with_deferred_output(mut self) -> Self {
        self.deferred_output = true;
        self
    }

    #[must_use]
    pub const fn deferred_output(self) -> bool {
        self.deferred_output
    }

    #[must_use]
    pub const fn turn_id(self) -> Option<&'a str> {
        self.turn_id
    }

    #[must_use]
    pub fn history(self) -> &'a [ResponseItem] {
        match self.history {
            History::Borrowed(history) => history,
            History::Shared(history) => history.items(),
        }
    }

    #[must_use]
    pub const fn output_token_budget(self) -> usize {
        self.output_token_budget
    }
}

pub enum ToolInput {
    Function(Box<RawValue>),

    Freeform(String),

    /// Function arguments whose JSON lies in text shared with its owner, such as the recorded
    /// model response that called the tool, read in place rather than copied.
    SharedFunction(SharedJson),
}

/// One JSON value within text it shares with its owner.
#[derive(Clone)]
pub struct SharedJson {
    text: Arc<str>,
    range: std::ops::Range<usize>,
}

impl SharedJson {
    /// The JSON value the bytes of range within text hold. It refuses a range off text's char
    /// boundaries and bytes that are not one JSON value, and keeps only the value's own bytes,
    /// without the whitespace around it.
    pub fn new(text: Arc<str>, range: std::ops::Range<usize>) -> Result<Self, serde_json::Error> {
        use serde::de::Error as _;
        let Some(slice) = text.get(range.clone()) else {
            return Err(serde_json::Error::custom(
                "shared JSON lies on its text's char boundaries",
            ));
        };
        let value = serde_json::from_str::<&RawValue>(slice)?.get();
        let start = range.start + (value.as_ptr() as usize - slice.as_ptr() as usize);
        let range = start..start + value.len();
        Ok(Self { text, range })
    }

    #[must_use]
    pub fn get(&self) -> &str {
        &self.text[self.range.clone()]
    }

    /// The value as a raw value, read in place: it parses the bytes again, without copying them.
    pub fn raw(&self) -> Result<&RawValue, serde_json::Error> {
        serde_json::from_str(self.get())
    }

    /// An owned copy of the value's bytes.
    #[must_use]
    pub fn to_raw(&self) -> Box<RawValue> {
        RawValue::from_string(self.get().to_owned()).expect("shared JSON holds one JSON value")
    }
}

impl ToolInput {
    pub fn function_json(&self) -> Result<&RawValue, ToolInputError> {
        match self {
            Self::Function(input) => Ok(input),
            Self::SharedFunction(input) => input.raw().map_err(ToolInputError::Decode),
            Self::Freeform(_) => Err(ToolInputError::ExpectedFunction),
        }
    }

    /// The function arguments' JSON text, read in place.
    pub fn function_str(&self) -> Result<&str, ToolInputError> {
        match self {
            Self::Function(input) => Ok(input.get()),
            Self::SharedFunction(input) => Ok(input.get()),
            Self::Freeform(_) => Err(ToolInputError::ExpectedFunction),
        }
    }

    pub fn decode_json<T: DeserializeOwned>(&self) -> Result<T, ToolInputError> {
        serde_json::from_str(self.function_str()?).map_err(ToolInputError::Decode)
    }

    /// The function arguments as an owned raw value, copying shared ones.
    pub fn function_raw(&self) -> Result<Box<RawValue>, ToolInputError> {
        match self {
            Self::Function(input) => Ok(input.clone()),
            Self::SharedFunction(input) => Ok(input.to_raw()),
            Self::Freeform(_) => Err(ToolInputError::ExpectedFunction),
        }
    }

    /// The input with shared function arguments copied into their own raw value.
    #[must_use]
    pub fn into_owned(self) -> Self {
        match self {
            Self::SharedFunction(input) => Self::Function(input.to_raw()),
            input => input,
        }
    }

    pub fn into_freeform(self) -> Result<String, ToolInputError> {
        match self {
            Self::Freeform(input) => Ok(input),
            Self::Function(_) | Self::SharedFunction(_) => Err(ToolInputError::ExpectedFreeform),
        }
    }
}

#[derive(Debug)]
pub enum ToolInputError {
    ExpectedFunction,

    ExpectedFreeform,

    Decode(serde_json::Error),
}

impl std::fmt::Display for ToolInputError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ExpectedFunction => formatter.write_str("expected JSON function arguments"),
            Self::ExpectedFreeform => formatter.write_str("expected freeform tool input"),
            Self::Decode(value) => write!(formatter, "failed to parse function arguments: {value}"),
        }
    }
}

impl std::error::Error for ToolInputError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Decode(value) => Some(value),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningTask {
    pub id: String,
    pub label: String,
    pub silent_for: Duration,
}

pub trait Tool: Send + Sync + 'static {
    fn definition(&self) -> ToolDefinition;

    fn supports_parallel_tool_calls(&self) -> bool {
        false
    }

    fn running_tasks(&self) -> Vec<RunningTask> {
        Vec::new()
    }

    fn background_tasks(&self) -> Vec<RunningTask> {
        self.running_tasks()
    }

    #[cfg(not(target_family = "wasm"))]
    fn end_turn<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 self,
        _session_id: &'life1 str,
        _turn_id: &'life2 str,
        _hook_event_name: &'life3 str,
    ) -> Pin<Box<dyn Future<Output = Result<(), ToolError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { Ok(()) })
    }

    #[cfg(target_family = "wasm")]
    #[must_use]
    fn end_turn<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 self,
        _session_id: &'life1 str,
        _turn_id: &'life2 str,
        _hook_event_name: &'life3 str,
    ) -> Pin<Box<dyn Future<Output = Result<(), ToolError>> + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { Ok(()) })
    }

    #[cfg(not(target_family = "wasm"))]
    fn execute<'life0, 'life1, 'async_trait>(
        &'life0 self,
        input: ToolInput,
        context: ToolContext<'life1>,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait;

    #[cfg(target_family = "wasm")]
    #[must_use]
    fn execute<'life0, 'life1, 'async_trait>(
        &'life0 self,
        input: ToolInput,
        context: ToolContext<'life1>,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait;

    #[cfg(not(target_family = "wasm"))]
    fn recover<'life0, 'life1, 'async_trait>(
        &'life0 self,
        _input: ToolInput,
        _context: ToolContext<'life1>,
    ) -> Option<Pin<Box<dyn Future<Output = Option<ToolOutput>> + Send + 'async_trait>>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        None
    }

    #[cfg(target_family = "wasm")]
    fn recover<'life0, 'life1, 'async_trait>(
        &'life0 self,
        _input: ToolInput,
        _context: ToolContext<'life1>,
    ) -> Option<Pin<Box<dyn Future<Output = Option<ToolOutput>> + 'async_trait>>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        None
    }
}

pub trait ToolCollection: Sized {
    type Error;

    fn add_shared_tool(self, tool: std::sync::Arc<dyn Tool>) -> Result<Self, Self::Error>;

    fn add_shared_tools(
        self,
        tools: impl IntoIterator<Item = std::sync::Arc<dyn Tool>>,
    ) -> Result<Self, Self::Error> {
        tools
            .into_iter()
            .try_fold(self, |collection, tool| collection.add_shared_tool(tool))
    }
}

#[derive(Debug)]
pub enum ToolsBuildError {
    HostInitialization(String),

    EmptyName,

    EmptyWorkingDirectory,

    EmptyDefaultShell,

    DuplicateName(Box<str>),

    DuplicateSource(&'static str),

    BuiltInName(Box<str>),

    ReservedName(Box<str>),

    InvalidPublicName(Box<str>),

    NormalizedNameCollision {
        first: Box<str>,

        second: Box<str>,

        normalized: Box<str>,
    },
}

impl std::fmt::Display for ToolsBuildError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HostInitialization(value) => {
                write!(formatter, "host tool initialization failed: {value}")
            }
            Self::EmptyName => formatter.write_str("tool name must not be empty"),
            Self::EmptyWorkingDirectory => {
                formatter.write_str("working directory override must not be empty")
            }
            Self::EmptyDefaultShell => {
                formatter.write_str("default shell override must not be empty")
            }
            Self::DuplicateName(value) => write!(
                formatter,
                "tool name `{value}` is registered more than once"
            ),
            Self::DuplicateSource(value) => write!(
                formatter,
                "tool source `{value}` is configured more than once"
            ),
            Self::BuiltInName(value) => write!(
                formatter,
                "tool name `{value}` conflicts with an enabled built-in tool"
            ),
            Self::ReservedName(value) => write!(
                formatter,
                "tool name `{value}` is reserved by the Code Mode host"
            ),
            Self::InvalidPublicName(value) => write!(
                formatter,
                "invalid public tool name `{value}`; expected 1-128 ASCII bytes beginning with an alphanumeric and containing only alphanumerics, `.`, `_`, `:`, or `-`"
            ),
            Self::NormalizedNameCollision {
                first,
                second,
                normalized,
            } => write!(
                formatter,
                "tool names `{first}` and `{second}` both normalize to Code Mode name `{normalized}`"
            ),
        }
    }
}

impl std::error::Error for ToolsBuildError {}
