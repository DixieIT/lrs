//! Pure orchestration. Knows nothing about TUI, HTTP, or storage backends.

mod command_bus;
mod context;
mod job_manager;
mod lifecycle;
mod registry;
mod widget_bus;

pub use command_bus::CommandBus;
pub use context::{ContextCommand, CONTEXT_COMMAND};
pub use job_manager::{JobHandle, JobManager, RunStream, TurnPreview};
pub use lifecycle::{InstanceId, InstanceState, InstanceStatus};
pub use registry::{LoaderCtx, Registry};
pub use widget_bus::WidgetBus;

use lifecycle::Lifecycle;
use sdk::{Config, FsPort, FunctionPlugin, ResolverManifest, Result, Service, SessionStore};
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

    /// Dispose every instance (dependents first), then re-apply each with its
    /// own config, in dependency order.
    pub fn reload(&mut self) {
        self.lifecycle.reset();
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
    services: Vec<Service>,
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

    /// A host service, visible to every plugin under its key (e.g.
    /// `Service::new(&sdk::SECRET_VAULT, vault)`). Plugins that list the key in
    /// `inject` wait for it.
    pub fn with_service(mut self, service: Service) -> Self {
        self.services.push(service);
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

    /// Reconcile every plugin instance (providers first) and require all of
    /// them Active: a plugin whose config, apply or injections fail is a
    /// startup error that names it, never a silent gap found at the first turn.
    pub fn build(self) -> Result<Runtime> {
        let runtime = self.build_unchecked()?;
        let broken: Vec<String> = runtime.instances().into_iter()
            .filter_map(|s| match s.state {
                InstanceState::Active => None,
                InstanceState::Pending { missing } => Some(format!("{}: waiting for {}", s.plugin_id, missing.join(", "))),
                InstanceState::Failed { error } => Some(format!("{}: {error}", s.plugin_id)),
            })
            .collect();
        if broken.is_empty() {
            Ok(runtime)
        } else {
            Err(sdk::Error::Unavailable(format!("plugins not active: {}", broken.join("; "))))
        }
    }

    /// Like `build`, but returns the runtime whatever state its instances are
    /// in, for hosts that complete the graph later (`Runtime::fork`) and read
    /// `Runtime::instances` themselves.
    pub fn build_unchecked(mut self) -> Result<Runtime> {
        let registry = Arc::new(Registry::default());
        for service in std::mem::take(&mut self.services) {
            registry.provide(service);
        }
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

