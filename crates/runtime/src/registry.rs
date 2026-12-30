//! Loader and effect store.
//!
//! Invariants:
//! - all state is private; readers go through accessors;
//! - a contribution is accepted only if declared in the manifest of the
//!   plugin currently being loaded;
//! - every effect returns a `RegistrationHandle` whose drop undoes exactly that
//!   effect: when two instances register under the same key (forks), the latest
//!   wins, and dropping either leaves the other's in place.

use protocol::{CommandSpec, WidgetRow};
use sdk::{
    AgentRunner, Capability, Contribution, Ctx, Error, McpProvider, ModelGateway,
    RegistrationDecl, RegistrationHandle, ResolverManifest, Result, Service, ServiceKey,
    SkillProvider, SlashCommandHandler, Tool,
};
use locks::{read, write};
use std::any::Any;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

type Hook = dyn Fn(&dyn Any) + Send + Sync;

/// Registrations under string keys. Each key holds every live registration in
/// order; the last one is current.
struct Keyed<T> {
    entries: RwLock<HashMap<String, Vec<(u64, T)>>>,
}

impl<T> Default for Keyed<T> {
    fn default() -> Self {
        Self { entries: RwLock::new(HashMap::new()) }
    }
}

impl<T: Clone> Keyed<T> {
    fn insert(&self, key: String, generation: u64, value: T) {
        write(&self.entries).entry(key).or_default().push((generation, value));
    }

    /// Remove one registration; the key disappears with its last one.
    fn remove(&self, key: &str, generation: u64) {
        let mut entries = write(&self.entries);
        if let Some(stack) = entries.get_mut(key) {
            stack.retain(|(g, _)| *g != generation);
            if stack.is_empty() {
                entries.remove(key);
            }
        }
    }

    fn current(&self, key: &str) -> Option<(u64, T)> {
        read(&self.entries).get(key).and_then(|stack| stack.last().cloned())
    }

    fn get(&self, key: &str) -> Option<T> {
        self.current(key).map(|(_, v)| v)
    }

    fn contains(&self, key: &str) -> bool {
        read(&self.entries).contains_key(key)
    }

    /// The current registration of every key.
    fn values(&self) -> Vec<T> {
        read(&self.entries).values().filter_map(|stack| stack.last().map(|(_, v)| v.clone())).collect()
    }

    /// The key registered first among those still present.
    fn first_registered(&self) -> Option<String> {
        read(&self.entries).iter()
            .filter_map(|(k, stack)| stack.first().map(|(g, _)| (*g, k)))
            .min()
            .map(|(_, k)| k.clone())
    }
}

#[derive(Default)]
pub struct Registry {
    manifests: RwLock<HashMap<String, ResolverManifest>>,
    tools: Keyed<Arc<dyn Tool>>,
    commands: Keyed<Arc<dyn SlashCommandHandler>>,
    widgets: Keyed<WidgetRow>,
    gateways: Keyed<Arc<dyn ModelGateway>>,
    runners: Keyed<Arc<dyn AgentRunner>>,
    capabilities: Keyed<Arc<dyn Capability>>,
    mcp: Keyed<Arc<dyn McpProvider>>,
    skills: Keyed<Arc<dyn SkillProvider>>,
    /// Host and plugin services alike. A registration's generation tells the
    /// lifecycle when a service was replaced.
    services: Keyed<Service>,
    hooks: RwLock<HashMap<u64, (&'static str, Arc<Hook>)>>,
    next_generation: AtomicU64,
    active_runner: RwLock<Option<String>>,
    active_gateway: RwLock<Option<String>>,
}

impl Registry {
    // ---- manifest ---------------------------------------------------------

    pub fn declare(&self, manifest: ResolverManifest) {
        write(&self.manifests).insert(manifest.id.clone(), manifest);
    }

    pub fn manifests(&self) -> Vec<ResolverManifest> {
        read(&self.manifests).values().cloned().collect()
    }

    /// Whether `contribution` is declared by *this* plugin's manifest.
    fn accepts(&self, plugin_id: &str, contribution: &Contribution) -> bool {
        read(&self.manifests)
            .get(plugin_id)
            .is_some_and(|m| m.registrations.contains(&declaration(contribution)))
    }

    // ---- services ---------------------------------------------------------

    /// Provide a host service, visible to every plugin. It lives as long as
    /// the registry.
    pub fn provide(&self, service: Service) {
        let generation = self.next_generation();
        self.services.insert(service.name().to_string(), generation, service);
    }

    /// The service under `name`, type-erased. What `Ctx::lookup` returns.
    pub fn lookup(&self, name: &str) -> Option<Service> {
        self.services.get(name)
    }

    /// The service under `key`, with the type the key fixes.
    pub fn get<T: ?Sized + 'static>(&self, key: &ServiceKey<T>) -> Option<Arc<T>> {
        self.lookup(key.name())?.get(key)
    }

    /// Generation of the current service under `name`; 0 when there is none.
    pub fn generation(&self, name: &str) -> u64 {
        self.services.current(name).map_or(0, |(g, _)| g)
    }

    // ---- readers ----------------------------------------------------------

    /// Sorted by name: the tool list is part of what the model receives, and a
    /// stable order keeps that text identical from one process to the next
    /// (and the provider's prompt cache warm).
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let mut tools = self.tools.values();
        tools.sort_by(|a, b| a.name().cmp(b.name()));
        tools
    }
    pub fn command_specs(&self) -> Vec<CommandSpec> {
        self.commands.values().iter().map(|h| h.spec()).collect()
    }
    pub fn find_command(&self, name: &str) -> Option<Arc<dyn SlashCommandHandler>> {
        self.commands.get(name)
    }
    pub fn capabilities(&self) -> Vec<Arc<dyn Capability>> {
        self.capabilities.values()
    }
    pub fn mcp_providers(&self) -> Vec<Arc<dyn McpProvider>> {
        self.mcp.values()
    }
    pub fn skill_providers(&self) -> Vec<Arc<dyn SkillProvider>> {
        self.skills.values()
    }
    pub fn widgets(&self) -> Vec<WidgetRow> {
        self.widgets.values()
    }

    /// The selected runner, else the first one registered.
    pub fn active_runner(&self) -> Option<Arc<dyn AgentRunner>> {
        let selected = read(&self.active_runner).clone().filter(|id| self.runners.contains(id));
        self.runners.get(&selected.or_else(|| self.runners.first_registered())?)
    }
    /// The selected gateway, else the first one registered.
    pub fn active_gateway(&self) -> Option<Arc<dyn ModelGateway>> {
        let selected = read(&self.active_gateway).clone().filter(|id| self.gateways.contains(id));
        self.gateways.get(&selected.or_else(|| self.gateways.first_registered())?)
    }
    pub fn select_runner(&self, id: &str) -> Result<()> {
        if !self.runners.contains(id) {
            return Err(Error::InvalidInput(format!("unknown runner {id}")));
        }
        *write(&self.active_runner) = Some(id.into());
        Ok(())
    }
    pub fn select_gateway(&self, id: &str) -> Result<()> {
        if !self.gateways.contains(id) {
            return Err(Error::InvalidInput(format!("unknown gateway {id}")));
        }
        *write(&self.active_gateway) = Some(id.into());
        Ok(())
    }

    // ---- mutation and undo ------------------------------------------------

    fn next_generation(&self) -> u64 {
        self.next_generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn apply(&self, contribution: Contribution) -> Undo {
        let g = self.next_generation();
        match contribution {
            Contribution::Tool { tool } => {
                let key = tool.name().to_string();
                self.tools.insert(key.clone(), g, Arc::from(tool));
                Undo::Tool(key, g)
            }
            Contribution::Command { handler } => {
                let key = handler.spec().name;
                self.commands.insert(key.clone(), g, Arc::from(handler));
                Undo::Command(key, g)
            }
            Contribution::Widget { widget } => {
                let key = format!("{}:{}", widget.session_id, widget.id);
                self.widgets.insert(key.clone(), g, widget);
                Undo::Widget(key, g)
            }
            Contribution::Capability { capability } => {
                let key = capability.name().to_string();
                self.capabilities.insert(key.clone(), g, Arc::from(capability));
                Undo::Capability(key, g)
            }
            Contribution::Mcp { provider } => {
                let key = provider.id().to_string();
                self.mcp.insert(key.clone(), g, Arc::from(provider));
                Undo::Mcp(key, g)
            }
            Contribution::Skill { provider } => {
                let key = provider.id().to_string();
                self.skills.insert(key.clone(), g, Arc::from(provider));
                Undo::Skill(key, g)
            }
            Contribution::Gateway { gateway } => {
                let key = gateway.id().to_string();
                self.gateways.insert(key.clone(), g, Arc::from(gateway));
                Undo::Gateway(key, g)
            }
            Contribution::Runner { runner } => {
                let key = runner.id().to_string();
                self.runners.insert(key.clone(), g, Arc::from(runner));
                Undo::Runner(key, g)
            }
            Contribution::Service(service) => {
                let key = service.name().to_string();
                self.services.insert(key.clone(), g, service);
                Undo::Service(key, g)
            }
            Contribution::Hook { event, handler } => {
                write(&self.hooks).insert(g, (event, Arc::from(handler)));
                Undo::Hook(g)
            }
        }
    }

    fn undo(&self, undo: &Undo) {
        match undo {
            Undo::Tool(k, g) => self.tools.remove(k, *g),
            Undo::Command(k, g) => self.commands.remove(k, *g),
            Undo::Widget(k, g) => self.widgets.remove(k, *g),
            Undo::Capability(k, g) => self.capabilities.remove(k, *g),
            Undo::Mcp(k, g) => self.mcp.remove(k, *g),
            Undo::Skill(k, g) => self.skills.remove(k, *g),
            Undo::Gateway(k, g) => self.gateways.remove(k, *g),
            Undo::Runner(k, g) => self.runners.remove(k, *g),
            Undo::Service(k, g) => self.services.remove(k, *g),
            Undo::Hook(g) => { write(&self.hooks).remove(g); }
        }
    }

    #[cfg(test)]
    fn hook_count(&self, event: &'static str) -> usize {
        read(&self.hooks).values().filter(|(e, _)| *e == event).count()
    }
}

/// The manifest entry a contribution must match. Exhaustive: a new kind of
/// contribution cannot be accepted until it says how it is declared.
fn declaration(contribution: &Contribution) -> RegistrationDecl {
    match contribution {
        Contribution::Service(service) => RegistrationDecl::Service { name: service.name().into() },
        Contribution::Tool { tool } => RegistrationDecl::Tool { name: tool.name().into() },
        Contribution::Command { handler } => RegistrationDecl::Command { name: handler.spec().name },
        Contribution::Mcp { provider } => RegistrationDecl::Mcp { name: provider.id().into() },
        Contribution::Skill { provider } => RegistrationDecl::Skill { name: provider.id().into() },
        Contribution::Widget { widget } => RegistrationDecl::Widget { id: widget.id.clone() },
        Contribution::Capability { capability } => RegistrationDecl::Capability { name: capability.name().into() },
        Contribution::Gateway { gateway } => RegistrationDecl::Gateway { name: gateway.id().into() },
        Contribution::Runner { runner } => RegistrationDecl::Runner { name: runner.id().into() },
        Contribution::Hook { event, .. } => RegistrationDecl::Hook { event: (*event).into() },
    }
}

/// How to undo one effect: the key it registered under and its generation.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Undo {
    Tool(String, u64), Command(String, u64), Widget(String, u64), Capability(String, u64),
    Mcp(String, u64), Skill(String, u64), Gateway(String, u64), Runner(String, u64),
    Service(String, u64), Hook(u64),
}

/// The `Ctx` handed to a package. Bound to one plugin id: every effect is
/// validated against that plugin's resolver manifest only.
pub struct LoaderCtx {
    plugin_id: String,
    registry: Arc<Registry>,
}

impl LoaderCtx {
    pub fn new(plugin_id: impl Into<String>, registry: Arc<Registry>) -> Self {
        Self { plugin_id: plugin_id.into(), registry }
    }
}

impl Ctx for LoaderCtx {
    fn effect(&mut self, contribution: Contribution) -> Result<RegistrationHandle> {
        if !self.registry.accepts(&self.plugin_id, &contribution) {
            return Err(Error::InvalidInput(format!(
                "registration not declared by plugin {}", self.plugin_id
            )));
        }
        let r = self.registry.clone();
        let undo = r.apply(contribution);
        Ok(RegistrationHandle::new(move || r.undo(&undo)))
    }

    fn on(&mut self, event: &'static str, handler: Box<Hook>) -> Result<RegistrationHandle> {
        self.effect(Contribution::Hook { event, handler })
    }

    fn lookup(&self, name: &str) -> Option<Service> {
        self.registry.lookup(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sdk::{BoxFuture, ChunkStream, Disposer, ToolContext, ToolOutput};
    use serde_json::{json, Value};
    use std::future::ready;

    fn manifest(id: &str, registrations: Vec<RegistrationDecl>) -> ResolverManifest {
        ResolverManifest {
            id: id.into(), name: id.into(), version: "0".into(),
            registrations, config_schema: None, inject: vec![],
        }
    }

    struct TestTool;
    impl Tool for TestTool {
        fn name(&self) -> &str { "t" }
        fn description(&self) -> &str { "" }
        fn parameters_schema(&self) -> Value { json!({}) }
        fn execute<'a>(&'a self, _a: Value, _c: &'a ToolContext) -> BoxFuture<'a, Result<ToolOutput>> {
            Box::pin(ready(Ok(ToolOutput::ok(""))))
        }
    }
    struct TestGateway;
    impl ModelGateway for TestGateway {
        fn id(&self) -> &str { "g" }
        fn providers(&self) -> BoxFuture<'_, Result<Vec<sdk::ProviderInfo>>> { Box::pin(ready(Ok(vec![]))) }
        fn models(&self) -> BoxFuture<'_, Result<Vec<sdk::ModelInfo>>> { Box::pin(ready(Ok(vec![]))) }
        fn connect<'a>(&'a self, _: &'a str, _: Option<&'a str>) -> BoxFuture<'a, Result<()>> { Box::pin(ready(Ok(()))) }
        fn default_model(&self) -> Option<String> { None }
        fn stream<'a>(&'a self, _: &'a str, _: &'a [protocol::SessionMessage], _: &'a [Value]) -> BoxFuture<'a, Result<ChunkStream>> {
            Box::pin(ready(Ok(Box::pin(futures_lite::stream::empty()) as ChunkStream)))
        }
    }
    struct TestRunner;
    impl AgentRunner for TestRunner {
        fn id(&self) -> &str { "r" }
        fn run<'a>(&'a self, _: &'a sdk::TurnContext<'a>, _: &'a dyn sdk::EventSink) -> BoxFuture<'a, Result<()>> {
            Box::pin(ready(Ok(())))
        }
    }

    #[test]
    fn rejects_contribution_not_declared_by_this_plugin() {
        let r = Arc::new(Registry::default());
        r.declare(manifest("a", vec![RegistrationDecl::Tool { name: "t".into() }]));
        let mut ctx = LoaderCtx::new("a", r.clone());
        // declared by nobody: must be rejected even though the registry knows "a"
        let err = match ctx.effect(Contribution::Widget {
            widget: WidgetRow { session_id: "s".into(), id: "w".into(), title: String::new(), body: String::new() },
        }) { Err(e) => e, Ok(_) => panic!("undeclared contribution was accepted") };
        assert!(err.to_string().contains("plugin a"), "{err}");
        assert!(r.tools().is_empty());
    }

    #[test]
    fn dropping_handle_removes_tool_gateway_runner_and_hook() {
        let r = Arc::new(Registry::default());
        r.declare(manifest("p", vec![
            RegistrationDecl::Tool { name: "t".into() },
            RegistrationDecl::Gateway { name: "g".into() },
            RegistrationDecl::Runner { name: "r".into() },
            RegistrationDecl::Hook { event: "before_model".into() },
        ]));
        let mut ctx = LoaderCtx::new("p", r.clone());
        {
            let mut d = Disposer::default();
            d.push(ctx.effect(Contribution::Tool { tool: Box::new(TestTool) }).unwrap());
            d.push(ctx.effect(Contribution::Gateway { gateway: Box::new(TestGateway) }).unwrap());
            d.push(ctx.effect(Contribution::Runner { runner: Box::new(TestRunner) }).unwrap());
            d.push(ctx.on("before_model", Box::new(|_: &dyn Any| {})).unwrap());

            assert_eq!(r.tools().len(), 1);
            assert!(r.active_gateway().is_some());
            assert!(r.active_runner().is_some());
            assert_eq!(r.hook_count("before_model"), 1);
        }
        assert!(r.tools().is_empty());
        assert!(r.active_gateway().is_none());
        assert!(r.active_runner().is_none());
        assert_eq!(r.hook_count("before_model"), 0);
    }

    #[test]
    fn two_registrations_under_one_key_survive_each_other() {
        let r = Arc::new(Registry::default());
        r.declare(manifest("p", vec![RegistrationDecl::Tool { name: "t".into() }]));
        let mut first = LoaderCtx::new("p", r.clone());
        let mut second = LoaderCtx::new("p", r.clone());
        let a = first.effect(Contribution::Tool { tool: Box::new(TestTool) }).unwrap();
        let b = second.effect(Contribution::Tool { tool: Box::new(TestTool) }).unwrap();
        drop(a);
        assert_eq!(r.tools().len(), 1, "the other instance's tool stays");
        drop(b);
        assert!(r.tools().is_empty());
    }

    #[test]
    fn without_a_selection_the_first_registered_gateway_is_active() {
        struct Named(&'static str);
        impl ModelGateway for Named {
            fn id(&self) -> &str { self.0 }
            fn providers(&self) -> BoxFuture<'_, Result<Vec<sdk::ProviderInfo>>> { Box::pin(ready(Ok(vec![]))) }
            fn models(&self) -> BoxFuture<'_, Result<Vec<sdk::ModelInfo>>> { Box::pin(ready(Ok(vec![]))) }
            fn connect<'a>(&'a self, _: &'a str, _: Option<&'a str>) -> BoxFuture<'a, Result<()>> { Box::pin(ready(Ok(()))) }
            fn default_model(&self) -> Option<String> { None }
            fn stream<'a>(&'a self, _: &'a str, _: &'a [protocol::SessionMessage], _: &'a [Value]) -> BoxFuture<'a, Result<ChunkStream>> {
                Box::pin(ready(Ok(Box::pin(futures_lite::stream::empty()) as ChunkStream)))
            }
        }
        let r = Arc::new(Registry::default());
        r.declare(manifest("p", ["a", "b", "c"].iter().map(|n| RegistrationDecl::Gateway { name: (*n).into() }).collect()));
        let mut ctx = LoaderCtx::new("p", r.clone());
        let _a = ctx.effect(Contribution::Gateway { gateway: Box::new(Named("a")) }).unwrap();
        let b = ctx.effect(Contribution::Gateway { gateway: Box::new(Named("b")) }).unwrap();
        let _c = ctx.effect(Contribution::Gateway { gateway: Box::new(Named("c")) }).unwrap();
        r.select_gateway("b").unwrap();
        drop(b);
        assert_eq!(r.active_gateway().map(|g| g.id().to_string()).as_deref(), Some("a"));
    }
}
