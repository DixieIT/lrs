//! Resolves providers, validates credentials and streams model chunks.

use crate::{BoxFuture, BoxStream, Result};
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
    /// The variable its API key is known by; `None` when it signs in without one.
    pub api_key_env: Option<String>,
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
}

/// The chunks of one model response. Owns everything it needs (`'static`), so
/// it can outlive the call that opened it; dropping it cancels the request.
pub type ChunkStream = BoxStream<'static, Result<Chunk>>;

pub trait ModelGateway: Send + Sync {
    /// Stable registration id, used by undo and by select_gateway().
    fn id(&self) -> &str;
    fn providers(&self) -> BoxFuture<'_, Result<Vec<ProviderInfo>>>;
    fn models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>>>;
    /// Validate credentials against the provider before storing them. The
    /// gateway is shared (`Arc`), so it keeps credentials behind interior
    /// mutability.
    fn connect<'a>(&'a self, provider: &'a str, key: Option<&'a str>) -> BoxFuture<'a, Result<()>>;
    fn default_model(&self) -> Option<String>;

    /// The model's context window in tokens, 0 when the provider does not say.
    fn context_limit(&self, _model: &str) -> u64 { 0 }

    /// Open one model response. Resolves once the request is accepted; the
    /// chunks then arrive on the returned stream.
    fn stream<'a>(
        &'a self,
        model: &'a str,
        messages: &'a [SessionMessage],
        tools: &'a [serde_json::Value],
    ) -> BoxFuture<'a, Result<ChunkStream>>;
}
