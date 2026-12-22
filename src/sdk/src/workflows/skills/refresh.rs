//! Keeping the managed skills current with the workflow store, at the moment
//! they are about to be read.
//!
//! [`install`](super::install) is an operator action: `medulla skills install`
//! renders the store as it stands and stops. That is right for the harness
//! directories a person curates (`~/.claude`), and wrong for the one Medulla
//! owns. A workflow authored in the TUI, evolved over MCP, disabled, renamed,
//! or deleted changes what a spawned session should know — and until this
//! module existed, nothing rewrote `<medulla home>/claude-skills` afterwards.
//! The operator saw a stale catalog: skills for workflows that no longer exist,
//! nothing at all for the one they just wrote.
//!
//! So the managed scope is refreshed at the door instead. Every place Medulla
//! spawns a harness calls [`refresh_managed`], which re-renders the store into
//! the managed root and *then* hands back the argv pointing the child at it.
//! Whatever the store says at spawn time is what that session sees, with no
//! command to remember to re-run.
//!
//! Three properties make doing this on every spawn affordable and safe:
//!
//! * **It is a diff, not a rewrite.** [`sync`](super::sync) compares each
//!   rendered file against the marker revision already on disk and writes only
//!   what changed, so the steady state is a handful of reads.
//! * **It prunes.** A deleted or disabled workflow's skill is removed, which is
//!   the half an operator cannot do by re-running `install`.
//! * **It only touches Medulla's own root.** The managed scope is
//!   `<medulla home>/skills/global/<harness>-skills`, or
//!   `<medulla home>/skills/scopes/<workspace>/<harness>-skills` for a workspace
//!   with workflows of its own, never the operator's `~/.claude`, so an automatic
//!   write here cannot disturb a file they wrote themselves.
//!
//! Two spawns can happen at once — a worker and a harness pane come up
//! together, or the operator opens two sessions — so the pass is made safe
//! against itself in two ways. A root is shared only by workspaces that render
//! the same catalog: those without `<cwd>/.medulla/workflows` documents share the
//! user-global one, and each of the others has its own, so no session is handed
//! another project's skills and no project's prune deletes another's. And within
//! one root the whole load-write-prune pass runs under a cross-process file
//! lock, so a stale listing cannot prune a skill a newer pass has just written.
//!
//! The lock ends when the pass does, though, and the child that triggered it
//! has not started reading yet — so a later refresh can be rewriting a file
//! while an earlier spawn's harness is walking the directory. That is why the
//! writes are a rename over the target rather than a truncate-and-fill (see
//! `write_atomically` in [`install`](super::install)): the reader sees one whole
//! version or the other, whichever side of the rename it lands on, and never a
//! half-written skill.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

use fs2::FileExt;

use crate::protocol::HarnessProvider;
use crate::workflows::store::FileWorkflowStore;
use crate::workflows::WorkflowRecord;

use super::install::sync;
use super::targets::{is_in_shared_managed_root, legacy_managed_root, managed_root, spawn_args_at};
use super::{InstallOptions, InstallReport, SkillScope, SkillTarget};

/// Bring the managed skills up to date and return the argv that points a
/// freshly spawned `provider` at them.
///
/// Drop-in for [`spawn_args`](super::spawn_args): the only difference is that
/// the directory it advertises is guaranteed to describe the store as it is now.
/// `env` is the *child's* environment, so a session running against a scratch
/// `MEDULLA_HOME` refreshes and reads that home's skills;
/// `cwd` is the session's working directory, which is what makes a
/// project-local workflow visible to a session opened inside that project.
///
/// A failed sync is not fatal to the caller: the skills are a convenience
/// layered onto a session that is otherwise fine, and refusing to launch a
/// harness because a file under our own state directory could not be written
/// would trade a small loss for a total one. So the error is logged rather than
/// returned, and the session comes up pointed at whatever the last successful
/// refresh left behind — current skills in every case but this one, and a
/// catalog that has since moved on in this one.
pub fn refresh_managed(
    provider: HarnessProvider,
    env: &HashMap<String, String>,
    cwd: &Path,
) -> Vec<String> {
    let root = managed_root(env, cwd);
    if let Some(target) = managed_target(provider) {
        if let Err(source) =
            without_stalling_the_runtime(|| sync_managed_at(target, env, cwd, &root))
        {
            tracing::warn!(
                "could not refresh the managed skills; the session keeps the ones already installed: {source}"
            );
        }
    }
    spawn_args_at(provider, &root)
}

/// Runs a blocking filesystem pass without holding up whatever else the calling
/// Tokio worker was going to run.
///
/// Every door into [`refresh_managed`] is reached from an async task — the
/// headless executor's `run_provider_attempt` awaits it directly, and the TUI
/// reaches it from `session_for`, which is synchronous only because the options
/// it borrows are `!Sync` and so cannot be held across an await. The pass itself
/// is normally a handful of file reads, but [`RefreshLock`] blocks while another
/// Medulla process holds the same root's lock, and there is no bound on how
/// long that is. Blocking a worker thread for it delays unrelated task events,
/// cancellation, and watchdog timers on that thread.
///
/// [`block_in_place`](tokio::task::block_in_place) is the tool that fits the
/// shape of these callers: it hands the worker's remaining tasks to another
/// thread for the duration, without requiring an await point the TUI path cannot
/// offer. It panics on a current-thread runtime and is unavailable outside one
/// altogether, so both of those fall through to calling directly — a
/// current-thread runtime has no siblings to starve, and outside a runtime there
/// is nothing to protect.
fn without_stalling_the_runtime<T>(pass: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(pass)
        }
        _ => pass(),
    }
}

/// Re-render the store into `target`'s managed directory, pruning what no
/// longer belongs there.
///
/// Separate from [`refresh_managed`] so a test — and any future caller that
/// wants to *report* what changed rather than silently keep going — can see the
/// [`InstallReport`] and the error.
///
/// Commands are not written: a slash command is a thing an operator types, and
/// nobody types into the managed root. The skill itself is what the model
/// reads.
///
/// Pruning is conditional on a clean load. A document the store could not
/// parse is *absent* from the listing rather than an error, so pruning a
/// half-read store would delete the skill for a workflow that still exists —
/// an operator who saved a malformed edit would lose an unrelated skill along
/// with it. When the load reports any error the pass installs without pruning,
/// which leaves a stale skill behind and is the cheaper of the two mistakes.
///
/// The load, the writes, and the prune all happen under one exclusive lock on
/// the managed root, so two spawns racing each other serialize
/// rather than interleave. Without it the losing pass could scan the directory
/// with a listing taken before the winner's write and delete the skill it had
/// just installed — and the operator would see a workflow they had just
/// authored missing from the session that came up a moment later.
///
/// # Errors
///
/// Propagates filesystem errors from the sync, and from creating or locking the
/// managed root.
pub fn sync_managed(
    target: SkillTarget,
    env: &HashMap<String, String>,
    cwd: &Path,
) -> io::Result<InstallReport> {
    sync_managed_at(target, env, cwd, &managed_root(env, cwd))
}

/// The workflow store whose catalog belongs under `root`.
///
/// Every writer that has resolved a root must load its workflows through this
/// rather than discovering them separately: the shared managed root may hold
/// user-global workflows only, and a project workflow can be saved between the
/// two steps. Any other root gets the full catalog for `cwd`.
pub fn catalog_for_root(
    root: &Path,
    env: &HashMap<String, String>,
    cwd: &Path,
) -> FileWorkflowStore {
    if is_in_shared_managed_root(root, env) {
        crate::workflows::store::discover_user_global(env, cwd)
    } else {
        crate::workflows::store::discover(env, cwd)
    }
}

/// [`sync_managed`] into a root the caller has already resolved.
///
/// The root decides which catalog is loaded, not the other way round: the
/// shared root only ever receives user-global workflows, even if a project
/// workflow is saved in `cwd` after the root was chosen.
fn sync_managed_at(
    target: SkillTarget,
    env: &HashMap<String, String>,
    cwd: &Path,
    root: &Path,
) -> io::Result<InstallReport> {
    let _guard = RefreshLock::acquire(root)?;

    let report = catalog_for_root(root, env, cwd).load();
    let workflows: Vec<_> = report
        .workflows
        .iter()
        .map(WorkflowRecord::summary)
        .collect();
    let opts = InstallOptions {
        targets: vec![target],
        scope: SkillScope::Managed,
        root: root.to_path_buf(),
        with_commands: false,
        dry_run: false,
    };
    let mut installed = sync(&workflows, &opts, report.errors.is_empty())?;

    // Best effort, and deliberately after the sync: retiring a directory
    // nothing reads is housekeeping, and failing it must not turn a refresh
    // that actually updated this session's skills into an error.
    match retire_unscoped(target, env) {
        Ok(retired) => installed.files.extend(retired.files),
        Err(source) => {
            tracing::debug!("could not retire the unscoped managed skills root: {source}")
        }
    }
    Ok(installed)
}

/// Removes what a pre-0.9 release left in the unscoped managed root.
///
/// That directory is no longer named by any `--add-dir`, so anything still in
/// it is read by nobody and would sit in the operator's Medulla home forever.
/// Expressed as a prune against an empty catalog so it goes through the same
/// marker discipline as every other removal: a file Medulla did not generate is
/// left exactly where it is.
///
/// Idempotent and safe to race — removing an already-removed file is not an
/// error — so it needs no lock of its own even though the directory is shared
/// by every workspace.
///
/// # Errors
///
/// Propagates filesystem errors from reading or removing under the legacy root.
/// The caller treats them as non-fatal.
fn retire_unscoped(
    target: SkillTarget,
    env: &HashMap<String, String>,
) -> io::Result<InstallReport> {
    sync(
        &[],
        &InstallOptions {
            targets: vec![target],
            scope: SkillScope::Managed,
            root: legacy_managed_root(env),
            with_commands: false,
            dry_run: false,
        },
        true,
    )
}

/// An exclusive claim on one managed root's skills, released on drop.
///
/// A lock *file* rather than a lock on one of the skill files, because the
/// thing being serialized is the whole directory: which files should exist is
/// exactly what two passes can disagree about. It sits at the managed root,
/// above the `<harness>-skills` directories the scan walks, so it is never
/// mistaken for a skill.
pub(super) struct RefreshLock {
    file: std::fs::File,
    path: PathBuf,
}

impl RefreshLock {
    /// Blocks until no other process is refreshing this root.
    ///
    /// Blocking rather than try-and-skip: the loser of the race still needs the
    /// directory to be current before it hands the path to a harness, and the
    /// pass it is waiting on is a handful of file reads.
    pub(super) fn acquire(root: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(root)?;
        let path = root.join(".refresh.lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)?;
        file.lock_exclusive()?;
        Ok(Self { file, path })
    }
}

impl Drop for RefreshLock {
    fn drop(&mut self) {
        if let Err(source) = FileExt::unlock(&self.file) {
            tracing::warn!(path = %self.path.display(), "failed to release skill refresh lock: {source}");
        }
    }
}

/// The managed directory a spawned `provider` will actually read, if any.
///
/// Only Claude Code today, and for the same reason
/// [`spawn_args`](super::spawn_args) only serves it: pointing a harness at a
/// directory requires the harness to have a flag for that, and Claude's
/// `--add-dir` is the only one. Refreshing a directory no spawned process reads
/// would write files for nobody, so the providers without that flag are left
/// out here too, and the two lists stay in step.
fn managed_target(provider: HarnessProvider) -> Option<SkillTarget> {
    match provider {
        HarnessProvider::Claude => Some(SkillTarget::Claude),
        _ => None,
    }
}
