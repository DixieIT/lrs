//! `codex`: a ChatGPT plan as a provider, apart from `openai` and its API key.
//!
//! The credentials are the ones `codex login` stored; the wire is the
//! Responses API. The login file is only ever read. Renewing a token spends the
//! refresh token the Codex CLI still holds, which would sign the CLI out, so an
//! expired login is reported and left to `codex login`.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use protocol::{Role, SessionMessage};
use sdk::{Error, ModelInfo, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const NAME: &str = "codex";
pub const BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
/// Set once `/connect codex` succeeded: a login on this machine is not by
/// itself permission to spend the plan.
pub const CONNECTED_KEY: &str = "gateway.codex.connected";
/// The listing requires a client version and hides the models that ask for a
/// newer one. This client is not a Codex release, so it claims no upper bound.
const MODELS_PATH: &str = "/models?client_version=999.0.0";
/// Seconds of validity a token must have left to be worth sending.
const EXPIRY_SLACK: u64 = 30;
/// The backend refuses a request without instructions.
const DEFAULT_INSTRUCTIONS: &str = "You are a helpful assistant.";

pub fn models_url(base_url: &str) -> String {
    format!("{base_url}{MODELS_PATH}")
}

/// `$CODEX_HOME/auth.json`, by default under `~/.codex`.
pub fn auth_file() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".codex")))
        .map(|dir| dir.join("auth.json"))
}

pub fn auth_required(why: &str) -> Error {
    Error::AuthRequired { provider: format!("{NAME} ({why}: run `codex login`)") }
}

#[derive(Deserialize)]
struct AuthFile {
    auth_mode: Option<String>,
    tokens: Option<Tokens>,
}

#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    account_id: Option<String>,
}

/// The headers of a request on the stored login. Blocking: reads the file, on
/// every request, so a new `codex login` counts at once.
pub fn login_headers(path: &Path) -> Result<Vec<(String, String)>> {
    let raw = std::fs::read(path).map_err(|e| if e.kind() == std::io::ErrorKind::NotFound {
        auth_required("no ChatGPT login found")
    } else {
        Error::Unavailable(format!("reading {}: {e}", path.display()))
    })?;
    // The parse error is not shown: it could quote the file.
    let file: AuthFile = serde_json::from_slice(&raw).map_err(|_| auth_required("unreadable login"))?;
    if file.auth_mode.as_deref() != Some("chatgpt") {
        return Err(auth_required("the stored login is not a ChatGPT plan"));
    }
    let tokens = file.tokens.ok_or_else(|| auth_required("no ChatGPT login found"))?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    if expiry(&tokens.access_token).is_some_and(|at| now + EXPIRY_SLACK >= at) {
        return Err(auth_required("login expired"));
    }
    let mut headers = vec![
        ("Authorization".into(), format!("Bearer {}", tokens.access_token)),
        ("originator".into(), "lrs".into()),
        ("OpenAI-Beta".into(), "responses=experimental".into()),
    ];
    if let Some(account) = tokens.account_id {
        headers.push(("chatgpt-account-id".into(), account));
    }
    Ok(headers)
}

/// `exp` of a JWT, unverified: it only decides whether the token is worth sending.
fn expiry(token: &str) -> Option<u64> {
    let payload = URL_SAFE_NO_PAD.decode(token.split('.').nth(1)?.trim_end_matches('=')).ok()?;
    serde_json::from_slice::<Value>(&payload).ok()?["exp"].as_u64()
}

/// The plan's models, without the ones it marks as hidden.
pub fn models(body: &[u8]) -> Vec<ModelInfo> {
    let Ok(listing) = serde_json::from_slice::<Value>(body) else { return Vec::new() };
    listing["models"].as_array().into_iter().flatten()
        .filter(|m| m["visibility"].as_str() != Some("hide"))
        .filter_map(|m| Some(ModelInfo {
            id: format!("{NAME}/{}", m["slug"].as_str()?),
            provider: NAME.into(),
            context_limit: m["context_window"].as_u64().unwrap_or(0),
        }))
        .collect()
}

/// A Responses request. System messages become `instructions`, tool calls and
/// their results become items of their own. Nothing is stored on the server:
/// every request carries the whole conversation.
pub fn body(model: &str, messages: &[SessionMessage], tools: &[Value]) -> Value {
    let mut instructions = Vec::new();
    let mut input = Vec::new();
    for m in messages {
        match m.role {
            Role::System => instructions.push(m.content.as_str()),
            Role::User => input.push(json!({
                "role": "user", "content": [{"type": "input_text", "text": m.content}],
            })),
            Role::Assistant => {
                if !m.content.is_empty() {
                    input.push(json!({
                        "role": "assistant", "content": [{"type": "output_text", "text": m.content}],
                    }));
                }
                input.extend(m.tool_calls.iter().map(|c| json!({
                    "type": "function_call", "call_id": c.id, "name": c.name, "arguments": c.arguments,
                })));
            }
            Role::Tool => input.push(json!({
                "type": "function_call_output", "call_id": m.id, "output": m.content,
            })),
        }
    }
    let instructions = instructions.join("\n\n");
    let mut body = json!({
        "model": model,
        "instructions": if instructions.is_empty() { DEFAULT_INSTRUCTIONS } else { &instructions },
        "input": input,
        "store": false,
        "stream": true,
    });
    if !tools.is_empty() {
        body["tools"] = tools.iter().map(|t| json!({
            "type": "function",
            "name": t["name"],
            "description": t["description"],
            "parameters": t["parameters"],
            // Strict mode would refuse schemas with optional arguments.
            "strict": false,
        })).collect();
    }
    body
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use protocol::ToolCall;

    /// A login file in its own directory, removed when dropped.
    pub struct Login(PathBuf);

    impl Login {
        pub fn new(name: &str, content: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("lrs-codex-{}-{name}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("auth.json"), content).unwrap();
            Self(dir)
        }

        /// A ChatGPT login whose token expires at `exp`.
        pub fn expiring(name: &str, exp: u64) -> Self {
            let claims = URL_SAFE_NO_PAD.encode(json!({"exp": exp}).to_string());
            Self::new(name, &json!({
                "auth_mode": "chatgpt", "OPENAI_API_KEY": null,
                "tokens": {"access_token": format!("h.{claims}.s"), "refresh_token": "r", "account_id": "acc"},
            }).to_string())
        }

        pub fn path(&self) -> PathBuf {
            self.0.join("auth.json")
        }
    }

    impl Drop for Login {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn refusal(login: &Login) -> String {
        login_headers(&login.path()).unwrap_err().to_string()
    }

    #[test]
    fn a_valid_login_becomes_the_headers_of_a_request() {
        let login = Login::expiring("valid", u64::MAX);
        let headers = login_headers(&login.path()).unwrap();
        assert!(headers.iter().any(|(n, v)| n == "Authorization" && v.starts_with("Bearer h.")));
        assert!(headers.contains(&("chatgpt-account-id".into(), "acc".into())));
    }

    #[test]
    fn a_login_that_cannot_be_used_says_why_and_what_to_run() {
        assert_eq!(
            refusal(&Login::expiring("expired", 1)),
            "authentication required for provider codex (login expired: run `codex login`)"
        );
        assert!(refusal(&Login::new("key", r#"{"auth_mode":"apikey","tokens":null}"#)).contains("not a ChatGPT plan"));
        let broken = refusal(&Login::new("broken", "secret-token"));
        assert!(broken.contains("unreadable login") && !broken.contains("secret"), "{broken}");
        let missing = login_headers(Path::new("/nonexistent/auth.json")).unwrap_err().to_string();
        assert!(missing.contains("no ChatGPT login found"), "{missing}");
    }

    #[test]
    fn the_listing_drops_hidden_models_and_keeps_windows() {
        let list = models(br#"{"models":[
            {"slug":"gpt-6-luna","context_window":272000,"visibility":"list"},
            {"slug":"internal","visibility":"hide"}]}"#);
        assert_eq!(list, [ModelInfo { id: "codex/gpt-6-luna".into(), provider: "codex".into(), context_limit: 272_000 }]);
    }

    #[test]
    fn the_body_carries_instructions_calls_results_and_tools() {
        let message = |id: &str, role, content: &str, tool_calls| SessionMessage {
            id: id.into(), role, content: content.into(), created_at: 0, tool_calls,
        };
        let messages = [
            message("", Role::System, "Be brief", vec![]),
            message("", Role::User, "go", vec![]),
            message("", Role::Assistant, "", vec![ToolCall { id: "c1".into(), name: "ls".into(), arguments: "{}".into() }]),
            message("c1", Role::Tool, "a.txt", vec![]),
        ];
        let tools = [json!({"name": "ls", "description": "List.", "parameters": {"type": "object"}})];
        let sent = body("gpt-6-luna", &messages, &tools);
        assert_eq!(sent["instructions"], "Be brief");
        assert_eq!(sent["input"], json!([
            {"role": "user", "content": [{"type": "input_text", "text": "go"}]},
            {"type": "function_call", "call_id": "c1", "name": "ls", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": "a.txt"},
        ]));
        assert_eq!(sent["tools"], json!([{
            "type": "function", "name": "ls", "description": "List.", "parameters": {"type": "object"}, "strict": false,
        }]));
        assert_eq!(body("m", &[], &[])["instructions"], DEFAULT_INSTRUCTIONS);
    }
}
