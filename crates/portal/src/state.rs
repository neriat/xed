//! Async git queries for the Portal sidebar. The data model lives in
//! `portal_data`, shared with the `xd portal` CLI.

pub use portal_data::*;
use std::path::Path;

/// Runs git through Zed's process helper, which on macOS uses `posix_spawn`.
/// (`std::process::Command` can fork in a multithreaded process and deadlock
/// before `exec`.)
async fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = util::command::new_command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(util::command::Stdio::null())
        .output()
        .await
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

async fn branch_and_dirty(dir: &Path) -> Option<(Option<String>, bool)> {
    let status = git(dir, &STATUS_ARGS).await?;
    Some(parse_status(&status))
}

/// Queries git for a project path.
/// Dirty status of linked worktrees is only computed when `worktree_status`.
pub async fn query_git(dir: &Path, worktree_status: bool) -> GitInfo {
    let Some((branch, dirty)) = branch_and_dirty(dir).await else {
        return GitInfo::default();
    };
    let canonical = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let listed = git(dir, &["worktree", "list", "--porcelain"])
        .await
        .map(|text| parse_worktree_list(&text))
        .unwrap_or_default();
    let mut worktrees = Vec::new();
    for (path, branch) in listed {
        let resolved = path.canonicalize().unwrap_or_else(|_| path.clone());
        if resolved == canonical {
            continue;
        }
        let dirty = worktree_status
            && path.exists()
            && branch_and_dirty(&path)
                .await
                .is_some_and(|(_, dirty)| dirty);
        worktrees.push(WorktreeInfo {
            path,
            branch,
            dirty,
        });
    }
    GitInfo {
        is_repo: true,
        branch,
        dirty,
        worktrees,
    }
}

