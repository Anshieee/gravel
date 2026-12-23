//! Workspace operations: safe git, bounded file browsing, and explicit
//! interactive-user terminal execution.
//!
//! Safety model:
//! - Git is invoked directly with terminal prompts disabled. Explicit
//!   commits and pushes honor the repository's hooks. Pushes can use the
//!   configured credentials. Snapshot and read operations disable hooks.
//! - File listing/reading lexically normalises the requested path, then
//!   canonicalises it and requires the result to stay inside the
//!   canonicalised workspace root, so `..` traversal and symlinks escaping
//!   the root are rejected. Symlinks that resolve inside the root are
//!   allowed. Reads reject non-regular, binary, non-UTF-8, and oversized
//!   files.
//! - [`terminal`] runs a user-supplied command through the platform shell.
//!   It must only be called for commands a user explicitly entered in an
//!   interactive terminal; never invoke it automatically. Execution is
//!   bounded by a timeout and per-stream output caps, stdin is closed, and
//!   on timeout the whole process group is killed (Unix).
//!
//! Limitations: output past a cap is drained and discarded (the result is
//! flagged as truncated); partial output is not returned on timeout;
//! `diff` falls back to `--cached` when HEAD does not exist yet and never
//! shows untracked files; non-UTF-8 *directory entry names* are lossy.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
use std::process::ExitStatus;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;

/// Maximum size of a file returned by [`read`].
pub const MAX_READ_BYTES: u64 = 1_048_576;
/// Maximum bytes captured per stream (stdout/stderr) for git commands.
pub const MAX_GIT_OUTPUT_BYTES: usize = 1_048_576;
/// Maximum bytes captured per stream for [`terminal`] commands.
pub const MAX_TERMINAL_OUTPUT_BYTES: usize = 262_144;
/// Maximum number of entries returned by [`list`].
pub const MAX_LIST_ENTRIES: usize = 10_000;
/// Default timeout for [`terminal`]; see [`terminal_with_timeout`].
pub const DEFAULT_TERMINAL_TIMEOUT: Duration = Duration::from_secs(60);

const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const PUSH_TIMEOUT: Duration = Duration::from_secs(120);

/// One entry in a directory listing. `path` is relative to the workspace
/// root, using `/` separators.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    pub path: String,
    pub directory: bool,
}

// ---------------------------------------------------------------------------
// Git operations
// ---------------------------------------------------------------------------

/// Short git status (`--porcelain=v1 --branch`) for the repository at `cwd`.
pub async fn status(cwd: &Path) -> Result<String> {
    let out = run_git_text(
        cwd,
        "git status",
        &[
            "status".to_string(),
            "--porcelain=v1".to_string(),
            "--branch".to_string(),
        ],
        GIT_TIMEOUT,
    )
    .await?;
    Ok(finish_text(out))
}

/// Uncommitted changes versus HEAD (staged plus unstaged). Falls back to
/// staged changes (`--cached`) when HEAD does not exist yet.
pub async fn diff(cwd: &Path) -> Result<String> {
    diff_opts(cwd, false).await
}

/// [`diff`] with optional whitespace-insensitive comparison
/// (`git diff -w`, the settings page's ignore-whitespace preference).
pub async fn diff_opts(cwd: &Path, ignore_whitespace: bool) -> Result<String> {
    let mut head_args = vec![
        "diff".to_string(),
        "--no-ext-diff".to_string(),
        "--no-textconv".to_string(),
    ];
    if ignore_whitespace {
        head_args.push("-w".to_string());
    }
    head_args.push("HEAD".to_string());
    match run_git_text(cwd, "git diff", &head_args, GIT_TIMEOUT).await {
        Ok(out) => Ok(finish_text(out)),
        Err(head_err) => {
            let mut cached_args = vec![
                "diff".to_string(),
                "--no-ext-diff".to_string(),
                "--no-textconv".to_string(),
            ];
            if ignore_whitespace {
                cached_args.push("-w".to_string());
            }
            cached_args.push("--cached".to_string());
            match run_git_text(cwd, "git diff --cached", &cached_args, GIT_TIMEOUT).await {
                Ok(out) => Ok(finish_text(out)),
                Err(_) => Err(head_err),
            }
        }
    }
}

/// Stage a single path (`git add -- <path>`). `path` is relative to `cwd`.
/// Take a path back out of the index, the way T3's unstage does. The path is
/// validated exactly as staging's is, because both end up in a git argv.
pub async fn unstage(cwd: &Path, path: &str) -> Result<String> {
    validate_stage_path(path)?;
    let out = run_git_text(
        cwd,
        "git restore --staged",
        &[
            "restore".to_string(),
            "--staged".to_string(),
            "--".to_string(),
            path.to_string(),
        ],
        GIT_TIMEOUT,
    )
    .await?;
    let text = out.stdout.trim();
    if text.is_empty() {
        Ok(format!("unstaged: {path}"))
    } else {
        Ok(finish_text(out))
    }
}

/// Switch the working tree to an existing branch.
pub async fn switch_branch(cwd: &Path, branch: &str) -> Result<String> {
    let branch = branch.trim();
    if branch.is_empty()
        || branch.len() > 255
        || branch.contains('\0')
        || branch.starts_with('-')
        || branch.chars().any(char::is_whitespace)
    {
        bail!("Enter a branch name to switch to (1 to 255 bytes, no spaces, no leading dash).");
    }
    let out = run_git_text(
        cwd,
        "git switch",
        &["switch".to_string(), branch.to_string()],
        GIT_TIMEOUT,
    )
    .await?;
    let text = out.stdout.trim();
    if text.is_empty() {
        Ok(format!("switched to {branch}"))
    } else {
        Ok(finish_text(out))
    }
}

/// The repository's local branch names, one per line, for the branch picker.
pub async fn branches(cwd: &Path) -> Result<String> {
    let out = run_git_text(
        cwd,
        "git branch",
        &[
            "branch".to_string(),
            "--format=%(refname:short)".to_string(),
        ],
        GIT_TIMEOUT,
    )
    .await?;
    Ok(finish_text(out))
}

pub async fn stage(cwd: &Path, path: &str) -> Result<String> {
    validate_stage_path(path)?;
    let out = run_git_text(
        cwd,
        "git add",
        &["add".to_string(), "--".to_string(), path.to_string()],
        GIT_TIMEOUT,
    )
    .await?;
    let text = out.stdout.trim();
    if text.is_empty() {
        Ok(format!("staged: {path}"))
    } else {
        Ok(finish_text(out))
    }
}

/// Commit the currently staged changes with `message`. Fails when nothing
/// is staged. Never uses `-a`, so unstaged changes are left alone.
pub async fn commit(cwd: &Path, message: &str) -> Result<String> {
    if message.contains('\0') {
        bail!("commit message contains a NUL byte");
    }
    let message = message.trim();
    if message.is_empty() {
        bail!("commit message must not be empty");
    }
    let out = run_git_text(
        cwd,
        "git commit",
        &["commit".to_string(), format!("--message={message}")],
        GIT_TIMEOUT,
    )
    .await?;
    let text = out.stdout.trim();
    if text.is_empty() {
        Ok("committed staged changes".to_string())
    } else {
        Ok(finish_text(out))
    }
}

/// Push the current branch to its configured upstream. The first push
/// sets its upstream on `origin` or the repository's only remote.
/// No force flags are ever used. The returned text combines git's
/// stdout and stderr (push progress is reported on stderr).
pub async fn push(cwd: &Path) -> Result<String> {
    let branch = current_branch(cwd).await?;
    if branch.is_empty() || branch == "HEAD" {
        bail!("Check out a local branch before pushing");
    }
    let upstream = run_git_text(
        cwd,
        "git upstream",
        &[
            "for-each-ref".into(),
            "--format=%(upstream)".into(),
            format!("refs/heads/{branch}"),
        ],
        GIT_TIMEOUT,
    )
    .await?
    .stdout;
    let args = if upstream.trim().is_empty() {
        let remotes = run_git_text(cwd, "git remote", &["remote".into()], GIT_TIMEOUT)
            .await?
            .stdout;
        let remotes: Vec<_> = remotes.lines().collect();
        let remote = match remotes.as_slice() {
            [remote] => *remote,
            remotes if remotes.contains(&"origin") => "origin",
            _ => bail!("Configure an upstream or an origin remote before pushing"),
        };
        vec![
            "push".into(),
            "--set-upstream".into(),
            "--".into(),
            remote.into(),
            format!("HEAD:refs/heads/{branch}"),
        ]
    } else {
        vec!["push".into()]
    };
    let out = run_git_text(cwd, "git push", &args, PUSH_TIMEOUT).await?;
    let mut parts: Vec<&str> = Vec::new();
    let stdout = out.stdout.trim();
    let stderr = out.stderr.trim();
    if !stdout.is_empty() {
        parts.push(stdout);
    }
    if !stderr.is_empty() {
        parts.push(stderr);
    }
    if parts.is_empty() {
        Ok(with_truncation_marker(String::new(), out.truncated))
    } else {
        Ok(with_truncation_marker(parts.join("\n"), out.truncated))
    }
}

/// Create a linked worktree at `destination`. If `branch` already exists it
/// is checked out; otherwise a new branch with that name is created.
pub async fn worktree(
    cwd: &Path,
    destination: &Path,
    branch: &str,
    base: Option<&str>,
) -> Result<()> {
    validate_branch_name(branch)?;
    if destination.as_os_str().is_empty() {
        bail!("worktree destination must not be empty");
    }
    ensure_dir(cwd).await?;
    let destination = destination.to_string_lossy().into_owned();

    let exists = {
        let raw = run_git_raw(
            cwd,
            "git rev-parse",
            &[
                "rev-parse".to_string(),
                "--verify".to_string(),
                "--quiet".to_string(),
                format!("refs/heads/{branch}"),
            ],
            GIT_TIMEOUT,
        )
        .await?;
        raw.status.success()
    };

    let args = if exists {
        vec![
            "worktree".to_string(),
            "add".to_string(),
            "--".to_string(),
            destination,
            branch.to_string(),
        ]
    } else {
        let mut args = vec![
            "worktree".to_string(),
            "add".to_string(),
            "-b".to_string(),
            branch.to_string(),
            "--".to_string(),
            destination,
        ];
        if let Some(base) = base.map(str::trim).filter(|base| !base.is_empty()) {
            args.push(base.to_string());
        }
        args
    };
    run_git_text(cwd, "git worktree add", &args, GIT_TIMEOUT).await?;
    Ok(())
}

/// Drop registrations for worktrees whose directory is gone, so a managed
/// path can be laid out again at the same place (git refuses to add a
/// worktree at a path it still has registered).
pub async fn prune_worktrees(root: &Path) -> Result<()> {
    run_git_text(
        root,
        "git worktree prune",
        &["worktree".to_string(), "prune".to_string()],
        GIT_TIMEOUT,
    )
    .await?;
    Ok(())
}

/// The branch a linked worktree of `project_root` has checked out at `path`,
/// as `git worktree list` reports it. `None` when the path is not a linked
/// worktree of that repository - the check upstream makes before it treats a
/// worktree path as one of its own.
pub async fn linked_worktree_branch(project_root: &Path, path: &Path) -> Option<String> {
    let out = run_git_text(
        project_root,
        "git worktree list",
        &[
            "worktree".to_string(),
            "list".to_string(),
            "--porcelain".to_string(),
        ],
        GIT_TIMEOUT,
    )
    .await
    .ok()?;
    let mut current: Option<&str> = None;
    for line in out.stdout.lines() {
        if let Some(listed) = line.strip_prefix("worktree ") {
            current = Some(listed.trim());
        } else if let Some(branch) = line.strip_prefix("branch refs/heads/") {
            if current.map(Path::new) == Some(path) {
                return Some(branch.trim().to_string());
            }
        }
    }
    None
}

/// Recent commit subjects, newest first (`git log --oneline`).
pub async fn log(cwd: &Path, limit: usize) -> Result<String> {
    if limit == 0 || limit > 1_000 {
        bail!("log limit must be between 1 and 1000, got {limit}");
    }
    let out = run_git_text(
        cwd,
        "git log",
        &[
            "log".to_string(),
            "--oneline".to_string(),
            format!("--max-count={limit}"),
        ],
        GIT_TIMEOUT,
    )
    .await?;
    Ok(finish_text(out))
}

/// Name of the currently checked-out branch. Errors on a detached HEAD.
pub async fn current_branch(cwd: &Path) -> Result<String> {
    let out = run_git_text(
        cwd,
        "git branch",
        &["branch".to_string(), "--show-current".to_string()],
        GIT_TIMEOUT,
    )
    .await?;
    let branch = out.stdout.trim().to_string();
    if branch.is_empty() {
        bail!("not on a branch (detached HEAD)");
    }
    Ok(branch)
}

/// Structured status for the upstream `vcs.refreshStatus` projection.
pub(crate) struct StatusDetail {
    pub is_repo: bool,
    pub ref_name: Option<String>,
    pub has_primary_remote: bool,
    pub is_default_ref: bool,
    pub files: Vec<(String, u64, u64)>,
    pub insertions: u64,
    pub deletions: u64,
    pub has_upstream: bool,
    pub ahead: u64,
    pub behind: u64,
}

/// Current HEAD commit sha (`git rev-parse HEAD`).
pub(crate) async fn head_sha(cwd: &Path) -> Result<String> {
    let out = run_git_text(
        cwd,
        "git rev-parse",
        &["rev-parse".to_string(), "HEAD".to_string()],
        GIT_TIMEOUT,
    )
    .await?;
    let sha = out.stdout.trim().to_string();
    anyhow::ensure!(!sha.is_empty(), "could not resolve HEAD");
    Ok(sha)
}

/// Configured upstream ref of a local branch (`%(upstream)`), if any.
pub(crate) async fn branch_upstream(cwd: &Path, branch: &str) -> Result<Option<String>> {
    let out = run_git_text(
        cwd,
        "git upstream",
        &[
            "for-each-ref".to_string(),
            "--format=%(upstream)".to_string(),
            format!("refs/heads/{branch}"),
        ],
        GIT_TIMEOUT,
    )
    .await?;
    let upstream = out.stdout.trim().to_string();
    Ok((!upstream.is_empty()).then_some(upstream))
}

/// Stable textual snapshot of the repository's refs (name + object id +
/// symref target), or `None` outside a repository. `vcs.refreshStatus`
/// hashes this into its `refsDigest` (sha256, first 32 hex chars),
/// upstream-style: clients compare digests for change, never parse them.
pub(crate) async fn refs_snapshot(cwd: &Path) -> Option<String> {
    run_git_text(
        cwd,
        "git for-each-ref",
        &[
            "for-each-ref".to_string(),
            "--format=%(refname) %(objectname) %(symref)".to_string(),
            "refs/heads".to_string(),
            "refs/remotes".to_string(),
            "refs/tags".to_string(),
        ],
        GIT_TIMEOUT,
    )
    .await
    .ok()
    .map(|out| out.stdout)
}

pub(crate) async fn status_detail(cwd: &Path) -> Result<StatusDetail> {
    let inside = run_git_text(
        cwd,
        "git rev-parse",
        &["rev-parse".to_string(), "--is-inside-work-tree".to_string()],
        GIT_TIMEOUT,
    )
    .await;
    if inside.is_err() {
        return Ok(StatusDetail {
            is_repo: false,
            ref_name: None,
            has_primary_remote: false,
            is_default_ref: false,
            files: Vec::new(),
            insertions: 0,
            deletions: 0,
            has_upstream: false,
            ahead: 0,
            behind: 0,
        });
    }
    let porcelain = status(cwd).await?;
    let mut ref_name: Option<String> = None;
    let mut has_upstream = false;
    let mut ahead = 0u64;
    let mut behind = 0u64;
    let mut paths: Vec<String> = Vec::new();
    for line in porcelain.lines() {
        if let Some(header) = line.strip_prefix("## ") {
            let header = header.strip_prefix("No commits yet on ").unwrap_or(header);
            let head = header.split(' ').next().unwrap_or_default();
            let branch = head.split("...").next().unwrap_or_default();
            if !branch.is_empty() && branch != "HEAD" {
                ref_name = Some(branch.to_string());
            }
            has_upstream = head.contains("...");
            if let Some(bracket) = header.split('[').nth(1) {
                for part in bracket.trim_end_matches(']').split(',') {
                    let part = part.trim();
                    if let Some(value) = part.strip_prefix("ahead ") {
                        ahead = value.trim().parse().unwrap_or(0);
                    } else if let Some(value) = part.strip_prefix("behind ") {
                        behind = value.trim().parse().unwrap_or(0);
                    }
                }
            }
        } else if line.len() > 3 {
            let path = &line[3..];
            let path = path.rsplit(" -> ").next().unwrap_or(path);
            paths.push(path.to_string());
        }
    }
    // Per-file insertions/deletions from numstat (binary files count 0).
    let mut counts: std::collections::HashMap<String, (u64, u64)> = Default::default();
    if let Ok(out) = run_git_text(
        cwd,
        "git diff numstat",
        &[
            "diff".to_string(),
            "--numstat".to_string(),
            "--no-ext-diff".to_string(),
            "--no-textconv".to_string(),
            "HEAD".to_string(),
        ],
        GIT_TIMEOUT,
    )
    .await
    {
        for line in out.stdout.lines() {
            let mut fields = line.split('\t');
            let (Some(ins), Some(del), Some(path)) = (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            counts.insert(
                path.to_string(),
                (
                    ins.parse().unwrap_or(0),
                    del.parse().unwrap_or(0),
                ),
            );
        }
    }
    let insertions: u64 = counts.values().map(|(i, _)| *i).sum();
    let deletions: u64 = counts.values().map(|(_, d)| *d).sum();
    let files: Vec<(String, u64, u64)> = paths
        .iter()
        .map(|path| {
            let (ins, del) = counts.get(path).copied().unwrap_or((0, 0));
            (path.clone(), ins, del)
        })
        .collect();
    let remotes = run_git_text(cwd, "git remote", &["remote".to_string()], GIT_TIMEOUT)
        .await
        .map(|out| out.stdout)
        .unwrap_or_default();
    let has_primary_remote = !remotes.trim().is_empty();
    let is_default_ref = match (&ref_name, default_branch(cwd).await) {
        (Some(branch), Some(default)) => branch == &default,
        _ => false,
    };
    Ok(StatusDetail {
        is_repo: true,
        ref_name,
        has_primary_remote,
        is_default_ref,
        files,
        insertions,
        deletions,
        has_upstream,
        ahead,
        behind,
    })
}

pub(crate) async fn default_branch(cwd: &Path) -> Option<String> {
    if let Ok(out) = run_git_text(
        cwd,
        "git symbolic-ref",
        &[
            "symbolic-ref".to_string(),
            "--short".to_string(),
            "refs/remotes/origin/HEAD".to_string(),
        ],
        GIT_TIMEOUT,
    )
    .await
    {
        let short = out.stdout.trim().trim_start_matches("origin/").to_string();
        if !short.is_empty() {
            return Some(short);
        }
    }
    // Local-only checkouts have no origin/HEAD; use the conventional trunk.
    for candidate in ["main", "master"] {
        if run_git_text(
            cwd,
            "git rev-parse",
            &[
                "rev-parse".to_string(),
                "--verify".to_string(),
                "--quiet".to_string(),
                format!("refs/heads/{candidate}"),
            ],
            GIT_TIMEOUT,
        )
        .await
        .is_ok()
        {
            return Some(candidate.to_string());
        }
    }
    None
}

/// One branch/ref row for the upstream `vcs.listRefs` projection.
pub(crate) struct RefInfo {
    pub name: String,
    pub is_remote: bool,
    pub remote_name: Option<String>,
    pub current: bool,
    pub is_default: bool,
    pub worktree_path: Option<String>,
}

/// Whether `cwd` is the checkout root itself rather than a subdirectory of it.
/// Upstream compares physical paths so project aliases resolve first.
pub(crate) async fn is_at_repository_root(cwd: &Path) -> Option<bool> {
    let out = run_git_text(
        cwd,
        "git rev-parse",
        &[
            "rev-parse".to_string(),
            "--show-toplevel".to_string(),
        ],
        GIT_TIMEOUT,
    )
    .await
    .ok()?;
    let top = Path::new(out.stdout.trim());
    let physical_cwd = std::fs::canonicalize(cwd).ok()?;
    let physical_top = std::fs::canonicalize(top).ok()?;
    Some(physical_cwd == physical_top)
}

pub(crate) async fn list_refs(cwd: &Path, include_remote: bool) -> Result<Vec<RefInfo>> {
    let mut patterns = vec!["refs/heads".to_string()];
    if include_remote {
        patterns.push("refs/remotes".to_string());
    }
    let mut args = vec![
        "for-each-ref".to_string(),
        "--format=%(refname)".to_string(),
    ];
    args.extend(patterns);
    let out = run_git_text(cwd, "git for-each-ref", &args, GIT_TIMEOUT).await?;
    let current = run_git_text(
        cwd,
        "git branch",
        &["branch".to_string(), "--show-current".to_string()],
        GIT_TIMEOUT,
    )
    .await
    .map(|out| out.stdout.trim().to_string())
    .unwrap_or_default();
    let default = default_branch(cwd).await;
    // Worktree map: branch short name -> worktree path.
    let mut worktrees: std::collections::HashMap<String, String> = Default::default();
    if let Ok(wt) = run_git_text(
        cwd,
        "git worktree list",
        &["worktree".to_string(), "list".to_string(), "--porcelain".to_string()],
        GIT_TIMEOUT,
    )
    .await
    {
        let mut path: Option<String> = None;
        for line in wt.stdout.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                path = Some(p.to_string());
            } else if let Some(branch_ref) = line.strip_prefix("branch refs/heads/") {
                if let Some(p) = &path {
                    worktrees.insert(branch_ref.to_string(), p.clone());
                }
            }
        }
    }
    let mut refs = Vec::new();
    for line in out.stdout.lines() {
        let full = line.trim();
        if let Some(local) = full.strip_prefix("refs/heads/") {
            refs.push(RefInfo {
                is_default: default.as_deref() == Some(local),
                name: local.to_string(),
                is_remote: false,
                remote_name: None,
                current: local == current,
                worktree_path: worktrees.get(local).cloned(),
            });
        } else if let Some(remote) = full.strip_prefix("refs/remotes/") {
            // Skip symbolic remote HEAD pointers (origin/HEAD).
            if remote.ends_with("/HEAD") {
                continue;
            }
            let (remote_name, short) = match remote.split_once('/') {
                Some((r, s)) => (r.to_string(), s.to_string()),
                None => continue,
            };
            refs.push(RefInfo {
                name: short,
                is_remote: true,
                remote_name: Some(remote_name),
                current: false,
                is_default: false,
                worktree_path: None,
            });
        }
    }
    refs.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.is_remote.cmp(&b.is_remote)));
    Ok(refs)
}

/// Outcome of `git pull --ff-only` on the current branch.
pub(crate) struct PullOutcome {
    pub status: &'static str,
    pub ref_name: String,
    pub upstream_ref: Option<String>,
}

pub(crate) async fn pull(cwd: &Path) -> Result<PullOutcome> {
    let branch = current_branch(cwd).await?;
    let upstream = run_git_text(
        cwd,
        "git upstream",
        &[
            "for-each-ref".into(),
            "--format=%(upstream:short)".into(),
            format!("refs/heads/{branch}"),
        ],
        GIT_TIMEOUT,
    )
    .await?
    .stdout
    .trim()
    .to_string();
    let upstream_ref = if !upstream.is_empty() {
        Some(upstream)
    } else {
        // `@{upstream}` needs the tracking ref, which `git pull` would fetch later (an
        // unborn branch's first pull, or a deleted/pruned ref). Fall back to the
        // configured branch upstream, as upstream does.
        let remote = run_git_text(
            cwd,
            "git config",
            &[
                "config".into(),
                "--get".into(),
                format!("branch.{branch}.remote"),
            ],
            GIT_TIMEOUT,
        )
        .await
        .ok()
        .map(|out| out.stdout.trim().to_string())
        .filter(|remote| !remote.is_empty());
        let merge = run_git_text(
            cwd,
            "git config",
            &[
                "config".into(),
                "--get".into(),
                format!("branch.{branch}.merge"),
            ],
            GIT_TIMEOUT,
        )
        .await
        .ok()
        .map(|out| out.stdout.trim().to_string())
        .filter(|merge| !merge.is_empty());
        match (remote, merge) {
            (Some(remote), Some(merge)) => {
                let merge_branch = merge.strip_prefix("refs/heads/").unwrap_or(&merge);
                Some(if remote == "." {
                    merge_branch.to_string()
                } else {
                    format!("{remote}/{merge_branch}")
                })
            }
            _ => None,
        }
    };
    let Some(upstream_ref) = upstream_ref else {
        bail!("Current branch has no upstream configured. Push with upstream first.");
    };
    let before = run_git_text(
        cwd,
        "git rev-parse",
        &["rev-parse".to_string(), "HEAD".to_string()],
        GIT_TIMEOUT,
    )
    .await
    .ok()
    .map(|out| out.stdout.trim().to_string())
    .filter(|sha| !sha.is_empty());
    // A fast-forward's diffstat can exceed the output cap, which must not fail a pull
    // git already applied, so status comes from HEAD movement instead of stdout.
    let _ = run_git_text(
        cwd,
        "git pull",
        &["pull".to_string(), "--ff-only".to_string()],
        GIT_TIMEOUT,
    )
    .await?;
    let after = run_git_text(
        cwd,
        "git rev-parse",
        &["rev-parse".to_string(), "HEAD".to_string()],
        GIT_TIMEOUT,
    )
    .await
    .ok()
    .map(|out| out.stdout.trim().to_string())
    .filter(|sha| !sha.is_empty());
    let status = match (&before, &after) {
        (Some(before), Some(after)) if before == after => "skipped_up_to_date",
        _ => "pulled",
    };
    Ok(PullOutcome {
        status,
        ref_name: branch,
        upstream_ref: Some(upstream_ref),
    })
}

pub(crate) async fn create_ref(cwd: &Path, name: &str, switch: bool) -> Result<()> {
    run_git_text(
        cwd,
        "git branch",
        &["branch".to_string(), name.to_string()],
        GIT_TIMEOUT,
    )
    .await?;
    if switch {
        run_git_text(
            cwd,
            "git checkout",
            &["checkout".to_string(), name.to_string()],
            GIT_TIMEOUT,
        )
        .await?;
    }
    Ok(())
}

pub(crate) async fn switch_ref(cwd: &Path, name: &str) -> Result<Option<String>> {
    run_git_text(
        cwd,
        "git checkout",
        &["checkout".to_string(), name.to_string()],
        GIT_TIMEOUT,
    )
    .await?;
    let current = run_git_text(
        cwd,
        "git branch",
        &["branch".to_string(), "--show-current".to_string()],
        GIT_TIMEOUT,
    )
    .await?
    .stdout
    .trim()
    .to_string();
    Ok((!current.is_empty()).then_some(current))
}

pub(crate) async fn init_repo(cwd: &Path) -> Result<()> {
    tokio::fs::create_dir_all(cwd)
        .await
        .context("creating repository directory")?;
    run_git_text(
        cwd,
        "git init",
        &["init".to_string(), "--quiet".to_string()],
        GIT_TIMEOUT,
    )
    .await?;
    Ok(())
}

/// Fetch and prune every configured remote (the `refresh` option on
/// `vcs.listRefs`). Network failures surface as git errors.
pub(crate) async fn fetch_all(cwd: &Path) -> Result<()> {
    run_git_text(
        cwd,
        "git fetch",
        &[
            "fetch".to_string(),
            "--all".to_string(),
            "--prune".to_string(),
        ],
        Duration::from_secs(60),
    )
    .await?;
    Ok(())
}

pub(crate) async fn remove_worktree(cwd: &Path, path: &str, force: bool) -> Result<()> {
    let mut args = vec!["worktree".to_string(), "remove".to_string()];
    if force {
        args.push("--force".to_string());
    }
    args.push(path.to_string());
    run_git_text(cwd, "git worktree remove", &args, GIT_TIMEOUT).await?;
    Ok(())
}

pub(crate) async fn remote_origin(cwd: &Path) -> Result<String> {
    remote_url(cwd, "origin").await
}

pub(crate) async fn remote_url(cwd: &Path, remote: &str) -> Result<String> {
    let out = run_git_text(
        cwd,
        "git remote get-url",
        &["remote".to_string(), "get-url".to_string(), "--".to_string(), remote.to_string()],
        GIT_TIMEOUT,
    )
    .await?;
    Ok(out.stdout.trim().to_string())
}

/// Names of the remotes configured in the checkout at `cwd`.
pub(crate) async fn remote_names(cwd: &Path) -> Result<Vec<String>> {
    let out = run_git_text(cwd, "git remote", &["remote".to_string()], GIT_TIMEOUT).await?;
    Ok(out
        .stdout
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect())
}

/// The primary remote name: `origin` when configured, otherwise the sole
/// or first remote (upstream `resolvePrimaryRemoteName`).
pub(crate) async fn primary_remote_name(cwd: &Path) -> Result<String> {
    let remotes = remote_names(cwd).await?;
    if remotes.iter().any(|remote| remote == "origin") {
        return Ok("origin".to_string());
    }
    remotes
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("the checkout has no git remote"))
}

/// Make sure a remote named `preferred_name` exists pointing at `url`
/// (added when absent, repointed when it names another URL) and return
/// its name. Used when publishing a checkout to a newly created forge
/// repository; never pushes by itself.
pub(crate) async fn ensure_remote(cwd: &Path, preferred_name: &str, url: &str) -> Result<String> {
    let name = if preferred_name.trim().is_empty() {
        "origin".to_string()
    } else {
        preferred_name.trim().to_string()
    };
    let existing = remote_names(cwd).await?;
    if existing.contains(&name) {
        let out = run_git_text(
            cwd,
            "git remote get-url",
            &["remote".to_string(), "get-url".to_string(), name.clone()],
            GIT_TIMEOUT,
        )
        .await?;
        if out.stdout.trim() != url {
            run_git_text(
                cwd,
                "git remote set-url",
                &[
                    "remote".to_string(),
                    "set-url".to_string(),
                    name.clone(),
                    url.to_string(),
                ],
                GIT_TIMEOUT,
            )
            .await?;
        }
    } else {
        run_git_text(
            cwd,
            "git remote add",
            &[
                "remote".to_string(),
                "add".to_string(),
                name.clone(),
                url.to_string(),
            ],
            GIT_TIMEOUT,
        )
        .await?;
    }
    Ok(name)
}

/// Push the current branch to `remote` and set its upstream there.
/// No force flags are ever used; only called for an explicit publish.
pub(crate) async fn push_to_remote(cwd: &Path, remote: &str) -> Result<String> {
    let branch = current_branch(cwd).await?;
    if branch.is_empty() || branch == "HEAD" {
        bail!("Check out a local branch before pushing");
    }
    run_git_text(
        cwd,
        "git push",
        &[
            "push".to_string(),
            "--set-upstream".to_string(),
            "--".to_string(),
            remote.to_string(),
            format!("HEAD:refs/heads/{branch}"),
        ],
        PUSH_TIMEOUT,
    )
    .await?;
    Ok(branch)
}

pub(crate) struct BranchCommit {
    pub sha: String,
    pub subject: String,
    pub committed_at: String,
}

pub(crate) async fn branch_commits(cwd: &Path, base: Option<&str>) -> Result<Vec<BranchCommit>> {
    let range = match base {
        Some(base) if !base.is_empty() => format!("{base}..HEAD"),
        _ => "HEAD".to_string(),
    };
    let out = run_git_text(
        cwd,
        "git log",
        &[
            "log".to_string(),
            "--format=%H%x00%s%x00%cI".to_string(),
            "-n".to_string(),
            "100".to_string(),
            range,
        ],
        GIT_TIMEOUT,
    )
    .await?;
    let mut commits = Vec::new();
    for line in out.stdout.lines() {
        let mut fields = line.split('\0');
        let (Some(sha), Some(subject), Some(committed_at)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        commits.push(BranchCommit {
            sha: sha.to_string(),
            subject: subject.to_string(),
            committed_at: committed_at.to_string(),
        });
    }
    Ok(commits)
}

/// Whether a Git folder has a commit yet (`None` when Git cannot answer).
pub(crate) async fn has_commits(cwd: &Path) -> Option<bool> {
    let raw = run_git_raw(
        cwd,
        "git rev-parse HEAD",
        &[
            "rev-parse".to_string(),
            "--verify".to_string(),
            "--quiet".to_string(),
            "HEAD^{commit}".to_string(),
        ],
        GIT_TIMEOUT,
    )
    .await
    .ok()?;
    (raw.status.code() == Some(1)).then_some(false).or_else(|| raw.status.success().then_some(true))
}

/// Merge base between `base` and HEAD (the comparison point for a branch range).
pub(crate) async fn merge_base(cwd: &Path, base: &str) -> Result<String> {
    let out = run_git_text(
        cwd,
        "git merge-base",
        &["merge-base".to_string(), base.to_string(), "HEAD".to_string()],
        GIT_TIMEOUT,
    )
    .await?;
    let sha = out.stdout.trim().to_string();
    if sha.is_empty() {
        bail!("no merge base between {base} and HEAD");
    }
    Ok(sha)
}

/// Diff of `base..HEAD` (merge-base three-dot form).
pub(crate) async fn branch_diff(cwd: &Path, base: &str) -> Result<String> {
    let out = run_git_text(
        cwd,
        "git diff",
        &[
            "diff".to_string(),
            format!("{base}...HEAD"),
        ],
        GIT_TIMEOUT,
    )
    .await?;
    Ok(finish_text(out))
}

/// One file's additions/deletions in a review diff.
#[derive(Debug, Clone)]
pub(crate) struct DiffStat {
    pub path: String,
    pub additions: u64,
    pub deletions: u64,
    pub fingerprint: Option<String>,
}

/// Diff of one revision expression (`HEAD`, `base...HEAD`, `parent..sha`)
/// with upstream's stable options, optionally narrowed to one path.
pub(crate) async fn diff_range_opts(
    cwd: &Path,
    range: &str,
    ignore_whitespace: bool,
    path: Option<&str>,
) -> Result<String> {
    let diff = |range: String| {
        let mut args = vec![
            "diff".to_string(),
            "--no-ext-diff".to_string(),
            "--no-textconv".to_string(),
        ];
        if ignore_whitespace {
            args.push("--ignore-all-space".to_string());
        }
        args.push(range);
        if let Some(path) = path {
            args.push("--".to_string());
            args.push(path.to_string());
        }
        args
    };
    match run_git_text(cwd, "git diff", &diff(range.to_string()), GIT_TIMEOUT).await {
        Ok(out) => Ok(finish_text(out)),
        Err(error) if range == "HEAD" => {
            // A repository without commits has no HEAD; staged changes are the review.
            match run_git_text(cwd, "git diff --cached", &diff("--cached".to_string()), GIT_TIMEOUT)
                .await
            {
                Ok(out) => Ok(finish_text(out)),
                Err(_) => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

/// Per-file additions/deletions for a review range (`--no-renames` keeps the
/// parse simple; optional fingerprints identify the new file content).
pub(crate) async fn diff_stats(
    cwd: &Path,
    range: &str,
    ignore_whitespace: bool,
    fingerprint_rev: &str,
) -> Result<Vec<DiffStat>> {
    let mut args = vec![
        "diff".to_string(),
        "--numstat".to_string(),
        "--no-renames".to_string(),
        "-z".to_string(),
    ];
    if ignore_whitespace {
        args.push("--ignore-all-space".to_string());
    }
    if range == "HEAD" {
        args.push("HEAD".to_string());
    } else {
        args.push(range.to_string());
    }
    let out = match run_git_text(cwd, "git diff --numstat", &args, GIT_TIMEOUT).await {
        Ok(out) => out,
        Err(error) if range == "HEAD" => {
            let mut cached = args;
            *cached.last_mut().expect("range arg") = "--cached".to_string();
            run_git_text(cwd, "git diff --numstat", &cached, GIT_TIMEOUT)
                .await
                .map_err(|_| error)?
        }
        Err(error) => return Err(error),
    };
    let mut stats = Vec::new();
    for record in out.stdout.split('\0') {
        if record.is_empty() {
            continue;
        }
        let mut fields = record.splitn(3, '\t');
        let (Some(additions), Some(deletions), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if additions == "-" && deletions == "-" {
            // Binary files report `-`; keep the path with zero counts.
        }
        stats.push(DiffStat {
            path: path.to_string(),
            additions: additions.parse().unwrap_or(0),
            deletions: deletions.parse().unwrap_or(0),
            fingerprint: None,
        });
    }
    for stat in &mut stats {
        stat.fingerprint = file_fingerprint(cwd, fingerprint_rev, &stat.path).await;
    }
    Ok(stats)
}

/// Content identity for `path` at `rev`, falling back to the working copy
/// (a newly added tracked file has no blob in `rev` yet).
pub(crate) async fn file_fingerprint(cwd: &Path, rev: &str, path: &str) -> Option<String> {
    let spec = format!("{rev}:{path}");
    if let Ok(out) = run_git_text(
        cwd,
        "git rev-parse",
        &["rev-parse".to_string(), spec],
        GIT_TIMEOUT,
    )
    .await
    {
        let oid = out.stdout.trim();
        if !oid.is_empty() {
            return Some(oid.to_string());
        }
    }
    let out = run_git_text(
        cwd,
        "git hash-object",
        &["hash-object".to_string(), "--".to_string(), path.to_string()],
        GIT_TIMEOUT,
    )
    .await
    .ok()?;
    let oid = out.stdout.trim().to_string();
    (!oid.is_empty()).then_some(oid)
}

/// Resolve `rev` to a commit id, its subject and its first parent.
pub(crate) async fn resolve_review_commit(
    cwd: &Path,
    rev: &str,
) -> Result<(String, String, Option<String>)> {
    let rev = rev.trim();
    if rev.is_empty() || rev.starts_with('-') {
        bail!("invalid commit reference");
    }
    let sha = run_git_text(
        cwd,
        "git rev-parse",
        &[
            "rev-parse".to_string(),
            "--verify".to_string(),
            format!("{rev}^{{commit}}"),
        ],
        GIT_TIMEOUT,
    )
    .await?
    .stdout
    .trim()
    .to_string();
    let subject = run_git_text(
        cwd,
        "git log",
        &[
            "log".to_string(),
            "-1".to_string(),
            "--format=%s".to_string(),
            sha.clone(),
        ],
        GIT_TIMEOUT,
    )
    .await?
    .stdout
    .trim()
    .to_string();
    let parent = run_git_text(
        cwd,
        "git rev-parse",
        &[
            "rev-parse".to_string(),
            "--verify".to_string(),
            format!("{sha}^"),
        ],
        GIT_TIMEOUT,
    )
    .await
    .ok()
    .map(|out| out.stdout.trim().to_string())
    .filter(|parent| !parent.is_empty());
    Ok((sha, subject, parent))
}

/// File contents at `rev:path`, or empty when the path does not exist there.
pub(crate) async fn show_file(cwd: &Path, rev: &str, path: &str) -> Result<String> {
    match run_git_text(
        cwd,
        "git show",
        &["show".to_string(), format!("{rev}:{path}")],
        GIT_TIMEOUT,
    )
    .await
    {
        Ok(out) => Ok(out.stdout),
        Err(_) => Ok(String::new()),
    }
}

/// One parsed `git clone --progress` line (upstream `GitCloneProgressLine`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CloneProgress {
    pub stage: &'static str,
    pub percent: Option<i64>,
    pub detail: Option<String>,
}

/// Port of upstream `parseGitCloneProgressLine`: stage by stderr prefix,
/// percent/detail from the `: NN% (n/m), detail` counter tail.
pub(crate) fn parse_clone_progress_line(line: &str) -> Option<CloneProgress> {
    let trimmed = line.trim();
    let stage = [
        ("remote: Enumerating objects", "counting"),
        ("remote: Counting objects", "counting"),
        ("remote: Compressing objects", "counting"),
        ("Receiving objects", "receiving"),
        ("Resolving deltas", "resolving"),
        ("Updating files", "checkout"),
        ("Checking out files", "checkout"),
        ("Filtering content", "checkout"),
    ]
    .iter()
    .find(|(prefix, _)| trimmed.starts_with(prefix))
    .map(|(_, stage)| *stage)?;
    // Manual equivalent of /:\s+(\d+)%\s+\((\d+)\/(\d+)\)(.*)$/s on the tail.
    let bytes = trimmed.as_bytes();
    let Some(pct_at) = bytes.iter().position(|b| *b == b'%') else {
        return Some(CloneProgress {
            stage,
            percent: None,
            detail: None,
        });
    };
    let digits_start = (0..pct_at)
        .rev()
        .find(|i| !bytes[*i].is_ascii_digit())
        .map(|i| i + 1)
        .unwrap_or(0);
    let mut colon_at = digits_start;
    while colon_at > 0 && bytes[colon_at - 1] == b' ' {
        colon_at -= 1;
    }
    if digits_start == pct_at || colon_at == 0 || bytes[colon_at - 1] != b':' {
        return Some(CloneProgress {
            stage,
            percent: None,
            detail: None,
        });
    }
    let percent: i64 = trimmed[digits_start..pct_at].parse().ok()?;
    let rest = trimmed[pct_at + 1..].trim_start();
    if !rest.starts_with('(') {
        return Some(CloneProgress {
            stage,
            percent: None,
            detail: None,
        });
    }
    let close = rest.find(')')?;
    let mut tail = rest[close + 1..].trim_end().to_string();
    if let Some(stripped) = tail.strip_suffix(", done.") {
        tail = stripped.trim_end().to_string();
    }
    if !tail.is_empty() && !tail.starts_with(',') {
        return Some(CloneProgress {
            stage,
            percent: None,
            detail: None,
        });
    }
    let detail = tail.strip_prefix(',').unwrap_or("").trim();
    Some(CloneProgress {
        stage,
        percent: Some(percent.clamp(0, 100)),
        detail: if detail.is_empty() || detail == "done." {
            None
        } else {
            Some(detail.to_string())
        },
    })
}

fn git_clone_program() -> std::path::PathBuf {
    std::env::var_os("WORKBENCH_GIT_BIN")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("git"))
}

/// Clone with streamed `--progress` parsing. No deadline (cancel is the
/// stop, upstream's tracked-clone model); dropping the future kills the
/// child (`kill_on_drop`).
pub(crate) async fn clone_repo_progress<F>(
    url: &str,
    dest: &Path,
    mut on_progress: F,
) -> Result<()>
where
    F: FnMut(CloneProgress) + Send,
{
    use tokio::io::AsyncReadExt as _;
    let parent = dest.parent().context("clone destination has no parent")?;
    tokio::fs::create_dir_all(parent)
        .await
        .context("creating clone parent directory")?;
    let mut command = tokio::process::Command::new(git_clone_program());
    command
        .args(["clone", "--progress", "--", url])
        .arg(dest)
        .env("GIT_PROGRESS_DELAY", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LANGUAGE", "C")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .current_dir(parent);
    let mut child = command
        .spawn()
        .context("failed to start `git clone`")?;
    let mut stderr = child.stderr.take().expect("stderr piped");
    let mut buffer: Vec<u8> = Vec::new();
    let mut stderr_tail = String::new();
    let mut chunk = [0_u8; 8192];
    loop {
        match stderr.read(&mut chunk).await {
            Ok(0) => break,
            Ok(count) => {
                buffer.extend_from_slice(&chunk[..count]);
                // Git redraws progress with bare CRs; split on CR and LF.
                while let Some(pos) = buffer.iter().position(|b| *b == b'\r' || *b == b'\n') {
                    let raw: Vec<u8> = buffer.drain(..=pos).collect();
                    let line = String::from_utf8_lossy(&raw[..raw.len() - 1]).into_owned();
                    stderr_tail.push_str(&line);
                    stderr_tail.push('\n');
                    if stderr_tail.len() > 4000 {
                        stderr_tail.drain(..stderr_tail.len() - 4000);
                    }
                    if let Some(progress) = parse_clone_progress_line(&line) {
                        on_progress(progress);
                    }
                }
            }
            Err(error) => {
                let _ = child.kill().await;
                return Err(error).context("reading `git clone` progress failed");
            }
        }
    }
    let status = child.wait().await.context("waiting for `git clone`")?;
    if !status.success() {
        let detail = stderr_tail.trim();
        if detail.is_empty() {
            bail!("git clone failed with {status}");
        }
        bail!("git clone failed with {status}: {detail}");
    }
    Ok(())
}

/// Delete a partial checkout after a cancelled/failed tracked clone:
/// only `.git`-bearing destinations are removed (then recreated empty),
/// mirroring upstream `discardClone`. Blocking; call via `spawn_blocking`.
pub(crate) fn discard_clone(dest: &Path) -> Result<()> {
    if dest.join(".git").exists() {
        std::fs::remove_dir_all(dest).context("discarding partial clone checkout")?;
        std::fs::create_dir_all(dest).context("recreating clone destination")?;
    }
    Ok(())
}

/// Untracked files git ignores (one relative path per line).
pub(crate) async fn ignored_files(cwd: &Path) -> Result<Vec<String>> {
    let list = |directory: bool| {
        let mut args = vec![
            "ls-files".to_string(),
            "--others".to_string(),
            "--ignored".to_string(),
            "--exclude-standard".to_string(),
            "-z".to_string(),
        ];
        if directory {
            args.push("--directory".to_string());
        }
        args
    };
    let out = run_git_text(cwd, "git ls-files ignored", &list(false), GIT_TIMEOUT).await?;
    let files: Vec<String> = out
        .stdout
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect();
    if files.is_empty() {
        return Ok(files);
    }
    // Wholly ignored folders (node_modules/) are left out of the picker, so
    // drop the files inside them while keeping directly ignored files.
    let dirs = run_git_text(cwd, "git ls-files ignored dirs", &list(true), GIT_TIMEOUT)
        .await
        .map(|out| {
            out.stdout
                .split('\0')
                .filter(|path| path.ends_with('/'))
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if dirs.is_empty() {
        return Ok(files);
    }
    Ok(files
        .into_iter()
        .filter(|path| !dirs.iter().any(|dir| path.starts_with(dir.as_str())))
        .collect())
}

struct GitText {
    stdout: String,
    stderr: String,
    truncated: bool,
}

fn finish_text(out: GitText) -> String {
    with_truncation_marker(out.stdout.trim_end().to_string(), out.truncated)
}

fn with_truncation_marker(mut text: String, truncated: bool) -> String {
    if truncated {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("[output truncated]");
    }
    text
}

async fn run_git_text(
    cwd: &Path,
    label: &str,
    args: &[String],
    timeout_duration: Duration,
) -> Result<GitText> {
    let raw = run_git_raw(cwd, label, args, timeout_duration).await?;
    let stdout = String::from_utf8_lossy(&raw.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&raw.stderr).into_owned();
    if !raw.status.success() {
        let detail = snippet(stderr.trim(), 4_000);
        let detail = if detail.is_empty() {
            snippet(stdout.trim(), 4_000)
        } else {
            detail
        };
        if detail.is_empty() {
            bail!("{label} failed with {status}", status = raw.status);
        }
        bail!(
            "{label} failed with {status}:\n{detail}",
            status = raw.status
        );
    }
    Ok(GitText {
        stdout,
        stderr,
        truncated: raw.truncated,
    })
}

async fn run_git_raw(
    cwd: &Path,
    label: &str,
    args: &[String],
    timeout_duration: Duration,
) -> Result<RawProcessOutput> {
    ensure_dir(cwd).await?;
    tracing::debug!(op = label, cwd = %cwd.display(), "running git");
    let mut cmd = git_command(cwd, label);
    cmd.args(args.iter());
    run_bounded(cmd, label, timeout_duration, MAX_GIT_OUTPUT_BYTES).await
}

fn git_command(cwd: &Path, label: &str) -> Command {
    #[cfg(unix)]
    let hooks_path = "/dev/null";
    #[cfg(not(unix))]
    let hooks_path = "NUL";
    let mut cmd = Command::new("git");
    cmd.arg("--no-pager")
        .arg("--literal-pathspecs")
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat")
        // Never let ambient environment redirect git at another repo.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE");
    for override_arg in [
        "core.pager=cat".to_string(),
        "color.ui=never".to_string(),
        "core.fsmonitor=".to_string(),
        "protocol.ext.allow=never".to_string(),
    ] {
        cmd.arg("-c").arg(override_arg);
    }
    if !matches!(label, "git commit" | "git push") {
        cmd.arg("-c").arg(format!("core.hooksPath={hooks_path}"));
    }
    if label != "git push" {
        cmd.args(["-c", "credential.helper="]);
    }
    #[cfg(unix)]
    cmd.process_group(0);
    cmd
}

// ---------------------------------------------------------------------------
// File browsing
// ---------------------------------------------------------------------------

/// List `relative` (inside `root`); `""` or `"."` lists the root itself.
/// Directories come first, then alphabetical order.
pub async fn list(root: &Path, relative: &str) -> Result<Vec<Entry>> {
    let resolved = resolve_within_root(root, relative).await?;
    let metadata = tokio::fs::metadata(&resolved.target)
        .await
        .with_context(|| format!("cannot stat {}", resolved.target.display()))?;
    if !metadata.is_dir() {
        bail!("not a directory: {relative:?}");
    }
    let prefix = if resolved.relative.as_os_str().is_empty() {
        String::new()
    } else {
        format!("{}/", path_to_slash(&resolved.relative))
    };

    let mut read_dir = tokio::fs::read_dir(&resolved.target)
        .await
        .with_context(|| format!("cannot read directory {}", resolved.target.display()))?;
    let mut entries = Vec::new();
    while let Some(entry) = read_dir
        .next_entry()
        .await
        .context("failed reading directory entry")?
    {
        if entries.len() >= MAX_LIST_ENTRIES {
            bail!("directory listing exceeds {MAX_LIST_ENTRIES} entries");
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let directory = match entry.metadata().await {
            Ok(m) => m.is_dir(),
            Err(_) => tokio::fs::symlink_metadata(entry.path())
                .await
                .map(|m| m.file_type().is_dir())
                .unwrap_or(false),
        };
        entries.push(Entry {
            path: format!("{prefix}{name}"),
            name,
            directory,
        });
    }
    entries.sort_by(|a, b| {
        b.directory
            .cmp(&a.directory)
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(entries)
}

/// Directory listing for `projects.listEntries`: bounded at
/// [`MAX_LIST_ENTRIES`] with a truncation flag.
pub(crate) struct EntryListing {
    pub entries: Vec<Entry>,
    pub truncated: bool,
}

pub(crate) async fn list_entries(
    root: &Path,
    relative: &str,
) -> Result<EntryListing> {
    let resolved = resolve_within_root(root, relative).await?;
    let metadata = tokio::fs::metadata(&resolved.target)
        .await
        .with_context(|| format!("cannot stat {}", resolved.target.display()))?;
    if !metadata.is_dir() {
        bail!("not a directory: {relative:?}");
    }
    let prefix = if resolved.relative.as_os_str().is_empty() {
        String::new()
    } else {
        format!("{}/", path_to_slash(&resolved.relative))
    };
    let mut read_dir = tokio::fs::read_dir(&resolved.target)
        .await
        .with_context(|| format!("cannot read directory {}", resolved.target.display()))?;
    let mut entries = Vec::new();
    let mut truncated = false;
    while let Some(entry) = read_dir
        .next_entry()
        .await
        .context("failed reading directory entry")?
    {
        if entries.len() >= MAX_LIST_ENTRIES {
            truncated = true;
            break;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let directory = match entry.metadata().await {
            Ok(m) => m.is_dir(),
            Err(_) => tokio::fs::symlink_metadata(entry.path())
                .await
                .map(|m| m.file_type().is_dir())
                .unwrap_or(false),
        };
        entries.push(Entry {
            path: format!("{prefix}{name}"),
            name,
            directory,
        });
    }
    entries.sort_by(|a, b| {
        b.directory
            .cmp(&a.directory)
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(EntryListing {
        entries,
        truncated,
    })
}

/// Tracked and untracked non-ignored paths for the project search index,
/// with their parent folders. Sorted; `.git` never appears.
pub(crate) async fn indexed_paths(cwd: &Path) -> Result<Vec<String>> {
    let out = run_git_text(
        cwd,
        "git ls-files index",
        &[
            "ls-files".to_string(),
            "--cached".to_string(),
            "--others".to_string(),
            "--exclude-standard".to_string(),
            "-z".to_string(),
        ],
        GIT_TIMEOUT,
    )
    .await?;
    let mut paths = std::collections::BTreeSet::new();
    for file in out.stdout.split('\0').filter(|path| !path.is_empty()) {
        paths.insert(file.to_string());
        let mut parent = Path::new(file).parent();
        while let Some(dir) = parent {
            if dir.as_os_str().is_empty() {
                break;
            }
            paths.insert(path_to_slash(dir));
            parent = dir.parent();
        }
    }
    Ok(paths.into_iter().collect())
}

/// Paths among `paths` (relative to `cwd`) that Git ignores, including
/// children of wholly ignored folders.
pub(crate) async fn ignored_entry_paths(
    cwd: &Path,
    paths: &[String],
) -> std::collections::HashSet<String> {
    use std::collections::HashSet;
    let mut ignored: HashSet<String> = HashSet::new();
    for batch in paths.chunks(500) {
        let mut args = vec![
            "status".to_string(),
            "--porcelain=v1".to_string(),
            "-z".to_string(),
            "--no-renames".to_string(),
            "--ignored=matching".to_string(),
            "--untracked-files=normal".to_string(),
            "--".to_string(),
        ];
        args.extend(batch.iter().cloned());
        let Ok(out) = run_git_text(cwd, "git status ignored", &args, GIT_TIMEOUT).await else {
            continue;
        };
        let records: Vec<&str> = out.stdout.split('\0').collect();
        let mut folders: Vec<String> = Vec::new();
        for record in &records {
            if let Some(path) = record.strip_prefix("!! ") {
                if path.ends_with('/') {
                    folders.push(path.to_string());
                }
                ignored.insert(path.trim_end_matches('/').to_string());
            }
        }
        for path in batch {
            if folders
                .iter()
                .any(|folder| format!("{path}/").starts_with(folder.as_str()))
            {
                ignored.insert(path.clone());
            }
        }
    }
    ignored
}

/// Read a UTF-8 text file inside `root`. Rejects paths escaping the root
/// (including via symlinks), directories, binary/non-UTF-8 content, and
/// files larger than [`MAX_READ_BYTES`].
pub async fn read(root: &Path, relative: &str) -> Result<String> {
    let resolved = resolve_within_root(root, relative).await?;
    let metadata = tokio::fs::metadata(&resolved.target)
        .await
        .with_context(|| format!("cannot stat {}", resolved.target.display()))?;
    if !metadata.is_file() {
        bail!("not a regular file: {relative:?}");
    }
    if metadata.len() > MAX_READ_BYTES {
        bail!(
            "file too large: {} bytes (limit {MAX_READ_BYTES})",
            metadata.len()
        );
    }
    let file = tokio::fs::File::open(&resolved.target)
        .await
        .with_context(|| format!("cannot open {}", resolved.target.display()))?;
    if let Ok(opened) = file.metadata().await
        && opened.len() > MAX_READ_BYTES
    {
        bail!(
            "file too large: {} bytes (limit {MAX_READ_BYTES})",
            opened.len()
        );
    }
    // Re-verify the opened file (not just the path) stays inside the root,
    // closing the symlink-swap race on Linux.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        let fd_path = format!("/proc/self/fd/{}", file.as_raw_fd());
        if let Ok(real) = tokio::fs::canonicalize(fd_path).await
            && !real.starts_with(&resolved.root)
        {
            bail!("path escapes workspace root: {relative:?}");
        }
    }
    let mut buf = Vec::new();
    file.take(MAX_READ_BYTES + 1)
        .read_to_end(&mut buf)
        .await
        .context("failed reading file")?;
    if buf.len() as u64 > MAX_READ_BYTES {
        bail!("file too large (limit {MAX_READ_BYTES} bytes)");
    }
    if buf.contains(&0) {
        bail!("not a text file (contains NUL bytes): {relative:?}");
    }
    String::from_utf8(buf).context("file is not valid UTF-8 text".to_string())
}

/// Result of the read-only project read used by `projects.readFile`.
pub(crate) struct ProjectFileRead {
    pub contents: String,
    pub byte_length: u64,
    pub truncated: bool,
    pub read_only: bool,
}

/// Read a project file for the RPC surface. Unlike [`read`], a symlink that
/// leaves the workspace is still readable but flagged `read_only`, and a file
/// larger than [`MAX_READ_BYTES`] is truncated instead of rejected, matching
/// upstream. Binary files are refused.
pub(crate) async fn read_project_file(
    root: &Path,
    relative: &str,
) -> Result<ProjectFileRead> {
    let relative_path = Path::new(relative);
    let target = if relative_path.is_absolute() {
        relative_path.to_path_buf()
    } else {
        let normalised = normalise_relative(relative)?;
        root.join(normalised)
    };
    let metadata = tokio::fs::metadata(&target)
        .await
        .with_context(|| format!("cannot stat {}", target.display()))?;
    if !metadata.is_file() {
        bail!("not a regular file: {relative:?}");
    }
    let real_root = tokio::fs::canonicalize(root)
        .await
        .unwrap_or_else(|_| root.to_path_buf());
    let real_target = tokio::fs::canonicalize(&target).await.unwrap_or(target.clone());
    let read_only = !real_target.starts_with(&real_root);

    let file = tokio::fs::File::open(&target)
        .await
        .with_context(|| format!("cannot open {}", target.display()))?;
    let mut buf = Vec::new();
    file.take(MAX_READ_BYTES)
        .read_to_end(&mut buf)
        .await
        .context("failed reading file")?;
    let truncated = metadata.len() > MAX_READ_BYTES;
    if buf.contains(&0) {
        bail!("not a text file (contains NUL bytes): {relative:?}");
    }
    let contents = match String::from_utf8(buf) {
        Ok(text) => text,
        Err(error) if truncated => {
            // The byte cap can split a multi-byte character; upstream's
            // streaming decode drops that partial character.
            let bytes = error.into_bytes();
            let mut end = bytes.len();
            let floor = end.saturating_sub(3);
            while end > floor && std::str::from_utf8(&bytes[..end]).is_err() {
                end -= 1;
            }
            String::from_utf8(bytes[..end].to_vec())
                .map_err(|_| anyhow::anyhow!("file is not valid UTF-8 text: {relative:?}"))?
        }
        Err(_) => bail!("file is not valid UTF-8 text: {relative:?}"),
    };
    Ok(ProjectFileRead {
        contents,
        byte_length: metadata.len(),
        truncated,
        read_only,
    })
}

pub(crate) fn revision(text: &str) -> String {
    use std::fmt::Write;
    let digest = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    let mut revision = String::with_capacity(64);
    for byte in digest.as_ref() {
        write!(revision, "{byte:02x}").expect("Writing to a String succeeds");
    }
    revision
}

/// Replace an existing UTF-8 text file if its content still matches a preview.
/// Returns false for a stale preview.
pub(crate) async fn save(
    root: &Path,
    relative: &str,
    mut text: String,
    expected: String,
    from_form: bool,
) -> Result<bool> {
    use std::io::{Read, Write};

    if text.len() as u64 > MAX_READ_BYTES || text.contains('\0') {
        bail!("Text file exceeds the size limit or contains a NUL byte");
    }
    let resolved = resolve_within_root(root, relative).await?;
    tokio::task::spawn_blocking(move || {
        let parent = resolved
            .target
            .parent()
            .context("File parent does not exist")?;
        let name = resolved
            .target
            .file_name()
            .context("Expected a file name")?;
        #[cfg(target_os = "linux")]
        let (_dir, anchor) = {
            use std::os::fd::AsRawFd;
            let dir = std::fs::File::open(parent).context("Opening the file's directory")?;
            let anchor = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
            if !anchor.canonicalize()?.starts_with(&resolved.root) {
                bail!("File directory escaped the workspace");
            }
            (dir, anchor)
        };
        #[cfg(not(target_os = "linux"))]
        let anchor = parent.to_path_buf();
        let target = anchor.join(name);
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let current = options
            .open(&target)
            .context("Opening workspace file for comparison")?;
        let metadata = current.metadata()?;
        if !metadata.is_file() || metadata.len() > MAX_READ_BYTES {
            bail!("Expected a regular text file within the size limit");
        }
        let mut existing = String::new();
        current
            .take(MAX_READ_BYTES + 1)
            .read_to_string(&mut existing)?;
        if existing.len() as u64 > MAX_READ_BYTES || existing.contains('\0') {
            bail!("Expected a UTF-8 text file within the size limit");
        }
        if revision(&existing) != expected {
            return Ok(false);
        }
        if from_form {
            text = text.replace("\r\n", "\n");
            if existing.contains("\r\n") && !existing.replace("\r\n", "").contains('\n') {
                text = text.replace('\n', "\r\n");
            }
        }
        if text.len() as u64 > MAX_READ_BYTES {
            bail!("Text file exceeds the size limit");
        }
        if text == existing {
            return Ok(true);
        }
        let mut temp = tempfile::NamedTempFile::new_in(&anchor)?;
        temp.write_all(text.as_bytes())?;
        temp.as_file().set_permissions(metadata.permissions())?;
        temp.as_file().sync_all()?;
        temp.persist(&target).context("Replacing workspace file")?;
        Ok(true)
    })
    .await?
}

/// Write `text` to `relative` inside `root`, creating the file if needed
/// and replacing it unconditionally otherwise. The parent directory must
/// already exist inside the root; symlink targets are refused.
pub(crate) async fn write_new(root: &Path, relative: &str, text: &str) -> Result<()> {
    if text.len() as u64 > MAX_READ_BYTES || text.contains('\0') {
        bail!("Text file exceeds the size limit or contains a NUL byte");
    }
    let normalised = normalise_relative(relative)?;
    let name = normalised
        .file_name()
        .context("Expected a file name")?
        .to_owned();
    let parent_relative = normalised.parent().map_or_else(
        || PathBuf::from("."),
        |parent| {
            if parent.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                parent.to_path_buf()
            }
        },
    );
    // Creating the parents is safe because `normalise_relative` already
    // refused traversal; the resolver below still verifies the real parent.
    tokio::fs::create_dir_all(root.join(&parent_relative))
        .await
        .with_context(|| format!("creating parent directories for {relative:?}"))?;
    let parent = resolve_within_root(root, &parent_relative.to_string_lossy()).await?;
    let target = parent.target.join(&name);
    if let Ok(meta) = tokio::fs::symlink_metadata(&target).await {
        if meta.file_type().is_symlink() || meta.is_dir() {
            bail!("refusing to write through a symlink or directory: {relative:?}");
        }
    }
    let mut text = text.to_string();
    // readFile decodes a UTF-8 BOM away, so an editor save must put it back.
    if let Ok(existing) = tokio::fs::read(&target).await
        && existing.starts_with(&[0xEF, 0xBB, 0xBF])
        && !text.starts_with('\u{feff}')
    {
        text.insert(0, '\u{feff}');
    }
    tokio::task::spawn_blocking(move || -> Result<()> {
        use std::io::Write as _;
        let mut temp = tempfile::NamedTempFile::new_in(&parent.target)?;
        temp.write_all(text.as_bytes())?;
        temp.as_file().sync_all()?;
        temp.persist(&target).context("Writing workspace file")?;
        Ok(())
    })
    .await?
}

struct ResolvedPath {
    /// Canonical target path (must exist).
    target: PathBuf,
    /// Canonical workspace root.
    root: PathBuf,
    /// Lexically normalised requested path, relative to the root.
    relative: PathBuf,
}

/// Resolve an existing file inside `root` (traversal- and
/// symlink-escape-checked), returning its canonical absolute path.
/// Reverse a recorded working-tree diff. The caller is responsible for
/// checking that the current tree still matches the diff's `after` state.
pub(crate) async fn restore_diff(cwd: &Path, diff: &str) -> Result<()> {
    if diff.trim().is_empty() {
        return Ok(());
    }
    use std::io::Write as _;
    let mut text = diff.to_string();
    // Recorded diffs are trimmed; `git apply` needs a final newline.
    if !text.ends_with('\n') {
        text.push('\n');
    }
    let mut patch = tempfile::NamedTempFile::new().context("Could not create a patch file")?;
    patch
        .write_all(text.as_bytes())
        .context("Could not write the patch")?;
    patch.flush().context("Could not flush the patch")?;
    let path = patch.path().to_string_lossy().to_string();
    let args = vec![
        "apply".to_string(),
        "--reverse".to_string(),
        "--whitespace=nowarn".to_string(),
        "--recount".to_string(),
        path,
    ];
    run_git_text(cwd, "git apply --reverse", &args, Duration::from_secs(30)).await?;
    Ok(())
}

pub(crate) async fn resolve_existing_within(root: &Path, relative: &str) -> Result<PathBuf> {
    Ok(resolve_within_root(root, relative).await?.target)
}

async fn resolve_within_root(root: &Path, relative: &str) -> Result<ResolvedPath> {
    if root.as_os_str().is_empty() {
        bail!("workspace root must not be empty");
    }
    let normalised = normalise_relative(relative)?;
    let canonical_root = tokio::fs::canonicalize(root)
        .await
        .with_context(|| format!("workspace root does not exist: {}", root.display()))?;
    let root_meta = tokio::fs::metadata(&canonical_root)
        .await
        .with_context(|| format!("cannot stat workspace root {}", root.display()))?;
    if !root_meta.is_dir() {
        bail!("workspace root is not a directory: {}", root.display());
    }
    let joined = canonical_root.join(&normalised);
    let target = tokio::fs::canonicalize(&joined)
        .await
        .with_context(|| format!("path not found inside workspace: {relative:?}"))?;
    if !target.starts_with(&canonical_root) {
        bail!("path escapes workspace root: {relative:?}");
    }
    Ok(ResolvedPath {
        target,
        root: canonical_root,
        relative: normalised,
    })
}

fn normalise_relative(relative: &str) -> Result<PathBuf> {
    if relative.contains('\0') {
        bail!("path contains a NUL byte");
    }
    let path = Path::new(relative);
    if path.is_absolute() {
        bail!("absolute paths are not allowed: {relative:?}");
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    bail!("path escapes workspace root: {relative:?}");
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                bail!("absolute paths are not allowed: {relative:?}");
            }
        }
    }
    Ok(out)
}

fn path_to_slash(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

// ---------------------------------------------------------------------------
// Terminal (explicit interactive-user commands only)
// ---------------------------------------------------------------------------

/// Run a user-typed shell command in `cwd` with the default timeout.
/// Callers must only invoke this for commands explicitly entered by an
/// interactive user; never automatically.
pub async fn terminal(cwd: &Path, command: &str) -> Result<String> {
    terminal_with_timeout(cwd, command, DEFAULT_TERMINAL_TIMEOUT).await
}

/// Like [`terminal`] with a caller-chosen timeout.
pub async fn terminal_with_timeout(
    cwd: &Path,
    command: &str,
    timeout_duration: Duration,
) -> Result<String> {
    if command.trim().is_empty() {
        bail!("command must not be empty");
    }
    if timeout_duration.is_zero() {
        bail!("timeout must not be zero");
    }
    ensure_dir(cwd).await?;
    tracing::debug!(cwd = %cwd.display(), timeout_secs = timeout_duration.as_secs(), "running terminal command");
    let mut cmd = shell_command(command);
    cmd.current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    cmd.process_group(0);

    let raw = run_bounded(
        cmd,
        "terminal command",
        timeout_duration,
        MAX_TERMINAL_OUTPUT_BYTES,
    )
    .await?;
    let stdout = String::from_utf8_lossy(&raw.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&raw.stderr).into_owned();
    if !raw.status.success() {
        bail!(
            "command failed with {status}:\n[stdout]\n{stdout_snippet}\n[stderr]\n{stderr_snippet}",
            status = raw.status,
            stdout_snippet = snippet(stdout.trim(), 4_000),
            stderr_snippet = snippet(stderr.trim(), 4_000),
        );
    }
    let mut combined = stdout;
    if !stderr.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&stderr);
    }
    Ok(with_truncation_marker(combined, raw.truncated))
}

fn shell_command(command: &str) -> Command {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", command]);
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", command]);
        cmd
    }
}

// ---------------------------------------------------------------------------
// Bounded process execution
// ---------------------------------------------------------------------------

struct RawProcessOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    truncated: bool,
    status: ExitStatus,
}

/// Run `cmd`, draining stdout/stderr concurrently into buffers capped at
/// `max_per_stream` bytes (excess is drained and discarded, flagged via
/// `truncated`). On timeout the child (and, on Unix, its whole process
/// group) is killed and reaped.
async fn run_bounded(
    mut cmd: Command,
    label: &str,
    timeout_duration: Duration,
    max_per_stream: usize,
) -> Result<RawProcessOutput> {
    let mut child: Child = cmd
        .spawn()
        .with_context(|| format!("failed to start {label}"))?;
    let stdout_pipe = child.stdout.take().context("child stdout was not piped")?;
    let stderr_pipe = child.stderr.take().context("child stderr was not piped")?;

    let (out_tx, out_rx) = oneshot::channel();
    let (err_tx, err_rx) = oneshot::channel();
    let out_handle = tokio::spawn(drain_capped(stdout_pipe, max_per_stream, out_tx));
    let err_handle = tokio::spawn(drain_capped(stderr_pipe, max_per_stream, err_tx));

    let collect = async {
        let (out_res, err_res, wait_res) = tokio::join!(out_rx, err_rx, child.wait());
        (out_res, err_res, wait_res)
    };
    let (out_res, err_res, wait_res) = match tokio::time::timeout(timeout_duration, collect).await {
        Ok(joined) => joined,
        Err(_) => {
            kill_process_group(child.id());
            // Child::kill sends SIGKILL on Unix; wait() reaps the child.
            let _ = child.kill().await;
            let _ = child.wait().await;
            out_handle.abort();
            err_handle.abort();
            bail!("{label} timed out after {timeout_duration:?}");
        }
    };

    let status = wait_res.context("failed waiting for child process")?;
    let (stdout, stdout_truncated) = out_res.context("stdout reader terminated unexpectedly")?;
    let (stderr, stderr_truncated) = err_res.context("stderr reader terminated unexpectedly")?;
    Ok(RawProcessOutput {
        stdout,
        stderr,
        truncated: stdout_truncated || stderr_truncated,
        status,
    })
}

async fn drain_capped<R>(mut reader: R, cap: usize, tx: oneshot::Sender<(Vec<u8>, bool)>)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let mut buf: Vec<u8> = Vec::new();
    let mut truncated = false;
    let mut chunk = [0u8; 8_192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                let slice = &chunk[..n];
                if buf.len() < cap {
                    let take = std::cmp::min(cap - buf.len(), n);
                    buf.extend_from_slice(&slice[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(_) => break,
        }
    }
    let _ = tx.send((buf, truncated));
}

fn kill_process_group(pid: Option<u32>) {
    #[cfg(unix)]
    {
        if let Some(pid) = pid
            && pid > 1
        {
            // SAFETY: `pid` is our child's pid; `-pid` targets its
            // process group (it was made a group leader via
            // `process_group(0)`). A stale pid can only cause ESRCH.
            unsafe {
                libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

// ---------------------------------------------------------------------------
// Validation helpers
// ---------------------------------------------------------------------------

async fn ensure_dir(cwd: &Path) -> Result<()> {
    let metadata = tokio::fs::metadata(cwd)
        .await
        .with_context(|| format!("working directory does not exist: {}", cwd.display()))?;
    if !metadata.is_dir() {
        bail!("working directory is not a directory: {}", cwd.display());
    }
    Ok(())
}

fn validate_stage_path(path: &str) -> Result<()> {
    if path.is_empty() {
        bail!("path to stage must not be empty");
    }
    if path.contains('\0') {
        bail!("path contains a NUL byte");
    }
    if Path::new(path).is_absolute() {
        bail!("only relative paths can be staged: {path:?}");
    }
    Ok(())
}

fn validate_branch_name(branch: &str) -> Result<()> {
    let invalid = |reason: &str| anyhow::anyhow!("invalid branch name {branch:?}: {reason}");
    if branch.is_empty() {
        return Err(invalid("must not be empty"));
    }
    if branch != branch.trim() {
        return Err(invalid("must not have surrounding whitespace"));
    }
    if branch.starts_with('-') {
        return Err(invalid("must not start with '-'"));
    }
    if branch.starts_with('/') || branch.starts_with('.') {
        return Err(invalid("must not start with '/' or '.'"));
    }
    if branch.ends_with('/') || branch.ends_with('.') || branch.ends_with(".lock") {
        return Err(invalid("must not end with '/', '.', or '.lock'"));
    }
    if branch == "@" || branch.contains("..") || branch.contains("//") || branch.contains("@{") {
        return Err(invalid("contains a forbidden sequence"));
    }
    for ch in branch.chars() {
        if ch.is_control() || matches!(ch, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\') {
            return Err(invalid("contains a forbidden character"));
        }
    }
    for component in branch.split('/') {
        if component.starts_with('.') || component.ends_with(".lock") {
            return Err(invalid("a component starts with '.' or ends with '.lock'"));
        }
    }
    Ok(())
}

fn snippet(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as StdCommand;

    fn run_setup_git(dir: &Path, args: &[&str]) {
        let output = StdCommand::new("git")
            .args(args)
            .current_dir(dir)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("failed to run git for test setup");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Create a temp repo with one committed file, `tracked.txt`.
    fn make_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        run_setup_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_setup_git(dir.path(), &["config", "user.email", "test@example.com"]);
        run_setup_git(dir.path(), &["config", "user.name", "Tester"]);
        run_setup_git(dir.path(), &["config", "commit.gpgsign", "false"]);
        run_setup_git(dir.path(), &["config", "core.hooksPath", "/dev/null"]);
        std::fs::write(dir.path().join("tracked.txt"), "hello\n").unwrap();
        run_setup_git(dir.path(), &["add", "--", "tracked.txt"]);
        run_setup_git(dir.path(), &["commit", "-q", "-m", "initial commit"]);
        dir
    }

    #[tokio::test]
    async fn status_diff_stage_commit_flow() {
        let repo = make_repo();
        std::fs::write(repo.path().join("tracked.txt"), "hello\nworld\n").unwrap();
        std::fs::write(repo.path().join("new.txt"), "brand new\n").unwrap();

        let st = status(repo.path()).await.expect("status");
        assert!(st.contains("tracked.txt"), "status: {st}");
        assert!(st.contains("new.txt"), "status: {st}");
        assert!(st.contains("## main"), "status should show branch: {st}");

        let d = diff(repo.path()).await.expect("diff");
        assert!(d.contains("+world"), "diff: {d}");

        stage(repo.path(), "new.txt").await.expect("stage");
        let committed = commit(repo.path(), "add new.txt").await.expect("commit");
        assert!(committed.contains("add new.txt"), "commit: {committed}");

        let st = status(repo.path()).await.expect("status after commit");
        assert!(!st.contains("new.txt"), "new.txt committed: {st}");
        assert!(st.contains("tracked.txt"), "tracked still modified: {st}");
    }

    #[tokio::test]
    async fn commit_and_stage_reject_invalid_input() {
        let repo = make_repo();
        // Nothing staged -> git commit must fail, not commit everything.
        assert!(commit(repo.path(), "nothing staged").await.is_err());
        assert!(commit(repo.path(), "   ").await.is_err());
        assert!(commit(repo.path(), "").await.is_err());
        assert!(stage(repo.path(), "").await.is_err());
        assert!(stage(repo.path(), "/etc/passwd").await.is_err());
        assert!(stage(repo.path(), "does-not-exist.txt").await.is_err());
        // A path-like option must be treated as a path, not a flag.
        assert!(stage(repo.path(), "--chmod=+x").await.is_err());
    }

    #[tokio::test]
    async fn worktree_creates_new_and_existing_branches() {
        let repo = make_repo();
        let holder = tempfile::tempdir().expect("holder");

        let dest_new = holder.path().join("wt-feature");
        worktree(repo.path(), &dest_new, "feature/test", None)
            .await
            .expect("worktree new branch");
        assert_eq!(
            std::fs::read_to_string(dest_new.join("tracked.txt")).unwrap(),
            "hello\n"
        );
        assert_eq!(
            current_branch(&dest_new).await.expect("branch in worktree"),
            "feature/test"
        );

        run_setup_git(repo.path(), &["branch", "side"]);
        let dest_existing = holder.path().join("wt-side");
        worktree(repo.path(), &dest_existing, "side", None)
            .await
            .expect("worktree existing branch");
        assert!(dest_existing.join("tracked.txt").exists());

        assert!(
            worktree(repo.path(), &holder.path().join("x"), "bad..name", None)
                .await
                .is_err()
        );
        assert!(
            worktree(repo.path(), &holder.path().join("y"), "-evil", None)
                .await
                .is_err()
        );
        assert!(
            worktree(repo.path(), &holder.path().join("z"), "bad name", None)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn push_to_local_bare_remote() {
        let repo = make_repo();
        let bare_holder = tempfile::tempdir().expect("bare holder");
        let bare = bare_holder.path().join("remote.git");
        run_setup_git(
            bare_holder.path(),
            &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()],
        );
        run_setup_git(
            repo.path(),
            &["remote", "add", "origin", bare.to_str().unwrap()],
        );
        push(repo.path()).await.expect("first push sets upstream");

        std::fs::write(repo.path().join("tracked.txt"), "second\n").unwrap();
        stage(repo.path(), "tracked.txt").await.expect("stage");
        commit(repo.path(), "second change").await.expect("commit");

        let out = push(repo.path()).await.expect("push");
        assert!(!out.is_empty(), "push should report what it did");

        let head_repo = StdCommand::new("git")
            .args(["-C", repo.path().to_str().unwrap(), "rev-parse", "HEAD"])
            .output()
            .unwrap();
        let head_bare = StdCommand::new("git")
            .args(["-C", bare.to_str().unwrap(), "rev-parse", "refs/heads/main"])
            .output()
            .unwrap();
        assert!(head_bare.status.success());
        assert_eq!(head_repo.stdout, head_bare.stdout);
    }

    #[tokio::test]
    async fn log_and_current_branch() {
        let repo = make_repo();
        assert_eq!(current_branch(repo.path()).await.expect("branch"), "main");
        let log_output = log(repo.path(), 5).await.expect("log");
        assert!(log_output.contains("initial commit"), "log: {log_output}");
        assert!(log(repo.path(), 0).await.is_err());
        assert!(log(repo.path(), 10_000).await.is_err());
    }

    #[tokio::test]
    async fn list_and_read_basics() {
        let root = tempfile::tempdir().expect("root");
        std::fs::write(root.path().join("file.txt"), "content\n").unwrap();
        std::fs::create_dir(root.path().join("sub")).unwrap();
        std::fs::write(root.path().join("sub").join("nested.txt"), "nested\n").unwrap();

        let entries = list(root.path(), "").await.expect("list root");
        assert_eq!(entries.len(), 2);
        // Directories first.
        assert_eq!(entries[0].name, "sub");
        assert!(entries[0].directory);
        assert_eq!(entries[0].path, "sub");
        assert_eq!(entries[1].name, "file.txt");
        assert!(!entries[1].directory);
        assert_eq!(entries[1].path, "file.txt");

        let sub_entries = list(root.path(), "sub").await.expect("list sub");
        assert_eq!(sub_entries.len(), 1);
        assert_eq!(sub_entries[0].path, "sub/nested.txt");

        assert_eq!(
            read(root.path(), "sub/nested.txt").await.unwrap(),
            "nested\n"
        );
        assert_eq!(
            read(root.path(), "./sub/../file.txt").await.unwrap(),
            "content\n"
        );
        assert_eq!(read(root.path(), "file.txt").await.unwrap(), "content\n");
        assert!(list(root.path(), ".").await.expect("list . ").len() == 2);
        assert!(
            read(root.path(), "sub").await.is_err(),
            "reading a directory"
        );
        assert!(read(root.path(), "missing.txt").await.is_err());
        assert!(
            list(root.path(), "file.txt").await.is_err(),
            "listing a file"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn traversal_and_symlink_escape_are_rejected() {
        let root = tempfile::tempdir().expect("root");
        let outside = tempfile::tempdir().expect("outside");
        std::fs::write(outside.path().join("secret.txt"), "secret\n").unwrap();
        std::fs::write(root.path().join("inside.txt"), "inside\n").unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            root.path().join("link-secret.txt"),
        )
        .unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("link-dir")).unwrap();
        std::os::unix::fs::symlink(
            root.path().join("inside.txt"),
            root.path().join("link-inside.txt"),
        )
        .unwrap();

        assert!(read(root.path(), "../secret.txt").await.is_err());
        assert!(read(root.path(), "/etc/passwd").await.is_err());
        assert!(
            read(root.path(), "link-secret.txt").await.is_err(),
            "symlink to outside file"
        );
        assert!(
            list(root.path(), "link-dir").await.is_err(),
            "symlink to outside dir"
        );
        assert!(read(root.path(), "link-dir/secret.txt").await.is_err());
        assert!(list(root.path(), "sub/../../etc").await.is_err());

        // Symlinks resolving inside the root remain usable.
        assert_eq!(
            read(root.path(), "link-inside.txt").await.unwrap(),
            "inside\n"
        );
    }

    #[tokio::test]
    async fn read_rejects_binary_non_utf8_and_large_files() {
        let root = tempfile::tempdir().expect("root");
        std::fs::write(root.path().join("binary.bin"), [0u8, 1, 2, 3]).unwrap();
        assert!(read(root.path(), "binary.bin").await.is_err());

        std::fs::write(root.path().join("bad.txt"), [0xffu8, 0xfe]).unwrap();
        assert!(read(root.path(), "bad.txt").await.is_err());

        let big = vec![b'a'; (MAX_READ_BYTES + 1) as usize];
        std::fs::write(root.path().join("big.txt"), big).unwrap();
        let err = read(root.path(), "big.txt")
            .await
            .expect_err("oversized file");
        assert!(format!("{err}").contains("too large"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_echo_stderr_and_failure() {
        let dir = tempfile::tempdir().expect("dir");
        assert_eq!(terminal(dir.path(), "echo hello").await.unwrap(), "hello\n");
        let both = terminal(dir.path(), "echo out; echo err >&2")
            .await
            .expect("combined");
        assert!(both.contains("out") && both.contains("err"), "{both}");

        let err = terminal(dir.path(), "echo oops >&2; exit 3")
            .await
            .expect_err("exit 3 must fail");
        let msg = format!("{err:#}");
        assert!(msg.contains("oops"), "{msg}");
        assert!(msg.contains('3'), "{msg}");

        assert!(terminal(dir.path(), "   ").await.is_err());
        let missing = dir.path().join("missing");
        assert!(terminal(&missing, "echo hi").await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_timeout_kills_command() {
        let dir = tempfile::tempdir().expect("dir");
        let start = std::time::Instant::now();
        let err = terminal_with_timeout(dir.path(), "sleep 30", Duration::from_millis(200))
            .await
            .expect_err("sleep must time out");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "took {:?}",
            start.elapsed()
        );
        assert!(format!("{err}").contains("timed out"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_output_is_capped_and_flagged() {
        let dir = tempfile::tempdir().expect("dir");
        let out = terminal(dir.path(), "head -c 300000 /dev/zero | tr '\\0' 'a'")
            .await
            .expect("large output");
        assert!(out.contains("[output truncated]"));
        assert!(out.len() < 300_000, "len {}", out.len());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_bounded_caps_streams() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "head -c 5000 /dev/zero | tr '\\0' 'b'"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let raw = run_bounded(cmd, "test", Duration::from_secs(5), 1_000)
            .await
            .expect("bounded run");
        assert_eq!(raw.stdout.len(), 1_000);
        assert!(raw.truncated);
        assert!(raw.status.success());
    }

    #[test]
    fn branch_name_validation() {
        for ok in ["main", "feature/x", "release-1.2", "fix_bug"] {
            assert!(validate_branch_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "", "-x", "a..b", "a b", "a.lock", ".hidden", "a/", "a.", "@", "a@{1}", "a:b", "a//b",
        ] {
            assert!(validate_branch_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn normalise_relative_paths() {
        assert_eq!(normalise_relative("").unwrap(), PathBuf::new());
        assert_eq!(normalise_relative("./a//b").unwrap(), PathBuf::from("a/b"));
        assert_eq!(normalise_relative("a/../b").unwrap(), PathBuf::from("b"));
        assert!(normalise_relative("..").is_err());
        assert!(normalise_relative("a/../../b").is_err());
        assert!(normalise_relative("/etc/passwd").is_err());
    }
}
