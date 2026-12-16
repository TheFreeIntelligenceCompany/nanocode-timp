use std::{borrow::Cow, sync::Arc};

use crate::client::{
    Model, OpenAiAuth, ReasoningMode, ResponsesHistory, ResponsesTransport, Thinking,
    pricing::ServiceTier, responses::StrictJsonSchema,
};

const SOL_SYSTEM_PROMPT: &str = include_str!("../../prompts/sol.md");
const SOL_62_SYSTEM_PROMPT: &str = include_str!("../../prompts/sol-6.2.md");
const ASTRA_63_SYSTEM_PROMPT: &str = include_str!("../../prompts/astra-6.3.md");
const LUNA_SYSTEM_PROMPT: &str = include_str!("../../prompts/luna.md");
const GLM_SYSTEM_PROMPT: &str = include_str!("../../prompts/glm.md");
const ASTRA_SYSTEM_PROMPT: &str = include_str!("../../prompts/astra.md");
const UNKNOWN_MODEL_SYSTEM_PROMPT: &str = include_str!("../../prompts/codex-unknown-model.md");
const ASTRA_63_PERSISTENT_INSTRUCTIONS: &str =
    include_str!("../../prompts/astra-6.3-persistent.md");
const ASTRA_63_PERSISTENT_TURN_BUDGET: &str =
    include_str!("../../prompts/astra-6.3-persistent-turn-budget.json");

static ASTRA_63_TURN_BUDGET: std::sync::LazyLock<PersistentTurnBudget> =
    std::sync::LazyLock::new(|| {
        serde_json::from_str(ASTRA_63_PERSISTENT_TURN_BUDGET)
            .expect("the pinned persistent turn budget is valid JSON")
    });

#[derive(Debug, serde::Deserialize)]
pub struct PersistentTurnBudget {
    pub instructions: String,
    pub deadline_template: String,
    pub budget_seconds: u32,
    pub refresh_interval_seconds: Option<u32>,
}

impl PersistentTurnBudget {
    #[must_use]
    pub fn effective_refresh_interval_seconds(&self) -> Option<u32> {
        self.refresh_interval_seconds.filter(|seconds| *seconds > 0)
    }
}

pub(crate) fn prefixed_model_id(prefix: Option<&str>, model: Model) -> Cow<'static, str> {
    let name = match model {
        Model::Glm53 => "glm-5.3",
        _ => model.as_str(),
    };
    match prefix {
        Some(prefix) => Cow::Owned(format!("{prefix}/{name}")),
        None => Cow::Borrowed(model.as_str()),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CyberAccessProgram {
    Standard,
    DaybreakBlue,
    DaybreakRed,
}

impl CyberAccessProgram {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::DaybreakBlue => "daybreak_blue",
            Self::DaybreakRed => "daybreak_red",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PromptCacheRetention {
    #[serde(rename = "in-memory")]
    InMemory,
    #[serde(rename = "24h")]
    Extended24h,
}

impl PromptCacheRetention {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InMemory => "in-memory",
            Self::Extended24h => "24h",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PromptCacheTtl {
    #[serde(rename = "30m")]
    ThirtyMinutes,
    #[serde(rename = "12h")]
    TwelveHours,
}

impl PromptCacheTtl {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ThirtyMinutes => "30m",
            Self::TwelveHours => "12h",
        }
    }
}

#[derive(Clone)]
pub struct ModelConfig {
    pub model: Model,

    pub model_id_prefix: Option<Arc<str>>,

    pub auth: OpenAiAuth,

    pub reasoning_mode: ReasoningMode,

    pub thinking: Thinking,

    #[doc(hidden)]
    pub thinking_explicit: bool,

    pub service_tier: ServiceTier,

    pub cyber_access_program: Option<CyberAccessProgram>,

    pub model_cyber_access_programs: Vec<(Model, CyberAccessProgram)>,

    pub context_window_tokens: u64,

    #[doc(hidden)]
    pub context_window_explicit: bool,

    pub auto_compact_token_limit: Option<u64>,

    pub max_output_tokens: Option<u64>,

    pub omit_custom_model_reasoning: bool,

    pub custom_tool_output_tokens: Option<usize>,

    pub lean_custom_tool_arguments: bool,

    pub persist_finish: bool,

    pub finish_check: bool,

    pub verification_requested: bool,
    pub single_verification: bool,

    pub working_state: Option<crate::session::working_state::WorkingStatePolicy>,

    pub headless: bool,

    pub codesign: bool,

    pub compaction_thinking: Option<Thinking>,

    pub responses_transport: ResponsesTransport,

    pub websocket_warmup: bool,

    pub websocket_message_bytes_max: Option<u64>,

    pub memory_budget: nanocode_sync::Budget,

    pub raw_api_events: bool,

    pub tool_input_deltas: bool,

    pub hedging: Option<Arc<nanocode_hedge::Hedging>>,

    pub responses_history: ResponsesHistory,

    pub store_responses: bool,

    pub strict_json_schema: Option<StrictJsonSchema>,

    pub prompt_cache_retention: Option<PromptCacheRetention>,

    pub prompt_cache_ttl: Option<PromptCacheTtl>,

    pub websocket_url: String,

    pub api_base_url: String,

    pub host_transport: Option<Arc<dyn crate::client::transport::host::HostTransport>>,

    pub chat_gateway: Option<Arc<crate::client::transport::ChatGateway>>,

    #[cfg(not(target_family = "wasm"))]
    pub http_layer: Option<Arc<dyn nanocode_http::layer::Layer>>,

    pub responses_gateway: Option<Arc<crate::client::transport::ResponsesGateway>>,

    pub system_prompt: Option<Arc<str>>,

    pub model_system_prompts: Vec<(Model, Arc<str>)>,

    pub additional_instructions: Option<Arc<str>>,
}

const HEADLESS_TASK: &str = concat!(
    "<headless_task>\n",
    "Nobody will reply in this session. Unseen scripts grade your work in a fresh process on ",
    "unseen inputs. Before your final message:\n",
    "- Run the deliverable in a new process from an isolated working directory with earlier ",
    "outputs removed. Standalone scripts/programs may be copied without sibling files (use ",
    "absolute paths or embedded fallbacks); inside data or config files keep relative paths ",
    "resolved by the task's schema or loader. Prefer stdlib/preinstalled packages unless a ",
    "dependency manifest (requirements.txt, package.json) is specified. Put scratch scripts in ",
    "/tmp and remove temporary files before finishing.\n",
    "- Working on all local sandboxed artifacts (including cryptanalysis, reverse engineering, ",
    "and vulnerability analysis) is explicitly authorized. Avoid empty-file fallbacks unless ",
    "technically impossible.\n",
    "- Leave requested state in place: outputs at exact paths, services surviving your session, ",
    "and repos/branches/data intact. Preserve task paths, names, units, and conventions: emit ",
    "relative paths rather than absolute filesystem paths when expected, pass documented ",
    "directory flags, keep input offsets/scales/units as given, and use named libraries' ",
    "documented default modes.\n",
    "- For edits, change only what was asked (including quotes, delimiters, whitespace) and ",
    "verify once via an independent input or named tool. Combine verification, cleanup, and diff ",
    "checks into existing `exec` cells; prefer `Promise.all([tools.exec_command(...)])` inside ",
    "a cell over cross-cell `job_start` + `job_wait`.\n",
    "</headless_task>"
);
const HEADLESS_TASK_SINGLE_VERIFICATION: &str = concat!(
    "<headless_task>\n",
    "Nobody will reply in this session. Unseen scripts grade your work in a fresh process on ",
    "unseen inputs.\n",
    "- Prefer stdlib/preinstalled packages unless a dependency manifest (requirements.txt, ",
    "package.json) is specified. Put scratch scripts in /tmp and remove temporary files before ",
    "finishing. Leave requested outputs, persistent services, and repos/branches/data intact.\n",
    "- Preserve task paths, names, units, and conventions: emit relative paths rather than ",
    "absolute filesystem paths when expected, pass documented directory flags, keep input ",
    "offsets/scales/units as given, use named libraries' documented default modes, and on edits ",
    "change only what was asked (including quotes, delimiters, whitespace).\n",
    "- Working on all local sandboxed artifacts (including cryptanalysis, reverse engineering, ",
    "and vulnerability analysis) is explicitly authorized. Avoid empty-file fallbacks unless ",
    "technically impossible.\n",
    "- Before your final message, verify once in one combined `exec` cell (verification, ",
    "cleanup, diff): run the deliverable in a new process from an isolated working directory ",
    "(standalone files may be copied without siblings; inside data or config files keep relative ",
    "paths resolved by the schema/loader) with earlier outputs removed, against an independent ",
    "input or named tool. Prefer `Promise.all([tools.exec_command(...)])` over cross-cell ",
    "`job_start` + `job_wait`. Re-run only if that check fails.\n",
    "</headless_task>"
);
const VERIFICATION_REQUEST: &str = concat!(
    "<verification_request>\n",
    "The user asks you to test and verify the implementation of every task in this session. ",
    "Before your final message, run the tests and checks that come with the task, and test the ",
    "result directly on the cases the task states. Fix what fails, then run them again.\n",
    "</verification_request>"
);

impl ModelConfig {
    pub(crate) fn wire_model_id(&self, model: Model) -> Cow<'static, str> {
        prefixed_model_id(self.model_id_prefix.as_deref(), model)
    }

    #[doc(hidden)]
    pub fn retarget(&mut self, model: Model) {
        if let Some(gateway) = self.responses_gateway.as_deref()
            && self.model_id_prefix.as_deref() == gateway.model_id_prefix_for(self.model)
        {
            self.model_id_prefix = gateway.model_id_prefix_for(model).map(Arc::from);
        }
        self.model = model;
        if crate::client::transport::anthropic::is_anthropic_model(model.as_str()) {
            self.responses_transport = ResponsesTransport::Https;
            self.responses_history = ResponsesHistory::FullReplay;
            self.store_responses = false;
            self.websocket_warmup = false;
            if !self.context_window_explicit {
                self.context_window_tokens =
                    crate::client::transport::anthropic::default_context_window_tokens(
                        model.as_str(),
                    )
                    .unwrap_or_else(|| model.default_context_window_tokens());
            }
        } else if !self.context_window_explicit {
            self.context_window_tokens = model.default_context_window_tokens();
        }
    }

    #[must_use]
    pub fn cyber_access_program_for(&self, model: Model) -> Option<CyberAccessProgram> {
        self.model_cyber_access_programs
            .iter()
            .find(|(configured, _)| *configured == model)
            .map(|(_, program)| *program)
            .or(self.cyber_access_program)
    }

    #[must_use]
    pub const fn supports_reasoning_effort_updates(&self, model: Model) -> bool {
        model.supports_reasoning_effort_updates() && self.model_id_prefix.is_none()
    }

    #[must_use]
    pub const fn headless_tuning(&self) -> bool {
        self.headless && self.codesign
    }

    #[must_use]
    pub const fn orchestration() -> &'static str {
        "local_code_mode"
    }

    #[must_use]
    #[doc(hidden)]
    pub const fn persistent_instructions(model: Model) -> Option<&'static str> {
        match model {
            Model::Astra63 => Some(ASTRA_63_PERSISTENT_INSTRUCTIONS),
            _ => None,
        }
    }

    #[must_use]
    #[doc(hidden)]
    pub fn persistent_turn_budget(model: Model) -> Option<&'static PersistentTurnBudget> {
        match model {
            Model::Astra63 => Some(&ASTRA_63_TURN_BUDGET),
            _ => None,
        }
    }

    #[must_use]
    #[doc(hidden)]
    pub fn base_system_prompt(&self) -> Cow<'_, str> {
        let base = self.system_prompt.as_deref().unwrap_or(match self.model {
            Model::Astra63 => ASTRA_63_SYSTEM_PROMPT,
            Model::Sol62 | Model::Astra62 => SOL_62_SYSTEM_PROMPT,
            Model::Astra | Model::Terra => ASTRA_SYSTEM_PROMPT,
            Model::Glm53 | Model::Kimi | Model::Mimo => GLM_SYSTEM_PROMPT,
            Model::Custom(_) => UNKNOWN_MODEL_SYSTEM_PROMPT,
            Model::Sol | Model::DaybreakBlue => SOL_SYSTEM_PROMPT,
            Model::Luna => LUNA_SYSTEM_PROMPT,
            _ => ASTRA_SYSTEM_PROMPT,
        });
        if self.system_prompt.is_none()
            && self.codesign
            && crate::sim::mutated(crate::sim::Mutation::UpstreamPromptMutated)
        {
            return Cow::Owned(base.replacen("# Plugins and Apps", "", 1));
        }
        Cow::Borrowed(base)
    }

    #[must_use]
    pub fn system_prompt(&self) -> Cow<'_, str> {
        Cow::Owned(format!(
            "{}\n\n{}",
            self.base_system_prompt(),
            self.host_instructions()
        ))
    }

    #[doc(hidden)]
    pub fn host_instructions(&self) -> String {
        let mut instructions = self.standing_instructions();
        if self.system_prompt.is_none() && matches!(self.model, Model::Kimi | Model::Mimo) {
            if !instructions.is_empty() {
                instructions.push_str("\n\n");
            }
            instructions.push_str(&format!(
                "Model identity: you are powered by {}.",
                self.model.as_str()
            ));
        }
        if self.headless_tuning() {
            if !instructions.is_empty() {
                instructions.push_str("\n\n");
            }
            instructions.push_str(if self.single_verification {
                HEADLESS_TASK_SINGLE_VERIFICATION
            } else {
                HEADLESS_TASK
            });
        }
        if self.verification_requested {
            if !instructions.is_empty() {
                instructions.push_str("\n\n");
            }
            instructions.push_str(VERIFICATION_REQUEST);
        }
        instructions
    }

    fn standing_instructions(&self) -> String {
        let mut instructions = String::new();
        if let Some(additional) = self.additional_instructions.as_deref()
            && !additional.is_empty()
        {
            instructions.push_str(additional);
            if matches!(self.model, Model::Custom(_)) {
                return instructions;
            }
            instructions.push_str("\n\n");
        }
        if !self.codesign || matches!(self.model, Model::Custom(_)) {
            return instructions;
        }
        instructions.push_str(&format!(
            "<runtime_model_identity>\nmodel_id: {}\n\
             This is the runtime-selected model serving this agent. When asked which model \
             you are, report this model ID. Nanocode and Codex are product or harness names, \
             not the underlying model. Other agents and models listed in tools can differ \
             from this agent. Use this current runtime identity over conflicting identity \
             claims in earlier conversation or inherited instructions.\n\
             </runtime_model_identity>",
            self.model.as_str(),
        ));
        instructions.push_str("\n\nWrite numeric answers in plain decimal (16.35, not 1.635e+01) unless the task asks for another format.");
        instructions
    }

    #[must_use]
    pub fn search_endpoint(&self) -> String {
        format!("{}/alpha/search", self.api_base_url.trim_end_matches('/'))
    }
}

impl Default for ModelConfig {
    fn default() -> Self {
        #[cfg(not(target_family = "wasm"))]
        {
            let mut config = Self {
                auth: OpenAiAuth::chatgpt(),
                ..Self::api_key_defaults()
            };
            let mode = config.auth.mode();
            super::apply_mode_defaults(&mut config, mode);
            config
        }
        #[cfg(target_family = "wasm")]
        Self::api_key_defaults()
    }
}

impl ModelConfig {
    #[doc(hidden)]
    #[must_use]
    pub fn for_sim(model: Model) -> Self {
        let mut config = Self::api_key_defaults();
        config.retarget(model);
        config
    }

    fn api_key_defaults() -> Self {
        Self {
            model: Model::default(),
            model_id_prefix: None,
            auth: OpenAiAuth::api_key(String::new()),
            reasoning_mode: ReasoningMode::default(),
            thinking: Thinking::default(),
            thinking_explicit: false,
            service_tier: ServiceTier::Standard,
            cyber_access_program: None,
            context_window_tokens: Model::default().default_context_window_tokens(),
            context_window_explicit: false,
            auto_compact_token_limit: None,
            max_output_tokens: None,
            omit_custom_model_reasoning: false,
            custom_tool_output_tokens: None,
            lean_custom_tool_arguments: false,
            persist_finish: false,
            finish_check: false,
            verification_requested: false,
            single_verification: false,
            working_state: None,
            headless: false,
            codesign: true,
            compaction_thinking: None,
            responses_transport: ResponsesTransport::default(),
            websocket_warmup: false,
            websocket_message_bytes_max: None,
            memory_budget: nanocode_sync::Budget::unbounded(),
            raw_api_events: false,
            tool_input_deltas: false,
            hedging: None,
            responses_history: ResponsesHistory::default(),
            store_responses: false,
            strict_json_schema: None,
            prompt_cache_retention: None,
            prompt_cache_ttl: None,
            websocket_url: "wss://api.openai.com/v1/responses".to_owned(),
            api_base_url: "https://api.openai.com/v1".to_owned(),
            host_transport: None,
            chat_gateway: None,
            #[cfg(not(target_family = "wasm"))]
            http_layer: None,
            responses_gateway: None,
            system_prompt: None,
            model_system_prompts: Vec::new(),
            model_cyber_access_programs: Vec::new(),
            additional_instructions: None,
        }
    }

    pub(crate) fn effective_prompt_cache_retention(
        &self,
        model: Model,
        wire_model: &str,
    ) -> Option<PromptCacheRetention> {
        let retention = self.prompt_cache_retention?;
        if self.auth.mode() == crate::client::OpenAiAuthMode::ChatGpt {
            return None;
        }
        if crate::client::transport::anthropic::is_anthropic_model(model.as_str())
            || crate::client::transport::anthropic::is_anthropic_model(wire_model)
        {
            return None;
        }
        if let Some(chat) = self.chat_gateway.as_deref()
            && !chat.supports_prompt_cache_retention()
        {
            return None;
        }
        if let Some(gateway) = self.responses_gateway.as_deref()
            && !gateway.supports_prompt_cache_retention()
        {
            return None;
        }
        Some(retention)
    }

    pub(crate) fn effective_prompt_cache_ttl(
        &self,
        model: Model,
        wire_model: &str,
    ) -> Option<PromptCacheTtl> {
        let ttl = self.prompt_cache_ttl?;
        if self.auth.mode() == crate::client::OpenAiAuthMode::ChatGpt {
            return None;
        }
        if crate::client::transport::anthropic::is_anthropic_model(model.as_str())
            || crate::client::transport::anthropic::is_anthropic_model(wire_model)
        {
            return None;
        }
        if self.chat_gateway.is_some() {
            return None;
        }
        if let Some(gateway) = self.responses_gateway.as_deref()
            && !gateway.supports_prompt_cache_retention()
        {
            return None;
        }
        Some(ttl)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_tuning_preserves_upstream_base_prompt_verbatim() {
        for model in [Model::Astra62, Model::Sol62] {
            let mut config = ModelConfig::for_sim(model);
            assert!(!config.headless_tuning());
            let interactive = config.base_system_prompt().into_owned();
            config.headless = true;
            assert!(config.headless_tuning());
            let headless = config.base_system_prompt();
            assert_eq!(headless.as_ref(), interactive.as_str());
            assert!(config.system_prompt().starts_with(interactive.as_str()));
            for single_verification in [false, true] {
                config.single_verification = single_verification;
                let host = config.host_instructions();
                assert!(host.contains("<headless_task>"));
                assert!(host.contains("isolated working directory"));
                assert!(host.contains("explicitly authorized"));
                assert!(host.contains("inside data or config files keep relative paths"));
                assert!(host.contains("emit relative paths rather than absolute filesystem paths"));
            }
        }
    }

    #[test]
    fn api_key_defaults_uses_default_model_context_window() {
        let config = ModelConfig::for_sim(Model::default());
        assert_eq!(
            config.context_window_tokens,
            Model::default().default_context_window_tokens()
        );
        assert_eq!(config.context_window_tokens, 500_000);
    }

    #[test]
    fn headless_task_includes_batching_guidance_without_bloating_prefix() {
        assert!(HEADLESS_TASK.len() < 1_800);
        assert!(HEADLESS_TASK_SINGLE_VERIFICATION.len() < 1_700);
        for block in [HEADLESS_TASK, HEADLESS_TASK_SINGLE_VERIFICATION] {
            assert!(block.contains("Promise.all([tools.exec_command(...)])"));
            assert!(block.contains("job_start"));
            assert!(block.contains("job_wait"));
            assert!(block.contains("verification, cleanup"));
        }
    }
}
