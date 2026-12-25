//! Terminal tabs: a shell (or a program in one, such as Claude Code) on a
//! pseudo console.
//!
//! portable-pty opens the ConPTY (a pty elsewhere) and spawns the shell; a
//! thread reads its output into alacritty_terminal's parser, which keeps the
//! screen grid; `element.rs` paints the grid cell by cell, `keys.rs` turns
//! keystrokes into the bytes a terminal sends, `links.rs` finds URLs and file
//! paths for Ctrl+click (Cmd+click on macOS). The zsh and bash integration
//! and the shell's own reports (`osc`) are in den-core.

pub mod colors;
mod element;
mod glyphs;
mod graphics;
mod keys;
mod links;

pub use den_core::osc::encode_powershell;

use std::{
    io::{Read, Write},
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use alacritty_terminal::{
    Term,
    event::{Event as TermEvent, EventListener, WindowSize},
    grid::{Dimensions, Scroll},
    index::{Column, Line, Point as GridPoint, Side as GridSide},
    selection::{Selection, SelectionType},
    term::{Config, TermMode, cell::Flags},
    vte::ansi::Processor,
};
use den_core::{osc, shell as unix};
use futures::{StreamExt as _, channel::mpsc};
use gpui_kit::assets::IconName;
use gpui_kit::component::{ActiveTheme as _, v_flex};
use gpui_kit::{prelude::FluentBuilder as _, *};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    backend::{
        agent,
        remote::{self, term},
        scope, wsl,
    },
    pane::{AlertKind, Pane, PaneEvent},
    settings::Settings,
};
use element::TerminalElement;
use links::Link;

pub const TERMINAL: &str = "Terminal";
const CONTEXT: &str = "Terminal";
/// Said of a terminal whose shell was killed. Nothing tells den why; of the
/// reasons there are, memory is the one that comes by itself.
const KILLED: &str = "Killed by the system, which does this to free memory when it runs out";
/// The same under its notification's title ("… was killed").
const KILLED_NOTE: &str = "The system does this to free memory when it runs out.";
/// Under "… had a program killed": the kernel counts those, so this is known.
const PROGRAM_KILLED_NOTE: &str = "The computer ran out of memory.";
/// Space between the panel's edge and the grid.
const PADDING: Pixels = px(4.);

/// A button's number in a mouse report.
fn button_code(button: MouseButton) -> Option<u8> {
    match button {
        MouseButton::Left => Some(0),
        MouseButton::Middle => Some(1),
        MouseButton::Right => Some(2),
        _ => None,
    }
}

/// A mouse event at a screen cell, in the encoding the program asked for:
/// `code` is the button (0 left, 1 middle, 2 right, 3 none, 64/65 the
/// wheel) with the modifier and motion bits, `pressed` false for a release.
/// None past the cells the encoding can name.
fn mouse_report(
    mode: TermMode,
    code: u8,
    pressed: bool,
    row: usize,
    col: usize,
) -> Option<Vec<u8>> {
    let (col, row) = (col + 1, row + 1);
    if mode.contains(TermMode::SGR_MOUSE) {
        let end = if pressed { 'M' } else { 'm' };
        return Some(format!("\x1b[<{code};{col};{row}{end}").into_bytes());
    }
    // The older encodings name no button on release.
    let code = if pressed { code } else { code & !0b11 | 3 };
    if mode.contains(TermMode::UTF8_MOUSE) {
        let value = |v: usize| char::from_u32(32 + v as u32);
        (col <= 2015 && row <= 2015).then(|| {
            let mut report = String::from("\x1b[M");
            report.extend(
                [value(code as usize), value(col), value(row)]
                    .into_iter()
                    .flatten(),
            );
            report.into_bytes()
        })
    } else {
        (col <= 223 && row <= 223).then(|| {
            let mut report = b"\x1b[M".to_vec();
            report.extend([32 + code, 32 + col as u8, 32 + row as u8]);
            report
        })
    }
}

/// The modifier bits of a mouse report: Shift, Alt (meta) and Ctrl.
fn modifier_bits(modifiers: &Modifiers) -> u8 {
    (modifiers.shift as u8) * 4 + (modifiers.alt as u8) * 8 + (modifiers.control as u8) * 16
}

/// Bytes for the shell, from a key the app binds elsewhere (Tab, a Ctrl+W
/// that closes tabs): bound again in the terminal's context so they reach
/// the shell.
#[derive(Clone, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = terminal, no_json)]
pub struct SendText(pub String);

actions!(terminal, [Copy, Paste, ScrollPageUp, ScrollPageDown]);

/// The terminals by their hook id, for the agent events that name one.
#[derive(Default)]
struct Terminals(std::collections::HashMap<u64, WeakEntity<TerminalPanel>>);

impl Global for Terminals {}

static NEXT_HOOK_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub fn init(cx: &mut App) {
    cx.set_global(Terminals::default());
    // Agent hooks report here; each event goes to the terminal it names.
    if let Some(mut events) = agent::start() {
        cx.spawn(async move |cx| {
            while let Some(event) = events.next().await {
                _ = cx.update(|cx| {
                    let terminal = cx
                        .global::<Terminals>()
                        .0
                        .get(&event.pane)
                        .and_then(WeakEntity::upgrade);
                    if let Some(terminal) = terminal {
                        terminal.update(cx, |terminal, cx| terminal.agent_event(&event, cx));
                    }
                });
            }
        })
        .detach();
    }
    crate::pane::register(cx, TERMINAL, |data, window, cx| {
        let cwd = data["cwd"]
            .as_str()
            .map(PathBuf::from)
            .filter(|dir| crate::remote::is_dir_now(dir))
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
        let program = data["program"].as_str().map(str::to_string);
        let agent = saved_agent(data);
        let command = restored_command(data);
        let history = data["scrollback"].as_str().map(str::to_string);
        let launch = Launch {
            cwd,
            program,
            command,
            history,
            agent,
            server: data["term"].as_u64(),
        };
        std::rc::Rc::new(cx.new(|cx| TerminalPanel::new(launch, window, cx)))
    });
    // Tab moves the focus through the window elsewhere; here it is the
    // shell's. The commands' keys (copy, paste, scrolling) are the keymap's.
    let context = Some(CONTEXT);
    cx.bind_keys([
        KeyBinding::new("tab", SendText("\t".into()), context),
        KeyBinding::new("shift-tab", SendText("\x1b[Z".into()), context),
    ]);
}

/// Whether a saved tab is a coding agent's. Older saves do not say: theirs is
/// when its program is a known agent.
pub fn saved_agent(data: &Value) -> bool {
    data["agent"].as_bool().unwrap_or_else(|| {
        data["program"]
            .as_str()
            .is_some_and(|p| agent::resume(p, None, true).is_some())
    })
}

/// A saved tab returns to the conversation its hooks named. Older saves
/// without a resume command use the agent's fallback for the current folder.
fn restored_command(data: &Value) -> Option<String> {
    data["resume"].as_str().map(str::to_string).or_else(|| {
        data["program"].as_str().map(|program| {
            agent::resume(program, None, false).unwrap_or_else(|| program.to_string())
        })
    })
}

/// What a plain Ctrl+letter sends a terminal's program (Ctrl+W: 0x17): such
/// a key reaches the program even when a command has it (see `keymap`).
pub fn control_text(keystroke: &Keystroke) -> Option<String> {
    let m = &keystroke.modifiers;
    let only_ctrl = m.control && !m.alt && !m.shift && !m.platform && !m.function;
    let letter = keystroke.key.len() == 1 && keystroke.key.as_bytes()[0].is_ascii_lowercase();
    (only_ctrl && letter).then(|| char::from(keystroke.key.as_bytes()[0] - b'a' + 1).to_string())
}

/// What a terminal is started with.
pub struct Launch {
    pub cwd: PathBuf,
    /// The program the tab is (`claude`), `None` for a plain shell.
    pub program: Option<String>,
    /// What the shell runs first (`claude --continue` when a session comes back).
    pub command: Option<String>,
    /// The text a restored shell showed last time, for its scrollback.
    pub history: Option<String>,
    /// A coding agent, for default groups (Agents rather than Terminals).
    pub agent: bool,
    /// For a folder on a server: the terminal there this tab showed last
    /// time, which may run still.
    pub server: Option<u64>,
}

/// The program a terminal runs, by its preset's name when there is one.
fn program_label(program: &str, cx: &App) -> String {
    if let Some(preset) = Settings::get(cx)
        .presets
        .iter()
        .find(|p| p.command.trim() == program)
    {
        return preset.name.clone();
    }
    match program {
        "claude" => "Claude Code".into(),
        other => other.split_whitespace().next().unwrap_or(other).to_string(),
    }
}

/// The shell from Settings; else `pwsh` when it is installed, else Windows
/// PowerShell (the login shell, `$SHELL`, elsewhere: zsh on a Mac).
/// `TERM_SHELL` overrides the automatic choice, as in den.
fn shell(setting: &str) -> String {
    if !setting.trim().is_empty() {
        return setting.trim().to_string();
    }
    if let Ok(shell) = std::env::var("TERM_SHELL") {
        return shell;
    }
    if cfg!(windows) {
        let on_path = |exe: &str| {
            std::env::var_os("PATH")
                .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(exe).is_file()))
        };
        if on_path("pwsh.exe") {
            "pwsh.exe".into()
        } else {
            "powershell.exe".into()
        }
    } else {
        // Not /bin/sh: Ubuntu's is dash, which den has no integration for.
        let fallback = if cfg!(target_os = "macos") {
            "/bin/zsh"
        } else {
            "/bin/bash"
        };
        std::env::var("SHELL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| fallback.into())
    }
}

/// Whether a terminal in `cwd` runs in WSL, and in which distribution
/// (`Some(None)`: the default one, unknown). The shell setting `wsl`
/// (`wsl -d Ubuntu`) asks for it; with no shell chosen, a folder inside a
/// distribution opens in it.
fn wsl_target(setting: &str, shell: &str, cwd: &Path) -> Option<Option<String>> {
    if !cfg!(windows) {
        return None;
    }
    let automatic = setting.trim().is_empty() && std::env::var_os("TERM_SHELL").is_none();
    let target = wsl::shell(shell).or_else(|| {
        automatic
            .then(|| wsl::split(cwd).map(|(distro, _)| Some(distro)))
            .flatten()
    })?;
    Some(target.or_else(wsl::default_distro))
}

/// Whether a preset's command is a shell (`wsl -d Ubuntu`, `bash`, `pwsh`):
/// its terminal runs that in place of the default shell, not inside it, so
/// it gets den's integration for that shell.
pub fn is_shell(command: &str) -> bool {
    let command = command.trim();
    if cfg!(windows) && wsl::shell(command).is_some() {
        return true;
    }
    !command.contains(char::is_whitespace)
        && matches!(
            exe_name(command).to_lowercase().as_str(),
            "bash" | "zsh" | "fish" | "nu" | "sh" | "pwsh" | "powershell" | "cmd"
        )
}

/// The title bash's usual prompt sets, as Ubuntu's `.bashrc` does:
/// `me@host: ~/den` (or `me@host:~/den`).
fn is_prompt_title(title: &str) -> bool {
    title
        .split_once(':')
        .is_some_and(|(who, _)| who.contains('@') && !who.contains(char::is_whitespace))
}

/// `pwsh` for `C:\…\pwsh.exe`.
fn exe_name(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string())
}

/// Events the parser raises while it runs, handled after each batch of output.
#[derive(Clone, Default)]
struct Listener(Arc<Mutex<Vec<TermEvent>>>);

impl EventListener for Listener {
    fn send_event(&self, event: TermEvent) {
        if let Ok(mut events) = self.0.lock() {
            events.push(event);
        }
    }
}

struct GridSize {
    columns: usize,
    lines: usize,
}

/// The last `max` lines of `term` (`lines` by `columns`) as plain text,
/// trailing blank lines dropped: that much of the history and the screen,
/// not all of the history.
fn tail_text(term: &Term<Listener>, lines: usize, columns: usize, max: usize) -> String {
    let history = term.grid().history_size().min(max) as i32;
    let start = alacritty_terminal::index::Point::new(Line(-history), Column(0));
    let end = alacritty_terminal::index::Point::new(
        Line(lines as i32 - 1),
        Column(columns.saturating_sub(1)),
    );
    let text = graphics::without_placeholders(term.bounds_to_string(start, end));
    let lines: Vec<&str> = text.trim_end().lines().collect();
    lines[lines.len().saturating_sub(max)..].join("\n")
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.lines
    }

    fn screen_lines(&self) -> usize {
        self.lines
    }

    fn columns(&self) -> usize {
        self.columns
    }
}

/// The live half of a terminal; absent when the shell could not start.
enum Pty {
    Local {
        master: Box<dyn MasterPty + Send>,
        writer: Box<dyn Write + Send>,
        child: Box<dyn Child + Send + Sync>,
    },
    /// On a server, which keeps it running; den is attached to it.
    Remote(term::Session),
}

/// A terminal on a server, as this tab knows it.
struct Served {
    /// Its name there.
    id: u64,
    /// The offset of the output shown so far.
    shown: u64,
    /// Output before this offset is old news: no alert, no answer for it.
    old_until: Option<u64>,
    /// Not started yet (a new tab), or found gone: to be started.
    fresh: bool,
    /// Attached once before: what was missed since is asked for.
    seen: bool,
    /// The shell to run in place of the user's own there, and what it runs
    /// first.
    shell: Option<String>,
    command: Option<String>,
    /// Asking the server, or waiting to.
    connecting: bool,
    /// The next reset keeps what is shown (a terminal just started, under
    /// the last session's text).
    keep_screen: bool,
}

pub struct TerminalPanel {
    focus_handle: FocusHandle,
    cwd: PathBuf,
    /// The program run in the shell (`claude`), or `None` for a plain shell.
    program: Option<String>,
    agent: bool,
    shell_name: String,
    /// Runs in WSL: `Some` with the distribution, when known.
    wsl: Option<Option<String>>,
    term: Term<Listener>,
    parser: Processor,
    events: Listener,
    pty: Option<Pty>,
    /// For a folder on a server: the terminal there.
    served: Option<Served>,
    /// Feeding old news: the screen follows, nothing answers or alerts.
    quiet: bool,
    error: Option<SharedString>,
    title: Option<SharedString>,
    exited: bool,
    /// It was killed outright rather than left: what the system does to a
    /// terminal to free memory.
    killed: bool,
    /// The programs the kernel had killed for memory in this terminal when
    /// its prompt last came back (`scope::memory_kills`).
    memory_kills: u64,
    columns: usize,
    lines: usize,
    cell: Size<Pixels>,
    /// Where the grid starts in the window, from the last layout.
    origin: Point<Pixels>,
    /// The last session's text, to lay out once the view has its size, and
    /// the console's output held back until then.
    restore: Option<(String, Vec<u8>)>,
    selecting: bool,
    /// The link under the pointer while Ctrl is held: its screen row and columns.
    hover_link: Option<(usize, Range<usize>)>,
    /// The last link found under the pointer, and the last cell with none,
    /// for the pointer moving within them; forgotten as the screen changes.
    link_cache: Option<(usize, Range<usize>, Link)>,
    no_link_at: Option<(usize, usize)>,
    /// Where the selection was last dragged to; a move within that cell
    /// changes nothing.
    drag_at: Option<(GridPoint, GridSide)>,
    /// The program has the mouse (Codex, vim, htop): the button it was told
    /// is held, and the cell it last heard of, so a move within it sends
    /// nothing.
    app_button: Option<MouseButton>,
    app_mouse_at: Option<(usize, usize)>,
    /// The screen cell the pointer was last over, and the keys held then:
    /// they decide how it looks.
    pointer: (usize, usize),
    pointer_modifiers: Modifiers,
    osc: osc::OscScanner,
    /// The pictures programs show (the Kitty graphics protocol).
    graphics: graphics::Graphics,
    /// The size in pixels the pty was last given.
    pty_pixels: (u16, u16),
    /// Names this terminal to the agent hooks.
    hook_id: u64,
    /// The program it was started with still runs (until the shell's prompt
    /// comes back).
    program_running: bool,
    /// The Claude Code conversation running here, from its hooks: `None`
    /// while none runs, `Some(None)` for a new one not yet named.
    claude_session: Option<Option<String>>,
    /// Codex's exact resume command, from its callback. Kept from launch
    /// until another callback arrives, including an immediate second restart.
    codex_resume: Option<String>,
    /// The last alert, so a burst (a bell and a hook) alerts once.
    last_alert: Option<std::time::Instant>,
    /// Wheel movement not yet sent as a page to a full-screen program.
    wheel_lines: i32,
    /// Redrawing on focus and blur, in the window the terminal is drawn in
    /// (it changes when its tab moves to a floating window).
    focus_window: Option<WindowId>,
    _focus_subscriptions: Vec<Subscription>,
    /// Redrawn when Settings change (the font, its size).
    _settings: Subscription,
    _reader: Option<Task<()>>,
}

impl TerminalPanel {
    /// `command` is what the shell runs first (`claude --continue` when a
    /// session comes back), `program` what the tab is (`claude`).
    pub fn new(launch: Launch, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let Launch {
            cwd,
            program,
            command,
            history,
            agent,
            server,
        } = launch;
        let remote = crate::remote::is_remote(&cwd);
        let (columns, lines) = (100, 30);
        let events = Listener::default();
        let settings = Settings::get(cx).clone();
        let config = Config {
            scrolling_history: settings.scrollback,
            ..Config::default()
        };
        let term = Term::new(config, &GridSize { columns, lines }, events.clone());
        let focus_handle = cx.focus_handle();
        // A preset that is a shell runs as the shell, with nothing to run first.
        let own_shell = program.as_deref().is_some_and(is_shell);
        let shell = match &program {
            Some(program) if own_shell => program.trim().to_string(),
            _ => shell(&settings.shell),
        };
        let wsl = match remote {
            true => None,
            false => wsl_target(
                if own_shell { &shell } else { &settings.shell },
                &shell,
                &cwd,
            ),
        };
        let command = command.filter(|_| !own_shell);
        let shell_name = match &wsl {
            Some(distro) => distro.clone().unwrap_or_else(|| "wsl".into()),
            // The user's own shell on the server, whichever that is.
            None if remote && !own_shell => "shell".into(),
            None => exe_name(&shell),
        };
        let served = remote.then(|| Served {
            id: server.unwrap_or_else(term::new_id),
            shown: 0,
            old_until: None,
            fresh: server.is_none(),
            seen: false,
            shell: own_shell.then(|| shell.clone()),
            command: command.clone(),
            connecting: false,
            keep_screen: false,
        });
        let program_is_set = program.is_some() && !own_shell;
        let codex_resume = command
            .as_ref()
            .filter(|command| agent::is_codex(command))
            .cloned();
        let mut this = Self {
            focus_handle,
            cwd,
            program,
            agent,
            shell_name,
            wsl,
            term,
            parser: Processor::new(),
            events,
            pty: None,
            served,
            quiet: false,
            error: None,
            title: None,
            exited: false,
            killed: false,
            memory_kills: 0,
            columns,
            lines,
            cell: size(px(8.), px(17.)),
            origin: Point::default(),
            restore: None,
            selecting: false,
            hover_link: None,
            link_cache: None,
            no_link_at: None,
            drag_at: None,
            app_button: None,
            app_mouse_at: None,
            pointer: (0, 0),
            pointer_modifiers: Modifiers::default(),
            osc: osc::OscScanner::default(),
            graphics: graphics::Graphics::default(),
            pty_pixels: (0, 0),
            hook_id: NEXT_HOOK_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            last_alert: None,
            claude_session: None,
            codex_resume,
            program_running: program_is_set,
            wheel_lines: 0,
            focus_window: None,
            _focus_subscriptions: Vec::new(),
            _settings: cx.observe_global::<Settings>(|_, cx| cx.notify()),
            _reader: None,
        };
        if let Some(history) = history.filter(|h| !h.trim().is_empty()) {
            // Laid out in `fit`, at the view's size: the console's first
            // question is where the cursor is, and it paints from that row
            // down, so the text must have its final shape by then for the
            // prompt to follow it directly.
            this.restore = Some((
                format!("{}\r\n", history.trim_end().replace('\n', "\r\n")),
                Vec::new(),
            ));
        }
        let weak = cx.weak_entity();
        cx.global_mut::<Terminals>().0.insert(this.hook_id, weak);
        if remote {
            this.connect(cx);
        } else if let Err(err) = this.spawn(&shell, command, columns, lines, cx) {
            this.error = Some(format!("Could not start the shell: {err}").into());
        }
        this.watch_focus(window, cx);
        // The pictures shown leave the GPU with the tab.
        cx.on_release(|this, cx| {
            for image in this.graphics.clear() {
                cx.drop_image(image, None);
            }
        })
        .detach();
        this
    }

    /// Redraw when focus comes or goes in `window`, once per window.
    fn watch_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = window.window_handle().window_id();
        if self.focus_window == Some(id) {
            return;
        }
        self.focus_window = Some(id);
        let focus = self.focus_handle.clone();
        self._focus_subscriptions = vec![
            cx.on_focus(&focus, window, |_, _, cx| cx.notify()),
            cx.on_blur(&focus, window, |_, _, cx| cx.notify()),
        ];
    }

    fn spawn(
        &mut self,
        shell: &str,
        command: Option<String>,
        columns: usize,
        lines: usize,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let pair = native_pty_system().openpty(PtySize {
            rows: lines as u16,
            cols: columns as u16,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        let lower = shell.to_lowercase();
        let powershell = lower.contains("powershell") || lower.contains("pwsh");
        let mut cmd = CommandBuilder::new(if self.wsl.is_some() { "wsl.exe" } else { shell });
        if let Some(distro) = &self.wsl {
            // A folder in this distribution by its Linux path; one in another
            // distribution would not translate, so home instead.
            let start = match (wsl::split(&self.cwd), distro) {
                (Some((cwd_distro, linux)), Some(distro))
                    if cwd_distro.eq_ignore_ascii_case(distro) =>
                {
                    linux
                }
                (Some(_), _) => "~".into(),
                (None, _) => self.cwd.to_string_lossy().into(),
            };
            if let Some(distro) = distro {
                cmd.args(["-d", distro]);
            }
            cmd.args(["--cd", &start, "--exec", "/bin/sh", "-c", unix::WSL_BOOT]);
            unix::configure_wsl(&mut cmd, self.hook_id, command.as_deref());
        } else if powershell {
            // The prompt hook, the `claude` wrapper that adds the agent hooks,
            // and the program, if any, after the profile loads.
            let mut script = osc::POWERSHELL_HOOK.to_string();
            script.push_str(&agent::powershell_wrapper(self.hook_id).unwrap_or_default());
            if let Some(command) = &command {
                script.push_str(&agent::inject(self.hook_id, command, true));
                script.push('\n');
            }
            cmd.args([
                "-NoLogo",
                "-NoExit",
                "-EncodedCommand",
                &osc::encode_powershell(&script),
            ]);
        } else if unix::configure(&mut cmd, shell, self.hook_id, command.as_deref()) {
            // zsh or bash on macOS or Linux: den's rc files do the rest.
        } else {
            cmd.env("PROMPT_COMMAND", osc::BASH_HOOK);
            if let Some(command) = &command {
                let command = agent::inject(self.hook_id, command, false);
                cmd.args(["-c", &format!("{command}; exec {shell}")]);
            }
        }
        // wsl.exe starts in the folder `--cd` names; its own must be a local one.
        match std::env::var_os("USERPROFILE").filter(|_| self.wsl.is_some()) {
            Some(home) => cmd.cwd(home),
            None => cmd.cwd(&self.cwd),
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        // Programs that know den can show pictures (`graphics`).
        cmd.env("TERM_PROGRAM", "den");
        cmd.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
        // A den started from a Claude Code session must not hand that session's
        // markers on: Claude Code in a tab would take itself for a child session.
        for (key, _) in std::env::vars_os() {
            let key = key.to_string_lossy();
            if key.starts_with("CLAUDE_CODE") || key == "CLAUDECODE" || key.starts_with("GPUI_") {
                cmd.env_remove(key.as_ref());
            }
        }
        // A group of its own where the system has them: out of memory, it
        // ends this terminal, not den and every other one (`scope`).
        if self.wsl.is_none() {
            let what = format!("den terminal in {}", self.cwd.display());
            cmd.get_argv_mut().splice(0..0, scope::prefix(&what));
        }
        let child = pair.slave.spawn_command(cmd)?;
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;

        // Blocking reads on a thread of their own; the view parses on its side.
        let (tx, mut rx) = mpsc::unbounded::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut buf = [0u8; 16 * 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.unbounded_send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        self._reader = Some(cx.spawn(async move |this, cx| {
            while let Some(mut bytes) = rx.next().await {
                // Take whatever else has arrived, so a burst draws once.
                while let Ok(more) = rx.try_recv() {
                    bytes.extend(more);
                }
                if this.update(cx, |this, cx| this.feed(&bytes, cx)).is_err() {
                    return;
                }
            }
            _ = this.update(cx, |this, cx| {
                this.exited = true;
                cx.notify();
            });
            // How the shell ended, known a moment after its output ends.
            for _ in 0..20 {
                let Ok(status) = this.update(cx, |this, _| match &mut this.pty {
                    Some(Pty::Local { child, .. }) => child.try_wait().ok(),
                    _ => None,
                }) else {
                    return;
                };
                match status {
                    Some(Some(status)) => {
                        scope::sweep_later();
                        if scope::killed(status.signal()) {
                            _ = this.update(cx, |this, cx| this.was_killed(cx));
                        }
                        return;
                    }
                    Some(None) => {
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(50))
                            .await;
                    }
                    None => return,
                }
            }
        }));
        self.pty = Some(Pty::Local {
            master: pair.master,
            writer,
            child,
        });
        Ok(())
    }

    /// The shell was killed, not left: said in the tab, and to a user who
    /// is looking elsewhere.
    fn was_killed(&mut self, cx: &mut Context<Self>) {
        self.killed = true;
        self.last_alert = None;
        self.alert(AlertKind::Killed, Some(KILLED_NOTE.into()), cx);
        cx.notify();
    }

    /// The prompt is back: said if the kernel killed for memory what ran
    /// before it (the shell only prints "Killed", which nobody looking
    /// elsewhere reads).
    fn check_memory_kills(&mut self, cx: &mut Context<Self>) {
        let Some(Pty::Local { child, .. }) = &self.pty else {
            return;
        };
        let Some(kills) = child.process_id().and_then(scope::memory_kills) else {
            return;
        };
        if kills > std::mem::replace(&mut self.memory_kills, kills) {
            self.last_alert = None;
            self.alert(
                AlertKind::ProgramKilled,
                Some(PROGRAM_KILLED_NOTE.into()),
                cx,
            );
        }
    }

    /// Attach to this tab's terminal on its server, starting it there when
    /// it does not run (a new tab; one whose terminal ended with the
    /// server): off the UI thread, and again whenever the server is back in
    /// reach (`Workspace::link_changed`).
    pub(crate) fn connect(&mut self, cx: &mut Context<Self>) {
        let size = (self.columns as u16, self.lines as u16);
        let Some(served) = &mut self.served else {
            return;
        };
        if self.pty.is_some() || served.connecting || self.exited {
            return;
        }
        served.connecting = true;
        let (id, fresh) = (served.id, served.fresh);
        let have = served.seen.then_some(served.shown);
        let (shell, command) = (served.shell.clone(), served.command.clone());
        let cwd = self.cwd.clone();
        let asked = crate::remote::spawn(&self.cwd, cx, move || {
            if !fresh {
                match term::attach(&cwd, id, have) {
                    Ok((session, events)) => return Ok((session, events, false)),
                    // Not running any more: started anew, below.
                    Err(remote::Error::Failed(fault))
                        if fault.kind == remote::FaultKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            term::spawn(&cwd, &cwd, id, shell.as_deref(), command.as_deref(), size)?;
            let (session, events) = term::attach(&cwd, id, None)?;
            Ok((session, events, true))
        });
        self._reader = Some(cx.spawn(async move |this, cx| {
            let (session, mut events, anew) = match asked.await {
                Ok(attached) => attached,
                Err(error) => {
                    _ = this.update(cx, |this, cx| {
                        if let Some(served) = &mut this.served {
                            served.connecting = false;
                        }
                        this.error = Some(error.to_string().into());
                        cx.notify();
                    });
                    return;
                }
            };
            let attached = this.update(cx, |this, cx| {
                let Some(served) = &mut this.served else {
                    return;
                };
                served.connecting = false;
                // Started anew under the last session's text: that stays.
                served.keep_screen = anew && !served.seen;
                served.fresh = false;
                served.seen = true;
                if anew {
                    served.shown = 0;
                }
                this.error = None;
                session.resize(this.columns as u16, this.lines as u16);
                this.pty = Some(Pty::Remote(session));
                // Saved with the tab: which terminal to come back to.
                cx.emit(PaneEvent::SessionChanged);
                cx.notify();
            });
            if attached.is_err() {
                return;
            }
            while let Some(event) = events.next().await {
                // Take whatever else has arrived, so a burst draws once.
                let mut burst = vec![event];
                while let Ok(more) = events.try_recv() {
                    burst.push(more);
                }
                let told = this.update(cx, |this, cx| {
                    for event in burst {
                        this.told(event, cx);
                    }
                });
                if told.is_err() {
                    return;
                }
            }
            // The terminal ended, or the connection: that one runs on, and
            // is come back to.
            _ = this.update(cx, |this, cx| {
                this.pty = None;
                if !this.exited {
                    this.error = Some("The connection to the server was lost.".into());
                }
                cx.notify();
            });
        }));
    }

    /// The terminal on the server said something.
    fn told(&mut self, event: term::Event, cx: &mut Context<Self>) {
        let Some(served) = &mut self.served else {
            return;
        };
        match event {
            term::Event::Reset {
                from,
                live,
                cols,
                rows,
            } => {
                served.shown = from;
                served.old_until = Some(live);
                if std::mem::take(&mut served.keep_screen) {
                    return;
                }
                // What is shown goes; what comes is laid out at the size it
                // was printed at (`fit` then makes it this view's again).
                self.parser = Processor::new();
                self.osc = osc::OscScanner::default();
                self.parser.advance(&mut self.term, b"\x1bc");
                for image in self.graphics.clear() {
                    cx.drop_image(image, None);
                }
                self.graphics.splitter = graphics::Splitter::default();
                (self.columns, self.lines) = (cols as usize, rows as usize);
                let (columns, lines) = (self.columns, self.lines);
                self.term.resize(GridSize { columns, lines });
                self.forget_links();
                self.forget_events();
                cx.notify();
            }
            term::Event::Resumed => {}
            term::Event::Output { offset, bytes } => {
                let end = offset + bytes.len() as u64;
                if end <= served.shown {
                    return;
                }
                served.shown = end;
                self.quiet = served.old_until.is_some_and(|live| offset < live);
                if served.old_until.is_some_and(|live| end >= live) {
                    served.old_until = None;
                }
                self.feed(&bytes, cx);
                self.quiet = false;
                if let Some(Pty::Remote(session)) = &self.pty {
                    session.ack(end);
                }
            }
            term::Event::Modes(bytes) => {
                served.old_until = None;
                self.parser.advance(&mut self.term, &bytes);
                self.forget_events();
                cx.notify();
            }
            term::Event::Hook { agent, kind, body } => {
                let event = agent::AgentEvent {
                    agent,
                    pane: self.hook_id,
                    kind,
                    body,
                };
                self.agent_event(&event, cx);
            }
            term::Event::Exited => {
                self.exited = true;
                cx.emit(PaneEvent::SessionChanged);
                cx.notify();
            }
        }
    }

    /// Drop what the terminal asked for while it was fed.
    fn forget_events(&mut self) {
        if let Ok(mut events) = self.events.0.lock() {
            events.clear();
        }
    }

    /// The tab was closed: its terminal on a server ends with it (one den
    /// only went away from runs on).
    pub(crate) fn closed(&self) {
        match (&self.pty, &self.served) {
            (Some(Pty::Remote(session)), _) => session.kill(),
            // Out of reach now: ended when the server is back.
            (None, Some(served)) if !served.fresh && !self.exited => {
                crate::remote::kill_later(&self.cwd, served.id)
            }
            _ => {}
        }
    }

    fn feed(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        if let Some((_, held)) = &mut self.restore {
            held.extend_from_slice(bytes);
            return;
        }
        self.forget_links();
        let (mut cwd, mut messages) = (None, Vec::new());
        for (number, body) in self.osc.scan(bytes) {
            if let Some(dir) = osc::cwd_of(number, &body) {
                // A shell in WSL names a Linux folder; den keeps the Windows one.
                cwd = match &self.wsl {
                    Some(distro) if dir.to_string_lossy().starts_with('/') => {
                        wsl::to_windows(distro.as_deref(), &dir.to_string_lossy()).or(cwd)
                    }
                    // A shell on a server names a folder there.
                    _ if self.served.is_some() => {
                        Some(remote::resolve(&self.cwd, &dir.to_string_lossy()))
                    }
                    _ => Some(dir),
                };
            } else if let Some(message) = osc::notification_of(number, &body) {
                // (Not for old news.)
                if !self.quiet {
                    messages.push(message);
                }
            }
        }
        if let Some(cwd) = cwd {
            self.cwd = cwd;
            self.check_memory_kills(cx);
            // The shell's prompt is back: whatever program or Claude Code ran
            // has ended.
            let had_claude = self.claude_session.take().is_some();
            // A Codex preset keeps its last conversation even after the CLI
            // exits; a plain shell returns as a shell after a typed Codex exits.
            let had_codex = self.program.as_deref().is_none_or(|p| !agent::is_codex(p))
                && self.codex_resume.take().is_some();
            if self.program_running || had_claude || had_codex {
                self.program_running = false;
                cx.emit(PaneEvent::SessionChanged);
            }
        }
        for message in messages {
            let codex = self
                .program
                .as_deref()
                .map(|p| agent::program_of(p.split_whitespace().next().unwrap_or(p)))
                .as_deref()
                == Some("codex");
            let kind = match message.to_lowercase() {
                _ if !codex => AlertKind::Attention,
                text if text.contains("approv")
                    || text.contains("permission")
                    || text.contains("waiting") =>
                {
                    AlertKind::Input
                }
                _ => AlertKind::Done,
            };
            let message =
                (!message.trim().eq_ignore_ascii_case("agent turn complete")).then_some(message);
            self.alert(kind, message, cx);
        }
        self.advance(bytes, cx);
        let events: Vec<TermEvent> = self
            .events
            .0
            .lock()
            .map(|mut e| std::mem::take(&mut *e))
            .unwrap_or_default();
        for event in events {
            match event {
                // Old news: its questions were answered, its bell has rung.
                _ if self.quiet
                    && !matches!(event, TermEvent::Title(_) | TermEvent::ResetTitle) => {}
                TermEvent::PtyWrite(text) => self.write(text.as_bytes()),
                TermEvent::Title(title) => {
                    self.title = Some(title.into());
                    cx.emit(PaneEvent::Changed);
                }
                TermEvent::ResetTitle => {
                    self.title = None;
                    cx.emit(PaneEvent::Changed);
                }
                TermEvent::Bell => self.alert(AlertKind::Attention, None, cx),
                TermEvent::ClipboardStore(_, text) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(text))
                }
                TermEvent::ClipboardLoad(_, format) => {
                    let text = cx
                        .read_from_clipboard()
                        .and_then(|item| item.text())
                        .unwrap_or_default();
                    self.write(format(&text).as_bytes());
                }
                TermEvent::TextAreaSizeRequest(format) => {
                    let size = WindowSize {
                        num_lines: self.lines as u16,
                        num_cols: self.columns as u16,
                        cell_width: self.cell.width.as_f32() as u16,
                        cell_height: self.cell.height.as_f32() as u16,
                    };
                    self.write(format(size).as_bytes());
                }
                TermEvent::ColorRequest(index, format) => {
                    let theme = cx.theme();
                    let palette =
                        colors::Palette::new(theme.foreground, theme.background, theme.selection);
                    let rgb = palette.rgb(index);
                    self.write(format(rgb).as_bytes());
                }
                _ => {}
            }
        }
        cx.notify();
    }

    /// Parse output, running the graphics commands in it where they stand:
    /// a picture goes where the cursor is when its command comes. Answers go
    /// with the parser's, in order.
    fn advance(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        let env = graphics::Env {
            cell: (self.cell.width.as_f32(), self.cell.height.as_f32()),
            files: match (&self.served, &self.wsl) {
                (Some(_), _) => graphics::Files::None,
                (None, Some(distro)) => graphics::Files::Wsl(distro.clone()),
                (None, None) => graphics::Files::Local,
            },
        };
        let cell = (
            self.cell.width.as_f32() as u16,
            self.cell.height.as_f32() as u16,
        );
        let mut splitter = std::mem::take(&mut self.graphics.splitter);
        let mut dropped = Vec::new();
        splitter.split(bytes, &mut |piece| match piece {
            graphics::Piece::Text(text) => self.parser.advance(&mut self.term, text),
            graphics::Piece::Graphics(body) => {
                let out = self
                    .graphics
                    .run(body, &mut self.term, &mut self.parser, &env);
                if let Some(reply) = out.reply {
                    self.events.send_event(TermEvent::PtyWrite(reply));
                }
                dropped.extend(out.dropped);
            }
            graphics::Piece::CellSize => self.events.send_event(TermEvent::PtyWrite(format!(
                "\x1b[6;{};{}t",
                cell.1, cell.0
            ))),
            graphics::Piece::Version => self.events.send_event(TermEvent::PtyWrite(format!(
                "\x1bP>|den {}\x1b\\",
                env!("CARGO_PKG_VERSION")
            ))),
        });
        self.graphics.splitter = splitter;
        for image in dropped {
            cx.drop_image(image, None);
        }
    }

    /// Tell the workspace the program wants the user, at most once in two seconds.
    fn alert(&mut self, kind: AlertKind, message: Option<String>, cx: &mut Context<Self>) {
        let now = std::time::Instant::now();
        if self
            .last_alert
            .is_some_and(|last| now.duration_since(last).as_secs_f32() < 2.)
        {
            return;
        }
        self.last_alert = Some(now);
        cx.emit(PaneEvent::Alert { kind, message });
    }

    /// A hook of the agent running here reported.
    fn agent_event(&mut self, event: &agent::AgentEvent, cx: &mut Context<Self>) {
        if event.agent == "codex" {
            if let Some(resume) = agent::codex_notified_resume(self.program.as_deref(), &event.body)
            {
                if self.codex_resume.as_ref() != Some(&resume) {
                    self.codex_resume = Some(resume);
                    cx.emit(PaneEvent::SessionChanged);
                }
            }
            if event.kind == "done" {
                self.alert(AlertKind::Done, agent::message(&event.body), cx);
            }
            return;
        }
        let session = agent::hook_field(&event.body, "session_id");
        let previous = self.claude_session.clone();
        match event.kind.as_str() {
            "start" => {
                // A new or cleared conversation has no transcript to resume yet.
                let source = agent::hook_field(&event.body, "source").unwrap_or_default();
                self.claude_session = Some(if source == "startup" || source == "clear" {
                    None
                } else {
                    session
                });
                if self.claude_session != previous {
                    cx.emit(PaneEvent::SessionChanged);
                }
                return;
            }
            _ if session.is_some() => self.claude_session = Some(session),
            _ => {}
        }
        if self.claude_session != previous {
            cx.emit(PaneEvent::SessionChanged);
        }
        let kind = match event.kind.as_str() {
            // Not done yet: the agents report back with another turn.
            "done" if agent::background_pending(&event.body) => return,
            "done" => AlertKind::Done,
            "input" => AlertKind::Input,
            _ => return,
        };
        // A hook says more than the bell that may come with it.
        self.last_alert = None;
        self.alert(kind, agent::message(&event.body), cx);
    }

    /// The title the program set, without the spinner or status glyph it
    /// leads with while it works.
    pub fn title_text(&self) -> Option<String> {
        let title = self.title.as_ref()?;
        let text = title
            .trim_start_matches(|c: char| !c.is_alphanumeric())
            .trim();
        (!text.is_empty()).then(|| text.to_string())
    }

    fn write(&mut self, bytes: &[u8]) {
        match &mut self.pty {
            Some(Pty::Local { writer, .. }) => {
                _ = writer.write_all(bytes);
                _ = writer.flush();
            }
            Some(Pty::Remote(session)) => session.write(bytes),
            None => {}
        }
    }

    /// Typing goes to the shell, drops the selection and brings the view back
    /// to the bottom.
    fn input(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        if self.term.grid().display_offset() != 0 {
            self.term.scroll_display(Scroll::Bottom);
        }
        if self.term.selection.take().is_some() {
            cx.notify();
        }
        self.write(bytes);
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            // No text, so maybe an image. The program gets the Ctrl+V itself:
            // Claude Code reads an image off the clipboard when it sees one.
            self.input(b"\x16", cx);
            return;
        };
        // Line ends as a terminal sends them, wrapped for programs that ask.
        let text = text.replace("\r\n", "\r").replace('\n', "\r");
        if self.term.mode().contains(TermMode::BRACKETED_PASTE) {
            self.input(format!("\x1b[200~{text}\x1b[201~").as_bytes(), cx);
        } else {
            self.input(text.as_bytes(), cx);
        }
    }

    /// Copy the selection, if there is one; `false` when there was nothing.
    fn copy(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(text) = self
            .term
            .selection_to_string()
            .map(graphics::without_placeholders)
            .filter(|text| !text.is_empty())
        else {
            return false;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.term.selection = None;
        cx.notify();
        true
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        // Ctrl+C copies while there is a selection, as in Windows Terminal
        // (Cmd+C on macOS, where Ctrl+C always interrupts).
        if keystroke.key == "c"
            && keystroke.modifiers.secondary()
            && !keystroke.modifiers.shift
            && !keystroke.modifiers.alt
            && self.copy(cx)
        {
            cx.stop_propagation();
            return;
        }
        let app_cursor = self.term.mode().contains(TermMode::APP_CURSOR);
        if let Some(bytes) = keys::key_bytes(keystroke, app_cursor) {
            self.input(&bytes, cx);
            cx.stop_propagation();
        }
    }

    fn on_scroll(&mut self, event: &ScrollWheelEvent, _: &mut Window, cx: &mut Context<Self>) {
        let lines = match event.delta {
            ScrollDelta::Lines(delta) => delta.y * 3.,
            ScrollDelta::Pixels(delta) => delta.y.as_f32() / self.cell.height.as_f32().max(1.),
        };
        let lines = lines.round() as i32;
        if lines == 0 {
            return;
        }
        let mode = *self.term.mode();
        if mode.intersects(TermMode::MOUSE_MODE) {
            // The program asked for the mouse: real wheel events (SGR or X10).
            let (_, _, row, col) = self.cell_at(event.position);
            let button = (if lines > 0 { 64 } else { 65 }) | modifier_bits(&event.modifiers);
            for _ in 0..lines.unsigned_abs().min(10) {
                self.report_mouse(button, true, row, col);
            }
        } else if mode.contains(TermMode::ALT_SCREEN) {
            // A full-screen program that scrolls itself (Claude Code): pages,
            // not arrow keys, which would walk its prompt history.
            self.wheel_lines += lines;
            const PER_PAGE: i32 = 5;
            while self.wheel_lines.abs() >= PER_PAGE {
                let up = self.wheel_lines > 0;
                self.write(if up { b"\x1b[5~" } else { b"\x1b[6~" });
                self.wheel_lines -= if up { PER_PAGE } else { -PER_PAGE };
            }
        } else {
            self.term.scroll_display(Scroll::Delta(lines));
            self.forget_links();
            cx.notify();
        }
    }

    // -- Mouse ---------------------------------------------------------------

    /// Whether clicks go to the program, which asked for the mouse: all but
    /// a Shift+click, which selects in den as in other terminals.
    fn app_has_mouse(&self, modifiers: &Modifiers) -> bool {
        !modifiers.shift && self.term.mode().intersects(TermMode::MOUSE_MODE)
    }

    /// How the pointer looks: a beam where a drag selects text, an arrow where
    /// the program has the mouse, and a hand over what a click opens. Such a
    /// program's pictures count as that: Claude Code's open when clicked, and
    /// it asks for a hand only in terminals it knows by name.
    fn cursor_style(&self) -> CursorStyle {
        if self.hover_link.is_some() {
            return CursorStyle::PointingHand;
        }
        if !self.app_has_mouse(&self.pointer_modifiers) {
            return CursorStyle::IBeam;
        }
        let (row, col) = self.pointer;
        if row < self.lines && col < self.columns {
            let offset = self.term.grid().display_offset() as i32;
            let cell = &self.term.grid()[Line(row as i32 - offset)][Column(col)];
            if cell.c == graphics::PLACEHOLDER {
                return CursorStyle::PointingHand;
            }
        }
        CursorStyle::Arrow
    }

    /// Tell the program of a mouse event at a screen cell.
    fn report_mouse(&mut self, code: u8, pressed: bool, row: usize, col: usize) {
        if let Some(report) = mouse_report(*self.term.mode(), code, pressed, row, col) {
            self.write(&report);
        }
    }

    /// A button pressed while the program has the mouse.
    fn app_mouse_down(&mut self, event: &MouseDownEvent) {
        let Some(code) = button_code(event.button) else {
            return;
        };
        let (_, _, row, col) = self.cell_at(event.position);
        // A button still held (released outside den) goes up first.
        if let Some(held) = self.app_button.take()
            && let Some(held) = button_code(held)
        {
            self.report_mouse(held, false, row, col);
        }
        self.app_button = Some(event.button);
        self.app_mouse_at = Some((row, col));
        self.report_mouse(code | modifier_bits(&event.modifiers), true, row, col);
    }

    /// A button released: the program hears of it if it heard it go down.
    fn app_mouse_up(&mut self, event: &MouseUpEvent) {
        if self.app_button != Some(event.button) {
            return;
        }
        self.app_button = None;
        if let Some(code) = button_code(event.button) {
            let (_, _, row, col) = self.cell_at(event.position);
            self.app_mouse_at = Some((row, col));
            self.report_mouse(code | modifier_bits(&event.modifiers), false, row, col);
        }
    }

    /// The pointer moved: the program hears of it while a button it knows
    /// of is held (drag tracking) or always (motion tracking), once a cell.
    fn app_mouse_move(&mut self, event: &MouseMoveEvent) {
        let mode = *self.term.mode();
        let code = match self.app_button.and_then(button_code) {
            Some(code) if mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) => code,
            None if mode.contains(TermMode::MOUSE_MOTION) && event.pressed_button.is_none() => 3,
            _ => return,
        };
        let (_, _, row, col) = self.cell_at(event.position);
        if self.app_mouse_at == Some((row, col)) {
            return;
        }
        self.app_mouse_at = Some((row, col));
        self.report_mouse(code | 32 | modifier_bits(&event.modifiers), true, row, col);
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_handle.focus(window, cx);
        if event.modifiers.secondary() {
            if let Some((_, _, link)) = self.link_at(event.position) {
                self.open_link(link, cx);
                return;
            }
            // No link of den's: Ctrl+click is the program's, if it has the
            // mouse (Codex opens its own links so).
            if !self.app_has_mouse(&event.modifiers) {
                return;
            }
        }
        if self.app_has_mouse(&event.modifiers) {
            self.term.selection = None;
            self.app_mouse_down(event);
            cx.notify();
            return;
        }
        let (point, side, _, _) = self.cell_at(event.position);
        let kind = match event.click_count {
            1 => SelectionType::Simple,
            2 => SelectionType::Semantic,
            _ => SelectionType::Lines,
        };
        self.term.selection = Some(Selection::new(kind, point, side));
        self.selecting = true;
        self.drag_at = Some((point, side));
        cx.notify();
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        let looked = self.cursor_style();
        let (_, _, row, col) = self.cell_at(event.position);
        self.pointer = (row, col);
        self.pointer_modifiers = event.modifiers;
        if self.cursor_style() != looked {
            cx.notify();
        }
        if !event.modifiers.shift {
            self.app_mouse_move(event);
        }
        if self.selecting && event.pressed_button == Some(MouseButton::Left) {
            let (point, side, _, _) = self.cell_at(event.position);
            if self.drag_at != Some((point, side)) {
                self.drag_at = Some((point, side));
                if let Some(selection) = &mut self.term.selection {
                    selection.update(point, side);
                }
                cx.notify();
            }
        }
        let hover = event
            .modifiers
            .control
            .then(|| self.link_at(event.position))
            .flatten()
            .map(|(row, range, _)| (row, range));
        if hover != self.hover_link {
            self.hover_link = hover;
            cx.notify();
        }
    }

    fn on_mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.app_mouse_up(event);
        if event.button != MouseButton::Left {
            return;
        }
        self.selecting = false;
        // A click without a drag selects nothing.
        if self.term.selection.as_ref().is_none_or(Selection::is_empty) {
            self.term.selection = None;
            cx.notify();
        }
    }

    /// The characters of a screen row, one per column.
    fn row_text(&self, row: usize) -> Vec<char> {
        let offset = self.term.grid().display_offset() as i32;
        let line = &self.term.grid()[Line(row as i32 - offset)];
        (0..self.columns)
            .map(|col| {
                let cell = &line[Column(col)];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    ' '
                } else {
                    cell.c
                }
            })
            .collect()
    }

    /// The target of the hyperlink (OSC 8) at a screen cell, with the
    /// columns of the row it covers.
    fn hyperlink_at(&self, row: usize, col: usize) -> Option<(Range<usize>, String)> {
        let offset = self.term.grid().display_offset() as i32;
        let line = &self.term.grid()[Line(row as i32 - offset)];
        let columns = self.columns.min(line.len());
        // (A picture's cells carry it in their hyperlink: not a link.)
        let link = line[Column(col)]
            .hyperlink()
            .filter(|link| !graphics::is_tag(link.uri()))?;
        let same = |c: usize| line[Column(c)].hyperlink().as_ref() == Some(&link);
        let mut start = col;
        while start > 0 && same(start - 1) {
            start -= 1;
        }
        let mut end = col + 1;
        while end < columns && same(end) {
            end += 1;
        }
        Some((start..end, link.uri().to_string()))
    }

    /// The link under `position`, remembered (with the cells that have none)
    /// while the pointer moves over the same screen: finding one reads the
    /// row and asks the disk.
    fn link_at(&mut self, position: Point<Pixels>) -> Option<(usize, Range<usize>, Link)> {
        let (_, _, row, col) = self.cell_at(position);
        if let Some((known_row, range, link)) = &self.link_cache
            && *known_row == row
            && range.contains(&col)
        {
            return Some((row, range.clone(), link.clone()));
        }
        if self.no_link_at == Some((row, col)) {
            return None;
        }
        // (A path on a server cannot be asked about from here.)
        let remote = self.served.is_some();
        let exists = |path: &Path| !remote && path.is_file();
        let found = match self.hyperlink_at(row, col) {
            // A hyperlink the program wrote around its text (OSC 8).
            Some((range, uri)) => {
                links::from_uri(&uri, &self.cwd, exists).map(|link| (row, range, link))
            }
            None => links::find(&self.row_text(row), col, &self.cwd, exists)
                .map(|(range, link)| (row, range, link)),
        };
        match &found {
            Some(hit) => self.link_cache = Some(hit.clone()),
            None => self.no_link_at = Some((row, col)),
        }
        found
    }

    /// The screen changed: what was under the pointer may not be any more.
    fn forget_links(&mut self) {
        self.link_cache = None;
        self.no_link_at = None;
    }

    fn open_link(&mut self, link: Link, cx: &mut Context<Self>) {
        match link {
            Link::Url(url) => cx.open_url(&url),
            Link::File { path, line, column } => {
                cx.emit(PaneEvent::OpenFile { path, line, column })
            }
        }
    }

    /// Fit the grid (and the pseudo console) to the space the view was given.
    fn fit(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let font_size = px(Settings::get(cx).editor_font_size);
        let font = font(crate::settings::mono_font(cx));
        let text = window.text_system();
        let font_id = text.resolve_font(&font);
        let width = text
            .advance(font_id, font_size, 'm')
            .map(|s| s.width)
            .unwrap_or(font_size * 0.6);
        self.cell = size(width, (font_size * 1.2).round());
        self.origin = point(bounds.origin.x + PADDING, bounds.origin.y + PADDING / 2.);
        let columns = ((bounds.size.width - PADDING * 2.) / self.cell.width)
            .floor()
            .max(2.) as usize;
        let lines = ((bounds.size.height - PADDING) / self.cell.height)
            .floor()
            .max(1.) as usize;
        // The size in pixels too: programs that show pictures size them by it.
        let pixels = (
            (columns as f32 * self.cell.width.as_f32()) as u16,
            (lines as f32 * self.cell.height.as_f32()) as u16,
        );
        let resized = (columns, lines) != (self.columns, self.lines);
        if resized {
            self.columns = columns;
            self.lines = lines;
            self.term.resize(GridSize { columns, lines });
            self.forget_links();
            if let Some(Pty::Remote(session)) = &self.pty {
                session.resize(columns as u16, lines as u16);
            }
            cx.notify();
        }
        if (resized || self.pty_pixels != pixels)
            && let Some(Pty::Local { master, .. }) = &self.pty
        {
            self.pty_pixels = pixels;
            _ = master.resize(PtySize {
                rows: lines as u16,
                cols: columns as u16,
                pixel_width: pixels.0,
                pixel_height: pixels.1,
            });
        }
        if let Some((text, held)) = self.restore.take() {
            self.parser.advance(&mut self.term, text.as_bytes());
            self.feed(&held, cx);
        }
    }

    /// The last `max` lines of output as plain text, trailing blank lines
    /// dropped, and a prompt waiting for input with them: the next shell
    /// draws its own. A shell that was never used leaves nothing. A prompt
    /// (any shell's) leaves the cursor after it on its line, where finished
    /// output leaves it at the start of a fresh one.
    pub(crate) fn scrollback(&self, max: usize) -> String {
        let cursor = self.term.grid().cursor.point;
        let lines = if cursor.column.0 > 0 {
            cursor.line.0 as usize
        } else {
            self.lines
        };
        tail_text(&self.term, lines, self.columns, max)
    }

    /// The folder the shell is in, as its prompt last reported.
    pub fn cwd(&self) -> &std::path::Path {
        &self.cwd
    }

    pub fn program(&self) -> Option<&str> {
        self.program.as_deref()
    }

    pub fn is_agent(&self) -> bool {
        self.agent
    }

    fn tab_label(&self, cx: &App) -> SharedString {
        if let Some(title) = &self.title {
            let title = title.trim();
            // A shell's own `me@host: ~/den` says nothing the tab needs: the
            // shell's name instead, as for PowerShell.
            if !title.is_empty() && !is_prompt_title(title) {
                // PowerShell names its window after its executable; show the
                // shell's name instead of the path.
                if title.to_lowercase().ends_with(".exe") {
                    return exe_name(title).into();
                }
                return title.to_string().into();
            }
        }
        match &self.program {
            Some(program) => program_label(program, cx).into(),
            None => self.shell_name.clone().into(),
        }
    }
}

impl Drop for TerminalPanel {
    fn drop(&mut self) {
        // (One on a server runs on: den only lets go of it.)
        if let Some(Pty::Local { child, .. }) = &mut self.pty {
            _ = child.kill();
            scope::sweep_later();
        }
        agent::forget(self.hook_id);
    }
}

/// Typed text arrives here as characters rather than keys: ordinary typing,
/// dead keys, AltGr, IME commits and injected Unicode (voice typing tools,
/// which send no key codes) alike. There is no document behind it, so the
/// ranges are empty and IME composition only shows in the IME's own window.
impl EntityInputHandler for TerminalPanel {
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        None
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {}

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !text.is_empty() {
            self.input(
                text.replace("\r\n", "\r").replace('\n', "\r").as_bytes(),
                cx,
            );
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        _: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    /// The cursor's cell, where the IME puts its candidate window.
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let cursor = self.term.grid().cursor.point;
        let origin = point(
            self.origin.x + self.cell.width * cursor.column.0 as f32,
            self.origin.y + self.cell.height * cursor.line.0.max(0) as f32,
        );
        Some(Bounds::new(origin, self.cell))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

impl EventEmitter<PaneEvent> for TerminalPanel {}

impl Focusable for TerminalPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Pane for TerminalPanel {
    fn kind(&self) -> &'static str {
        TERMINAL
    }

    fn icon(&self, _: &App) -> IconName {
        if self.agent {
            IconName::Bot
        } else {
            IconName::SquareTerminal
        }
    }

    /// The mark of the program running here, as den shows it: its preset's
    /// icon, else a known CLI's logo (WSL's for a WSL shell); the terminal
    /// icon otherwise.
    fn icon_element(&self, cx: &App) -> Option<AnyElement> {
        let program = if self.program_running {
            self.program.clone()?
        } else if self.claude_session.is_some()
            || self
                .title
                .as_ref()
                .is_some_and(|t| t.contains("Claude Code"))
        {
            "claude".to_string()
        } else if let Some(shell) = self.program.as_ref().filter(|p| is_shell(p)) {
            shell.clone()
        } else if self.wsl.is_some() {
            "wsl".to_string()
        } else {
            return None;
        };
        let settings = Settings::get(cx);
        if let Some(preset) = settings
            .presets
            .iter()
            .find(|p| !p.browser && p.command.trim() == program.trim())
        {
            return Some(crate::preset_icon::render(
                preset,
                preset.icon.as_deref(),
                16.,
                cx,
            ));
        }
        if wsl::shell(&program).is_some() {
            return Some(crate::preset_icon::render(
                &crate::settings::Preset::new(program.clone(), program),
                None,
                16.,
                cx,
            ));
        }
        crate::preset_icon::has_program_logo(&program).then(|| {
            let preset = crate::settings::Preset {
                agent: true,
                pinned: false,
                ..crate::settings::Preset::new(program.clone(), program.clone())
            };
            crate::preset_icon::render(&preset, None, 16., cx)
        })
    }

    fn label(&self, cx: &App) -> SharedString {
        self.tab_label(cx)
    }

    fn dump(&self, _: &App) -> Value {
        json!({
            "cwd": self.cwd.to_string_lossy(),
            "program": self.program,
            "agent": self.agent,
            // On a server, the terminal to come back to while it runs.
            "term": self.served.as_ref().filter(|_| !self.exited).map(|served| served.id),
            // A shell brings its last screens back; a program redraws itself.
            "scrollback": if self.program.as_deref().is_none_or(is_shell) && self.claude_session.is_none() && self.codex_resume.is_none() { self.scrollback(500) } else { String::new() },
            "resume": self.codex_resume.clone().or_else(|| self.claude_session.as_ref().map(|session| agent::claude_resume(self.program.as_deref(), session.as_deref(), session.is_none()))),
        })
    }
}

impl Render for TerminalPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.watch_focus(window, cx);
        let focused = self.focus_handle.is_focused(window);
        let theme = cx.theme();

        v_flex()
            .id("terminal")
            .key_context(CONTEXT)
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(colors::palette().background.unwrap_or(theme.background))
            .text_color(theme.foreground)
            .cursor(self.cursor_style())
            .on_key_down(cx.listener(Self::on_key_down))
            .on_action(
                cx.listener(|this, action: &SendText, _, cx| this.input(action.0.as_bytes(), cx)),
            )
            .on_action(cx.listener(|this, _: &Copy, _, cx| {
                this.copy(cx);
            }))
            .on_action(cx.listener(|this, _: &Paste, _, cx| this.paste(cx)))
            // The menu bar's Edit > Copy and Paste (macOS). Elsewhere gpui binds
            // Ctrl+C to this Copy too, before the key reaches `on_key_down`:
            // with nothing selected it interrupts, as the key does.
            .on_action(
                cx.listener(|this, _: &gpui_kit::component::input::Copy, _, cx| {
                    if !this.copy(cx) && !crate::ui::COMMAND_KEY {
                        this.input(b"\x03", cx);
                    }
                }),
            )
            .on_action(
                cx.listener(|this, _: &gpui_kit::component::input::Paste, _, cx| this.paste(cx)),
            )
            .on_action(cx.listener(|this, _: &ScrollPageUp, _, cx| {
                this.term.scroll_display(Scroll::PageUp);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ScrollPageDown, _, cx| {
                this.term.scroll_display(Scroll::PageDown);
                cx.notify();
            }))
            .on_scroll_wheel(cx.listener(Self::on_scroll))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::on_mouse_up))
            .on_mouse_up(MouseButton::Right, cx.listener(Self::on_mouse_up))
            // A release outside the view still lets go of the program's button.
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, event, _, _| this.app_mouse_up(event)),
            )
            .on_mouse_up_out(
                MouseButton::Middle,
                cx.listener(|this, event, _, _| this.app_mouse_up(event)),
            )
            .on_mouse_up_out(
                MouseButton::Right,
                cx.listener(|this, event, _, _| this.app_mouse_up(event)),
            )
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.focus_handle.focus(window, cx);
                    if this.app_has_mouse(&event.modifiers) {
                        this.app_mouse_down(event);
                    }
                }),
            )
            // Right-click copies a selection, else pastes, as in den; the
            // program's, if it has the mouse.
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.focus_handle.focus(window, cx);
                    if this.app_has_mouse(&event.modifiers) {
                        this.app_mouse_down(event);
                    } else if !this.copy(cx) {
                        this.paste(cx);
                    }
                }),
            )
            .child(TerminalElement::new(cx.entity(), focused))
            .when_some(self.error.clone(), |this, error| {
                this.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .p_2()
                        .text_color(cx.theme().danger)
                        .child(error),
                )
            })
            .when(self.exited, |this| {
                this.child(
                    div()
                        .absolute()
                        .bottom_0()
                        .left_0()
                        .p_2()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(if self.killed {
                            format!("[{KILLED}]")
                        } else {
                            "[process exited]".into()
                        }),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Config, GridSize, Listener, Processor, Term, TermEvent, TermMode, colors, is_prompt_title,
        is_shell, mouse_report, restored_command, tail_text,
    };

    #[test]
    fn mouse_reports_in_each_encoding() {
        let sgr = TermMode::MOUSE_MOTION | TermMode::SGR_MOUSE;
        // A Ctrl+click at the fifth column of the third row, and its release.
        assert_eq!(mouse_report(sgr, 16, true, 2, 4).unwrap(), b"\x1b[<16;5;3M");
        assert_eq!(
            mouse_report(sgr, 16, false, 2, 4).unwrap(),
            b"\x1b[<16;5;3m"
        );
        // A move with no button held.
        assert_eq!(mouse_report(sgr, 35, true, 0, 0).unwrap(), b"\x1b[<35;1;1M");

        let x10 = TermMode::MOUSE_REPORT_CLICK;
        assert_eq!(
            mouse_report(x10, 2, true, 0, 0).unwrap(),
            b"\x1b[M\x22\x21\x21"
        );
        // A release is button 3, its modifiers kept.
        assert_eq!(
            mouse_report(x10, 16, false, 0, 0).unwrap(),
            b"\x1b[M\x33\x21\x21"
        );
        assert!(mouse_report(x10, 0, true, 0, 223).is_none());

        let utf8 = TermMode::MOUSE_REPORT_CLICK | TermMode::UTF8_MOUSE;
        assert_eq!(
            mouse_report(utf8, 0, true, 0, 299).unwrap(),
            "\x1b[M \u{14c}!".as_bytes()
        );
    }

    #[test]
    fn codex_tabs_restore_their_saved_conversation_and_legacy_commands() {
        use serde_json::json;
        let first =
            json!({ "program": "codex --model test", "resume": "codex --model test resume tab-1" });
        let second = json!({ "program": "codex", "resume": "codex resume tab-2" });
        for data in [first, second] {
            let command = restored_command(&data).unwrap();
            assert_eq!(command, data["resume"]);
        }
        assert_eq!(
            restored_command(&json!({ "program": "codex" })).as_deref(),
            Some("codex resume --last")
        );
        assert_eq!(
            restored_command(&json!({ "program": "codex resume explicit-id" })).as_deref(),
            Some("codex resume explicit-id")
        );
        assert_eq!(
            restored_command(&json!({ "program": "codex exec 'hello'" })).as_deref(),
            Some("codex exec 'hello'")
        );
        assert_eq!(
            restored_command(&json!({ "program": "pnpm dev" })).as_deref(),
            Some("pnpm dev")
        );
    }

    fn test_palette(foreground: u32, background: u32, cursor: u32) -> colors::Palette {
        colors::Palette {
            foreground: gpui_kit::rgb(foreground).into(),
            background: gpui_kit::rgb(background).into(),
            cursor: gpui_kit::rgb(cursor).into(),
            selection: gpui_kit::rgb(background).into(),
            ansi: colors::TermColors::default().ansi,
        }
    }

    fn color_replies(palette: &colors::Palette, bytes: &[u8]) -> Vec<String> {
        let listener = Listener::default();
        let mut term = Term::new(
            Config::default(),
            &GridSize {
                columns: 20,
                lines: 5,
            },
            listener.clone(),
        );
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, bytes);
        listener
            .0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                TermEvent::ColorRequest(index, format) => Some(format(palette.rgb(*index))),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn color_queries_report_dark_and_light_terminal_themes() {
        let query = b"\x1b]10;?\x07\x1b]11;?\x1b\\\x1b]12;?\x07";
        assert_eq!(
            color_replies(&test_palette(0xcccccc, 0x1e1e1e, 0xffffff), query),
            [
                "\x1b]10;rgb:cccc/cccc/cccc\x07",
                "\x1b]11;rgb:1e1e/1e1e/1e1e\x1b\\",
                "\x1b]12;rgb:ffff/ffff/ffff\x07",
            ]
        );
        assert_eq!(
            color_replies(&test_palette(0x333333, 0xffffff, 0x000000), query),
            [
                "\x1b]10;rgb:3333/3333/3333\x07",
                "\x1b]11;rgb:ffff/ffff/ffff\x1b\\",
                "\x1b]12;rgb:0000/0000/0000\x07",
            ]
        );
    }

    #[test]
    fn color_queries_report_custom_theme_and_indexed_colors() {
        let mut palette = test_palette(0xd5d8df, 0x25282f, 0x798bc1);
        palette.ansi[1] = gpui_kit::rgb(0x123456).into();
        assert_eq!(
            color_replies(
                &palette,
                b"\x1b]10;?;?;?\x07\x1b]4;1;?;16;?;21;?;196;?;231;?;232;?;255;?\x07",
            ),
            [
                "\x1b]10;rgb:d5d5/d8d8/dfdf\x07",
                "\x1b]11;rgb:2525/2828/2f2f\x07",
                "\x1b]12;rgb:7979/8b8b/c1c1\x07",
                "\x1b]4;1;rgb:1212/3434/5656\x07",
                "\x1b]4;16;rgb:0000/0000/0000\x07",
                "\x1b]4;21;rgb:0000/0000/ffff\x07",
                "\x1b]4;196;rgb:ffff/0000/0000\x07",
                "\x1b]4;231;rgb:ffff/ffff/ffff\x07",
                "\x1b]4;232;rgb:0808/0808/0808\x07",
                "\x1b]4;255;rgb:eeee/eeee/eeee\x07",
            ]
        );
    }

    #[test]
    fn prompt_titles() {
        assert!(
            is_prompt_title("patri@Patrick-PC: /mnt/c/Users/patri")
                && is_prompt_title("me@box:~/den")
        );
        assert!(
            !is_prompt_title("✳ Claude Code")
                && !is_prompt_title("vim: notes.md")
                && !is_prompt_title("Mail me@x: hi")
        );
    }

    #[test]
    fn shell_presets() {
        assert!(is_shell("bash") && is_shell("/opt/homebrew/bin/fish") && is_shell("pwsh.exe"));
        assert!(!is_shell("claude") && !is_shell("bash ./run.sh") && !is_shell("pnpm dev"));
        assert_eq!(is_shell("wsl -d Ubuntu"), cfg!(windows));
    }

    #[test]
    fn scrollback_keeps_the_last_lines() {
        let config = Config {
            scrolling_history: 2000,
            ..Config::default()
        };
        let mut term = Term::new(
            config,
            &GridSize {
                columns: 20,
                lines: 5,
            },
            Listener::default(),
        );
        let mut parser: Processor = Processor::new();
        for i in 0..1000 {
            parser.advance(&mut term, format!("line {i}\r\n").as_bytes());
        }
        assert_eq!(tail_text(&term, 5, 20, 3), "line 997\nline 998\nline 999");
        assert_eq!(tail_text(&term, 5, 20, 2000).lines().count(), 1000);
        // Up to the line above the cursor (the prompt), into the history
        // when the cursor is at the top, nothing when there is none.
        parser.advance(&mut term, b"$ ");
        let cursor = term.grid().cursor.point.line.0 as usize;
        assert_eq!(tail_text(&term, cursor, 20, 2), "line 998\nline 999");
        let mut fresh = Term::new(
            Config::default(),
            &GridSize {
                columns: 20,
                lines: 5,
            },
            Listener::default(),
        );
        parser.advance(&mut fresh, b"$ ");
        assert_eq!(tail_text(&fresh, 0, 20, 500), "");
        parser.advance(&mut fresh, b"\r\nout\r\n$ ");
        assert_eq!(tail_text(&fresh, 2, 20, 500), "$\nout");
    }
}
