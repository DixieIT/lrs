//! A Skill is a discovered resource, not a live extension.
//!
//! `discover` returns descriptors; `load` turns one into a `Capability`, which
//! is the only thing that carries instructions and temporary tools.

use crate::{BoxFuture, Capability, Result};

#[derive(Debug, Clone, PartialEq)]
pub struct SkillDescriptor {
    pub name: String,
    pub description: String,
    /// Where the resource was found. Not shown to the model.
    pub source: String,
}

pub trait SkillProvider: Send + Sync {
    fn id(&self) -> &str;
    fn discover<'a>(&'a self, cwd: &'a str) -> BoxFuture<'a, Result<Vec<SkillDescriptor>>>;
    fn load<'a>(&'a self, descriptor: &'a SkillDescriptor) -> BoxFuture<'a, Result<Box<dyn Capability>>>;
}
