//! A control group of its own for what den starts, on a Linux with systemd.
//!
//! Out of memory, such a system ends a whole group at once: systemd-oomd
//! kills the group that swaps the most, and systemd stops a group one of
//! whose programs the kernel killed. den and all it starts are one group
//! (the scope the desktop made for den), so an agent too greedy in one tab
//! took den and every other tab with it. Started through `systemd-run
//! --scope`, a program and what it starts are a group by themselves: the
//! one that is ended, den and the other tabs left running.
//!
//! Only for what runs on den's own machine. A terminal den-server keeps on
//! a server must outlive the session, which the user's systemd there need
//! not.

use std::ffi::OsString;

/// How the systemd here takes a scope, found out once.
#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Support {
    /// No systemd to ask (another system, a container, no user session).
    None,
    /// Scopes, but none that names its policy (before systemd 253).
    Plain,
    /// With the policy: the kernel killing one program ends that program,
    /// not the group it is in.
    Policy,
}

/// Find out in the background what `prefix` will need, so the first
/// terminal does not wait for it; and end what a den before left (`sweep`).
pub fn warm() {
    #[cfg(target_os = "linux")]
    std::thread::spawn(|| {
        support();
        sweep();
    });
}

/// End den's scopes nothing runs in any more, a moment from now (what was
/// just told to end has ended by then). systemd does it by itself as a
/// scope's last program ends, unless it could not watch the group: with the
/// user's inotify watches used up (den's own watching of a large folder
/// takes many), it never learns, and the empty scopes pile up.
pub fn sweep_later() {
    #[cfg(target_os = "linux")]
    {
        use std::sync::atomic::{AtomicBool, Ordering};
        // One sweep for all the terminals a closed window ends.
        static WAITING: AtomicBool = AtomicBool::new(false);
        if WAITING.swap(true, Ordering::SeqCst) {
            return;
        }
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(2));
            WAITING.store(false, Ordering::SeqCst);
            sweep();
        });
    }
}

/// End den's scopes nothing runs in: this den's and any other's, an empty
/// scope being nobody's.
#[cfg(target_os = "linux")]
fn sweep() {
    use std::process::{Command, Stdio};
    if support() == Support::None {
        return;
    }
    let Ok(shown) = Command::new("systemctl")
        .args(["--user", "show", "app-den-*.scope"])
        .args(["--property=Id", "--property=ActiveState"])
        .arg("--property=ControlGroup")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return;
    };
    let empty = empty_scopes(&String::from_utf8_lossy(&shown.stdout), |group| {
        std::fs::read_to_string(format!("/sys/fs/cgroup{group}/cgroup.events")).ok()
    });
    if empty.is_empty() {
        return;
    }
    let _ = Command::new("systemctl")
        .args(["--user", "stop", "--no-block"])
        .args(empty)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// The running scopes of `shown` (`systemctl show`'s blocks of `Id=`,
/// `ActiveState=` and `ControlGroup=`) whose group says no program is left
/// in it; `events` reads a group's `cgroup.events`.
#[cfg(any(target_os = "linux", test))]
fn empty_scopes(shown: &str, events: impl Fn(&str) -> Option<String>) -> Vec<String> {
    shown
        .split("\n\n")
        .filter_map(|unit| {
            let field = |name: &str| unit.lines().find_map(|line| line.strip_prefix(name));
            let (id, group) = (field("Id=")?, field("ControlGroup=")?);
            // (One still starting has its program yet to come.)
            let empty = field("ActiveState=") == Some("active")
                && !group.is_empty()
                && events(group)?.lines().any(|line| line == "populated 0");
            empty.then(|| id.to_string())
        })
        .collect()
}

/// The words to put before a program's own for it to run in a group of its
/// own, described as `what` (shown by `systemctl --user status`); none
/// where there is no systemd to make one.
pub fn prefix(what: &str) -> Vec<OsString> {
    #[cfg(target_os = "linux")]
    {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let support = support();
        if support == Support::None {
            return Vec::new();
        }
        // The desktop's own form (`app-<application>-<unique>.scope`);
        // unique past this den too, for what outlives it.
        let name = format!(
            "app-den-{}_{}_{:x}.scope",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
            started()
        );
        words(&name, what, support)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = what;
        Vec::new()
    }
}

/// `program` as a `Command`, in a group of its own where there can be one.
pub fn command(program: impl AsRef<std::ffi::OsStr>, what: &str) -> std::process::Command {
    let mut words = prefix(what).into_iter();
    match words.next() {
        Some(runner) => {
            let mut cmd = std::process::Command::new(runner);
            cmd.args(words).arg(program.as_ref());
            cmd
        }
        None => std::process::Command::new(program.as_ref()),
    }
}

/// How many programs the kernel has killed for memory in the scope of den's
/// that process `pid` is in; none for a process in no such scope, whose
/// group's count would be every terminal's.
pub fn memory_kills(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let groups = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
        let group = own_group(&groups)?;
        let events = std::fs::read_to_string(format!("/sys/fs/cgroup{group}/memory.events"));
        kills(&events.ok()?)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

/// The group of `groups` (a `/proc/<pid>/cgroup`) when it is a scope den
/// made.
#[cfg(any(target_os = "linux", test))]
fn own_group(groups: &str) -> Option<&str> {
    let group = groups.lines().find_map(|line| line.strip_prefix("0::"))?;
    let name = group.rsplit('/').next()?;
    (name.starts_with("app-den-") && name.ends_with(".scope")).then_some(group)
}

/// The programs killed for memory, of a group's `memory.events`.
#[cfg(any(target_os = "linux", test))]
fn kills(events: &str) -> Option<u64> {
    events
        .lines()
        .find_map(|line| line.strip_prefix("oom_kill "))?
        .trim()
        .parse()
        .ok()
}

/// Whether a program that ended on `signal` (as portable-pty names it) was
/// killed outright: what the system does to free memory.
pub fn killed(signal: Option<&str>) -> bool {
    #[cfg(unix)]
    {
        // The name is the C library's, in whatever language it speaks here.
        let name = unsafe { libc::strsignal(libc::SIGKILL) };
        !name.is_null()
            && signal.is_some_and(|signal| {
                unsafe { std::ffi::CStr::from_ptr(name) }.to_string_lossy() == signal
            })
    }
    #[cfg(not(unix))]
    {
        let _ = signal;
        false
    }
}

#[cfg(any(target_os = "linux", test))]
const RUNNER: &str = "systemd-run";

/// `systemd-run`'s words for a scope `name`: it makes the scope, then
/// becomes the program (the same process, on the same terminal, with the
/// same environment and folder).
#[cfg(any(target_os = "linux", test))]
fn words(name: &str, what: &str, support: Support) -> Vec<OsString> {
    let mut words = vec![
        RUNNER.to_string(),
        "--user".into(),
        "--scope".into(),
        // Nothing of its own on the terminal.
        "--quiet".into(),
        // Forgotten once it ended, however it did.
        "--collect".into(),
        format!("--unit={name}"),
        format!("--description={what}"),
    ];
    if support == Support::Policy {
        // A program the kernel kills here leaves its shell running, as in
        // any terminal (systemd's own answer is to end the whole group).
        words.push("--property=OOMPolicy=continue".into());
    }
    words.push("--".into());
    words.into_iter().map(Into::into).collect()
}

/// When this den started, to tell its scopes from those of one before it
/// that had the same process id.
#[cfg(target_os = "linux")]
fn started() -> u64 {
    use std::sync::OnceLock;
    static STARTED: OnceLock<u64> = OnceLock::new();
    *STARTED.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs())
    })
}

/// What a trial scope says, asked once: a den whose scopes do not start
/// would have no terminals.
#[cfg(target_os = "linux")]
fn support() -> Support {
    use std::sync::OnceLock;
    static SUPPORT: OnceLock<Support> = OnceLock::new();
    *SUPPORT.get_or_init(|| {
        started();
        [Support::Policy, Support::Plain]
            .into_iter()
            .find(|support| trial(*support))
            .unwrap_or(Support::None)
    })
}

/// Whether `true` runs in a scope made as `support` has it.
#[cfg(target_os = "linux")]
fn trial(support: Support) -> bool {
    use std::{
        process::{Command, Stdio},
        time::{Duration, Instant},
    };
    let name = format!("app-den-{}_0_{:x}.scope", std::process::id(), started());
    let mut words = words(&name, "den: trying a scope", support).into_iter();
    let Some(runner) = words.next() else {
        return false;
    };
    let Ok(mut child) = Command::new(runner)
        .args(words)
        .arg("true")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    // A systemd that does not answer must not hold the terminals up.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Support, empty_scopes, killed, kills, own_group, words};

    fn text(words: Vec<std::ffi::OsString>) -> Vec<String> {
        words
            .into_iter()
            .map(|word| word.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn the_program_follows_the_scope() {
        let words = text(words(
            "app-den-1_2_3.scope",
            "den terminal in /tmp",
            Support::Policy,
        ));
        assert_eq!(words[0], "systemd-run");
        assert!(words.contains(&"--unit=app-den-1_2_3.scope".to_string()));
        assert!(words.contains(&"--description=den terminal in /tmp".to_string()));
        assert!(words.contains(&"--property=OOMPolicy=continue".to_string()));
        // Whatever comes next is the program, never one of systemd-run's own.
        assert_eq!(words.last().map(String::as_str), Some("--"));
    }

    #[test]
    fn an_old_systemd_is_not_asked_for_the_policy() {
        let words = text(words("a.scope", "a", Support::Plain));
        assert!(!words.iter().any(|word| word.contains("OOMPolicy")));
    }

    #[test]
    fn only_a_scope_nothing_runs_in_is_swept() {
        let shown = "Id=a.scope\nActiveState=active\nControlGroup=/app/a.scope\n\n\
                     ControlGroup=/app/b.scope\nActiveState=active\nId=b.scope\n\n\
                     Id=c.scope\nActiveState=active\nControlGroup=/app/c.scope\n\n\
                     Id=d.scope\nActiveState=active\nControlGroup=\n\n\
                     Id=e.scope\nActiveState=activating\nControlGroup=/app/e.scope\n";
        let empty = empty_scopes(shown, |group| match group {
            "/app/a.scope" => Some("populated 1\nfrozen 0\n".into()),
            "/app/b.scope" | "/app/e.scope" => Some("populated 0\nfrozen 0\n".into()),
            // (Its group cannot be read: left alone.)
            _ => None,
        });
        assert_eq!(empty, ["b.scope"]);
    }

    #[test]
    fn the_kernels_kills_are_read_from_a_scope_of_dens() {
        let scope = "/user.slice/user@1000.service/app.slice/app-den-7_1_6b.scope";
        assert_eq!(own_group(&format!("0::{scope}\n")), Some(scope));
        // The desktop's scope for den itself holds every terminal without one.
        assert_eq!(
            own_group("0::/user.slice/app.slice/app-gnome-den-7.scope\n"),
            None
        );
        assert_eq!(own_group(""), None);
        let events = "low 0\nhigh 0\nmax 12\noom 3\noom_kill 2\noom_group_kill 1\n";
        assert_eq!(kills(events), Some(2));
        assert_eq!(kills("low 0\n"), None);
    }

    #[test]
    fn only_a_kill_counts_as_killed() {
        assert!(!killed(None));
        assert!(!killed(Some("Hangup")));
        #[cfg(unix)]
        {
            let status = std::process::Command::new("sh")
                .args(["-c", "kill -KILL $$"])
                .status()
                .unwrap();
            let status = portable_pty::ExitStatus::from(status);
            assert!(killed(status.signal()));
        }
    }

    /// Where there is a systemd to ask (not on every machine that builds
    /// den), a program started with the prefix is in a group of its own.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_program_gets_a_group_of_its_own() {
        let group = |mut cmd: std::process::Command| {
            let out = cmd.args(["/proc/self/cgroup"]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        if super::prefix("den: test").is_empty() {
            return;
        }
        let own = group(std::process::Command::new("cat"));
        let scoped = group(super::command("cat", "den: test"));
        assert_ne!(own, scoped);
        assert_eq!(group(std::process::Command::new("cat")), own);
        assert!(
            scoped.contains("/app-den-") && scoped.ends_with(".scope"),
            "{scoped}"
        );
    }

    /// A terminal as den starts one, its group ended the way systemd-oomd
    /// ends one (every program in it killed at once): the shell is found
    /// killed, and whoever started it is still there to find out.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_killed_group_ends_its_terminal_alone() {
        use portable_pty::{CommandBuilder, PtySize, native_pty_system};
        use std::io::Read as _;
        let prefix = super::prefix("den: test");
        if prefix.is_empty() {
            return;
        }
        let pair = native_pty_system().openpty(PtySize::default()).unwrap();
        let mut cmd = CommandBuilder::new("sh");
        cmd.args(["-c", "test -t 0 && cat /proc/self/cgroup; exec sleep 60"]);
        cmd.get_argv_mut().splice(0..0, prefix);
        let mut child = pair.slave.spawn_command(cmd).unwrap();
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let (mut said, mut buf) = (String::new(), [0u8; 1024]);
        while !said.contains('\n') {
            let n = reader.read(&mut buf).unwrap();
            assert!(n > 0, "the shell said only {said:?}");
            said.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        // On the terminal, and nothing before it from systemd-run.
        let group = said.trim().strip_prefix("0::").expect(&said);
        assert!(group.contains("/app-den-"), "{group}");
        std::fs::write(format!("/sys/fs/cgroup{group}/cgroup.kill"), "1").unwrap();
        let status = child.wait().unwrap();
        assert!(killed(status.signal()), "{status:?}");
    }
}
