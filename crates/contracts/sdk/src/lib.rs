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
mod service;
mod session;
mod sinks;
mod skill;
mod tool;

pub use capability::Capability;
pub use command::{CommandContext, SlashCommandHandler};
pub use ports::{PermissionCheck, Scope, SystemPrompt, ToolExecutor, ToolPresentation};
pub use error::Error;
pub use gateway::{Chunk, ChunkStream, ModelGateway, ModelInfo, ProviderInfo};
pub use http::{HttpClient, HttpMethod, HttpRequest, HttpResponse};
pub use mcp::McpProvider;
pub use plugin::{
    Config, Contribution, Ctx, Disposer, FunctionPlugin, RegistrationDecl,
    RegistrationHandle, ResolverManifest,
};
pub use runner::{AgentRunner, TurnContext, TurnControl};
pub use service::{Service, ServiceKey};
pub use session::SessionStore;
pub use sinks::{ConfigStore, EventSink, FsPort, SecretVault, WidgetSink};
pub use skill::{SkillDescriptor, SkillProvider};
pub use tool::{Tool, ToolContext, ToolOutput};

/// Canonical service keys. Each fixes the type stored under its name, so a
/// provider and a consumer cannot disagree on it.
pub mod service_keys {
    use crate::{
        ConfigStore, HttpClient, PermissionCheck, SecretVault, ServiceKey, SystemPrompt,
        ToolExecutor, ToolPresentation,
    };

    pub static TOOL_PRESENTATION: ServiceKey<dyn ToolPresentation> = ServiceKey::new("agent-tool-presentation");
    pub static SYSTEM_PROMPT: ServiceKey<dyn SystemPrompt> = ServiceKey::new("system-prompt");
    pub static NATIVE_EXECUTOR: ServiceKey<dyn ToolExecutor> = ServiceKey::new("native");
    pub static PTC_EXECUTOR: ServiceKey<dyn ToolExecutor> = ServiceKey::new("ptc");
    pub static TOOL_PERMISSION: ServiceKey<PermissionCheck> = ServiceKey::new("tool-permission");
    pub static SECRET_VAULT: ServiceKey<dyn SecretVault> = ServiceKey::new("secrets");
    pub static CONFIG_STORE: ServiceKey<dyn ConfigStore> = ServiceKey::new("config");
    pub static HTTP_CLIENT: ServiceKey<dyn HttpClient> = ServiceKey::new("http");
}

pub use service_keys::{
    CONFIG_STORE, HTTP_CLIENT, NATIVE_EXECUTOR, PTC_EXECUTOR, SECRET_VAULT, SYSTEM_PROMPT,
    TOOL_PERMISSION, TOOL_PRESENTATION,
};

/// Id of the bundled ReAct runner (a runner id, not a service).
pub const REACT_RUNNER: &str = "react";

pub type Result<T> = std::result::Result<T, Error>;

/// The future every async port returns. Boxed by hand (no macro) so ports stay
/// dyn-compatible and their signatures read as plain Rust. Implement with
/// `Box::pin(async move { .. })`.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// A boxed stream of items, the async counterpart of an iterator.
pub type BoxStream<'a, T> = std::pin::Pin<Box<dyn futures_core::Stream<Item = T> + Send + 'a>>;
