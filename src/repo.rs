//! The git repository the session root is in, shared by Source Control and
//! the Explorer: its status (refreshed from the file watcher, on focus and
//! after every operation), recent commits, and the operations, all run off
//! the UI thread. A refresh reads only as much as what changed asks for
//! ([`Refresh`]), and one asked for while another runs follows it.
//!
//! The root may be a folder inside the repository (a monorepo): then the
//! status and the commits can be scoped to it ([`Repo::scoped`]), which is
//! what the rest of den sees.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use den_extension::view::Graph;
use gpui_kit::*;

use crate::backend::git::{self, BranchRef, Commit, Error, FileStatus, Status};
use crate::git_graph;

#[derive(Clone, Debug)]
pub enum RepoState {
    Loading,
    /// No `git` on the PATH.
    NoGit,
    /// The folder is not in a repository.
    NoRepo,
    Ready {
        top: PathBuf,
        status: Arc<Status>,
    },
}

/// A path as a map key: case-insensitive where the file system is. A path
/// on a server keeps its case, as servers tell files apart by it.
pub fn key(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        let text = text.replace('/', "\\");
        let text = text.trim_end_matches('\\');
        if crate::backend::remote::split(path).is_some() {
            text.to_string()
        } else {
            text.to_lowercase()
        }
    } else {
        // macOS file systems are usually case-insensitive too, but git and
        // the shell are not; paths are compared as they are.
        let text = text.trim_end_matches('/');
        if text.is_empty() {
            "/".to_string()
        } else {
            text.to_string()
        }
    }
}

/// How much a refresh reads again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Refresh {
    /// The status: files changed on disk. The commits stay.
    Status,
    /// The status and the commits: an operation ran, the window came back.
    Full,
    /// Everything, the remote and the default branch too: the first time,
    /// `git init`, the Refresh button, a change to `.git/config`.
    Reload,
}

pub struct Repo {
    root: PathBuf,
    /// Only what is under the root, when that is inside the repository.
    scoped: bool,
    pub state: RepoState,
    pub commits: Arc<Vec<Commit>>,
    /// The graph through each row: the uncommitted changes first when there
    /// are any, then the commits (see [`Self::row_graph`]).
    pub graph: Vec<Graph>,
    /// Each row's lane, for its badges' colour.
    pub lanes: Vec<usize>,
    /// How many files the working tree changes, when its row leads the graph.
    pub uncommitted: Option<usize>,
    /// The GitHub repository the remote is, as `(owner, repo)`.
    pub github: Option<(String, String)>,
    /// The repository's worktrees, the main one first; empty while it has
    /// only the one.
    pub worktrees: Arc<Vec<WorktreeRow>>,
    /// `origin/main`, else a local `main`: the commits are listed from it too.
    default_branch: Option<String>,
    /// The last operation's failure, with git's message.
    pub error: Option<String>,
    /// What the last operation, though it worked, needs the user to see: a
    /// pull whose uncommitted changes conflicted when put back.
    pub notice: Option<String>,
    /// What runs now ("Committing…"), for the view to show.
    pub busy: Option<&'static str>,
    index: Index,
    commit_count: usize,
    /// Push once the running operation (a commit) is done.
    push_next: bool,
    /// A pull or push runs, which may rebase with the uncommitted changes
    /// set aside: nothing else may touch the repository until it is done.
    pub syncing: Option<SyncKind>,
    /// A refresh runs; `again` is the one asked for meanwhile, run after it.
    refreshing: bool,
    again: Option<Refresh>,
    _refresh: Option<Task<()>>,
    _operation: Option<Task<()>>,
}

/// Which way a running sync goes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SyncKind {
    Pull,
    Push,
}

/// The status as the Explorer asks for it row by row, by [`key`].
#[derive(Default)]
struct Index {
    /// File letters.
    letters: HashMap<String, char>,
    /// Folders holding changes.
    changed_dirs: HashSet<String>,
    ignored: HashSet<String>,
}

/// A worktree of the repository, as Source Control lists it.
#[derive(Clone, Debug)]
pub struct WorktreeRow {
    pub tree: git::Worktree,
    /// The one this window is on.
    pub current: bool,
    /// Merged, with no tracked file changed: nothing left to bring in, so
    /// out of the way and up for cleaning up ([`git::worktree_finished`]).
    pub finished: bool,
}

/// What a refresh read.
struct Loaded {
    top: PathBuf,
    status: Status,
    default_branch: Option<String>,
    github: Option<(String, String)>,
    commits: Arc<Vec<Commit>>,
    layout: git_graph::Layout,
    uncommitted: Option<usize>,
    index: Index,
    worktrees: Arc<Vec<WorktreeRow>>,
}

impl Repo {
    pub fn new(root: PathBuf, scoped: bool, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            root,
            scoped,
            state: RepoState::Loading,
            commits: Arc::new(Vec::new()),
            graph: Vec::new(),
            lanes: Vec::new(),
            uncommitted: None,
            github: None,
            worktrees: Arc::new(Vec::new()),
            default_branch: None,
            error: None,
            notice: None,
            busy: None,
            index: Index::default(),
            commit_count: 50,
            push_next: false,
            syncing: None,
            refreshing: false,
            again: None,
            _refresh: None,
            _operation: None,
        };
        this.reload(cx);
        this
    }

    /// The folder the window is on (the repository's top may be above it).
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn top(&self) -> Option<&Path> {
        match &self.state {
            RepoState::Ready { top, .. } => Some(top),
            _ => None,
        }
    }

    /// The root inside the repository, relative to its top with `/`
    /// separators: `None` when the root is the top (or not in one).
    pub fn subdir(&self) -> Option<String> {
        subdir_of(self.top()?, &self.root)
    }

    /// Whether the status and the commits are limited to the root; it
    /// matters only when the root is a [`Self::subdir`].
    pub fn scoped(&self) -> bool {
        self.scoped
    }

    /// Limit the status and the commits to the root, or show the whole
    /// repository again.
    pub fn set_scoped(&mut self, scoped: bool, cx: &mut Context<Self>) {
        if self.scoped == scoped {
            return;
        }
        self.scoped = scoped;
        cx.notify();
        self.refresh(cx);
    }

    /// The pathspec every git read and write is limited to: the subdir,
    /// while scoped.
    pub fn scope(&self) -> Option<String> {
        self.scoped.then(|| self.subdir()).flatten()
    }

    pub fn status(&self) -> Option<&Status> {
        match &self.state {
            RepoState::Ready { status, .. } => Some(status),
            _ => None,
        }
    }

    /// The graph through the row of commit `ix` (the uncommitted changes
    /// take the row before the first commit).
    pub fn row_graph(&self, ix: usize) -> Option<&Graph> {
        self.graph.get(ix + self.uncommitted.is_some() as usize)
    }

    /// The lane of commit `ix`, for its badges' colour.
    pub fn row_lane(&self, ix: usize) -> usize {
        self.lanes
            .get(ix + self.uncommitted.is_some() as usize)
            .copied()
            .unwrap_or(0)
    }

    /// The commit's page on GitHub, when the remote is there.
    pub fn github_commit_url(&self, hash: &str) -> Option<String> {
        self.github
            .as_ref()
            .map(|(owner, repo)| format!("https://github.com/{owner}/{repo}/commit/{hash}"))
    }

    /// Read the status and the commits again, off the UI thread.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.request(Refresh::Full, cx);
    }

    /// Read everything again, the remote and the default branch too.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.request(Refresh::Reload, cx);
    }

    /// Refresh `level` deep, off the UI thread; while one runs, one of at
    /// least that depth follows it instead.
    pub fn request(&mut self, level: Refresh, cx: &mut Context<Self>) {
        if self.refreshing {
            self.again = Some(self.again.map_or(level, |again| again.max(level)));
            return;
        }
        self.refreshing = true;
        // The top level known from the last time; none means everything anew.
        let known = self
            .top()
            .map(Path::to_path_buf)
            .filter(|_| level < Refresh::Reload);
        let (root, count, scoped) = (self.root.clone(), self.commit_count, self.scoped);
        let (default_branch, github, commits, worktrees) = (
            self.default_branch.clone(),
            self.github.clone(),
            self.commits.clone(),
            self.worktrees.clone(),
        );
        self._refresh = Some(cx.spawn(async move |this, cx| {
            let result = crate::remote::spawn_on(
                crate::remote::is_remote(&root),
                cx.background_executor(),
                move || {
                    let reload = known.is_none();
                    let top = match known {
                        Some(top) => top,
                        None => match git::toplevel(&root)? {
                            Some(top) => top,
                            None => return Ok(None),
                        },
                    };
                    let mut status = git::status(&top)?;
                    let scope = scoped.then(|| subdir_of(&top, &root)).flatten();
                    if scope.is_some() {
                        scope_to(&mut status.files, &key(&root));
                    }
                    let (default_branch, github) = if reload {
                        (
                            git::default_branch(&top),
                            git::remote_url(&top).and_then(|url| git::github_repo(&url)),
                        )
                    } else {
                        (default_branch, github)
                    };
                    let commits = if level == Refresh::Status && !reload {
                        commits
                    } else if status.branch.oid == "(initial)" {
                        Arc::new(Vec::new())
                    } else {
                        // The default branch found earlier may be gone: then HEAD alone.
                        let revs = git::history_revs(&status, default_branch.as_deref());
                        let scope = scope.as_deref();
                        let log = git::log(&top, &revs, count, 0, scope)
                            .or_else(|_| git::log(&top, &["HEAD".into()], count, 0, scope));
                        Arc::new(log.unwrap_or_default())
                    };
                    // Files changing leave the worktrees as they were.
                    let worktrees = if level == Refresh::Status && !reload {
                        worktrees
                    } else {
                        Arc::new(load_worktrees(&top, default_branch.as_deref()))
                    };
                    let (layout, uncommitted) = lay_out(&status, &commits);
                    let index = index(&top, &status);
                    Ok::<_, Error>(Some(Loaded {
                        top,
                        status,
                        default_branch,
                        github,
                        commits,
                        layout,
                        uncommitted,
                        index,
                        worktrees,
                    }))
                },
            )
            .await;
            _ = this.update(cx, |this, cx| {
                this.refreshing = false;
                match result {
                    Err(Error::NotFound) => this.state = RepoState::NoGit,
                    Err(err) => this.error = Some(err.to_string()),
                    Ok(None) => this.state = RepoState::NoRepo,
                    Ok(Some(loaded)) => this.apply(loaded),
                }
                cx.notify();
                if let Some(level) = this.again.take() {
                    this.request(level, cx);
                }
            });
        }));
    }

    fn apply(&mut self, loaded: Loaded) {
        self.index = loaded.index;
        self.commits = loaded.commits;
        self.graph = loaded.layout.graphs;
        self.lanes = loaded.layout.lanes;
        self.uncommitted = loaded.uncommitted;
        self.default_branch = loaded.default_branch;
        self.github = loaded.github;
        self.worktrees = loaded.worktrees;
        self.state = RepoState::Ready {
            top: loaded.top,
            status: Arc::new(loaded.status),
        };
    }

    /// The letter for a file in the Explorer (M, U, A, D, R, !).
    pub fn letter(&self, path: &Path) -> Option<char> {
        self.index.letters.get(&key(path)).copied()
    }

    pub fn has_changes_under(&self, dir: &Path) -> bool {
        self.index.changed_dirs.contains(&key(dir))
    }

    /// Ignored itself or inside an ignored folder.
    pub fn is_ignored(&self, path: &Path) -> bool {
        ignored_under(&self.index.ignored, self.top(), path)
    }

    /// The staged files outside the folder filter, which the next commit
    /// would take along.
    pub fn staged_outside_scope(&self) -> usize {
        match self.status() {
            Some(status) if self.scope().is_some() => staged_outside(&status.files, &self.root),
            _ => 0,
        }
    }

    /// Run an operation on the repository, then refresh. Its failure shows
    /// in the view with git's message; it never opens a dialog. While a pull
    /// or push runs it does not start: a commit in the middle of a rebase
    /// would land on the wrong commit. The `Err` says so, for the view to
    /// show.
    pub fn run(
        &mut self,
        label: &'static str,
        op: impl FnOnce(&Path) -> Result<(), Error> + Send + 'static,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        if self.syncing.is_some() {
            return Err("Wait for the pull or push to finish first.");
        }
        self.start(label, move |top| op(top).map(|()| None), cx);
        Ok(())
    }

    /// Pull or push, once nothing else runs: unlike the other operations it
    /// may rewrite the working tree for a while, and it may end with a
    /// notice for the user.
    fn sync(
        &mut self,
        kind: SyncKind,
        label: &'static str,
        op: impl FnOnce(&Path) -> Result<Option<String>, Error> + Send + 'static,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        if self.busy.is_some() {
            return Err("Wait for the running operation to finish first.");
        }
        self.syncing = self.top().map(|_| kind);
        self.start(label, op, cx);
        Ok(())
    }

    fn start(
        &mut self,
        label: &'static str,
        op: impl FnOnce(&Path) -> Result<Option<String>, Error> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let Some(top) = self.top().map(Path::to_path_buf) else {
            return;
        };
        self.busy = Some(label);
        self.error = None;
        self.notice = None;
        cx.notify();
        self._operation = Some(cx.spawn(async move |this, cx| {
            let result = crate::remote::spawn_on(
                crate::remote::is_remote(&top),
                cx.background_executor(),
                move || op(&top),
            )
            .await;
            _ = this.update(cx, |this, cx| {
                this.busy = None;
                this.syncing = None;
                match result {
                    Err(err) => {
                        this.error = Some(err.to_string());
                        this.push_next = false;
                    }
                    Ok(notice) => {
                        this.notice = notice;
                        if std::mem::take(&mut this.push_next) {
                            _ = this.push(cx);
                            return;
                        }
                    }
                }
                this.refresh(cx);
            });
        }));
    }

    pub fn stage(
        &mut self,
        files: Vec<FileStatus>,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        let rels = paths_of(files);
        self.run("Staging…", move |top| git::stage(top, &rels), cx)
    }

    pub fn unstage(
        &mut self,
        files: Vec<FileStatus>,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        let rels = paths_of(files);
        self.run("Unstaging…", move |top| git::unstage(top, &rels), cx)
    }

    pub fn discard(
        &mut self,
        files: Vec<FileStatus>,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        self.run("Discarding…", move |top| git::discard(top, &files), cx)
    }

    /// Commit what is staged; with `stage_all`, every change (in the scope)
    /// is staged first, as den does once "Always" was chosen.
    pub fn commit(
        &mut self,
        message: String,
        amend: bool,
        stage_all: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        let scope = self.scope();
        self.run(
            "Committing…",
            move |top| {
                if stage_all {
                    let mut args = vec!["add", "-A", "--"];
                    args.extend(scope.as_deref());
                    git::check(top, &args, None)?;
                }
                git::commit(top, &message, amend)
            },
            cx,
        )
    }

    pub fn fetch(&mut self, cx: &mut Context<Self>) -> Result<(), &'static str> {
        self.run("Fetching…", git::fetch, cx)
    }

    pub fn pull(&mut self, cx: &mut Context<Self>) -> Result<(), &'static str> {
        self.sync(SyncKind::Pull, "Pulling…", git::pull, cx)
    }

    pub fn push(&mut self, cx: &mut Context<Self>) -> Result<(), &'static str> {
        let Some(branch) = self.status().map(|s| s.branch.clone()) else {
            return Ok(());
        };
        self.sync(
            SyncKind::Push,
            "Pushing…",
            move |top| git::push(top, &branch),
            cx,
        )
    }

    pub fn switch(
        &mut self,
        branch: BranchRef,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        self.run("Checking out…", move |top| git::switch(top, &branch), cx)
    }

    pub fn create_branch(
        &mut self,
        name: String,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        self.run(
            "Creating branch…",
            move |top| git::create_branch(top, &name),
            cx,
        )
    }

    /// Remove these finished worktrees, and their merged branches. git
    /// keeps any that hold untracked files or a lock: a notice says so.
    pub fn remove_worktrees(
        &mut self,
        trees: Vec<git::Worktree>,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        if self.syncing.is_some() {
            return Err("Wait for the pull or push to finish first.");
        }
        let asked = trees.len();
        self.start(
            "Removing worktrees…",
            move |top| {
                let removed = git::remove_worktrees(top, &trees);
                Ok((removed < asked).then(|| {
                    let kept = asked - removed;
                    format!(
                        "Removed {removed} of {asked} finished worktrees. git kept {kept}: \
                         {} untracked files or a lock.",
                        if kept == 1 { "it holds" } else { "they hold" }
                    )
                }))
            },
            cx,
        );
        Ok(())
    }

    /// Push after the commit that is running now.
    pub fn push_after_commit(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            self.push_next = true;
        } else {
            _ = self.push(cx);
        }
    }

    /// `git init` in the session root, for a folder without a repository.
    pub fn init(&mut self, cx: &mut Context<Self>) {
        let root = self.root.clone();
        self.busy = Some("Initializing…");
        cx.notify();
        self._operation = Some(cx.spawn(async move |this, cx| {
            let result = crate::remote::spawn_on(
                crate::remote::is_remote(&root),
                cx.background_executor(),
                move || git::check(&root, &["init"], None),
            )
            .await;
            _ = this.update(cx, |this, cx| {
                this.busy = None;
                if let Err(err) = result {
                    this.error = Some(err.to_string());
                }
                this.reload(cx);
            });
        }));
    }

    pub fn load_more(&mut self, cx: &mut Context<Self>) {
        self.commit_count += 50;
        self.refresh(cx);
    }

    pub fn clear_error(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        cx.notify();
    }

    pub fn clear_notice(&mut self, cx: &mut Context<Self>) {
        self.notice = None;
        cx.notify();
    }
}

/// The worktrees of the repository at `top`, each with whether it is
/// finished; none while it has only its own folder.
fn load_worktrees(top: &Path, default_branch: Option<&str>) -> Vec<WorktreeRow> {
    let trees = git::worktrees(top).unwrap_or_default();
    if trees.len() < 2 {
        return Vec::new();
    }
    // Merged means in the default branch, or in what the main folder has
    // checked out (merged there and not pushed yet).
    let main_head = trees[0].head.clone();
    let bases: Vec<&str> = default_branch
        .into_iter()
        .chain(Some(main_head.as_str()).filter(|head| !head.is_empty()))
        .collect();
    let here = key(top);
    trees
        .into_iter()
        .enumerate()
        .map(|(ix, tree)| {
            let (main, current) = (ix == 0, key(&tree.path) == here);
            let finished = !main && !current && git::worktree_finished(top, &tree, &bases);
            WorktreeRow {
                tree,
                current,
                finished,
            }
        })
        .collect()
}

/// `root` relative to `top` with `/` separators, when it is strictly inside
/// it (compared as [`key`]s, so case does not matter where the file system
/// ignores it).
pub fn subdir_of(top: &Path, root: &Path) -> Option<String> {
    let (top_key, root_key) = (key(top), key(root));
    if root_key == top_key || !under_key(&top_key, root) {
        return None;
    }
    let depth = root.components().count() - top.components().count();
    let parts: Vec<String> = root
        .components()
        .rev()
        .take(depth)
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    Some(parts.into_iter().rev().collect::<Vec<_>>().join("/"))
}

/// Narrow the status to a folder (given as its [`key`]): the files in it
/// and, wherever they are, those the next commit depends on, since a
/// conflict blocks it and whatever is staged goes into it. Of a file outside
/// the folder only the staged half shows: the filter never offers to stage
/// or discard changes it claims to hide.
fn scope_to(files: &mut Vec<FileStatus>, under: &str) {
    files.retain(|f| f.conflict || f.staged() || under_key(under, &f.path));
    for file in files.iter_mut() {
        if !file.conflict && !under_key(under, &file.path) {
            file.worktree = '.';
        }
    }
}

fn staged_outside(files: &[FileStatus], root: &Path) -> usize {
    let under = key(root);
    files
        .iter()
        .filter(|f| f.staged() && !under_key(&under, &f.path))
        .count()
}

/// `path` is `dir` (given as its [`key`]) or inside it.
fn under_key(dir: &str, path: &Path) -> bool {
    let path = key(path);
    match path.strip_prefix(dir) {
        Some("") => true,
        Some(rest) => {
            rest.starts_with(std::path::MAIN_SEPARATOR) || dir.ends_with(std::path::MAIN_SEPARATOR)
        }
        None => false,
    }
}

/// The status by path key: each changed file's letter, the folders holding
/// changes (up to `top`), and what is ignored.
fn index(top: &Path, status: &Status) -> Index {
    let mut index = Index::default();
    for file in &status.files {
        index.letters.insert(key(&file.path), file.letter());
        let mut dir = file.path.parent();
        while let Some(d) = dir {
            if !d.starts_with(top) || !index.changed_dirs.insert(key(d)) {
                break;
            }
            dir = d.parent();
        }
    }
    index.ignored = status.ignored.iter().map(|p| key(p)).collect();
    index
}

/// `path` is in `ignored`, or in a folder (up to `top`) that is.
fn ignored_under(ignored: &HashSet<String>, top: Option<&Path>, path: &Path) -> bool {
    let mut at = Some(path);
    while let Some(p) = at {
        if ignored.contains(&key(p)) {
            return true;
        }
        if Some(p) == top {
            return false;
        }
        at = p.parent();
    }
    false
}

/// The paths git takes for `files`: a renamed file's old path too, so the
/// rename moves as one.
fn paths_of(files: Vec<FileStatus>) -> Vec<String> {
    files
        .into_iter()
        .flat_map(|f| [Some(f.rel), f.renamed_from])
        .flatten()
        .collect()
}

/// The graph's lanes through the working tree (when it has changes, as a
/// hollow dot above HEAD) and the commits; HEAD's dot is hollow too.
fn lay_out(status: &Status, commits: &[Commit]) -> (git_graph::Layout, Option<usize>) {
    let head = (status.branch.oid != "(initial)" && !status.branch.oid.is_empty())
        .then(|| status.branch.oid.clone());
    let uncommitted = (!status.files.is_empty() && head.is_some()).then_some(status.files.len());
    let head_parent: Vec<String> = head.iter().cloned().collect();
    let mut nodes = Vec::with_capacity(commits.len() + 1);
    if uncommitted.is_some() {
        nodes.push(git_graph::Node {
            hash: "*",
            parents: &head_parent,
            hollow: true,
            uncommitted: true,
        });
    }
    nodes.extend(commits.iter().map(|c| git_graph::Node {
        hash: &c.hash,
        parents: &c.parents,
        hollow: head.as_deref() == Some(&c.hash),
        uncommitted: false,
    }));
    (git_graph::layout(&nodes), uncommitted)
}

#[cfg(test)]
mod tests {
    use super::{ignored_under, index, key, scope_to, staged_outside, subdir_of, under_key};
    use crate::backend::git::{FileStatus, Status, parse_status};
    use std::{collections::HashSet, path::Path};

    #[test]
    fn a_folder_filter_keeps_what_the_next_commit_depends_on() {
        let raw = [
            "1 .M N... 100644 100644 100644 aaa bbb apps/a/edited",
            "1 M. N... 100644 100644 100644 aaa bbb apps/a/staged",
            "1 .M N... 100644 100644 100644 aaa bbb apps/b/edited",
            "1 M. N... 100644 100644 100644 aaa bbb apps/b/staged",
            "1 MM N... 100644 100644 100644 aaa bbb apps/b/both",
            "u UU N... 100644 100644 100644 100644 aaa bbb ccc apps/b/conflict",
            "? apps/b/untracked",
            "",
        ]
        .join("\0");
        let top = Path::new(if cfg!(windows) { r"C:\mono" } else { "/mono" });
        let mut files = parse_status(&raw, top).files;
        let root = top.join("apps").join("a");
        assert_eq!(staged_outside(&files, &root), 2);
        assert_eq!(staged_outside(&files, &top.join("apps").join("b")), 1);

        scope_to(&mut files, &key(&root));

        let mut shown: Vec<&str> = files.iter().map(|f| f.rel.as_str()).collect();
        shown.sort();
        assert_eq!(
            shown,
            [
                "apps/a/edited",
                "apps/a/staged",
                "apps/b/both",
                "apps/b/conflict",
                "apps/b/staged"
            ]
        );
        // Outside the folder, a file's unstaged changes stay hidden.
        let both = files.iter().find(|f| f.rel == "apps/b/both").unwrap();
        assert!(both.staged() && !both.changed());
        assert_eq!(both.letter(), 'M');
        let edited = files.iter().find(|f| f.rel == "apps/a/edited").unwrap();
        assert!(edited.changed());
    }

    #[test]
    fn subdir_is_the_root_inside_the_top() {
        let top = Path::new(if cfg!(windows) { r"C:\mono" } else { "/mono" });
        let apps = top.join("apps").join("assistant");
        assert_eq!(subdir_of(top, &apps).as_deref(), Some("apps/assistant"));
        assert_eq!(subdir_of(top, top), None);
        assert_eq!(subdir_of(top, top.parent().unwrap()), None);
        // A sibling that shares the top's name as a prefix is not inside it.
        assert_eq!(subdir_of(top, &top.with_file_name("monorepo")), None);
        let under = key(&apps);
        assert!(under_key(&under, &apps.join("src").join("a.rs")));
        assert!(under_key(&under, &apps));
        assert!(!under_key(
            &under,
            &top.join("apps").join("assistant2").join("x")
        ));
        assert!(!under_key(&under, &top.join("dotfiles").join("x")));
    }

    #[test]
    fn keys_ignore_case_and_separators_on_windows() {
        if cfg!(windows) {
            assert_eq!(
                key(Path::new(r"C:\Repo\Src\")),
                key(Path::new("c:/repo/src"))
            );
        }
    }

    #[test]
    fn index_keys_files_folders_and_ignored() {
        let top = Path::new(if cfg!(windows) { r"C:\repo" } else { "/repo" });
        let file = FileStatus {
            path: top.join("src").join("a.rs"),
            rel: "src/a.rs".into(),
            index: '.',
            worktree: 'M',
            renamed_from: None,
            conflict: false,
        };
        let status = Status {
            files: vec![file],
            ignored: HashSet::from([top.join("target")]),
            ..Status::default()
        };
        let index = index(top, &status);
        assert_eq!(
            index.letters.get(&key(&top.join("src").join("a.rs"))),
            Some(&'M')
        );
        assert!(
            index.changed_dirs.contains(&key(&top.join("src")))
                && index.changed_dirs.contains(&key(top))
        );
        assert!(!index.changed_dirs.contains(&key(top.parent().unwrap())));
        assert!(ignored_under(
            &index.ignored,
            Some(top),
            &top.join("target").join("debug").join("x.o")
        ));
        assert!(!ignored_under(
            &index.ignored,
            Some(top),
            &top.join("src").join("a.rs")
        ));
    }
}
