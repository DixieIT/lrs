//! Conversation state port. The runtime depends on this abstraction only;
//! the concrete implementation lives in `crates/core/session`.

use crate::{BoxFuture, Result};
use protocol::{Role, SessionMessage, SessionRow};

pub trait SessionStore: Send + Sync {
    fn create<'a>(&'a self, cwd: &'a str) -> BoxFuture<'a, Result<SessionRow>>;
    fn push<'a>(&'a self, session_id: &'a str, role: Role, content: String) -> BoxFuture<'a, Result<()>>;
    /// Append a complete message: its `tool_calls`, and for a tool result the
    /// id of the call it answers, are kept as given.
    fn append<'a>(&'a self, session_id: &'a str, message: SessionMessage) -> BoxFuture<'a, Result<()>>;
    fn history<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, Result<Vec<SessionMessage>>>;
    fn list<'a>(&'a self, cwd: Option<&'a str>) -> BoxFuture<'a, Result<Vec<SessionRow>>>;
}
