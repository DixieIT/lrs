//! MCP connection lifecycle projected into a single `Capability`.

use crate::{BoxFuture, Capability, Result};

pub trait McpProvider: Send + Sync {
    /// Cwd-scoped connection name, e.g. `stdio:/usr/bin/rust-analyzer`.
    fn id(&self) -> &str;
    fn connect<'a>(&'a self, cwd: &'a str) -> BoxFuture<'a, Result<()>>;
    fn disconnect(&self) -> BoxFuture<'_, Result<()>>;
    /// Tools, prompts and resources all arrive as one capability.
    fn capability(&self) -> Box<dyn Capability>;
}
