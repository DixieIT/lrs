//! lrs — a small, sidebar-free terminal frontend for lele.
//!
//! It is a frontend: the conversation runs in the in-process runtime behind
//! `backend::Backend`. Run it in a project directory; that directory is the only
//! one its tools may touch.

mod app;
mod backend;
mod theme;
mod ui;

use anyhow::{Context, Result};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use std::io::{stdout, Stdout};

pub type Terminal = ratatui::Terminal<CrosstermBackend<Stdout>>;

struct Args {
    resume: bool,
    debug: bool,
    /// Tool executor; `None` uses the configured one.
    executor: Option<String>,
}

/// `Ok(None)` means we printed help and should exit cleanly.
fn parse_args() -> Result<Option<Args>> {
    let mut resume = false;
    let mut debug = false;
    let mut executor = None;
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => {
                println!(
                    "lrs — terminal frontend for lele\n\n\
                     usage: lrs [-r] [--executor native|ptc] [--debug]\n\n\
                     \x20 -r, --resume     reopen this project's last session\n\
                     \x20 --executor NAME  tool executor: ptc (code mode, default) or native;\n\
                     \x20                  override the default with runtime.executor in ~/.lele/lrs-store.toml\n\
                     \x20 --debug          trace the loop to ~/.lele/lrs.log\n\n\
                     themes live in ~/.lele/themes/<name>.toml — switch with /theme"
                );
                return Ok(None);
            }
            "-r" | "--resume" => resume = true,
            "--debug" => debug = true,
            "--executor" => {
                let value = it.next().context("--executor needs native or ptc")?;
                if value != "native" && value != "ptc" {
                    anyhow::bail!("unknown executor {value:?} — use native or ptc");
                }
                executor = Some(value);
            }
            other => anyhow::bail!("unknown argument {other:?} — try --help"),
        }
    }
    Ok(Some(Args { resume, debug, executor }))
}

fn main() -> Result<()> {
    let Some(args) = parse_args()? else { return Ok(()) };

    // Before anything else, so the trace covers startup too. Reported on the
    // normal console: once the alternate screen is up there is nowhere to say it.
    if args.debug {
        match app::log::enable() {
            Ok(path) => eprintln!("lrs: tracing to {}", path.display()),
            Err(e) => eprintln!("lrs: could not open the log: {e}"),
        }
    }

    // Connect before touching the terminal: if this fails the error belongs on a
    // normal console, not smeared across a half-initialised alternate screen.
    eprintln!("lrs: starting in-process runtime…");
    let backend: std::sync::Arc<dyn backend::Backend> = {
        #[cfg(feature = "local-runtime")]
        {
            let home = std::path::PathBuf::from(std::env::var_os("LELE_HOME").unwrap_or_else(|| {
                dirs::home_dir().unwrap_or_default().join(".lele").into_os_string()
            }));
            let project = std::env::current_dir().context("reading the working directory")?;
            std::sync::Arc::new(backend::LocalBackend::new(&home, &project, args.executor.as_deref())?)
        }
        #[cfg(not(feature = "local-runtime"))]
        {
            anyhow::bail!("lrs needs the local-runtime feature");
        }
    };
    let health = backend.health().unwrap_or_default();

    let mut term = setup()?;
    let mut application = app::App::new(backend, health);
    // Both are network reads on their own threads, so they overlap with the first
    // frame instead of delaying it.
    application.fetch_catalog();
    application.fetch_plugins();
    if args.resume {
        application.resume(None);
    }
    let result = app::run(&mut term, &mut application);
    // Restore before propagating: a raw-mode terminal left behind is unusable, so
    // teardown must not be skipped by the `?` on the loop's result.
    restore(&mut term)?;
    result
}

fn setup() -> Result<Terminal> {
    enable_raw_mode()?;
    let mut out = stdout();
    // Mouse capture is what makes drag-to-select work. It costs the terminal's own
    // selection while lrs is up — hold shift while dragging to get it back on
    // terminals that support the override.
    execute!(out, EnterAlternateScreen, EnableBracketedPaste, EnableMouseCapture)?;
    // Lets the terminal tell shift+enter apart from enter. Unsupported on some
    // terminals, so a failure here is not fatal — that binding just won't fire.
    if let Err(e) = execute!(
        out,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    ) {
        app::log::line(format_args!("keyboard enhancement unavailable: {e}"));
    }
    restore_on_panic();
    let mut term = ratatui::Terminal::new(CrosstermBackend::new(out))?;
    term.clear()?;
    Ok(term)
}

/// A panic unwinds past `restore`, leaving the shell in raw mode with the mouse
/// captured — unusable until `reset`, and the panic message drawn on a screen
/// that is about to vanish. Undo the setup first, then let the default hook
/// print the message on the normal screen.
///
/// Only the main thread's panic ends the app. A worker that panics (a clipboard
/// read, a stream) leaves the UI running, and tearing the terminal down under it
/// would break the screen of an app that is still in use.
fn restore_on_panic() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().name() == Some("main") {
            // Nothing to report a failure to but the trace: stdout is the very
            // thing being repaired.
            if let Err(e) = execute!(
                stdout(),
                PopKeyboardEnhancementFlags,
                DisableMouseCapture,
                LeaveAlternateScreen,
                DisableBracketedPaste
            ) {
                app::log::line(format_args!("terminal not restored after panic: {e}"));
            }
            if let Err(e) = disable_raw_mode() {
                app::log::line(format_args!("raw mode not left after panic: {e}"));
            }
        }
        default(info);
    }));
}

fn restore(term: &mut Terminal) -> Result<()> {
    // Mirrors the push in `setup`, which may have been refused: nothing to undo then.
    if let Err(e) = execute!(term.backend_mut(), PopKeyboardEnhancementFlags) {
        app::log::line(format_args!("keyboard enhancement not popped: {e}"));
    }
    // Leaving capture on would make the shell that follows unusable with a mouse.
    execute!(
        term.backend_mut(),
        DisableMouseCapture,
        LeaveAlternateScreen,
        DisableBracketedPaste
    )?;
    disable_raw_mode()?;
    term.show_cursor()?;
    Ok(())
}
