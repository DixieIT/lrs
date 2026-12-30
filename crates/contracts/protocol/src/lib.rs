//! Pure data structures exchanged between the runtime and its frontends.
//!
//! This crate knows nothing about transports, storage, or the SDK. Everything
//! here is serializable: in-memory for a desktop host, JSON/SSE for a TUI host.
//!
//! The contract is a compile-time law: every type denies unknown fields, no
//! field has a serde default, identifiers are newtypes and closed sets are
//! enums. `serde_json::Value` appears only where data is genuinely dynamic:
//! model-produced tool arguments and JSON Schemas.

use serde::{Deserialize, Serialize};

/// Declares a string identifier newtype. It serializes as the bare string.
macro_rules! string_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn new(id: impl Into<String>) -> Self {
                Self(id.into())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl std::borrow::Borrow<str> for $name {
            fn borrow(&self) -> &str {
                &self.0
            }
        }

        impl From<String> for $name {
            fn from(id: String) -> Self {
                Self(id)
            }
        }

        impl From<&str> for $name {
            fn from(id: &str) -> Self {
                Self(id.to_string())
            }
        }
    };
}

string_id! {
    /// A conversation. Stable across turns and process restarts.
    SessionId
}
string_id! {
    /// One running turn, as returned by `RunResponse` and the job events.
    JobId
}
string_id! {
    /// A tool call the model requested. For `Role::Tool` messages it is also
    /// the id of the call the message answers.
    ToolCallId
}

// ---------------------------------------------------------------------------
// Closed sets
// ---------------------------------------------------------------------------

/// Reasoning effort requested for a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    Off,
    Low,
    Medium,
    High,
    Max,
}

impl Effort {
    pub fn as_str(self) -> &'static str {
        match self {
            Effort::Off => "off",
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Max => "max",
        }
    }
}

impl std::fmt::Display for Effort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether a plugin or extension is switched on in the configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegistryState {
    Active,
    Disabled,
}

impl RegistryState {
    pub fn as_str(self) -> &'static str {
        match self {
            RegistryState::Active => "active",
            RegistryState::Disabled => "disabled",
        }
    }
}

impl std::fmt::Display for RegistryState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Which registry list an entry belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegistryKind {
    Plugin,
    Extension,
}

// ---------------------------------------------------------------------------
// Runs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunRequest {
    /// `None` starts a new conversation.
    pub session_id: Option<SessionId>,
    pub cwd: String,
    pub text: String,
    /// Model override for this turn. `None` uses the active gateway default.
    pub model: Option<String>,
    /// Effort override for this turn. `None` keeps the provider default.
    pub effort: Option<Effort>,
    /// Images attached to the prompt, already encoded by the frontend.
    pub images: Vec<ImagePart>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImagePart {
    pub media_type: String,
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunResponse {
    pub session_id: SessionId,
    pub job_id: JobId,
}

// ---------------------------------------------------------------------------
// Event stream
// ---------------------------------------------------------------------------

/// One item of the stream a frontend consumes while a job runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Event {
    TextDelta { text: String },
    Thinking { text: String },
    ToolCallStart { id: ToolCallId, name: String, args: serde_json::Value },
    ToolCallEnd { id: ToolCallId, output: String, failed: bool },
    WidgetUpdated { widget: WidgetRow },
    JobFinished { session_id: SessionId, job_id: JobId },
    JobFailed { session_id: SessionId, job_id: JobId, error: String },
    /// The tool call that is waiting for approval.
    ApprovalRequired { id: ToolCallId, description: String },
    /// A steer typed mid-turn reached the running job's queue.
    Steered { text: String },
    /// A message the turn added to the conversation, exactly as the model
    /// sees it: an assistant reply or tool request, a tool result, a steer.
    /// The runtime persists these, so the next turn starts from the whole
    /// trajectory instead of the final text alone.
    MessageAdded { message: SessionMessage },
    Usage { input_tokens: u64, output_tokens: u64, context_limit: u64 },
    Heartbeat,
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionRow {
    pub id: SessionId,
    pub cwd: String,
    /// From the first user message; `None` until there is one.
    pub title: Option<String>,
    /// Milliseconds since the Unix epoch.
    pub created_at: i64,
    pub updated_at: i64,
    pub message_count: u64,
}

/// One message of a conversation. For `Role::Tool`, `id` is the id of the
/// tool call this message answers. It stays a `String` because it is empty
/// for every other role.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionMessage {
    pub id: String,
    pub role: Role,
    pub content: String,
    pub created_at: i64,
    /// Calls the assistant requested in this message; empty otherwise.
    pub tool_calls: Vec<ToolCall>,
}

/// A tool call as the model requested it. `arguments` is the raw JSON text
/// the model produced, kept verbatim so a provider receives exactly its own
/// call back on the next request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCall {
    pub id: ToolCallId,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
    System,
    Tool,
}

// ---------------------------------------------------------------------------
// Commands and widgets
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema for the command's arguments, when it takes any.
    pub args_schema: Option<serde_json::Value>,
    /// Subcommand names, for menus that open on a space.
    pub subcommands: Vec<String>,
    /// Plugin that owns this command. `None` for a built-in.
    pub owner: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandResult {
    pub text: String,
    pub session_id: Option<SessionId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WidgetRow {
    pub session_id: SessionId,
    pub id: String,
    pub title: String,
    pub body: String,
}

// ---------------------------------------------------------------------------
// Host-facing snapshots (shared by runtime and frontends)
// ---------------------------------------------------------------------------

/// Capabilities reported at startup, used for the opening banner and gauges.
/// `Default` is the "nothing known" value a frontend shows when the backend
/// reports no health at all.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Health {
    /// Empty when no default model is set.
    pub model: String,
    /// 0 when the provider does not say.
    pub context_limit: u64,
    pub tools: Vec<String>,
    pub plugins: Vec<String>,
    pub extensions: Vec<String>,
    pub skills: Vec<String>,
    /// How tools are offered to the model: `ptc` (code mode) or `native`.
    /// `None` when the backend does not say.
    pub executor: Option<String>,
}

/// One provider entry. Never carries a credential.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    pub name: String,
    /// `None` for a provider that signs in without an API key.
    pub api_key_env: Option<String>,
    pub base_url: String,
    pub connected: bool,
    pub models: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelList {
    pub models: Vec<String>,
    /// Empty when no default model is set.
    pub current: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSet {
    pub model: String,
    pub missing_key_env: Option<String>,
    /// 0 when the provider does not say.
    pub context_limit: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistryEntry {
    pub name: String,
    pub path: String,
    pub state: RegistryState,
    pub live: bool,
}

/// `Default` is the empty list shown before the first fetch.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistrySnapshot {
    pub plugins: Vec<RegistryEntry>,
    pub extensions: Vec<RegistryEntry>,
    pub error: Option<String>,
}

/// `POST /registry`: what a plugin or extension change reports back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistrySet {
    pub message: String,
    pub name: String,
    pub state: RegistryState,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_round_trip_as_tagged_json() {
        let e = Event::ToolCallStart {
            id: "c1".into(),
            name: "read_file".into(),
            args: serde_json::json!({"path": "src/main.rs"}),
        };
        let json = serde_json::to_string(&e).unwrap();
        assert!(json.contains("\"type\":\"tool_call_start\""), "{json}");
        assert_eq!(serde_json::from_str::<Event>(&json).unwrap(), e);
    }

    #[test]
    fn effort_round_trips_as_snake_case() {
        let json = serde_json::to_string(&Effort::High).unwrap();
        assert_eq!(json, "\"high\"");
        assert_eq!(serde_json::from_str::<Effort>(&json).unwrap(), Effort::High);
        assert_eq!(Effort::High.to_string(), "high");
        assert!(serde_json::from_str::<Effort>("\"\"").is_err(), "empty is not an effort");
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let extra = r#"{"session_id":"s","job_id":"j","extra":1}"#;
        assert!(serde_json::from_str::<RunResponse>(extra).is_err());
        let extra_event = r#"{"type":"text_delta","text":"x","extra":1}"#;
        assert!(serde_json::from_str::<Event>(extra_event).is_err());
        let missing = r#"{"session_id":"s"}"#;
        assert!(serde_json::from_str::<RunResponse>(missing).is_err(), "no field may default");
    }
}
