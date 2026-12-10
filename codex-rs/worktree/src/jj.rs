//! Creates and removes managed checkouts as colocated Jujutsu workspaces.
//!
//! A colocated workspace also registers a linked Git worktree, so listing,
//! thread ownership, and ignored-file checks keep using the Git metadata.
//! Only creation and removal go through `jj`, so that jj tracks the workspace.
//!
//! Workspaces are identified by their root path rather than their name, so a
//! name chosen elsewhere never causes another workspace to be forgotten.
//!
//! Commands select the repository explicitly, remove inherited Git selectors,
//! and disable filesystem monitoring, matching the Git command isolation.

use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use codex_protocol::shell_environment::scrub_non_inheritable_env_vars;

use crate::git::git_path_from_bytes;
use crate::git::remove_git_selectors;

const JJ_DIRECTORY: &str = ".jj";

/// The first release whose `jj workspace add` accepts `--colocate`.
const MINIMUM_COLOCATED_WORKSPACE_VERSION: &str = "0.46.0";

/// Whether `root` is the root of a Jujutsu workspace.
pub(crate) fn is_workspace(root: &Path) -> bool {
    fs::symlink_metadata(root.join(JJ_DIRECTORY)).is_ok_and(|metadata| metadata.is_dir())
}

/// Whether a path reported relative to a workspace root lies in its `.jj` directory.
pub(crate) fn is_metadata_path(relative: &[u8]) -> bool {
    relative
        .strip_prefix(JJ_DIRECTORY.as_bytes())
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
}

/// Adds a colocated workspace at `root` whose working-copy commit sits on `head_sha`.
///
/// The workspace is named `preferred_name`, or that name with a numeric suffix
/// when another workspace of the repository already uses it.
pub(crate) fn add_workspace(
    source_root: &Path,
    root: &Path,
    preferred_name: &str,
    head_sha: &str,
) -> Result<()> {
    let taken = workspaces(source_root)?
        .into_iter()
        .map(|(name, _)| name)
        .collect::<Vec<_>>();
    let name = first_unused_name(&taken, preferred_name);
    jj_output(
        source_root,
        [
            OsStr::new("workspace"),
            OsStr::new("add"),
            OsStr::new("--colocate"),
            OsStr::new("--name"),
            OsStr::new(&name),
            OsStr::new("--revision"),
            OsStr::new(head_sha),
            root.as_os_str(),
        ],
    )
    .map_err(|error| {
        if error.to_string().contains("'--colocate'") {
            error.context(format!(
                "managed worktrees in Jujutsu repositories require jj \
                 {MINIMUM_COLOCATED_WORKSPACE_VERSION} or newer"
            ))
        } else {
            error
        }
    })
    .map(|_| ())
}

/// Records the workspace's files in its working-copy commit, including files
/// that auto-tracking or the size limit would otherwise leave untracked.
pub(crate) fn snapshot(root: &Path) -> Result<()> {
    jj_output(
        root,
        [
            "--config",
            "snapshot.auto-track=\"all()\"",
            "--config",
            "snapshot.max-new-file-size=0",
            "util",
            "snapshot",
        ],
    )
    .map(|_| ())
}

/// Stops tracking the workspace rooted at `root`; jj also removes its linked Git
/// worktree registration. Returns whether such a workspace was registered.
pub(crate) fn forget_workspace_at(source_root: &Path, root: &Path) -> Result<bool> {
    let Some(name) = workspace_name(source_root, root)? else {
        return Ok(false);
    };
    jj_output(
        source_root,
        [
            OsStr::new("workspace"),
            OsStr::new("forget"),
            OsStr::new(&name),
        ],
    )?;
    Ok(true)
}

/// Finds the name of the workspace rooted at `root`, if it is registered.
fn workspace_name(source_root: &Path, root: &Path) -> Result<Option<String>> {
    let root = dunce::canonicalize(root)
        .with_context(|| format!("cannot resolve workspace {}", root.display()))?;
    Ok(workspaces(source_root)?
        .into_iter()
        .find(|(_, workspace_root)| {
            dunce::canonicalize(workspace_root).is_ok_and(|resolved| resolved == root)
        })
        .map(|(name, _)| name))
}

/// Lists the repository's workspaces as names and roots.
fn workspaces(source_root: &Path) -> Result<Vec<(String, PathBuf)>> {
    let output = jj_output(
        source_root,
        [
            "workspace",
            "list",
            "--template",
            r#"name ++ "\0" ++ root ++ "\0""#,
        ],
    )?;
    let fields = output
        .stdout
        .strip_suffix(b"\0")
        .unwrap_or(&output.stdout)
        .split(|byte| *byte == b'\0')
        .collect::<Vec<_>>();
    fields
        .chunks(2)
        .map(|entry| {
            let [name, root] = entry else {
                bail!("jj returned an incomplete workspace list");
            };
            let name = std::str::from_utf8(name)
                .context("jj workspace name is not valid UTF-8")?
                .to_owned();
            Ok((name, git_path_from_bytes(root)?))
        })
        .collect()
}

fn first_unused_name(taken: &[String], preferred: &str) -> String {
    let mut candidate = preferred.to_owned();
    let mut suffix = 2_u32;
    while taken.contains(&candidate) {
        candidate = format!("{preferred}-{suffix}");
        suffix += 1;
    }
    candidate
}

fn jj_output(cwd: &Path, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Result<Output> {
    let mut command = Command::new("jj");
    remove_git_selectors(&mut command);
    command
        .current_dir(cwd)
        .arg("--repository")
        .arg(cwd)
        .args(["--color=never", "--no-pager"])
        .args(["--config", "fsmonitor.backend=\"none\""])
        .env("GIT_TERMINAL_PROMPT", "0");
    scrub_non_inheritable_env_vars(&mut command);
    let output = command
        .args(args)
        .output()
        .context("this repository uses Jujutsu, but `jj` could not be started")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("jj command failed: {}", stderr.trim());
    }
    Ok(output)
}

#[cfg(test)]
#[path = "jj_tests.rs"]
mod tests;
