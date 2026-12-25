//! The work den does off the UI thread: search, git, watching the disk,
//! running extensions, downloads. What a folder needs done where it is
//! (git, search, watching, its shells) lives in den-core, which den-server
//! runs on a server too.

pub mod ai;
pub mod audio;
pub mod avatars;
pub mod commit_ai;
pub mod dev_server;
pub mod extensions;
pub mod format;
pub mod http;
pub mod pdf;

pub use den_core::{agent, fs, git, process, remote, scope, search, watch, wsl};

use std::path::{Path, PathBuf};

/// `name` in `dir`, or in a folder up to `depth` levels below it.
pub fn find_file(dir: &Path, name: &str, depth: u32) -> Option<PathBuf> {
    let candidate = dir.join(name);
    if candidate.is_file() {
        return Some(candidate);
    }
    if depth == 0 {
        return None;
    }
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.path().is_dir())
        .find_map(|e| find_file(&e.path(), name, depth - 1))
}
