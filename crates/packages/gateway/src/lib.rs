//! Multi-provider `ModelGateway`: live catalog, credential probe, persistent
//! defaults and SSE streaming. All provider traffic goes through the
//! `HttpClient` port the host injects; nothing here blocks.
//!
//! Host dependencies (`SecretVault`, `ConfigStore`, `HttpClient`) arrive through
//! `ctx.get(...)`; the package never imports a concrete persistence or transport
//! component.

mod codex;

use futures_lite::StreamExt;
use protocol::{CommandResult, CommandSpec, SessionMessage, ToolCallId};
use sdk::{
    BoxFuture, BoxStream, Chunk, ChunkStream, Config, ConfigStore, Contribution, Ctx, Disposer,
    Error, FunctionPlugin, HttpClient, HttpMethod, HttpRequest, HttpResponse, ModelGateway,
    ModelInfo, ProviderInfo, RegistrationDecl, ResolverManifest, Result, SecretVault,
    SlashCommandHandler,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::pin::Pin;
use locks::{lock, read, write};
use std::sync::{Arc, Mutex, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

const PROVIDER_KEY_PREFIX: &str = "gateway.key.";
const DEFAULT_MODEL_KEY: &str = "gateway.default_model";
/// Where a local llama.cpp server listens, overridable in the config store.
const LLAMACPP_URL_KEY: &str = "gateway.llamacpp.base_url";
const LLAMACPP_DEFAULT_URL: &str = "http://127.0.0.1:8080/v1";
const CACHE_TTL: Duration = Duration::from_secs(300);
/// Time to the reply head for catalog and credential requests.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// The most one reply may take in all. It is only there so that a connection the
/// server never ends does not hold its task for ever; how long the model may be
/// silent before it starts is [`STREAM_IDLE_SECS`].
const STREAM_CEILING: Duration = Duration::from_secs(3600);
/// How long a reply may go without a single byte before it is given up on. The
/// first byte of a reply from a local model can be minutes away, while it reads a
/// long prompt, so this is a setting: `gateway.stream_idle_secs`.
const STREAM_IDLE_SECS: u64 = 600;
const STREAM_IDLE_KEY: &str = "gateway.stream_idle_secs";

#[derive(Debug, Clone)]
struct Endpoint {
    name: String,
    base_url: String,
    /// The wire shape of its requests and replies.
    dialect: Dialect,
    auth: Auth,
}

/// How a provider knows who is asking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Auth {
    /// An API key. A local server works without one; a hosted provider does not.
    Key { env: &'static str, required: bool },
    /// The ChatGPT login stored by `codex login`. No key is asked for or kept.
    CodexLogin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dialect {
    OpenAi,
    Anthropic,
    /// OpenAI's Responses API, which the `codex` backend speaks.
    Responses,
}

/// The live model list, and when it was fetched.
type CatalogCache = RwLock<Option<(Instant, Vec<ModelInfo>)>>;

/// Cheap to clone: every clone shares the same state.
#[derive(Clone)]
pub struct Gateway {
    secrets: Arc<dyn SecretVault>,
    config: Arc<dyn ConfigStore>,
    http: Arc<dyn HttpClient>,
    endpoints: Arc<Vec<Endpoint>>,
    catalog: Arc<CatalogCache>,
    /// What a local server reported as its window, per endpoint, with the time
    /// it was asked: a server can be restarted with another size.
    windows: Arc<Mutex<HashMap<String, (Instant, u64)>>>,
    keys: Arc<Mutex<HashMap<String, String>>>,
    /// Where the ChatGPT login is stored; `None` without a home directory.
    codex_auth: Option<Arc<Path>>,
}

impl Gateway {
    pub fn new(secrets: Arc<dyn SecretVault>, config: Arc<dyn ConfigStore>, http: Arc<dyn HttpClient>) -> Self {
        let endpoints = vec![
            Endpoint {
                name: "openrouter".into(),
                base_url: "https://openrouter.ai/api/v1".into(),
                dialect: Dialect::OpenAi,
                auth: Auth::Key { env: "OPENROUTER_API_KEY", required: true },
            },
            Endpoint {
                name: "openai".into(),
                base_url: "https://api.openai.com/v1".into(),
                dialect: Dialect::OpenAi,
                auth: Auth::Key { env: "OPENAI_API_KEY", required: true },
            },
            Endpoint {
                name: "anthropic".into(),
                base_url: "https://api.anthropic.com/v1".into(),
                dialect: Dialect::Anthropic,
                auth: Auth::Key { env: "ANTHROPIC_API_KEY", required: true },
            },
            Endpoint {
                name: codex::NAME.into(),
                base_url: codex::BASE_URL.into(),
                dialect: Dialect::Responses,
                auth: Auth::CodexLogin,
            },
            // A llama.cpp `llama-server` (or any OpenAI-compatible local server).
            Endpoint {
                name: "llamacpp".into(),
                base_url: config.get(LLAMACPP_URL_KEY).ok().flatten()
                    .unwrap_or_else(|| LLAMACPP_DEFAULT_URL.into()),
                dialect: Dialect::OpenAi,
                auth: Auth::Key { env: "LLAMACPP_API_KEY", required: false },
            },
        ];
        Self {
            secrets,
            config,
            http,
            endpoints: Arc::new(endpoints),
            catalog: Arc::new(RwLock::new(None)),
            windows: Arc::new(Mutex::new(HashMap::new())),
            keys: Arc::new(Mutex::new(HashMap::new())),
            codex_auth: codex::auth_file().map(Arc::from),
        }
    }

    fn endpoint(&self, provider: &str) -> Result<&Endpoint> {
        self.endpoints.iter().find(|e| e.name == provider)
            .ok_or_else(|| Error::InvalidInput(format!("unknown provider {provider}")))
    }

    fn stream_idle_limit(&self) -> Duration {
        let secs = self.config.get(STREAM_IDLE_KEY).ok().flatten()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(STREAM_IDLE_SECS);
        Duration::from_secs(secs)
    }

    /// The window a llama.cpp server was started with, as last fetched. No IO:
    /// [`Gateway::refresh_window`] fetches it on the async paths.
    fn cached_window(&self, endpoint: &Endpoint) -> u64 {
        lock(&self.windows)
            .get(&endpoint.name).map_or(0, |(_, n)| *n)
    }

    /// Asks a llama.cpp server for its window once the last answer is old. Its
    /// model list carries no sizes, but `/props` says it, and it is the size in
    /// use, not the one the model was trained for. A failure is remembered as 0
    /// for the same time, so a dead server is not asked on every call.
    async fn refresh_window(&self, endpoint: &Endpoint) {
        let fresh = lock(&self.windows)
            .get(&endpoint.name)
            .is_some_and(|(at, _)| at.elapsed() < CACHE_TTL);
        if fresh {
            return;
        }
        let root = endpoint.base_url.trim_end_matches('/').trim_end_matches("/v1");
        let n = match self.get_body(&format!("{root}/props"), Vec::new(), CONNECT_TIMEOUT).await {
            Ok(body) => serde_json::from_slice::<Value>(&body).map_or(0, |props| props_window(&props)),
            Err(_) => 0,
        };
        lock(&self.windows)
            .insert(endpoint.name.clone(), (Instant::now(), n));
    }

    fn key(&self, provider: &str) -> Result<String> {
        if let Some(k) = lock(&self.keys).get(provider) {
            return Ok(k.clone());
        }
        if let Some(k) = self.secrets.get(&format!("{PROVIDER_KEY_PREFIX}{provider}"))? {
            return Ok(k);
        }
        match self.endpoint(provider)?.auth {
            // A keyless endpoint is called without an Authorization header.
            Auth::Key { required: false, .. } => Ok(String::new()),
            Auth::Key { env, required: true } => {
                Err(Error::AuthRequired { provider: format!("{provider} (set {env})") })
            }
            Auth::CodexLogin => Err(Error::InvalidInput(format!("{provider} has no API key"))),
        }
    }

    /// What identifies the user on a request to `endpoint`.
    async fn credentials(&self, endpoint: &Endpoint) -> Result<Vec<(String, String)>> {
        match endpoint.auth {
            Auth::Key { .. } => Ok(auth_headers(&self.key(&endpoint.name)?)),
            Auth::CodexLogin if self.codex_connected()? => self.codex_login().await,
            Auth::CodexLogin => Err(Error::AuthRequired { provider: "codex (use /connect codex)".into() }),
        }
    }

    fn codex_connected(&self) -> Result<bool> {
        Ok(self.config.get(codex::CONNECTED_KEY)?.as_deref() == Some("true"))
    }

    async fn codex_login(&self) -> Result<Vec<(String, String)>> {
        let path = self.codex_auth.clone()
            .ok_or_else(|| Error::Unavailable("no home directory to find the ChatGPT login in".into()))?;
        blocking::unblock(move || codex::login_headers(&path)).await
    }

    /// `openai/x` and `anthropic/x` are also OpenRouter ids: they go to the
    /// provider directly only when that provider has a key, else to OpenRouter.
    /// `codex/x` is no OpenRouter id: it never falls back to a paid key.
    fn resolve_provider(&self, model: &str) -> Result<&Endpoint> {
        if model.split_once('/').is_some_and(|(provider, _)| provider == codex::NAME) {
            return self.endpoint(codex::NAME);
        }
        if let Some((provider, _)) = model.split_once('/')
            && self.endpoints.iter().any(|e| e.name == provider)
            && self.key(provider).is_ok()
        {
            return self.endpoint(provider);
        }
        self.endpoint("openrouter")
    }

    /// A GET that must answer 2xx; the body is read whole.
    async fn get_body(&self, url: &str, headers: Vec<(String, String)>, timeout: Duration) -> Result<Vec<u8>> {
        let response = self.http.send(HttpRequest {
            method: HttpMethod::Get,
            url: url.into(),
            headers,
            body: Vec::new(),
            timeout: Some(timeout),
        }).await?;
        if let Some(err) = status_error(response.status) {
            return Err(err);
        }
        read_body(response).await
    }
}

impl Gateway {
    fn provider_list(&self) -> Result<Vec<ProviderInfo>> {
        self.endpoints.iter().map(|e| {
            let (configured, api_key_env) = match e.auth {
                Auth::Key { env, required } => {
                    let stored = self.secrets.get(&format!("{PROVIDER_KEY_PREFIX}{}", e.name))?;
                    (!required || stored.is_some(), Some(env.to_string()))
                }
                Auth::CodexLogin => (self.codex_connected()?, None),
            };
            Ok(ProviderInfo {
                id: e.name.clone(),
                name: e.name.clone(),
                base_url: e.base_url.clone(),
                configured,
                api_key_env,
            })
        }).collect()
    }

    async fn catalog(&self) -> Result<Vec<ModelInfo>> {
        let fresh = {
            let cache = read(&self.catalog);
            cache.as_ref().filter(|(at, _)| at.elapsed() < CACHE_TTL).map(|(_, list)| list.clone())
        };
        if let Some(list) = fresh {
            return Ok(list);
        }
        let mut out = Vec::new();
        let mut last_error = None;
        for endpoint in self.endpoints.iter() {
            let headers = match self.credentials(endpoint).await {
                Ok(headers) => headers,
                Err(Error::AuthRequired { .. }) => continue,
                // An unreadable login must not hide the other providers.
                Err(e) if endpoint.auth == Auth::CodexLogin => {
                    last_error = Some(e);
                    continue;
                }
                Err(e) => return Err(e),
            };
            if endpoint.name == "llamacpp" {
                self.refresh_window(endpoint).await;
            }
            match self.get_body(&models_url(endpoint), headers, CONNECT_TIMEOUT).await {
                Ok(body) if endpoint.auth == Auth::CodexLogin => out.extend(codex::models(&body)),
                Ok(body) => {
                    if let Ok(list) = serde_json::from_slice::<ModelsResponse>(&body) {
                        for m in list.data {
                            let id = if endpoint.name == "openrouter" {
                                m.id.clone()
                            } else {
                                format!("{}/{}", endpoint.name, m.id)
                            };
                            out.push(ModelInfo {
                                id,
                                provider: endpoint.name.clone(),
                                context_limit: m.context_window.unwrap_or(0),
                            });
                        }
                    }
                }
                Err(e) => last_error = Some(e),
            }
        }
        if out.is_empty() {
            return Err(last_error.unwrap_or(Error::Unavailable("no model catalog".into())));
        }
        *write(&self.catalog) = Some((Instant::now(), out.clone()));
        Ok(out)
    }

    async fn connect_now(&self, provider: &str, key: &str) -> Result<()> {
        let endpoint = self.endpoint(provider)?.clone();
        let headers = match endpoint.auth {
            Auth::Key { .. } => auth_headers(key),
            Auth::CodexLogin if key.is_empty() => self.codex_login().await?,
            Auth::CodexLogin => return Err(Error::InvalidInput(
                "codex uses your ChatGPT login, not an API key; for a key use /connect openai".into(),
            )),
        };
        let response = self.http.send(HttpRequest {
            method: HttpMethod::Get,
            url: models_url(&endpoint),
            headers,
            body: Vec::new(),
            timeout: Some(CONNECT_TIMEOUT),
        }).await?;
        if let Some(err) = status_error(response.status) {
            return Err(refused(&endpoint, err));
        }
        match endpoint.auth {
            Auth::Key { .. } => {
                self.secrets.set(&format!("{PROVIDER_KEY_PREFIX}{provider}"), key)?;
                lock(&self.keys).insert(provider.into(), key.into());
            }
            Auth::CodexLogin => self.config.set(codex::CONNECTED_KEY, "true")?,
        }
        *write(&self.catalog) = None;
        Ok(())
    }

    /// Sends one chat request and checks its status. The reply's body is then
    /// read as the provider sends it, so the runner (and the screen) get each
    /// token when it is generated.
    async fn open_stream(&self, model: &str, messages: &[SessionMessage], tools: &[Value]) -> Result<ChunkStream> {
        let endpoint = self.resolve_provider(model)?.clone();
        if endpoint.name == "llamacpp" {
            self.refresh_window(&endpoint).await;
        }
        let mut headers = self.credentials(&endpoint).await?;
        // OpenRouter ids keep their vendor prefix; a direct provider drops it.
        let wire_model = if endpoint.name == "openrouter" {
            model
        } else {
            model.split_once('/').map(|(_, m)| m).unwrap_or(model)
        };
        let body = match endpoint.dialect {
            Dialect::OpenAi => openai_body(wire_model, messages, tools),
            // Anthropic takes system instructions as a top-level field, not a message.
            Dialect::Anthropic => json!({
                "model": wire_model,
                "stream": true,
                "max_tokens": 8192,
                "system": messages.iter().filter(|m| m.role == protocol::Role::System)
                    .map(|m| m.content.as_str()).collect::<Vec<_>>().join("\n\n"),
                "messages": messages.iter().filter(|m| m.role != protocol::Role::System)
                    .map(|m| json!({"role": role_name(m.role), "content": m.content})).collect::<Vec<_>>(),
            }),
            Dialect::Responses => codex::body(wire_model, messages, tools),
        };
        let path = match endpoint.dialect {
            Dialect::OpenAi | Dialect::Anthropic => "chat/completions",
            Dialect::Responses => "responses",
        };
        let url = format!("{}/{path}", endpoint.base_url);
        let idle = self.stream_idle_limit();
        headers.push(("Content-Type".into(), "application/json".into()));
        let payload = serde_json::to_vec(&body).map_err(|e| Error::Internal(e.to_string()))?;
        // The wait for the reply to start is the silence that is given up on.
        let response = self.http.send(HttpRequest {
            method: HttpMethod::Post,
            url,
            headers,
            body: payload,
            timeout: Some(idle),
        }).await.map_err(|e| open_error(e, idle))?;
        if let Some(err) = status_error(response.status) {
            return Err(refused(&endpoint, err));
        }
        Ok(Box::pin(Replies::new(response.body, endpoint.dialect, idle)))
    }
}

impl ModelGateway for Gateway {
    fn id(&self) -> &str { "gateway" }

    fn providers(&self) -> BoxFuture<'_, Result<Vec<ProviderInfo>>> {
        let gateway = self.clone();
        Box::pin(async move { gateway.provider_list() })
    }

    fn models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>>> {
        let gateway = self.clone();
        Box::pin(async move { gateway.catalog().await })
    }

    fn connect<'a>(&'a self, provider: &'a str, key: &'a str) -> BoxFuture<'a, Result<()>> {
        let gateway = self.clone();
        Box::pin(async move { gateway.connect_now(provider, key).await })
    }

    fn default_model(&self) -> Option<String> {
        self.config.get(DEFAULT_MODEL_KEY).ok().flatten()
    }

    /// Only what earlier calls learned: the llama.cpp window, or the catalog's
    /// entry. `models()` and `stream()` fetch them.
    fn context_limit(&self, model: &str) -> u64 {
        let Ok(endpoint) = self.resolve_provider(model) else { return 0 };
        if endpoint.name == "llamacpp" {
            return self.cached_window(endpoint);
        }
        read(&self.catalog)
            .as_ref()
            .and_then(|(_, list)| list.iter().find(|m| m.id == model))
            .map_or(0, |m| m.context_limit)
    }

    fn stream<'a>(
        &'a self,
        model: &'a str,
        messages: &'a [SessionMessage],
        tools: &'a [Value],
    ) -> BoxFuture<'a, Result<ChunkStream>> {
        let gateway = self.clone();
        let (model, messages, tools) = (model.to_owned(), messages.to_vec(), tools.to_vec());
        Box::pin(async move { gateway.open_stream(&model, &messages, &tools).await })
    }
}

/// Bearer key header, or nothing at all for a keyless local server.
fn auth_headers(key: &str) -> Vec<(String, String)> {
    if key.is_empty() {
        Vec::new()
    } else {
        vec![("Authorization".into(), format!("Bearer {key}"))]
    }
}

/// The error a status code stands for; `None` for 2xx.
fn status_error(status: u16) -> Option<Error> {
    match status {
        200..=299 => None,
        401 | 403 => Some(Error::AuthRequired { provider: "provider".into() }),
        429 => Some(Error::RateLimited { provider: "provider".into(), retry_after: None }),
        400..=499 => Some(Error::InvalidInput(format!("provider rejected request ({status})"))),
        _ => Some(Error::Unavailable(format!("provider answered with status {status}"))),
    }
}

/// A refusal, naming the provider that asked for other credentials.
fn refused(endpoint: &Endpoint, error: Error) -> Error {
    match (error, endpoint.auth) {
        (Error::AuthRequired { .. }, Auth::CodexLogin) => codex::auth_required("login refused"),
        (Error::AuthRequired { .. }, Auth::Key { .. }) => Error::AuthRequired { provider: endpoint.name.clone() },
        (other, _) => other,
    }
}

fn models_url(endpoint: &Endpoint) -> String {
    match endpoint.auth {
        Auth::Key { .. } => format!("{}/models", endpoint.base_url),
        Auth::CodexLogin => codex::models_url(&endpoint.base_url),
    }
}

async fn read_body(response: HttpResponse) -> Result<Vec<u8>> {
    let mut body = response.body;
    let mut out = Vec::new();
    while let Some(part) = body.next().await {
        out.extend(part?);
    }
    Ok(out)
}

/// A request that failed before its reply started. Silence past the idle limit
/// is named as such, with the setting that controls it.
fn open_error(error: Error, idle: Duration) -> Error {
    if let Error::Timeout { .. } = error {
        return Error::Unavailable(format!(
            "no answer from the model for {} s (setting {STREAM_IDLE_KEY})",
            idle.as_secs()
        ));
    }
    error
}

/// The live reply as chunks. A piece of the body is read only when the chunks
/// it carries are asked for, and a line split across pieces waits for its end.
/// Silence between pieces past the idle limit ends the reply with an error that
/// names the setting; so does a reply that runs past the ceiling. Dropping it
/// drops the body, which cancels the request.
struct Replies {
    body: BoxStream<'static, Result<Vec<u8>>>,
    /// Bytes of a line not yet complete.
    line: Vec<u8>,
    parser: SseParser,
    ready: VecDeque<Result<Chunk>>,
    ended: bool,
    idle: Duration,
    silence: futures_timer::Delay,
    started: Instant,
}

impl Replies {
    fn new(body: BoxStream<'static, Result<Vec<u8>>>, dialect: Dialect, idle: Duration) -> Self {
        Self {
            body,
            line: Vec::new(),
            parser: SseParser::new(dialect),
            ready: VecDeque::new(),
            ended: false,
            idle,
            silence: futures_timer::Delay::new(idle),
            started: Instant::now(),
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        self.line.extend_from_slice(bytes);
        while let Some(end) = self.line.iter().position(|b| *b == b'\n') {
            let raw: Vec<u8> = self.line.drain(..=end).collect();
            let text = String::from_utf8_lossy(&raw);
            let chunks = self.parser.line(text.trim_end_matches(['\r', '\n']));
            self.ready.extend(chunks);
        }
    }
}

impl futures_core::Stream for Replies {
    type Item = Result<Chunk>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(chunk) = this.ready.pop_front() {
                return Poll::Ready(Some(chunk));
            }
            if this.ended {
                return Poll::Ready(None);
            }
            if this.started.elapsed() > STREAM_CEILING {
                this.ended = true;
                this.ready.push_back(Err(Error::Unavailable(format!(
                    "the reply ran past {} s",
                    STREAM_CEILING.as_secs()
                ))));
                continue;
            }
            match this.body.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(bytes))) => {
                    this.silence = futures_timer::Delay::new(this.idle);
                    this.feed(&bytes);
                    // `[DONE]` ends the reply: nothing after it is read.
                    if this.parser.done {
                        this.ended = true;
                    }
                }
                Poll::Ready(Some(Err(e))) => {
                    this.ended = true;
                    this.ready.push_back(Err(Error::Unavailable(format!("stream interrupted: {e}"))));
                }
                Poll::Ready(None) => {
                    this.ended = true;
                    if !this.line.is_empty() {
                        let raw = std::mem::take(&mut this.line);
                        let text = String::from_utf8_lossy(&raw);
                        let chunks = this.parser.line(text.trim_end_matches(['\r', '\n']));
                        this.ready.extend(chunks);
                    }
                    let tail = this.parser.finish();
                    this.ready.extend(tail);
                }
                Poll::Pending => {
                    if Pin::new(&mut this.silence).poll(cx).is_ready() {
                        this.ended = true;
                        this.ready.push_back(Err(Error::Unavailable(format!(
                            "no data from the model for {} s (setting {STREAM_IDLE_KEY})",
                            this.idle.as_secs()
                        ))));
                        continue;
                    }
                    return Poll::Pending;
                }
            }
        }
    }
}

#[derive(Deserialize)]
struct ModelsResponse {
    #[serde(default)]
    data: Vec<ModelEntry>,
}

#[derive(Deserialize)]
struct ModelEntry {
    id: String,
    #[serde(default)]
    context_window: Option<u64>,
}

/// `n_ctx` out of a llama.cpp `/props` reply, 0 when it is not there.
fn props_window(props: &Value) -> u64 {
    props["default_generation_settings"]["n_ctx"].as_u64().unwrap_or(0)
}

/// An OpenAI-compatible chat request. Tool definitions are wrapped as
/// functions and left out when there are none; an assistant message carries its
/// tool calls, and a tool message names the call it answers.
fn openai_body(model: &str, messages: &[SessionMessage], tools: &[Value]) -> Value {
    let messages: Vec<Value> = messages.iter().map(|m| {
        let mut out = json!({"role": role_name(m.role), "content": m.content});
        if !m.tool_calls.is_empty() {
            out["tool_calls"] = m.tool_calls.iter().map(|c| json!({
                "id": c.id,
                "type": "function",
                "function": {"name": c.name, "arguments": c.arguments},
            })).collect();
        }
        if m.role == protocol::Role::Tool {
            out["tool_call_id"] = json!(m.id);
        }
        out
    }).collect();
    let mut body = json!({
        "model": model,
        "stream": true,
        "stream_options": {"include_usage": true},
        "messages": messages,
    });
    if !tools.is_empty() {
        body["tools"] = tools.iter().map(|t| json!({"type": "function", "function": t})).collect();
    }
    body
}

fn role_name(role: protocol::Role) -> &'static str {
    match role {
        protocol::Role::User => "user",
        protocol::Role::Assistant => "assistant",
        protocol::Role::System => "system",
        protocol::Role::Tool => "tool",
    }
}

/// SSE lines → SDK chunks, one line at a time. Tool arguments arrive as
/// partial JSON strings and are forwarded verbatim; the runner joins them per
/// call id.
struct SseParser {
    dialect: Dialect,
    /// OpenAI sends a call's id only in its first delta; later deltas carry
    /// just the call's `index`. Every chunk is given the id of its index.
    call_ids: HashMap<u64, String>,
    /// `Done` was produced: nothing after it counts.
    done: bool,
    /// Inside an inline `<think…>` block of the answer text.
    in_think: bool,
    /// The start of what may be a think tag split across chunks.
    carry: String,
}

impl SseParser {
    fn new(dialect: Dialect) -> Self {
        Self { dialect, call_ids: HashMap::new(), done: false, in_think: false, carry: String::new() }
    }

    /// The chunks one line of the body carries.
    fn line(&mut self, line: &str) -> Vec<Result<Chunk>> {
        let mut out = Vec::new();
        if self.done {
            return out;
        }
        let Some(data) = line.strip_prefix("data:") else { return out };
        let data = data.trim();
        if data == "[DONE]" {
            out.extend(self.end());
            return out;
        }
        let Ok(value) = serde_json::from_str::<Value>(data) else { return out };
        if value.get("error").is_some() {
            out.push(Err(map_provider_error(&value)));
            return out;
        }
        match self.dialect {
            Dialect::OpenAi => {
                if let Some(usage) = value.get("usage").filter(|u| u.is_object()) {
                    out.push(Ok(Chunk::Usage {
                        input_tokens: usage["prompt_tokens"].as_u64().unwrap_or(0),
                        output_tokens: usage["completion_tokens"].as_u64().unwrap_or(0),
                    }));
                }
                let Some(choices) = value.get("choices").and_then(Value::as_array) else { return out };
                for choice in choices {
                    let delta = &choice["delta"];
                    if let Some(t) = delta["content"].as_str() {
                        out.extend(self.content(t).into_iter().map(Ok));
                    }
                    if let Some(t) = delta["reasoning_content"].as_str()
                        && !t.is_empty()
                    {
                        out.push(Ok(Chunk::Thinking(t.into())));
                    }
                    if let Some(calls) = delta["tool_calls"].as_array() {
                        for call in calls {
                            let index = call["index"].as_u64().unwrap_or(0);
                            let id = match call["id"].as_str().filter(|id| !id.is_empty()) {
                                Some(id) => {
                                    self.call_ids.insert(index, id.to_string());
                                    id.to_string()
                                }
                                None => self.call_ids.get(&index).cloned()
                                    .unwrap_or_else(|| format!("call-{index}")),
                            };
                            let name = call["function"]["name"].as_str().map(str::to_string);
                            let args = call["function"]["arguments"].as_str().unwrap_or_default().to_string();
                            out.push(Ok(Chunk::ToolCallChunk { id: ToolCallId::new(id), name, arguments_delta: args }));
                        }
                    }
                    if choice.get("finish_reason").and_then(Value::as_str) == Some("length") {
                        out.extend(self.end());
                    }
                }
            }
            Dialect::Anthropic => {
                match value["type"].as_str().unwrap_or_default() {
                    "content_block_delta" => {
                        let d = &value["delta"];
                        if d["type"].as_str() == Some("text_delta")
                            && let Some(t) = d["text"].as_str()
                        {
                            out.push(Ok(Chunk::TextDelta(t.into())));
                        }
                    }
                    "message_delta" => {
                        if let Some(u) = value["usage"]["output_tokens"].as_u64() {
                            out.push(Ok(Chunk::Usage { input_tokens: 0, output_tokens: u }));
                        }
                    }
                    "message_stop" => out.extend(self.end()),
                    _ => {}
                }
            }
            Dialect::Responses => out.extend(self.responses_event(&value)),
        }
        out
    }

    /// One Responses event. A call is announced with its id and name; its
    /// argument deltas then carry only the item's `output_index`.
    fn responses_event(&mut self, value: &Value) -> Vec<Result<Chunk>> {
        let index = value["output_index"].as_u64().unwrap_or(0);
        let delta = value["delta"].as_str().unwrap_or_default();
        match value["type"].as_str().unwrap_or_default() {
            "response.output_text.delta" => vec![Ok(Chunk::TextDelta(delta.into()))],
            "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => {
                vec![Ok(Chunk::Thinking(delta.into()))]
            }
            "response.output_item.added" if value["item"]["type"] == "function_call" => {
                let id = value["item"]["call_id"].as_str()
                    .map_or_else(|| format!("call-{index}"), str::to_string);
                self.call_ids.insert(index, id.clone());
                vec![Ok(Chunk::ToolCallChunk {
                    id: ToolCallId::new(id),
                    name: value["item"]["name"].as_str().map(str::to_string),
                    arguments_delta: String::new(),
                })]
            }
            "response.function_call_arguments.delta" => {
                let id = self.call_ids.get(&index).cloned().unwrap_or_else(|| format!("call-{index}"));
                vec![Ok(Chunk::ToolCallChunk { id: ToolCallId::new(id), name: None, arguments_delta: delta.into() })]
            }
            "response.failed" => vec![Err(map_provider_error(&value["response"]))],
            "error" => vec![Err(map_provider_error(value))],
            "response.completed" | "response.incomplete" => {
                let usage = &value["response"]["usage"];
                let mut out = Vec::new();
                if usage.is_object() {
                    out.push(Ok(Chunk::Usage {
                        input_tokens: usage["input_tokens"].as_u64().unwrap_or(0),
                        output_tokens: usage["output_tokens"].as_u64().unwrap_or(0),
                    }));
                }
                out.extend(self.end());
                out
            }
            _ => Vec::new(),
        }
    }

    /// The body ended: a stream that never said it was done still is.
    fn finish(&mut self) -> Vec<Result<Chunk>> {
        if self.done { Vec::new() } else { self.end() }
    }

    /// Text held back as a possible tag start, then `Done`.
    fn end(&mut self) -> Vec<Result<Chunk>> {
        self.done = true;
        let mut out = Vec::new();
        let held = std::mem::take(&mut self.carry);
        if !held.is_empty() {
            out.push(Ok(self.text(held)));
        }
        out.push(Ok(Chunk::Done));
        out
    }

    fn text(&self, text: String) -> Chunk {
        if self.in_think { Chunk::Thinking(text) } else { Chunk::TextDelta(text) }
    }

    /// Answer text, with inline reasoning moved out of it. Some models write
    /// their reasoning in the content as `<think>…</think>` (the opening tag
    /// is often in the prompt template, so only the closing one appears), and
    /// some tag variants carry a suffix (`</think:6124c78e>`). Inside a think
    /// block the text is `Thinking`; the tags themselves are dropped; any
    /// other `<` is ordinary text. A tag split across chunks is held back
    /// until it can be told apart.
    fn content(&mut self, delta: &str) -> Vec<Chunk> {
        const OPEN: &str = "<think";
        const CLOSE: &str = "</think";
        // Longest tag kept waiting for its `>`: a suffix like `:6124c78e` fits.
        const MAX_TAG: usize = 64;
        let mut rest = std::mem::take(&mut self.carry);
        rest.push_str(delta);
        let mut out = Vec::new();
        let mut plain = String::new();
        while let Some(lt) = rest.find('<') {
            plain.push_str(&rest[..lt]);
            let tail = &rest[lt..];
            let tag = [OPEN, CLOSE].into_iter().find(|t| tail.starts_with(t));
            let prefix_of_tag = OPEN.starts_with(tail) || CLOSE.starts_with(tail);
            match (tag, tail.find('>')) {
                // `<think…>` or `</think…>` complete: `think`, then `>` or `:suffix>`.
                (Some(name), Some(gt)) if matches!(tail[name.len()..].chars().next(), Some('>' | ':')) => {
                    if !plain.is_empty() {
                        out.push(self.text(std::mem::take(&mut plain)));
                    }
                    self.in_think = name == OPEN;
                    rest = tail[gt + 1..].to_string();
                }
                // Not yet decidable: hold it for the next chunk.
                (Some(_), None) if tail.len() < MAX_TAG => {
                    self.carry = tail.to_string();
                    rest = String::new();
                    break;
                }
                (None, _) if prefix_of_tag => {
                    self.carry = tail.to_string();
                    rest = String::new();
                    break;
                }
                // Any other `<`.
                _ => {
                    plain.push('<');
                    rest = tail[1..].to_string();
                }
            }
        }
        plain.push_str(&rest);
        if !plain.is_empty() {
            out.push(self.text(plain));
        }
        out
    }
}

/// A whole SSE body at once. The streaming path and the tests share the parser.
#[cfg(test)]
fn parse_sse(raw: &str, dialect: Dialect) -> Vec<Result<Chunk>> {
    let mut parser = SseParser::new(dialect);
    let mut out: Vec<Result<Chunk>> = raw.lines().flat_map(|l| parser.line(l)).collect();
    out.extend(parser.finish());
    out
}

fn map_provider_error(value: &Value) -> Error {
    let message = value["error"]["message"].as_str()
        .or_else(|| value["message"].as_str())
        .unwrap_or("provider error");
    let status = value["error"]["status"].as_u64().unwrap_or(0);
    if status == 401 || message.contains("authentication") {
        Error::AuthRequired { provider: "provider".into() }
    } else if status == 429 || message.contains("rate limit") {
        Error::RateLimited { provider: "provider".into(), retry_after: None }
    } else {
        Error::Unavailable(message.into())
    }
}

/// `/model <ref>` — validates against the live catalog and persists the choice.
struct ModelCommand {
    gateway: Gateway,
}

impl SlashCommandHandler for ModelCommand {
    fn spec(&self) -> CommandSpec {
        CommandSpec {
            name: "model".into(),
            description: "Show or change the active model".into(),
            args_schema: Some(json!({"type": "string"})),
            subcommands: vec![],
            owner: Some("gateway".into()),
        }
    }

    fn execute<'a>(&'a self, ctx: &'a sdk::CommandContext) -> BoxFuture<'a, Result<CommandResult>> {
        Box::pin(async move {
            if ctx.arg.is_empty() {
                return Ok(CommandResult {
                    text: self.gateway.default_model().unwrap_or_else(|| "none".into()),
                    session_id: None,
                });
            }
            let ref_ = ctx.arg.trim();
            let valid = self.gateway.models().await?.iter().any(|m| m.id == ref_);
            if !valid {
                return Err(Error::InvalidInput(format!("unknown model {ref_}")));
            }
            self.gateway.config.set(DEFAULT_MODEL_KEY, ref_)?;
            Ok(CommandResult { text: ref_.into(), session_id: None })
        })
    }
}

/// `/connect <provider> [key]` — probes the provider and persists the key.
/// `codex` takes none: it uses the ChatGPT login.
struct ConnectCommand {
    gateway: Gateway,
}

impl SlashCommandHandler for ConnectCommand {
    fn spec(&self) -> CommandSpec {
        CommandSpec {
            name: "connect".into(),
            description: "Connect a provider with an API key".into(),
            args_schema: Some(json!({"type": "object", "properties": {
                "provider": {"type": "string"}, "key": {"type": "string"}
            }})),
            subcommands: vec![],
            owner: Some("gateway".into()),
        }
    }

    fn execute<'a>(&'a self, ctx: &'a sdk::CommandContext) -> BoxFuture<'a, Result<CommandResult>> {
        Box::pin(async move {
            let mut parts = ctx.arg.split_whitespace();
            let provider = parts.next().ok_or_else(|| {
                Error::InvalidInput("usage: /connect <provider> <key>".into())
            })?;
            let key = match (parts.next(), self.gateway.endpoint(provider)?.auth) {
                (Some(key), _) => key,
                (None, Auth::CodexLogin) => "",
                (None, Auth::Key { .. }) => {
                    return Err(Error::InvalidInput("usage: /connect <provider> <key>".into()));
                }
            };
            self.gateway.connect(provider, key).await?;
            // A successful connection with no explicit model must still leave a
            // usable default: resolve the live catalog and pin its first entry.
            let mut text = format!("connected {provider}");
            if self.gateway.default_model().is_none() {
                match self.gateway.models().await {
                    Ok(models) if !models.is_empty() => {
                        let first = models[0].id.clone();
                        self.gateway.config.set(DEFAULT_MODEL_KEY, &first)?;
                        text.push_str(&format!("; model {first}"));
                    }
                    Ok(_) => text.push_str("; no models available, use /model"),
                    Err(e) => text.push_str(&format!("; catalog unavailable: {e}")),
                }
            }
            Ok(CommandResult { text, session_id: None })
        })
    }
}

pub struct GatewayPlugin;

impl FunctionPlugin for GatewayPlugin {
    fn manifest(&self) -> ResolverManifest {
        ResolverManifest {
            id: "gateway".into(),
            name: "gateway".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            registrations: vec![
                RegistrationDecl::Gateway { name: "gateway".into() },
                RegistrationDecl::Command { name: "model".into() },
                RegistrationDecl::Command { name: "connect".into() },
            ],
            config_schema: None,
            inject: vec![
                sdk::SECRET_VAULT.name().into(),
                sdk::CONFIG_STORE.name().into(),
                sdk::HTTP_CLIENT.name().into(),
            ],
        }
    }

    fn apply(&self, _config: &Config, ctx: &mut dyn Ctx) -> Result<Disposer> {
        // Listed in `inject`, so the lifecycle applies this only once all three exist.
        let missing = |what: &str| Error::Unavailable(format!("gateway needs {what}"));
        let secrets = ctx.get(&sdk::SECRET_VAULT).ok_or_else(|| missing("a secret vault"))?;
        let config = ctx.get(&sdk::CONFIG_STORE).ok_or_else(|| missing("a config store"))?;
        let http = ctx.get(&sdk::HTTP_CLIENT).ok_or_else(|| missing("an HTTP client"))?;

        let gateway = Gateway::new(secrets, config, http);
        let mut d = Disposer::default();
        d.push(ctx.effect(Contribution::Gateway {
            gateway: Box::new(gateway.clone()),
        })?);
        d.push(ctx.effect(Contribution::Command {
            handler: Box::new(ModelCommand { gateway: gateway.clone() }),
        })?);
        d.push(ctx.effect(Contribution::Command {
            handler: Box::new(ConnectCommand { gateway }),
        })?);
        Ok(d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_lite::future::block_on;

    #[test]
    fn parses_split_openai_tool_arguments_and_content() {
        let raw = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
                   data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"c1\",\"function\":{\"name\":\"echo\",\"arguments\":\"{\\\"te\"}}]}}]}\n\n\
                   data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"c1\",\"function\":{\"arguments\":\"xt\\\":\\\"yo\\\"}\"}}]}}]}\n\n\
                   data: [DONE]";
        let chunks = parse_sse(raw, Dialect::OpenAi);
        assert!(chunks.iter().any(|c| matches!(c, Ok(Chunk::TextDelta(t)) if t == "hi")));
        let mut accumulated = String::new();
        for c in chunks {
            if let Ok(Chunk::ToolCallChunk { arguments_delta, .. }) = c {
                accumulated.push_str(&arguments_delta);
            }
        }
        assert_eq!(serde_json::from_str::<Value>(&accumulated).unwrap(), json!({"text":"yo"}));
    }

    #[test]
    fn later_tool_call_deltas_get_the_id_of_their_index() {
        let raw = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"function\":{\"name\":\"run_js\",\"arguments\":\"\"}}]}}]}\n\n\
                   data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"code\\\":\"}}]}}]}\n\n\
                   data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_b\",\"function\":{\"name\":\"list_dir\",\"arguments\":\"{}\"}}]}}]}\n\n\
                   data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"return 1\\\"}\"}}]}}]}\n\n\
                   data: [DONE]";
        let ids: Vec<String> = parse_sse(raw, Dialect::OpenAi).into_iter().filter_map(|c| match c {
            Ok(Chunk::ToolCallChunk { id, .. }) => Some(id.to_string()),
            _ => None,
        }).collect();
        assert_eq!(ids, ["call_a", "call_a", "call_b", "call_a"]);
    }

    #[test]
    fn the_window_comes_out_of_the_props_of_a_llama_server() {
        assert_eq!(props_window(&json!({"default_generation_settings": {"n_ctx": 32768}})), 32768);
        assert_eq!(props_window(&json!({})), 0, "a server that does not say has no window");
    }

    /// Answers each request with what `route` says; records the requests.
    type Route = Box<dyn Fn(&HttpRequest) -> Result<HttpResponse> + Send + Sync>;

    struct Fake {
        route: Route,
        seen: Mutex<Vec<HttpRequest>>,
    }

    impl HttpClient for Fake {
        fn send(&self, request: HttpRequest) -> BoxFuture<'static, Result<HttpResponse>> {
            let answer = (self.route)(&request);
            lock(&self.seen).push(request);
            Box::pin(async move { answer })
        }
    }

    fn fake(route: impl Fn(&HttpRequest) -> Result<HttpResponse> + Send + Sync + 'static) -> Arc<Fake> {
        Arc::new(Fake { route: Box::new(route), seen: Mutex::new(Vec::new()) })
    }

    /// Answers the first request only. A llama.cpp server's `/props` is asked
    /// on the way and is refused here, so it does not take that answer.
    fn once(answer: Result<HttpResponse>) -> Arc<Fake> {
        let slot = Mutex::new(Some(answer));
        fake(move |req| {
            if req.url.ends_with("/props") {
                return Err(Error::Unavailable("no props".into()));
            }
            lock(&slot).take()
                .unwrap_or_else(|| Err(Error::Unavailable("spent".into())))
        })
    }

    fn offline() -> Arc<Fake> {
        fake(|_| Err(Error::Unavailable("offline".into())))
    }

    fn reply(status: u16, pieces: &[&str]) -> Result<HttpResponse> {
        let parts: Vec<Result<Vec<u8>>> = pieces.iter().map(|p| Ok(p.as_bytes().to_vec())).collect();
        Ok(HttpResponse { status, headers: Vec::new(), body: Box::pin(futures_lite::stream::iter(parts)) })
    }

    fn gateway_at(url: &str, idle_secs: Option<&str>, http: Arc<Fake>) -> Gateway {
        let config = Mem::default();
        ConfigStore::set(&config, LLAMACPP_URL_KEY, url).unwrap();
        if let Some(secs) = idle_secs {
            ConfigStore::set(&config, STREAM_IDLE_KEY, secs).unwrap();
        }
        Gateway::new(Arc::new(Mem::default()), Arc::new(config), http)
    }

    fn drain(stream: ChunkStream) -> Vec<Result<Chunk>> {
        block_on(async move {
            let mut stream = stream;
            let mut out = Vec::new();
            while let Some(chunk) = stream.next().await {
                out.push(chunk);
            }
            out
        })
    }

    fn token(text: &str) -> Vec<u8> {
        format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{text}\"}}}}]}}\n\n").into_bytes()
    }

    #[test]
    fn a_local_servers_window_is_read_from_its_props_once() {
        let fake = fake(|req| {
            if req.url.ends_with("/props") {
                reply(200, &[r#"{"default_generation_settings":{"n_ctx":16384}}"#])
            } else {
                reply(200, &[r#"{"data":[{"id":"m1"}]}"#])
            }
        });
        let gw = gateway_at("http://llama.test/v1", None, fake.clone());
        assert_eq!(gw.context_limit("llamacpp/m1"), 0, "nothing fetched yet, and no IO to find out");
        block_on(gw.models()).unwrap();
        assert_eq!(gw.context_limit("llamacpp/m1"), 16384);
        // The catalog is fresh: asking again sends no request and keeps the window.
        block_on(gw.models()).unwrap();
        assert_eq!(gw.context_limit("llamacpp/m1"), 16384);
        let seen = lock(&fake.seen);
        let props: Vec<&str> = seen.iter().map(|r| r.url.as_str()).filter(|u| u.contains("props")).collect();
        assert_eq!(props, ["http://llama.test/props"], "the root, not /v1/props, asked once");
    }

    #[test]
    fn a_refused_request_is_the_error_of_the_call() {
        let gw = gateway_at("http://llama.test/v1", None, once(reply(401, &[])));
        assert!(matches!(block_on(gw.stream("llamacpp/x", &[], &[])), Err(Error::AuthRequired { .. })));
    }

    #[test]
    fn a_reply_silent_past_the_limit_is_an_error_naming_the_setting() {
        let gw = gateway_at("http://llama.test/v1", Some("1"), once(Err(Error::Timeout { limit_ms: 1000 })));
        assert!(matches!(
            block_on(gw.stream("llamacpp/x", &[], &[])),
            Err(Error::Unavailable(why)) if why.contains(STREAM_IDLE_KEY)
        ));
    }

    #[test]
    fn a_streamed_reply_reaches_the_caller_as_chunks() {
        let gw = gateway_at("http://llama.test/v1", None, once(reply(200, &[
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
            "data: [DONE]\n\n",
        ])));
        let stream = block_on(gw.stream("llamacpp/x", &[], &[])).unwrap();
        assert_eq!(drain(stream), [Ok(Chunk::TextDelta("hi".into())), Ok(Chunk::Done)]);
    }

    #[test]
    fn a_reply_split_across_pieces_is_joined_into_its_lines() {
        let gw = gateway_at("http://llama.test/v1", None, once(reply(200, &[
            "data: {\"choices\":[{\"delta\":{\"con",
            "tent\":\"hi\"}}]}\n\ndata: [DO",
            "NE]\n",
        ])));
        let stream = block_on(gw.stream("llamacpp/x", &[], &[])).unwrap();
        assert_eq!(drain(stream), [Ok(Chunk::TextDelta("hi".into())), Ok(Chunk::Done)]);
    }

    #[test]
    fn each_token_reaches_the_caller_while_the_body_is_still_arriving() {
        let (tx, rx) = async_channel::unbounded::<Result<Vec<u8>>>();
        let body: BoxStream<'static, Result<Vec<u8>>> = Box::pin(rx);
        let gw = gateway_at("http://llama.test/v1", None, once(Ok(HttpResponse { status: 200, headers: Vec::new(), body })));
        let mut stream = block_on(gw.stream("llamacpp/x", &[], &[])).unwrap();
        // The sender stays open: each token must come out before the next is sent.
        tx.try_send(Ok(token("Hel"))).unwrap();
        assert!(matches!(block_on(stream.next()), Some(Ok(Chunk::TextDelta(t))) if t == "Hel"));
        tx.try_send(Ok(token("lo"))).unwrap();
        assert!(matches!(block_on(stream.next()), Some(Ok(Chunk::TextDelta(t))) if t == "lo"));
        tx.try_send(Ok(b"data: [DONE]\n\n".to_vec())).unwrap();
        assert!(matches!(block_on(stream.next()), Some(Ok(Chunk::Done))));
        assert!(block_on(stream.next()).is_none(), "nothing after Done");
    }

    #[test]
    fn a_body_that_ends_without_done_still_ends_and_a_broken_one_says_so() {
        let (tx, rx) = async_channel::unbounded::<Result<Vec<u8>>>();
        let gw = gateway_at("http://llama.test/v1", None, once(Ok(HttpResponse {
            status: 200, headers: Vec::new(), body: Box::pin(rx),
        })));
        let stream = block_on(gw.stream("llamacpp/x", &[], &[])).unwrap();
        tx.try_send(Ok(token("hi"))).unwrap();
        drop(tx);
        let rest = drain(stream);
        assert!(matches!(rest.as_slice(), [Ok(Chunk::TextDelta(_)), Ok(Chunk::Done)]), "{rest:?}");

        let (tx, rx) = async_channel::unbounded::<Result<Vec<u8>>>();
        let gw = gateway_at("http://llama.test/v1", None, once(Ok(HttpResponse {
            status: 200, headers: Vec::new(), body: Box::pin(rx),
        })));
        let mut broken = block_on(gw.stream("llamacpp/x", &[], &[])).unwrap();
        tx.try_send(Ok(token("half"))).unwrap();
        assert!(matches!(block_on(broken.next()), Some(Ok(Chunk::TextDelta(_)))));
        tx.try_send(Err(Error::Unavailable("boom".into()))).unwrap();
        assert!(matches!(block_on(broken.next()), Some(Err(Error::Unavailable(m))) if m.starts_with("stream interrupted")));
        assert!(block_on(broken.next()).is_none());
    }

    #[test]
    fn a_silent_body_past_the_idle_limit_is_an_error_naming_the_setting() {
        let body: BoxStream<'static, Result<Vec<u8>>> = Box::pin(futures_lite::stream::pending());
        let gw = gateway_at("http://llama.test/v1", Some("1"), once(Ok(HttpResponse { status: 200, headers: Vec::new(), body })));
        let mut stream = block_on(gw.stream("llamacpp/x", &[], &[])).unwrap();
        assert!(matches!(
            block_on(stream.next()),
            Some(Err(Error::Unavailable(why))) if why.contains(STREAM_IDLE_KEY)
        ));
    }

    #[test]
    fn a_catalog_asks_each_provider_with_its_key() {
        let secrets = Mem::default();
        SecretVault::set(&secrets, "gateway.key.openrouter", "sk-test").unwrap();
        let fake = fake(|req| {
            if req.url.starts_with("https://openrouter.ai/") {
                reply(200, &[r#"{"data":[{"id":"x/y"}]}"#])
            } else {
                Err(Error::Unavailable("offline".into()))
            }
        });
        let gw = Gateway::new(Arc::new(secrets), Arc::new(Mem::default()), fake.clone());
        let ids: Vec<String> = block_on(gw.models()).unwrap().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, ["x/y"]);
        let seen = lock(&fake.seen);
        let hosted = seen.iter().find(|r| r.url == "https://openrouter.ai/api/v1/models").unwrap();
        assert_eq!(hosted.headers, [("Authorization".to_string(), "Bearer sk-test".to_string())]);
        assert!(seen.iter().all(|r| !r.url.contains("openai.com")), "no key, no request");
    }

    #[test]
    fn a_refused_connect_stores_no_key() {
        let secrets = Arc::new(Mem::default());
        let gw = Gateway::new(secrets.clone(), Arc::new(Mem::default()), once(reply(401, &[])));
        assert!(matches!(
            block_on(gw.connect("openai", "sk-bad")),
            Err(Error::AuthRequired { provider }) if provider == "openai"
        ));
        assert_eq!(SecretVault::get(secrets.as_ref(), "gateway.key.openai").unwrap(), None);
    }

    const LUNA: &str = r#"{"models":[{"slug":"gpt-6-luna","context_window":272000}]}"#;

    fn codex_gateway(login: &codex::tests::Login, http: Arc<Fake>) -> (Gateway, Arc<Mem>) {
        let store = Arc::new(Mem::default());
        let mut gw = Gateway::new(store.clone(), store.clone(), http);
        gw.codex_auth = Some(Arc::from(login.path()));
        (gw, store)
    }

    #[test]
    fn connecting_codex_uses_the_login_and_leaves_openai_alone() {
        let login = codex::tests::Login::expiring("connect", u64::MAX);
        let fake = fake(|req| if req.url.contains("chatgpt.com") { reply(200, &[LUNA]) } else { reply(500, &[]) });
        let (gw, store) = codex_gateway(&login, fake);
        // A login on the machine is not used until it is connected.
        assert!(matches!(
            block_on(gw.stream("codex/gpt-6-luna", &[], &[])),
            Err(Error::AuthRequired { provider }) if provider.contains("/connect codex")
        ));
        assert!(matches!(block_on(gw.connect("codex", "sk-key")), Err(Error::InvalidInput(_))));

        block_on(gw.connect("codex", "")).unwrap();
        let info = |id: &str| block_on(gw.providers()).unwrap().into_iter().find(|p| p.id == id).unwrap();
        assert!(info("codex").configured && info("codex").api_key_env.is_none());
        assert!(!info("openai").configured);
        assert_eq!(info("openai").api_key_env.as_deref(), Some("OPENAI_API_KEY"));
        assert_eq!(lock(&store.0).keys().collect::<Vec<_>>(), [codex::CONNECTED_KEY], "no token is copied");
        assert_eq!(block_on(gw.models()).unwrap()[0].id, "codex/gpt-6-luna");
        assert_eq!(gw.context_limit("codex/gpt-6-luna"), 272_000);
    }

    #[test]
    fn an_openai_key_does_not_connect_codex() {
        let login = codex::tests::Login::expiring("apart", u64::MAX);
        let (gw, _) = codex_gateway(&login, fake(|_| reply(200, &[r#"{"data":[]}"#])));
        block_on(gw.connect("openai", "sk-1")).unwrap();
        assert!(!block_on(gw.providers()).unwrap().into_iter().any(|p| p.id == "codex" && p.configured));
        assert_eq!(gw.resolve_provider("codex/gpt-6-luna").unwrap().name, "codex");
        assert_eq!(gw.resolve_provider("openai/gpt-6-luna").unwrap().name, "openai");
    }

    #[test]
    fn a_codex_turn_goes_to_the_responses_api_and_streams_text_calls_and_usage() {
        let login = codex::tests::Login::expiring("turn", u64::MAX);
        let fake = fake(|req| {
            if req.method == HttpMethod::Get {
                return reply(200, &[LUNA]);
            }
            reply(200, &[
                "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"hi\"}\n\n",
                "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"ls\"}}\n\n",
                "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"delta\":\"{}\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"error\":null,\"usage\":{\"input_tokens\":7,\"output_tokens\":3}}}\n\n",
            ])
        });
        let (gw, _) = codex_gateway(&login, fake.clone());
        block_on(gw.connect("codex", "")).unwrap();
        let chunks = drain(block_on(gw.stream("codex/gpt-6-luna", &[], &[])).unwrap());
        assert_eq!(chunks, [
            Ok(Chunk::TextDelta("hi".into())),
            Ok(Chunk::ToolCallChunk { id: "c1".into(), name: Some("ls".into()), arguments_delta: String::new() }),
            Ok(Chunk::ToolCallChunk { id: "c1".into(), name: None, arguments_delta: "{}".into() }),
            Ok(Chunk::Usage { input_tokens: 7, output_tokens: 3 }),
            Ok(Chunk::Done),
        ]);
        let seen = lock(&fake.seen);
        let sent = seen.last().unwrap();
        assert_eq!(sent.url, "https://chatgpt.com/backend-api/codex/responses");
        assert_eq!(serde_json::from_slice::<Value>(&sent.body).unwrap()["model"], "gpt-6-luna");
    }

    #[test]
    fn a_failed_codex_reply_is_an_error_with_its_message() {
        let raw = r#"data: {"type":"response.failed","response":{"error":{"message":"plan limit"}}}"#;
        assert!(matches!(&parse_sse(raw, Dialect::Responses)[0], Err(Error::Unavailable(m)) if m == "plan limit"));
    }

    #[test]
    fn the_openai_body_carries_tools_calls_and_results() {
        let messages = vec![
            SessionMessage { id: "m1".into(), role: protocol::Role::User, content: "go".into(), created_at: 0, tool_calls: vec![] },
            SessionMessage {
                id: String::new(), role: protocol::Role::Assistant, content: String::new(), created_at: 0,
                tool_calls: vec![protocol::ToolCall { id: "call_a".into(), name: "list_dir".into(), arguments: "{}".into() }],
            },
            SessionMessage { id: "call_a".into(), role: protocol::Role::Tool, content: "a.txt".into(), created_at: 0, tool_calls: vec![] },
        ];
        let tools = [json!({"name": "list_dir", "description": "List.", "parameters": {"type": "object"}})];
        let body = openai_body("deepseek/deepseek-chat", &messages, &tools);
        assert_eq!(body["model"], "deepseek/deepseek-chat");
        assert_eq!(body["tools"], json!([{"type": "function", "function": tools[0]}]));
        assert_eq!(body["messages"][1]["tool_calls"], json!([{
            "id": "call_a", "type": "function", "function": {"name": "list_dir", "arguments": "{}"},
        }]));
        assert_eq!(body["messages"][2], json!({"role": "tool", "content": "a.txt", "tool_call_id": "call_a"}));
        assert!(body["messages"][0].get("tool_calls").is_none());
        assert!(openai_body("m", &messages, &[]).get("tools").is_none(), "no empty tools array");
    }

    /// Feed content deltas through the parser; text and thinking, each joined.
    fn split_content(deltas: &[&str]) -> (String, String) {
        let mut parser = SseParser::new(Dialect::OpenAi);
        let mut chunks: Vec<Chunk> = deltas.iter().flat_map(|d| parser.content(d)).collect();
        chunks.extend(parser.finish().into_iter().flatten());
        let (mut text, mut thinking) = (String::new(), String::new());
        for chunk in chunks {
            match chunk {
                Chunk::TextDelta(t) => text.push_str(&t),
                Chunk::Thinking(t) => thinking.push_str(&t),
                Chunk::ToolCallChunk { .. } | Chunk::Usage { .. } | Chunk::Done => {}
            }
        }
        (text, thinking)
    }

    #[test]
    fn a_stray_closing_think_tag_never_reaches_the_answer() {
        let (text, _) = split_content(&["</think:6124c78e>Verifico che l'ambiente sia pronto:"]);
        assert_eq!(text, "Verifico che l'ambiente sia pronto:");
        let (text, _) = split_content(&["ok</think>", " fatto"]);
        assert_eq!(text, "ok fatto");
    }

    #[test]
    fn an_inline_think_block_becomes_thinking() {
        let (text, thinking) = split_content(&["<think>devo leggere i file</think>Leggo i file."]);
        assert_eq!((text.as_str(), thinking.as_str()), ("Leggo i file.", "devo leggere i file"));
    }

    #[test]
    fn a_tag_split_across_chunks_is_still_recognised() {
        let (text, thinking) = split_content(&["<thi", "nk>pen", "so</thi", "nk:ab12", ">ecco"]);
        assert_eq!((text.as_str(), thinking.as_str()), ("ecco", "penso"));
    }

    #[test]
    fn ordinary_angle_brackets_pass_through_untouched() {
        let (text, thinking) = split_content(&["if a < b && v.len() <", "4 { <thinking> }", " <t"]);
        assert_eq!(text, "if a < b && v.len() <4 { <thinking> } <t", "a held `<t` is released at the end");
        assert!(thinking.is_empty());
    }

    #[test]
    fn a_local_llama_cpp_server_needs_no_key_and_owns_its_ids() {
        let gw = Gateway::new(Arc::new(Mem::default()), Arc::new(Mem::default()), offline());
        assert_eq!(gw.key("llamacpp").unwrap(), "", "keyless, so no Authorization header");
        assert!(matches!(gw.key("openrouter"), Err(Error::AuthRequired { .. })), "hosted ones still need a key");
        let local = block_on(gw.providers()).unwrap().into_iter().find(|p| p.id == "llamacpp").unwrap();
        assert!(local.configured);
        assert_eq!(local.base_url, "http://127.0.0.1:8080/v1");
        assert_eq!(gw.resolve_provider("llamacpp/tiel-coder-35b-a3b").unwrap().name, "llamacpp");
    }

    #[test]
    fn the_local_server_address_comes_from_the_config() {
        let config = Mem::default();
        ConfigStore::set(&config, LLAMACPP_URL_KEY, "http://10.0.0.5:9000/v1").unwrap();
        let gw = Gateway::new(Arc::new(Mem::default()), Arc::new(config), offline());
        assert_eq!(gw.endpoint("llamacpp").unwrap().base_url, "http://10.0.0.5:9000/v1");
    }

    #[test]
    fn the_silence_limit_is_a_setting_with_a_default() {
        let gw = Gateway::new(Arc::new(Mem::default()), Arc::new(Mem::default()), offline());
        assert_eq!(gw.stream_idle_limit(), Duration::from_secs(STREAM_IDLE_SECS));
        let config = Mem::default();
        ConfigStore::set(&config, STREAM_IDLE_KEY, "1800").unwrap();
        let gw = Gateway::new(Arc::new(Mem::default()), Arc::new(config), offline());
        assert_eq!(gw.stream_idle_limit(), Duration::from_secs(1800));
        let config = Mem::default();
        ConfigStore::set(&config, STREAM_IDLE_KEY, "soon").unwrap();
        let gw = Gateway::new(Arc::new(Mem::default()), Arc::new(config), offline());
        assert_eq!(gw.stream_idle_limit(), Duration::from_secs(STREAM_IDLE_SECS), "a bad value falls back");
    }

    /// Secrets and config in memory.
    #[derive(Default)]
    struct Mem(Mutex<HashMap<String, String>>);
    impl SecretVault for Mem {
        fn get(&self, k: &str) -> Result<Option<String>> { Ok(lock(&self.0).get(k).cloned()) }
        fn set(&self, k: &str, v: &str) -> Result<()> { lock(&self.0).insert(k.into(), v.into()); Ok(()) }
    }
    impl ConfigStore for Mem {
        fn get(&self, k: &str) -> Result<Option<String>> { Ok(lock(&self.0).get(k).cloned()) }
        fn set(&self, k: &str, v: &str) -> Result<()> { lock(&self.0).insert(k.into(), v.into()); Ok(()) }
    }

    #[test]
    fn maps_rate_limit_and_auth_errors() {
        assert!(matches!(
            map_provider_error(&json!({"error":{"status":429,"message":"slow down"}})),
            Error::RateLimited { .. }
        ));
        assert!(matches!(
            map_provider_error(&json!({"error":{"status":401,"message":"bad key"}})),
            Error::AuthRequired { .. }
        ));
    }
}
