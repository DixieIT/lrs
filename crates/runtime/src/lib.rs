//! Pure orchestration. Knows nothing about TUI, HTTP, or storage backends.

mod command_bus;
mod context;
mod job_manager;
mod lifecycle;
mod locks;
mod registry;
mod widget_bus;

pub use command_bus::CommandBus;
pub use context::{ContextCommand, CONTEXT_COMMAND};
pub use job_manager::{JobHandle, JobManager, RunStream, TurnPreview};
pub use lifecycle::{InstanceId, InstanceState, InstanceStatus};
pub use registry::{LoaderCtx, Registry};
pub use widget_bus::WidgetBus;

use lifecycle::Lifecycle;
use sdk::{Config, ConfigStore, FsPort, FunctionPlugin, ResolverManifest, Result, SecretVault, SessionStore};
use std::sync::Arc;

pub struct Runtime {
    pub registry: Arc<Registry>,
    pub sessions: Arc<dyn SessionStore>,
    pub jobs: Arc<JobManager>,
    pub commands: Arc<CommandBus>,
    pub widgets: Arc<WidgetBus>,
    lifecycle: Lifecycle,
}

impl Runtime {
    pub fn builder() -> RuntimeBuilder {
        RuntimeBuilder::default()
    }

    /// Assemble a runtime from already-registered parts. Used by composition
    /// roots that need to inject a custom registry (tests, embedded hosts).
    #[doc(hidden)]
    pub fn from_parts(
        registry: Arc<Registry>,
        sessions: Arc<dyn SessionStore>,
        jobs: Arc<JobManager>,
        commands: Arc<CommandBus>,
        widgets: Arc<WidgetBus>,
    ) -> Self {
        let lifecycle = Lifecycle::new(registry.clone());
        Self { registry, sessions, jobs, commands, widgets, lifecycle }
    }

    pub fn plugin_manifests(&self) -> Vec<ResolverManifest> {
        self.registry.manifests()
    }

    /// Apply another instance of a registered plugin, with its own config.
    pub fn fork(&mut self, plugin_id: &str, config: Config) -> Result<InstanceId> {
        let id = self.lifecycle.fork(plugin_id, config)?;
        self.lifecycle.reconcile();
        Ok(id)
    }

    /// Undo an instance's registrations; instances that depended on them go Pending.
    pub fn dispose(&mut self, id: &InstanceId) -> Result<()> {
        self.lifecycle.remove(*id)?;
        self.lifecycle.reconcile();
        Ok(())
    }

    /// Dispose every instance, then re-apply all of them with `config`, in
    /// dependency order. Every instance takes `config`; forks lose their own.
    pub fn reload(&mut self, config: &Config) {
        self.lifecycle.reset(config);
    }

    pub fn instances(&self) -> Vec<InstanceStatus> {
        self.lifecycle.statuses()
    }

    /// Instances that wait on each other, one group per cycle.
    pub fn cycles(&self) -> Vec<Vec<InstanceId>> {
        self.lifecycle.cycles()
    }
}

#[derive(Default)]
pub struct RuntimeBuilder {
    plugins: Vec<(Arc<dyn FunctionPlugin>, Config)>,
    sessions: Option<Arc<dyn SessionStore>>,
    dependencies: Vec<(String, Arc<dyn std::any::Any + Send + Sync>)>,
    vault: Option<Arc<dyn SecretVault>>,
    config: Option<Arc<dyn ConfigStore>>,
    fs: Option<Arc<dyn FsPort>>,
    executor: Option<String>,
}

impl RuntimeBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// A plugin instance with the default (empty) config.
    pub fn with_plugin(self, plugin: Arc<dyn FunctionPlugin>) -> Self {
        self.with_plugin_config(plugin, Config::default())
    }

    /// A plugin instance with its own config. Repeat it for several instances.
    pub fn with_plugin_config(mut self, plugin: Arc<dyn FunctionPlugin>, config: Config) -> Self {
        self.plugins.push((plugin, config));
        self
    }

    /// Session storage is a port: the composition root supplies the concrete
    /// implementation from `crates/core/session`.
    pub fn with_sessions(mut self, sessions: Arc<dyn SessionStore>) -> Self {
        self.sessions = Some(sessions);
        self
    }

    /// Inject a host dependency (e.g. `SecretVault`, `ConfigStore`) into every
    /// package through `ctx.get(name)`.
    pub fn with_secret_vault(mut self, vault: Arc<dyn SecretVault>) -> Self {
        self.vault = Some(vault);
        self
    }

    pub fn with_config_store(mut self, config: Arc<dyn ConfigStore>) -> Self {
        self.config = Some(config);
        self
    }

    /// The filesystem port tools reach through `ToolContext::fs`. Without one,
    /// every filesystem access is denied.
    pub fn with_fs(mut self, fs: Arc<dyn FsPort>) -> Self {
        self.fs = Some(fs);
        self
    }

    /// Service key of the tool executor turns use (`sdk::NATIVE_EXECUTOR` by
    /// default). Checked against the registered executors in `build`.
    pub fn with_executor(mut self, key: impl Into<String>) -> Self {
        self.executor = Some(key.into());
        self
    }

    pub fn with_dependency(
        mut self,
        name: impl Into<String>,
        value: Arc<dyn std::any::Any + Send + Sync>,
    ) -> Self {
        self.dependencies.push((name.into(), value));
        self
    }

    /// Plugin instances are reconciled once here: providers activate first,
    /// and plugins whose config or injections fail are reported, not fatal.
    pub fn build(mut self) -> Result<Runtime> {
        let registry = Arc::new(Registry::default());
        for (name, value) in self.dependencies {
            registry.provide(name, value);
        }
        if let Some(v) = self.vault { registry.set_vault(v); }
        if let Some(c) = self.config { registry.set_config(c); }
        let widgets = Arc::new(WidgetBus::default());
        let sessions = self.sessions.ok_or_else(|| sdk::Error::Unavailable(
            "no SessionStore supplied to RuntimeBuilder".into()
        ))?;
        let jobs = Arc::new(match self.fs.take() {
            Some(fs) => JobManager::with_fs(registry.clone(), sessions.clone(), fs),
            None => JobManager::new(registry.clone(), sessions.clone()),
        });

        let commands = Arc::new(
            CommandBus::new(registry.clone()).with_builtin(Arc::new(ContextCommand::new(jobs.clone()))),
        );

        let mut lifecycle = Lifecycle::new(registry.clone());
        for (plugin, config) in std::mem::take(&mut self.plugins) {
            lifecycle.add(plugin, config);
        }
        lifecycle.reconcile();
        if let Some(key) = self.executor.take() {
            jobs.select_executor(&key)?;
        }

        Ok(Runtime { registry, sessions, jobs, commands, widgets, lifecycle })
    }
}

pub use sdk::Error as RuntimeError;
