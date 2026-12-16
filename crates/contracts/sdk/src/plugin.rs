//! Plugin topology, resolver manifest and registration-as-effect.
//!
//! A package exports one form: a `FunctionPlugin`. Its `manifest()` is the
//! single source of truth for what it is, what it contributes and what
//! services it injects. Lifecycle (activation, disposal, forks) is the
//! runtime's job.

use crate::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::any::Any;
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Resolver manifest — the single source of truth for what a package exposes.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RegistrationDecl {
    Service { name: String },
    Tool { name: String },
    Command { name: String },
    Mcp { name: String },
    Skill { name: String },
    Widget { id: String },
    Capability { name: String },
    Hook { event: String },
    Gateway { name: String },
    Runner { name: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolverManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    /// Every contribution this package may make. Undeclared effects are rejected.
    pub registrations: Vec<RegistrationDecl>,
    /// Config schema (JSON Schema). Validated before `apply`; failure = Failed.
    pub config_schema: Option<Value>,
    /// Service keys (`sdk::service_keys`) this plugin reads with `ctx.get`.
    /// The runtime applies the plugin only once all of them are available.
    pub inject: Vec<String>,
}

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Config(pub Value);

impl Config {
    pub fn new(value: Value) -> Self { Self(value) }
    pub fn get(&self, key: &str) -> Option<&Value> { self.0.get(key) }
}

// ---------------------------------------------------------------------------
// Ctx: effects, hooks, global lookup.
// ---------------------------------------------------------------------------

pub struct RegistrationHandle {
    undo: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl RegistrationHandle {
    pub fn new(undo: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self { undo: Some(Box::new(undo)) }
    }
}

impl Drop for RegistrationHandle {
    fn drop(&mut self) {
        if let Some(undo) = self.undo.take() { undo(); }
    }
}

#[derive(Default)]
pub struct Disposer {
    handles: Vec<RegistrationHandle>,
}

impl Disposer {
    pub fn push(&mut self, handle: RegistrationHandle) { self.handles.push(handle); }
    pub fn add(&mut self, handles: impl IntoIterator<Item = RegistrationHandle>) {
        self.handles.extend(handles);
    }
}

/// Callback of a `ctx.on` / hook subscription.
pub type HookHandler = Box<dyn Fn(&dyn Any) + Send + Sync>;

/// Contributions are effects, never direct struct mutation.
pub enum Contribution {
    Service { name: String, service: Arc<dyn Any + Send + Sync> },
    Tool { tool: Box<dyn crate::Tool> },
    Command { handler: Box<dyn crate::SlashCommandHandler> },
    Widget { widget: protocol::WidgetRow },
    Capability { capability: Box<dyn crate::Capability> },
    Mcp { provider: Box<dyn crate::McpProvider> },
    Skill { provider: Box<dyn crate::SkillProvider> },
    Hook { event: &'static str, handler: HookHandler },
    Gateway { gateway: Box<dyn crate::ModelGateway> },
    Runner { runner: Box<dyn crate::AgentRunner> },
}

pub trait EffectStore: Send + Sync {
    fn apply(&self, plugin_id: &str, contribution: Contribution) -> Result<RegistrationHandle>;
    fn subscribe(
        &self,
        plugin_id: &str,
        event: &'static str,
        handler: HookHandler,
    ) -> Result<RegistrationHandle>;
}

pub trait Ctx: Send + Sync {
    fn effect(&mut self, contribution: Contribution) -> Result<RegistrationHandle>;
    fn on(&mut self, event: &'static str, handler: HookHandler)
        -> Result<RegistrationHandle>;
    fn get(&self, name: &str) -> Option<Arc<dyn Any + Send + Sync>>;
}

/// Manifest in code, apply in code. The runtime owns every instance's
/// `Disposer`; dropping it undoes the instance's contributions.
pub trait FunctionPlugin: Send + Sync {
    /// Called on registration and again on every activation. Must be pure.
    fn manifest(&self) -> ResolverManifest;
    /// Contribute through `ctx`. When this runs, `ctx.get(k)` is `Some` for
    /// every `k` in `manifest().inject`.
    fn apply(&self, config: &Config, ctx: &mut dyn Ctx) -> Result<Disposer>;
}
