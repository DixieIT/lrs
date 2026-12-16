//! Turn execution. `JobManager::start_run` resolves every port, persists the
//! prompt and returns a `JobHandle` (cancel, steer) plus a `RunStream` (the
//! turn's events). Nothing is spawned: the stream polls the runner's future,
//! so dropping the stream drops the future and cancels the turn.

use crate::Registry;
use crate::locks::{lock, read, write};
use async_channel::{Receiver, Sender, TrySendError};
use futures_core::Stream;
use protocol::{Effort, Event, JobId, Role, SessionId, SessionMessage};
use sdk::{
    BoxFuture, Error, EventSink, FsPort, Result, SessionStore, Tool, ToolContext, TurnContext,
    TurnControl,
};
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::task::{Context, Poll};

// Compile-time guarantees: a stream can move to another thread, a handle can
// be shared and cloned freely, and the future that starts a turn may be driven
// from any executor.
const _: fn() = || {
    fn send_static<T: Send + 'static>() {}
    fn shared<T: Send + Sync + 'static>() {}
    send_static::<RunStream>();
    shared::<JobHandle>();
};
const _: fn(&JobManager) = |jobs| {
    fn future_send<T: Send>(_: &T) {}
    future_send(&jobs.start_run("", "", "", None, None));
};

/// Cancel flag and steer queue of one job. The runner reads it through
/// `TurnControl`; the handle writes it.
#[derive(Default)]
struct TurnController {
    cancelled: Arc<AtomicBool>,
    steers: Mutex<Vec<String>>,
}

impl TurnControl for TurnController {
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
    fn take_steers(&self) -> Vec<String> {
        std::mem::take(&mut *lock(&self.steers))
    }
}

/// What travels from the runner's sink and the handle to the stream.
enum Step {
    Event(Event),
    Cancel,
}

/// Control of one running turn. Cheap to clone, shareable across threads.
#[derive(Clone)]
pub struct JobHandle {
    id: JobId,
    control: Arc<TurnController>,
    wake: Sender<Step>,
}

impl JobHandle {
    pub fn id(&self) -> &JobId {
        &self.id
    }

    /// Stop the turn. The stream yields `JobFailed { error: "cancelled" }`
    /// once and ends; the runner's future is dropped, which stops it.
    pub fn cancel(&self) {
        self.control.cancelled.store(true, Ordering::SeqCst);
        match self.wake.try_send(Step::Cancel) {
            Ok(()) => {}
            // Closed: the stream is gone, so there is nothing left to wake and
            // the flag above is all the runner could read anyway. Full cannot
            // happen on an unbounded channel.
            Err(TrySendError::Closed(_) | TrySendError::Full(_)) => {}
        }
    }

    /// Queue a message for the runner to pick up at its next safe point.
    pub fn steer(&self, text: String) {
        lock(&self.control.steers).push(text);
    }
}

/// The runner's sink: forwards every event into the stream, in order.
struct ChannelSink {
    wake: Sender<Step>,
}

impl EventSink for ChannelSink {
    fn emit(&self, event: Event) {
        match self.wake.try_send(Step::Event(event)) {
            Ok(()) => {}
            // Closed: the stream was dropped, which dropped the runner that
            // owns this sink, so no client is left to receive the event. Full
            // cannot happen on an unbounded channel.
            Err(TrySendError::Closed(_) | TrySendError::Full(_)) => {}
        }
    }
}

/// The runner's future. Owns everything it needs, so it is `'static`.
enum Turn {
    Running(BoxFuture<'static, Result<()>>),
    Done(Result<()>),
    Ended,
}

/// A message the runner added, stored before its event is yielded.
struct Persisting {
    store: BoxFuture<'static, Result<()>>,
    event: Event,
}

/// The events of one turn, in order, ending with exactly one `JobFinished` or
/// `JobFailed`. Polling drives the runner. Dropping the stream cancels the turn.
///
/// A `MessageAdded` is stored in the session before it is yielded, so a
/// client never sees a message the next turn would not find.
pub struct RunStream {
    /// Boxed so the stream stays `Unpin`: the channel receiver is not.
    events: Pin<Box<Receiver<Step>>>,
    turn: Turn,
    persisting: Option<Persisting>,
    /// The first message that could not be stored. It fails the job, unless
    /// the runner itself failed first.
    failure: Option<Error>,
    cancelled: bool,
    finished: bool,
    sessions: Arc<dyn SessionStore>,
    session_id: SessionId,
    job_id: JobId,
}

impl RunStream {
    fn append(&self, message: SessionMessage) -> BoxFuture<'static, Result<()>> {
        let sessions = self.sessions.clone();
        let session_id = self.session_id.clone();
        Box::pin(async move { sessions.append(session_id.as_str(), message).await })
    }

    fn terminal(&self, error: Option<Error>) -> Event {
        match error {
            None => Event::JobFinished {
                session_id: self.session_id.clone(),
                job_id: self.job_id.clone(),
            },
            Some(e) => Event::JobFailed {
                session_id: self.session_id.clone(),
                job_id: self.job_id.clone(),
                error: e.to_string(),
            },
        }
    }
}

/// The message to persist for an event, if the event is one.
fn persisted(event: &Event) -> Option<SessionMessage> {
    if let Event::MessageAdded { message } = event {
        Some(message.clone())
    } else {
        None
    }
}

impl Stream for RunStream {
    type Item = Event;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Event>> {
        let this = self.get_mut();
        loop {
            if this.finished {
                return Poll::Ready(None);
            }

            // 1. A message being stored is yielded only once it is stored.
            if let Some(mut pending) = this.persisting.take() {
                return match pending.store.as_mut().poll(cx) {
                    Poll::Pending => {
                        this.persisting = Some(pending);
                        Poll::Pending
                    }
                    Poll::Ready(stored) => {
                        if let Err(e) = stored && this.failure.is_none() {
                            this.failure = Some(e);
                        }
                        Poll::Ready(Some(pending.event))
                    }
                };
            }

            // 2. Cancelled: dropping the turn's future stops the runner. The
            //    job fails once, then the stream ends.
            if this.cancelled {
                this.turn = Turn::Ended;
                this.finished = true;
                return Poll::Ready(Some(this.terminal(Some(Error::Cancelled))));
            }

            // 3. Events the runner (or the handle) queued, in order.
            match this.events.as_mut().poll_next(cx) {
                Poll::Ready(Some(Step::Event(event))) => {
                    if let Some(message) = persisted(&event) {
                        this.persisting = Some(Persisting { store: this.append(message), event });
                        continue;
                    }
                    return Poll::Ready(Some(event));
                }
                Poll::Ready(Some(Step::Cancel)) => {
                    this.cancelled = true;
                    continue;
                }
                // Empty for now, or closed: the runner decides what comes next.
                Poll::Ready(None) | Poll::Pending => {}
            }

            // 4. Drive the runner. It may emit while it runs, so its queue is
            //    checked again before reporting Pending.
            if let Turn::Running(run) = &mut this.turn {
                if let Poll::Ready(outcome) = run.as_mut().poll(cx) {
                    this.turn = Turn::Done(outcome);
                    continue;
                }
                if this.events.is_empty() {
                    return Poll::Pending;
                }
                continue;
            }

            // 5. The runner is done and every event has been yielded. A runner
            //    error wins over a storage error.
            let error = match std::mem::replace(&mut this.turn, Turn::Ended) {
                Turn::Done(Err(e)) => Some(e),
                Turn::Done(Ok(())) => this.failure.take(),
                Turn::Running(_) | Turn::Ended => {
                    Some(Error::Internal("turn ended without an outcome".into()))
                }
            };
            this.finished = true;
            return Poll::Ready(Some(this.terminal(error)));
        }
    }
}

/// The model-facing context of a session's next turn.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnPreview {
    /// The gateway's default model; a request may still name another.
    pub model: Option<String>,
    /// Service key of the executor the turn would use.
    pub executor: String,
    /// System instructions the model would receive, in order.
    pub system: Vec<String>,
    /// Tool definitions exactly as the executor offers them.
    pub tools: Vec<serde_json::Value>,
    pub history: Vec<protocol::SessionMessage>,
}

pub struct JobManager {
    registry: Arc<Registry>,
    sessions: Arc<dyn SessionStore>,
    next_job_id: AtomicU64,
    fs: Arc<dyn FsPort>,
    /// Service key of the executor every new turn uses.
    executor_key: RwLock<String>,
}

/// Default filesystem port: denies every access. A composition root that
/// needs filesystem tools supplies its own implementation via `with_fs`.
#[derive(Default)]
struct DenyFs;

impl FsPort for DenyFs {
    fn read<'a>(&'a self, _path: &'a Path) -> BoxFuture<'a, Result<String>> {
        Box::pin(std::future::ready(Err(Error::PermissionDenied("read not implemented".into()))))
    }
    fn write<'a>(&'a self, _path: &'a Path, _content: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(std::future::ready(Err(Error::PermissionDenied("write not implemented".into()))))
    }
    fn list<'a>(&'a self, _path: &'a Path) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(std::future::ready(Err(Error::PermissionDenied("list not implemented".into()))))
    }
}

impl JobManager {
    pub fn new(registry: Arc<Registry>, sessions: Arc<dyn SessionStore>) -> Self {
        Self::with_fs(registry, sessions, Arc::new(DenyFs))
    }

    pub fn with_fs(registry: Arc<Registry>, sessions: Arc<dyn SessionStore>, fs: Arc<dyn FsPort>) -> Self {
        Self {
            registry,
            sessions,
            next_job_id: AtomicU64::new(0),
            fs,
            executor_key: RwLock::new(sdk::NATIVE_EXECUTOR.to_string()),
        }
    }

    /// Choose the executor for turns started from now on, by service key
    /// (`sdk::NATIVE_EXECUTOR` or `sdk::PTC_EXECUTOR`). The key must name a
    /// registered executor; a running turn keeps the one it started with.
    pub fn select_executor(&self, key: &str) -> Result<()> {
        if self.registry.executor(key).is_none() {
            return Err(Error::InvalidInput(format!("no executor registered as {key}")));
        }
        *write(&self.executor_key) = key.to_string();
        Ok(())
    }

    /// The executor new turns use: its service key and the port itself.
    pub fn executor(&self) -> Result<(String, Arc<dyn sdk::ToolExecutor>)> {
        let key = read(&self.executor_key).clone();
        let executor = self.registry.executor(&key)
            .ok_or_else(|| Error::Unavailable(format!("no executor registered as {key}")))?;
        Ok((key, executor))
    }

    /// The messages a turn hands the model: the system prompt, when one is
    /// registered, then the session. The prompt is composed per turn and never
    /// stored in the session.
    async fn model_history(&self, session_id: &str, cwd: &str) -> Result<Vec<SessionMessage>> {
        let mut history = Vec::new();
        if let Some(prompt) = self.registry.system_prompt() {
            let scope = sdk::Scope { cwd: cwd.into(), session_id: session_id.into() };
            history.push(SessionMessage {
                id: String::new(), role: Role::System, content: prompt.compose(&scope, &[]),
                created_at: 0, tool_calls: Vec::new(),
            });
        }
        if !session_id.is_empty() {
            history.extend(self.sessions.history(session_id).await?);
        }
        Ok(history)
    }

    /// What the next turn of `session_id` would hand the model, resolved from
    /// the same registry, executor and history `start_run` uses.
    pub async fn preview(&self, session_id: &str, cwd: &str) -> Result<TurnPreview> {
        let (executor_key, executor) = self.executor()?;
        let tools = self.registry.tools();
        let tool_refs: Vec<&dyn Tool> = tools.iter().map(|t| t.as_ref()).collect();
        let history = self.model_history(session_id, cwd).await?;
        Ok(TurnPreview {
            model: self.registry.active_gateway().and_then(|g| g.default_model()),
            executor: executor_key,
            system: history.iter().filter(|m| m.role == Role::System).map(|m| m.content.clone()).collect(),
            tools: executor.definitions(&tool_refs),
            history,
        })
    }

    /// Start one turn. The runner is chosen from the registry; the runtime
    /// itself contains no agent logic. Nothing runs until the stream is polled.
    pub async fn start_run(
        &self,
        session_id: &str,
        cwd: &str,
        text: &str,
        model: Option<&str>,
        effort: Option<Effort>,
    ) -> Result<(JobHandle, RunStream)> {
        // Resolve every port before persisting the prompt, so a misconfigured
        // runtime fails the request instead of leaving an unanswered message.
        let runner = self.registry.active_runner()
            .ok_or_else(|| Error::Unavailable("no AgentRunner registered".into()))?;
        let gateway = self.registry.active_gateway()
            .ok_or_else(|| Error::Unavailable("no ModelGateway registered".into()))?;
        let (_, executor) = self.executor()?;
        // Fail closed: without a permission decision no turn may run tools.
        let permission = self.registry.permission()
            .ok_or_else(|| Error::Unavailable("no tool permission policy registered".into()))?;
        // Without it tool results would reach the model unbounded.
        let presentation = self.registry.presentation()
            .ok_or_else(|| Error::Unavailable("no tool presentation registered".into()))?;
        self.sessions.push(session_id, Role::User, text.into()).await?;

        let tools = self.registry.tools();
        let history = self.model_history(session_id, cwd).await?;
        let job_id = JobId::new(format!("j-{}", self.next_job_id.fetch_add(1, Ordering::SeqCst)));
        let control = Arc::new(TurnController::default());
        let (wake, events) = async_channel::unbounded();

        let cancellation = control.cancelled.clone();
        let tool_context = ToolContext {
            session_id: session_id.to_string(),
            cwd: cwd.to_string(),
            cancellation_token: Arc::new(move || cancellation.load(Ordering::SeqCst)),
            fs: self.fs.clone(),
        };

        let session = SessionId::new(session_id);
        let turn_session = session.clone();
        let turn_control: Arc<dyn TurnControl> = control.clone();
        let sink = ChannelSink { wake: wake.clone() };
        let cwd = cwd.to_string();
        let model = model.map(str::to_string);
        let turn: BoxFuture<'static, Result<()>> = Box::pin(async move {
            let tool_refs: Vec<&dyn Tool> = tools.iter().map(|t| t.as_ref()).collect();
            let ctx = TurnContext {
                session_id: turn_session.as_str(),
                cwd: &cwd,
                history: &history,
                gateway: gateway.as_ref(),
                tools: &tool_refs,
                model: model.as_deref(),
                effort,
                controller: turn_control,
                executor: executor.as_ref(),
                permission: permission.as_ref(),
                presentation: presentation.as_ref(),
                tool_context,
            };
            runner.run(&ctx, &sink).await
        });

        let stream = RunStream {
            events: Box::pin(events),
            turn: Turn::Running(turn),
            persisting: None,
            failure: None,
            cancelled: false,
            finished: false,
            sessions: self.sessions.clone(),
            session_id: session,
            job_id: job_id.clone(),
        };
        let handle = JobHandle { id: job_id, control, wake };
        Ok((handle, stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LoaderCtx;
    use futures_lite::StreamExt;
    use futures_lite::future::{block_on, pending};
    use protocol::SessionRow;
    use sdk::{
        AgentRunner, Chunk, ChunkStream, Contribution, Ctx, Disposer, ModelGateway, ModelInfo,
        PluginForm, ProviderInfo, RegistrationDecl, ResolverManifest, SystemPrompt,
        ToolExecutor, ToolOutput,
    };
    use serde_json::Value;
    use std::collections::HashMap;
    use std::future::ready;
    use std::sync::atomic::AtomicBool;

    /// In-memory session store. `fail_assistant` makes every assistant message unstorable.
    #[derive(Default)]
    struct TestSessions {
        rows: Mutex<HashMap<SessionId, (SessionRow, Vec<SessionMessage>)>>,
        fail_assistant: bool,
    }

    impl TestSessions {
        fn store(&self, id: &str, message: SessionMessage) -> Result<()> {
            if self.fail_assistant && message.role == Role::Assistant {
                return Err(Error::Unavailable("disk full".into()));
            }
            let mut rows = self.rows.lock().unwrap();
            let entry = rows.entry(id.into()).or_insert((
                SessionRow { id: id.into(), cwd: ".".into(), title: None, created_at: 0, updated_at: 0, message_count: 0 },
                Vec::new(),
            ));
            entry.1.push(message);
            Ok(())
        }
    }

    impl SessionStore for TestSessions {
        fn create<'a>(&'a self, cwd: &'a str) -> BoxFuture<'a, Result<SessionRow>> {
            let row = SessionRow { id: "s-0".into(), cwd: cwd.into(), title: None, created_at: 0, updated_at: 0, message_count: 0 };
            self.rows.lock().unwrap().insert(row.id.clone(), (row.clone(), Vec::new()));
            Box::pin(ready(Ok(row)))
        }
        fn push<'a>(&'a self, session_id: &'a str, role: Role, content: String) -> BoxFuture<'a, Result<()>> {
            let message = SessionMessage { id: String::new(), role, content, created_at: 0, tool_calls: Vec::new() };
            Box::pin(ready(self.store(session_id, message)))
        }
        fn append<'a>(&'a self, session_id: &'a str, message: SessionMessage) -> BoxFuture<'a, Result<()>> {
            Box::pin(ready(self.store(session_id, message)))
        }
        fn history<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, Result<Vec<SessionMessage>>> {
            let messages = self.rows.lock().unwrap().get(session_id).map(|e| e.1.clone()).unwrap_or_default();
            Box::pin(ready(Ok(messages)))
        }
        fn list<'a>(&'a self, cwd: Option<&'a str>) -> BoxFuture<'a, Result<Vec<SessionRow>>> {
            let rows = self.rows.lock().unwrap().values()
                .filter(|(r, _)| cwd.is_none_or(|c| r.cwd == c))
                .map(|(r, _)| r.clone()).collect();
            Box::pin(ready(Ok(rows)))
        }
    }

    struct NoFs;
    impl FsPort for NoFs {
        fn read<'a>(&'a self, _: &'a Path) -> BoxFuture<'a, Result<String>> {
            Box::pin(ready(Err(Error::PermissionDenied("no fs in tests".into()))))
        }
        fn write<'a>(&'a self, _: &'a Path, _: &'a str) -> BoxFuture<'a, Result<()>> {
            Box::pin(ready(Err(Error::PermissionDenied("no fs in tests".into()))))
        }
        fn list<'a>(&'a self, _: &'a Path) -> BoxFuture<'a, Result<Vec<String>>> {
            Box::pin(ready(Err(Error::PermissionDenied("no fs in tests".into()))))
        }
    }

    /// Passes results through unchanged.
    struct Verbatim;
    impl sdk::ToolPresentation for Verbatim {
        fn render_call(&self, name: &str, _: &Value) -> String { name.into() }
        fn render_result(&self, output: &ToolOutput) -> String { output.content.clone() }
        fn render_diagnostic(&self, error: &Error) -> String { error.to_string() }
    }

    struct TestExecutor;
    impl ToolExecutor for TestExecutor {
        fn name(&self) -> &str { "test" }
        fn execute<'a>(&'a self, t: &'a dyn Tool, a: Value, c: &'a ToolContext,
                       _p: &'a sdk::PermissionCheck) -> BoxFuture<'a, Result<ToolOutput>> {
            t.execute(a, c)
        }
        fn definitions(&self, _tools: &[&dyn Tool]) -> Vec<Value> { vec![] }
        fn dispatch<'a>(&'a self, _call: &'a str, _a: Value, _tools: &'a [&'a dyn Tool], _c: &'a ToolContext,
                        _p: &'a sdk::PermissionCheck) -> BoxFuture<'a, Result<ToolOutput>> {
            Box::pin(ready(Ok(ToolOutput::err("no tools in this fixture"))))
        }
    }

    struct TestGateway;
    impl ModelGateway for TestGateway {
        fn id(&self) -> &str { "g" }
        fn providers(&self) -> BoxFuture<'_, Result<Vec<ProviderInfo>>> { Box::pin(ready(Ok(vec![]))) }
        fn models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>>> { Box::pin(ready(Ok(vec![]))) }
        fn connect<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<()>> { Box::pin(ready(Ok(()))) }
        fn default_model(&self) -> Option<String> { Some("m".into()) }
        fn stream<'a>(&'a self, _: &'a str, _: &'a [SessionMessage], _: &'a [Value]) -> BoxFuture<'a, Result<ChunkStream>> {
            let chunks: Vec<Result<Chunk>> = vec![
                Ok(Chunk::TextDelta("hello ".into())),
                Ok(Chunk::TextDelta("world".into())),
                Ok(Chunk::Done),
            ];
            Box::pin(ready(Ok(Box::pin(futures_lite::stream::iter(chunks)) as ChunkStream)))
        }
    }

    fn assistant_answer() -> SessionMessage {
        SessionMessage { id: String::new(), role: Role::Assistant, content: "assistant answer".into(), created_at: 0, tool_calls: Vec::new() }
    }

    /// Emits one delta and one assistant message, then succeeds, or fails when asked.
    struct TestRunner {
        seen_steers: Arc<Mutex<Vec<String>>>,
        fail: bool,
    }
    impl AgentRunner for TestRunner {
        fn id(&self) -> &str { "r" }
        fn run<'a>(&'a self, tc: &'a TurnContext<'a>, sink: &'a dyn EventSink) -> BoxFuture<'a, Result<()>> {
            Box::pin(async move {
                self.seen_steers.lock().unwrap().extend(tc.controller.take_steers());
                sink.emit(Event::TextDelta { text: "assistant answer".into() });
                // A runner announces every message it adds; the runtime stores it.
                sink.emit(Event::MessageAdded { message: assistant_answer() });
                if self.fail { Err(Error::Internal("runner broke".into())) } else { Ok(()) }
            })
        }
    }

    /// Emits one delta, then waits forever. `dropped` is set when its future is dropped.
    struct Blocking {
        dropped: Arc<AtomicBool>,
    }
    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) { self.0.store(true, Ordering::SeqCst); }
    }
    impl AgentRunner for Blocking {
        fn id(&self) -> &str { "r" }
        fn run<'a>(&'a self, _: &'a TurnContext<'a>, sink: &'a dyn EventSink) -> BoxFuture<'a, Result<()>> {
            Box::pin(async move {
                let _flag = DropFlag(self.dropped.clone());
                sink.emit(Event::TextDelta { text: "working".into() });
                pending::<()>().await;
                Ok(())
            })
        }
    }

    fn fixture_with(runner: Box<dyn AgentRunner>, permission: bool, sessions: TestSessions)
        -> (JobManager, Arc<dyn SessionStore>) {
        let registry = Arc::new(Registry::default());
        registry.declare(ResolverManifest {
            id: "g".into(), name: "g".into(), version: "0".into(),
            form: PluginForm::Function,
            registrations: vec![RegistrationDecl::Gateway { name: "g".into() }],
            config_schema: None,
        });
        let mut ctx = LoaderCtx::new("g", registry.clone());
        let mut d = Disposer::default();
        d.push(ctx.effect(Contribution::Gateway { gateway: Box::new(TestGateway) }).unwrap());
        std::mem::forget(d);
        registry.declare(ResolverManifest {
            id: "r".into(), name: "r".into(), version: "0".into(),
            form: PluginForm::Function,
            registrations: vec![RegistrationDecl::Runner { name: "r".into() }],
            config_schema: None,
        });
        let mut ctx = LoaderCtx::new("r", registry.clone());
        let mut d = Disposer::default();
        d.push(ctx.effect(Contribution::Runner { runner }).unwrap());
        std::mem::forget(d);
        registry.declare(ResolverManifest {
            id: "x".into(), name: "x".into(), version: "0".into(),
            form: PluginForm::Function,
            registrations: vec![
                RegistrationDecl::Service { name: sdk::NATIVE_EXECUTOR.into() },
                RegistrationDecl::Service { name: sdk::TOOL_PERMISSION.into() },
                RegistrationDecl::Service { name: sdk::TOOL_PRESENTATION.into() },
            ],
            config_schema: None,
        });
        let mut ctx = LoaderCtx::new("x", registry.clone());
        let mut d = Disposer::default();
        let executor: Arc<dyn ToolExecutor> = Arc::new(TestExecutor);
        d.push(ctx.effect(Contribution::Service {
            name: sdk::NATIVE_EXECUTOR.into(),
            service: Arc::new(executor),
        }).unwrap());
        if permission {
            let allow: Arc<sdk::PermissionCheck> = Arc::new(|_: &str, _: &Value| Ok(()));
            d.push(ctx.effect(Contribution::Service {
                name: sdk::TOOL_PERMISSION.into(),
                service: Arc::new(allow),
            }).unwrap());
        }
        let verbatim: Arc<dyn sdk::ToolPresentation> = Arc::new(Verbatim);
        d.push(ctx.effect(Contribution::Service {
            name: sdk::TOOL_PRESENTATION.into(),
            service: Arc::new(verbatim),
        }).unwrap());
        std::mem::forget(d);

        let sessions: Arc<dyn SessionStore> = Arc::new(sessions);
        block_on(sessions.create(".")).unwrap();
        let jobs = JobManager::with_fs(registry, sessions.clone(), Arc::new(NoFs));
        (jobs, sessions)
    }

    fn fixture(runner: Box<dyn AgentRunner>) -> (JobManager, Arc<dyn SessionStore>) {
        fixture_with(runner, true, TestSessions::default())
    }

    fn test_runner() -> Box<dyn AgentRunner> {
        Box::new(TestRunner { seen_steers: Arc::new(Mutex::new(vec![])), fail: false })
    }

    fn finished_job(events: &[Event]) -> Option<&JobId> {
        match events.last() {
            Some(Event::JobFinished { job_id, .. }) => Some(job_id),
            _ => None,
        }
    }

    #[test]
    fn persists_user_prompt_and_assistant_reply() {
        let (jobs, sessions) = fixture(test_runner());
        let (_, stream) = block_on(jobs.start_run("s-0", ".", "user prompt", None, None)).unwrap();
        let events = block_on(stream.collect::<Vec<Event>>());
        assert!(finished_job(&events).is_some());
        let messages = block_on(sessions.history("s-0")).unwrap();
        assert!(messages.iter().any(|m| m.role == Role::User && m.content == "user prompt"));
        assert!(messages.iter().any(|m| m.role == Role::Assistant && m.content == "assistant answer"));
    }

    #[test]
    fn each_job_yields_only_its_own_terminal_event() {
        let (jobs, _) = fixture(test_runner());
        let (first, first_stream) = block_on(jobs.start_run("s-0", ".", "a", None, None)).unwrap();
        let (second, second_stream) = block_on(jobs.start_run("s-0", ".", "b", None, None)).unwrap();
        assert_ne!(first.id(), second.id());
        let second_events = block_on(second_stream.collect::<Vec<Event>>());
        let first_events = block_on(first_stream.collect::<Vec<Event>>());
        assert_eq!(finished_job(&first_events), Some(first.id()));
        assert_eq!(finished_job(&second_events), Some(second.id()));
        assert_eq!(first_events.len(), second_events.len());
    }

    #[test]
    fn without_a_permission_policy_no_turn_starts_and_no_prompt_is_stored() {
        let (jobs, sessions) = fixture_with(test_runner(), false, TestSessions::default());
        let err = block_on(jobs.start_run("s-0", ".", "hi", None, None)).err();
        assert_eq!(err, Some(Error::Unavailable("no tool permission policy registered".into())));
        assert!(block_on(sessions.history("s-0")).unwrap().is_empty());
    }

    #[test]
    fn only_a_registered_executor_can_be_selected() {
        let (jobs, _) = fixture(test_runner());
        assert_eq!(jobs.executor().unwrap().0, sdk::NATIVE_EXECUTOR);
        assert!(jobs.select_executor(sdk::PTC_EXECUTOR).is_err());
        assert!(jobs.select_executor(sdk::NATIVE_EXECUTOR).is_ok());
    }

    #[test]
    fn the_system_prompt_leads_the_turn_and_is_never_stored() {
        struct Fixed;
        impl SystemPrompt for Fixed {
            fn compose(&self, scope: &sdk::Scope, _: &[String]) -> String {
                format!("prompt for {}", scope.cwd)
            }
        }
        let (jobs, sessions) = fixture(test_runner());
        assert!(block_on(jobs.preview("s-0", "/p")).unwrap().system.is_empty(), "no prompt until one is registered");

        jobs.registry.declare(ResolverManifest {
            id: "sp".into(), name: "sp".into(), version: "0".into(),
            form: PluginForm::Function,
            registrations: vec![RegistrationDecl::Service { name: sdk::SYSTEM_PROMPT.into() }],
            config_schema: None,
        });
        let mut ctx = LoaderCtx::new("sp", jobs.registry.clone());
        let prompt: Arc<dyn SystemPrompt> = Arc::new(Fixed);
        std::mem::forget(ctx.effect(Contribution::Service {
            name: sdk::SYSTEM_PROMPT.into(),
            service: Arc::new(prompt),
        }).unwrap());

        block_on(sessions.push("s-0", Role::User, "hi".into())).unwrap();
        let preview = block_on(jobs.preview("s-0", "/p")).unwrap();
        assert_eq!(preview.system, ["prompt for /p"]);
        let roles: Vec<Role> = preview.history.iter().map(|m| m.role).collect();
        assert_eq!(roles, [Role::System, Role::User]);
        assert!(block_on(sessions.history("s-0")).unwrap().iter().all(|m| m.role != Role::System));
    }

    #[test]
    fn stream_ends_after_its_single_terminal_event() {
        let (jobs, _) = fixture(test_runner());
        let (_, mut stream) = block_on(jobs.start_run("s-0", ".", "hi", None, None)).unwrap();
        let mut events = Vec::new();
        while let Some(event) = block_on(stream.next()) {
            events.push(event);
        }
        assert!(finished_job(&events).is_some());
        let terminals = events.iter()
            .filter(|e| matches!(e, Event::JobFinished { .. } | Event::JobFailed { .. }))
            .count();
        assert_eq!(terminals, 1);
        assert!(block_on(stream.next()).is_none());
        assert!(block_on(stream.next()).is_none());
    }

    #[test]
    fn steer_reaches_the_runner_and_ids_are_unique() {
        let steers = Arc::new(Mutex::new(vec![]));
        let (jobs, _) = fixture(Box::new(TestRunner { seen_steers: steers.clone(), fail: false }));
        let (first, first_stream) = block_on(jobs.start_run("s-0", ".", "a", None, None)).unwrap();
        let (second, _second_stream) = block_on(jobs.start_run("s-0", ".", "b", None, None)).unwrap();
        assert_ne!(first.id(), second.id());
        assert!(first.id().as_str().starts_with("j-"));
        first.steer("mid-turn".into());
        block_on(first_stream.collect::<Vec<Event>>());
        assert_eq!(*steers.lock().unwrap(), vec!["mid-turn"]);
    }

    #[test]
    fn a_runner_error_fails_the_job() {
        let runner = Box::new(TestRunner { seen_steers: Arc::new(Mutex::new(vec![])), fail: true });
        let (jobs, _) = fixture(runner);
        let (_, stream) = block_on(jobs.start_run("s-0", ".", "hi", None, None)).unwrap();
        let events = block_on(stream.collect::<Vec<Event>>());
        assert!(matches!(events.last(), Some(Event::JobFailed { error, .. })
            if error == "internal error: runner broke"));
    }

    #[test]
    fn dropping_the_stream_mid_run_stops_the_runner() {
        let dropped = Arc::new(AtomicBool::new(false));
        let (jobs, _) = fixture(Box::new(Blocking { dropped: dropped.clone() }));
        let (_, mut stream) = block_on(jobs.start_run("s-0", ".", "hi", None, None)).unwrap();
        assert!(matches!(block_on(stream.next()), Some(Event::TextDelta { .. })));
        assert!(!dropped.load(Ordering::SeqCst), "the runner is still running");
        drop(stream);
        assert!(dropped.load(Ordering::SeqCst), "dropping the stream must drop the runner");
    }

    #[test]
    fn cancel_yields_job_failed_cancelled_then_ends() {
        let dropped = Arc::new(AtomicBool::new(false));
        let (jobs, _) = fixture(Box::new(Blocking { dropped: dropped.clone() }));
        let (handle, mut stream) = block_on(jobs.start_run("s-0", ".", "hi", None, None)).unwrap();
        assert!(matches!(block_on(stream.next()), Some(Event::TextDelta { .. })));
        handle.cancel();
        assert!(matches!(block_on(stream.next()), Some(Event::JobFailed { error, .. }) if error == "cancelled"));
        assert!(dropped.load(Ordering::SeqCst), "cancelling must drop the runner");
        assert!(block_on(stream.next()).is_none());
    }

    #[test]
    fn a_failing_append_fails_the_job() {
        let sessions = TestSessions { fail_assistant: true, ..TestSessions::default() };
        let (jobs, sessions) = fixture_with(test_runner(), true, sessions);
        let (_, stream) = block_on(jobs.start_run("s-0", ".", "hi", None, None)).unwrap();
        let events = block_on(stream.collect::<Vec<Event>>());
        assert_eq!(events.len(), 3, "delta, message, terminal");
        assert!(matches!(events.last(), Some(Event::JobFailed { error, .. })
            if error == "unavailable: disk full"));
        assert!(!block_on(sessions.history("s-0")).unwrap().iter().any(|m| m.role == Role::Assistant));
    }

    #[test]
    fn a_message_is_persisted_before_it_is_yielded() {
        let (jobs, sessions) = fixture(test_runner());
        let (_, mut stream) = block_on(jobs.start_run("s-0", ".", "hi", None, None)).unwrap();
        let mut saw_message = false;
        while let Some(event) = block_on(stream.next()) {
            if let Event::MessageAdded { message } = &event {
                let stored = block_on(sessions.history("s-0")).unwrap();
                assert!(stored.iter().any(|m| m.role == message.role && m.content == message.content));
                saw_message = true;
            }
        }
        assert!(saw_message);
    }
}
