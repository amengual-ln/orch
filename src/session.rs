//! Each session controller owns one runner and at most one active turn.
use std::{
    fmt,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time::{Instant, MissedTickBehavior, interval, timeout_at},
};

pub use crate::acp::{InteractiveAgy, Permission};

use crate::{
    acp,
    agy::Agy,
    codex::Codex,
    events::{AgentEvent, FailureKind},
    journal::{Journal, Metadata, Record, Store},
    runner::{STDERR_DIAGNOSTIC, TurnResult, validate_cwd},
};

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
pub const MAX_PROMPT_BYTES: usize = 64 * 1024;
const MAX_HISTORY_BYTES: usize = 32 * 1024 * 1024;
const MAX_TURN_EVENTS_BYTES: usize = 8 * 1024 * 1024;
// The runners' largest terminal payload is Codex's 4 MiB result plus separators.
const TERMINAL_RESERVE: usize = 5 * 1024 * 1024;

pub enum Runner {
    Codex(Codex),
    Agy(Agy),
    InteractiveAgy(InteractiveAgy),
}

impl Runner {
    fn validate(&mut self) -> Result<()> {
        let (cwd, model) = match self {
            Self::Codex(runner) => (&mut runner.cwd, &runner.model),
            Self::Agy(runner) => (&mut runner.cwd, &runner.model),
            Self::InteractiveAgy(agy) => (&mut agy.runner.cwd, &agy.runner.model),
        };
        ensure!(
            model.as_ref().is_none_or(|model| !model.trim().is_empty()),
            "session model must be nonempty when specified"
        );
        *cwd = validate_cwd(cwd)?;
        Ok(())
    }

    fn cwd(&self) -> &Path {
        match self {
            Self::Codex(runner) => &runner.cwd,
            Self::Agy(runner) => &runner.cwd,
            Self::InteractiveAgy(agy) => &agy.runner.cwd,
        }
    }

    async fn turn(
        &self,
        prompt: &str,
        resume: Option<&str>,
        cancel: &mut watch::Receiver<bool>,
        pending: &watch::Sender<Option<Permission>>,
        emit: impl FnMut(AgentEvent) -> Result<()> + Send,
    ) -> Result<TurnResult> {
        match self {
            Self::Codex(runner) => runner.turn(prompt, resume, cancel, emit).await,
            Self::Agy(runner) => runner.turn(prompt, resume, cancel, emit).await,
            Self::InteractiveAgy(runner) => {
                acp::turn(runner, prompt, resume, cancel, pending, emit).await
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    Idle,
    Running,
    Cancelling,
    Error,
    Interrupted,
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandError {
    Busy,
    Closed,
    QueueFull,
    PromptTooLong,
    HistoryFull,
    Persistence,
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Busy => "session is busy",
            Self::Closed => "session is closed",
            Self::QueueFull => "session command queue is full",
            Self::PromptTooLong => "prompt exceeds the session size limit",
            Self::HistoryFull => "session history is full",
            Self::Persistence => {
                "No se pudo guardar el turno. Reiniciá Orch para recuperar la sesión."
            }
        })
    }
}

impl std::error::Error for CommandError {}

#[derive(Debug, Clone)]
pub struct Turn {
    pub id: u64,
    pub prompt: String,
    pub events: Vec<AgentEvent>,
}

#[derive(Debug, Default)]
pub struct Snapshot {
    pub status: Status,
    pub provider_session_id: Option<String>,
    pub history: Vec<Turn>,
    bytes: usize,
}

enum Command {
    SendTurn {
        prompt: String,
        reply: oneshot::Sender<Result<u64, CommandError>>,
    },
    Cancel(oneshot::Sender<Result<(), CommandError>>),
    Delete(oneshot::Sender<Result<Option<String>>>),
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Provider {
    Codex { model: Option<String> },
    Agy { model: Option<String> },
}

#[derive(Clone)]
pub struct Session {
    id: String,
    alias: String,
    cwd: PathBuf,
    provider: Provider,
    commands: mpsc::Sender<Command>,
    close: watch::Sender<bool>,
    state: watch::Receiver<Snapshot>,
    permission: watch::Receiver<Option<Permission>>,
}

impl Session {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn alias(&self) -> &str {
        &self.alias
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn provider(&self) -> &Provider {
        &self.provider
    }

    /// Read state synchronously. The callback must finish before the controller can write.
    pub fn inspect<T>(&self, read: impl FnOnce(&Snapshot) -> T) -> T {
        read(&self.state.borrow())
    }

    /// Coalesce updates for a polling view while keeping the complete history.
    pub fn take_update(&mut self) -> bool {
        self.state.borrow_and_update().has_changed()
            | self.permission.borrow_and_update().has_changed()
    }

    pub fn permission(&self) -> Option<Permission> {
        self.permission
            .borrow()
            .as_ref()
            .filter(|request| request.is_pending())
            .cloned()
    }

    pub async fn changed(&mut self) -> Result<(), CommandError> {
        self.state.changed().await.map_err(|_| CommandError::Closed)
    }

    pub async fn send_turn(&self, prompt: String) -> Result<u64, CommandError> {
        if prompt.len() > MAX_PROMPT_BYTES {
            return Err(CommandError::PromptTooLong);
        }
        match self.inspect(|state| state.status) {
            Status::Running | Status::Cancelling => return Err(CommandError::Busy),
            Status::Closed => return Err(CommandError::Closed),
            Status::Idle | Status::Error | Status::Interrupted => {}
        }
        let (reply, response) = oneshot::channel();
        self.commands
            .try_send(Command::SendTurn { prompt, reply })
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(_) => CommandError::QueueFull,
                mpsc::error::TrySendError::Closed(_) => CommandError::Closed,
            })?;
        response.await.map_err(|_| CommandError::Closed)?
    }

    pub async fn cancel(&self) -> Result<(), CommandError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(Command::Cancel(reply))
            .await
            .map_err(|_| CommandError::Closed)?;
        response.await.map_err(|_| CommandError::Closed)?
    }

    pub fn request_deletion(&self) -> Result<oneshot::Receiver<Result<Option<String>>>> {
        let (reply, response) = oneshot::channel();
        self.commands
            .try_send(Command::Delete(reply))
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => CommandError::QueueFull,
                mpsc::error::TrySendError::Closed(_) => CommandError::Closed,
            })?;
        Ok(response)
    }

    /// Ask the controller to stop accepting work and close after cleaning up its process.
    pub fn close(&self) {
        self.close.send_replace(true);
    }
}

#[derive(Default)]
pub struct Sessions {
    entries: Vec<(Session, JoinHandle<()>)>,
    store: Option<Arc<Store>>,
    next_id: u64,
}

impl Sessions {
    pub fn forget_closed(&mut self, id: &str) {
        self.entries.retain(|(session, _)| {
            session.id() != id || session.inspect(|snapshot| snapshot.status) != Status::Closed
        });
    }

    pub async fn restore(
        path: PathBuf,
        runner: impl Fn(&Provider, PathBuf) -> Result<Runner>,
    ) -> Result<(Self, Vec<Session>)> {
        let (store, restored) = tokio::task::spawn_blocking(move || Store::open(path)).await??;
        let mut sessions = Self {
            next_id: store.next_id,
            store: Some(Arc::new(store)),
            entries: Vec::new(),
        };
        let mut views = Vec::new();
        for restored in restored {
            let metadata = restored.metadata;
            ensure!(
                sessions.alias_available(&metadata.alias),
                "alias de sesión duplicado: {}",
                metadata.alias
            );
            let runner = runner(&metadata.provider, metadata.cwd.clone())?;
            views.push(sessions.attach(
                restored.id,
                metadata,
                runner,
                restored.snapshot,
                Some(restored.journal),
            )?);
        }
        Ok((sessions, views))
    }

    pub fn create(&mut self, alias: &str, runner: Runner) -> Result<Session> {
        ensure!(
            self.store.is_none(),
            "a persistent session requires create_saved"
        );
        let (metadata, runner) = self.prepare(alias, runner)?;
        self.attach(
            self.entries.len() as u64 + 1,
            metadata,
            runner,
            Snapshot::default(),
            None,
        )
    }

    pub async fn create_saved(&mut self, alias: &str, runner: Runner) -> Result<Session> {
        let store = self
            .store
            .as_ref()
            .context("session store is unavailable")?
            .clone();
        let (metadata, runner) = self.prepare(alias, runner)?;
        let saved = metadata.clone();
        let id = self.next_id;
        let next = id.checked_add(1).context("se agotaron los IDs de sesión")?;
        let journal = tokio::task::spawn_blocking(move || store.create(id, saved))
            .await?
            .context("No se pudo guardar la sesión")?;
        self.next_id = next;
        self.attach(id, metadata, runner, Snapshot::default(), Some(journal))
    }

    fn prepare(&self, alias: &str, mut runner: Runner) -> Result<(Metadata, Runner)> {
        runner.validate()?;
        let provider = match &runner {
            Runner::Codex(runner) => Provider::Codex {
                model: runner.model.clone(),
            },
            Runner::Agy(runner) => Provider::Agy {
                model: runner.model.clone(),
            },
            Runner::InteractiveAgy(agy) => Provider::Agy {
                model: agy.runner.model.clone(),
            },
        };
        let alias = alias.trim();
        let alias = if alias.is_empty() {
            self.make_alias(runner.cwd(), &provider)
        } else {
            ensure!(
                self.alias_available(alias),
                "session alias already exists: {alias}"
            );
            alias.to_owned()
        };
        let cwd = runner.cwd().to_path_buf();
        Ok((
            Metadata {
                alias,
                cwd,
                provider,
            },
            runner,
        ))
    }

    fn attach(
        &mut self,
        id: u64,
        metadata: Metadata,
        mut runner: Runner,
        snapshot: Snapshot,
        journal: Option<Journal>,
    ) -> Result<Session> {
        let runtime = tokio::runtime::Handle::try_current()?;
        if let (Some(store), Runner::InteractiveAgy(agy)) = (&self.store, &mut runner) {
            agy.retain_profile(store.agy_profile(id));
        }
        let (commands, inbox) = mpsc::channel(8);
        let (close, close_rx) = watch::channel(false);
        let (state_tx, state) = watch::channel(snapshot);
        let (pending, permission) = watch::channel(None);
        let session = Session {
            id: format!("session-{id}"),
            alias: metadata.alias,
            cwd: metadata.cwd,
            provider: metadata.provider,
            commands,
            close,
            state,
            permission,
        };
        let task = runtime.spawn(control(
            runner,
            inbox,
            close_rx,
            ControllerState(state_tx),
            pending,
            journal,
        ));
        self.entries.push((session.clone(), task));
        Ok(session)
    }

    fn alias_available(&self, alias: &str) -> bool {
        self.entries
            .iter()
            .all(|(session, _)| session.alias() != alias)
    }

    fn make_alias(&self, cwd: &Path, provider: &Provider) -> String {
        let project = cwd
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("proyecto");
        let project: String = project
            .chars()
            .map(|ch| {
                if ch.is_alphanumeric() || matches!(ch, '-' | '_') {
                    ch
                } else {
                    '-'
                }
            })
            .collect();
        let (name, model) = match provider {
            Provider::Codex { model } => ("codex", model),
            Provider::Agy { model } => ("agy", model),
        };
        let mut salt = self.entries.len();
        loop {
            let mut hash = DefaultHasher::new();
            (cwd, name, model, salt).hash(&mut hash);
            let alias = format!("{project}-{name}-{:08x}", hash.finish() as u32);
            if self.alias_available(&alias) {
                return alias;
            }
            salt += 1;
        }
    }

    /// Signal all controllers at once, then wait under a single deadline.
    pub async fn shutdown(self) -> Result<()> {
        self.close_all();
        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        let mut failure = None;
        let mut sessions = self;
        for (session, task) in &mut sessions.entries {
            match timeout_at(deadline, &mut *task).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    failure = Some(anyhow!(
                        "session {} failed to shut down: {error}",
                        session.alias()
                    ));
                }
                Err(_) => {
                    task.abort();
                    failure = Some(anyhow!("session shutdown exceeded its deadline"));
                }
            }
        }
        failure.map_or(Ok(()), Err)
    }

    fn close_all(&self) {
        for (session, _) in &self.entries {
            session.close();
        }
    }
}

impl Drop for Sessions {
    fn drop(&mut self) {
        self.close_all();
    }
}

// Also closes the snapshot if a controller is aborted at the global deadline.
struct ControllerState(watch::Sender<Snapshot>);

impl Drop for ControllerState {
    fn drop(&mut self) {
        self.0.send_modify(|snapshot| {
            if matches!(snapshot.status, Status::Running | Status::Cancelling)
                && let Some(turn) = snapshot.history.last_mut()
            {
                turn.events.push(AgentEvent::TurnFailed {
                    kind: FailureKind::Process,
                    message: "session controller stopped before the turn finished".into(),
                });
            }
            snapshot.status = Status::Closed;
        });
    }
}

async fn control(
    runner: Runner,
    mut inbox: mpsc::Receiver<Command>,
    mut closing: watch::Receiver<bool>,
    controller: ControllerState,
    pending: watch::Sender<Option<Permission>>,
    journal: Option<Journal>,
) {
    let state = &controller.0;
    let mut persistence_failed = false;
    loop {
        let command = tokio::select! {
            biased;
            _ = closing.wait_for(|value| *value) => break,
            command = inbox.recv() => command,
        };
        let Some(command) = command else { break };
        let (prompt, reply) = match command {
            Command::SendTurn { prompt, reply } => (prompt, reply),
            Command::Cancel(reply) => {
                let _ = reply.send(Ok(()));
                continue;
            }
            Command::Delete(reply) => {
                if reply.is_closed() {
                    continue;
                }
                let result = match &journal {
                    Some(journal) => journal.delete().await,
                    None => Err(anyhow!("session is not persisted")),
                };
                let deleted = result.is_ok();
                if deleted {
                    state.send_modify(|snapshot| snapshot.status = Status::Closed);
                }
                let _ = reply.send(result);
                if deleted {
                    break;
                }
                continue;
            }
        };
        if reply.is_closed() {
            continue;
        }
        if persistence_failed {
            let _ = reply.send(Err(CommandError::Persistence));
            continue;
        }
        let (turn_id, expected_id) = {
            let snapshot = state.borrow();
            if let Err(error) = snapshot.check_capacity(&prompt) {
                let _ = reply.send(Err(error));
                continue;
            }
            (
                snapshot.history.len() as u64 + 1,
                snapshot.provider_session_id.clone(),
            )
        };
        if let Some(journal) = &journal
            && !persist(
                journal,
                vec![Record::Turn {
                    id: turn_id,
                    prompt: prompt.clone(),
                }],
            )
            .await
        {
            persistence_failed = true;
            let _ = reply.send(Err(CommandError::Persistence));
            continue;
        }
        state.send_modify(|snapshot| snapshot.start(turn_id, prompt.clone()));
        let _ = reply.send(Ok(turn_id));

        let (cancel, mut cancel_rx) = watch::channel(false);
        let mut turn_bytes = 0;
        let mut terminal = None;
        let mut persisted = 0;
        let mut close_requested = false;
        {
            let turn = runner.turn(
                &prompt,
                expected_id.as_deref(),
                &mut cancel_rx,
                &pending,
                |event| {
                    if terminal_status(&event).is_some() {
                        terminal = Some(event);
                        Ok(())
                    } else {
                        record(state, &mut turn_bytes, event)
                    }
                },
            );
            tokio::pin!(turn);
            let mut writes = interval(Duration::from_millis(40));
            writes.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    _ = &mut turn => break,
                    _ = async { let _ = closing.wait_for(|value| *value).await; }, if !close_requested => {
                        close_requested = true;
                        cancel_turn(state, &cancel);
                    }
                    command = inbox.recv(), if !close_requested => match command {
                        Some(Command::SendTurn { reply, .. }) => {
                            let _ = reply.send(Err(CommandError::Busy));
                        }
                        Some(Command::Cancel(reply)) => {
                            cancel_turn(state, &cancel);
                            let _ = reply.send(Ok(()));
                        }
                        Some(Command::Delete(reply)) => {
                            let _ = reply.send(Err(CommandError::Busy.into()));
                        }
                        None => {
                            close_requested = true;
                            cancel_turn(state, &cancel);
                        }
                    },
                    _ = writes.tick(), if journal.is_some() && !persistence_failed => {
                        if let Some(journal) = &journal
                            && !persist_progress(journal, state, turn_id, &mut persisted, None).await
                        {
                            persistence_failed = true;
                            cancel_turn(state, &cancel);
                        }
                    }
                }
            }
        }
        let mut terminal = terminal.unwrap_or_else(|| AgentEvent::TurnFailed {
            kind: FailureKind::Process,
            message: "provider stopped before emitting a turn result".into(),
        });
        if let Some(journal) = &journal
            && !persistence_failed
            && !persist_progress(journal, state, turn_id, &mut persisted, Some(&terminal)).await
        {
            persistence_failed = true;
        }
        if persistence_failed {
            terminal = AgentEvent::TurnFailed {
                kind: FailureKind::Io,
                message: CommandError::Persistence.to_string(),
            };
        }
        if let Err(error) = record(state, &mut turn_bytes, terminal) {
            tracing::error!(%error, "could not record the terminal event");
        }
        if close_requested {
            break;
        }
    }
}

async fn persist(journal: &Journal, records: Vec<Record>) -> bool {
    if records.is_empty() {
        return true;
    }
    match journal.append(records).await {
        Ok(()) => true,
        Err(error) => {
            tracing::error!(%error, "could not write session journal");
            false
        }
    }
}

async fn persist_progress(
    journal: &Journal,
    state: &watch::Sender<Snapshot>,
    id: u64,
    persisted: &mut usize,
    terminal: Option<&AgentEvent>,
) -> bool {
    let records = {
        let snapshot = state.borrow();
        let Some(turn) = snapshot.history.last() else {
            return false;
        };
        let start = *persisted;
        *persisted = turn.events.len();
        turn.events[start..]
            .iter()
            .chain(terminal)
            .map(|event| {
                let mut event = event.clone();
                if let AgentEvent::TurnFailed { message, .. } = &mut event
                    && let Some(start) = message.find(STDERR_DIAGNOSTIC)
                {
                    message.truncate(start);
                }
                Record::Event { id, event }
            })
            .collect()
    };
    persist(journal, records).await
}

fn cancel_turn(state: &watch::Sender<Snapshot>, cancel: &watch::Sender<bool>) {
    state.send_modify(|snapshot| snapshot.status = Status::Cancelling);
    cancel.send_replace(true);
}

fn record(
    state: &watch::Sender<Snapshot>,
    turn_bytes: &mut usize,
    event: AgentEvent,
) -> Result<()> {
    let mut result = Ok(());
    state.send_modify(|snapshot| result = snapshot.record(turn_bytes, event));
    result
}

fn terminal_status(event: &AgentEvent) -> Option<Status> {
    match event {
        AgentEvent::TurnCompleted { .. } | AgentEvent::TurnCancelled => Some(Status::Idle),
        AgentEvent::TurnFailed { .. } => Some(Status::Error),
        AgentEvent::TurnInterrupted => Some(Status::Interrupted),
        _ => None,
    }
}

impl Snapshot {
    pub(crate) fn check_capacity(&self, prompt: &str) -> Result<(), CommandError> {
        if prompt.len() > MAX_PROMPT_BYTES {
            return Err(CommandError::PromptTooLong);
        }
        if self.bytes + prompt.len() + size_of::<Turn>() + MAX_TURN_EVENTS_BYTES + TERMINAL_RESERVE
            > MAX_HISTORY_BYTES
        {
            return Err(CommandError::HistoryFull);
        }
        Ok(())
    }

    pub(crate) fn start(&mut self, id: u64, prompt: String) {
        self.bytes += prompt.len() + size_of::<Turn>();
        self.status = Status::Running;
        self.history.push(Turn {
            id,
            prompt,
            events: Vec::new(),
        });
    }

    pub(crate) fn record(&mut self, turn_bytes: &mut usize, event: AgentEvent) -> Result<()> {
        let next = terminal_status(&event);
        let text_bytes = match &event {
            AgentEvent::TurnCompleted { final_text } => final_text.len(),
            AgentEvent::TurnFailed { message, .. } => message.len(),
            AgentEvent::TextDelta { message_id, text }
            | AgentEvent::ProgressDelta { message_id, text }
            | AgentEvent::MessageCompleted { message_id, text } => message_id.len() + text.len(),
            AgentEvent::Activity { id, label, .. } => id.len() + label.len(),
            AgentEvent::ModelReported { label } => label.len(),
            AgentEvent::SessionInitialized {
                provider_session_id,
            } => provider_session_id.len(),
            AgentEvent::TurnStarted | AgentEvent::TurnCancelled | AgentEvent::TurnInterrupted => 0,
        };
        let bytes = text_bytes + size_of::<AgentEvent>();
        if next.is_none() {
            ensure!(
                *turn_bytes + bytes <= MAX_TURN_EVENTS_BYTES,
                "turn event history exceeded memory limit"
            );
            *turn_bytes += bytes;
        } else {
            ensure!(
                bytes <= TERMINAL_RESERVE,
                "terminal event exceeded memory limit"
            );
        }
        let turn = self
            .history
            .last_mut()
            .context("turn is missing from session history")?;
        if let AgentEvent::SessionInitialized {
            provider_session_id,
        } = &event
        {
            // A failed resume must not replace the known conversation.
            if self.provider_session_id.is_none() {
                self.provider_session_id = Some(provider_session_id.clone());
            }
        }
        if let Some(status) = next {
            self.status = status;
        }
        self.bytes += bytes;
        turn.events.push(event);
        Ok(())
    }
}
