use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    Configuration,
    Io,
    Timeout,
    Process,
    Protocol,
    Provider,
    Permission,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum AgentEvent {
    TurnStarted,
    SessionInitialized {
        provider_session_id: String,
    },
    TextDelta {
        message_id: String,
        text: String,
    },
    ProgressDelta {
        message_id: String,
        text: String,
    },
    Activity {
        id: String,
        label: String,
        status: ActivityStatus,
    },
    ModelReported {
        label: String,
    },
    MessageCompleted {
        message_id: String,
        text: String,
    },
    TurnCompleted {
        final_text: String,
    },
    TurnFailed {
        kind: FailureKind,
        message: String,
    },
    TurnCancelled,
    TurnInterrupted,
}

#[derive(Debug, Serialize)]
pub struct Event<'a> {
    pub session_id: &'a str,
    pub turn_id: u64,
    #[serde(flatten)]
    pub payload: AgentEvent,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ActivityStatus {
    Running,
    Completed,
    Failed,
}
