//! Resolves providers, validates credentials and streams model chunks.

use crate::{Error, Result};
use protocol::{SessionMessage, ToolCallId};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderInfo {
    pub id: String,
    pub name: String,
    pub base_url: String,
    /// Never carries an API key.
    pub configured: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelInfo {
    pub id: String,
    pub provider: String,
    pub context_limit: u64,
}

/// One chunk of an LLM response.
#[derive(Debug, Clone, PartialEq)]
pub enum Chunk {
    TextDelta(String),
    Thinking(String),
    ToolCallChunk {
        id: ToolCallId,
        name: Option<String>,
        arguments_delta: String,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
    },
    Done,
    /// Nothing has arrived yet. A stream that can wait a long time for its next
    /// chunk (the model is still reading the prompt) yields this every so often,
    /// so the consumer can look at its cancel flag instead of being stuck in the
    /// read. It carries no content.
    Idle,
}

/// Minimal stream abstraction: synchronous iterator of chunks. Component
/// adapters may implement it over HTTP/SSE; the core only pulls from it.
pub type Stream = Box<dyn Iterator<Item = Result<Chunk>> + Send>;

pub trait ModelGateway: Send + Sync {
    /// Stable registration id, used by undo and by select_gateway().
    fn id(&self) -> &str;
    fn providers(&self) -> Result<Vec<ProviderInfo>>;
    fn models(&self) -> Result<Vec<ModelInfo>>;
    /// Validate credentials against the provider before storing them.
    fn connect(&mut self, provider: &str, key: &str) -> Result<()>;

    /// Connection through a shared handle. Hosts that hold the gateway in an
    /// `Arc` override this with interior mutability; the default delegates to
    /// `connect` only for exclusive owners.
    fn connect_shared(&self, provider: &str, key: &str) -> Result<()> {
        Err(Error::Unavailable(format!(
            "shared connect unavailable for {provider}: {key_len} bytes",
            key_len = key.len()
        )))
    }
    fn default_model(&self) -> Option<String>;

    /// The model's context window in tokens, 0 when the provider does not say.
    fn context_limit(&self, _model: &str) -> u64 { 0 }

    fn stream(
        &self,
        model: &str,
        messages: &[SessionMessage],
        tools: &[serde_json::Value],
    ) -> Result<Stream>;
}
