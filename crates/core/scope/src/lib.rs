//! Request boundary, isolated per job.
use sdk::{
    Config, Contribution, Ctx, Disposer, FunctionPlugin, RegistrationDecl, ResolverManifest,
    Result, Scope as ScopeValue,
};

pub use sdk::Scope;

#[derive(Clone)]
pub struct ScopeService(pub ScopeValue);

pub struct ScopePlugin;
impl FunctionPlugin for ScopePlugin {
    fn manifest(&self) -> ResolverManifest {
        ResolverManifest {
            id: "scope".into(),
            name: "scope".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            registrations: vec![RegistrationDecl::Service { name: "scope".into() }],
            config_schema: None,
            inject: vec![],
        }
    }
    fn apply(&self, _c: &Config, ctx: &mut dyn Ctx) -> Result<Disposer> {
        let h = ctx.effect(Contribution::Service {
            name: "scope".into(),
            service: std::sync::Arc::new(ScopeService(ScopeValue {
                cwd: ".".into(),
                session_id: String::new(),
            })),
        })?;
        let mut d = Disposer::default();
        d.push(h);
        Ok(d)
    }
}
