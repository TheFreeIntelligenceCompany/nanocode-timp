use crate::driver::{Inner, Progress, State, Turn};
use crate::fold::{AntigravityFold, Resumed};
use nanocode_agent_core::{Result, input::Prompt};
use nanocode_backend_antigravity_client::{Content, Part};
use std::sync::Arc;

const SETTINGS_CHANGE: &str = "<USER_SETTINGS_CHANGE>";

fn message(contents: &[Content]) -> String {
    contents
        .iter()
        .rev()
        .take_while(|content| {
            content.role == "model"
                || !content.parts.iter().any(|part| {
                    part.text
                        .as_deref()
                        .and_then(crate::durability::requested_text)
                        .is_some()
                })
        })
        .filter(|content| content.role == "model")
        .map(|content| crate::turn::visible(&content.parts))
        .find(|text| !text.is_empty())
        .unwrap_or_default()
}

fn sent(contents: &[Content]) -> bool {
    contents
        .iter()
        .flat_map(|content| content.parts.iter())
        .filter_map(|part| part.text.as_deref())
        .any(|text| text.contains(SETTINGS_CHANGE))
}

impl Inner {
    fn reformatted(&self, part: Part) -> Part {
        let (Some(response), Some((key, body))) = (
            part.function_response.as_ref(),
            crate::record::answer(&part),
        ) else {
            return part;
        };
        let (key, body, _) = self.formatted(&response.name, key, body);
        let mut formatted =
            Part::response_with_parts(response.name.clone(), key, body, response.parts.clone());
        if let Some(held) = formatted.function_response.as_mut() {
            held.id.clone_from(&response.id);
        }
        formatted
    }

    pub(crate) fn folded(&self, resumed: Resumed, turn: Option<&Turn>) -> State {
        let unseeded = crate::sim::mutated(crate::sim::Mutation::FactsTurnUnseeded);
        let counters = resumed.counters.filter(|_| !unseeded).unwrap_or_default();
        let settings_sent = counters.settings_sent || sent(&resumed.contents);
        let mut state = State {
            transcript: self.config.logs.is_some().then(|| resumed.contents.clone()),
            contents: Arc::new(resumed.contents),
            step: counters.step,
            calls: counters.calls,
            streak: counters.streak,
            requests: resumed.requests,
            settings_sent,
            prompt_tokens: counters.prompt_tokens,
            last_execution: (counters.executions > 0).then(|| {
                crate::harness::new_id(&format!(
                    "{}-execution-{}-folded",
                    self.config.session, counters.executions
                ))
            }),
            executions: counters.executions,
            operation: None,
            progress: Progress::default(),
        };
        let round = resumed.round.map(|round| {
            round
                .into_iter()
                .map(|(part, recovered)| match recovered {
                    true => self.reformatted(part),
                    false => part,
                })
                .collect::<Vec<_>>()
        });
        if let Some(round) = &round {
            state.step += u64::try_from(round.len()).unwrap_or(u64::MAX);
        }
        let unreplayed = crate::sim::mutated(crate::sim::Mutation::FactsRoundUnreplayed);
        let Some(turn) = turn else {
            if let Some(round) = round {
                state.progress.responses = round;
                state.close_calls(crate::turn::INTERRUPTED);
            }
            state.settle();
            return state;
        };
        let round = match round {
            Some(round) if unreplayed => {
                state.progress.responses = round;
                state.close_calls(crate::turn::INTERRUPTED);
                None
            }
            round => round,
        };
        let answered = resumed
            .answered
            .filter(|(answered, _)| *answered == turn.id)
            .map(|(_, call)| call);
        state.operation = Some(turn.id.clone());
        state.progress = Progress {
            calls: answered.unwrap_or(0),
            usage: answered.map(|_| counters.usage).unwrap_or_default(),
            responses: round.unwrap_or_default(),
            message: message(&state.contents),
            ..Progress::default()
        };
        state
    }

    pub(crate) async fn resumes(&self, id: &str) -> Result<bool> {
        let Some(facts) = self
            .config
            .facts
            .as_ref()
            .filter(|facts| facts.keeps_only_facts())
        else {
            return Ok(false);
        };
        if crate::sim::mutated(crate::sim::Mutation::FactsResumeExecutes) {
            return Ok(false);
        }
        let id = id.to_owned();
        facts
            .read(move |fold| fold.open_turn() == Some(id.as_str()))
            .await
    }

    pub(crate) async fn facts_resumed(&self, turn: &Turn, prompt: &Prompt) -> Result<State> {
        let Some(facts) = &self.config.facts else {
            return Ok(self.settled_state());
        };
        let id = turn.id.clone();
        let resumed = facts
            .read(move |fold| {
                (fold.open_turn() == Some(id.as_str())).then(|| AntigravityFold::resumed(fold))
            })
            .await?;
        let Some(resumed) = resumed else {
            return Ok(self.settled_state());
        };
        let instruction_revision = resumed
            .instruction_revision
            .or_else(|| prompt.instruction_revision());
        let mut state = self.folded(resumed, Some(turn));
        state.progress.instruction_revision = instruction_revision;
        Ok(state)
    }

    pub(crate) async fn fact_compacted(
        &self,
        turn: &str,
        state: &State,
        within: bool,
    ) -> Result<()> {
        if !self.facts_only() {
            return Ok(());
        }
        let keep = self.profile.get().max_user_requests;
        let kept = &state.requests[state.requests.len().saturating_sub(keep)..];
        let summary = match state.contents.as_slice() {
            [content] if !crate::sim::mutated(crate::sim::Mutation::FactsCompactionSpliced) => {
                match content.parts.as_slice() {
                    [part] if *part == Part::text(part.text.clone().unwrap_or_default()) => {
                        part.text.clone()
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        let Some(summary) = summary else {
            self.fact_requests(turn, kept).await?;
            return self.sync_facts(turn, &state.contents).await;
        };
        let counters = crate::fold::Counters {
            step: state.step,
            calls: state.calls,
            executions: state.executions,
            streak: state.streak,
            prompt_tokens: state.prompt_tokens,
            settings_sent: state.settings_sent,
            usage: state.progress.usage,
            instruction_revision: state.progress.instruction_revision,
        };
        self.fact_summary(turn, (summary, counters), kept.to_vec(), within)
            .await
    }

    pub(crate) async fn close_folded_round(&self) -> Result<()> {
        let Some(facts) = self
            .config
            .facts
            .as_ref()
            .filter(|facts| facts.keeps_only_facts())
        else {
            return Ok(());
        };
        let ids = facts.read(AntigravityFold::unanswered).await?;
        self.abandon_calls(&ids, crate::turn::INTERRUPTED).await
    }
}
