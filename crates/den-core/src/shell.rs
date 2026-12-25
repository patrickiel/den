//! Shell integration for zsh and bash on macOS and Linux, as PowerShell gets
//! it on Windows: rc files under den's data folder that load the user's own
//! files first, then report the folder at each prompt (OSC 7), wrap `claude`
//! so every run reports to its tab, and run the tab's first command.
//!
//! zsh is pointed at den's folder with `ZDOTDIR`; each file there loads the
//! user's equivalent from `DEN_USER_ZDOTDIR` (their `ZDOTDIR`, else home), and
//! `.zshrc` puts `ZDOTDIR` back before anything runs, so nested shells see
//! nothing of it (zsh reads the user's own `.zlogin` next). bash takes den's
//! file with `--rcfile`; it loads the profile files a login shell would, as
//! macOS's Terminal starts one.
//!
//! A WSL shell gets the same files: they go over as Windows paths in
//! `WSLENV` (arriving as `/mnt/c/…`), and `WSL_BOOT` hands them to the
//! user's shell in the distribution.

use std::path::{Path, PathBuf};

use portable_pty::CommandBuilder;

use crate::agent;

const ZSHENV: &str = r#"# den's shell integration. Your own files load from $DEN_USER_ZDOTDIR.
if [[ -f "$DEN_USER_ZDOTDIR/.zshenv" ]]; then
  DEN_ZDOTDIR="$ZDOTDIR"
  ZDOTDIR="$DEN_USER_ZDOTDIR"
  . "$DEN_USER_ZDOTDIR/.zshenv"
  if [[ "$ZDOTDIR" != "$DEN_USER_ZDOTDIR" ]]; then
    export DEN_USER_ZDOTDIR="$ZDOTDIR"
  fi
  ZDOTDIR="$DEN_ZDOTDIR"
fi
"#;

const ZPROFILE: &str = r#"# den's shell integration. Your own .zprofile loads here.
if [[ -f "$DEN_USER_ZDOTDIR/.zprofile" ]]; then
  DEN_ZDOTDIR="$ZDOTDIR"
  ZDOTDIR="$DEN_USER_ZDOTDIR"
  . "$DEN_USER_ZDOTDIR/.zprofile"
  ZDOTDIR="$DEN_ZDOTDIR"
fi
"#;

const ZSHRC: &str = r#"# den's shell integration. Your own .zshrc loads first.
if [[ -f "$DEN_USER_ZDOTDIR/.zshrc" ]]; then
  DEN_ZDOTDIR="$ZDOTDIR"
  ZDOTDIR="$DEN_USER_ZDOTDIR"
  . "$DEN_USER_ZDOTDIR/.zshrc"
  ZDOTDIR="$DEN_ZDOTDIR"
fi

# The folder at each prompt, for the tab and for new tabs next to it.
__den_precmd() { printf '\e]7;file://%s%s\a' "$HOST" "$PWD" }
autoload -Uz add-zsh-hook
add-zsh-hook precmd __den_precmd

# Every `claude` in this tab reports to it (finished, needs input). An alias
# of yours would turn the definition into a parse error, so it goes first,
# on a line of its own: a block is parsed whole before it runs.
# It is told that this terminal shows pictures: it knows only some by name.
unalias claude 2>/dev/null
if [[ -n "$DEN_CLAUDE_HOOKS" ]]; then
  claude() { CLAUDE_CODE_FORCE_TERMINAL_IMAGES="${CLAUDE_CODE_FORCE_TERMINAL_IMAGES-$DEN_CLAUDE_IMAGES}" command claude --settings "$DEN_CLAUDE_HOOKS" "$@" }
elif [[ -n "$DEN_CLAUDE_IMAGES" ]]; then
  claude() { CLAUDE_CODE_FORCE_TERMINAL_IMAGES="${CLAUDE_CODE_FORCE_TERMINAL_IMAGES-$DEN_CLAUDE_IMAGES}" command claude "$@" }
fi
# It is told which terminal it is in: it shows pictures only in terminals it
# knows by name.
unalias codex 2>/dev/null
if [[ -n "$DEN_CODEX_NOTIFY" ]]; then
  codex() { TERM_PROGRAM="${DEN_CODEX_TERM_PROGRAM:-$TERM_PROGRAM}" command codex -c tui.notifications=true -c tui.notification_method=osc9 -c "notify=$DEN_CODEX_NOTIFY" "$@" }
elif [[ -n "$DEN_CODEX_TERM_PROGRAM" ]]; then
  codex() { TERM_PROGRAM="$DEN_CODEX_TERM_PROGRAM" command codex "$@" }
fi

# Nested shells get your own files (zsh reads your .zlogin from there next).
ZDOTDIR="$DEN_USER_ZDOTDIR"
unset DEN_USER_ZDOTDIR DEN_ZDOTDIR

# The tab's first command: a preset, or a session coming back.
if [[ -n "$DEN_INIT_COMMAND" ]]; then
  __den_init="$DEN_INIT_COMMAND"
  unset DEN_INIT_COMMAND
  print -s -- "$__den_init"
  eval "$__den_init"
  unset __den_init
fi
"#;

const BASHRC: &str = r#"# den's shell integration. The files a login shell reads load first.
if [ -f /etc/profile ]; then . /etc/profile; fi
for __den_file in "$HOME/.bash_profile" "$HOME/.bash_login" "$HOME/.profile"; do
  if [ -f "$__den_file" ]; then . "$__den_file"; break; fi
done
unset __den_file

# The folder at each prompt, for the tab and for new tabs next to it.
__den_prompt() { printf '\e]7;file://%s%s\a' "${HOSTNAME:-$HOST}" "$PWD"; }
PROMPT_COMMAND="__den_prompt${PROMPT_COMMAND:+; $PROMPT_COMMAND}"

# Every `claude` in this tab reports to it (finished, needs input). An alias
# of yours would turn the definition into a parse error, so it goes first,
# on a line of its own: a block is parsed whole before it runs.
# It is told that this terminal shows pictures: it knows only some by name.
unalias claude 2>/dev/null
if [ -n "$DEN_CLAUDE_HOOKS" ]; then
  claude() { CLAUDE_CODE_FORCE_TERMINAL_IMAGES="${CLAUDE_CODE_FORCE_TERMINAL_IMAGES-$DEN_CLAUDE_IMAGES}" command claude --settings "$DEN_CLAUDE_HOOKS" "$@"; }
elif [ -n "$DEN_CLAUDE_IMAGES" ]; then
  claude() { CLAUDE_CODE_FORCE_TERMINAL_IMAGES="${CLAUDE_CODE_FORCE_TERMINAL_IMAGES-$DEN_CLAUDE_IMAGES}" command claude "$@"; }
fi
# It is told which terminal it is in: it shows pictures only in terminals it
# knows by name.
unalias codex 2>/dev/null
if [ -n "$DEN_CODEX_NOTIFY" ]; then
  codex() { TERM_PROGRAM="${DEN_CODEX_TERM_PROGRAM:-$TERM_PROGRAM}" command codex -c tui.notifications=true -c tui.notification_method=osc9 -c "notify=$DEN_CODEX_NOTIFY" "$@"; }
elif [ -n "$DEN_CODEX_TERM_PROGRAM" ]; then
  codex() { TERM_PROGRAM="$DEN_CODEX_TERM_PROGRAM" command codex "$@"; }
fi

# The tab's first command: a preset, or a session coming back.
if [ -n "$DEN_INIT_COMMAND" ]; then
  __den_init="$DEN_INIT_COMMAND"
  unset DEN_INIT_COMMAND
  history -s -- "$__den_init"
  eval "$__den_init"
  unset __den_init
fi
"#;

const ZSH_FILES: &[(&str, &str)] = &[
    (".zshenv", ZSHENV),
    (".zprofile", ZPROFILE),
    (".zshrc", ZSHRC),
];

/// Set `cmd` (the shell `shell`) up with den's rc files for terminal `pane`,
/// `command` run first; `false` for a shell den has no files for (or when
/// they cannot be written), which the caller starts plainly.
pub fn configure(cmd: &mut CommandBuilder, shell: &str, pane: u64, command: Option<&str>) -> bool {
    if !cfg!(unix) {
        return false;
    }
    let Some(name) = Path::new(shell).file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    // The files first: `cmd` is left alone unless they are there.
    let dir = crate::dirs::data_dir().join("shell").join(name);
    match name {
        "zsh" => {
            if !write(&dir, ZSH_FILES) {
                return false;
            }
            let user = std::env::var_os("ZDOTDIR")
                .or_else(|| std::env::var_os("HOME"))
                .unwrap_or_default();
            cmd.env("ZDOTDIR", &dir);
            cmd.env("DEN_USER_ZDOTDIR", user);
            cmd.arg("-l");
        }
        "bash" => {
            if !write(&dir, &[("bashrc", BASHRC)]) {
                return false;
            }
            cmd.arg("--rcfile");
            cmd.arg(dir.join("bashrc"));
        }
        _ => return false,
    }
    if let Some(hooks) = agent::claude_hooks(pane) {
        cmd.env("DEN_CLAUDE_HOOKS", hooks);
    }
    if let Some(notify) = agent::codex_notify(pane) {
        cmd.env("DEN_CODEX_NOTIFY", notify);
    }
    // Claude Code and Codex show pictures (Kitty graphics, which den draws)
    // only in the terminals they know by name. Claude Code has a variable for
    // the others; of those Codex knows, WezTerm asks least else of den.
    // Not through a Windows console, which may not pass them on.
    if cfg!(not(windows)) {
        cmd.env("DEN_CLAUDE_IMAGES", "1");
        cmd.env("DEN_CODEX_TERM_PROGRAM", "WezTerm");
    }
    if let Some(command) = command {
        cmd.env("DEN_INIT_COMMAND", agent::inject(pane, command, true));
    }
    true
}

/// Run in the distribution by `wsl.exe --exec /bin/sh -c`: the user's shell,
/// with den's files for zsh and bash, else plainly (the first command run
/// through `-c`, as for any other shell).
pub const WSL_BOOT: &str = r#"s=${SHELL:-$(getent passwd "$(id -un)" | cut -d: -f7)}
s=${s:-/bin/sh}
case "${s##*/}" in
  zsh) if [ -n "$DEN_ZSH" ]; then export DEN_USER_ZDOTDIR="${ZDOTDIR:-$HOME}" ZDOTDIR="$DEN_ZSH"; exec "$s" -l; fi ;;
  bash) if [ -n "$DEN_BASH" ]; then exec "$s" --rcfile "$DEN_BASH/bashrc"; fi ;;
esac
if [ -n "$DEN_INIT_COMMAND" ]; then
  c=$DEN_INIT_COMMAND
  unset DEN_INIT_COMMAND
  exec "$s" -c "$c; exec \"$s\" -l"
fi
exec "$s" -l
"#;

/// Set `cmd` (`wsl.exe … /bin/sh -c WSL_BOOT`) up for terminal `pane`, as
/// `configure` does a local zsh or bash: the rc files, the Claude Code hooks
/// file and the first command, carried over by `WSLENV`.
pub fn configure_wsl(cmd: &mut CommandBuilder, pane: u64, command: Option<&str>) {
    let dir = crate::dirs::data_dir().join("shell");
    let (zsh, bash) = (dir.join("zsh"), dir.join("bash"));
    if write(&zsh, ZSH_FILES) {
        cmd.env("DEN_ZSH", &zsh);
    }
    if write(&bash, &[("bashrc", BASHRC)]) {
        cmd.env("DEN_BASH", &bash);
    }
    if let Some(hooks) = agent::claude_hooks(pane) {
        // `/p` takes a Windows path with backslashes.
        cmd.env("DEN_CLAUDE_HOOKS", hooks.replace('/', "\\"));
    }
    if let Some(notify) = agent::codex_notify(pane) {
        cmd.env("DEN_CODEX_NOTIFY", notify);
    }
    if let Some(command) = command {
        cmd.env("DEN_INIT_COMMAND", agent::inject(pane, command, true));
    }
    let names = [
        "DEN_ZSH/p",
        "DEN_BASH/p",
        "DEN_CLAUDE_HOOKS/p",
        "DEN_CODEX_NOTIFY",
        "DEN_INIT_COMMAND",
        "TERM",
        "COLORTERM",
        "TERM_PROGRAM",
        "TERM_PROGRAM_VERSION",
    ];
    cmd.env("WSLENV", crate::wsl::wslenv(&names));
}

/// Write `files` into `dir`, each only when it differs.
fn write(dir: &PathBuf, files: &[(&str, &str)]) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    files.iter().all(|(name, text)| {
        let path = dir.join(name);
        std::fs::read_to_string(&path).ok().as_deref() == Some(*text)
            || std::fs::write(&path, text).is_ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_zsh_and_bash_only() {
        let mut cmd = CommandBuilder::new("fish");
        assert!(!configure(&mut cmd, "/opt/homebrew/bin/fish", 1, None));
    }

    #[test]
    fn rc_files_reset_the_tab_variables() {
        for rc in [ZSHRC, BASHRC] {
            assert!(
                rc.contains("unset DEN_INIT_COMMAND"),
                "the first command must not reach child shells"
            );
            assert!(rc.contains("--settings \"$DEN_CLAUDE_HOOKS\""));
        }
        // ZDOTDIR goes back before the first command runs, so its children see the user's files.
        let restore = ZSHRC
            .find("ZDOTDIR=\"$DEN_USER_ZDOTDIR\"")
            .expect("zshrc restores ZDOTDIR");
        assert!(restore < ZSHRC.find("eval \"$__den_init\"").unwrap());
        assert!(ZSHRC.contains("unalias claude") && BASHRC.contains("unalias claude"));
    }

    /// The `claude` wrappers, run by the shells here, with a `claude` that
    /// says what it was given.
    #[cfg(unix)]
    #[test]
    fn claude_is_told_the_terminal_shows_pictures() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("den-claude-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("claude");
        let says = "#!/bin/sh\necho \"[$CLAUDE_CODE_FORCE_TERMINAL_IMAGES] $*\"\n";
        std::fs::write(&fake, says).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:/usr/bin:/bin", dir.display());
        for (shell, rc) in [("bash", BASHRC), ("zsh", ZSHRC)] {
            // Only the wrappers: not the machine's own profile.
            let from = rc.find("unalias claude").unwrap();
            let to = from + rc[from..].find("\nfi\n").unwrap() + 4;
            let run = |vars: &[(&str, &str)]| {
                let out = std::process::Command::new(shell)
                    .args(["-c", &format!("{}\nclaude -p hi", &rc[from..to])])
                    .env_clear()
                    .env("PATH", &path)
                    .envs(vars.iter().copied())
                    .output()
                    .ok()?;
                Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
            };
            // (No zsh on this machine.)
            let Some(both) = run(&[("DEN_CLAUDE_HOOKS", "h.json"), ("DEN_CLAUDE_IMAGES", "1")])
            else {
                continue;
            };
            assert_eq!(both, "[1] --settings h.json -p hi", "{shell}");
            assert_eq!(run(&[("DEN_CLAUDE_IMAGES", "1")]).unwrap(), "[1] -p hi");
            assert_eq!(run(&[]).unwrap(), "[] -p hi");
            // The user's own choice stands.
            let own = ("CLAUDE_CODE_FORCE_TERMINAL_IMAGES", "0");
            assert_eq!(
                run(&[("DEN_CLAUDE_IMAGES", "1"), own]).unwrap(),
                "[0] -p hi"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
