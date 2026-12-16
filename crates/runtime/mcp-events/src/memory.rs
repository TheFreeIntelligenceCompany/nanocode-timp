use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use nanocode_sync::{Atom, mpsc};

use crate::{
    sim::{Mutation, mutated},
    traits::{McpEventSink, McpStateStore, WebhookSecretResolver},
    types::{
        EventInsertOutcome, IncomingEvent, McpDelivery, McpFuture, McpSinkError, McpStoreError,
        StoredMcpEvent, SubscriptionRecord, SubscriptionStatus, TaskRecord,
    },
};

#[derive(Clone, Default)]
struct State {
    subscriptions: BTreeMap<String, SubscriptionRecord>,
    tasks: BTreeMap<String, TaskRecord>,
    events: Vec<StoredMcpEvent>,
    seen: BTreeSet<(String, String)>,
    cursors: BTreeMap<String, u64>,
    next_seq: u64,
}

#[derive(Default)]
pub struct MemoryMcpStore {
    state: Atom<State>,
}

impl MemoryMcpStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl McpStateStore for MemoryMcpStore {
    fn upsert_subscription<'a>(
        &'a self,
        record: &'a SubscriptionRecord,
    ) -> McpFuture<'a, Result<(), McpStoreError>> {
        let record = record.clone();
        Box::pin(async move {
            self.state.update(|state| {
                state
                    .subscriptions
                    .insert(record.sub_key.clone(), record.clone());
            });
            Ok(())
        })
    }

    fn get_subscription<'a>(
        &'a self,
        sub_key: &'a str,
    ) -> McpFuture<'a, Result<Option<SubscriptionRecord>, McpStoreError>> {
        Box::pin(async move {
            Ok(self
                .state
                .read(|state| state.subscriptions.get(sub_key).cloned()))
        })
    }

    fn get_subscription_by_webhook_id<'a>(
        &'a self,
        webhook_id: &'a str,
    ) -> McpFuture<'a, Result<Option<SubscriptionRecord>, McpStoreError>> {
        Box::pin(async move {
            Ok(self.state.read(|state| {
                state
                    .subscriptions
                    .values()
                    .find(|sub| sub.webhook_id.as_deref() == Some(webhook_id))
                    .cloned()
            }))
        })
    }

    fn list_subscriptions<'a>(
        &'a self,
        status: Option<SubscriptionStatus>,
    ) -> McpFuture<'a, Result<Vec<SubscriptionRecord>, McpStoreError>> {
        Box::pin(async move {
            Ok(self.state.read(|state| {
                state
                    .subscriptions
                    .values()
                    .filter(|sub| status.is_none_or(|wanted| sub.status == wanted))
                    .cloned()
                    .collect()
            }))
        })
    }

    fn advance_subscription_cursor<'a>(
        &'a self,
        sub_key: &'a str,
        cursor: Option<&'a str>,
        next_poll_ms: u64,
        refresh_before_ms: Option<u64>,
        now_ms: u64,
    ) -> McpFuture<'a, Result<(), McpStoreError>> {
        Box::pin(async move {
            let updated = self.state.update(|state| {
                let Some(sub) = state.subscriptions.get_mut(sub_key) else {
                    return false;
                };
                if let Some(cursor) = cursor {
                    sub.cursor = Some(cursor.to_owned());
                }
                sub.next_poll_ms = next_poll_ms;
                if refresh_before_ms.is_some() {
                    sub.refresh_before_ms = refresh_before_ms;
                }
                sub.updated_at_ms = now_ms;
                true
            });
            if updated {
                Ok(())
            } else {
                Err(McpStoreError::NotFound(sub_key.to_owned()))
            }
        })
    }

    fn set_subscription_terminated<'a>(
        &'a self,
        sub_key: &'a str,
        now_ms: u64,
    ) -> McpFuture<'a, Result<(), McpStoreError>> {
        Box::pin(async move {
            self.state.update(|state| {
                if let Some(sub) = state.subscriptions.get_mut(sub_key) {
                    sub.status = SubscriptionStatus::Terminated;
                    sub.updated_at_ms = now_ms;
                }
            });
            Ok(())
        })
    }

    fn delete_subscription<'a>(
        &'a self,
        sub_key: &'a str,
    ) -> McpFuture<'a, Result<(), McpStoreError>> {
        Box::pin(async move {
            self.state.update(|state| {
                state.subscriptions.remove(sub_key);
            });
            Ok(())
        })
    }

    fn claim_subscription_lease<'a>(
        &'a self,
        sub_key: &'a str,
        holder: &'a str,
        now_ms: u64,
        lease_ms: u64,
    ) -> McpFuture<'a, Result<bool, McpStoreError>> {
        Box::pin(async move {
            Ok(self.state.update(|state| {
                let Some(sub) = state.subscriptions.get_mut(sub_key) else {
                    return false;
                };
                let available = sub.lease_holder.is_none()
                    || sub.lease_holder.as_deref() == Some(holder)
                    || sub.lease_until_ms <= now_ms;
                if !available {
                    return false;
                }
                sub.lease_holder = Some(holder.to_owned());
                sub.lease_until_ms = now_ms.saturating_add(lease_ms);
                sub.updated_at_ms = now_ms;
                true
            }))
        })
    }

    fn record_event_if_new<'a>(
        &'a self,
        event: &'a IncomingEvent,
    ) -> McpFuture<'a, Result<EventInsertOutcome, McpStoreError>> {
        let event = event.clone();
        Box::pin(async move {
            let outcome = self.state.update(|state| {
                let key = (event.subscription_key.clone(), event.event_id.clone());
                if !mutated(Mutation::SkipEventDedupe) && !state.seen.insert(key) {
                    return EventInsertOutcome::Duplicate;
                }
                state.next_seq = state.next_seq.saturating_add(1);
                let seq = state.next_seq;
                state.events.push(StoredMcpEvent {
                    seq,
                    kind: event.kind,
                    subscription_key: event.subscription_key.clone(),
                    event_id: event.event_id.clone(),
                    server: event.server.clone(),
                    name: event.name.clone(),
                    occurred_at_ms: event.occurred_at_ms,
                    received_at_ms: event.received_at_ms,
                    payload: event.payload.clone(),
                    cursor: event.cursor.clone(),
                });
                EventInsertOutcome::Inserted { seq }
            });
            Ok(outcome)
        })
    }

    fn tail_events<'a>(
        &'a self,
        after_seq: u64,
        limit: u32,
    ) -> McpFuture<'a, Result<Vec<StoredMcpEvent>, McpStoreError>> {
        Box::pin(async move {
            Ok(self.state.read(|state| {
                state
                    .events
                    .iter()
                    .filter(|row| row.seq > after_seq)
                    .take(limit as usize)
                    .cloned()
                    .collect()
            }))
        })
    }

    fn read_cursor<'a>(&'a self, reader: &'a str) -> McpFuture<'a, Result<u64, McpStoreError>> {
        Box::pin(async move {
            Ok(self
                .state
                .read(|state| state.cursors.get(reader).copied().unwrap_or(0)))
        })
    }

    fn commit_cursor<'a>(
        &'a self,
        reader: &'a str,
        seq: u64,
        _now_ms: u64,
    ) -> McpFuture<'a, Result<(), McpStoreError>> {
        Box::pin(async move {
            self.state.update(|state| {
                let entry = state.cursors.entry(reader.to_owned()).or_insert(0);
                *entry = (*entry).max(seq);
            });
            Ok(())
        })
    }

    fn upsert_task<'a>(
        &'a self,
        record: &'a TaskRecord,
    ) -> McpFuture<'a, Result<(), McpStoreError>> {
        let record = record.clone();
        Box::pin(async move {
            self.state.update(|state| {
                state.tasks.insert(record.task_id.clone(), record.clone());
            });
            Ok(())
        })
    }

    fn get_task<'a>(
        &'a self,
        task_id: &'a str,
    ) -> McpFuture<'a, Result<Option<TaskRecord>, McpStoreError>> {
        Box::pin(async move { Ok(self.state.read(|state| state.tasks.get(task_id).cloned())) })
    }

    fn list_active_tasks<'a>(
        &'a self,
        due_before_ms: Option<u64>,
    ) -> McpFuture<'a, Result<Vec<TaskRecord>, McpStoreError>> {
        Box::pin(async move {
            Ok(self.state.read(|state| {
                state
                    .tasks
                    .values()
                    .filter(|record| !record.task.is_terminal())
                    .filter(|record| {
                        due_before_ms.is_none_or(|cutoff| {
                            record.next_poll_ms.is_some_and(|next| next <= cutoff)
                        })
                    })
                    .cloned()
                    .collect()
            }))
        })
    }
}

pub struct NoopSink;

impl McpEventSink for NoopSink {
    fn emit<'a>(&'a self, _delivery: McpDelivery) -> McpFuture<'a, Result<(), McpSinkError>> {
        Box::pin(std::future::ready(Ok(())))
    }
}

pub struct ChannelSink {
    sender: mpsc::Sender<McpDelivery>,
}

impl ChannelSink {
    #[must_use]
    pub fn new(capacity: usize) -> (Self, mpsc::Receiver<McpDelivery>) {
        assert!(capacity > 0);
        let (sender, receiver) = mpsc::channel(capacity);
        (Self { sender }, receiver)
    }
}

impl McpEventSink for ChannelSink {
    fn emit<'a>(&'a self, delivery: McpDelivery) -> McpFuture<'a, Result<(), McpSinkError>> {
        Box::pin(async move {
            self.sender
                .send(delivery)
                .await
                .map_err(|_| McpSinkError::Closed)
        })
    }
}

#[derive(Default)]
pub struct FanoutSink {
    sinks: Vec<Arc<dyn McpEventSink>>,
}

impl FanoutSink {
    #[must_use]
    pub fn new(sinks: Vec<Arc<dyn McpEventSink>>) -> Self {
        Self { sinks }
    }
}

impl McpEventSink for FanoutSink {
    fn emit<'a>(&'a self, delivery: McpDelivery) -> McpFuture<'a, Result<(), McpSinkError>> {
        Box::pin(async move {
            for sink in &self.sinks {
                sink.emit(delivery.clone()).await?;
            }
            Ok(())
        })
    }
}

#[derive(Clone, Default)]
struct SecretBook {
    by_ref: BTreeMap<String, Vec<String>>,
    pending: Vec<String>,
}

#[derive(Default)]
pub struct StaticSecretResolver {
    book: Atom<SecretBook>,
}

impl StaticSecretResolver {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, secret_ref: impl Into<String>, secrets: Vec<String>) {
        let secret_ref = secret_ref.into();
        self.book.update(|book| {
            book.by_ref.insert(secret_ref.clone(), secrets.clone());
        });
    }

    pub fn add_pending(&self, secret: impl Into<String>) {
        let secret = secret.into();
        self.book.update(|book| {
            book.pending.push(secret.clone());
        });
    }

    pub fn remove_pending(&self, secret: &str) {
        self.book.update(|book| {
            book.pending.retain(|item| item != secret);
        });
    }
}

impl WebhookSecretResolver for StaticSecretResolver {
    fn secrets_for<'a>(
        &'a self,
        secret_ref: &'a str,
    ) -> McpFuture<'a, Result<Vec<String>, McpStoreError>> {
        Box::pin(async move {
            Ok(self
                .book
                .read(|book| book.by_ref.get(secret_ref).cloned().unwrap_or_default()))
        })
    }

    fn pending_secrets<'a>(&'a self) -> McpFuture<'a, Result<Vec<String>, McpStoreError>> {
        Box::pin(async move { Ok(self.book.read(|book| book.pending.clone())) })
    }
}
