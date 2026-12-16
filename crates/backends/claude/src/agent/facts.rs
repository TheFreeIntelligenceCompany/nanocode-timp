use super::*;
use crate::MessageView;
use crate::durability::{ClaudeDecision, ClaudeFacts, ClaudeFold};
use crate::durability_rt::facts::{EffectResult, Fact, Intent, IntentTarget, ModelOut};

fn raw(value: &impl Serialize) -> Result<Box<serde_json::value::RawValue>> {
    serde_json::value::to_raw_value(value).map_err(provider_error)
}

fn tool_results(message: &Message) -> impl Iterator<Item = (&str, &ContentBlock)> {
    message.content.iter().filter_map(|block| match block {
        ContentBlock::ToolResult { tool_use_id, .. } => Some((tool_use_id.as_str(), block)),
        _ => None,
    })
}

pub(super) struct SyncedHead {
    generation: u64,
    template: MessagesRequest,
    tokens: u64,
    rendering: Option<crate::durability::Rendering>,
}

fn folded_template(template: &MessagesRequest) -> MessagesRequest {
    let mut template = template.clone();
    template.messages.clear();
    template.container = None;
    template.tool_choice = None;
    if template.diagnostics.is_some() {
        template.diagnostics = Some(Value::Object(serde_json::Map::new()));
    }
    template
}

fn owned(view: MessageView<'static>) -> Message {
    match view {
        MessageView::Borrowed(message) => message.clone(),
        MessageView::Shared(message) => Arc::unwrap_or_clone(message),
    }
}

struct Run {
    folded: std::ops::Range<usize>,
    live: std::ops::Range<usize>,
}

fn changed_runs(
    folded: &[Option<crate::durability_rt::facts::Digest>],
    live: &[crate::durability_rt::facts::Digest],
    prefix: usize,
    suffix: usize,
) -> Vec<Run> {
    let folded_end = folded.len() - suffix;
    let live_end = live.len() - suffix;
    if folded_end - prefix != live_end - prefix {
        return vec![Run {
            folded: prefix..folded_end,
            live: prefix..live_end,
        }];
    }
    let mut runs: Vec<Run> = Vec::new();
    for at in prefix..folded_end {
        if folded[at].as_ref() == Some(&live[at]) {
            continue;
        }
        match runs.last_mut() {
            Some(run) if run.folded.end == at => {
                run.folded.end = at + 1;
                run.live.end = at + 1;
            }
            _ => runs.push(Run {
                folded: at..at + 1,
                live: at..at + 1,
            }),
        }
    }
    assert!(
        runs.iter().all(|run| run.folded == run.live),
        "an aligned run replaces the same positions"
    );
    runs
}

fn admission(
    queued: Option<(usize, std::ops::Range<usize>)>,
    mut message: Message,
) -> Result<ClaudeDecision> {
    let Some((input, within)) = queued else {
        return Ok(ClaudeDecision::Message(message));
    };
    let input = u32::try_from(input).map_err(|_| provider_error("queued inputs outgrow u32"))?;
    let after = message.content.split_off(within.end);
    message.content.truncate(within.start);
    Ok(match (message.content.is_empty(), after.is_empty()) {
        (true, true) => ClaudeDecision::Admitted { input },
        _ => ClaudeDecision::Admit {
            input,
            before: message.content,
            after,
        },
    })
}

fn result_of(id: &str) -> impl FnOnce(&ClaudeFold) -> Option<ContentBlock> + Send + 'static {
    let id = id.to_owned();
    move |fold| fold.result(&id)
}

impl State {
    pub(super) fn facts(&self) -> Option<&ClaudeFacts> {
        self.policy.as_deref()?.facts()
    }

    pub(super) fn archives_compacted(&self) -> bool {
        self.facts().is_none_or(|facts| !facts.facts_only())
    }

    fn tool_result_tokens_bound(&self) -> u64 {
        self.tool_result_tokens
            .map_or(TOOL_RESULT_TOKEN_LIMIT, std::num::NonZeroU64::get)
    }

    #[inline(never)]
    pub(super) fn sync_facts<'a>(
        &'a self,
        turn: &'a str,
        template_profile: (&'a MessagesRequest, Option<&'a crate::FrozenWireProfile>),
        carried: (Option<&'a str>, Option<&'a str>),
        messages: &'a history::History,
        conversation: &'a Conversation,
    ) -> AgentFuture<'a, Result<()>> {
        Box::pin(self.sync_facts_inner(turn, template_profile, carried, messages, conversation))
    }

    async fn sync_facts_inner(
        &self,
        turn: &str,
        (template, wire_profile): (&MessagesRequest, Option<&crate::FrozenWireProfile>),
        carried: (Option<&str>, Option<&str>),
        messages: &history::History,
        conversation: &Conversation,
    ) -> Result<()> {
        let Some(facts) = self.facts() else {
            return Ok(());
        };
        let standing_input = if facts.facts_only() {
            #[cfg(not(nanocode_gates_only))]
            if conversation.code_call_pages.is_some() {
                return Err(provider_error(
                    "a facts-only Claude session keeps every code round in memory",
                ));
            }
            Some((self.course(conversation), self.standing_tasks()?))
        } else {
            None
        };
        let tokens = self.tool_result_tokens_bound();
        let policy = self.render_policy();
        let generation = facts.generation();
        let cached = self.facts_head.take();
        let head_matches = cached.as_ref().is_some_and(|head| {
            head.generation == generation
                && head.tokens == tokens
                && template.messages.is_empty()
                && template.container.is_none()
                && template.tool_choice.is_none()
                && template.diagnostics.is_none()
                && head.template == *template
                && match (&head.rendering, facts.facts_only()) {
                    (Some(kept), true) => {
                        kept.policy == policy && wire_profile == Some(&kept.wire_profile)
                    }
                    (None, false) => true,
                    _ => false,
                }
        });
        let (check_head, cached_keep) = if head_matches {
            (None, cached)
        } else {
            let folded = folded_template(template);
            let rendering = match facts.facts_only() {
                true => Some(crate::durability::Rendering {
                    policy,
                    wire_profile: wire_profile.cloned().ok_or_else(|| {
                        provider_error(
                            "a facts-only Claude session renders from a frozen wire profile",
                        )
                    })?,
                }),
                false => None,
            };
            (Some((folded, rendering)), None)
        };
        let (container, previous_message_id) = carried;
        let diagnosed = template.diagnostics.is_some();
        let carried = (
            container.map(str::to_owned),
            previous_message_id.map(str::to_owned),
        );
        let stamp = messages.wire_stamp();
        let ((stale, uncarried, checked_head, indexed, unrendered, at, standing_out), stamped) =
            facts
                .sync_probe(stamp, messages.len(), move |fold| {
                    let (container, previous_message_id) = carried;
                    let stale = match &check_head {
                        Some((template, rendering)) => {
                            fold.template() != Some((template, tokens))
                                || fold.rendering() != rendering.as_ref()
                        }
                        None => false,
                    };
                    let standing_out = standing_input.map(|(course, tasks)| {
                        let tasks = tasks.and_then(|(fresh, tasks)| {
                            let changed = fold.tasks().map_or(!fresh, |kept| *kept != tasks);
                            changed.then_some(tasks)
                        });
                        (
                            (*fold.course() != course).then_some(course),
                            tasks,
                            fold.code_rounds_total(),
                        )
                    });
                    (
                        stale,
                        fold.container() != container.as_deref()
                            || (diagnosed
                                && fold.previous_message_id() != previous_message_id.as_deref()),
                        check_head,
                        fold.indexed(),
                        fold.unrendered(),
                        fold.messages_len(),
                        standing_out,
                    )
                })
                .await?;
        let indexes = !facts.facts_only()
            && self.memory_budget.is_some()
            && crate::formats::writes(crate::formats::INDEXED_FOLD);
        let mut mutated = false;
        if indexes && !indexed {
            facts.decide(turn, ClaudeDecision::Indexed).await?;
            mutated = true;
        }
        if let Some((template, rendering)) = checked_head {
            let mut synced_head = Some(SyncedHead {
                generation: facts.generation(),
                template: template.clone(),
                tokens,
                rendering: rendering.clone(),
            });
            if stale {
                let decision = match rendering {
                    Some(rendering) => ClaudeDecision::Rendering {
                        request: template,
                        tool_result_tokens: tokens,
                        policy: rendering.policy,
                        wire_profile: rendering.wire_profile,
                    },
                    None => ClaudeDecision::Template {
                        request: template,
                        tool_result_tokens: tokens,
                    },
                };
                facts.decide(turn, decision).await?;
                if let Some(head) = synced_head.as_mut() {
                    head.generation = facts.generation();
                }
                mutated = true;
            }
            self.facts_head.put(synced_head.expect("present"));
        } else if let Some(head) = cached_keep {
            self.facts_head.put(head);
        }
        if uncarried {
            let decision = ClaudeDecision::Carried {
                container: container.map(str::to_owned),
                previous_message_id: previous_message_id.map(str::to_owned),
            };
            facts.decide(turn, decision).await?;
            mutated = true;
        }
        if let Some((course, tasks, written)) = standing_out {
            if let Some(course) = course {
                facts.decide(turn, ClaudeDecision::Course(course)).await?;
                mutated = true;
            }
            if let Some(tasks) = tasks {
                facts.decide(turn, ClaudeDecision::Tasks(tasks)).await?;
                mutated = true;
            }
            let held = conversation.code_calls.len();
            let omitted = conversation.code_calls_omitted_rounds;
            let total = omitted + held as u64;
            if total != written {
                let added = total
                    .checked_sub(written)
                    .ok_or_else(|| provider_error("Claude code rounds count backwards"))?;
                let carried = usize::try_from(added).map_or(held, |added| added.min(held));
                let rounds = conversation.code_calls[held - carried..]
                    .iter()
                    .map(serde_json::to_value)
                    .collect::<serde_json::Result<Vec<_>>>()
                    .map_err(provider_error)?;
                facts
                    .decide(
                        turn,
                        ClaudeDecision::CodeCalls {
                            total,
                            omitted,
                            rounds,
                        },
                    )
                    .await?;
                mutated = true;
            }
        }
        if mutated {
            self.render_facts(turn, facts, messages).await?;
        } else if !unrendered.is_empty()
            && let Some(message) = messages.get(at)
        {
            let loaded = match message.is_unloaded() {
                true => self.load_stored(std::slice::from_ref(message)).await?,
                false => Vec::new(),
            };
            let results = message.view();
            Self::unload_stored(loaded);
            for id in unrendered {
                if let Some((_, block)) = tool_results(&results).find(|(result, _)| *result == id) {
                    facts
                        .decide(turn, ClaudeDecision::Rendered(block.clone()))
                        .await?;
                }
            }
        }
        let stamped = if mutated {
            facts.synced_known(stamp, messages.len()).await?
        } else {
            stamped
        };
        let (known, wires) = match stamped {
            Some(known) => (known, None),
            None => {
                let wires = messages
                    .iter()
                    .map(HistoryMessage::wire)
                    .collect::<Vec<_>>();
                let synced = facts.take_synced().await?;
                let known = synced
                    .iter()
                    .zip(&wires)
                    .take_while(|(synced, wire)| synced == wire)
                    .count();
                (known, Some(wires))
            }
        };
        if indexes || indexed {
            self.splice_indexed(turn, facts, known, &messages[known..])
                .await?;
            return match wires {
                Some(wires) => facts.put_synced(Some(stamp), wires).await,
                None => {
                    let added = messages[known..].iter().map(HistoryMessage::wire).collect();
                    facts.extend_synced(stamp, added).await
                }
            };
        }
        let loaded = match messages[known..].iter().any(HistoryMessage::is_unloaded) {
            true => self.load_stored(&messages[known..]).await?,
            false => Vec::new(),
        };
        let live = messages[known..]
            .iter()
            .map(HistoryMessage::view)
            .collect::<Vec<_>>();
        Self::unload_stored(loaded);
        self.splice_facts(turn, facts, known, live).await?;
        match wires {
            Some(wires) => facts.put_synced(Some(stamp), wires).await?,
            None => {
                let added = messages[known..].iter().map(HistoryMessage::wire).collect();
                facts.extend_synced(stamp, added).await?;
            }
        }
        if facts.facts_only() && self.memory_budget.is_some() {
            let start = known.min(self.facts_held.load(Ordering::Acquire));
            let held = messages[start..]
                .iter()
                .enumerate()
                .fold(None, |unsettled, (at, message)| {
                    let held = message.hold_indexed();
                    unsettled.or((!held).then_some(start + at))
                })
                .unwrap_or(messages.len());
            assert!(
                held >= start,
                "settled holds only grow past the synced prefix"
            );
            assert!(
                held <= messages.len(),
                "settled holds lie within the history"
            );
            self.facts_held.store(held, Ordering::Release);
        }
        Ok(())
    }

    pub(super) async fn pin_facts(&self) -> Result<()> {
        let Some(facts) = self.facts().filter(|facts| facts.facts_only()) else {
            return Ok(());
        };
        facts.pin().await
    }

    pub(super) async fn render_round(&self, turn: &str, messages: &[HistoryMessage]) -> Result<()> {
        let Some(facts) = self.facts() else {
            return Ok(());
        };
        self.render_facts(turn, facts, messages).await
    }

    async fn render_facts(
        &self,
        turn: &str,
        facts: &ClaudeFacts,
        messages: &[HistoryMessage],
    ) -> Result<()> {
        let (unrendered, at) = facts
            .read(|fold| (fold.unrendered(), fold.messages_len()))
            .await?;
        let Some(message) = messages.get(at) else {
            return Ok(());
        };
        let loaded = match message.is_unloaded() {
            true => self.load_stored(std::slice::from_ref(message)).await?,
            false => Vec::new(),
        };
        let results = message.view();
        Self::unload_stored(loaded);
        for id in unrendered {
            if let Some((_, block)) = tool_results(&results).find(|(result, _)| *result == id) {
                facts
                    .decide(turn, ClaudeDecision::Rendered(block.clone()))
                    .await?;
            }
        }
        Ok(())
    }

    async fn splice_facts(
        &self,
        turn: &str,
        facts: &ClaudeFacts,
        known: usize,
        live: Vec<MessageView<'static>>,
    ) -> Result<()> {
        let (prefix, suffix, folded, open, mut live) = facts
            .read(move |fold| {
                let (prefix, suffix, folded) = {
                    let views = live.iter().map(|view| &**view).collect::<Vec<&Message>>();
                    fold.shared_ends(known, &views)
                };
                let open = !fold.unrendered().is_empty();
                (prefix, suffix, folded, open, live)
            })
            .await?;
        if prefix == folded && !open {
            let admits = facts.facts_only();
            for message in live.into_iter().skip(prefix) {
                if admits && !crate::sim::mutated(crate::sim::Mutation::FactsAdmittedStale) {
                    let message = owned(message);
                    facts
                        .decide_with(turn, move |fold| {
                            admission(fold.admits(&message), message).map(Some)
                        })
                        .await?;
                    continue;
                }
                let (queued, message) = facts
                    .read(move |fold| {
                        let queued = match admits {
                            true => fold.admits(&message),
                            false => fold
                                .queued()
                                .position(|queued| *queued == *message)
                                .map(|input| (input, 0..message.content.len())),
                        };
                        (queued, message)
                    })
                    .await?;
                facts
                    .decide(turn, admission(queued, owned(message))?)
                    .await?;
            }
            return Ok(());
        }
        let index = |offset: usize| {
            u32::try_from(known + offset).map_err(|_| provider_error("a conversation outgrows u32"))
        };
        let decision = ClaudeDecision::Splice {
            from: index(prefix)?,
            to: index(folded - suffix)?,
            messages: {
                live.truncate(live.len() - suffix);
                live.split_off(prefix).into_iter().map(owned).collect()
            },
        };
        facts.decide(turn, decision).await.map(drop)
    }

    async fn typed_messages(&self, messages: &[HistoryMessage]) -> Result<Vec<Message>> {
        let loaded = match messages.iter().any(HistoryMessage::is_unloaded) {
            true => self.load_stored(messages).await?,
            false => Vec::new(),
        };
        let typed = messages
            .iter()
            .map(|message| message.clone().into_message())
            .collect::<Vec<_>>();
        Self::unload_stored(loaded);
        assert_eq!(
            typed.len(),
            messages.len(),
            "every message has its typed form"
        );
        Ok(typed)
    }

    async fn sent_digests(
        &self,
        messages: &[HistoryMessage],
    ) -> Result<Vec<crate::durability_rt::facts::Digest>> {
        let encode = |message: &Message| serde_json::to_string(message).map_err(ClaudeError::from);
        let mut live = Vec::with_capacity(messages.len());
        for message in messages {
            let digests = match message.reaches_wire_uncleared() {
                true => self.original_digests(message).await?,
                false => crate::WireMessage::digests(message, &encode).map_err(provider_error)?,
            };
            live.push(crate::durability_rt::facts::Digest::from_bytes(
                *digests.sent().as_bytes(),
            ));
        }
        assert_eq!(
            live.len(),
            messages.len(),
            "every live message has its sent digest"
        );
        Ok(live)
    }

    async fn original_digests(&self, message: &HistoryMessage) -> Result<crate::MessageDigests> {
        let policy = self.policy.as_deref().ok_or_else(|| {
            NanocodeError::InvalidRequest(
                "a paged message needs its session's execution policy".into(),
            )
        })?;
        let original = message
            .paged_original()
            .expect("a message that reaches the wire uncleared is paged");
        let loaded = match policy
            .load_records(vec![crate::durability_rt::EncodedPayload::from_key(
                &original,
            )])
            .await
        {
            Ok(loaded) => loaded,
            Err(error) if missing_record(&error) => {
                let (_, cleared) = message
                    .paged_parts()
                    .expect("a paged message holds its cleared form");
                return Ok(crate::MessageDigests::of(&cleared));
            }
            Err(error) => return Err(error.into()),
        };
        let [record] =
            <[crate::durability_rt::EncodedPayload; 1]>::try_from(loaded).map_err(|loaded| {
                durable::recovery_error(format!(
                    "loading a paged message returned {}",
                    loaded.len()
                ))
            })?;
        let json = record.json().map_err(provider_error)?;
        Ok(crate::MessageDigests::of(json))
    }

    async fn splice_indexed(
        &self,
        turn: &str,
        facts: &ClaudeFacts,
        known: usize,
        messages: &[HistoryMessage],
    ) -> Result<()> {
        let live = self.sent_digests(messages).await?;
        let (folded, open) = facts
            .read(move |fold| (fold.digests_from(known), !fold.unrendered().is_empty()))
            .await?;
        let same = |folded: &Option<crate::durability_rt::facts::Digest>, live| {
            folded.as_ref() == Some(live)
        };
        let prefix = folded
            .iter()
            .zip(&live)
            .take_while(|(folded, live)| same(folded, live))
            .count();
        let suffix = folded[prefix..]
            .iter()
            .rev()
            .zip(live[prefix..].iter().rev())
            .take_while(|(folded, live)| same(folded, live))
            .count();
        if prefix == folded.len() && !open {
            let admits = facts.facts_only();
            for message in self.typed_messages(&messages[prefix..]).await? {
                if admits && !crate::sim::mutated(crate::sim::Mutation::FactsAdmittedStale) {
                    facts
                        .decide_with(turn, move |fold| {
                            admission(fold.admits(&message), message).map(Some)
                        })
                        .await?;
                    continue;
                }
                let (queued, message) = facts
                    .read(move |fold| {
                        let queued = fold.queued().position(|queued| *queued == message);
                        (queued, message)
                    })
                    .await?;
                let decision = match queued.map(u32::try_from).transpose() {
                    Ok(Some(input)) => ClaudeDecision::Admitted { input },
                    Ok(None) => ClaudeDecision::Message(message),
                    Err(_) => return Err(provider_error("queued inputs outgrow u32")),
                };
                facts.decide(turn, decision).await?;
            }
            return Ok(());
        }
        let runs = changed_runs(&folded, &live, prefix, suffix);
        assert!(
            !runs.is_empty(),
            "a changed conversation splices at least once"
        );
        let index = |offset: usize| {
            u32::try_from(known + offset).map_err(|_| provider_error("a conversation outgrows u32"))
        };
        for run in runs {
            let decision = ClaudeDecision::Splice {
                from: index(run.folded.start)?,
                to: index(run.folded.end)?,
                messages: self.typed_messages(&messages[run.live]).await?,
            };
            facts.decide(turn, decision).await?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    pub(super) fn fact_model<'a>(
        &'a self,
        turn: &'a str,
        response: &'a crate::MessageResponse,
        record: Option<&'a nanocode_durability_core::EncodedPayload>,
        replayed: bool,
        duration_ns: Option<u64>,
        attempt: Option<u32>,
        time_to_first_event_ns: Option<u64>,
        time_to_first_output_ns: Option<u64>,
    ) -> AgentFuture<'a, Result<()>> {
        Box::pin(self.fact_model_inner(
            turn,
            response,
            record,
            replayed,
            duration_ns,
            attempt,
            time_to_first_event_ns,
            time_to_first_output_ns,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn fact_model_inner(
        &self,
        turn: &str,
        response: &crate::MessageResponse,
        record: Option<&crate::durability_rt::EncodedPayload>,
        replayed: bool,
        duration_ns: Option<u64>,
        attempt: Option<u32>,
        time_to_first_event_ns: Option<u64>,
        time_to_first_output_ns: Option<u64>,
    ) -> Result<()> {
        let Some(facts) = self.facts() else {
            return Ok(());
        };
        if replayed
            && facts
                .read({
                    let id = response.id.clone();
                    move |fold| fold.previous_message_id() == Some(id.as_str())
                })
                .await?
        {
            return Ok(());
        }
        let referred = match record {
            Some(record) if facts.refers().await? => {
                Some(crate::durability::content_ref(record).map_err(provider_error)?)
            }
            _ => None,
        };
        let fact = match referred {
            Some(content) => Fact::ModelOut(ModelOut {
                turn: turn.to_owned(),
                response: raw(&crate::durability::Referenced::of(response))?,
                content: Some(content),
                duration_ns,
                attempt: attempt.map(|a| format!("{a}")),
                time_to_first_event_ns,
                time_to_first_output_ns,
                replayed,
            }),
            None => Fact::ModelOut(ModelOut {
                turn: turn.to_owned(),
                response: raw(response)?,
                content: None,
                duration_ns,
                attempt: attempt.map(|a| format!("{a}")),
                time_to_first_event_ns,
                time_to_first_output_ns,
                replayed,
            }),
        };
        facts.commit(fact).await?;
        if !replayed {
            let time = Fact::Decision(crate::durability_rt::facts::Decision::Time {
                unix_millis: nanocode_platform::unix_millis(),
            });
            facts.commit(time).await?;
        }
        Ok(())
    }

    pub(super) async fn fact_route(&self, model: &str) -> Result<()> {
        let Some(facts) = self.facts().filter(|facts| facts.facts_only()) else {
            return Ok(());
        };
        let fact = Fact::Decision(crate::durability_rt::facts::Decision::Route {
            model: model.to_owned(),
        });
        facts.commit(fact).await.map(drop)
    }

    pub(super) async fn fact_compaction(
        &self,
        turn: &str,
        retained: usize,
        response: &crate::MessageResponse,
    ) -> Result<()> {
        let Some(facts) = self.facts().filter(|facts| !facts.facts_only()) else {
            return Ok(());
        };
        let retained =
            u32::try_from(retained).map_err(|_| provider_error("a compaction outgrows u32"))?;
        facts
            .decide(turn, ClaudeDecision::Compacting { retained })
            .await?;
        let fact = Fact::ModelOut(ModelOut {
            turn: turn.to_owned(),
            response: raw(response)?,
            content: None,
            duration_ns: None,
            attempt: None,
            time_to_first_event_ns: None,
            time_to_first_output_ns: None,
            replayed: false,
        });
        facts.commit(fact).await.map(drop)
    }

    pub(super) async fn fact_compacted(
        &self,
        turn: &str,
        response: &crate::MessageResponse,
        replacement: &[HistoryMessage],
        (container, rapid, course): (Option<&str>, u8, crate::durability::ClaudeCourse),
    ) -> Result<()> {
        let Some(facts) = self.facts().filter(|facts| facts.facts_only()) else {
            return Ok(());
        };
        let tasks = self.standing_tasks()?;
        let mut lasting = facts
            .read(move |fold| fold.lasting(rapid, course, tasks))
            .await?;
        lasting.turn = (!turn.is_empty()).then(|| turn.to_owned());
        let decision = ClaudeDecision::Compacted {
            messages: self.typed_messages(replacement).await?,
            container: container.map(str::to_owned),
            lasting: Box::new(lasting),
        };
        facts.decide(turn, decision).await?;
        let fact = Fact::ModelOut(ModelOut {
            turn: turn.to_owned(),
            response: raw(response)?,
            content: None,
            duration_ns: None,
            attempt: None,
            time_to_first_event_ns: None,
            time_to_first_output_ns: None,
            replayed: false,
        });
        facts.commit(fact).await?;
        facts
            .put_synced(None, replacement.iter().map(HistoryMessage::wire).collect())
            .await
    }

    pub(super) async fn abandoned(&self, id: &str) -> Result<Option<ContentBlock>> {
        let Some(facts) = self.facts() else {
            return Ok(None);
        };
        let open = facts
            .read({
                let id = id.to_owned();
                move |fold| {
                    fold.open_call(&id)
                        .is_some_and(|call| call.intended && !call.output)
                }
            })
            .await?;
        if !open {
            return facts.read(result_of(id)).await;
        }
        let settled = match &self.abandon {
            Some(abandon) => abandon(id.to_owned())
                .await
                .map_err(durable::recovery_error)?
                .is_some(),
            None => false,
        };
        facts.refresh().await?;
        let result = facts.read(result_of(id)).await?;
        if settled && result.is_none() {
            return Err(durable::recovery_error(
                "a Claude call the runtime abandoned has no result in its fact log",
            ));
        }
        Ok(result)
    }

    pub(super) async fn unanswered_intent(&self, id: &str, tool: &str) -> Result<bool> {
        let Some(facts) = self.facts().filter(|facts| {
            facts.facts_only()
                && (!facts.reconciles()
                    || nanocode_gates::cells::replayed(tool)
                    || crate::sim::mutated(crate::sim::Mutation::FactsReconcileIgnored))
        }) else {
            return Ok(false);
        };
        if crate::sim::mutated(crate::sim::Mutation::FactsRedispatches) {
            return Ok(false);
        }
        let id = id.to_owned();
        facts
            .read(move |fold| {
                fold.open_call(&id)
                    .is_some_and(|call| call.intended && !call.output)
            })
            .await
    }

    pub(super) async fn settled_fact(&self, id: &str) -> Result<Option<ContentBlock>> {
        let Some(facts) = self.facts() else {
            return Ok(None);
        };
        facts.read(result_of(id)).await
    }

    pub(super) async fn fact_intent(&self, turn: Option<&str>, id: &str, cell: bool) -> Result<()> {
        let Some(facts) = self.facts() else {
            return Ok(());
        };
        let open = facts
            .read({
                let id = id.to_owned();
                move |fold| {
                    fold.open_call(&id)
                        .map(|call| (call.block, call.name.to_owned(), call.intended, call.output))
                }
            })
            .await?;
        let open = match open {
            Some((_, _, true, false)) if facts.facts_only() => return Ok(()),
            Some((block, tool, false, _)) => Some((block, tool)),
            Some(_) | None => None,
        };
        let Some((block, tool)) = open else {
            return Err(durable::recovery_error(
                "the Claude fact log holds no open call for a tool about to run",
            ));
        };
        let fact = Fact::Intent(Intent {
            turn: turn.map(str::to_owned),
            call_id: id.to_owned(),
            tool,
            target: IntentTarget::ToolUse(block),
            cell,
        });
        facts.commit(fact).await.map(drop)
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    pub(super) fn fact_result<'a>(
        &'a self,
        id: &'a str,
        content: &'a ToolResultContent,
        is_error: bool,
        metadata: Option<&'a Value>,
        tool_name: Option<&'a str>,
        tool_duration_ns: Option<u64>,
        tool_structured_result: Option<&'a Value>,
    ) -> AgentFuture<'a, Result<()>> {
        Box::pin(self.fact_result_inner(
            id,
            content,
            is_error,
            metadata,
            tool_name,
            tool_duration_ns,
            tool_structured_result,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn fact_result_inner(
        &self,
        id: &str,
        content: &ToolResultContent,
        is_error: bool,
        metadata: Option<&Value>,
        tool_name: Option<&str>,
        tool_duration_ns: Option<u64>,
        tool_structured_result: Option<&Value>,
    ) -> Result<()> {
        let Some(facts) = self.facts() else {
            return Ok(());
        };
        let open = facts
            .read({
                let id = id.to_owned();
                move |fold| {
                    fold.open_call(&id)
                        .is_some_and(|call| call.intended && !call.output)
                }
            })
            .await?;
        if !open {
            return Ok(());
        }
        let output = crate::durability::tool_output_raw(content, is_error, metadata)
            .map_err(provider_error)?;
        let status_str = if is_error { "failed" } else { "completed" };
        let structured_raw = tool_structured_result
            .map(|v| raw(v).map(std::sync::Arc::from))
            .transpose()?;
        let fact = Fact::EffectResult(EffectResult {
            call_id: id.to_owned(),
            output,
            duration_ns: tool_duration_ns,
            status: Some(status_str.to_owned()),
            tool: tool_name.map(str::to_owned),
            structured_result: structured_raw,
        });
        facts.commit(fact).await.map(drop)
    }
}

pub(super) fn missing_record(error: &NanocodeError) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(error) = source {
        if matches!(
            error.downcast_ref::<nanocode_durability_core::Error>(),
            Some(nanocode_durability_core::Error::MissingPayload {
                part: nanocode_durability_core::PayloadPart::Record,
                ..
            })
        ) {
            return true;
        }
        source = error.source();
    }
    false
}
