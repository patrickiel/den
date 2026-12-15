//! Git through the `git` executable, as den does: hooks, credential helpers,
//! LFS and the user's config all apply. The runner never prompts and never
//! flashes a console window; callers run it off the UI thread.
//!
//! The status parser and the operations are den's frontend logic
//! (`git.svelte.ts`), moved to Rust.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::Command,
};

use crate::{
    process,
    remote::{
        self, Connection, FaultKind, Route,
        proto::{Request, Response},
    },
    wsl,
};

/// A git run that started: its exit code and output.
#[derive(Clone, Debug)]
pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub fn ok(&self) -> bool {
        self.code == 0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// No `git` on the PATH.
    NotFound,
    /// git ran and failed: the command and its message.
    Failed(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::NotFound => write!(f, "git was not found on the PATH"),
            Error::Failed(message) => f.write_str(message),
        }
    }
}

/// Run `git <args>` in `cwd`, feeding `stdin` if given. Ok even on a non-zero
/// exit (the caller reads `code`); Err only when git could not start. A
/// folder inside WSL gets the distribution's own git, with its config,
/// hooks and credentials (Windows git there is slow and not trusted). A
/// folder on a server gets the server's git, run by den-server there.
pub fn run(cwd: &Path, args: &[&str], stdin: Option<&str>) -> Result<Output, Error> {
    match remote::route(cwd) {
        Route::Local => {}
        Route::Remote(connection, cwd) => return run_there(&connection, cwd, args, stdin),
        Route::Offline(host) => {
            return Err(Error::Failed(remote::Error::Offline(host).to_string()));
        }
    }
    let wsl = wsl::split(cwd).filter(|_| cfg!(windows));
    let mut cmd = match &wsl {
        Some((distro, linux)) => {
            let mut cmd = Command::new("wsl.exe");
            cmd.args(["-d", distro, "--cd", linux, "--exec", "git"])
                .env(
                    "WSLENV",
                    wsl::wslenv(&["GIT_TERMINAL_PROMPT", "GIT_OPTIONAL_LOCKS", "LC_ALL"]),
                );
            cmd
        }
        None => {
            let mut cmd = Command::new("git");
            cmd.current_dir(cwd);
            cmd
        }
    };
    cmd.args(args)
        .env("GIT_TERMINAL_PROMPT", "0") // fail instead of waiting for a password
        .env("GIT_OPTIONAL_LOCKS", "0") // status never writes the index (no watcher loop)
        .env("LC_ALL", "C")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    let out = process::output_with_input(cmd, stdin).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Error::NotFound
        } else {
            Error::Failed(e.to_string())
        }
    })?;
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    // wsl.exe ran, but found no git in the distribution.
    if wsl.is_some() && !out.status.success() && stderr.contains("execvpe(git) failed") {
        return Err(Error::NotFound);
    }
    Ok(Output {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr,
    })
}

/// `run` for a folder on a server.
fn run_there(
    connection: &Connection,
    cwd: String,
    args: &[&str],
    stdin: Option<&str>,
) -> Result<Output, Error> {
    let request = Request::Git {
        cwd,
        args: args.iter().map(|arg| arg.to_string()).collect(),
        stdin: stdin.map(str::to_string),
    };
    match connection.call(&request, Vec::new()) {
        Ok((Response::Git { code, stderr }, stdout)) => Ok(Output {
            code,
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr,
        }),
        Ok(_) => Err(Error::Failed(
            "The server answered something else than was asked.".into(),
        )),
        Err(remote::Error::Failed(fault)) if fault.kind == FaultKind::GitMissing => {
            Err(Error::NotFound)
        }
        Err(e) => Err(Error::Failed(e.to_string())),
    }
}

/// Like `run`, but a non-zero exit is an error carrying git's message.
pub fn check(cwd: &Path, args: &[&str], stdin: Option<&str>) -> Result<Output, Error> {
    let out = run(cwd, args, stdin)?;
    if out.ok() {
        Ok(out)
    } else {
        Err(failure(args, &out))
    }
}

/// A failed run as an error carrying git's message.
fn failure(args: &[&str], out: &Output) -> Error {
    let message = if out.stderr.trim().is_empty() {
        out.stdout.trim()
    } else {
        out.stderr.trim()
    };
    Error::Failed(format!("git {}: {}", args.join(" "), message))
}

// ---------------------------------------------------------------------------
// Status

/// One side of a porcelain XY pair: `.` unchanged, `?` untracked.
pub type Code = char;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileStatus {
    /// Absolute path, native separators.
    pub path: PathBuf,
    /// Relative to the repository top level, `/` separators: what git takes.
    pub rel: String,
    pub index: Code,
    pub worktree: Code,
    /// The path it had before a rename, relative like `rel`.
    pub renamed_from: Option<String>,
    /// An unmerged entry; `index`/`worktree` hold the conflict letters.
    pub conflict: bool,
}

impl FileStatus {
    pub fn untracked(&self) -> bool {
        self.worktree == '?'
    }

    pub fn staged(&self) -> bool {
        !self.conflict && self.index != '.' && self.index != '?'
    }

    pub fn changed(&self) -> bool {
        !self.conflict && self.worktree != '.'
    }

    /// The letter den shows for the working-tree side (or the index side for
    /// a staged-only change): M, U, A, D, R, or ! for a conflict.
    pub fn letter(&self) -> char {
        if self.conflict {
            return '!';
        }
        let code = if self.worktree != '.' {
            self.worktree
        } else {
            self.index
        };
        match code {
            '?' => 'U',
            'T' => 'M',
            'C' => 'A',
            other => other,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Branch {
    /// `(initial)` on an unborn branch.
    pub oid: String,
    /// The branch name, or `(detached)`.
    pub head: String,
    pub upstream: Option<String>,
    /// The upstream branch resolves (git counts ahead and behind only
    /// then); a gone one keeps its name above.
    pub upstream_exists: bool,
    pub ahead: u32,
    pub behind: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub branch: Branch,
    pub files: Vec<FileStatus>,
    /// Ignored files and folders (folders without a trailing separator).
    pub ignored: HashSet<PathBuf>,
}

/// The repository `dir` is in: its top level, or `None` outside one.
pub fn toplevel(dir: &Path) -> Result<Option<PathBuf>, Error> {
    let out = run(dir, &["rev-parse", "--show-toplevel"], None)?;
    if !out.ok() {
        return Ok(None);
    }
    Ok(from_git(dir, out.stdout.trim()))
}

/// A folder as git names it, run in `dir`, as den names it.
fn from_git(dir: &Path, text: &str) -> Option<PathBuf> {
    // On a server git names the folder as the server does.
    if let Some((host, _)) = remote::split(dir) {
        return Some(remote::join(&host, text));
    }
    // Inside WSL git names a Linux folder.
    if let Some((distro, _)) = wsl::split(dir).filter(|_| cfg!(windows)) {
        return wsl::to_windows(Some(&distro), text);
    }
    Some(PathBuf::from(
        text.replace('/', std::path::MAIN_SEPARATOR_STR),
    ))
}

pub fn status(top: &Path) -> Result<Status, Error> {
    let out = check(
        top,
        &[
            "status",
            "--porcelain=v2",
            "-z",
            "--branch",
            "--untracked-files=all",
            "--ignored=matching",
            "--renames",
        ],
        None,
    )?;
    Ok(parse_status(&out.stdout, top))
}

/// Parse `git status --porcelain=v2 -z --branch`.
pub fn parse_status(raw: &str, top: &Path) -> Status {
    let abs = |rel: &str| {
        let rel = rel.trim_end_matches('/');
        let mut path = top.to_path_buf();
        for part in rel.split('/') {
            path.push(part);
        }
        path
    };
    let mut status = Status {
        branch: Branch {
            oid: "(initial)".into(),
            ..Branch::default()
        },
        ..Status::default()
    };
    let mut tokens = raw.split('\0');
    while let Some(record) = tokens.next() {
        let Some(kind) = record.chars().next() else {
            continue;
        };
        match kind {
            '#' => {
                let mut parts = record.splitn(3, ' ');
                parts.next();
                let key = parts.next().unwrap_or_default();
                let value = parts.next().unwrap_or_default();
                match key {
                    "branch.oid" => status.branch.oid = value.into(),
                    "branch.head" => status.branch.head = value.into(),
                    "branch.upstream" => status.branch.upstream = Some(value.into()),
                    "branch.ab" => {
                        status.branch.upstream_exists = true;
                        let mut ab = value.split(' ');
                        let parse =
                            |s: Option<&str>| s.and_then(|s| s[1..].parse().ok()).unwrap_or(0);
                        status.branch.ahead = parse(ab.next());
                        status.branch.behind = parse(ab.next());
                    }
                    _ => {}
                }
            }
            '1' | '2' | 'u' => {
                let fields = match kind {
                    '1' => 8,
                    '2' => 9,
                    _ => 10,
                };
                let mut parts = record.splitn(fields + 1, ' ');
                parts.next();
                let xy: Vec<char> = parts.next().unwrap_or("..").chars().collect();
                let rel = parts.nth(fields - 2).unwrap_or_default().to_string();
                let renamed_from =
                    (kind == '2').then(|| tokens.next().unwrap_or_default().to_string());
                status.files.push(FileStatus {
                    path: abs(&rel),
                    rel,
                    index: xy.first().copied().unwrap_or('.'),
                    worktree: xy.get(1).copied().unwrap_or('.'),
                    renamed_from,
                    conflict: kind == 'u',
                });
            }
            '?' => {
                let rel = record[2..].to_string();
                status.files.push(FileStatus {
                    path: abs(&rel),
                    rel,
                    index: '.',
                    worktree: '?',
                    renamed_from: None,
                    conflict: false,
                });
            }
            '!' => {
                status.ignored.insert(abs(&record[2..]));
            }
            _ => {}
        }
    }
    status.files.sort_by_key(|f| f.rel.to_lowercase());
    status
}

// ---------------------------------------------------------------------------
// Operations

fn unborn(top: &Path) -> bool {
    run(top, &["rev-parse", "--verify", "-q", "HEAD"], None).is_ok_and(|out| !out.ok())
}

/// `git <base>` on the paths `rels`, handed over on stdin: a command line
/// could not hold thousands of them.
fn with_pathspec(top: &Path, base: &[&str], rels: &[String]) -> Result<(), Error> {
    let mut args = base.to_vec();
    args.extend(["--pathspec-from-file=-", "--pathspec-file-nul"]);
    check(top, &args, Some(&rels.join("\0"))).map(drop)
}

pub fn stage(top: &Path, rels: &[String]) -> Result<(), Error> {
    with_pathspec(top, &["add", "-A"], rels)
}

pub fn unstage(top: &Path, rels: &[String]) -> Result<(), Error> {
    let base: &[&str] = if unborn(top) {
        &["rm", "--cached", "-r", "-q"]
    } else {
        &["restore", "--staged"]
    };
    with_pathspec(top, base, rels)
}

/// Working-tree changes only: tracked files go back to the index, untracked
/// ones to the Recycle Bin.
pub fn discard(top: &Path, files: &[FileStatus]) -> Result<(), Error> {
    let tracked: Vec<String> = files
        .iter()
        .filter(|f| !f.untracked())
        .map(|f| f.rel.clone())
        .collect();
    let untracked: Vec<PathBuf> = files
        .iter()
        .filter(|f| f.untracked())
        .map(|f| f.path.clone())
        .collect();
    if !tracked.is_empty() {
        with_pathspec(top, &["checkout", "-q"], &tracked)?;
    }
    if !untracked.is_empty() {
        crate::fs::trash(&untracked)
            .map_err(|e| Error::Failed(format!("Could not move to the Recycle Bin: {e}")))?;
    }
    Ok(())
}

pub fn commit(top: &Path, message: &str, amend: bool) -> Result<(), Error> {
    let mut args = vec!["commit", "-q"];
    if amend {
        args.push("--amend");
    }
    if !message.trim().is_empty() {
        args.extend(["-F", "-"]);
        return check(top, &args, Some(message)).map(drop);
    }
    if amend {
        args.push("--no-edit");
        return check(top, &args, None).map(drop);
    }
    Err(Error::Failed("Provide a commit message.".into()))
}

pub fn fetch(top: &Path) -> Result<(), Error> {
    check(top, &["fetch"], None).map(drop)
}

/// Pull: fetch, then bring in what the upstream has (see [`integrate`]).
/// `Ok(Some(_))` is a pull that worked but left something for the user to
/// see. A branch with no commits of its own only moves forward, which is
/// safe even over commits it once dropped.
pub fn pull(top: &Path) -> Result<Option<String>, Error> {
    check(top, &["fetch"], None)?;
    if !commits_in(top, "@{u}..HEAD").is_empty() {
        stop_on_rewrite(top, "pull")?;
    }
    integrate(top)
}

/// The commits in a revision range; none when it can't be read, as without
/// an upstream.
fn commits_in(top: &Path, range: &str) -> Vec<String> {
    run(top, &["rev-list", range], None)
        .ok()
        .filter(Output::ok)
        .map(|out| out.stdout.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

/// Commits that only the upstream has were on this branch before: the branch
/// was amended or reset after pushing, rather than the remote moving on.
/// Integrating would bring the old commits back, or drop the amended ones.
/// `None` when the branches diverged and the reflog, disabled or expired,
/// cannot tell.
fn rewrote_pushed_commits(top: &Path) -> Option<bool> {
    let upstream_only: HashSet<String> = commits_in(top, "HEAD..@{u}").into_iter().collect();
    if upstream_only.is_empty() {
        return Some(false);
    }
    let branch = run(top, &["symbolic-ref", "-q", "HEAD"], None)
        .ok()
        .filter(Output::ok)?;
    let reflog = run(
        top,
        &["reflog", "show", "--format=%H", branch.stdout.trim()],
        None,
    )
    .ok()
    .filter(Output::ok)
    .map(|out| out.stdout)
    .unwrap_or_default();
    if reflog.trim().is_empty() {
        return commits_in(top, "@{u}..HEAD").is_empty().then_some(false);
    }
    Some(reflog.lines().any(|c| upstream_only.contains(c)))
}

/// Stops with an explanation when the commits only the upstream has may be
/// ones this branch rewrote after pushing, or when that cannot be told.
fn stop_on_rewrite(top: &Path, action: &str) -> Result<(), Error> {
    match rewrote_pushed_commits(top) {
        Some(false) => Ok(()),
        Some(true) => Err(Error::Failed(format!(
            "Did not {action}: the remote has commits that were changed here after pushing (by an amend, a reset or a rebase), \
             so pulling would bring the old ones back. In a terminal, git pull --rebase keeps both versions; \
             git push --force-with-lease replaces the remote's, once you are sure they are not another machine's work."
        ))),
        None => Err(Error::Failed(format!(
            "Did not {action}: this branch and the remote both have commits the other lacks, and without a reflog \
             it cannot be told whether the remote's were pushed from here and changed since. \
             Reconcile them in a terminal: git pull --rebase keeps both."
        ))),
    }
}

/// The outcome of what followed [`integrate`], keeping its note: on a
/// failure the note goes in front of the error, since it still applies.
fn with_note(done: Result<(), Error>, note: Option<String>) -> Result<Option<String>, Error> {
    match (done, note) {
        (Ok(()), note) => Ok(note),
        (Err(err), None) => Err(err),
        (Err(err), Some(note)) => Err(Error::Failed(format!("{note}\n{err}"))),
    }
}

/// Bring the upstream's commits into the branch, for one shared between
/// machines: by a rebase, or a merge when `pull.rebase` is false (as
/// `git pull` would, without fetching again). Uncommitted changes are set
/// aside and put back, wherever they are in the repository: a folder filter
/// may hide them from the user.
///
/// A conflict is rolled back, since Source Control cannot continue a rebase
/// or a merge. `Ok(Some(_))` is a pull that worked but whose put-back
/// conflicted, with what the user should do about it.
fn integrate(top: &Path) -> Result<Option<String>, Error> {
    // A rebase detaches HEAD and a merge leaves MERGE_HEAD: on a branch with
    // neither, whatever is in progress after a failure is ours to abort.
    let ours = run(top, &["symbolic-ref", "-q", "HEAD"], None)?.ok() && !merging(top)?;
    let rebase = run(top, &["config", "--get", "pull.rebase"], None)?
        .stdout
        .trim()
        != "false";
    let (args, abort, by_hand): (&[&str], &[&str], &str) = if rebase {
        (
            &["rebase", "--autostash", "@{u}"],
            &["rebase", "--abort"],
            "git pull --rebase --autostash",
        )
    } else {
        (
            &["merge", "--no-edit", "--autostash", "@{u}"],
            &["merge", "--abort"],
            "git pull --no-rebase --autostash",
        )
    };
    let out = run(top, args, None)?;
    if !out.ok() {
        let conflicts = unmerged(top);
        if ours && run(top, abort, None)?.ok() {
            return Err(Error::Failed(if conflicts.is_empty() {
                format!("{} Nothing was changed.", failure(args, &out))
            } else {
                format!(
                    "Could not pull: your commits and the incoming ones both change {}. \
                     Nothing was changed. To resolve it, run {by_hand} in a terminal.",
                    conflicts.join(", ")
                )
            }));
        }
        return Err(failure(args, &out));
    }
    let put_back_conflicted = [&out.stdout, &out.stderr]
        .iter()
        .any(|text| text.contains("Applying autostash resulted in conflicts"));
    Ok(put_back_conflicted.then(|| {
        format!(
            "Pulled, but your uncommitted changes conflict with it in {}. \
             Resolve them under Merge Changes. A copy stays in the stash: git stash drop removes it afterwards.",
            unmerged(top).join(", ")
        )
    }))
}

/// A merge is in progress.
fn merging(top: &Path) -> Result<bool, Error> {
    Ok(run(top, &["rev-parse", "-q", "--verify", "MERGE_HEAD"], None)?.ok())
}

/// The files with conflicts, relative to the top level.
fn unmerged(top: &Path) -> Vec<String> {
    run(top, &["diff", "--name-only", "--diff-filter=U", "-z"], None)
        .map(|out| {
            out.stdout
                .split('\0')
                .filter(|path| !path.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// The push was refused only because the remote has commits this branch
/// lacks, as when another machine pushed first.
fn rejected_as_behind(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        line.contains("[rejected]")
            && (line.contains("(fetch first)") || line.contains("(non-fast-forward)"))
    })
}

/// Push, publishing the branch to the first remote when it has no upstream.
/// When the remote moved on, its commits are brought in and the push tried
/// again, never forced; `Ok(Some(_))` is what that left for the user to
/// see. When the branch rewrote what it had pushed, it stops.
pub fn push(top: &Path, branch: &Branch) -> Result<Option<String>, Error> {
    if branch.upstream.is_some() {
        let out = run(top, &["push"], None)?;
        if out.ok() {
            return Ok(None);
        }
        if !rejected_as_behind(&out.stderr) {
            return Err(failure(&["push"], &out));
        }
        check(top, &["fetch"], None)?;
        stop_on_rewrite(top, "push")?;
        let note = integrate(top)?;
        return with_note(check(top, &["push"], None).map(drop), note);
    }
    let remotes = check(top, &["remote"], None)?;
    let remote = remotes
        .stdout
        .lines()
        .map(str::trim)
        .find(|r| !r.is_empty())
        .ok_or_else(|| Error::Failed("This repository has no remote to publish to.".into()))?
        .to_string();
    check(top, &["push", "-u", &remote, &branch.head], None).map(|_| None)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchRef {
    pub name: String,
    pub remote: bool,
    pub current: bool,
}

const UNIT: char = '\x1f';
const RECORD: char = '\x1e';

pub fn branches(top: &Path) -> Result<Vec<BranchRef>, Error> {
    let format = format!("%(refname){UNIT}%(refname:short){UNIT}%(HEAD){UNIT}%(symref)");
    let out = check(
        top,
        &[
            "for-each-ref",
            &format!("--format={format}"),
            "--sort=-committerdate",
            "refs/heads",
            "refs/remotes",
        ],
        None,
    )?;
    Ok(out
        .stdout
        .lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split(UNIT).collect();
            let [refname, name, head, symref] = parts[..] else {
                return None;
            };
            (symref.is_empty()).then(|| BranchRef {
                name: name.to_string(),
                remote: refname.starts_with("refs/remotes/"),
                current: head == "*",
            })
        })
        .collect())
}

/// Switch to a local branch, or check out a remote one as a tracking branch.
pub fn switch(top: &Path, branch: &BranchRef) -> Result<(), Error> {
    if !branch.remote {
        return check(top, &["switch", &branch.name], None).map(drop);
    }
    let local = branch
        .name
        .split_once('/')
        .map_or(branch.name.as_str(), |(_, rest)| rest);
    let exists = branches(top)?.iter().any(|b| !b.remote && b.name == local);
    if exists {
        check(top, &["switch", local], None).map(drop)
    } else {
        check(top, &["switch", "-c", local, "--track", &branch.name], None).map(drop)
    }
}

pub fn create_branch(top: &Path, name: &str) -> Result<(), Error> {
    check(top, &["switch", "-c", name], None).map(drop)
}

/// A working tree of the repository, as `git worktree list` gives it: the
/// main one first, then those added with `git worktree add`, by hand or by
/// an agent (Claude Code, Codex, Antigravity), wherever their folders are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Worktree {
    pub path: PathBuf,
    /// The folder as git names it, for git's own commands.
    pub git_path: String,
    /// The commit checked out.
    pub head: String,
    /// The branch checked out (`main`); `None` on a detached HEAD.
    pub branch: Option<String>,
    /// Locked with `git worktree lock`: an agent may be at work in it.
    pub locked: bool,
    /// Its folder is gone: `git worktree prune` forgets it.
    pub prunable: bool,
}

pub fn worktrees(top: &Path) -> Result<Vec<Worktree>, Error> {
    let out = check(top, &["worktree", "list", "--porcelain"], None)?;
    Ok(parse_worktrees(&out.stdout, |text| from_git(top, text)))
}

/// `git worktree list --porcelain`: records of `key value` lines, one blank
/// line between them. A bare repository has no working tree: it is left out.
pub fn parse_worktrees(raw: &str, path: impl Fn(&str) -> Option<PathBuf>) -> Vec<Worktree> {
    raw.split("\n\n")
        .filter_map(|record| {
            let mut tree = Worktree {
                path: PathBuf::new(),
                git_path: String::new(),
                head: String::new(),
                branch: None,
                locked: false,
                prunable: false,
            };
            let mut bare = false;
            for line in record.lines() {
                let (key, value) = line.split_once(' ').unwrap_or((line, ""));
                match key {
                    "worktree" => tree.git_path = value.to_string(),
                    "HEAD" => tree.head = value.to_string(),
                    "branch" => {
                        let name = value.strip_prefix("refs/heads/").unwrap_or(value);
                        tree.branch = Some(name.to_string());
                    }
                    "bare" => bare = true,
                    "locked" => tree.locked = true,
                    "prunable" => tree.prunable = true,
                    _ => {}
                }
            }
            if bare || tree.git_path.is_empty() {
                return None;
            }
            tree.path = path(&tree.git_path)?;
            Some(tree)
        })
        .collect()
}

/// The agent that made the worktree at `path`, told by where it put it:
/// Claude Code and Gemini CLI inside the repository, the others under their
/// own folder in the home. `None` for one made anywhere else (by hand, or by
/// an agent asked to put it there).
pub fn worktree_agent(path: &Path) -> Option<&'static str> {
    let path = path.to_string_lossy().replace('\\', "/");
    [
        ("/.claude/worktrees/", "Claude"),
        ("/.codex/worktrees/", "Codex"),
        ("/.gemini/antigravity/", "Antigravity"),
        ("/.gemini/worktrees/", "Gemini"),
        ("/.cursor/worktrees/", "Cursor"),
        ("/conductor/workspaces/", "Conductor"),
    ]
    .into_iter()
    .find(|(part, _)| path.contains(part))
    .map(|(_, agent)| agent)
}

/// Whether worktree `tree` holds nothing still to bring in: its commit is in
/// one of `bases` (the default branch, the main worktree's commit) and no
/// tracked file differs. Untracked files do not count: agents leave test
/// output behind. A locked one is never finished (an agent may have just
/// started in it), and one whose folder is gone always is.
pub fn worktree_finished(top: &Path, tree: &Worktree, bases: &[&str]) -> bool {
    if tree.prunable {
        return true;
    }
    if tree.locked || tree.head.is_empty() {
        return false;
    }
    let merged = bases.iter().any(|base| {
        run(
            top,
            &["merge-base", "--is-ancestor", &tree.head, base],
            None,
        )
        .is_ok_and(|out| out.ok())
    });
    merged
        && run(
            &tree.path,
            &["status", "--porcelain", "--untracked-files=no"],
            None,
        )
        .is_ok_and(|out| out.ok() && out.stdout.trim().is_empty())
}

/// Remove finished worktrees, and their branches where those are merged.
/// git keeps any with changes, untracked files or a lock, and any branch
/// not merged (`branch -d`): those are what stay. Then forget the worktrees
/// whose folders are gone. How many were removed.
pub fn remove_worktrees(top: &Path, trees: &[Worktree]) -> usize {
    let mut removed = 0;
    for tree in trees.iter().filter(|tree| !tree.prunable) {
        if run(top, &["worktree", "remove", &tree.git_path], None).is_ok_and(|out| out.ok()) {
            removed += 1;
            if let Some(branch) = &tree.branch {
                _ = run(top, &["branch", "-d", branch], None);
            }
        }
    }
    let gone = trees.iter().filter(|tree| tree.prunable).count();
    if gone > 0 && run(top, &["worktree", "prune"], None).is_ok_and(|out| out.ok()) {
        removed += gone;
        for branch in trees
            .iter()
            .filter(|t| t.prunable)
            .filter_map(|t| t.branch.as_ref())
        {
            _ = run(top, &["branch", "-d", branch], None);
        }
    }
    removed
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefKind {
    Local,
    Remote,
    Tag,
}

/// A branch or tag at a commit, as `git log` decorates it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitRef {
    pub kind: RefKind,
    /// `main`, `origin/main`, `v1.0`.
    pub name: String,
    /// HEAD points at this branch.
    pub head: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    pub hash: String,
    pub short: String,
    pub parents: Vec<String>,
    pub author: String,
    pub email: String,
    /// Unix seconds.
    pub date: i64,
    /// Local time as `2026-10-06 21:30`, for [`long_date`].
    pub when: String,
    pub subject: String,
    /// The message after its subject, trimmed.
    pub body: String,
    pub refs: Vec<CommitRef>,
    /// HEAD is this commit, on no branch.
    pub detached_head: bool,
}

/// `n` commits of `revs` (after the first `skip`), newest first with
/// children before parents, so a graph can be laid out from them. With a
/// `pathspec` only the commits touching it, their parents rewritten to the
/// nearest listed ones so the graph stays connected. On an unborn branch git
/// fails: callers look at `Status::branch` first.
pub fn log(
    top: &Path,
    revs: &[String],
    n: usize,
    skip: usize,
    pathspec: Option<&str>,
) -> Result<Vec<Commit>, Error> {
    let format = format!(
        "--format=%H{UNIT}%h{UNIT}%P{UNIT}%an{UNIT}%ae{UNIT}%at{UNIT}%ad{UNIT}%D{UNIT}%s{UNIT}%b{RECORD}"
    );
    let (n, skip) = (n.to_string(), format!("--skip={skip}"));
    let mut args = vec![
        "log",
        "--topo-order",
        "--decorate=full",
        // Numbers only: Git for Windows' strftime has no `%-d` or `%e`.
        "--date=format-local:%Y-%m-%d %H:%M",
        &format,
        "-n",
        &n,
        &skip,
    ];
    if pathspec.is_some() {
        args.push("--parents");
    }
    args.extend(revs.iter().map(String::as_str));
    args.push("--");
    args.extend(pathspec);
    let out = check(top, &args, None)?;
    Ok(parse_log(&out.stdout))
}

pub fn parse_log(raw: &str) -> Vec<Commit> {
    raw.split(RECORD)
        .filter_map(|record| {
            let record = record.trim_start_matches(['\n', '\r']);
            let parts: Vec<&str> = record.splitn(10, UNIT).collect();
            let [
                hash,
                short,
                parents,
                author,
                email,
                date,
                when,
                decorations,
                subject,
                body,
            ] = parts[..]
            else {
                return None;
            };
            let (refs, detached_head) = parse_decorations(decorations);
            Some(Commit {
                hash: hash.into(),
                short: short.into(),
                parents: parents.split_whitespace().map(str::to_string).collect(),
                author: author.into(),
                email: email.into(),
                date: date.parse().unwrap_or(0),
                when: when.into(),
                subject: subject.into(),
                body: body.trim().into(),
                refs,
                detached_head,
            })
        })
        .collect()
}

/// `%D` with `--decorate=full`: `HEAD -> refs/heads/main, tag: refs/tags/v1,
/// refs/remotes/origin/main`. A bare `HEAD` means it is detached.
pub fn parse_decorations(raw: &str) -> (Vec<CommitRef>, bool) {
    let mut refs = Vec::new();
    let mut detached = false;
    for part in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (head, full) = match part.strip_prefix("HEAD -> ") {
            Some(rest) => (true, rest),
            None if part == "HEAD" => {
                detached = true;
                continue;
            }
            None => (false, part),
        };
        let (kind, name) = if let Some(name) = full.strip_prefix("refs/heads/") {
            (RefKind::Local, name)
        } else if let Some(name) = full.strip_prefix("refs/remotes/") {
            // `origin/HEAD` only points at another branch.
            if name.ends_with("/HEAD") {
                continue;
            }
            (RefKind::Remote, name)
        } else if let Some(name) = full.strip_prefix("tag: refs/tags/") {
            (RefKind::Tag, name)
        } else {
            continue;
        };
        refs.push(CommitRef {
            kind,
            name: name.to_string(),
            head,
        });
    }
    (refs, detached)
}

/// The branch the remote checks out (`origin/main`, from `origin/HEAD`),
/// else a local `main` or `master`.
pub fn default_branch(top: &Path) -> Option<String> {
    if let Ok(out) = run(
        top,
        &["symbolic-ref", "-q", "refs/remotes/origin/HEAD"],
        None,
    ) && out.ok()
        && let Some(name) = out.stdout.trim().strip_prefix("refs/remotes/")
    {
        return Some(name.to_string());
    }
    ["main", "master"]
        .into_iter()
        .find(|b| is_commit(top, &format!("refs/heads/{b}")))
        .map(str::to_string)
}

fn is_commit(top: &Path, rev: &str) -> bool {
    run(
        top,
        &["rev-parse", "--verify", "-q", &format!("{rev}^{{commit}}")],
        None,
    )
    .is_ok_and(|out| out.ok())
}

/// What the commit list shows, as VS Code's graph does: HEAD, its upstream
/// while that exists, and the default branch (from [`default_branch`], which
/// the caller keeps).
pub fn history_revs(status: &Status, default_branch: Option<&str>) -> Vec<String> {
    let mut revs = vec!["HEAD".to_string()];
    if status.branch.upstream_exists {
        revs.extend(status.branch.upstream.clone());
    }
    revs.extend(default_branch.map(str::to_string));
    let mut seen = HashSet::new();
    revs.retain(|rev| seen.insert(rev.clone()));
    revs
}

/// The URL of `origin`, else of the first remote.
pub fn remote_url(top: &Path) -> Option<String> {
    let url = |name: &str| {
        run(top, &["remote", "get-url", name], None)
            .ok()
            .filter(|out| out.ok())
            .map(|out| out.stdout.trim().to_string())
            .filter(|u| !u.is_empty())
    };
    url("origin").or_else(|| {
        let out = run(top, &["remote"], None).ok()?;
        let first = out.stdout.lines().map(str::trim).find(|r| !r.is_empty())?;
        url(first)
    })
}

/// `(owner, repo)` of a GitHub remote: `https://github.com/o/r.git`,
/// `git@github.com:o/r.git`, `ssh://git@github.com/o/r`.
pub fn github_repo(url: &str) -> Option<(String, String)> {
    let url = url.trim();
    let rest = if let Some(rest) = url.strip_prefix("git@github.com:") {
        rest
    } else {
        let without_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
        let without_user = without_scheme
            .split_once('@')
            .map_or(without_scheme, |(_, rest)| rest);
        without_user.strip_prefix("github.com/")?
    };
    let rest = rest.trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let (owner, repo) = rest.split_once('/')?;
    (!owner.is_empty() && !repo.is_empty() && !repo.contains('/'))
        .then(|| (owner.to_string(), repo.to_string()))
}

/// `2026-10-06 21:30` (as [`log`] asks git for) as VS Code shows it:
/// `October 6, 2026 at 9:30 PM`.
pub fn long_date(when: &str) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    let (date, time) = when.trim().split_once(' ')?;
    let mut date = date.split('-').map(|n| n.parse::<u32>().ok());
    let (year, month, day) = (date.next()??, date.next()??, date.next()??);
    let (hour, minute) = time.split_once(':')?;
    let (hour, minute) = (hour.parse::<u32>().ok()?, minute.parse::<u32>().ok()?);
    let month = MONTHS.get(month.checked_sub(1)? as usize)?;
    let (hour12, half) = match hour {
        0 => (12, "AM"),
        1..=11 => (hour, "AM"),
        12 => (12, "PM"),
        _ => (hour - 12, "PM"),
    };
    Some(format!(
        "{month} {day}, {year} at {hour12}:{minute:02} {half}"
    ))
}

/// A file as committed at `rev` (`HEAD`, or `` for the index), for diffs:
/// `Ok(None)` when `rev` has no such file (untracked, added since, deleted,
/// or no commit yet), which a diff shows as empty.
pub fn show_in(top: &Path, rev: &str, rel: &str) -> Result<Option<String>, Error> {
    let spec = format!("{rev}:{rel}");
    let out = run(top, &["show", &spec], None)?;
    if out.ok() {
        return Ok(Some(out.stdout));
    }
    // What git says for a path not in the index or the tree, and for a
    // revision it does not have (the diff shows that side empty too).
    const MISSING: [&str; 5] = [
        "does not exist",
        "exists on disk, but not in",
        "invalid object name",
        "not at stage",
        "unknown revision",
    ];
    if MISSING.iter().any(|m| out.stderr.contains(m)) {
        Ok(None)
    } else {
        Err(Error::Failed(format!(
            "git show {spec}: {}",
            out.stderr.trim()
        )))
    }
}

/// A file a commit changed: its status letter, its path, and the path it had
/// before (a rename).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitFile {
    pub status: char,
    pub rel: String,
    pub old_rel: String,
}

/// The files `hash` changed against its first parent `parent` (everything,
/// for a root commit), under `pathspec` when given.
pub fn commit_files(
    top: &Path,
    hash: &str,
    parent: Option<&str>,
    pathspec: Option<&str>,
) -> Result<Vec<CommitFile>, Error> {
    let mut args = match parent {
        Some(parent) => vec!["diff", "--name-status", "-M", "-z", parent, hash],
        None => vec![
            "diff-tree",
            "--no-commit-id",
            "-r",
            "-M",
            "--root",
            "--name-status",
            "-z",
            hash,
        ],
    };
    args.push("--");
    args.extend(pathspec);
    let out = check(top, &args, None)?;
    Ok(parse_name_status(&out.stdout))
}

/// `M\0src/a.rs\0` and `R087\0old\0new\0` records (`-z`, so a name with
/// spaces or non-ASCII letters comes through as it is).
pub fn parse_name_status(raw: &str) -> Vec<CommitFile> {
    let mut files = Vec::new();
    let mut parts = raw.split('\0').filter(|p| !p.is_empty());
    while let Some(code) = parts.next() {
        let Some(status) = code.chars().next() else {
            continue;
        };
        let Some(first) = parts.next() else { break };
        let (old_rel, rel) = match status {
            'R' | 'C' => match parts.next() {
                Some(second) => (first.to_string(), second.to_string()),
                None => break,
            },
            _ => (first.to_string(), first.to_string()),
        };
        files.push(CommitFile {
            status,
            rel,
            old_rel,
        });
    }
    files
}

/// What a commit changed, as `--shortstat` counts it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stat {
    pub files: u32,
    pub insertions: u32,
    pub deletions: u32,
}

/// What `hash` changed against its first parent `parent` (everything, for a
/// root commit), under `pathspec` when given.
pub fn commit_stat(
    top: &Path,
    hash: &str,
    parent: Option<&str>,
    pathspec: Option<&str>,
) -> Result<Stat, Error> {
    let mut args = match parent {
        Some(parent) => vec!["diff", "--shortstat", "-M", parent, hash],
        None => vec![
            "diff-tree",
            "--root",
            "-r",
            "-M",
            "--no-commit-id",
            "--shortstat",
            hash,
        ],
    };
    args.push("--");
    args.extend(pathspec);
    let out = check(top, &args, None)?;
    Ok(parse_shortstat(&out.stdout))
}

/// ` 2 files changed, 23 insertions(+), 2 deletions(-)`; parts git leaves
/// out count as zero.
pub fn parse_shortstat(raw: &str) -> Stat {
    let mut stat = Stat::default();
    for part in raw.lines().last().unwrap_or("").split(',').map(str::trim) {
        let n: u32 = part
            .split_whitespace()
            .next()
            .and_then(|n| n.parse().ok())
            .unwrap_or(0);
        if part.contains("file") {
            stat.files = n;
        } else if part.contains("insertion") {
            stat.insertions = n;
        } else if part.contains("deletion") {
            stat.deletions = n;
        }
    }
    stat
}

/// "3 hours ago", for the commit list.
pub fn age(date: i64, now: i64) -> String {
    let seconds = (now - date).max(0);
    let (n, unit) = match seconds {
        s if s < 60 => return "just now".into(),
        s if s < 3600 => (s / 60, "minute"),
        s if s < 86_400 => (s / 3600, "hour"),
        s if s < 7 * 86_400 => (s / 86_400, "day"),
        s if s < 30 * 86_400 => (s / (7 * 86_400), "week"),
        s if s < 365 * 86_400 => (s / (30 * 86_400), "month"),
        s => (s / (365 * 86_400), "year"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod commit_file_tests {
    use super::{CommitFile, parse_name_status};

    #[test]
    fn plain_and_renamed_files() {
        let files = parse_name_status("M\0src/a.rs\0R087\0old.rs\0new.rs\0A\0b.txt\0");
        assert_eq!(
            files[0],
            CommitFile {
                status: 'M',
                rel: "src/a.rs".into(),
                old_rel: "src/a.rs".into()
            }
        );
        assert_eq!(
            files[1],
            CommitFile {
                status: 'R',
                rel: "new.rs".into(),
                old_rel: "old.rs".into()
            }
        );
        assert_eq!(files[2].status, 'A');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn top() -> PathBuf {
        PathBuf::from(if cfg!(windows) { r"C:\repo" } else { "/repo" })
    }

    #[test]
    fn parses_branch_and_records() {
        let raw = [
            "# branch.oid 1234abcd",
            "# branch.head main",
            "# branch.upstream origin/main",
            "# branch.ab +2 -1",
            "1 .M N... 100644 100644 100644 aaa bbb src/main.rs",
            "1 A. N... 000000 100644 100644 000 ccc docs/new file.md",
            "2 R. N... 100644 100644 100644 ddd eee R100 lib/new.rs",
            "lib/old.rs",
            "u UU N... 100644 100644 100644 100644 fff ggg hhh conflict.txt",
            "? notes.txt",
            "! target/",
            "",
        ]
        .join("\0");
        let status = parse_status(&raw, &top());
        assert_eq!(status.branch.head, "main");
        assert_eq!(status.branch.upstream.as_deref(), Some("origin/main"));
        assert_eq!((status.branch.ahead, status.branch.behind), (2, 1));
        assert!(status.branch.upstream_exists);
        let rels: Vec<&str> = status.files.iter().map(|f| f.rel.as_str()).collect();
        assert_eq!(
            rels,
            [
                "conflict.txt",
                "docs/new file.md",
                "lib/new.rs",
                "notes.txt",
                "src/main.rs"
            ]
        );

        let main = status
            .files
            .iter()
            .find(|f| f.rel == "src/main.rs")
            .unwrap();
        assert!(main.changed() && !main.staged());
        assert_eq!(main.letter(), 'M');
        assert_eq!(main.path, top().join("src").join("main.rs"));

        let added = status
            .files
            .iter()
            .find(|f| f.rel == "docs/new file.md")
            .unwrap();
        assert!(added.staged() && !added.changed());
        assert_eq!(added.letter(), 'A');

        let renamed = status.files.iter().find(|f| f.rel == "lib/new.rs").unwrap();
        assert_eq!(renamed.renamed_from.as_deref(), Some("lib/old.rs"));
        assert_eq!(renamed.letter(), 'R');

        let conflict = status
            .files
            .iter()
            .find(|f| f.rel == "conflict.txt")
            .unwrap();
        assert!(conflict.conflict && !conflict.staged() && !conflict.changed());
        assert_eq!(conflict.letter(), '!');

        let untracked = status.files.iter().find(|f| f.rel == "notes.txt").unwrap();
        assert!(untracked.untracked() && untracked.changed());
        assert_eq!(untracked.letter(), 'U');

        assert!(status.ignored.contains(&top().join("target")));
    }

    #[test]
    fn an_unborn_branch_has_no_oid() {
        let status = parse_status("# branch.oid (initial)\0# branch.head main\0", &top());
        assert_eq!(status.branch.oid, "(initial)");
        assert_eq!(status.branch.upstream, None);
        assert!(!status.branch.upstream_exists);
    }

    #[test]
    fn history_revs_follow_the_status() {
        let mut status = parse_status(
            "# branch.oid abc\0# branch.head main\0# branch.upstream origin/main\0",
            &top(),
        );
        // The upstream is gone (no ahead/behind): not listed.
        assert_eq!(
            history_revs(&status, Some("origin/main")),
            ["HEAD", "origin/main"]
        );
        status.branch.upstream_exists = true;
        assert_eq!(
            history_revs(&status, Some("origin/dev")),
            ["HEAD", "origin/main", "origin/dev"]
        );
        assert_eq!(history_revs(&status, None), ["HEAD", "origin/main"]);
    }

    #[test]
    fn parses_log_records() {
        let raw = format!(
            "abc{UNIT}ab{UNIT}def 123{UNIT}Ann{UNIT}ann@x.io{UNIT}100{UNIT}2026-10-06 21:30{UNIT}HEAD -> refs/heads/main{UNIT}first{UNIT}A body.\n\nMore.\n{RECORD}\n\
             def{UNIT}de{UNIT}{UNIT}Bob{UNIT}bob@x.io{UNIT}200{UNIT}2026-10-05 09:05{UNIT}{UNIT}second{UNIT}\n{RECORD}\n"
        );
        let commits = parse_log(&raw);
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].parents, ["def", "123"]);
        assert_eq!(commits[0].body, "A body.\n\nMore.");
        assert_eq!(
            commits[0].refs,
            [CommitRef {
                kind: RefKind::Local,
                name: "main".into(),
                head: true
            }]
        );
        assert_eq!(
            (
                commits[1].author.as_str(),
                commits[1].email.as_str(),
                commits[1].date
            ),
            ("Bob", "bob@x.io", 200)
        );
        assert!(
            commits[1].parents.is_empty()
                && commits[1].body.is_empty()
                && commits[1].refs.is_empty()
        );
        assert_eq!(commits[1].when, "2026-10-05 09:05");
    }

    #[test]
    fn parses_decorations() {
        let (refs, detached) = parse_decorations(
            "HEAD -> refs/heads/main, tag: refs/tags/v0.6.0, refs/remotes/origin/main, refs/remotes/origin/HEAD, refs/stash",
        );
        assert!(!detached);
        let names: Vec<(RefKind, &str, bool)> = refs
            .iter()
            .map(|r| (r.kind, r.name.as_str(), r.head))
            .collect();
        assert_eq!(
            names,
            [
                (RefKind::Local, "main", true),
                (RefKind::Tag, "v0.6.0", false),
                (RefKind::Remote, "origin/main", false)
            ]
        );
        let (refs, detached) = parse_decorations("HEAD, refs/heads/feature");
        assert!(detached);
        assert_eq!(
            refs,
            [CommitRef {
                kind: RefKind::Local,
                name: "feature".into(),
                head: false
            }]
        );
        assert_eq!(parse_decorations(""), (Vec::new(), false));
    }

    #[test]
    fn github_repo_forms() {
        let den = Some(("patrickiel".to_string(), "den".to_string()));
        assert_eq!(github_repo("https://github.com/patrickiel/den.git"), den);
        assert_eq!(github_repo("https://github.com/patrickiel/den/"), den);
        assert_eq!(github_repo("git@github.com:patrickiel/den.git"), den);
        assert_eq!(github_repo("ssh://git@github.com/patrickiel/den"), den);
        assert_eq!(github_repo("github.com/patrickiel/den"), den);
        assert_eq!(github_repo("https://gitlab.com/patrickiel/den.git"), None);
        assert_eq!(github_repo("https://github.com/patrickiel"), None);
    }

    #[test]
    fn parses_shortstat() {
        let stat = parse_shortstat(" 2 files changed, 23 insertions(+), 2 deletions(-)\n");
        assert_eq!(
            stat,
            Stat {
                files: 2,
                insertions: 23,
                deletions: 2
            }
        );
        let stat = parse_shortstat(" 1 file changed, 1 insertion(+)\n");
        assert_eq!(
            stat,
            Stat {
                files: 1,
                insertions: 1,
                deletions: 0
            }
        );
        assert_eq!(parse_shortstat(""), Stat::default());
    }

    #[test]
    fn long_dates_read_like_vscode() {
        assert_eq!(
            long_date("2026-10-06 21:30").as_deref(),
            Some("October 6, 2026 at 9:30 PM")
        );
        assert_eq!(
            long_date("2026-01-01 00:05").as_deref(),
            Some("January 1, 2026 at 12:05 AM")
        );
        assert_eq!(
            long_date("2026-12-31 12:00").as_deref(),
            Some("December 31, 2026 at 12:00 PM")
        );
        assert_eq!(long_date("2026-13-01 12:00"), None);
        assert_eq!(long_date("garbage"), None);
    }

    #[test]
    fn ages_read_naturally() {
        assert_eq!(age(0, 30), "just now");
        assert_eq!(age(0, 3600), "1 hour ago");
        assert_eq!(age(0, 3 * 86_400), "3 days ago");
    }

    #[test]
    fn runs_against_a_real_repository() {
        let dir = std::env::temp_dir().join(format!("den-git-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let Ok(out) = run(&dir, &["init", "-q", "-b", "main"], None) else {
            return;
        }; // no git here
        assert!(out.ok());
        configure(&dir);
        std::fs::write(dir.join("a.txt"), "one").unwrap();
        let top = toplevel(&dir).unwrap().unwrap();
        let status = status(&top).unwrap();
        assert_eq!(status.files.len(), 1);
        assert!(status.files[0].untracked());

        stage(&top, &["a.txt".into()]).unwrap();
        assert!(super::status(&top).unwrap().files[0].staged());
        commit(&top, "first", false).unwrap();
        assert!(super::status(&top).unwrap().files.is_empty());
        let status = super::status(&top).unwrap();
        let revs = history_revs(&status, default_branch(&top).as_deref());
        assert_eq!(revs, ["HEAD", "main"]);
        let commits = log(&top, &revs, 10, 0, None).unwrap();
        assert_eq!(commits[0].subject, "first");
        assert_eq!(commits[0].email, "t@example.com");
        assert!(commits[0].parents.is_empty());
        assert_eq!(
            commits[0].refs,
            [CommitRef {
                kind: RefKind::Local,
                name: "main".into(),
                head: true
            }]
        );
        assert_eq!(
            commit_stat(&top, &commits[0].hash, None, None).unwrap(),
            Stat {
                files: 1,
                insertions: 1,
                deletions: 0
            }
        );

        // A branch with a tag, merged back: the graph's shape and decorations.
        check(&top, &["switch", "-q", "-c", "topic"], None).unwrap();
        std::fs::write(dir.join("b.txt"), "b").unwrap();
        stage(&top, &["b.txt".into()]).unwrap();
        commit(&top, "topic", false).unwrap();
        check(&top, &["tag", "-a", "v1", "-m", "one"], None).unwrap();
        check(&top, &["switch", "-q", "main"], None).unwrap();
        std::fs::write(dir.join("a.txt"), "one more").unwrap();
        stage(&top, &["a.txt".into()]).unwrap();
        commit(&top, "main again", false).unwrap();
        check(
            &top,
            &["merge", "--no-ff", "-q", "-m", "merge topic", "topic"],
            None,
        )
        .unwrap();
        let commits = log(&top, &["HEAD".into()], 10, 0, None).unwrap();
        let subjects: Vec<&str> = commits.iter().map(|c| c.subject.as_str()).collect();
        assert_eq!(subjects[0], "merge topic");
        assert_eq!(commits[0].parents.len(), 2);
        assert_eq!(subjects[3], "first");
        let topic = commits.iter().find(|c| c.subject == "topic").unwrap();
        assert!(
            topic
                .refs
                .iter()
                .any(|r| r.kind == RefKind::Tag && r.name == "v1")
        );
        assert!(
            topic
                .refs
                .iter()
                .any(|r| r.kind == RefKind::Local && r.name == "topic" && !r.head)
        );
        assert_eq!(
            commit_stat(
                &top,
                &commits[0].hash,
                commits[0].parents.first().map(String::as_str),
                None
            )
            .unwrap()
            .files,
            1
        );

        // Paths go to git on stdin, as they are: a space, a non-ASCII letter.
        std::fs::write(dir.join("with space.txt"), "s").unwrap();
        std::fs::write(dir.join("ü.txt"), "u").unwrap();
        stage(&top, &["with space.txt".into(), "ü.txt".into()]).unwrap();
        assert_eq!(
            super::status(&top)
                .unwrap()
                .files
                .iter()
                .filter(|f| f.staged())
                .count(),
            2
        );
        commit(&top, "names", false).unwrap();
        let head = log(&top, &["HEAD".into()], 1, 0, None).unwrap().remove(0);
        let names: Vec<String> = commit_files(
            &top,
            &head.hash,
            head.parents.first().map(String::as_str),
            None,
        )
        .unwrap()
        .into_iter()
        .map(|f| f.rel)
        .collect();
        assert_eq!(names, ["with space.txt", "ü.txt"]);

        // Scoped to a folder (a monorepo workspace): only the commits touching
        // it, with their parents rewritten to those, and only its files.
        std::fs::create_dir(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("s.txt"), "s").unwrap();
        std::fs::write(dir.join("c.txt"), "c").unwrap();
        stage(&top, &["sub/s.txt".into(), "c.txt".into()]).unwrap();
        commit(&top, "sub and c", false).unwrap();
        let scoped = log(&top, &["HEAD".into()], 10, 0, Some("sub")).unwrap();
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].subject, "sub and c");
        assert!(scoped[0].parents.is_empty(), "{:?}", scoped[0].parents);
        let parent = log(&top, &["HEAD".into()], 2, 0, None).unwrap()[1]
            .hash
            .clone();
        let names: Vec<String> = commit_files(&top, &scoped[0].hash, Some(&parent), Some("sub"))
            .unwrap()
            .into_iter()
            .map(|f| f.rel)
            .collect();
        assert_eq!(names, ["sub/s.txt"]);
        assert_eq!(
            commit_stat(&top, &scoped[0].hash, Some(&parent), Some("sub"))
                .unwrap()
                .files,
            1
        );
        // A staged rename is unstaged as one: the old path comes back deleted,
        // the new one untracked.
        check(&top, &["mv", "with space.txt", "moved.txt"], None).unwrap();
        let status = super::status(&top).unwrap();
        let renamed = status.files.iter().find(|f| f.rel == "moved.txt").unwrap();
        assert_eq!(renamed.renamed_from.as_deref(), Some("with space.txt"));
        unstage(&top, &["moved.txt".into(), "with space.txt".into()]).unwrap();
        let letters: Vec<(String, char)> = super::status(&top)
            .unwrap()
            .files
            .iter()
            .map(|f| (f.rel.clone(), f.letter()))
            .collect();
        assert!(
            letters.contains(&("moved.txt".into(), 'U'))
                && letters.contains(&("with space.txt".into(), 'D')),
            "{letters:?}"
        );
        std::fs::rename(dir.join("moved.txt"), dir.join("with space.txt")).unwrap();

        std::fs::write(dir.join("a.txt"), "two").unwrap();
        let changed = super::status(&top).unwrap().files;
        discard(&top, &changed).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "one more"
        );
        assert_eq!(
            show_in(&top, "HEAD", "a.txt").unwrap().as_deref(),
            Some("one more")
        );
        assert_eq!(
            show_in(&top, "", "a.txt").unwrap().as_deref(),
            Some("one more")
        );
        assert_eq!(show_in(&top, "HEAD", "nope.txt").unwrap(), None);
        assert_eq!(show_in(&top, "", "nope.txt").unwrap(), None);
        // `:./name` is the file in the folder git runs in (the gutter marks use it).
        assert_eq!(
            show_in(&top, "", "./a.txt").unwrap().as_deref(),
            Some("one more")
        );
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        assert_eq!(show_in(&dir.join("sub"), "", "./a.txt"), Ok(None));
        assert_eq!(show_in(&top, "no-such-rev", "a.txt"), Ok(None));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Two machines' clones of one repository, `apps/x/f` and `apps/y/g` in it.
    struct Machines {
        dir: PathBuf,
        here: PathBuf,
        other: PathBuf,
    }

    impl Machines {
        fn new(name: &str) -> Option<Self> {
            let dir =
                std::env::temp_dir().join(format!("den-git-sync-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            // No git here: skip. A git that fails is a failure.
            let init = run(&dir, &["init", "-q", "--bare", "-b", "main", "r.git"], None).ok()?;
            assert!(init.ok(), "{}", init.stderr);
            let machines = Self {
                here: dir.join("here"),
                other: dir.join("other"),
                dir,
            };
            check(&machines.dir, &["clone", "-q", "r.git", "here"], None).unwrap();
            configure(&machines.here);
            write(&machines.here, "apps/x/f", "one\n");
            write(&machines.here, "apps/y/g", "one\n");
            commit_all(&machines.here, "init");
            check(
                &machines.here,
                &["push", "-q", "-u", "origin", "HEAD:main"],
                None,
            )
            .unwrap();
            check(&machines.dir, &["clone", "-q", "r.git", "other"], None).unwrap();
            configure(&machines.other);
            Some(machines)
        }

        /// The other machine pushes a change of `rel`.
        fn other_pushes(&self, rel: &str, text: &str) {
            write(&self.other, rel, text);
            commit_all(&self.other, "from the other machine");
            check(&self.other, &["push", "-q"], None).unwrap();
        }

        /// The branch here, as the panel reads it.
        fn branch(&self) -> Branch {
            status(&self.here).unwrap().branch
        }
    }

    impl Drop for Machines {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.dir).ok();
        }
    }

    /// An identity, and the developer's global config and hooks kept out:
    /// a signing key, `push.default`, or a hooks folder would change what
    /// the tests see.
    fn configure(repo: &Path) {
        for (key, value) in [
            ("user.email", "t@example.com"),
            ("user.name", "Test"),
            ("commit.gpgsign", "false"),
            ("tag.gpgsign", "false"),
            ("push.default", "simple"),
            ("merge.ff", "true"),
            ("core.hooksPath", "no-hooks"),
        ] {
            check(repo, &["config", key, value], None).unwrap();
        }
    }

    fn write(repo: &Path, rel: &str, text: &str) {
        let path = repo.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn read(repo: &Path, rel: &str) -> String {
        std::fs::read_to_string(repo.join(rel)).unwrap()
    }

    fn commit_all(repo: &Path, message: &str) {
        check(repo, &["add", "-A"], None).unwrap();
        check(repo, &["commit", "-q", "-m", message], None).unwrap();
    }

    fn head(repo: &Path) -> String {
        check(repo, &["rev-parse", "HEAD"], None).unwrap().stdout
    }

    #[test]
    fn push_takes_in_what_another_machine_pushed() {
        let Some(m) = Machines::new("push") else {
            return;
        };
        m.other_pushes("apps/x/f", "one\nother\n");
        write(&m.here, "apps/y/g", "one\nhere\n");
        commit_all(&m.here, "from here");
        // Not fetched: the panel shows only "1 ahead".
        assert_eq!((m.branch().ahead, m.branch().behind), (1, 0));

        push(&m.here, &m.branch()).unwrap();

        check(&m.here, &["fetch", "-q"], None).unwrap();
        assert_eq!((m.branch().ahead, m.branch().behind), (0, 0));
        assert_eq!(read(&m.here, "apps/x/f"), "one\nother\n");
        assert_eq!(read(&m.here, "apps/y/g"), "one\nhere\n");
    }

    #[test]
    fn pull_reconciles_diverged_branches_around_changes_in_other_folders() {
        let Some(m) = Machines::new("pull") else {
            return;
        };
        m.other_pushes("apps/x/f", "one\nother\n");
        write(&m.here, "apps/y/g", "one\nhere\n");
        commit_all(&m.here, "from here");
        // Dirty outside the folder the panel may be filtered to.
        write(&m.here, "apps/y/h", "tracked\n");
        commit_all(&m.here, "another");
        write(&m.here, "apps/y/h", "tracked\ndirty\n");

        pull(&m.here).unwrap();

        assert_eq!(read(&m.here, "apps/x/f"), "one\nother\n");
        assert_eq!(read(&m.here, "apps/y/h"), "tracked\ndirty\n");
        assert_eq!(m.branch().behind, 0);
        assert!(
            check(&m.here, &["stash", "list"], None)
                .unwrap()
                .stdout
                .is_empty()
        );
    }

    #[test]
    fn a_conflicting_rebase_is_rolled_back() {
        let Some(m) = Machines::new("conflict") else {
            return;
        };
        check(&m.here, &["config", "pull.rebase", "true"], None).unwrap();
        m.other_pushes("apps/x/f", "one\nother\n");
        write(&m.here, "apps/x/f", "one\nhere\n");
        commit_all(&m.here, "from here");
        write(&m.here, "apps/y/g", "one\ndirty\n");
        let before = head(&m.here);

        let Err(Error::Failed(message)) = push(&m.here, &m.branch()) else {
            panic!("a conflicting push must fail");
        };

        assert!(message.contains("apps/x/f"), "{message}");
        assert!(message.contains("Nothing was changed"), "{message}");
        assert_eq!(head(&m.here), before);
        assert_eq!(m.branch().head, "main");
        // Only what it fetched moved: still not forced over the other machine.
        assert_eq!((m.branch().ahead, m.branch().behind), (1, 1));
        assert_eq!(read(&m.here, "apps/y/g"), "one\ndirty\n");
        assert!(!status(&m.here).unwrap().files.iter().any(|f| f.conflict));
    }

    #[test]
    fn a_conflicting_merge_is_rolled_back() {
        let Some(m) = Machines::new("merge-conflict") else {
            return;
        };
        check(&m.here, &["config", "pull.rebase", "false"], None).unwrap();
        m.other_pushes("apps/x/f", "one\nother\n");
        write(&m.here, "apps/x/f", "one\nhere\n");
        commit_all(&m.here, "from here");
        write(&m.here, "apps/y/g", "one\ndirty\n");
        let before = head(&m.here);

        let Err(Error::Failed(message)) = pull(&m.here) else {
            panic!("a conflicting pull must fail");
        };

        assert!(message.contains("apps/x/f"), "{message}");
        assert!(message.contains("Nothing was changed"), "{message}");
        assert!(message.contains("--no-rebase"), "{message}");
        assert_eq!(head(&m.here), before);
        assert!(!merging(&m.here).unwrap());
        assert_eq!(read(&m.here, "apps/y/g"), "one\ndirty\n");
        assert!(!status(&m.here).unwrap().files.iter().any(|f| f.conflict));
    }

    #[test]
    fn a_merge_brings_in_the_upstream_when_the_config_asks_for_one() {
        let Some(m) = Machines::new("merge") else {
            return;
        };
        check(&m.here, &["config", "pull.rebase", "false"], None).unwrap();
        m.other_pushes("apps/x/f", "one\nother\n");
        write(&m.here, "apps/y/g", "one\nhere\n");
        commit_all(&m.here, "from here");
        write(&m.here, "apps/y/g", "one\nhere\ndirty\n");

        assert_eq!(pull(&m.here), Ok(None));

        assert_eq!(read(&m.here, "apps/x/f"), "one\nother\n");
        assert_eq!(read(&m.here, "apps/y/g"), "one\nhere\ndirty\n");
        // Its own commit and the merge commit.
        assert_eq!((m.branch().ahead, m.branch().behind), (2, 0));
        let parents = check(&m.here, &["rev-list", "--parents", "-n", "1", "HEAD"], None).unwrap();
        assert_eq!(
            parents.stdout.split_whitespace().count(),
            3,
            "a merge commit"
        );
    }

    #[test]
    fn a_user_merge_in_progress_is_left_alone() {
        let Some(m) = Machines::new("own-merge") else {
            return;
        };
        m.other_pushes("apps/x/f", "one\nother\n");
        write(&m.here, "apps/x/f", "one\nhere\n");
        commit_all(&m.here, "from here");
        check(&m.here, &["fetch", "-q"], None).unwrap();
        assert!(!run(&m.here, &["merge", "origin/main"], None).unwrap().ok());

        assert!(pull(&m.here).is_err());

        assert!(merging(&m.here).unwrap());
    }

    #[test]
    fn uncommitted_changes_that_conflict_are_reported_and_kept() {
        let Some(m) = Machines::new("put-back") else {
            return;
        };
        m.other_pushes("apps/x/f", "one\nother\n");
        write(&m.here, "apps/x/f", "one\ndirty\n");

        let Ok(Some(message)) = pull(&m.here) else {
            panic!("the conflict must be reported");
        };

        assert!(message.starts_with("Pulled, but"), "{message}");
        assert!(message.contains("apps/x/f"), "{message}");
        assert_eq!(m.branch().behind, 0, "the pull itself went through");
        assert!(status(&m.here).unwrap().files.iter().any(|f| f.conflict));
        assert!(
            !check(&m.here, &["stash", "list"], None)
                .unwrap()
                .stdout
                .is_empty()
        );
    }

    #[test]
    fn a_rebase_the_user_started_is_left_alone() {
        let Some(m) = Machines::new("own-rebase") else {
            return;
        };
        m.other_pushes("apps/x/f", "one\nother\n");
        write(&m.here, "apps/x/f", "one\nhere\n");
        commit_all(&m.here, "from here");
        check(&m.here, &["fetch", "-q"], None).unwrap();
        assert!(!run(&m.here, &["rebase", "origin/main"], None).unwrap().ok());

        assert!(pull(&m.here).is_err());

        let status = check(&m.here, &["status"], None).unwrap().stdout;
        assert!(status.contains("rebase in progress"), "{status}");
    }

    /// `m` with a commit here that is pushed.
    fn pushed_commit(m: &Machines) {
        write(&m.here, "apps/y/g", "one\npushed\n");
        commit_all(&m.here, "pushed");
        check(&m.here, &["push", "-q"], None).unwrap();
    }

    fn amend(repo: &Path, message: &str) {
        check(repo, &["commit", "-q", "--amend", "-m", message], None).unwrap();
    }

    fn subject(repo: &Path) -> String {
        log(repo, &["HEAD".into()], 1, 0, None).unwrap()[0]
            .subject
            .clone()
    }

    fn upstream(repo: &Path) -> String {
        check(repo, &["rev-parse", "@{u}"], None).unwrap().stdout
    }

    /// Stopped with the explanation, the branch and the remote as they were.
    fn assert_stopped(
        m: &Machines,
        result: Result<Option<String>, Error>,
        remote: &str,
        here: &str,
    ) {
        let Err(Error::Failed(message)) = result else {
            panic!("rewritten history must stop it");
        };
        assert!(message.contains("force-with-lease"), "{message}");
        assert_eq!(head(&m.here), here);
        assert_eq!(upstream(&m.here), remote);
    }

    #[test]
    fn push_does_not_undo_an_amend_of_a_pushed_commit() {
        let Some(m) = Machines::new("amend") else {
            return;
        };
        pushed_commit(&m);
        let remote = upstream(&m.here);
        amend(&m.here, "amended");
        let here = head(&m.here);

        assert_stopped(&m, push(&m.here, &m.branch()), &remote, &here);
        assert_eq!(subject(&m.here), "amended");
    }

    #[test]
    fn push_stops_on_an_amend_even_when_the_remote_moved_too() {
        let Some(m) = Machines::new("amend-moved") else {
            return;
        };
        pushed_commit(&m);
        check(&m.other, &["pull", "-q"], None).unwrap();
        m.other_pushes("apps/x/f", "one\nother\n");
        amend(&m.here, "amended");
        let here = head(&m.here);

        let result = push(&m.here, &m.branch());

        assert_stopped(&m, result, &upstream(&m.other), &here);
    }

    #[test]
    fn pull_does_not_undo_an_amend_of_a_pushed_commit() {
        let Some(m) = Machines::new("pull-amend") else {
            return;
        };
        pushed_commit(&m);
        let remote = upstream(&m.here);
        amend(&m.here, "amended");
        let here = head(&m.here);

        assert_stopped(&m, pull(&m.here), &remote, &here);
    }

    #[test]
    fn a_dropped_pushed_commit_stops_a_push_but_not_a_pull() {
        let Some(m) = Machines::new("reset") else {
            return;
        };
        pushed_commit(&m);
        let remote = upstream(&m.here);
        check(&m.here, &["reset", "-q", "--hard", "HEAD~1"], None).unwrap();
        let here = head(&m.here);

        assert_stopped(&m, push(&m.here, &m.branch()), &remote, &here);

        pull(&m.here).unwrap();
        assert_eq!(head(&m.here), remote);
    }

    /// Without a reflog, a rewrite cannot be told from the remote moving on:
    /// diverged branches are left to the user, a branch that only lags is
    /// still brought forward.
    #[test]
    fn without_a_reflog_diverged_branches_are_left_to_the_user() {
        let Some(m) = Machines::new("no-reflog") else {
            return;
        };
        check(&m.here, &["config", "core.logAllRefUpdates", "false"], None).unwrap();
        pushed_commit(&m);
        let remote = upstream(&m.here);
        amend(&m.here, "amended");
        check(
            &m.here,
            &["reflog", "expire", "--expire=now", "--all"],
            None,
        )
        .unwrap();
        let here = head(&m.here);

        let Err(Error::Failed(message)) = push(&m.here, &m.branch()) else {
            panic!("diverged history must stop it");
        };
        assert!(message.contains("reflog"), "{message}");
        assert_eq!(head(&m.here), here);
        assert_eq!(upstream(&m.here), remote);

        check(&m.here, &["reset", "-q", "--hard", "HEAD~1"], None).unwrap();
        push(&m.here, &m.branch()).unwrap();
        assert_eq!(head(&m.here), remote);
    }

    #[test]
    fn push_integrates_what_was_fetched_earlier() {
        let Some(m) = Machines::new("fetched") else {
            return;
        };
        m.other_pushes("apps/x/f", "one\nother\n");
        write(&m.here, "apps/y/g", "one\nhere\n");
        commit_all(&m.here, "from here");
        check(&m.here, &["fetch", "-q"], None).unwrap();
        assert_eq!((m.branch().ahead, m.branch().behind), (1, 1));

        push(&m.here, &m.branch()).unwrap();

        assert_eq!((m.branch().ahead, m.branch().behind), (0, 0));
    }

    #[test]
    fn push_integrates_around_an_amend_that_was_never_pushed() {
        let Some(m) = Machines::new("local-amend") else {
            return;
        };
        m.other_pushes("apps/x/f", "one\nother\n");
        write(&m.here, "apps/y/g", "one\nhere\n");
        commit_all(&m.here, "from here");
        amend(&m.here, "amended");

        push(&m.here, &m.branch()).unwrap();

        // The amended commit went up, not the one it replaced, whether the
        // config rebased or merged.
        let subjects: Vec<String> = log(&m.here, &["HEAD".into()], 10, 0, None)
            .unwrap()
            .into_iter()
            .map(|c| c.subject)
            .collect();
        assert!(subjects.iter().any(|s| s == "amended"), "{subjects:?}");
        assert!(!subjects.iter().any(|s| s == "from here"), "{subjects:?}");
        assert_eq!((m.branch().ahead, m.branch().behind), (0, 0));
    }

    #[test]
    fn a_note_survives_whatever_followed_it() {
        let note = || Some("note".to_string());
        let failed = || Err(Error::Failed("failed".into()));
        assert_eq!(with_note(Ok(()), None), Ok(None));
        assert_eq!(
            with_note(failed(), None),
            Err(Error::Failed("failed".into()))
        );
        assert_eq!(with_note(Ok(()), note()), Ok(note()));
        assert_eq!(
            with_note(failed(), note()),
            Err(Error::Failed("note\nfailed".into()))
        );
    }

    #[test]
    fn only_a_push_that_is_behind_counts_as_rejected_for_that() {
        assert!(rejected_as_behind(
            " ! [rejected]        main -> main (fetch first)\n"
        ));
        assert!(rejected_as_behind(
            " ! [rejected]        main -> main (non-fast-forward)\n"
        ));
        assert!(!rejected_as_behind(
            " ! [remote rejected] main -> main (protected branch)\n"
        ));
        assert!(!rejected_as_behind("fatal: Authentication failed\n"));
    }
}

#[cfg(test)]
mod worktree_tests {
    use std::path::{Path, PathBuf};

    use super::{check, parse_worktrees, remove_worktrees, worktree_finished, worktrees};

    #[test]
    fn parses_worktree_records() {
        let raw = "worktree /r\nHEAD aaa\nbranch refs/heads/main\n\n\
                   worktree /r/.claude/worktrees/agent-1\nHEAD bbb\nbranch refs/heads/fix\nlocked claude agent\n\n\
                   worktree /home/u/.codex/worktrees/1a2b/r\nHEAD ccc\ndetached\n\n\
                   worktree /gone\nHEAD ddd\nbranch refs/heads/old\nprunable gitdir file points to non-existent location\n\n";
        let trees = parse_worktrees(raw, |text| Some(PathBuf::from(text)));
        assert_eq!(trees.len(), 4);
        assert_eq!(trees[0].branch.as_deref(), Some("main"));
        assert!(trees[1].locked && !trees[1].prunable);
        assert_eq!(
            (trees[2].branch.as_deref(), trees[2].head.as_str()),
            (None, "ccc")
        );
        assert!(trees[3].prunable);
        assert_eq!(trees[1].path, PathBuf::from("/r/.claude/worktrees/agent-1"));
        assert_eq!(super::worktree_agent(&trees[1].path), Some("Claude"));
        assert_eq!(super::worktree_agent(&trees[2].path), Some("Codex"));
        assert_eq!(
            super::worktree_agent(Path::new(r"C:\Users\u\.codex\worktrees\1a2b\r")),
            Some("Codex")
        );
        assert_eq!(super::worktree_agent(&trees[0].path), None);
        // A bare repository has no working tree.
        assert!(parse_worktrees("worktree /b.git\nbare\n\n", |t| Some(t.into())).is_empty());
    }

    fn git(dir: &Path, args: &[&str]) {
        check(dir, args, None).unwrap();
    }

    #[test]
    fn finished_worktrees_are_merged_and_unchanged_and_clean_up() {
        let root = std::env::temp_dir().join(format!("den-git-worktrees-{}", std::process::id()));
        _ = std::fs::remove_dir_all(&root);
        let main = root.join("main");
        std::fs::create_dir_all(&main).unwrap();
        if check(&main, &["init", "-q", "-b", "main"], None).is_err() {
            return; // no git here
        }
        for (key, value) in [
            ("user.email", "t@example.com"),
            ("user.name", "Test"),
            ("commit.gpgsign", "false"),
            ("core.hooksPath", "no-hooks"),
        ] {
            git(&main, &["config", key, value]);
        }
        std::fs::write(main.join("a.txt"), "a").unwrap();
        git(&main, &["add", "-A"]);
        git(&main, &["commit", "-q", "-m", "a"]);
        let add = |name: &str| {
            let dir = root.join(name);
            git(
                &main,
                &["worktree", "add", "-q", "-b", name, &dir.to_string_lossy()],
            );
            dir
        };
        let (done, ahead, edited, junk, locked) = (
            add("done"),
            add("ahead"),
            add("edited"),
            add("junk"),
            add("locked"),
        );
        std::fs::write(ahead.join("b.txt"), "b").unwrap();
        git(&ahead, &["add", "-A"]);
        git(&ahead, &["commit", "-q", "-m", "b"]);
        std::fs::write(edited.join("a.txt"), "changed").unwrap();
        std::fs::write(junk.join("output.log"), "untracked").unwrap();
        git(&main, &["worktree", "lock", &locked.to_string_lossy()]);
        let gone = add("gone");
        std::fs::remove_dir_all(&gone).unwrap();

        let trees = worktrees(&main).unwrap();
        assert_eq!(trees.len(), 7);
        let mut finished: Vec<&str> = trees
            .iter()
            .filter(|tree| worktree_finished(&main, tree, &["main"]))
            .filter_map(|tree| tree.branch.as_deref())
            .collect();
        finished.sort();
        assert_eq!(finished, ["done", "gone", "junk", "main"]);

        // The untracked output keeps "junk": git will not remove it.
        let to_remove: Vec<_> = trees
            .into_iter()
            .skip(1)
            .filter(|tree| worktree_finished(&main, tree, &["main"]))
            .collect();
        assert_eq!(remove_worktrees(&main, &to_remove), 2);
        let mut left: Vec<String> = worktrees(&main)
            .unwrap()
            .into_iter()
            .filter_map(|tree| tree.branch)
            .collect();
        left.sort();
        assert_eq!(left, ["ahead", "edited", "junk", "locked", "main"]);
        assert!(!done.exists());
        // Their merged branches went with them; the others stay.
        let branches = check(&main, &["branch", "--format=%(refname:short)"], None).unwrap();
        assert!(!branches.stdout.lines().any(|b| b == "done" || b == "gone"));
        assert!(branches.stdout.lines().any(|b| b == "ahead"));
        _ = std::fs::remove_dir_all(&root);
    }
}
