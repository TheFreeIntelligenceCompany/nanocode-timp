mod antigravity;
mod claude;
mod codex;
mod pi;
mod runtime;

use std::{ops::Range, process::ExitCode};

use crate::rng::FNV_OFFSET;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PromptCacheMutation {
    #[default]
    None,
    GatesCompactionContextNoticeDropped,
    GatelogReplyCancelLosesThinking,
    ToolHostNestedToolsUnsorted,
    ToolHostDirectToolsUnsorted,
    ToolHostCodeModePinsSkipped,
    CodeModeExecDescPlatformDrift,
    CodeModeReplayWallTimeResets,
    SubagentsIdBeforePreamble,
    ClaudeFoldedCacheTtlDropped,
    ClaudeFoldedRequestedAtDropped,
    ClaudeFoldedPrefixDropped,
    ClaudeFoldedDateStrictTtlMatch,
    ClaudeBuildMismatchDropsPrefix,
    ClaudeDynamicToolsMutateTemplate,
    ClaudeCodeOnlyRebindMutatesTemplate,
    ClaudeForkDropsOneHourCache,
    ClaudeMessageThreadNotRestored,
    ClaudeTurnThinkingStrippedByMidTurnUser,
    ClaudeOpenAiIndexShiftedMessageId,
    ClaudeOpenAiForkChangesCacheKey,
    ClaudeCompactionDropsEffortUpdates,
    ClaudeCompactionRewritesCachedMedia,
    ClaudeToolSchemaKeysUncanonicalized,
    ClaudeBlobImageSizeUsesUrlLen,
    ClaudeSubscriptionDropsDefaultOneHourCache,
    CodexPromptCacheRetentionDropped,
    CodexPromptCacheTtlDropped,
    CodexUnsortedToolSchemaKeys,
    CodexResumedDeltaCleared,
    CodexFactsSessionIdUnrestored,
    CodexResumedContinuationPolicyUnseeded,
    CodexContinuationRestoredAfterImageRewrite,
    CodexTailSpliceDiscontinues,
    CodexLegacyRestoreSplicesLiveTools,
    CodexChatCompactionRewritesSystem,
    CodexChatDropsPromptCacheKey,
    CodexAnthropicSingleMessageBreakpoint,
    CodexChildInheritsParentSessionCacheKey,
    CodexStoredWsRenewalDropsContinuation,
    AgyResumeRebuildsPrefix,
    AgyForkPrefixDiverges,
    AgySubscriptionSessionConstant,
    AgyToolsOrderShuffled,
    AgyClearingMediaEstimateDiverges,
    AgyRawThoughtsEchoed,
    AgyGeminiApiSessionIdOmitted,
    AgyVertexConversationLabelOmitted,
    AgyGatewayTrajectorySourceOmitted,
    PiResumeRebuildsPrefix,
    PiGoogleAliasStripsThoughtSignature,
    PiResumeDropsOneHourCache,
    PiSubagentPromotesOneHourCache,
    PiOpenAiRetentionMissing,
    PiOpenAiAssistantIdShifts,
    PiToolOrderShuffled,
    PiResumeDropsThinking,
    PiResumeDropsDeveloperMessage,
    PiShortRetentionEmitsLongCache,
    PiSubscriptionUsesTopLevelInstructions,
    PiOpenAiFunctionCallOmitsStatus,
    PiGoogleRawThoughtsEchoed,
    PiGoogleSessionIdOmitted,
}

impl PromptCacheMutation {
    pub const ALL: &'static [Self] = &[
        Self::GatesCompactionContextNoticeDropped,
        Self::GatelogReplyCancelLosesThinking,
        Self::ToolHostNestedToolsUnsorted,
        Self::ToolHostDirectToolsUnsorted,
        Self::ToolHostCodeModePinsSkipped,
        Self::CodeModeExecDescPlatformDrift,
        Self::CodeModeReplayWallTimeResets,
        Self::SubagentsIdBeforePreamble,
        Self::ClaudeFoldedCacheTtlDropped,
        Self::ClaudeFoldedRequestedAtDropped,
        Self::ClaudeFoldedPrefixDropped,
        Self::ClaudeFoldedDateStrictTtlMatch,
        Self::ClaudeBuildMismatchDropsPrefix,
        Self::ClaudeDynamicToolsMutateTemplate,
        Self::ClaudeCodeOnlyRebindMutatesTemplate,
        Self::ClaudeForkDropsOneHourCache,
        Self::ClaudeMessageThreadNotRestored,
        Self::ClaudeTurnThinkingStrippedByMidTurnUser,
        Self::ClaudeOpenAiIndexShiftedMessageId,
        Self::ClaudeOpenAiForkChangesCacheKey,
        Self::ClaudeCompactionDropsEffortUpdates,
        Self::ClaudeCompactionRewritesCachedMedia,
        Self::ClaudeToolSchemaKeysUncanonicalized,
        Self::ClaudeBlobImageSizeUsesUrlLen,
        Self::ClaudeSubscriptionDropsDefaultOneHourCache,
        Self::CodexPromptCacheRetentionDropped,
        Self::CodexPromptCacheTtlDropped,
        Self::CodexUnsortedToolSchemaKeys,
        Self::CodexResumedDeltaCleared,
        Self::CodexFactsSessionIdUnrestored,
        Self::CodexResumedContinuationPolicyUnseeded,
        Self::CodexContinuationRestoredAfterImageRewrite,
        Self::CodexTailSpliceDiscontinues,
        Self::CodexLegacyRestoreSplicesLiveTools,
        Self::CodexChatCompactionRewritesSystem,
        Self::CodexChatDropsPromptCacheKey,
        Self::CodexAnthropicSingleMessageBreakpoint,
        Self::CodexChildInheritsParentSessionCacheKey,
        Self::CodexStoredWsRenewalDropsContinuation,
        Self::AgyResumeRebuildsPrefix,
        Self::AgyForkPrefixDiverges,
        Self::AgySubscriptionSessionConstant,
        Self::AgyToolsOrderShuffled,
        Self::AgyClearingMediaEstimateDiverges,
        Self::AgyRawThoughtsEchoed,
        Self::AgyGeminiApiSessionIdOmitted,
        Self::AgyVertexConversationLabelOmitted,
        Self::AgyGatewayTrajectorySourceOmitted,
        Self::PiResumeRebuildsPrefix,
        Self::PiGoogleAliasStripsThoughtSignature,
        Self::PiResumeDropsOneHourCache,
        Self::PiSubagentPromotesOneHourCache,
        Self::PiOpenAiRetentionMissing,
        Self::PiOpenAiAssistantIdShifts,
        Self::PiToolOrderShuffled,
        Self::PiResumeDropsThinking,
        Self::PiResumeDropsDeveloperMessage,
        Self::PiShortRetentionEmitsLongCache,
        Self::PiSubscriptionUsesTopLevelInstructions,
        Self::PiOpenAiFunctionCallOmitsStatus,
        Self::PiGoogleRawThoughtsEchoed,
        Self::PiGoogleSessionIdOmitted,
    ];

    pub fn parse(name: &str) -> Option<Self> {
        if name == "none" {
            return Some(Self::None);
        }
        Self::ALL.iter().copied().find(|m| m.name() == name)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::GatesCompactionContextNoticeDropped => "gates_compaction_context_notice_dropped",
            Self::GatelogReplyCancelLosesThinking => "gatelog_reply_cancel_loses_thinking",
            Self::ToolHostNestedToolsUnsorted => "tool_host_nested_tools_unsorted",
            Self::ToolHostDirectToolsUnsorted => "tool_host_direct_tools_unsorted",
            Self::ToolHostCodeModePinsSkipped => "tool_host_code_mode_pins_skipped",
            Self::CodeModeExecDescPlatformDrift => "code_mode_exec_desc_platform_drift",
            Self::CodeModeReplayWallTimeResets => "code_mode_replay_wall_time_resets",
            Self::SubagentsIdBeforePreamble => "subagents_id_before_preamble",
            Self::ClaudeFoldedCacheTtlDropped => "claude_folded_cache_ttl_dropped",
            Self::ClaudeFoldedRequestedAtDropped => "claude_folded_requested_at_dropped",
            Self::ClaudeFoldedPrefixDropped => "claude_folded_prefix_dropped",
            Self::ClaudeFoldedDateStrictTtlMatch => "claude_folded_date_strict_ttl_match",
            Self::ClaudeBuildMismatchDropsPrefix => "claude_build_mismatch_drops_prefix",
            Self::ClaudeDynamicToolsMutateTemplate => "claude_dynamic_tools_mutate_template",
            Self::ClaudeCodeOnlyRebindMutatesTemplate => "claude_code_only_rebind_mutates_template",
            Self::ClaudeForkDropsOneHourCache => "claude_fork_drops_one_hour_cache",
            Self::ClaudeMessageThreadNotRestored => "claude_message_thread_not_restored",
            Self::ClaudeTurnThinkingStrippedByMidTurnUser => {
                "claude_turn_thinking_stripped_by_mid_turn_user"
            }
            Self::ClaudeOpenAiIndexShiftedMessageId => "claude_openai_index_shifted_message_id",
            Self::ClaudeOpenAiForkChangesCacheKey => "claude_openai_fork_changes_cache_key",
            Self::ClaudeCompactionDropsEffortUpdates => "claude_compaction_drops_effort_updates",
            Self::ClaudeCompactionRewritesCachedMedia => "claude_compaction_rewrites_cached_media",
            Self::ClaudeToolSchemaKeysUncanonicalized => "claude_tool_schema_keys_uncanonicalized",
            Self::ClaudeBlobImageSizeUsesUrlLen => "claude_blob_image_size_uses_url_len",
            Self::ClaudeSubscriptionDropsDefaultOneHourCache => {
                "claude_subscription_drops_default_one_hour_cache"
            }
            Self::CodexPromptCacheRetentionDropped => "codex_prompt_cache_retention_dropped",
            Self::CodexPromptCacheTtlDropped => "codex_prompt_cache_ttl_dropped",
            Self::CodexUnsortedToolSchemaKeys => "codex_unsorted_tool_schema_keys",
            Self::CodexResumedDeltaCleared => "codex_resumed_delta_cleared",
            Self::CodexFactsSessionIdUnrestored => "codex_facts_session_id_unrestored",
            Self::CodexResumedContinuationPolicyUnseeded => {
                "codex_resumed_continuation_policy_unseeded"
            }
            Self::CodexContinuationRestoredAfterImageRewrite => {
                "codex_continuation_restored_after_image_rewrite"
            }
            Self::CodexTailSpliceDiscontinues => "codex_tail_splice_discontinues",
            Self::CodexLegacyRestoreSplicesLiveTools => "codex_legacy_restore_splices_live_tools",
            Self::CodexChatCompactionRewritesSystem => "codex_chat_compaction_rewrites_system",
            Self::CodexChatDropsPromptCacheKey => "codex_chat_drops_prompt_cache_key",
            Self::CodexAnthropicSingleMessageBreakpoint => {
                "codex_anthropic_single_message_breakpoint"
            }
            Self::CodexChildInheritsParentSessionCacheKey => {
                "codex_child_inherits_parent_session_cache_key"
            }
            Self::CodexStoredWsRenewalDropsContinuation => {
                "codex_stored_ws_renewal_drops_continuation"
            }
            Self::AgyResumeRebuildsPrefix => "agy_resume_rebuilds_prefix",
            Self::AgyForkPrefixDiverges => "agy_fork_prefix_diverges",
            Self::AgySubscriptionSessionConstant => "agy_subscription_session_constant",
            Self::AgyToolsOrderShuffled => "agy_tools_order_shuffled",
            Self::AgyClearingMediaEstimateDiverges => "agy_clearing_media_estimate_diverges",
            Self::AgyRawThoughtsEchoed => "agy_raw_thoughts_echoed",
            Self::AgyGeminiApiSessionIdOmitted => "agy_gemini_api_session_id_omitted",
            Self::AgyVertexConversationLabelOmitted => "agy_vertex_conversation_label_omitted",
            Self::AgyGatewayTrajectorySourceOmitted => "agy_gateway_trajectory_source_omitted",
            Self::PiResumeRebuildsPrefix => "pi_resume_rebuilds_prefix",
            Self::PiGoogleAliasStripsThoughtSignature => "pi_google_alias_strips_thought_signature",
            Self::PiResumeDropsOneHourCache => "pi_resume_drops_one_hour_cache",
            Self::PiSubagentPromotesOneHourCache => "pi_subagent_promotes_one_hour_cache",
            Self::PiOpenAiRetentionMissing => "pi_openai_retention_missing",
            Self::PiOpenAiAssistantIdShifts => "pi_openai_assistant_id_shifts",
            Self::PiToolOrderShuffled => "pi_tool_order_shuffled",
            Self::PiResumeDropsThinking => "pi_resume_drops_thinking",
            Self::PiResumeDropsDeveloperMessage => "pi_resume_drops_developer_message",
            Self::PiShortRetentionEmitsLongCache => "pi_short_retention_emits_long_cache",
            Self::PiSubscriptionUsesTopLevelInstructions => {
                "pi_subscription_uses_top_level_instructions"
            }
            Self::PiOpenAiFunctionCallOmitsStatus => "pi_openai_function_call_omits_status",
            Self::PiGoogleRawThoughtsEchoed => "pi_google_raw_thoughts_echoed",
            Self::PiGoogleSessionIdOmitted => "pi_google_session_id_omitted",
        }
    }

    pub fn activate(self) {
        Self::reset_all();
        match self {
            Self::None => {}
            Self::GatesCompactionContextNoticeDropped => {
                nanocode_gates::sim::mutate(
                    nanocode_gates::sim::Mutation::CompactionContextNoticeDropped,
                );
            }
            Self::GatelogReplyCancelLosesThinking => {
                nanocode_gatelog::sim::mutate(
                    nanocode_gatelog::sim::Mutation::ReplyCancelLosesThinking,
                );
            }
            Self::ToolHostNestedToolsUnsorted => {
                nanocode_tool_host::sim::mutate(
                    nanocode_tool_host::sim::Mutation::NestedToolsUnsorted,
                );
            }
            Self::ToolHostDirectToolsUnsorted => {
                nanocode_tool_host::sim::mutate(
                    nanocode_tool_host::sim::Mutation::DirectToolsUnsorted,
                );
            }
            Self::ToolHostCodeModePinsSkipped => {
                nanocode_tool_host::sim::mutate(
                    nanocode_tool_host::sim::Mutation::CodeModePinsSkipped,
                );
            }
            Self::CodeModeExecDescPlatformDrift => {
                nanocode_code_mode::sim::mutate(
                    nanocode_code_mode::sim::Mutation::ExecDescPlatformDrift,
                );
            }
            Self::CodeModeReplayWallTimeResets => {
                nanocode_code_mode::sim::mutate(
                    nanocode_code_mode::sim::Mutation::ReplayWallTimeResets,
                );
            }
            Self::SubagentsIdBeforePreamble => {
                nanocode_subagents::sim::mutate(
                    nanocode_subagents::sim::Mutation::SubagentIdBeforePreamble,
                );
            }
            Self::ClaudeFoldedCacheTtlDropped => {
                nanocode::claude::sim::mutate(
                    nanocode::claude::sim::Mutation::FoldedCacheTtlDropped,
                );
            }
            Self::ClaudeFoldedRequestedAtDropped => {
                nanocode::claude::sim::mutate(
                    nanocode::claude::sim::Mutation::FoldedRequestedAtDropped,
                );
            }
            Self::ClaudeFoldedPrefixDropped => {
                nanocode::claude::sim::mutate(nanocode::claude::sim::Mutation::FoldedPrefixDropped);
            }
            Self::ClaudeFoldedDateStrictTtlMatch => {
                nanocode::claude::sim::mutate(
                    nanocode::claude::sim::Mutation::FoldedDateStrictTtlMatch,
                );
            }
            Self::ClaudeBuildMismatchDropsPrefix => {
                nanocode::claude::sim::mutate(
                    nanocode::claude::sim::Mutation::BuildMismatchDropsPrefix,
                );
            }
            Self::ClaudeDynamicToolsMutateTemplate => {
                nanocode::claude::sim::mutate(
                    nanocode::claude::sim::Mutation::DynamicToolsMutateTemplate,
                );
            }
            Self::ClaudeCodeOnlyRebindMutatesTemplate => {
                nanocode::claude::sim::mutate(
                    nanocode::claude::sim::Mutation::CodeOnlyRebindMutatesTemplate,
                );
            }
            Self::ClaudeForkDropsOneHourCache => {
                nanocode::claude::sim::mutate(
                    nanocode::claude::sim::Mutation::ForkDropsOneHourCache,
                );
            }
            Self::ClaudeMessageThreadNotRestored => {
                nanocode::claude::sim::mutate(
                    nanocode::claude::sim::Mutation::MessageThreadNotRestored,
                );
            }
            Self::ClaudeTurnThinkingStrippedByMidTurnUser => {
                nanocode::claude::sim::mutate(
                    nanocode::claude::sim::Mutation::TurnThinkingStrippedByMidTurnUser,
                );
            }
            Self::ClaudeOpenAiIndexShiftedMessageId => {
                nanocode_backend_claude_client::sim::mutate(
                    nanocode_backend_claude_client::sim::Mutation::OpenAiIndexShiftedMessageId,
                );
            }
            Self::ClaudeOpenAiForkChangesCacheKey => {
                nanocode::claude::sim::mutate(
                    nanocode::claude::sim::Mutation::OpenAiForkChangesCacheKey,
                );
            }
            Self::ClaudeCompactionDropsEffortUpdates => {
                nanocode::claude::sim::mutate(
                    nanocode::claude::sim::Mutation::CompactionDropsEffortUpdates,
                );
            }
            Self::ClaudeCompactionRewritesCachedMedia => {
                nanocode::claude::sim::mutate(
                    nanocode::claude::sim::Mutation::CompactionRewritesCachedMedia,
                );
            }
            Self::ClaudeToolSchemaKeysUncanonicalized => {
                nanocode::claude::sim::mutate(
                    nanocode::claude::sim::Mutation::ToolSchemaKeysUncanonicalized,
                );
            }
            Self::ClaudeBlobImageSizeUsesUrlLen => {
                nanocode::claude::sim::mutate(
                    nanocode::claude::sim::Mutation::BlobImageSizeUsesUrlLen,
                );
            }
            Self::ClaudeSubscriptionDropsDefaultOneHourCache => {
                nanocode::claude::sim::mutate(
                    nanocode::claude::sim::Mutation::SubscriptionDropsDefaultOneHourCache,
                );
            }
            Self::CodexPromptCacheRetentionDropped => {
                nanocode_backend_codex::client::sim::mutate(
                    nanocode_backend_codex::client::sim::Mutation::PromptCacheRetentionDropped,
                );
            }
            Self::CodexPromptCacheTtlDropped => {
                nanocode_backend_codex::client::sim::mutate(
                    nanocode_backend_codex::client::sim::Mutation::PromptCacheTtlDropped,
                );
            }
            Self::CodexUnsortedToolSchemaKeys => {
                nanocode_backend_codex::client::sim::mutate(
                    nanocode_backend_codex::client::sim::Mutation::UnsortedToolSchemaKeys,
                );
            }
            Self::CodexResumedDeltaCleared => {
                nanocode_backend_codex::sim::mutate(
                    nanocode_backend_codex::sim::Mutation::ResumedDeltaCleared,
                );
            }
            Self::CodexFactsSessionIdUnrestored => {
                nanocode_backend_codex::sim::mutate(
                    nanocode_backend_codex::sim::Mutation::FactsSessionIdUnrestored,
                );
            }
            Self::CodexResumedContinuationPolicyUnseeded => {
                nanocode_backend_codex::sim::mutate(
                    nanocode_backend_codex::sim::Mutation::ResumedContinuationPolicyUnseeded,
                );
            }
            Self::CodexContinuationRestoredAfterImageRewrite => {
                nanocode_backend_codex::sim::mutate(
                    nanocode_backend_codex::sim::Mutation::ContinuationRestoredAfterImageRewrite,
                );
            }
            Self::CodexTailSpliceDiscontinues => {
                nanocode_backend_codex::sim::mutate(
                    nanocode_backend_codex::sim::Mutation::TailSpliceDiscontinues,
                );
            }
            Self::CodexLegacyRestoreSplicesLiveTools => {
                nanocode_backend_codex::sim::mutate(
                    nanocode_backend_codex::sim::Mutation::LegacyRestoreSplicesLiveTools,
                );
            }
            Self::CodexChatCompactionRewritesSystem => {
                nanocode_backend_codex::client::sim::mutate(
                    nanocode_backend_codex::client::sim::Mutation::ChatCompactionRewritesSystem,
                );
            }
            Self::CodexChatDropsPromptCacheKey => {
                nanocode_backend_codex::client::sim::mutate(
                    nanocode_backend_codex::client::sim::Mutation::ChatDropsPromptCacheKey,
                );
            }
            Self::CodexAnthropicSingleMessageBreakpoint => {
                nanocode_backend_codex::client::sim::mutate(
                    nanocode_backend_codex::client::sim::Mutation::AnthropicSingleMessageBreakpoint,
                );
            }
            Self::CodexChildInheritsParentSessionCacheKey => {
                nanocode_backend_codex::sim::mutate(
                    nanocode_backend_codex::sim::Mutation::ChildInheritsParentSessionCacheKey,
                );
            }
            Self::CodexStoredWsRenewalDropsContinuation => {
                nanocode_backend_codex::client::sim::mutate(
                    nanocode_backend_codex::client::sim::Mutation::StoredWsRenewalDropsContinuation,
                );
            }
            Self::AgyResumeRebuildsPrefix => {
                nanocode_backend_antigravity::sim::mutate(
                    nanocode_backend_antigravity::sim::Mutation::ResumeRebuildsPrefix,
                );
            }
            Self::AgyForkPrefixDiverges => {
                nanocode_backend_antigravity::sim::mutate(
                    nanocode_backend_antigravity::sim::Mutation::ForkPrefixDiverges,
                );
            }
            Self::AgySubscriptionSessionConstant => {
                nanocode_backend_antigravity_client::sim::mutate(
                    nanocode_backend_antigravity_client::sim::Mutation::SubscriptionSessionConstant,
                );
            }
            Self::AgyToolsOrderShuffled => {
                nanocode_backend_antigravity::sim::mutate(
                    nanocode_backend_antigravity::sim::Mutation::ToolsOrderShuffled,
                );
            }
            Self::AgyClearingMediaEstimateDiverges => {
                nanocode_backend_antigravity::sim::mutate(
                    nanocode_backend_antigravity::sim::Mutation::ClearingMediaEstimateDiverges,
                );
            }
            Self::AgyRawThoughtsEchoed => {
                nanocode_backend_antigravity::sim::mutate(
                    nanocode_backend_antigravity::sim::Mutation::RawThoughtsEchoed,
                );
            }
            Self::AgyGeminiApiSessionIdOmitted => {
                nanocode_backend_antigravity_client::sim::mutate(
                    nanocode_backend_antigravity_client::sim::Mutation::GeminiApiSessionIdOmitted,
                );
            }
            Self::AgyVertexConversationLabelOmitted => {
                nanocode_backend_antigravity::sim::mutate(
                    nanocode_backend_antigravity::sim::Mutation::VertexConversationLabelOmitted,
                );
            }
            Self::AgyGatewayTrajectorySourceOmitted => {
                nanocode_backend_antigravity::sim::mutate(
                    nanocode_backend_antigravity::sim::Mutation::GatewayTrajectorySourceOmitted,
                );
            }
            Self::PiResumeRebuildsPrefix => {
                nanocode_backend_pi::sim::mutate(
                    nanocode_backend_pi::sim::Mutation::ResumeRebuildsPrefix,
                );
            }
            Self::PiGoogleAliasStripsThoughtSignature => {
                nanocode_backend_pi::sim::mutate(
                    nanocode_backend_pi::sim::Mutation::GoogleAliasStripsThoughtSignature,
                );
            }
            Self::PiResumeDropsOneHourCache => {
                nanocode_backend_pi::sim::mutate(
                    nanocode_backend_pi::sim::Mutation::ResumeDropsOneHourCache,
                );
            }
            Self::PiSubagentPromotesOneHourCache => {
                nanocode_backend_pi::sim::mutate(
                    nanocode_backend_pi::sim::Mutation::SubagentPromotesOneHourCache,
                );
            }
            Self::PiOpenAiRetentionMissing => {
                nanocode_backend_pi::sim::mutate(
                    nanocode_backend_pi::sim::Mutation::OpenAiRetentionMissing,
                );
            }
            Self::PiOpenAiAssistantIdShifts => {
                nanocode_backend_pi::sim::mutate(
                    nanocode_backend_pi::sim::Mutation::OpenAiAssistantIdShifts,
                );
            }
            Self::PiToolOrderShuffled => {
                nanocode_backend_pi::sim::mutate(
                    nanocode_backend_pi::sim::Mutation::ToolOrderShuffled,
                );
            }
            Self::PiResumeDropsThinking => {
                nanocode_backend_pi::sim::mutate(
                    nanocode_backend_pi::sim::Mutation::ResumeDropsThinking,
                );
            }
            Self::PiResumeDropsDeveloperMessage => {
                nanocode_backend_pi::sim::mutate(
                    nanocode_backend_pi::sim::Mutation::ResumeDropsDeveloperMessage,
                );
            }
            Self::PiShortRetentionEmitsLongCache => {
                nanocode_backend_pi::sim::mutate(
                    nanocode_backend_pi::sim::Mutation::ShortRetentionEmitsLongCache,
                );
            }
            Self::PiSubscriptionUsesTopLevelInstructions => {
                nanocode_backend_pi::sim::mutate(
                    nanocode_backend_pi::sim::Mutation::SubscriptionUsesTopLevelInstructions,
                );
            }
            Self::PiOpenAiFunctionCallOmitsStatus => {
                nanocode_backend_pi::sim::mutate(
                    nanocode_backend_pi::sim::Mutation::OpenAiFunctionCallOmitsStatus,
                );
            }
            Self::PiGoogleRawThoughtsEchoed => {
                nanocode_backend_pi::sim::mutate(
                    nanocode_backend_pi::sim::Mutation::GoogleRawThoughtsEchoed,
                );
            }
            Self::PiGoogleSessionIdOmitted => {
                nanocode_backend_pi::sim::mutate(
                    nanocode_backend_pi::sim::Mutation::GoogleSessionIdOmitted,
                );
            }
        }
    }

    pub fn reset_all() {
        nanocode_gates::sim::mutate(nanocode_gates::sim::Mutation::None);
        nanocode_gatelog::sim::mutate(nanocode_gatelog::sim::Mutation::None);
        nanocode_tool_host::sim::mutate(nanocode_tool_host::sim::Mutation::None);
        nanocode_code_mode::sim::mutate(nanocode_code_mode::sim::Mutation::None);
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::None);
        nanocode::claude::sim::mutate(nanocode::claude::sim::Mutation::None);
        nanocode_backend_claude_client::sim::mutate(
            nanocode_backend_claude_client::sim::Mutation::None,
        );
        nanocode_backend_codex::sim::mutate(nanocode_backend_codex::sim::Mutation::None);
        nanocode_backend_codex::client::sim::mutate(
            nanocode_backend_codex::client::sim::Mutation::None,
        );
        nanocode_backend_antigravity::sim::mutate(
            nanocode_backend_antigravity::sim::Mutation::None,
        );
        nanocode_backend_antigravity_client::sim::mutate(
            nanocode_backend_antigravity_client::sim::Mutation::None,
        );
        nanocode_backend_pi::sim::mutate(nanocode_backend_pi::sim::Mutation::None);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptCacheStats {
    pub runtime_checks: u64,
    pub claude_checks: u64,
    pub codex_checks: u64,
    pub antigravity_checks: u64,
    pub pi_checks: u64,
    pub cache_hits: u64,
    pub cold_resumes: u64,
    pub midnight_rollovers: u64,
    pub compactions: u64,
}

impl PromptCacheStats {
    pub fn merge(&mut self, other: &Self) {
        self.runtime_checks += other.runtime_checks;
        self.claude_checks += other.claude_checks;
        self.codex_checks += other.codex_checks;
        self.antigravity_checks += other.antigravity_checks;
        self.pi_checks += other.pi_checks;
        self.cache_hits += other.cache_hits;
        self.cold_resumes += other.cold_resumes;
        self.midnight_rollovers += other.midnight_rollovers;
        self.compactions += other.compactions;
    }
}

pub fn run(seed: u64, mutation: PromptCacheMutation) -> (Result<u64, String>, PromptCacheStats) {
    let mut stats = PromptCacheStats::default();
    let mut digest = FNV_OFFSET ^ seed;
    mutation.activate();
    let result = (|| -> Result<u64, String> {
        runtime::run(seed, mutation, &mut stats, &mut digest)?;
        claude::run(seed, mutation, &mut stats, &mut digest)?;
        codex::run(seed, mutation, &mut stats, &mut digest)?;
        antigravity::run(seed, mutation, &mut stats, &mut digest)?;
        pi::run(seed, mutation, &mut stats, &mut digest)?;
        Ok(digest)
    })();
    PromptCacheMutation::reset_all();
    (result, stats)
}

pub fn replay(seed: u64, mutation: PromptCacheMutation) -> String {
    let mut command = format!("nanocode-sim --scenario prompt_cache --seed {seed}");
    if mutation != PromptCacheMutation::None {
        command.push_str(&format!(" --mutation {}", mutation.name()));
    }
    command
}

pub fn judge(
    seed: u64,
    mutation: PromptCacheMutation,
    twice: bool,
    verbose: bool,
    totals: &mut PromptCacheStats,
) -> Option<String> {
    let (result, stats) = run(seed, mutation);
    totals.merge(&stats);
    match result {
        Ok(digest) => {
            if verbose {
                println!("seed {seed} digest {digest:016x} prompt_cache stats={stats:?}");
            }
            if !twice {
                return None;
            }
            match run(seed, mutation) {
                (Ok(second_digest), _) if second_digest == digest => None,
                (Ok(second_digest), _) => Some(format!(
                    "prompt_cache :: nondeterminism: digest {digest:016x} then {second_digest:016x}"
                )),
                (Err(reason), _) => Some(format!("prompt_cache :: {reason}")),
            }
        }
        Err(reason) => Some(format!("prompt_cache :: {reason}")),
    }
}

pub fn report(
    seeds: &Range<u64>,
    passed: u64,
    failed: u64,
    twice: bool,
    mutation: PromptCacheMutation,
    totals: &PromptCacheStats,
) -> ExitCode {
    println!(
        "RESULT seeds={}..{} scenario=prompt_cache mutation={} passed={} failed={} twice={} stats={:?}",
        seeds.start,
        seeds.end,
        mutation.name(),
        passed,
        failed,
        twice,
        totals,
    );
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
