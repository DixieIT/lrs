//! Slash commands.
//!
//! Parsing is separated from execution so the whole table is testable without a
//! terminal or a server. Anything that isn't a known command is sent to the agent
//! verbatim — a typo'd slash should reach the model, not be swallowed with an error.
//!
//! The table is not fixed: plugins register commands on the server, and lrs
//! merges them in so `/goal` completes and runs here exactly as it does in the
//! Textual TUI, without this crate knowing a thing about goal.

use super::user_commands::UserCommand;
use protocol::CommandSpec;
use std::collections::BTreeMap;

/// The registry, also used to build the completion menu.
pub const COMMANDS: &[(&str, &str)] = &[
    ("/help", "show this list"),
    ("/theme", "switch theme (picker, or /theme <name>)"),
    ("/model", "switch model (picker, or /model <ref>)"),
    ("/connect", "connect a provider: API key, or ChatGPT login for codex"),
    ("/effort", "reasoning effort: low|medium|high|max|off"),
    ("/image", "attach the clipboard image (or ^p)"),
    ("/plugin", "enable or disable a plugin (picker)"),
    ("/extension", "enable or disable an extension (picker)"),
    ("/reload", "re-register plugins, extensions and skills"),
    ("/resume", "reopen this project's last session, or /resume <id>"),
    ("/clear", "start a fresh session"),
    ("/expand", "toggle full tool output"),
    ("/context", "show what the model receives, in a popup"),
    ("/quit", "exit"),
];

/// `None` on the picker-backed commands means "no argument given" — open the
/// picker rather than erroring, which is what makes `/model` on its own useful.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Help,
    Theme(Option<String>),
    Model(Option<String>),
    Connect(Option<String>),
    Effort(Option<String>),
    /// Attach the clipboard image. Exists as a command because most terminals eat
    /// ^v before lrs can see it.
    Image,
    /// A command a plugin registered; the server runs it.
    Plugin { name: String, arg: String },
    /// Toggle a plugin or extension. `true` = plugins.
    Registry { plugins: bool },
    Reload,
    /// The last session of this project, or the one named.
    Resume(Option<String>),
    Clear,
    Expand,
    /// Show the model-facing context of the next turn in a popup.
    Context,
    Quit,
    /// A command the user defined in `~/.lele/lrs/commands`.
    User { name: String, arg: String },
    /// `!cmd`: run it in the project directory and tell the model what it printed.
    Shell(String),
    /// Not a command — send it to the agent as a turn.
    Send(String),
}

/// Who answers a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// lrs itself; never leaves here.
    Builtin,
    /// A plugin registered it on the server, which executes it.
    Plugin,
    /// A file in `~/.lele/lrs/commands`; lrs runs its shell command.
    User,
}

/// One entry of the live command table: a built-in, a command a plugin
/// registered on the server, or one the user defined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub desc: String,
    /// argument → description, as the plugin declared it. A `<placeholder>` key
    /// completes with the placeholder in place, ready to type over.
    pub sub: BTreeMap<String, String>,
    pub source: Source,
}

/// Built-ins plus whatever the server's plugins registered.
#[derive(Debug, Clone, Default)]
pub struct Table {
    pub entries: Vec<Entry>,
}

impl Table {
    /// Built-ins only. What lrs has before it has talked to the server.
    pub fn builtin() -> Self {
        Table {
            entries: COMMANDS
                .iter()
                .map(|(name, desc)| Entry {
                    name: (*name).to_string(),
                    desc: (*desc).to_string(),
                    sub: BTreeMap::new(),
                    source: Source::Builtin,
                })
                .collect(),
        }
    }

    /// Merge in the server's plugin commands. Built-ins win on a name clash, the
    /// same rule `merge_plugin_commands` applies on the Python side — otherwise a
    /// plugin could shadow `/quit`.
    pub fn with_plugins(mut self, specs: &[CommandSpec]) -> Self {
        self.entries.retain(|e| e.source != Source::Plugin);
        for spec in specs {
            if self.entries.iter().any(|e| e.name == spec.name) {
                continue;
            }
            self.entries.push(Entry {
                name: spec.name.clone(),
                desc: spec.description.clone(),
                // Subcommands are named by the plugin but described by nothing.
                sub: spec.subcommands.iter().map(|s| (s.clone(), String::new())).collect(),
                source: Source::Plugin,
            });
        }
        self.entries.sort_by(|a, b| a.name.cmp(&b.name));
        self
    }

    /// Merge in the user's own commands, replacing any merged before. Built-ins
    /// and plugin commands win a name clash, so a file cannot shadow `/quit`.
    pub fn with_user(mut self, user: &[UserCommand]) -> Self {
        self.entries.retain(|e| e.source != Source::User);
        for command in user {
            if self.entries.iter().any(|e| e.name == command.name) {
                continue;
            }
            self.entries.push(Entry {
                name: command.name.clone(),
                desc: command.desc.clone(),
                sub: command.sub.clone(),
                source: Source::User,
            });
        }
        self.entries.sort_by(|a, b| a.name.cmp(&b.name));
        self
    }

    /// The names among `user` that something else already answers.
    pub fn clashes<'a>(&self, user: &'a [UserCommand]) -> Vec<&'a str> {
        user.iter()
            .filter(|c| self.entries.iter().any(|e| e.name == c.name && e.source != Source::User))
            .map(|c| c.name.as_str())
            .collect()
    }

    pub fn get(&self, name: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.name == name)
    }
}

pub fn parse(raw: &str, table: &Table) -> Command {
    let input = raw.trim();
    if let Some(command) = input.strip_prefix('!').map(str::trim).filter(|c| !c.is_empty()) {
        return Command::Shell(command.to_string());
    }
    if !input.starts_with('/') {
        return Command::Send(input.to_string());
    }
    let (head, rest) = match input.split_once(char::is_whitespace) {
        Some((h, r)) => (h, r.trim()),
        None => (input, ""),
    };
    let arg = (!rest.is_empty()).then(|| rest.to_string());

    // A plugin command is dispatched by name to the server. Checked before the
    // built-in table only for names the built-ins don't claim, since `with_plugins`
    // already dropped any that collide.
    if let Some(e) = table.get(head) {
        match e.source {
            Source::Plugin => {
                return Command::Plugin { name: head.to_string(), arg: rest.to_string() };
            }
            Source::User => {
                return Command::User { name: head.to_string(), arg: rest.to_string() };
            }
            Source::Builtin => {}
        }
    }

    match head {
        "/help" | "/h" | "/?" => Command::Help,
        "/theme" => Command::Theme(arg),
        "/model" => Command::Model(arg),
        "/connect" | "/login" => Command::Connect(arg),
        "/effort" => Command::Effort(arg),
        "/image" | "/img" | "/paste" => Command::Image,
        // Both spellings: the Textual TUI calls them /plugins and /extensions.
        "/plugin" | "/plugins" => Command::Registry { plugins: true },
        "/extension" | "/extensions" | "/ext" => Command::Registry { plugins: false },
        "/reload" => Command::Reload,
        "/resume" | "/r" => Command::Resume(arg),
        "/clear" | "/new" => Command::Clear,
        "/expand" => Command::Expand,
        "/context" | "/ctx" => Command::Context,
        "/quit" | "/exit" | "/q" => Command::Quit,
        // Unknown slash: the agent sees it. Better than eating the input.
        _ => Command::Send(input.to_string()),
    }
}

/// Parse an effort argument. Every spelling of "off" is `Effort::Off`, which is
/// a level of its own on the wire, distinct from no effort being set.
pub fn normalise_effort(arg: &str) -> Option<protocol::Effort> {
    use protocol::Effort;
    match arg.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "no" | "0" => Some(Effort::Off),
        "low" => Some(Effort::Low),
        "medium" => Some(Effort::Medium),
        "high" => Some(Effort::High),
        "max" => Some(Effort::Max),
        _ => None,
    }
}

/// The other half of `/help`. Not commands, so they are shown but never picked.
pub const KEYS: &[(&str, &str)] = &[
    ("@", "complete a project file into the prompt"),
    ("!cmd", "run a command here and send its output to the model"),
    ("enter", "send, or take the highlighted completion"),
    ("tab", "take the highlighted completion"),
    ("shift+enter · ^j", "newline"),
    ("↑ / ↓", "prompt history, or move in the completion menu"),
    ("^↑ / ^↓", "scroll one line"),
    ("pgup / pgdn", "scroll a screenful"),
    ("^l", "jump to the newest line"),
    ("^o", "expand or collapse all tool output"),
    ("^p · ^v", "attach the clipboard image (^v if your terminal passes it on)"),
    ("^w / ^u", "delete the word before the caret / clear the prompt"),
    ("^c", "stop the turn, then clear the prompt, then quit; again while stopping quits now"),
    ("esc", "cancel the turn, or clear the prompt"),
    ("drag", "select and copy · shift+drag for the terminal's own selection"),
];

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::CommandSpec;

    /// Built-ins only — what most of these tests care about.
    fn t() -> Table {
        Table::builtin()
    }

    #[test]
    fn a_user_command_is_dispatched_by_name_with_its_arguments() {
        let user = vec![UserCommand {
            name: "/inkling".into(), desc: "d".into(), run: "r".into(), to_model: false,
            sub: Default::default(),
        }];
        let table = t().with_user(&user);
        assert_eq!(
            parse("/inkling stop", &table),
            Command::User { name: "/inkling".into(), arg: "stop".into() },
        );
        assert_eq!(parse("/inkling", &table), Command::User { name: "/inkling".into(), arg: String::new() });
        // Without the file it is just text for the model, like any unknown slash.
        assert_eq!(parse("/inkling", &t()), Command::Send("/inkling".into()));
    }

    #[test]
    fn a_bang_runs_a_command_and_a_lone_bang_is_just_text() {
        assert_eq!(parse("!git status", &t()), Command::Shell("git status".into()));
        assert_eq!(parse("  !  ls -la ", &t()), Command::Shell("ls -la".into()));
        assert_eq!(parse("!", &t()), Command::Send("!".into()));
        assert_eq!(parse("wow!", &t()), Command::Send("wow!".into()));
    }

    /// A table with the goal plugin merged in, exactly as the server reports it.
    fn with_goal() -> Table {
        Table::builtin().with_plugins(&[CommandSpec {
            name: "/goal".into(),
            description: "Set, pause, resume, or clear a session goal".into(),
            subcommands: vec![
                "<objective>".to_string(),
                "pause".to_string(),
                "resume".to_string(),
                "clear".to_string(),
            ],
            args_schema: None, owner: None
        }])
    }

    #[test]
    fn a_plugin_command_is_dispatched_to_the_server() {
        assert_eq!(
            parse("/goal spedire la release", &with_goal()),
            Command::Plugin { name: "/goal".into(), arg: "spedire la release".into() }
        );
        // and with no argument it still goes there — the plugin decides what that means
        assert_eq!(
            parse("/goal", &with_goal()),
            Command::Plugin { name: "/goal".into(), arg: String::new() }
        );
    }

    #[test]
    fn an_unknown_plugin_command_still_reaches_the_agent() {
        // Without the plugin loaded, /goal is just text — not a swallowed error.
        assert_eq!(parse("/goal x", &t()), Command::Send("/goal x".into()));
    }

    #[test]
    fn a_plugin_cannot_shadow_a_builtin() {
        let table = Table::builtin().with_plugins(&[CommandSpec {
            name: "/quit".into(),
            description: "hijacked".into(),
            args_schema: None, subcommands: vec![], owner: None
        }]);
        assert_eq!(parse("/quit", &table), Command::Quit);
        assert_eq!(table.get("/quit").unwrap().source, Source::Builtin);
    }

    #[test]
    fn refreshing_the_table_does_not_stack_duplicates() {
        // fetch_plugins can run more than once (after a /connect, say).
        let specs = [CommandSpec { name: "/goal".into(), description: String::new(), args_schema: None, subcommands: vec![], owner: None }];
        let table = Table::builtin().with_plugins(&specs).with_plugins(&specs);
        assert_eq!(table.entries.iter().filter(|e| e.name == "/goal").count(), 1);
    }

    #[test]
    fn a_plugin_command_that_vanishes_is_dropped() {
        let table = with_goal().with_plugins(&[]);
        assert!(table.get("/goal").is_none());
        assert!(table.get("/quit").is_some(), "built-ins must survive");
    }

    #[test]
    fn plain_text_is_a_turn() {
        assert_eq!(parse("fix the bug", &t()), Command::Send("fix the bug".into()));
    }

    #[test]
    fn commands_parse_with_and_without_arguments() {
        assert_eq!(parse("/theme", &t()), Command::Theme(None));
        assert_eq!(parse("/theme nord", &t()), Command::Theme(Some("nord".into())));
        assert_eq!(parse("  /theme   nord  ", &t()), Command::Theme(Some("nord".into())));
    }

    #[test]
    fn an_unknown_slash_reaches_the_agent() {
        // Swallowing this would lose the user's input for a typo.
        assert_eq!(parse("/nope x", &t()), Command::Send("/nope x".into()));
    }

    #[test]
    fn aliases_work() {
        assert_eq!(parse("/q", &t()), Command::Quit);
        assert_eq!(parse("/new", &t()), Command::Clear);
        assert_eq!(parse("/?", &t()), Command::Help);
    }

    #[test]
    fn effort_off_is_a_level_of_its_own() {
        assert_eq!(normalise_effort("off"), Some(protocol::Effort::Off));
        assert_eq!(normalise_effort("HIGH"), Some(protocol::Effort::High));
        assert_eq!(normalise_effort("banana"), None, "a bad level must be rejected, not sent");
    }

    #[test]
    fn a_model_ref_with_a_slash_survives_parsing() {
        // Provider refs contain '/', which must not confuse the splitter.
        assert_eq!(
            parse("/model openrouter:anthropic/claude", &t()),
            Command::Model(Some("openrouter:anthropic/claude".into()))
        );
    }

    #[test]
    fn multiword_arguments_are_kept_whole() {
        assert_eq!(parse("/model a b", &t()), Command::Model(Some("a b".into())));
    }

    #[test]
    fn the_picker_commands_take_an_optional_argument() {
        assert_eq!(parse("/model", &t()), Command::Model(None));
        assert_eq!(parse("/connect", &t()), Command::Connect(None));
        assert_eq!(parse("/connect anthropic", &t()), Command::Connect(Some("anthropic".into())));
        assert_eq!(parse("/effort", &t()), Command::Effort(None));
        assert_eq!(parse("/resume", &t()), Command::Resume(None));
        assert_eq!(parse("/resume 20261122-1430-abc", &t()), Command::Resume(Some("20261122-1430-abc".into())));
        // `/r` mirrors the `-r` flag rather than being a second thing to remember
        assert_eq!(parse("/r", &t()), Command::Resume(None));
    }

    #[test]
    fn every_registered_command_actually_parses() {
        for (name, _) in COMMANDS {
            assert!(
                !matches!(parse(name, &t()), Command::Send(_)),
                "{name} is listed but falls through to the agent"
            );
        }
    }
}
