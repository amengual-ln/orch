//! The interactive agy transport. One ACP process per turn, resumed by session ID.
use std::{
    env, fs,
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, ChildStdout, Command},
    sync::watch,
};

use crate::{
    agy::Agy,
    events::{ActivityStatus, AgentEvent, FailureKind},
    process::{self, Inactivity, Stop},
    runner::{TurnFailure, TurnResult, validate_cwd},
};

const MAX_FRAME: u64 = 1024 * 1024;
const MAX_TEXT: usize = 4 * 1024 * 1024;
const BUILTIN_SKILL: &str = "antigravity-cli/builtin/skills/agy-customizations/SKILL.md";

pub struct InteractiveAgy {
    pub(crate) runner: Agy,
    profile: Profile,
    workspace_reads: AtomicBool,
}

enum Profile {
    Temporary(tempfile::TempDir),
    Saved(PathBuf),
}

impl Profile {
    fn path(&self) -> &Path {
        match self {
            Self::Temporary(dir) => dir.path(),
            Self::Saved(path) => path,
        }
    }
}

impl InteractiveAgy {
    pub fn new(runner: Agy) -> Result<Self> {
        let state = tempfile::Builder::new()
            .prefix("orch-agy-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        fs::create_dir(state.path().join("antigravity-cli"))?;
        Ok(Self {
            runner,
            profile: Profile::Temporary(state),
            workspace_reads: AtomicBool::new(false),
        })
    }

    pub(crate) fn retain_profile(&mut self, path: PathBuf) {
        self.profile = Profile::Saved(path);
    }

    fn prepare_settings(&self) -> Result<()> {
        if let Profile::Saved(path) = &self.profile {
            private_directory(path)?;
            private_directory(&path.join("antigravity-cli"))?;
        }
        let mut settings = json!({});
        if let Some(home) = env::var_os("HOME") {
            let source = Path::new(&home).join(".gemini/antigravity-cli/settings.json");
            match fs::File::open(source) {
                Ok(file) => {
                    let mut bytes = Vec::new();
                    file.take(MAX_FRAME + 1).read_to_end(&mut bytes)?;
                    ensure!(
                        bytes.len() as u64 <= MAX_FRAME,
                        "agy settings exceeded the read limit"
                    );
                    settings = serde_json::from_slice(&bytes).context("invalid agy settings")?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        let settings = settings
            .as_object_mut()
            .context("agy settings must be a JSON object")?;
        settings.insert("toolPermission".into(), json!("strict"));
        settings.insert("allowNonWorkspaceAccess".into(), json!(false));
        if let Some(rules) = settings
            .get_mut("permissions")
            .and_then(Value::as_object_mut)
        {
            rules.remove("allow");
        }
        let dir = self.profile.path().join("antigravity-cli");
        let mut file = tempfile::NamedTempFile::new_in(&dir)?;
        file.write_all(&serde_json::to_vec(settings)?)?;
        file.persist(dir.join("settings.json"))?;
        Ok(())
    }
}

fn private_directory(path: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let metadata = fs::symlink_metadata(path)?;
            ensure!(
                metadata.is_dir() && metadata.permissions().mode() & 0o077 == 0,
                "el perfil de agy debe ser un directorio privado"
            );
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

#[derive(Clone, Debug)]
pub struct Permission {
    pub description: String,
    pub workspace_read: bool,
    decision: watch::Sender<Option<Decision>>,
}

#[derive(Clone, Copy, Debug)]
enum Decision {
    AllowOnce,
    AllowWorkspace,
    Reject,
}

impl Permission {
    pub(crate) fn is_pending(&self) -> bool {
        self.decision.borrow().is_none()
    }

    pub fn same_request(&self, other: &Self) -> bool {
        self.decision.same_channel(&other.decision)
    }

    pub fn answer(&self, allow: bool) {
        self.decide(if allow {
            Decision::AllowOnce
        } else {
            Decision::Reject
        });
    }

    pub fn allow_workspace(&self) {
        if self.workspace_read {
            self.decide(Decision::AllowWorkspace);
        }
    }

    fn decide(&self, answer: Decision) {
        self.decision.send_if_modified(|decision| {
            if decision.is_some() {
                return false;
            }
            *decision = Some(answer);
            true
        });
    }
}

pub(crate) async fn turn(
    interactive: &InteractiveAgy,
    prompt: &str,
    resume: Option<&str>,
    cancel: &mut watch::Receiver<bool>,
    pending: &watch::Sender<Option<Permission>>,
    mut emit: impl FnMut(AgentEvent) -> Result<()> + Send,
) -> Result<TurnResult> {
    emit(AgentEvent::TurnStarted)?;
    let runner = &interactive.runner;
    let outcome: Result<Option<TurnResult>, TurnFailure> = async {
        let cwd =
            validate_cwd(&runner.cwd).map_err(|e| (FailureKind::Configuration, e.to_string()))?;
        if cwd != runner.cwd {
            return Err((
                FailureKind::Configuration,
                "El directorio de la sesión ahora resuelve a otra ruta".into(),
            ));
        }
        let mut command = Command::new(&runner.executable);
        interactive.prepare_settings().map_err(|e| {
            (
                FailureKind::Configuration,
                format!("agy ACP settings: {e:#}"),
            )
        })?;
        let profile = interactive.profile.path().canonicalize().map_err(|error| {
            (
                FailureKind::Configuration,
                format!("agy ACP profile: {error}"),
            )
        })?;
        let saved_sessions = matches!(interactive.profile, Profile::Saved(_))
            .then(|| profile.parent())
            .flatten();
        command
            .current_dir(&cwd)
            .args(["acp", "--sandbox", "--gemini-dir"])
            .arg(&profile);
        let mut result = None;
        let output = process::interact(
            &mut command,
            runner.timeout,
            cancel,
            async |stdout, stdin, activity| {
                let mut client = Client {
                    stdout: BufReader::new(stdout),
                    stdin,
                    emit: &mut emit,
                    pending,
                    activity,
                    cwd: &cwd,
                    profile: &profile,
                    saved_sessions,
                    workspace_reads: &interactive.workspace_reads,
                    request_id: 0,
                    session_id: String::new(),
                    final_text: String::new(),
                    text_bytes: 0,
                    message: 0,
                    writing_progress: false,
                    denied: None,
                };
                result = Some(
                    client
                        .prompt(&cwd, resume, runner.model.as_deref(), prompt)
                        .await,
                );
                Ok(())
            },
        )
        .await;
        pending.send_replace(None);
        let output = output.map_err(|e| (FailureKind::Process, format!("agy ACP: {e:#}")))?;
        match output.stop {
            Stop::Cancelled => return Ok(None),
            Stop::Timeout => return Err((FailureKind::Timeout, "turn timed out".into())),
            Stop::Io(message) => return Err((FailureKind::Io, message)),
            Stop::Exited => {}
        }
        let (result, denied) = result
            .ok_or_else(|| {
                (
                    FailureKind::Protocol,
                    "agy ACP ended before the turn finished".into(),
                )
            })?
            .map_err(|e| (FailureKind::Protocol, format!("agy ACP: {e:#}")))?;
        if !output.status.success() {
            return Err((
                FailureKind::Process,
                format!("agy ACP exited with {}", output.status),
            ));
        }
        if let Some(reason) = denied {
            return Err((FailureKind::Permission, reason.into()));
        }
        Ok(Some(result))
    }
    .await;
    match outcome {
        Ok(Some(result)) => {
            emit(AgentEvent::TurnCompleted {
                final_text: result.final_text.clone(),
            })?;
            Ok(result)
        }
        Ok(None) => {
            emit(AgentEvent::TurnCancelled)?;
            bail!("turn cancelled")
        }
        Err((kind, message)) => {
            tracing::warn!(failure_kind = ?kind, "agy ACP turn failed");
            emit(AgentEvent::TurnFailed {
                kind,
                message: message.clone(),
            })?;
            bail!(message)
        }
    }
}

struct Client<'a, F> {
    stdout: BufReader<&'a mut ChildStdout>,
    stdin: ChildStdin,
    emit: &'a mut F,
    pending: &'a watch::Sender<Option<Permission>>,
    activity: &'a Inactivity,
    cwd: &'a Path,
    profile: &'a Path,
    saved_sessions: Option<&'a Path>,
    workspace_reads: &'a AtomicBool,
    request_id: u64,
    session_id: String,
    final_text: String,
    text_bytes: usize,
    message: u64,
    writing_progress: bool,
    denied: Option<&'static str>,
}

impl<F: FnMut(AgentEvent) -> Result<()>> Client<'_, F> {
    async fn prompt(
        &mut self,
        cwd: &std::path::Path,
        resume: Option<&str>,
        model: Option<&str>,
        prompt: &str,
    ) -> Result<(TurnResult, Option<&'static str>)> {
        let init = self
            .call(
                "initialize",
                json!({"protocolVersion":1,"clientCapabilities":{}}),
            )
            .await?;
        ensure!(init["protocolVersion"] == 1, "unsupported ACP version");
        let mut params = json!({"cwd":cwd,"mcpServers":[]});
        let method = if let Some(id) = resume {
            self.session_id = id.to_owned();
            params["sessionId"] = json!(id);
            "session/resume"
        } else {
            "session/new"
        };
        let session = self.call(method, params).await?;
        if resume.is_none() {
            self.session_id = bounded(&session["sessionId"], 128)
                .context("missing ACP session ID")?
                .to_owned();
        } else if let Some(id) = session["sessionId"].as_str() {
            ensure!(self.session_id == id, "unexpected ACP session ID");
        }
        (self.emit)(AgentEvent::SessionInitialized {
            provider_session_id: self.session_id.clone(),
        })?;
        // Default lets the provider request permission for edits and commands.
        self.call(
            "session/set_mode",
            json!({"sessionId":self.session_id,"modeId":"default"}),
        )
        .await?;

        let mut settings = session;
        if let Some(model) = model {
            settings = self
                .call(
                    "session/set_config_option",
                    json!({
                        "sessionId":self.session_id,"configId":"model","value":model,
                    }),
                )
                .await?;
        }
        self.report_model(&settings)?;
        let result = self
            .call(
                "session/prompt",
                json!({
                    "sessionId":self.session_id, "prompt":[{"type":"text","text":prompt}],
                }),
            )
            .await?;
        ensure!(
            result["stopReason"] == "end_turn"
                || self.denied.is_some() && result["stopReason"] == "refusal",
            "agy ACP stopped without completing the turn ({})",
            result["stopReason"].as_str().unwrap_or("unknown")
        );
        Ok((
            TurnResult {
                provider_session_id: self.session_id.clone(),
                final_text: std::mem::take(&mut self.final_text),
            },
            self.denied,
        ))
    }

    fn report_model(&mut self, value: &Value) -> Result<()> {
        let Some(config) = value["configOptions"]
            .as_array()
            .and_then(|options| options.iter().find(|option| option["id"] == "model"))
        else {
            return Ok(());
        };
        let current = &config["currentValue"];
        if let Some(id) = bounded(current, 128) {
            let label = config["options"]
                .as_array()
                .and_then(|options| options.iter().find(|option| option["value"] == *current))
                .and_then(|option| bounded(&option["name"], 128))
                .unwrap_or(id);
            (self.emit)(AgentEvent::ModelReported {
                label: label.to_owned(),
            })?;
        }
        Ok(())
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.request_id += 1;
        let id = self.request_id;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        loop {
            let mut bytes = Vec::new();
            (&mut self.stdout)
                .take(MAX_FRAME + 1)
                .read_until(b'\n', &mut bytes)
                .await?;
            ensure!(
                bytes.last() == Some(&b'\n') && bytes.len() as u64 <= MAX_FRAME,
                "agy ACP stream closed or exceeded its frame limit"
            );
            let message: Value = serde_json::from_slice(&bytes).context("invalid ACP frame")?;
            ensure!(message["jsonrpc"] == "2.0", "invalid ACP JSON-RPC version");
            if let Some(method) = message["method"].as_str() {
                let params = &message["params"];
                match method {
                    "session/update" if params["sessionId"].as_str() == Some(&self.session_id) => {
                        self.update(&params["update"])?;
                    }
                    "session/request_permission" if message.get("id").is_some() => {
                        self.permission(&message["id"], params).await?;
                    }
                    _ if message.get("id").is_some() => {
                        self.send(json!({"jsonrpc":"2.0","id":message["id"],"error":{
                            "code":-32601,"message":"Unsupported client method",
                        }}))
                        .await?;
                    }
                    _ => {}
                }
            } else {
                ensure!(message["id"] == id, "unexpected ACP response ID");
                if let Some(result) = message.get("result") {
                    self.activity.refresh();
                    return Ok(result.clone());
                }
                let reason =
                    bounded(&message["error"]["message"], 1024).unwrap_or("invalid response");
                bail!("{method}: {reason}");
            }
        }
    }

    async fn send(&mut self, message: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&message)?;
        bytes.push(b'\n');
        self.stdin.write_all(&bytes).await?;
        Ok(())
    }

    async fn permission(&mut self, id: &Value, params: &Value) -> Result<()> {
        let options = params["options"].as_array();
        let option = |kind: &str| {
            options?
                .iter()
                .find(|option| option["kind"] == kind)
                .and_then(|option| bounded(&option["optionId"], 128))
        };
        let reject = option("reject_once");
        let tool = &params["toolCall"];
        let in_session = params["sessionId"].as_str() == Some(&self.session_id);
        let scope = || read_scope(self.cwd, self.profile, self.saved_sessions, tool);
        let mut access = scope();
        let allow = option("allow_once")
            .filter(|allow| in_session && access != ReadScope::Blocked && Some(*allow) != reject);
        let selected = if access == ReadScope::Builtin
            || access == ReadScope::Workspace && self.workspace_reads.load(Ordering::Relaxed)
        {
            allow.or(reject)
        } else if let (Some(allow), Some(title)) = (allow, bounded(&tool["title"], 1024)) {
            let mut description = title.to_owned();
            for key in ["locations", "rawInput", "content"] {
                if let Some(value) = tool.get(key).filter(|value| !value.is_null()) {
                    description.push('\n');
                    description.push_str(&value.to_string());
                }
            }
            if description.len() <= 16 * 1024 {
                let (decision, mut response) = watch::channel(None);
                self.activity.pause();
                self.pending.send_replace(Some(Permission {
                    description,
                    workspace_read: access == ReadScope::Workspace,
                    decision,
                }));
                let response = *response.wait_for(Option::is_some).await?;
                self.activity.refresh();
                self.pending.send_replace(None);
                access = scope();
                match response {
                    Some(Decision::AllowOnce) if access != ReadScope::Blocked => Some(allow),
                    Some(Decision::AllowWorkspace) if access == ReadScope::Workspace => {
                        self.workspace_reads.store(true, Ordering::Relaxed);
                        Some(allow)
                    }
                    _ => reject,
                }
            } else {
                reject
            }
        } else {
            reject
        };
        if selected.is_none() || selected == reject {
            self.denied = Some(if access == ReadScope::Blocked {
                "Lectura de agy denegada: ruta fuera del proyecto o sin verificar"
            } else {
                "Se rechazó una solicitud de permiso de agy"
            });
        }
        let outcome = selected.map_or_else(
            || json!({"outcome":"cancelled"}),
            |option| json!({"outcome":"selected","optionId":option}),
        );
        self.send(json!({"jsonrpc":"2.0","id":id,"result":{"outcome":outcome}}))
            .await
    }

    fn update(&mut self, update: &Value) -> Result<()> {
        match update["sessionUpdate"].as_str() {
            Some(kind @ ("agent_message_chunk" | "agent_thought_chunk"))
                if update["content"]["type"] == "text" =>
            {
                if let Some(text) = update["content"]["text"]
                    .as_str()
                    .filter(|text| !text.is_empty())
                {
                    self.text_bytes += text.len();
                    ensure!(
                        self.text_bytes <= MAX_TEXT,
                        "agy ACP text exceeded memory limit"
                    );
                    let progress = kind == "agent_thought_chunk";
                    if self.writing_progress != progress {
                        self.message += 1;
                        self.writing_progress = progress;
                    }
                    let message_id = self.message.to_string();
                    let event = if progress {
                        AgentEvent::ProgressDelta {
                            message_id,
                            text: text.to_owned(),
                        }
                    } else {
                        self.final_text.push_str(text);
                        AgentEvent::TextDelta {
                            message_id,
                            text: text.to_owned(),
                        }
                    };
                    (self.emit)(event)?;
                    self.activity.refresh();
                }
            }
            Some("tool_call" | "tool_call_update") => {
                let Some(id) = bounded(&update["toolCallId"], 128) else {
                    return Ok(());
                };
                let status = match update["status"].as_str() {
                    Some("completed") => ActivityStatus::Completed,
                    Some("failed") => ActivityStatus::Failed,
                    Some("pending" | "in_progress") => ActivityStatus::Running,
                    _ => return Ok(()),
                };
                self.message += 1;
                let label = bounded(&update["title"], 1024).unwrap_or_default();
                (self.emit)(AgentEvent::Activity {
                    id: id.to_owned(),
                    label: label.to_owned(),
                    status,
                })?;
                self.activity.refresh();
            }
            Some("config_option_update") => self.report_model(update)?,
            _ => {}
        }
        Ok(())
    }
}

fn bounded(value: &Value, limit: usize) -> Option<&str> {
    value
        .as_str()
        .filter(|value| !value.trim().is_empty() && value.len() <= limit)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadScope {
    Workspace,
    Builtin,
    Other,
    Blocked,
}

fn read_scope(
    cwd: &Path,
    profile: &Path,
    saved_sessions: Option<&Path>,
    tool: &Value,
) -> ReadScope {
    let native = tool["name"] == "read_file";
    if !native && !matches!(tool["kind"].as_str(), Some("read" | "search")) {
        return ReadScope::Other;
    }
    let resolve =
        |value: &Value| -> Option<PathBuf> { cwd.join(bounded(value, 4096)?).canonicalize().ok() };
    let locations = tool["locations"].as_array();
    if native && let Some(raw_path) = tool["rawInput"].get("Path") {
        let Some(path) = resolve(raw_path) else {
            return ReadScope::Blocked;
        };
        let consistent = locations.is_some_and(|locations| {
            locations.len() == 1 && resolve(&locations[0]["path"]).as_ref() == Some(&path)
        });
        if !consistent {
            return ReadScope::Blocked;
        }
        if tool["kind"] == "read" && path.is_file() {
            if path == profile.join(BUILTIN_SKILL)
                && raw_path
                    .as_str()
                    .is_some_and(|value| Path::new(value) == path)
            {
                return ReadScope::Builtin;
            }
            if path.starts_with(cwd) {
                return if saved_sessions.is_some_and(|directory| path.starts_with(directory)) {
                    ReadScope::Other
                } else {
                    ReadScope::Workspace
                };
            }
        }
    }
    if locations.is_some_and(|locations| {
        !locations.is_empty()
            && locations.iter().all(|location| {
                resolve(&location["path"]).is_some_and(|path| path.starts_with(cwd))
            })
    }) {
        ReadScope::Other
    } else {
        ReadScope::Blocked
    }
}
