use super::*;
use crate::format::FormatFuture;

pub(super) async fn facts_answers_after(
    this: &SessionStore,
    id: &str,
    request_id: &str,
) -> Result<Option<Vec<(String, String)>>> {
    if !this.store.facts_only() {
        return Ok(None);
    }
    let Some(facts) = this.store.facts() else {
        return Ok(None);
    };
    Ok(facts
        .answers_after(id.to_owned(), request_id.to_owned())
        .await?)
}

async fn facts_history(
    this: &SessionStore,
    id: &str,
) -> Result<Option<(Vec<TranscriptItem>, Vec<StoredTurn>)>> {
    if !this.store.facts_only() {
        return Ok(None);
    }
    let Some(facts) = this.store.facts() else {
        return Ok(None);
    };
    if let Some(history) = facts.typed_history(id.to_owned()).await? {
        let items = history
            .transcript
            .into_iter()
            .map(|item| match item {
                nanocode_durability_core::FactTranscriptItem::User(text) => {
                    TranscriptItem::User(text)
                }
                nanocode_durability_core::FactTranscriptItem::Reasoning(text) => {
                    TranscriptItem::Reasoning(text)
                }
                nanocode_durability_core::FactTranscriptItem::Assistant(text) => {
                    TranscriptItem::Assistant(text)
                }
                nanocode_durability_core::FactTranscriptItem::Tool {
                    call_id,
                    name,
                    arguments,
                    parent_call_id,
                } => TranscriptItem::Tool {
                    call_id,
                    name,
                    arguments,
                    parent_call_id,
                },
                nanocode_durability_core::FactTranscriptItem::ToolResult {
                    call_id,
                    output,
                    outcome,
                } => TranscriptItem::ToolResult {
                    call_id,
                    output,
                    outcome: match outcome {
                        nanocode_durability_core::FactToolOutcome::Completed => {
                            nanocode_agent_core::session::ToolOutcome::Completed
                        }
                        nanocode_durability_core::FactToolOutcome::Failed => {
                            nanocode_agent_core::session::ToolOutcome::Failed
                        }
                        nanocode_durability_core::FactToolOutcome::Unknown => {
                            nanocode_agent_core::session::ToolOutcome::Unknown
                        }
                    },
                },
            })
            .collect();
        let turns = history
            .turns
            .into_iter()
            .map(|turn| StoredTurn {
                id: turn.id,
                preview: turn.preview,
                status: match turn.status {
                    nanocode_durability_core::FactTurnStatus::Completed => TurnStatus::Completed,
                    nanocode_durability_core::FactTurnStatus::Failed => TurnStatus::Failed,
                    nanocode_durability_core::FactTurnStatus::Cancelled => TurnStatus::Cancelled,
                    nanocode_durability_core::FactTurnStatus::Pending => TurnStatus::Pending,
                },
                input: turn.input,
            })
            .collect();
        return Ok(Some((items, turns)));
    }
    let Some(mut history) = facts.history(id.to_owned()).await? else {
        return Ok(None);
    };
    let items: Vec<TranscriptItem> = serde_json::from_value(history["transcript"].take())?;
    let Value::Array(listed) = history["turns"].take() else {
        return Err(Error::InvalidState(
            "a gate log history carries no turns".to_owned(),
        ));
    };
    let turns = listed
        .into_iter()
        .map(|mut turn| {
            let status = match turn["status"].as_str() {
                Some("completed") => TurnStatus::Completed,
                Some("failed") => TurnStatus::Failed,
                Some("cancelled") => TurnStatus::Cancelled,
                Some("pending") => TurnStatus::Pending,
                other => {
                    return Err(Error::InvalidState(format!(
                        "a gate log turn has status {other:?}"
                    )));
                }
            };
            let id = turn["id"]
                .as_str()
                .ok_or_else(|| Error::InvalidState("a gate log turn has no id".to_owned()))?
                .to_owned();
            Ok(StoredTurn {
                id,
                preview: turn["preview"].as_str().map(str::to_owned),
                status,
                input: turn["input"].take(),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Some((items, turns)))
}

#[inline(never)]
pub(super) fn load<'a>(
    this: &'a SessionStore,
    id: &'a str,
) -> FormatFuture<'a, Result<StoredSession>> {
    Box::pin(async move {
        let state = this.require(id).await?;
        let (checkpoint, checkpoint_payload, hydrated) =
            match this.loaded_checkpoint(id, &state, false).await? {
                Some((checkpoint, payload, records, hydrated)) => (
                    Some(checkpoint),
                    Some((payload, Arc::new(records))),
                    hydrated,
                ),
                None => (None, None, None),
            };
        let record = match (state.session(), &checkpoint) {
            (Some(record), _) => record.clone(),
            (None, Some(checkpoint)) => this.infer_record(id, checkpoint.head())?,
            (None, None) => {
                return Err(Error::SessionNotFound {
                    session_id: id.to_owned(),
                });
            }
        };
        let turns = this.state_turns(id, &state).await?;
        let admitted = admitted_turns(&turns, &state);
        let progress = this.progress(id, &state, record.family()).await?;
        let transcript = match (&progress, &checkpoint) {
            (Some((_, view, steers)), _) => {
                let mut transcript = this.transcript(view, record.family(), &admitted)?;
                transcript.extend(steers.iter().cloned().map(TranscriptItem::User));
                Transcript::Read(transcript)
            }
            (None, Some(_)) => Transcript::Checkpoint {
                family: record.family(),
                steers: admitted.iter().map(|turn| turn.steers).collect(),
            },
            (None, None) => Transcript::Read(Vec::new()),
        };
        drop(admitted);
        let (transcript, turns) = match (&progress, &checkpoint) {
            (None, None) if turns.is_empty() => match facts_history(this, id).await? {
                Some((items, turns)) => (Transcript::Read(items), turns),
                None => (transcript, turns),
            },
            _ => (transcript, turns),
        };
        let mut stored = StoredSession {
            summary: SessionSummary {
                record,
                preview: None,
            },
            transcript,
            turns,
            in_progress: progress.map(|(operation, _, _)| operation),
            checkpoint,
            formats: this.formats.clone(),
            loaded: Loaded {
                store: this.store.downgrade(),
                state_id: id.to_owned(),
                checkpoint_key: state
                    .latest_checkpoint()
                    .map(|payload| payload.key().to_owned()),
                checkpoint_payload,
                hydrated,
                record_inferred: state.session().is_none(),
            },
        };
        stored.summary.preview = match stored.turns.iter().find_map(|turn| turn.preview.clone()) {
            Some(preview) => Some(preview),
            None => stored
                .transcript()?
                .into_iter()
                .find_map(|item| match item {
                    TranscriptItem::User(text) => Some(text),
                    _ => None,
                }),
        };
        Ok(stored)
    })
}

#[inline(never)]
pub(super) fn advance<'a>(
    this: &'a SessionStore,
    id: &'a str,
    mut previous: StoredSession,
) -> FormatFuture<'a, Result<(StoredSession, Advance)>> {
    Box::pin(async move {
        let state = this.require(id).await?;
        let usable = previous.loaded.store.is(&this.store) && previous.loaded.state_id == id;
        let head_key = state
            .latest_checkpoint()
            .map(|payload| payload.key().to_owned());
        let (checkpoint, checkpoint_payload, hydrated, advance) = if usable
            && head_key.is_some()
            && head_key == previous.loaded.checkpoint_key
            && previous.checkpoint.is_some()
        {
            (
                previous.checkpoint.take(),
                previous.loaded.checkpoint_payload.take(),
                previous.loaded.hydrated.take(),
                Advance {
                    kept: true,
                    ..Advance::default()
                },
            )
        } else {
            let earlier = match previous.checkpoint.take() {
                Some(checkpoint) if usable => Some(crate::Previous {
                    checkpoint,
                    hydrated: previous.loaded.hydrated.take(),
                }),
                _ => None,
            };
            match this.advanced_checkpoint(id, &state, earlier).await? {
                Some(((checkpoint, payload, records, hydrated), advance)) => (
                    Some(checkpoint),
                    Some((payload, Arc::new(records))),
                    hydrated,
                    advance,
                ),
                None => (
                    None,
                    None,
                    None,
                    Advance {
                        whole: true,
                        ..Advance::default()
                    },
                ),
            }
        };
        let record = match (state.session(), &checkpoint) {
            (Some(record), _) => record.clone(),
            (None, Some(checkpoint)) => this.infer_record(id, checkpoint.head())?,
            (None, None) => {
                return Err(Error::SessionNotFound {
                    session_id: id.to_owned(),
                });
            }
        };
        let turns = this.state_turns(id, &state).await?;
        let preview = turns
            .iter()
            .find_map(|turn| turn.preview.clone())
            .or(previous.summary.preview);
        Ok((
            StoredSession {
                summary: SessionSummary { record, preview },
                transcript: Transcript::Read(Vec::new()),
                turns,
                in_progress: None,
                checkpoint,
                formats: this.formats.clone(),
                loaded: Loaded {
                    store: this.store.downgrade(),
                    state_id: id.to_owned(),
                    checkpoint_key: head_key,
                    checkpoint_payload,
                    hydrated,
                    record_inferred: state.session().is_none(),
                },
            },
            advance,
        ))
    })
}

#[inline(never)]
pub(super) fn load_resumable<'a>(
    this: &'a SessionStore,
    id: &'a str,
    defers: bool,
) -> FormatFuture<'a, Result<ResumableSession>> {
    Box::pin(async move {
        let state = this.require_head(id).await?;
        let defers = defers && !crate::sim::mutated(crate::sim::Mutation::ResumableReadsHistory);
        let (checkpoint, checkpoint_payload, hydrated) =
            match this.loaded_checkpoint(id, &state, defers).await? {
                Some((checkpoint, payload, records, hydrated)) => (
                    Some(checkpoint),
                    Some((payload, Arc::new(records))),
                    hydrated,
                ),
                None => (None, None, None),
            };
        let record = match (state.session(), &checkpoint) {
            (Some(record), _) => record.clone(),
            (None, Some(checkpoint)) => this.infer_record(id, checkpoint.head())?,
            (None, None) => {
                return Err(Error::SessionNotFound {
                    session_id: id.to_owned(),
                });
            }
        };
        let pending = this
            .stored_turns(id, state.pending_operations(), true)
            .await?;
        Ok(ResumableSession {
            checkpoint,
            pending,
            record,
            formats: this.formats.clone(),
            loaded: Loaded {
                store: this.store.downgrade(),
                state_id: id.to_owned(),
                checkpoint_key: state
                    .latest_checkpoint()
                    .map(|payload| payload.key().to_owned()),
                checkpoint_payload,
                hydrated,
                record_inferred: state.session().is_none(),
            },
        })
    })
}

#[inline(never)]
pub(super) fn turns<'a>(
    this: &'a SessionStore,
    id: &'a str,
) -> FormatFuture<'a, Result<Vec<StoredTurn>>> {
    Box::pin(async move {
        let state = this.require(id).await?;
        this.state_turns(id, &state).await
    })
}

#[inline(never)]
pub(super) fn pending_turns<'a>(
    this: &'a SessionStore,
    id: &'a str,
) -> FormatFuture<'a, Result<Vec<StoredTurn>>> {
    Box::pin(async move {
        match this.require_head(id).await {
            Ok(state) => {
                this.stored_turns(id, state.pending_operations(), false)
                    .await
            }
            Err(Error::SessionNotFound { .. }) if this.store.facts_only() => {
                // Facts-only stores (gate log) keep no state payload.
                // Read pending turns from the gate log history instead.
                match facts_history(this, id).await? {
                    Some((_, turns)) => Ok(turns
                        .into_iter()
                        .filter(|turn| turn.status == TurnStatus::Pending)
                        .collect()),
                    None => Ok(Vec::new()),
                }
            }
            Err(error) => Err(error),
        }
    })
}

#[inline(never)]
pub(super) fn resumable<'a>(
    this: &'a SessionStore,
    id: &'a str,
) -> FormatFuture<'a, Result<Option<Resumable>>> {
    Box::pin(async move {
        let Some(state) = this.peek_head(id).await? else {
            return Ok(None);
        };
        let Some(record) = state.session().cloned() else {
            return match this.load(id).await {
                Ok(stored) => Ok(Some(Resumable {
                    record: stored.summary.record,
                    pending: stored
                        .turns
                        .into_iter()
                        .filter(|turn| turn.status == TurnStatus::Pending)
                        .collect(),
                    checkpointed: stored.checkpoint.is_some(),
                })),
                Err(Error::SessionNotFound { .. }) => Ok(None),
                Err(error) => Err(error),
            };
        };
        Ok(Some(Resumable {
            pending: this
                .stored_turns(id, state.pending_operations(), false)
                .await?,
            checkpointed: state.latest_checkpoint().is_some(),
            record,
        }))
    })
}

#[inline(never)]
pub(super) fn turn<'a>(
    this: &'a SessionStore,
    id: &'a str,
    request_id: &'a str,
) -> FormatFuture<'a, Result<Option<StoredTurn>>> {
    Box::pin(async move {
        match this.require_head(id).await {
            Ok(mut state) => {
                if state.operation(request_id).is_none() && !state.receipts_exclude(request_id) {
                    state
                        .hydrate(&mut this.store.clone(), id, &mut HashSet::new(), true)
                        .await?;
                }
                let Some(operation) = state.operation(request_id) else {
                    // A facts-only store (gate log) keeps its turns in the gate log, not in
                    // the state it answers here: read the turn from there.
                    return match facts_history(this, id).await? {
                        Some((_, turns)) => {
                            Ok(turns.into_iter().find(|turn| turn.id == request_id))
                        }
                        None => Ok(None),
                    };
                };
                Ok(this
                    .stored_turns(id, vec![(request_id, operation)], false)
                    .await?
                    .pop())
            }
            Err(Error::SessionNotFound { .. }) if this.store.facts_only() => {
                // Facts-only stores (gate log) keep no state payload.
                // Read the turn from the gate log history instead.
                match facts_history(this, id).await? {
                    Some((_, turns)) => Ok(turns.into_iter().find(|turn| turn.id == request_id)),
                    None => Ok(None),
                }
            }
            Err(error) => Err(error),
        }
    })
}
