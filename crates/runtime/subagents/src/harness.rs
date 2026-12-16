use super::{
    capacity::{Acquire, Capacity, TurnCapacity, Waiter},
    model::{
        AgentContext, AgentId, AgentMessage, MessageDisposition, MessageId, MessagePriority,
        MessagePurpose, MessageSender,
    },
    platform::{self, Task, TaskError},
    runtime::{
        DelegationChange, Hibernated, Registry, completion_instructions, completion_reminder,
        follow_up_reminder,
    },
};
use nanocode_agent_core::input::Prompt;
use nanocode_agent_core::{
    Agent, NanocodeError, Result as AgentResult, SessionCheckpoint, TurnControl, TurnResult,
    TurnUsage,
};
use nanocode_sync::{Atom, Signal, mpsc, oneshot};
use nanocode_trace::Instrument;
use std::{
    collections::{BTreeSet, VecDeque},
    sync::{
        Arc, Weak,
        atomic::{AtomicUsize, Ordering},
    },
};

mod turns;

const COMMAND_CAPACITY: usize = 8;

const SUBMITTED_GRACE: std::time::Duration = std::time::Duration::from_secs(15);

#[derive(Clone)]
pub(super) struct HarnessHandle {
    commands: mpsc::Sender<Box<HarnessCommand>>,
    deferred: mpsc::UnboundedSender<Box<DeliveryCommand>>,
    urgent: mpsc::UnboundedSender<Box<DeliveryCommand>>,
    side_questions: Arc<AtomicUsize>,
    closing: Arc<Signal>,
    turn: Arc<Atom<Option<TurnControl>>>,
}

pub(super) struct SideQuestionLease(Arc<AtomicUsize>);

impl Drop for SideQuestionLease {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct DeliveryCommand {
    message: AgentMessage,
    committed: Option<oneshot::Receiver<()>>,
    restored: bool,
    response: oneshot::Sender<std::io::Result<MessageDisposition>>,
}

impl DeliveryCommand {
    async fn wait_for_commit(&mut self) -> bool {
        let Some(committed) = self.committed.take() else {
            return true;
        };
        committed.await.is_ok()
    }
}

pub(super) struct EnqueuedDelivery {
    committed: oneshot::Sender<()>,
    response: oneshot::Receiver<std::io::Result<MessageDisposition>>,
}

impl EnqueuedDelivery {
    pub(super) async fn release(self) -> std::io::Result<MessageDisposition> {
        self.committed
            .send(())
            .map_err(|_| std::io::Error::other("subagent harness stopped before delivery"))?;
        self.response
            .await
            .map_err(|_| std::io::Error::other("subagent harness stopped before responding"))?
    }
}

enum HarnessCommand {
    Snapshot {
        response: oneshot::Sender<std::io::Result<SessionCheckpoint>>,
    },
    Agent {
        response: oneshot::Sender<std::io::Result<Agent>>,
    },
    Start {
        prompt: String,
        capacity: TurnCapacity,
        response: oneshot::Sender<std::io::Result<()>>,
    },
    Interrupt {
        response: oneshot::Sender<std::io::Result<()>>,
    },
    Submitted,
    Close {
        response: oneshot::Sender<std::io::Result<()>>,
    },
    Resume {
        hibernated: Hibernated,
        capacity: TurnCapacity,
        interrupted: bool,
        response: oneshot::Sender<std::io::Result<()>>,
    },
    Follow {
        capacity: TurnCapacity,
        response: oneshot::Sender<std::io::Result<bool>>,
    },
}

struct Harness {
    root_session_id: String,
    id: AgentId,
    context: Option<AgentContext>,
    agent: Option<Agent>,
    active: Option<ActiveTurn>,
    commands: mpsc::Receiver<Box<HarnessCommand>>,
    deferred: mpsc::UnboundedReceiver<Box<DeliveryCommand>>,
    urgent: mpsc::UnboundedReceiver<Box<DeliveryCommand>>,
    pending_deferred: VecDeque<AgentMessage>,
    pending_urgent: VecDeque<AgentMessage>,
    output_schema: String,
    contract: Contract,
    capacity: Capacity,
    waiting: Option<Acquire>,
    registry: Weak<Registry>,
    parked: u64,
    submitted: Option<nanocode_platform::Instant>,
    closing: Arc<Signal>,
    carried: BTreeSet<MessageId>,
    turn: Arc<Atom<Option<TurnControl>>>,
    facts_after: std::sync::atomic::AtomicU64,
}

#[derive(Clone, Copy)]
pub(crate) enum Delivery<'a> {
    Task,
    Messages(&'a [AgentMessage]),
    Follow(&'a (String, serde_json::Value)),
}

impl Delivery<'_> {
    pub(crate) fn request_id(self, session_id: &str) -> String {
        match self {
            Self::Task => format!("subagent-task:{session_id}"),
            Self::Messages(messages) => {
                let ids = messages
                    .iter()
                    .map(|message| message.id.to_string())
                    .collect::<Vec<_>>()
                    .join("-");
                format!("subagent-messages:{session_id}:{ids}")
            }
            Self::Follow((request_id, _)) => request_id.clone(),
        }
    }

    pub(crate) fn carried(request_id: &str, session_id: &str) -> Vec<MessageId> {
        let Some(ids) = request_id
            .strip_prefix("subagent-messages:")
            .and_then(|rest| rest.strip_prefix(session_id))
            .and_then(|rest| rest.strip_prefix(':'))
        else {
            return Vec::new();
        };
        ids.split('-')
            .map_while(|id| id.parse().ok().map(MessageId::new))
            .collect()
    }
}

fn steer_id(session_id: &str, id: MessageId) -> String {
    format!("subagent-steer:{session_id}:{id}")
}

pub(crate) fn delivers(request_id: &str, session_id: &str) -> Vec<MessageId> {
    let steered = request_id
        .strip_prefix("subagent-steer:")
        .and_then(|rest| rest.strip_prefix(session_id))
        .and_then(|rest| rest.strip_prefix(':'))
        .and_then(|id| id.parse().ok());
    match steered {
        Some(id) => vec![MessageId::new(id)],
        None => Delivery::carried(request_id, session_id),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Started {
    Prompt,
    RecoveryOnly,
}

pub(super) enum Contract {
    Pending { assignment: Option<String> },
    Delivered,
}

struct ActiveTurn {
    request: Option<String>,
    control: TurnControl,
    result: Task<AgentResult<TurnResult>>,
    _capacity: TurnCapacity,
}

enum HarnessEvent {
    Command(Option<Box<HarnessCommand>>),
    Deferred(Option<Box<DeliveryCommand>>),
    Urgent(Option<Box<DeliveryCommand>>),
    CapacityAcquired(TurnCapacity),
    TurnFinished(Result<AgentResult<TurnResult>, TaskError>),
    Parked(u64),
    SubmittedGrace,
}

impl HarnessHandle {
    pub(super) async fn snapshot(&self) -> std::io::Result<SessionCheckpoint> {
        let (response, result) = oneshot::channel();
        self.commands
            .send(Box::new(HarnessCommand::Snapshot { response }))
            .await
            .map_err(|_| std::io::Error::other("subagent harness is closed"))?;
        result
            .await
            .map_err(|_| std::io::Error::other("subagent snapshot interrupted"))?
    }

    pub(super) fn lease_side_question(&self) -> SideQuestionLease {
        self.side_questions.fetch_add(1, Ordering::SeqCst);
        SideQuestionLease(Arc::clone(&self.side_questions))
    }

    pub(super) fn answering_side_questions(&self) -> bool {
        self.side_questions.load(Ordering::SeqCst) > 0
    }

    pub(super) async fn agent(&self) -> std::io::Result<Agent> {
        let (response, result) = oneshot::channel();
        self.commands
            .send(Box::new(HarnessCommand::Agent { response }))
            .await
            .map_err(|_| std::io::Error::other("subagent harness is closed"))?;
        result
            .await
            .map_err(|_| std::io::Error::other("subagent harness stopped before responding"))?
    }

    pub(super) async fn start(
        &self,
        prompt: String,
        capacity: TurnCapacity,
    ) -> std::io::Result<()> {
        self.request(|response| HarnessCommand::Start {
            prompt,
            capacity,
            response,
        })
        .await
    }

    pub(super) fn submitted(&self) {
        drop(self.commands.try_send(Box::new(HarnessCommand::Submitted)));
    }

    pub(super) async fn end_after_tools(&self) {
        let Some(control) = self.turn.read(Option::clone) else {
            return;
        };
        if let Err(error) = control.end_after_tools().await {
            nanocode_trace::debug!(%error, "a subagent turn with a durable result runs until its grace ends");
        }
    }

    pub(super) async fn interrupt(&self) -> std::io::Result<()> {
        self.request(|response| HarnessCommand::Interrupt { response })
            .await
    }

    pub(super) async fn close(&self) -> std::io::Result<()> {
        self.request(|response| HarnessCommand::Close { response })
            .await
    }

    /// Marks the agent as closing for good, ahead of [`Self::close`]: a turn whose
    /// start is still pending gives up rather than holding the close behind its
    /// retries, which back off for minutes on a remote child that never takes it.
    pub(super) fn begin_close(&self) {
        self.closing.fire();
    }

    pub(super) async fn resume(
        &self,
        hibernated: Hibernated,
        capacity: TurnCapacity,
        interrupted: bool,
    ) -> std::io::Result<()> {
        self.request(|response| HarnessCommand::Resume {
            hibernated,
            capacity,
            interrupted,
            response,
        })
        .await
    }

    pub(super) async fn follow(&self, capacity: TurnCapacity) -> std::io::Result<bool> {
        let (response, result) = oneshot::channel();
        self.commands
            .send(Box::new(HarnessCommand::Follow { capacity, response }))
            .await
            .map_err(|_| std::io::Error::other("subagent harness is closed"))?;
        result
            .await
            .map_err(|_| std::io::Error::other("subagent harness stopped before responding"))?
    }

    pub(super) fn enqueue_delivery(
        &self,
        message: AgentMessage,
    ) -> std::io::Result<EnqueuedDelivery> {
        let (response, result) = oneshot::channel();
        let (committed, wait_for_commit) = oneshot::channel();
        self.send_delivery(DeliveryCommand {
            message,
            committed: Some(wait_for_commit),
            restored: false,
            response,
        })?;
        Ok(EnqueuedDelivery {
            committed,
            response: result,
        })
    }

    pub(super) async fn redeliver(
        &self,
        message: AgentMessage,
    ) -> std::io::Result<MessageDisposition> {
        let (response, result) = oneshot::channel();
        self.send_delivery(DeliveryCommand {
            message,
            committed: None,
            restored: true,
            response,
        })?;
        result
            .await
            .map_err(|_| std::io::Error::other("subagent harness stopped before responding"))?
    }

    fn send_delivery(&self, command: DeliveryCommand) -> std::io::Result<()> {
        let sender = match command.message.priority {
            MessagePriority::Deferred => &self.deferred,
            MessagePriority::Urgent => &self.urgent,
        };
        sender
            .send(Box::new(command))
            .map_err(|_| std::io::Error::other("subagent harness is closed"))
    }

    async fn request(
        &self,
        command: impl FnOnce(oneshot::Sender<std::io::Result<()>>) -> HarnessCommand,
    ) -> std::io::Result<()> {
        let (response, result) = oneshot::channel();
        self.commands
            .send(Box::new(command(response)))
            .await
            .map_err(|_| std::io::Error::other("subagent harness is closed"))?;
        result
            .await
            .map_err(|_| std::io::Error::other("subagent harness stopped before responding"))?
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn(
    root_session_id: String,
    id: AgentId,
    context: Option<AgentContext>,
    agent: Agent,
    capacity: Capacity,
    registry: Weak<Registry>,
    output_schema: String,
    contract: Contract,
) -> (HarnessHandle, Task<()>) {
    let (commands, receiver) = mpsc::channel(COMMAND_CAPACITY);
    let (deferred, deferred_receiver) = mpsc::unbounded_channel();
    let (urgent, urgent_receiver) = mpsc::unbounded_channel();
    let closing = Arc::new(Signal::new());
    let turn = Arc::new(Atom::new(None));
    let handle = HarnessHandle {
        commands,
        deferred,
        urgent,
        side_questions: Arc::new(AtomicUsize::new(0)),
        closing: Arc::clone(&closing),
        turn: Arc::clone(&turn),
    };
    let span = nanocode_trace::info_span!(
        "subagent.harness",
        session.root_id = root_session_id.as_str(),
        session.id = agent.session_id()
    );
    let task = platform::spawn(
        Harness {
            root_session_id,
            id,
            context,
            agent: Some(agent),
            active: None,
            commands: receiver,
            deferred: deferred_receiver,
            urgent: urgent_receiver,
            pending_deferred: VecDeque::new(),
            carried: BTreeSet::new(),
            pending_urgent: VecDeque::new(),
            output_schema,
            contract,
            capacity,
            waiting: None,
            registry,
            parked: 0,
            submitted: None,
            closing,
            turn,
            facts_after: std::sync::atomic::AtomicU64::new(0),
        }
        .run()
        .instrument(span),
    );
    (handle, task)
}

impl Harness {
    async fn run(mut self) {
        self.run_until_closed().await;
        self.turn.set(None);
    }

    async fn run_until_closed(&mut self) {
        loop {
            match self.next_event().await {
                HarnessEvent::Command(Some(command)) => {
                    if self.handle(*command).await {
                        return;
                    }
                }
                HarnessEvent::Command(None) => {
                    self.fail_pending("subagent harness stopped").await;
                    drop(self.close().await);
                    return;
                }
                HarnessEvent::Deferred(Some(command)) => {
                    self.accept_delivery(*command, MessagePriority::Deferred)
                        .await;
                }
                HarnessEvent::Urgent(Some(command)) => {
                    self.accept_delivery(*command, MessagePriority::Urgent)
                        .await;
                }
                HarnessEvent::Deferred(None) | HarnessEvent::Urgent(None) => {}
                HarnessEvent::CapacityAcquired(capacity) => {
                    self.waiting = None;
                    self.start_pending(Some(capacity)).await;
                }
                HarnessEvent::TurnFinished(result) => self.turn_finished(result).await,
                HarnessEvent::SubmittedGrace => self.end_submitted_turn().await,
                HarnessEvent::Parked(entries) => {
                    self.parked = entries;
                    if self.hibernate().await {
                        return;
                    }
                }
            }
        }
    }

    async fn hibernate(&mut self) -> bool {
        if !self.deferred.is_empty() || !self.urgent.is_empty() || !self.commands.is_empty() {
            return false;
        }
        let (Some(registry), Some(agent)) = (self.registry.upgrade(), self.agent.clone()) else {
            return false;
        };
        let Some(lock) = registry
            .begin_hibernation(&self.root_session_id, self.id)
            .await
        else {
            return false;
        };
        if !self.deferred.is_empty() || !self.urgent.is_empty() || !self.commands.is_empty() {
            return false;
        }
        let Some(stored) = registry.hibernation_runtime(&self.root_session_id, self.id) else {
            return false;
        };
        let Ok(Some(call)) = agent.park().await else {
            return false;
        };
        let Some(mut active) = self.take_active() else {
            return false;
        };
        drop((&mut active.result).await);
        drop(active);
        self.agent = None;
        drop(agent);
        registry
            .hibernated(
                &self.root_session_id,
                self.id,
                stored,
                Hibernated {
                    call,
                    capacity: None,
                    urgent: std::mem::take(&mut self.pending_urgent),
                    deferred: std::mem::take(&mut self.pending_deferred),
                },
                lock,
            )
            .await;
        true
    }

    async fn resume(
        &mut self,
        hibernated: Hibernated,
        capacity: TurnCapacity,
        interrupted: bool,
    ) -> std::io::Result<()> {
        let Hibernated {
            call,
            capacity: _,
            urgent,
            deferred,
        } = hibernated;
        self.pending_urgent = urgent;
        self.pending_deferred = deferred;
        let interrupted = match self.registry.upgrade() {
            Some(registry) => {
                interrupted
                    || registry
                        .turn_interrupted(&self.root_session_id, self.id)
                        .await
            }
            None => interrupted,
        };
        let resumed = self
            .resume_turn((!interrupted).then_some(call), capacity)
            .await;
        if let Err(error) = &resumed {
            self.publish_turn_result(Ok(Err(NanocodeError::InvalidRequest(format!(
                "agent {} could not wake: {error}",
                self.id
            )))))
            .await;
            self.start_pending(None).await;
            return resumed;
        }
        if interrupted {
            self.reject_waiting_deliveries("message rejected by agent interruption")
                .await;
            self.fail_pending("message cancelled by agent interruption")
                .await;
            return self.stop_active().await;
        }
        resumed
    }

    async fn resume_turn(
        &mut self,
        call: Option<Arc<dyn nanocode_agent_core::backend::ParkedCall>>,
        capacity: TurnCapacity,
    ) -> std::io::Result<()> {
        let registry = self
            .registry
            .upgrade()
            .ok_or_else(|| std::io::Error::other("subagent runtime is closed"))?;
        let agent = self
            .agent
            .as_ref()
            .ok_or_else(|| std::io::Error::other(format!("agent {} is closed", self.id)))?;
        let session_id = agent.session_id().to_owned();
        let (id, input) = registry
            .pending_turn(&self.root_session_id, self.id, &session_id)
            .await?
            .ok_or_else(|| std::io::Error::other("the hibernated turn is not pending"))?;
        let recovered = agent
            .decode_durable_prompt(input)
            .map_err(std::io::Error::other)?;
        if let Some(call) = call {
            agent.unpark(call);
        }
        let turn = agent
            .prompt(nanocode_agent_core::PromptRequest::new(recovered).request_id(id.clone()))
            .await
            .map_err(std::io::Error::other)?;
        self.carry(&id, &session_id).await;
        self.contract = Contract::Delivered;
        self.activate(ActiveTurn {
            request: Some(id),
            control: turn.control(),
            result: platform::spawn(turn.result()),
            _capacity: capacity,
        });
        Ok(())
    }

    fn activate(&mut self, active: ActiveTurn) {
        self.turn.set(Some(active.control.clone()));
        self.active = Some(active);
    }

    /// Takes the active turn and drops the handle's copy of its control, which holds the
    /// backend: a parked or closed agent must not stay alive through it.
    fn take_active(&mut self) -> Option<ActiveTurn> {
        self.turn.set(None);
        self.active.take()
    }

    async fn follow(&mut self, capacity: TurnCapacity) -> std::io::Result<bool> {
        if self.active.is_some() || self.closing.is_fired() {
            return Ok(false);
        }
        let (Some(registry), Some(agent)) = (self.registry.upgrade(), self.agent.as_ref()) else {
            return Ok(false);
        };
        let session_id = agent.session_id().to_owned();
        let Some(Some(pending)) = registry
            .remote_pending_turn(&self.root_session_id, self.id, &session_id)
            .await
        else {
            return Ok(false);
        };
        self.start_turn(String::new(), capacity, false, Delivery::Follow(&pending))
            .await?;
        Ok(true)
    }

    async fn next_event(&mut self) -> HarnessEvent {
        let Some(active) = self.active.as_mut() else {
            self.submitted = None;
            if self.pending_deferred.is_empty() && self.pending_urgent.is_empty() {
                return nanocode_sync::select! {
                    command = self.commands.recv() => HarnessEvent::Command(command),
                    urgent = self.urgent.recv() => HarnessEvent::Urgent(urgent),
                    deferred = self.deferred.recv() => HarnessEvent::Deferred(deferred),
                };
            }
            let waiting = self
                .waiting
                .get_or_insert_with(|| self.capacity.acquire(Waiter::Resident));
            return nanocode_sync::select! {
                command = self.commands.recv() => HarnessEvent::Command(command),
                urgent = self.urgent.recv() => HarnessEvent::Urgent(urgent),
                deferred = self.deferred.recv() => HarnessEvent::Deferred(deferred),
                capacity = waiting => HarnessEvent::CapacityAcquired(capacity),
            };
        };
        let parked = match (&self.agent, self.registry.upgrade()) {
            (Some(agent), Some(registry)) if registry.hibernates() => {
                Some(agent.parked(self.parked))
            }
            _ => None,
        };
        let parked = async {
            match parked {
                Some(parked) => parked.await,
                None => std::future::pending().await,
            }
        };
        let submitted = self.submitted;
        let grace = async move {
            match submitted {
                Some(deadline) => nanocode_platform::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };
        nanocode_sync::select! {
            command = self.commands.recv() => HarnessEvent::Command(command),
            urgent = self.urgent.recv() => HarnessEvent::Urgent(urgent),

            result = &mut active.result => HarnessEvent::TurnFinished(result),
            deferred = self.deferred.recv() => HarnessEvent::Deferred(deferred),
            entries = parked => HarnessEvent::Parked(entries),
            () = grace => HarnessEvent::SubmittedGrace,
        }
    }

    async fn handle(&mut self, command: HarnessCommand) -> bool {
        match command {
            HarnessCommand::Snapshot { response } => {
                let result = match &self.agent {
                    Some(agent) => agent.checkpoint().await.map_err(std::io::Error::other),
                    None => Err(std::io::Error::other("subagent runtime is unloaded")),
                };
                let _ = response.send(result);
                false
            }
            HarnessCommand::Agent { response } => {
                let _ =
                    response.send(self.agent.clone().ok_or_else(|| {
                        std::io::Error::other(format!("agent {} is closed", self.id))
                    }));
                false
            }
            HarnessCommand::Start {
                prompt,
                capacity,
                response,
            } => {
                let started = self
                    .start_turn(prompt, capacity, false, Delivery::Task)
                    .await;
                let _ = response.send(started.and_then(|started| match started {
                    Started::Prompt => Ok(()),
                    Started::RecoveryOnly => Err(std::io::Error::other(format!(
                        "agent {} resumed a recovered turn that does not take the prompt",
                        self.id
                    ))),
                }));
                false
            }
            HarnessCommand::Interrupt { response } => {
                {
                    self.reject_waiting_deliveries("message rejected by agent interruption")
                        .await;
                    self.fail_pending("message cancelled by agent interruption")
                        .await;
                }
                let _ = response.send(self.stop_active().await);
                false
            }
            HarnessCommand::Submitted => {
                if self.active.is_some() {
                    self.submitted
                        .get_or_insert_with(|| nanocode_platform::now() + SUBMITTED_GRACE);
                }
                false
            }
            HarnessCommand::Close { response } => {
                {
                    self.reject_waiting_deliveries("message rejected because the agent closed")
                        .await;
                    self.fail_pending("message cancelled because the agent closed")
                        .await;
                }
                let result = self.close().await;
                let _ = response.send(result);
                true
            }
            HarnessCommand::Resume {
                hibernated,
                capacity,
                interrupted,
                response,
            } => {
                let _ = response.send(self.resume(hibernated, capacity, interrupted).await);
                false
            }
            HarnessCommand::Follow { capacity, response } => {
                let _ = response.send(self.follow(capacity).await);
                false
            }
        }
    }

    async fn accept_delivery(&mut self, command: DeliveryCommand, priority: MessagePriority) {
        turns::accept_delivery(self, command, priority).await
    }

    async fn queue_delivery(&mut self, command: DeliveryCommand, priority: MessagePriority) {
        if self.carried.contains(&command.message.id) {
            self.admit_carried(command.message.id, command.response)
                .await;
            return;
        }
        let queue = match priority {
            MessagePriority::Deferred => &mut self.pending_deferred,
            MessagePriority::Urgent => &mut self.pending_urgent,
        };
        let id = command.message.id;
        queue.push_back(command.message);
        self.admit(id, command.response, MessageDisposition::Queued)
            .await;
    }

    async fn start_pending(&mut self, mut granted: Option<TurnCapacity>) {
        while self.active.is_none() {
            if self.pending_urgent.is_empty() && self.pending_deferred.is_empty() {
                return;
            }
            let capacity = match granted.take() {
                Some(capacity) => capacity,
                None => match self.capacity.reserve() {
                    Ok(capacity) => capacity,
                    Err(_) => return,
                },
            };
            self.waiting = None;
            let batch = self.take_pending_batch();
            let delegation = self.begin_delegation(batch[0].id).await;
            let prompt = batch
                .iter()
                .map(AgentMessage::prompt)
                .collect::<Vec<_>>()
                .join("\n\n");
            match self
                .start_turn(
                    prompt,
                    capacity,
                    from_peers(&batch),
                    Delivery::Messages(&batch),
                )
                .await
            {
                Ok(Started::RecoveryOnly) => {
                    if !self.carried.contains(&batch[0].id) {
                        self.rollback_delegation(delegation).await;
                    }
                    let (resumed, batch): (Vec<_>, Vec<_>) = batch.into_iter().partition(resumes);
                    if let Some(registry) = self.registry.upgrade() {
                        for message in &resumed {
                            registry
                                .message_delivered(
                                    &self.root_session_id,
                                    message.id,
                                    MessageDisposition::Started,
                                )
                                .await;
                        }
                    }
                    for message in batch.into_iter().rev() {
                        if self.carried.contains(&message.id) {
                            self.delivered(message.id).await;
                            continue;
                        }
                        match message.priority {
                            MessagePriority::Deferred => self.pending_deferred.push_front(message),
                            MessagePriority::Urgent => self.pending_urgent.push_front(message),
                        }
                    }
                }
                Ok(Started::Prompt) => {
                    if let Some(registry) = self.registry.upgrade() {
                        for message in &batch {
                            registry
                                .message_delivered(
                                    &self.root_session_id,
                                    message.id,
                                    MessageDisposition::Started,
                                )
                                .await;
                        }
                    }
                }
                Err(error) => {
                    self.rollback_delegation(delegation).await;
                    for message in &batch {
                        self.publish_message_failure(message.id, error.to_string())
                            .await;
                    }
                }
            }
        }
    }

    fn take_pending_batch(&mut self) -> Vec<AgentMessage> {
        let mut batch = Vec::new();
        while let Some(message) = self
            .pending_urgent
            .front()
            .or_else(|| self.pending_deferred.front())
        {
            let delegates = message.purpose == MessagePurpose::Delegate;
            if delegates && !batch.is_empty() {
                break;
            }
            let message = if self.pending_urgent.is_empty() {
                self.pending_deferred.pop_front()
            } else {
                self.pending_urgent.pop_front()
            }
            .expect("a pending message should still exist");
            batch.push(message);
            if delegates {
                break;
            }
        }
        batch
    }

    async fn fail_pending(&mut self, reason: &str) {
        let pending = self
            .pending_urgent
            .drain(..)
            .chain(self.pending_deferred.drain(..))
            .map(|message| message.id)
            .collect::<Vec<_>>();
        for id in pending {
            self.publish_message_failure(id, reason.to_owned()).await;
        }
    }

    async fn reject_waiting_deliveries(&mut self, reason: &str) {
        while let Ok(command) = self.urgent.try_recv() {
            self.reject(*command, reason.to_owned()).await;
        }
        while let Ok(command) = self.deferred.try_recv() {
            self.reject(*command, reason.to_owned()).await;
        }
    }

    async fn reject(&self, mut command: DeliveryCommand, reason: String) {
        if !command.wait_for_commit().await {
            return;
        }
        if !command.restored
            && let Some(registry) = self.registry.upgrade()
        {
            let to = self
                .agent
                .as_ref()
                .map(|agent| agent.session_id().to_owned())
                .unwrap_or_default();
            registry
                .message_rejected(&self.root_session_id, command.message.id, &to)
                .await;
        }
        let _ = command.response.send(Err(std::io::Error::other(reason)));
    }

    async fn publish_message_failure(&self, id: MessageId, error: String) {
        if let Some(registry) = self.registry.upgrade() {
            if let Some(agent) = &self.agent {
                registry
                    .facts_dropped(&self.root_session_id, id, agent.session_id())
                    .await;
            }
            registry
                .message_failed(&self.root_session_id, id, error)
                .await;
        }
    }

    async fn admit(
        &self,
        id: MessageId,
        response: oneshot::Sender<std::io::Result<MessageDisposition>>,
        disposition: MessageDisposition,
    ) {
        let Some(registry) = self.registry.upgrade() else {
            let _ = response.send(Err(std::io::Error::other(
                "subagent runtime stopped before admitting the message",
            )));
            return;
        };
        registry
            .message_admitted(&self.root_session_id, id, disposition)
            .await;
        let _ = response.send(Ok(disposition));
    }

    async fn delivered(&self, id: MessageId) {
        if let Some(registry) = self.registry.upgrade() {
            registry
                .message_delivered(&self.root_session_id, id, MessageDisposition::Started)
                .await;
        }
    }

    /// Acknowledges a message a started or resumed turn already carried, as started. A
    /// delegate's assignment is applied while the turn that carries it still runs.
    async fn admit_carried(
        &self,
        id: MessageId,
        response: oneshot::Sender<std::io::Result<MessageDisposition>>,
    ) {
        if self.active.is_some() {
            self.begin_delegation(id).await;
        }
        self.admit(id, response, MessageDisposition::Started).await;
    }

    async fn carry(&mut self, request_id: &str, session_id: &str) {
        let carried = Delivery::carried(request_id, session_id);
        self.carried.extend(carried.iter().copied());
        let mut queued = Vec::new();
        for queue in [&mut self.pending_urgent, &mut self.pending_deferred] {
            queue.retain(|message| {
                let carried = carried.contains(&message.id);
                if carried {
                    queued.push(message.id);
                }
                !carried
            });
        }
        for id in queued {
            self.begin_delegation(id).await;
            self.delivered(id).await;
        }
    }

    async fn begin_delegation(&self, id: MessageId) -> Option<DelegationChange> {
        let registry = self.registry.upgrade()?;
        registry
            .begin_message_delivery(&self.root_session_id, id)
            .await
    }

    async fn rollback_delegation(&self, change: Option<DelegationChange>) {
        let (Some(registry), Some(change)) = (self.registry.upgrade(), change) else {
            return;
        };
        registry
            .rollback_message_delivery(&self.root_session_id, change)
            .await;
    }

    async fn start_turn(
        &mut self,
        prompt: String,
        capacity: TurnCapacity,
        from_peers: bool,
        delivery: Delivery<'_>,
    ) -> std::io::Result<Started> {
        turns::start_turn(self, prompt, capacity, from_peers, delivery).await
    }

    async fn stop_active(&mut self) -> std::io::Result<()> {
        let Some(active) = self.active.as_ref() else {
            return Ok(());
        };
        // A close gives up a cancel that is still retrying, as it gives up a pending start:
        // the close's shutdown cancels the turn's request and ends it.
        let closing = Arc::clone(&self.closing);
        let cancellation = nanocode_sync::select! {
            cancellation = active.control.cancel() => cancellation,
            () = closing.wait() => return Ok(()),
        };
        self.finish_active().await;
        match cancellation {
            Ok(()) | Err(NanocodeError::TurnNotCancellable) => Ok(()),
            Err(error) => Err(std::io::Error::other(format!(
                "could not stop agent {}: {error}",
                self.id
            ))),
        }
    }

    async fn finish_active(&mut self) {
        self.submitted = None;
        let Some(mut active) = self.take_active() else {
            return;
        };
        let result = nanocode_platform::timeout(
            crate::runtime::AGENT_STOP_TIMEOUT,
            &mut active.result,
        )
        .await
        .unwrap_or(Ok(Err(NanocodeError::TurnStopped)));
        self.log_finished(active.request.as_deref(), &result).await;
        self.publish_turn_result(result).await;
    }

    async fn end_submitted_turn(&mut self) {
        self.submitted = None;
        let Some(registry) = self.registry.upgrade() else {
            return;
        };
        if !registry
            .turn_submitted(&self.root_session_id, self.id)
            .await
        {
            return;
        }
        nanocode_trace::info!(id = %self.id, "ending a subagent turn whose result is already durable");
        if let Err(error) = self.stop_active().await {
            nanocode_trace::warn!(id = %self.id, %error, "a subagent turn with a durable result did not stop");
        }
        self.start_pending(None).await;
    }

    async fn turn_finished(&mut self, result: Result<AgentResult<TurnResult>, TaskError>) {
        self.submitted = None;
        let active = self.take_active();
        self.log_finished(
            active.as_ref().and_then(|active| active.request.as_deref()),
            &result,
        )
        .await;
        if let (Some(active), Ok(Ok(finished))) = (active, &result)
            && self
                .remind(active, finished.usage.clone(), &finished.final_message)
                .await
        {
            return;
        }
        self.publish_turn_result(result).await;

        self.start_pending(None).await;
    }

    async fn remind(
        &mut self,
        active: ActiveTurn,
        usage: Option<TurnUsage>,
        final_message: &str,
    ) -> bool {
        let (Some(registry), Some(agent)) = (self.registry.upgrade(), self.agent.as_ref()) else {
            return false;
        };
        let Some(revision) = registry
            .remind_resumed_turn(&self.root_session_id, self.id, usage, final_message)
            .await
        else {
            return false;
        };
        let prompt = Prompt::new(completion_reminder()).with_instruction_revision(revision);
        let prompt = match &self.context {
            Some(context) => context.prompt(prompt),
            None => prompt,
        };
        let request = format!("subagent-reminder:{}:{revision}", agent.session_id());
        let logged = match serde_json::value::to_raw_value(&prompt) {
            Ok(value) => match crate::facts::prompted(&request, value) {
                Ok(input) => self.log_input(&registry, agent.session_id(), input).await,
                Err(error) => Err(std::io::Error::other(error)),
            },
            Err(error) => Err(std::io::Error::other(error)),
        };
        if let Err(error) = logged {
            nanocode_trace::warn!(id = %self.id, %error, "a resumed subagent turn's reminder was not logged");
            return false;
        }
        match agent
            .prompt(nanocode_agent_core::PromptRequest::new(prompt).request_id(request.clone()))
            .await
        {
            Ok(turn) => {
                self.activate(ActiveTurn {
                    request: Some(request),
                    control: turn.control(),
                    result: platform::spawn(turn.result()),
                    _capacity: active._capacity,
                });
                true
            }
            Err(error) => {
                nanocode_trace::warn!(id = %self.id, %error, "a resumed subagent turn could not be reminded to submit its result");
                false
            }
        }
    }

    async fn log_input(
        &self,
        registry: &Registry,
        session_id: &str,
        input: nanocode_durability_core::Input<Box<serde_json::value::RawValue>>,
    ) -> std::io::Result<()> {
        let Some(host) = registry
            .facts_host(&self.root_session_id)
            .filter(|_| !crate::sim::mutated(crate::sim::Mutation::FactsTurnUnlogged))
        else {
            return Ok(());
        };
        self.log_fact(&host, session_id, crate::facts::stored(input))
            .await
    }

    async fn log_fact(
        &self,
        host: &crate::facts::Host,
        session_id: &str,
        fact: nanocode_durability_core::StoredFact,
    ) -> std::io::Result<()> {
        let log = host.logs.scoped(session_id, false);
        let after = self.facts_after.load(Ordering::Acquire);
        let seq = crate::facts::append(&*log, after, fact)
            .await
            .map_err(std::io::Error::other)?;
        self.facts_after.store(seq, Ordering::Release);
        Ok(())
    }

    async fn log_finished(
        &self,
        request: Option<&str>,
        result: &Result<AgentResult<TurnResult>, TaskError>,
    ) {
        let (Some(request), Some(registry), Some(agent)) =
            (request, self.registry.upgrade(), self.agent.as_ref())
        else {
            return;
        };
        let Some(host) = registry.facts_host(&self.root_session_id) else {
            return;
        };
        let outcome = match result {
            Ok(Ok(_)) => nanocode_durability_core::Outcome::Completed,
            Ok(Err(NanocodeError::TurnCancelled)) => nanocode_durability_core::Outcome::Cancelled,
            Ok(Err(_)) | Err(_) => nanocode_durability_core::Outcome::Failed,
        };
        let after = self.facts_after.load(Ordering::Acquire);
        let logged = match crate::facts::finished(request, after, outcome) {
            Ok(fact) => self.log_fact(&host, agent.session_id(), fact).await,
            Err(error) => Err(std::io::Error::other(error)),
        };
        if let Err(error) = logged {
            nanocode_trace::warn!(id = %self.id, %error, "a subagent turn's close was not logged");
        }
    }

    async fn publish_turn_result(&self, result: Result<AgentResult<TurnResult>, TaskError>) {
        let result = result.unwrap_or_else(|error| {
            Err(NanocodeError::InvalidRequest(format!(
                "subagent turn task failed: {error}"
            )))
        });
        if let Some(registry) = self.registry.upgrade() {
            registry
                .harness_turn_finished(&self.root_session_id, self.id, result)
                .await;
        }
    }

    async fn close(&mut self) -> std::io::Result<()> {
        let shutdown_result = match self.agent.take() {
            Some(agent) => agent.shutdown().await.map_err(|error| {
                std::io::Error::other(format!("could not close agent {}: {error}", self.id))
            }),
            None => Ok(()),
        };
        self.finish_active().await;
        if let Some(registry) = self.registry.upgrade() {
            registry
                .harness_closed(&self.root_session_id, self.id)
                .await;
        }
        shutdown_result
    }
}

fn resumes(message: &AgentMessage) -> bool {
    matches!(message.from, MessageSender::Root)
        && message.body.starts_with(super::durable::RESUME_MESSAGE)
}

fn from_peers(messages: &[AgentMessage]) -> bool {
    messages.iter().all(|message| {
        matches!(message.from, MessageSender::Agent { .. })
            && message.purpose != MessagePurpose::Delegate
    })
}
