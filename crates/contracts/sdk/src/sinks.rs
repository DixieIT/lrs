//! Handles the core passes to components so they can produce effects without
//! knowing the host infrastructure.

use crate::{BoxFuture, Result};
use protocol::{Event, WidgetRow};
use std::path::Path;

/// Sinks and stores below are synchronous on purpose: they push into memory or
/// touch small local files, never the network.
pub trait EventSink: Send + Sync {
    fn emit(&self, event: Event);
}

pub trait WidgetSink: Send + Sync {
    fn upsert(&self, widget: WidgetRow);
    fn remove(&self, session_id: &str, widget_id: &str);
}

pub trait SecretVault: Send + Sync {
    fn get(&self, key: &str) -> Result<Option<String>>;
    fn set(&self, key: &str, value: &str) -> Result<()>;
}

pub trait ConfigStore: Send + Sync {
    fn get(&self, key: &str) -> Result<Option<String>>;
    fn set(&self, key: &str, value: &str) -> Result<()>;
}

/// Abstract filesystem access exposed through `ToolContext`. Implemented by the
/// runtime (or by a dedicated fs component registered as a port), so no tool
/// needs to import a sibling component to read a file.
pub trait FsPort: Send + Sync {
    fn read<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<String>>;
    fn write<'a>(&'a self, path: &'a Path, content: &'a str) -> BoxFuture<'a, Result<()>>;
    /// Entries of a directory, sorted; directories end with `/`.
    fn list<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Vec<String>>>;
}
