//! Transport abstraction. The TUI talks to `dyn Backend`, never to a concrete
//! runtime. The in-process runtime is the only implementation.

use protocol::{
    CommandResult, CommandSpec, Event, Health, JobId, ModelList, ModelSet, Provider,
    RegistryKind, RegistrySet, RegistrySnapshot, RegistryState, RunRequest, RunResponse,
    SessionId, SessionMessage, SessionRow, WidgetRow,
};
use std::sync::mpsc::Sender;

#[cfg(feature = "local-runtime")]
mod local;
#[cfg(feature = "local-runtime")]
mod local_fs;
#[cfg(feature = "local-runtime")]
pub use local::LocalBackend;

pub trait Backend: Send + Sync {
    fn health(&self) -> Option<Health>;
    fn start_run(&self, req: &RunRequest) -> anyhow::Result<RunResponse>;
    fn models(&self) -> anyhow::Result<ModelList>;
    fn providers(&self) -> anyhow::Result<Vec<Provider>>;
    fn set_model(&self, ref_: &str) -> anyhow::Result<ModelSet>;
    fn connect(&self, provider: &str, key: Option<&str>) -> anyhow::Result<()>;
    fn widgets(&self, session: &SessionId) -> anyhow::Result<Vec<WidgetRow>>;
    fn commands(&self) -> anyhow::Result<Vec<CommandSpec>>;
    /// `session` is `None` for a command run outside any conversation.
    fn run_command(&self, name: &str, arg: &str, session: Option<&SessionId>) -> anyhow::Result<CommandResult>;
    fn registry(&self, cwd: &str) -> anyhow::Result<RegistrySnapshot>;
    fn set_registry(&self, kind: RegistryKind, name: &str, state: RegistryState, force: bool, cwd: &str) -> anyhow::Result<RegistrySet>;
    fn reload(&self, cwd: &str) -> anyhow::Result<RegistrySnapshot>;
    fn sessions(&self, dir: &str) -> anyhow::Result<Vec<SessionRow>>;
    fn session(&self, id: &SessionId) -> anyhow::Result<Vec<SessionMessage>>;
    fn cancel(&self, job_id: &JobId) -> anyhow::Result<()>;
    fn steer(&self, job_id: &JobId, text: &str) -> anyhow::Result<()>;
    /// Blocking: forward events until the job ends or the receiver is dropped.
    fn stream_events(&self, job_id: &JobId, tx: Sender<Event>) -> anyhow::Result<()>;
}

/// A backend that answers every call with an error or an empty value. Tests of
/// the App that never reach the backend use it.
#[cfg(test)]
pub struct NullBackend;

#[cfg(test)]
impl Backend for NullBackend {
    fn health(&self) -> Option<Health> { None }
    fn start_run(&self, _: &RunRequest) -> anyhow::Result<RunResponse> { anyhow::bail!("no backend in tests") }
    fn models(&self) -> anyhow::Result<ModelList> { anyhow::bail!("no backend in tests") }
    fn providers(&self) -> anyhow::Result<Vec<Provider>> { anyhow::bail!("no backend in tests") }
    fn set_model(&self, _: &str) -> anyhow::Result<ModelSet> { anyhow::bail!("no backend in tests") }
    fn connect(&self, _: &str, _: Option<&str>) -> anyhow::Result<()> { anyhow::bail!("no backend in tests") }
    fn widgets(&self, _: &SessionId) -> anyhow::Result<Vec<WidgetRow>> { Ok(Vec::new()) }
    fn commands(&self) -> anyhow::Result<Vec<CommandSpec>> { Ok(Vec::new()) }
    fn run_command(&self, _: &str, _: &str, _: Option<&SessionId>) -> anyhow::Result<CommandResult> { anyhow::bail!("no backend in tests") }
    fn registry(&self, _: &str) -> anyhow::Result<RegistrySnapshot> { anyhow::bail!("no backend in tests") }
    fn set_registry(&self, _: RegistryKind, _: &str, _: RegistryState, _: bool, _: &str) -> anyhow::Result<RegistrySet> {
        anyhow::bail!("no backend in tests")
    }
    fn reload(&self, _: &str) -> anyhow::Result<RegistrySnapshot> { anyhow::bail!("no backend in tests") }
    fn sessions(&self, _: &str) -> anyhow::Result<Vec<SessionRow>> { Ok(Vec::new()) }
    fn session(&self, _: &SessionId) -> anyhow::Result<Vec<SessionMessage>> { Ok(Vec::new()) }
    fn cancel(&self, _: &JobId) -> anyhow::Result<()> { Ok(()) }
    fn steer(&self, _: &JobId, _: &str) -> anyhow::Result<()> { Ok(()) }
    fn stream_events(&self, _: &JobId, _: Sender<Event>) -> anyhow::Result<()> { Ok(()) }
}
