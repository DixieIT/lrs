//! The only place where the core declares what it expects from external
//! packages. Everything in `packages/` depends on this crate and on
//! `protocol` alone — never on another package.

mod capability;
mod command;
mod ports;
mod error;
mod gateway;
mod http;
mod mcp;
mod plugin;
mod runner;
mod session;
mod sinks;
mod skill;
mod tool;

pub use capability::Capability;
pub use command::{CommandContext, SlashCommandHandler};
pub use ports::{
    DefaultModel, PermissionCheck, Scope, SystemPrompt, ToolExecutor, ToolPresentation, Tools,
};
pub use error::Error;
pub use gateway::{Chunk, ChunkStream, ModelGateway, ModelInfo, ProviderInfo};
pub use http::{HttpClient, HttpMethod, HttpRequest, HttpResponse};
pub use mcp::McpProvider;
pub use plugin::{
    Config, Contribution, Ctx, Disposer, EffectStore, FunctionPlugin, InjectCtx,
    PluginForm, PluginManifest, RegistrationDecl, RegistrationHandle, ResolverManifest,
    Service,
};
pub use runner::{AgentRunner, TurnContext, TurnControl};
pub use session::SessionStore;
pub use sinks::{ConfigStore, EventSink, FsPort, SecretVault, WidgetSink};
pub use skill::{SkillDescriptor, SkillProvider};
pub use tool::{Tool, ToolContext, ToolOutput};

/// Canonical service keys. Runtime and packages must use these instead of
/// inline strings when resolving a registered service.
pub mod service_keys {
    pub const TOOL_PRESENTATION: &str = "agent-tool-presentation";
    pub const DEFAULT_MODEL: &str = "agent-default-model";
    pub const SYSTEM_PROMPT: &str = "system-prompt";
    pub const SCOPE: &str = "scope";
    pub const SESSION: &str = "session";
    pub const NATIVE_EXECUTOR: &str = "native";
    pub const PTC_EXECUTOR: &str = "ptc";
    pub const TOOLS: &str = "tools";
    pub const TOOL_PERMISSION: &str = "tool-permission";
    pub const REACT_RUNNER: &str = "react";
    pub const SECRET_VAULT: &str = "secrets";
    pub const CONFIG_STORE: &str = "config";
    pub const HTTP_CLIENT: &str = "http";
}

pub use service_keys::{
    DEFAULT_MODEL, NATIVE_EXECUTOR, PTC_EXECUTOR, REACT_RUNNER, SCOPE, SESSION,
    CONFIG_STORE, HTTP_CLIENT, SECRET_VAULT, SYSTEM_PROMPT, TOOLS, TOOL_PERMISSION, TOOL_PRESENTATION,
};

pub type Result<T> = std::result::Result<T, Error>;

/// The future every async port returns. Boxed by hand (no macro) so ports stay
/// dyn-compatible and their signatures read as plain Rust. Implement with
/// `Box::pin(async move { .. })`.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// A boxed stream of items, the async counterpart of an iterator.
pub type BoxStream<'a, T> = std::pin::Pin<Box<dyn futures_core::Stream<Item = T> + Send + 'a>>;
