//! Plugin lifecycle, modelled on Cordis.
//!
//! Each plugin INSTANCE is in one of three states:
//! - `Pending`: an injected service is missing (not yet, or no longer, available);
//! - `Active`: applied; it owns its `Disposer`;
//! - `Failed`: its config failed the schema, or its apply failed. Terminal
//!   until `Lifecycle::reset` (`Runtime::reload`).
//!
//! `reconcile` runs after every change and iterates to a fixpoint:
//! 1. an Active instance is deactivated when an injected service disappeared
//!    or was replaced (its generation changed since it was applied);
//! 2. a Pending instance is applied when all its injected services are there,
//!    in dependency order.
//!
//! A cycle never becomes Active (each member waits for another), so it stays
//! Pending and `Lifecycle::cycles` reports it. A pass limit guards the loop:
//! services that keep replacing each other are marked Failed, never looped on.

use crate::registry::{LoaderCtx, Registry};
use sdk::{Config, Disposer, Error, FunctionPlugin, RegistrationDecl, ResolverManifest, Result};
use std::sync::Arc;

/// Identity of one plugin instance (a plugin applied with one config).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InstanceId(u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstanceState {
    Active,
    Pending { missing: Vec<String> },
    Failed { error: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceStatus {
    pub id: InstanceId,
    pub plugin_id: String,
    pub state: InstanceState,
}

/// Where an instance is in its life. Kept beside `Instance::disposer`, which
/// holds the registrations while the instance is Active.
enum Slot {
    Pending,
    /// Applied. Each injected key with the service generation seen at apply time.
    Active(Vec<(String, u64)>),
    Failed(String),
}

struct Instance {
    id: InstanceId,
    plugin: Arc<dyn FunctionPlugin>,
    manifest: ResolverManifest,
    config: Config,
    slot: Slot,
    disposer: Option<Disposer>,
}

impl Instance {
    fn provides(&self, key: &str) -> bool {
        self.manifest.registrations.iter().any(|r| {
            matches!(r, RegistrationDecl::Service { name } if name == key)
        })
    }
}

pub(crate) struct Lifecycle {
    registry: Arc<Registry>,
    /// One entry per plugin id: the first plugin registered under it. Forks use it.
    plugins: Vec<Arc<dyn FunctionPlugin>>,
    instances: Vec<Instance>,
    next_id: u64,
}

impl Lifecycle {
    pub fn new(registry: Arc<Registry>) -> Self {
        Self { registry, plugins: Vec::new(), instances: Vec::new(), next_id: 0 }
    }

    /// Declare the plugin's manifest and create a Pending instance of it.
    /// Nothing is applied until `reconcile`.
    pub fn add(&mut self, plugin: Arc<dyn FunctionPlugin>, config: Config) -> InstanceId {
        let manifest = plugin.manifest();
        self.registry.declare(manifest.clone());
        if !self.plugins.iter().any(|p| p.manifest().id == manifest.id) {
            self.plugins.push(plugin.clone());
        }
        let id = InstanceId(self.next_id);
        self.next_id += 1;
        self.instances.push(Instance {
            id, plugin, manifest, config, slot: Slot::Pending, disposer: None,
        });
        id
    }

    /// A new instance of a plugin registered earlier.
    pub fn fork(&mut self, plugin_id: &str, config: Config) -> Result<InstanceId> {
        let plugin = self.plugins.iter()
            .find(|p| p.manifest().id == plugin_id)
            .cloned()
            .ok_or_else(|| Error::InvalidInput(format!("unknown plugin {plugin_id}")))?;
        Ok(self.add(plugin, config))
    }

    /// Drop an instance and undo its registrations. The caller reconciles.
    pub fn remove(&mut self, id: InstanceId) -> Result<()> {
        let pos = self.instances.iter().position(|i| i.id == id)
            .ok_or_else(|| Error::InvalidInput(format!("unknown instance {}", id.0)))?;
        drop(self.instances.remove(pos));
        Ok(())
    }

    /// Dispose every instance (dependents first) and re-apply each with its
    /// own config, so forks keep theirs.
    pub fn reset(&mut self) {
        for i in self.order().into_iter().rev() {
            self.clear(i);
        }
        self.reconcile();
    }

    /// Run the lifecycle to a fixpoint.
    pub fn reconcile(&mut self) {
        let order = self.order();
        let limit = 2 * self.instances.len() + 2;
        for _ in 0..limit {
            let mut changed = false;
            for &i in order.iter().rev() {
                if self.is_stale(i) {
                    self.clear(i);
                    changed = true;
                }
            }
            for &i in &order {
                if matches!(self.instances[i].slot, Slot::Pending) && self.missing(i).is_empty() {
                    self.activate(i);
                    changed = true;
                }
            }
            if !changed {
                return;
            }
        }
        // Services keep replacing each other: stop here, and say so.
        for i in 0..self.instances.len() {
            if self.is_stale(i) || matches!(self.instances[i].slot, Slot::Pending) {
                self.clear(i);
                self.instances[i].slot = Slot::Failed(format!(
                    "lifecycle did not settle after {limit} passes: services keep replacing each other"
                ));
            }
        }
    }

    pub fn statuses(&self) -> Vec<InstanceStatus> {
        self.instances.iter().enumerate().map(|(i, inst)| InstanceStatus {
            id: inst.id,
            plugin_id: inst.manifest.id.clone(),
            state: match &inst.slot {
                Slot::Pending => InstanceState::Pending { missing: self.missing(i) },
                Slot::Active(_) => InstanceState::Active,
                Slot::Failed(error) => InstanceState::Failed { error: error.clone() },
            },
        }).collect()
    }

    /// Groups of instances that wait on each other, in creation order.
    pub fn cycles(&self) -> Vec<Vec<InstanceId>> {
        let n = self.instances.len();
        let deps = self.deps();
        let reach: Vec<Vec<bool>> = (0..n).map(|i| reachable(&deps, i)).collect();
        let mut seen = vec![false; n];
        let mut groups = Vec::new();
        for i in 0..n {
            if seen[i] || !reach[i][i] {
                continue;
            }
            let group: Vec<usize> = (0..n).filter(|&j| j == i || (reach[i][j] && reach[j][i])).collect();
            for &j in &group {
                seen[j] = true;
            }
            groups.push(group.iter().map(|&j| self.instances[j].id).collect());
        }
        groups
    }

    // ---- internals --------------------------------------------------------

    /// Injected keys of instance `i` that are not available now.
    fn missing(&self, i: usize) -> Vec<String> {
        self.instances[i].manifest.inject.iter()
            .filter(|k| self.registry.lookup(k).is_none())
            .cloned()
            .collect()
    }

    /// An Active instance whose injected service vanished or was replaced.
    fn is_stale(&self, i: usize) -> bool {
        match &self.instances[i].slot {
            Slot::Active(seen) => seen.iter().any(|(key, version)| {
                self.registry.lookup(key).is_none() || self.registry.generation(key) != *version
            }),
            Slot::Pending | Slot::Failed(_) => false,
        }
    }

    /// Undo the instance's registrations and mark it Pending.
    fn clear(&mut self, i: usize) {
        drop(self.instances[i].disposer.take());
        self.instances[i].slot = Slot::Pending;
    }

    /// Validate the config, then apply. Caller checked that every injection is available.
    fn activate(&mut self, i: usize) {
        let inst = &self.instances[i];
        if let Some(schema) = &inst.manifest.config_schema
            && let Err(e) = tool_schema::validate_args(schema, &inst.config.0)
        {
            self.instances[i].slot = Slot::Failed(format!("invalid config: {e}"));
            return;
        }
        let mut ctx = LoaderCtx::new(inst.manifest.id.clone(), self.registry.clone());
        match inst.plugin.apply(&inst.config, &mut ctx) {
            Ok(disposer) => {
                // Recorded after apply, so a plugin's own registration of a key it injects counts as seen.
                let seen = inst.manifest.inject.iter()
                    .map(|k| (k.clone(), self.registry.generation(k)))
                    .collect();
                let inst = &mut self.instances[i];
                inst.disposer = Some(disposer);
                inst.slot = Slot::Active(seen);
            }
            Err(e) => self.instances[i].slot = Slot::Failed(e.to_string()),
        }
    }

    /// `deps[i]`: indices of the other instances that provide a key `i` injects.
    fn deps(&self) -> Vec<Vec<usize>> {
        let n = self.instances.len();
        (0..n).map(|i| {
            (0..n).filter(|&j| {
                j != i && self.instances[i].manifest.inject.iter()
                    .any(|k| self.instances[j].provides(k))
            }).collect()
        }).collect()
    }

    /// Dependency order: providers before the instances that inject them.
    /// Members of a cycle come last, in creation order.
    fn order(&self) -> Vec<usize> {
        let n = self.instances.len();
        let deps = self.deps();
        let mut placed = vec![false; n];
        let mut out = Vec::with_capacity(n);
        while out.len() < n {
            let pick = (0..n)
                .find(|&i| !placed[i] && deps[i].iter().all(|&j| placed[j]))
                .or_else(|| (0..n).find(|&i| !placed[i]));
            let Some(i) = pick else { break };
            placed[i] = true;
            out.push(i);
        }
        out
    }
}

/// Which instances are reachable from `start` through at least one edge.
fn reachable(deps: &[Vec<usize>], start: usize) -> Vec<bool> {
    let mut seen = vec![false; deps.len()];
    let mut stack = deps[start].clone();
    while let Some(j) = stack.pop() {
        if !seen[j] {
            seen[j] = true;
            stack.extend(deps[j].iter().copied());
        }
    }
    seen
}

#[cfg(test)]
mod tests {
    use crate::{Runtime, RuntimeBuilder};
    use sdk::{
        BoxFuture, Config, Contribution, Ctx, Disposer, Error, FunctionPlugin, RegistrationDecl,
        ResolverManifest, Result, Service, ServiceKey, SessionStore,
    };
    use protocol::{Role, SessionMessage, SessionRow, WidgetRow};
    use serde_json::{json, Value};
    use std::future::ready;
    use std::sync::{Arc, Mutex};
    use super::InstanceState;

    type Log = Arc<Mutex<Vec<String>>>;

    /// A configurable plugin. Records each apply in `log`.
    #[derive(Clone)]
    struct Probe {
        id: String,
        inject: Vec<String>,
        services: Vec<String>,
        schema: Option<Value>,
        widget: bool,
        undeclared: bool,
        log: Log,
    }

    fn probe(id: &str, inject: &[&str], services: &[&str], log: &Log) -> Probe {
        Probe {
            id: id.into(),
            inject: inject.iter().map(|s| s.to_string()).collect(),
            services: services.iter().map(|s| s.to_string()).collect(),
            schema: None,
            widget: false,
            undeclared: false,
            log: log.clone(),
        }
    }

    impl FunctionPlugin for Probe {
        fn manifest(&self) -> ResolverManifest {
            let mut registrations: Vec<RegistrationDecl> = self.services.iter()
                .map(|name| RegistrationDecl::Service { name: name.clone() })
                .collect();
            if self.widget {
                registrations.push(RegistrationDecl::Widget { id: "w".into() });
            }
            ResolverManifest {
                id: self.id.clone(),
                name: self.id.clone(),
                version: "0".into(),
                registrations,
                config_schema: self.schema.clone(),
                inject: self.inject.clone(),
            }
        }

        fn apply(&self, config: &Config, ctx: &mut dyn Ctx) -> Result<Disposer> {
            self.log.lock().unwrap().push(self.id.clone());
            for key in &self.inject {
                ctx.lookup(key).ok_or_else(|| Error::Unavailable(format!("{key} not injected")))?;
            }
            let mut d = Disposer::default();
            for name in &self.services {
                let key: ServiceKey<String> = ServiceKey::named(name.clone());
                d.push(ctx.effect(Contribution::Service(Service::new(&key, Arc::new(name.clone()))))?);
            }
            if self.widget {
                let session_id = config.get("session").and_then(Value::as_str).unwrap_or("").to_string();
                d.push(ctx.effect(Contribution::Widget {
                    widget: WidgetRow { session_id: protocol::SessionId::new(session_id), id: "w".into(), title: String::new(), body: String::new() },
                })?);
            }
            if self.undeclared {
                let stray: ServiceKey<()> = ServiceKey::new("stray");
                d.push(ctx.effect(Contribution::Service(Service::new(&stray, Arc::new(()))))?);
            }
            Ok(d)
        }
    }

    struct NoSessions;
    impl SessionStore for NoSessions {
        fn create<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<SessionRow>> {
            Box::pin(ready(Err(Error::Unavailable("no sessions in lifecycle tests".into()))))
        }
        fn push<'a>(&'a self, _: &'a str, _: Role, _: String) -> BoxFuture<'a, Result<()>> {
            Box::pin(ready(Ok(())))
        }
        fn append<'a>(&'a self, _: &'a str, _: SessionMessage) -> BoxFuture<'a, Result<()>> {
            Box::pin(ready(Ok(())))
        }
        fn history<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Vec<SessionMessage>>> {
            Box::pin(ready(Ok(vec![])))
        }
        fn list<'a>(&'a self, _: Option<&'a str>) -> BoxFuture<'a, Result<Vec<SessionRow>>> {
            Box::pin(ready(Ok(vec![])))
        }
    }

    fn runtime(plugins: Vec<(Probe, Config)>) -> Runtime {
        let mut b = RuntimeBuilder::new().with_sessions(Arc::new(NoSessions));
        for (p, c) in plugins {
            b = b.with_plugin_config(Arc::new(p), c);
        }
        b.build_unchecked().unwrap()
    }

    #[test]
    fn build_refuses_a_runtime_with_an_inactive_plugin_and_names_it() {
        let log: Log = Log::default();
        let err = RuntimeBuilder::new()
            .with_sessions(Arc::new(NoSessions))
            .with_plugin(Arc::new(probe("needs-svc", &["svc"], &[], &log)))
            .build()
            .err()
            .map(|e| e.to_string());
        assert_eq!(err.as_deref(), Some("unavailable: plugins not active: needs-svc: waiting for svc"));
    }

    fn state(rt: &Runtime, id: crate::InstanceId) -> InstanceState {
        rt.instances().into_iter().find(|s| s.id == id).unwrap().state
    }

    fn applied(log: &Log, id: &str) -> usize {
        log.lock().unwrap().iter().filter(|x| x.as_str() == id).count()
    }

    fn ids(rt: &Runtime) -> Vec<crate::InstanceId> {
        rt.instances().into_iter().map(|s| s.id).collect()
    }

    /// A provider of `svc` that needs `ok: true` in its config.
    fn provider(log: &Log) -> Probe {
        let mut p = probe("q", &[], &["svc"], log);
        p.schema = Some(json!({"type": "object", "required": ["ok"]}));
        p
    }

    #[test]
    fn injector_waits_for_provider_then_activates_and_drops_back_on_removal() {
        let log: Log = Log::default();
        let mut p = probe("p", &["svc"], &[], &log);
        p.widget = true;
        let mut rt = runtime(vec![(p, Config::default()), (provider(&log), Config(json!({})))]);
        let all = ids(&rt);
        assert_eq!(state(&rt, all[0]), InstanceState::Pending { missing: vec!["svc".into()] });
        assert!(matches!(state(&rt, all[1]), InstanceState::Failed { ref error } if error.contains("invalid config")));
        assert_eq!(applied(&log, "q"), 0, "an invalid config is never applied");

        let q = rt.fork("q", Config(json!({"ok": true}))).unwrap();
        assert_eq!(state(&rt, all[0]), InstanceState::Active);
        assert_eq!(applied(&log, "p"), 1);
        assert_eq!(rt.registry.widgets().len(), 1, "p's contribution is live while active");

        rt.dispose(&q).unwrap();
        assert_eq!(state(&rt, all[0]), InstanceState::Pending { missing: vec!["svc".into()] });
        assert!(rt.registry.widgets().is_empty(), "removing the provider disposes the dependent");
    }

    #[test]
    fn replacing_a_provider_reapplies_its_dependent_once() {
        let log: Log = Log::default();
        let p = probe("p", &["svc"], &[], &log);
        let mut rt = runtime(vec![(p, Config::default()), (provider(&log), Config(json!({})))]);
        let p_id = ids(&rt)[0];
        let first = rt.fork("q", Config(json!({"ok": true}))).unwrap();
        assert_eq!(applied(&log, "p"), 1);

        let second = rt.fork("q", Config(json!({"ok": true}))).unwrap();
        assert_eq!(applied(&log, "p"), 2, "replaced service re-applies the dependent once");
        assert_eq!(state(&rt, p_id), InstanceState::Active);

        rt.dispose(&first).unwrap();
        assert_eq!(state(&rt, p_id), InstanceState::Active, "the replaced provider's undo must not remove the new one");
        assert_eq!(applied(&log, "p"), 2);
        rt.dispose(&second).unwrap();
        assert!(matches!(state(&rt, p_id), InstanceState::Pending { .. }));
    }

    #[test]
    fn a_cycle_stays_pending_and_is_reported() {
        let log: Log = Log::default();
        let x = probe("x", &["b"], &["a"], &log);
        let y = probe("y", &["a"], &["b"], &log);
        let rt = runtime(vec![(x, Config::default()), (y, Config::default())]);
        let all = ids(&rt);
        assert!(matches!(state(&rt, all[0]), InstanceState::Pending { .. }));
        assert!(matches!(state(&rt, all[1]), InstanceState::Pending { .. }));
        assert_eq!(rt.cycles(), vec![all.clone()]);
        assert!(log.lock().unwrap().is_empty());
    }

    #[test]
    fn forks_with_different_configs_are_independent() {
        let log: Log = Log::default();
        let mut w = probe("w", &[], &[], &log);
        w.widget = true;
        let mut rt = runtime(vec![(w, Config(json!({"session": "s1"})))]);
        let first = ids(&rt)[0];
        let second = rt.fork("w", Config(json!({"session": "s2"}))).unwrap();
        assert_eq!(rt.registry.widgets().len(), 2);

        rt.dispose(&first).unwrap();
        let widgets = rt.registry.widgets();
        assert_eq!(widgets.len(), 1);
        assert_eq!(widgets[0].session_id, protocol::SessionId::new("s2"));
        assert_eq!(state(&rt, second), InstanceState::Active);
    }

    #[test]
    fn reload_keeps_each_fork_config() {
        let log: Log = Log::default();
        let mut w = probe("w", &[], &[], &log);
        w.widget = true;
        let mut rt = runtime(vec![(w, Config(json!({"session": "s1"})))]);
        rt.fork("w", Config(json!({"session": "s2"}))).unwrap();

        rt.reload();
        let mut sessions: Vec<String> = rt.registry.widgets().iter().map(|w| w.session_id.to_string()).collect();
        sessions.sort();
        assert_eq!(sessions, ["s1", "s2"]);
    }

    #[test]
    fn undeclared_effect_fails_the_instance() {
        let log: Log = Log::default();
        let mut u = probe("u", &[], &[], &log);
        u.undeclared = true;
        let rt = runtime(vec![(u, Config::default())]);
        let id = ids(&rt)[0];
        assert!(matches!(
            state(&rt, id),
            InstanceState::Failed { ref error } if error.contains("not declared by plugin u")
        ));
        assert!(rt.registry.tools().is_empty());
    }

    #[test]
    fn reload_reapplies_every_instance_in_dependency_order() {
        let log: Log = Log::default();
        let p = probe("p", &["svc"], &[], &log);
        let mut rt = runtime(vec![(p, Config::default()), (provider(&log), Config(json!({"ok": true})))]);
        assert_eq!(*log.lock().unwrap(), vec!["q", "p"], "provider first, even though p was added first");

        rt.reload();
        assert_eq!(*log.lock().unwrap(), vec!["q", "p", "q", "p"]);
        assert!(rt.instances().iter().all(|s| s.state == InstanceState::Active));
    }
}
