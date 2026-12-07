use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cap_fs_ext::DirExt;
use cap_std::fs::Dir;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use walkdir::WalkDir;

use crate::session_store::StoreLock;
use crate::tool::ToolError;

mod cleanup;
mod fork;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod reuse;
mod usage;
pub(crate) use cleanup::RetiredCheckpoints;

const CHECKPOINTS_DIR: &str = "checkpoints";
/// `.deep-code` and `checkpoints` inside it — the levels deep-code owns.
const OWNED_STORAGE_DIRS: usize = 2;
/// Directories excluded from new checkpoints because they are usually
/// generated, vendored or dependency trees a user
/// does not edit by hand — copying them is what turned a 20k-source workspace
/// with a 100k-file `.venv`/`build`/`dist` beside it into a 16-second stall per
/// turn. In these directories restore overlays only entries actually captured
/// in the selected checkpoint, including entries from older capture policies.
///
/// These names are unambiguous — a `.venv`, `__pycache__` or `node_modules` at
/// ANY depth is generated — so they are pruned wherever a directory has that name. The
/// genuinely ambiguous names (`build`, `dist`) live in [`SKIP_DIRS_TOP_LEVEL`]
/// instead and match only at the workspace root, so a hand-edited
/// `scripts/build/release.sh` or `docs/dist/` is snapshotted and rolled back
/// rather than silently left behind. A workspace whose *tracked* tree is itself
/// enormous is bounded separately by [`MAX_SNAPSHOT_ENTRIES`].
const SKIP_DIRS: &[&str] = &[
    "target",
    "node_modules",
    // Python
    ".venv",
    "venv",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
    ".tox",
    // JS/TS build output
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".output",
    // JVM / mobile / other toolchains
    ".gradle",
    ".terraform",
    ".dart_tool",
    "DerivedData",
    "Pods",
    // Editor / tooling caches
    ".idea",
];

/// Generated-directory names common enough to skip but ambiguous enough to be
/// real hand-edited source under a subdirectory — so they are skipped only when
/// they sit at the workspace ROOT. `<ws>/build` and `<ws>/dist` (the usual
/// generated output) are omitted from the snapshot; `<ws>/scripts/build/x`,
/// `<ws>/docs/dist/`, a Go `build/package/` are kept, snapshotted and restored.
/// Matching these at any depth (the `c2371bf` behavior) silently dropped such
/// files from `/restore` with a "restored" report.
const SKIP_DIRS_TOP_LEVEL: &[&str] = &["build", "dist"];
/// Ceiling on entries one snapshot copies. Past it the snapshot is
/// abandoned and per-turn checkpoints are disabled for the session (one
/// warning, then silent) rather than paying a multi-second copy every turn.
/// The count is of entries actually visited — [`SKIP_DIRS`] are pruned before
/// they count — so this bounds the real copy work, not the tree's raw size.
/// A workspace above it keeps every other safety layer (git, the sandbox); it
/// only loses the copy-based rewind, which at that size was never fast enough
/// to run each turn anyway.
pub(crate) const MAX_SNAPSHOT_ENTRIES: usize = 20_000;
/// How often the copy loop checks the turn's cancellation token, so an Esc or a
/// quit during a large snapshot aborts promptly instead of after the whole
/// tree is copied.
const CANCEL_CHECK_INTERVAL: usize = 512;
/// Keep the snapshots needed to restore old rounds by default. An explicit
/// positive cap prunes the oldest snapshots. On copy-on-write filesystems,
/// unchanged file contents are shared between snapshots.
pub const DEFAULT_MAX_SNAPSHOTS: usize = 0;

/// A restore point. Rounds sharing a snapshot append `@<uuid>` to the
/// physical directory name, so selecting either round keeps its transcript.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CheckpointId(pub String);

impl CheckpointId {
    /// Whether this round refers to a snapshot captured for an earlier round.
    #[must_use]
    pub fn reuses_snapshot(&self) -> bool {
        self.storage_name() != self.0
    }

    // Older captures skipped generated names even when the entry was a file.
    fn captures_generated_filenames(&self) -> bool {
        self.storage_name()
            .rsplit('_')
            .nth(1)
            .is_some_and(|part| part.starts_with("v2-"))
    }

    pub(crate) fn storage_name(&self) -> &str {
        match self.0.split_once('@') {
            Some((name, round))
                if is_snapshot_name(name)
                    && round.len() == 32
                    && round.bytes().all(|b| b.is_ascii_hexdigit()) =>
            {
                name
            }
            _ => &self.0,
        }
    }

    pub(crate) fn storage_id(&self) -> Self {
        Self(self.storage_name().to_owned())
    }
}

/// Why a snapshot produced no checkpoint. Distinct from an error:
/// the turn goes on regardless, and neither reason is a failure to surface as
/// one — a cancel is what the user asked for, and an over-budget workspace is a
/// deliberate, one-time downgrade.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotSkip {
    /// The turn was cancelled (Esc / quit) mid-copy.
    Cancelled,
    /// The workspace exceeded [`MAX_SNAPSHOT_ENTRIES`]. `first` is true only on
    /// the turn that tripped it, so the runtime warns once and stays quiet after.
    TooLarge { first: bool },
}

/// What a snapshot did: created a checkpoint, or skipped with a
/// reason the turn can continue past.
#[derive(Debug, Clone)]
pub enum SnapshotOutcome {
    Created {
        id: CheckpointId,
        logical_bytes: u64,
        prune_warnings: Vec<String>,
    },
    Skipped(SnapshotSkip),
}

/// Side-storage workspace snapshots.
#[derive(Debug, Clone)]
pub struct CheckpointStore {
    workspace: PathBuf,
    storage_root: PathBuf,
    max_snapshots: usize,
    /// Latched once a snapshot exceeds [`MAX_SNAPSHOT_ENTRIES`], so later turns
    /// skip the walk entirely instead of re-scanning a too-large tree every
    /// time. Shared across clones (the runtime holds the store behind an `Arc`).
    oversized: Arc<AtomicBool>,
    low_space_warned: Arc<AtomicBool>,
    #[cfg(target_os = "macos")]
    verified_files: Arc<std::sync::Mutex<reuse::VerifiedFiles>>,
}

impl CheckpointStore {
    pub fn new(workspace: impl Into<PathBuf>) -> Result<Self, ToolError> {
        let workspace = workspace.into();
        let canonical = workspace.canonicalize().map_err(|error| {
            ToolError::exec_failed(
                "checkpoint",
                format!(
                    "failed to resolve workspace root {}: {error}",
                    workspace.display()
                ),
            )
        })?;
        let storage_root = canonical.join(".deep-code").join(CHECKPOINTS_DIR);
        // Both levels of `.deep-code/checkpoints` are ours and must be real
        // directories: `create_dir_all` follows a symlink at either one, and
        // every snapshot of the whole workspace is written under here.
        crate::paths::ensure_owned_dirs(&storage_root, OWNED_STORAGE_DIRS).map_err(|error| {
            ToolError::exec_failed(
                "checkpoint",
                format!(
                    "failed to create checkpoint storage {}: {error}",
                    storage_root.display()
                ),
            )
        })?;
        Ok(Self {
            workspace: canonical,
            storage_root,
            max_snapshots: DEFAULT_MAX_SNAPSHOTS,
            oversized: Arc::new(AtomicBool::new(false)),
            low_space_warned: Arc::new(AtomicBool::new(false)),
            #[cfg(target_os = "macos")]
            verified_files: Default::default(),
        })
    }

    /// Re-assert that both levels of `.deep-code/checkpoints` are real
    /// directories, not symlinks planted since construction. Every operation
    /// that reads, writes or deletes under the storage root calls this first:
    /// the check at `new` is a snapshot in time, and the storage root sits
    /// inside a tree the model can write while this process runs unsandboxed.
    fn ensure_owned_storage(&self) -> Result<(), ToolError> {
        crate::paths::ensure_owned_dirs(&self.storage_root, OWNED_STORAGE_DIRS).map_err(|error| {
            ToolError::exec_failed(
                "checkpoint",
                format!(
                    "checkpoint storage {} is not a real directory (a symlink was planted \
                     where deep-code owns a directory); refusing to touch it: {error}",
                    self.storage_root.display()
                ),
            )
        })
    }

    /// Override the retention cap (0 disables pruning).
    #[must_use]
    pub fn with_max_snapshots(mut self, max_snapshots: usize) -> Self {
        self.max_snapshots = max_snapshots;
        self
    }

    #[must_use]
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// Reuse only a snapshot already owned by this session. A configured
    /// count cap retains the existing per-round publication and eviction order.
    pub(crate) fn snapshot_after_turn(
        &self,
        previous: Option<&CheckpointId>,
        cancel: &CancellationToken,
    ) -> Result<SnapshotOutcome, ToolError> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if self.max_snapshots == 0
            && !self.oversized.load(Ordering::Relaxed)
            && let Some(previous) = previous
            && previous.captures_generated_filenames()
            && let Some(logical_bytes) = reuse::match_previous(self, previous, cancel)
        {
            return Ok(SnapshotOutcome::Created {
                id: CheckpointId(format!(
                    "{}@{}",
                    previous.storage_name(),
                    uuid::Uuid::new_v4().simple()
                )),
                logical_bytes,
                prune_warnings: Vec::new(),
            });
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let _ = previous;
        self.snapshot("after_turn", cancel)
    }

    /// Capture a full workspace snapshot under side storage, then prune the
    /// oldest snapshots beyond the retention cap.
    ///
    /// `cancel` aborts a large copy promptly (the snapshot must not
    /// hold Esc/quit hostage for the length of a full-tree copy), and the copy
    /// is bounded by [`MAX_SNAPSHOT_ENTRIES`]: a workspace above it disables
    /// per-turn checkpoints for the session rather than paying the copy every
    /// turn. Both come back as [`SnapshotOutcome::Skipped`] — the turn continues
    /// either way — while a real I/O failure is still an `Err`.
    ///
    /// Crate-private: its only caller is the runtime's completed-turn hook, and it
    /// returns [`SnapshotOutcome`], which is not re-exported — as a `pub` method
    /// on the re-exported [`CheckpointStore`] it offered outside callers a
    /// result they could not name, let alone match on.
    pub(crate) fn snapshot(
        &self,
        label: &str,
        cancel: &CancellationToken,
    ) -> Result<SnapshotOutcome, ToolError> {
        if cancel.is_cancelled() {
            return Ok(SnapshotOutcome::Skipped(SnapshotSkip::Cancelled));
        }
        // The storage root was validated once, at construction. Between then and
        // now a sandboxed command (a repo's build.rs run by a default-trusted
        // `cargo check`, say) can swap `.deep-code/checkpoints` for a symlink —
        // an ordinary permitted write inside the workspace — and this copy runs
        // in the UNSANDBOXED parent. Re-validate every time, or the snapshot
        // writes the whole workspace THROUGH the link, outside every granted
        // root, and the prune below then `remove_dir_all`s the "old checkpoints"
        // it finds there — the user's own directories. Same check the spill
        // prune already re-runs; the checkpoint sibling was missed.
        self.ensure_owned_storage()?;
        // Already found too large earlier this session: skip the walk entirely.
        if self.oversized.load(Ordering::Relaxed) {
            return Ok(SnapshotOutcome::Skipped(SnapshotSkip::TooLarge {
                first: false,
            }));
        }
        let id = format!(
            "{}_v2-{}_{}",
            sanitize_label(label),
            uuid::Uuid::new_v4().simple(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |duration| duration.as_millis())
        );
        // Copy into a staging directory and publish with a rename, so a failure
        // part-way through can never leave a *listable* checkpoint: `list` and
        // `restore` both reject names containing `.`, and `restore` clears the
        // workspace before copying, so restoring a half-copied snapshot would
        // destroy the working tree and put back only some of it.
        //
        // A crash between the two steps leaks a `.staging_*` directory. That is
        // invisible to `list`/`restore` and costs only disk; it is deliberately
        // not swept here, because another process in the same workspace could be
        // mid-snapshot and its staging dir is none of our business.
        let staging = self.storage_root.join(format!(".staging_{id}"));
        let logical_bytes = match copy_tree(
            &self.workspace,
            &staging,
            Some(MAX_SNAPSHOT_ENTRIES),
            cancel,
        ) {
            Ok(CopyStatus::Done(bytes)) if !cancel.is_cancelled() => bytes,
            Ok(CopyStatus::Done(_)) => {
                let _ = fs::remove_dir_all(&staging);
                return Ok(SnapshotOutcome::Skipped(SnapshotSkip::Cancelled));
            }
            Ok(CopyStatus::Aborted) => {
                // Cancel vs. budget: the token is the only other abort cause, so
                // if it is not set the copy hit the entry ceiling.
                let _ = fs::remove_dir_all(&staging);
                if cancel.is_cancelled() {
                    return Ok(SnapshotOutcome::Skipped(SnapshotSkip::Cancelled));
                }
                let first = !self.oversized.swap(true, Ordering::Relaxed);
                return Ok(SnapshotOutcome::Skipped(SnapshotSkip::TooLarge { first }));
            }
            Err(error) => {
                let _ = fs::remove_dir_all(&staging);
                return Err(error);
            }
        };
        // All newly published snapshots have a lock that remains usable when
        // the collection later becomes read-only.
        let publish = (|| {
            let storage = self.open_storage()?;
            let _lock = StoreLock::acquire(&storage, true, Some(cancel))
                .map_err(|error| ToolError::exec_failed("checkpoint", error.to_string()))?;
            StoreLock::provision_purge(&storage)
                .map_err(|error| checkpoint_error("reserve checkpoint purge lock", error))?;
            storage
                .rename(staging.file_name().expect("staging name"), &storage, &id)
                .map_err(|error| checkpoint_error("publish snapshot", error))
        })();
        if let Err(error) = publish {
            let _ = fs::remove_dir_all(&staging);
            if cancel.is_cancelled() {
                return Ok(SnapshotOutcome::Skipped(SnapshotSkip::Cancelled));
            }
            return Err(error);
        }
        let prune_warnings = self
            .prune_old_snapshots()
            .unwrap_or_else(|error| vec![error.to_string()]);
        Ok(SnapshotOutcome::Created {
            id: CheckpointId(id),
            logical_bytes,
            prune_warnings,
        })
    }

    /// Restore, returning the workspace-relative paths `clear` deliberately
    /// KEPT because the snapshot has no way to put them back.
    ///
    /// Returned rather than discarded: `restore` used to answer `Ok(())` and
    /// the UI said "workspace restored" flat out, while two surprising rules
    /// could quietly leave things behind — a link this platform cannot recreate,
    /// and an entry with no snapshot representation (a FIFO, socket or device
    /// node). "Restored, except for these" is the true sentence.
    ///
    /// Generated paths omitted by the selected checkpoint are kept silently.
    /// An older checkpoint can contain paths that current captures exclude.
    /// Restore replays those entries and preserves their uncaptured neighbors.
    pub fn restore(&self, id: &CheckpointId) -> Result<Vec<String>, ToolError> {
        validate_checkpoint_id(id)?;
        // Restore CLEARS the workspace before copying, so a storage root swapped
        // for a symlink would clear the tree and then copy the link target into
        // it. Re-validate before touching anything (see `ensure_owned_storage`).
        self.ensure_owned_storage()?;
        let workspace = crate::pinned_dir::open_canonical(&self.workspace)
            .map_err(|error| checkpoint_error("open restore workspace", error))?;
        let storage = workspace
            .open_dir_nofollow(".deep-code")
            .and_then(|state| state.open_dir_nofollow(CHECKPOINTS_DIR))
            .map_err(|error| checkpoint_error("open checkpoint storage", error))?;
        self.restore_from_storage(&workspace, storage, id)
    }

    fn restore_from_storage(
        &self,
        workspace: &Dir,
        storage: Dir,
        id: &CheckpointId,
    ) -> Result<Vec<String>, ToolError> {
        let checkpoint = fork::OpenCheckpoint::open(storage, id, None)?;
        let staged = checkpoint.stable_source(id, &self.workspace)?;
        let source = staged.as_ref().map_or(&checkpoint.source, |(dir, _)| dir);
        // Clear-then-copy is not atomic: a failure in between (a Windows file
        // lock on an open binary, a full disk) leaves the workspace part-cleared
        // and part-restored. The snapshot itself is untouched and still valid, so
        // re-running the same restore is the recovery — say so, because the raw
        // io error reads like the checkpoint was lost.
        //
        // Both halves get that framing, not just the copy. A failure HERE is
        // the strictly worse state — files already deleted, nothing put back
        // yet — and it used to propagate raw: the user was told an unlink
        // failed and nothing told them their workspace had just been partly
        // emptied.
        let mut kept = Vec::new();
        clear_workspace_contents(
            workspace,
            source,
            id.captures_generated_filenames(),
            &mut kept,
        )
        .map_err(|error| {
            ToolError::exec_failed(
                "checkpoint",
                format!(
                    "{}; the workspace is partially cleared and nothing has been restored \
                     yet. Snapshot '{}' is intact — re-run the restore to finish it.",
                    error.message(),
                    id.0
                ),
            )
        })?;
        fork::copy_in_place(source, workspace).map_err(|error| {
            ToolError::exec_failed("checkpoint", format!(
                "{error}; the workspace is partially restored. Snapshot '{}' is intact — re-run the restore to finish it.", id.0
            ))
        })?;
        kept.sort();
        Ok(kept)
    }

    /// List distinct published workspace snapshots. A session can retain
    /// several round-specific restore points for one of these directories.
    pub fn list(&self) -> Result<Vec<CheckpointId>, ToolError> {
        Self::list_in(&self.open_storage()?)
    }

    fn open_storage(&self) -> Result<Dir, ToolError> {
        crate::pinned_dir::open_canonical(&self.storage_root)
            .map_err(|error| checkpoint_error("open checkpoint storage", error))
    }

    fn list_in(directory: &Dir) -> Result<Vec<CheckpointId>, ToolError> {
        let mut ids = Vec::new();
        let entries = directory.entries().map_err(|error| {
            ToolError::exec_failed("checkpoint", format!("failed to list checkpoints: {error}"))
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                ToolError::exec_failed(
                    "checkpoint",
                    format!("failed to read checkpoint entry: {error}"),
                )
            })?;
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                let candidate = CheckpointId(entry.file_name().to_string_lossy().into_owned());
                // Only report directories `snapshot()` itself produced — a
                // `{label}_{millis}` name whose trailing component is all digits.
                // `validate_checkpoint_id` alone is far too wide: it admits any
                // `[A-Za-z0-9_-]+`, so an ordinary directory name (`repo00`,
                // `my-project`) counted as a checkpoint. That is the blast radius
                // of the symlink escape above — should the re-check ever lose a
                // TOCTOU race to a background job, prune would `remove_dir_all`
                // the user's own directories it found through the link. Requiring
                // the timestamp shape bounds deletion to names deep-code minted.
                // (`.staging_*` copies are excluded by the leading dot too.)
                if is_snapshot_name(&candidate.0) {
                    ids.push(candidate);
                }
            }
        }
        ids.sort();
        Ok(ids)
    }
}

/// Whether `name` is a directory name `snapshot()` produced: a
/// `{label}_{millis}` whose final `_`-separated component is a non-empty run of
/// ASCII digits, and which is otherwise a valid single-component id.
pub(crate) fn is_snapshot_name(name: &str) -> bool {
    valid_storage_component(name)
        && name
            .rsplit_once('_')
            .is_some_and(|(_, tail)| !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()))
}

/// Trailing `_{ms}` component of a snapshot directory name; unparseable names
/// sort as oldest so malformed directories are pruned first.
fn snapshot_timestamp(id: &str) -> u128 {
    id.rsplit('_')
        .next()
        .and_then(|tail| tail.parse::<u128>().ok())
        .unwrap_or(0)
}

/// Reject checkpoint ids that could escape the storage root. A valid id is a
/// `{label}_{millis}` name `snapshot()` produced — a single path component of
/// `[A-Za-z0-9_-]`. Anything with a path separator, `..`, or other characters
/// is a traversal attempt; ids can arrive from an HTTP request or a session
/// file, and `restore` clears the workspace before copying, so an unchecked id
/// pointing outside storage would be destructive.
fn validate_checkpoint_id(id: &CheckpointId) -> Result<(), ToolError> {
    if valid_storage_component(id.storage_name()) {
        Ok(())
    } else {
        Err(ToolError::exec_failed(
            "checkpoint",
            format!("invalid checkpoint id '{}'", id.0),
        ))
    }
}

fn valid_storage_component(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn sanitize_label(label: &str) -> String {
    label
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

// These paths are also omitted when creating an isolated restore copy.
fn should_skip(rel: &Path, is_dir: bool) -> bool {
    let Some(name) = rel.file_name().and_then(|part| part.to_str()) else {
        return false;
    };
    // Every traversal prunes a skipped directory before visiting its children.
    matches!(name, ".git" | ".deep-code")
        || (is_dir
            && (SKIP_DIRS.contains(&name)
                || (rel.parent() == Some(Path::new("")) && SKIP_DIRS_TOP_LEVEL.contains(&name))))
}

// Old snapshots can contain Turbo cache files. Forks replay those files, and
// an in-place restore overlays only the entries that were actually captured.
fn skip_capture(rel: &Path, is_dir: bool) -> bool {
    should_skip(rel, is_dir) || (is_dir && rel.ends_with(".turbo/cache"))
}

// These are live store and repository internals, including on case-folding volumes.
fn restore_reserved(parent: &Dir, name: &std::ffi::OsStr) -> io::Result<bool> {
    for reserved in [".deep-code", ".git"] {
        if name == reserved {
            return Ok(true);
        }
        if name.is_ascii() && !name.eq_ignore_ascii_case(reserved) {
            continue;
        }
        let reserved = match parent.symlink_metadata(reserved) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        match parent.symlink_metadata(name) {
            Ok(actual) if crate::pinned_dir::same_file(&actual, &reserved) => return Ok(true),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

/// What the snapshot is able to record for one directory entry.
///
/// Both halves of `restore` ask this one function, because the invariant that
/// makes `restore` safe is that they classify every entry the same way: `clear`
/// may delete only what `copy_tree` can put back.
enum Entry {
    Symlink,
    Dir,
    File,
    /// FIFO, unix socket, device node. `copy_tree` has no representation for
    /// these, so `clear_workspace_contents` must not remove them either. The two
    /// chains used to disagree here by accident: the copy side ended in a
    /// guarded `else if is_file()`, the clear side in a bare `else` that
    /// unlinked whatever was left. A dev server's socket in the workspace was
    /// therefore never captured and always deleted, with `restore` reporting
    /// success — the same "deletes more than it stores" shape as the nested
    /// skip dirs, one file-type family over.
    Uncapturable,
}

fn classify(is_symlink: bool, is_dir: bool, is_file: bool) -> Entry {
    if is_symlink {
        Entry::Symlink
    } else if is_dir {
        Entry::Dir
    } else if is_file {
        Entry::File
    } else {
        Entry::Uncapturable
    }
}

fn copy_tree(
    source: &Path,
    dest: &Path,
    budget: Option<usize>,
    cancel: &CancellationToken,
) -> Result<CopyStatus, ToolError> {
    fs::create_dir_all(dest).map_err(|error| checkpoint_error("create snapshot dir", error))?;
    let mut walk = WalkDir::new(source).into_iter();
    // Entries actually copied (skipped dirs do not count), for the snapshot
    // budget and the periodic cancel check. Restore never bounds or aborts —
    // a partial restore is worse than a slow one.
    let mut copied = 0usize;
    let mut logical_bytes = 0u64;
    while let Some(entry) = walk.next() {
        // A walk error must never be skipped. `filter_map(Result::ok)` dropped
        // an unreadable directory *together with its entire subtree* and still
        // returned `Ok`, so `snapshot` renamed a silently partial tree into
        // place as a valid restore point. `restore` clears the workspace before
        // copying, so restoring such a snapshot deleted the very files it had
        // never captured — unrecoverable. Failing here instead leaves only an
        // orphaned `.staging_*` dir, which `list`/`restore` already ignore.
        let entry =
            entry.map_err(|error| checkpoint_error("walk snapshot source", error.into()))?;
        let rel = entry
            .path()
            .strip_prefix(source)
            .map_err(|error| ToolError::exec_failed("checkpoint", error.to_string()))?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        if skip_capture(rel, entry.file_type().is_dir()) {
            // Prune, don't just `continue`: a bare `continue` still descends.
            // Every snapshot therefore walked all of `node_modules`,
            // `target` and `.git` — and, because snapshots live at
            // `.deep-code/checkpoints` INSIDE the workspace, all of the
            // retained snapshots too, so the per-turn stat count grew with the
            // retention window. An unreadable directory anywhere in there also
            // failed the whole snapshot (the walk error above is deliberately
            // fatal), every turn, over content the snapshot did not even want.
            if entry.file_type().is_dir() {
                walk.skip_current_dir();
            }
            continue;
        }
        copied += 1;
        // Budget first: an over-budget tree must not also pay a full copy.
        if budget.is_some_and(|limit| copied > limit) {
            return Ok(CopyStatus::Aborted);
        }
        if copied.is_multiple_of(CANCEL_CHECK_INTERVAL) && cancel.is_cancelled() {
            return Ok(CopyStatus::Aborted);
        }
        let target = dest.join(rel);
        let file_type = entry.file_type();
        match classify(
            file_type.is_symlink(),
            file_type.is_dir(),
            file_type.is_file(),
        ) {
            // Preserve the link itself, not its referent: a workspace symlink
            // must survive snapshot → clear → restore instead of being
            // silently dropped.
            //
            // Gated on the same [`snapshot_can_capture_symlink`] the delete
            // side reads, rather than on a second `#[cfg(unix)]` spelling of
            // it. Two independent spellings of one rule cannot be made to fail
            // together, and this pair is exactly the one whose disagreement
            // turned a loud aborted restore into a silent permanent loss.
            Entry::Symlink if snapshot_can_capture_symlink() => {
                #[cfg(unix)]
                {
                    let link_target = fs::read_link(entry.path())
                        .map_err(|error| checkpoint_error("read snapshot symlink", error))?;
                    std::os::unix::fs::symlink(&link_target, &target)
                        .map_err(|error| checkpoint_error("copy snapshot symlink", error))?;
                }
            }
            // Nothing recorded here, so nothing may be deleted either:
            // `clear_workspace_contents` keeps both of these under the same rule —
            // removable only where the snapshot covers the path, because only
            // then is there something to put back.
            Entry::Symlink | Entry::Uncapturable => {}
            Entry::Dir => {
                // WalkDir visits a directory before its children. Each staging
                // directory is created once, including empty directories.
                fs::create_dir(&target)
                    .map_err(|error| checkpoint_error("create snapshot subdir", error))?;
            }
            Entry::File => {
                let bytes = copy_file_retrying(entry.path(), &target)
                    .map_err(|error| checkpoint_error("copy snapshot file", error))?;
                logical_bytes = logical_bytes.saturating_add(bytes);
            }
        }
    }
    Ok(CopyStatus::Done(logical_bytes))
}

/// Whether [`copy_tree`] finished or bailed early (snapshot budget or cancel).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CopyStatus {
    Done(u64),
    Aborted,
}

/// Copy a file, preferring a copy-on-write clone where the filesystem supports
/// it (APFS on macOS, btrfs/XFS reflink on Linux). A cloned snapshot shares
/// extents with the live file, so per turn an unchanged file costs no data I/O
/// and ~zero extra disk across the whole retention window — cloning is purely
/// an optimization, and any clone failure (non-CoW filesystem, cross-device)
/// falls through to the plain copy below.
///
/// The plain path retries briefly on a transient Windows lock. A freshly-
/// written workspace file is often held for a few milliseconds by antivirus
/// real-time scanning or a concurrent writer; on Windows that blocks even a
/// read-copy and surfaces as `ERROR_SHARING_VIOLATION` (32) /
/// `ERROR_LOCK_VIOLATION` (33). Unix has no such lock so those codes never
/// occur there. The lock clears fast, so a short backoff turns a flaky
/// snapshot failure into a reliable one.
fn copy_file_retrying(source: &Path, dest: &Path) -> std::io::Result<u64> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if cow::clone_file(source, dest) {
        // Match fs::copy's contract (bytes of content copied); a clone shares
        // rather than rewrites them, but the length is the same.
        return dest.metadata().map(|meta| meta.len());
    }
    retry_sharing_violation(|| fs::copy(source, dest))
}

fn retry_sharing_violation<T>(mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    const BACKOFF_MS: &[u64] = &[10, 30, 100, 300];
    let mut attempt = 0;
    loop {
        match operation() {
            Ok(value) => return Ok(value),
            Err(error) => {
                let transient = matches!(error.raw_os_error(), Some(32) | Some(33));
                match BACKOFF_MS.get(attempt) {
                    Some(&ms) if transient => {
                        std::thread::sleep(Duration::from_millis(ms));
                        attempt += 1;
                    }
                    _ => return Err(error),
                }
            }
        }
    }
}

/// Best-effort copy-on-write file clones. `clone_file` returns `false` for any
/// failure — the caller falls back to a plain copy, so nothing here may leave a
/// half-written destination behind.
#[cfg(target_os = "macos")]
mod cow {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    /// APFS `clonefile(2)`: clones content and metadata (mode included) in one
    /// call. Flags stay 0 — callers only pass regular files (symlinks take the
    /// dedicated branch in `copy_tree`) and always create fresh destinations,
    /// so there is nothing to not-follow and no existing dest to contend with.
    ///
    /// A failed `clonefile` leaves no partial destination of its own (it either
    /// creates the clone or nothing), and the caller's `fs::copy` fallback
    /// truncates whatever is there — so unlike the Linux path this needs no
    /// explicit cleanup.
    pub(super) fn clone_file(source: &Path, dest: &Path) -> bool {
        let (Ok(src), Ok(dst)) = (
            CString::new(source.as_os_str().as_bytes()),
            CString::new(dest.as_os_str().as_bytes()),
        ) else {
            return false; // interior NUL — let fs::copy report it properly
        };
        unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), 0) == 0 }
    }

    pub(super) fn clone_into(
        source: &cap_std::fs::File,
        parent: &cap_std::fs::Dir,
        name: &Path,
    ) -> bool {
        let Ok(name) = CString::new(name.as_os_str().as_bytes()) else {
            return false;
        };
        // Both handles refer to the directories/files selected by the restore.
        unsafe { libc::fclonefileat(source.as_raw_fd(), parent.as_raw_fd(), name.as_ptr(), 0) == 0 }
    }

    pub(super) fn copy_metadata_and_data(
        source: &cap_std::fs::File,
        dest: &cap_std::fs::File,
    ) -> std::io::Result<()> {
        let flags = libc::COPYFILE_METADATA | libc::COPYFILE_DATA;
        // A null state asks fcopyfile to manage its own state.
        let copied = unsafe {
            libc::fcopyfile(
                source.as_raw_fd(),
                dest.as_raw_fd(),
                std::ptr::null_mut(),
                flags,
            )
        };
        if copied == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

#[cfg(target_os = "linux")]
mod cow {
    use std::fs::File;
    use std::os::fd::AsRawFd;
    use std::path::Path;

    /// `FICLONE` = `_IOW(0x94, 9, int)`, spelled out so this does not depend on
    /// the libc crate exporting it.
    ///
    /// This is the *asm-generic* ioctl encoding — correct on x86_64, aarch64,
    /// arm, riscv and s390x, i.e. every target this project ships. It is not
    /// universal: powerpc/mips/sparc encode `_IOW` differently (`0x8004_9409`),
    /// where this value decodes as a different direction, the ioctl returns
    /// `ENOTTY`, and the caller silently falls back to `fs::copy`. Harmless, but
    /// it means reflink is simply unavailable there rather than misbehaving.
    const FICLONE: libc::c_ulong = 0x4004_9409;

    pub(super) fn clone_content(source: &impl AsRawFd, dest: &impl AsRawFd) -> bool {
        unsafe { libc::ioctl(dest.as_raw_fd(), FICLONE as _, source.as_raw_fd()) == 0 }
    }

    /// btrfs/XFS reflink via the `FICLONE` ioctl. Unlike macOS `clonefile`,
    /// this clones content only, so the source's permission bits are applied
    /// afterwards (fs::copy preserves them; the clone path must too — a
    /// restored script keeps its executable bit).
    pub(super) fn clone_file(source: &Path, dest: &Path) -> bool {
        let Ok(src) = File::open(source) else {
            return false;
        };
        let Ok(dst) = File::create(dest) else {
            return false;
        };
        let cloned = clone_content(&src, &dst);
        drop(dst);
        if !cloned {
            // ext4 etc.: remove the empty dest so the fs::copy fallback starts
            // from the same fresh-target state every other path sees.
            let _ = std::fs::remove_file(dest);
            return false;
        }
        if let Ok(meta) = source.metadata() {
            let _ = std::fs::set_permissions(dest, meta.permissions());
        }
        true
    }
}

/// Whether [`copy_tree`] records symlinks on this platform.
///
/// Unix: yes, as the link itself. Windows: no — a junction has no
/// privilege-free creation API in `std` at all, and a directory symlink needs
/// `SeCreateSymbolicLinkPrivilege` (or Developer Mode), which an ordinary
/// account lacks.
///
/// Both halves of `restore` gate on THIS, rather than each spelling
/// `#[cfg(unix)]` for itself, so that hard-coding it and running the suite
/// really does exercise the other branch on both sides. `copy_tree`'s arm
/// still needs a `#[cfg(unix)]` body for the API that does not exist
/// elsewhere; see the compile-time assertion below for why that is not a
/// second, driftable condition.
///
/// [`clear_workspace_contents`] keys the delete side off this same answer.
/// Snapshot and clear must agree on exactly one set of entries, or `restore`
/// destroys something it cannot put back.
const fn snapshot_can_capture_symlink() -> bool {
    cfg!(unix)
}

/// The constant is the ONE switch both sides read, but `copy_tree`'s symlink
/// arm still has a `#[cfg(unix)]` BODY — `std::os::unix::fs::symlink` does not
/// exist elsewhere. That is a second condition, and the two agree today only
/// because the constant is itself `cfg!(unix)`.
///
/// Flipping it true on a non-unix target would make the arm match while its
/// body compiles away: `copy_tree` would record nothing while
/// `clear_workspace_contents` started deleting every workspace symlink — precisely
/// the "deletes more than it stores" disagreement whose last instance was a P0.
/// So the pairing is asserted at compile time rather than described in a
/// comment: a Windows symlink capability has to bring a Windows body with it.
const _: () = assert!(
    cfg!(unix) || !snapshot_can_capture_symlink(),
    "snapshot_can_capture_symlink() is true on a target where copy_tree's \
     symlink arm compiles to nothing; give it a body for this platform first"
);

/// Clear the live tree for replay. Within paths excluded by the current capture
/// policy, remove only entries represented by this particular checkpoint. Any
/// uncapturable live object without a replacement is kept and reported.
fn clear_workspace_contents(
    workspace: &Dir,
    snapshot: &Dir,
    captures_generated_filenames: bool,
    report: &mut Vec<String>,
) -> Result<(), ToolError> {
    enum Visit {
        Directory(PathBuf, bool),
        Finish(PathBuf),
    }
    let mut pending = vec![Visit::Directory(PathBuf::new(), false)];
    // One bit per active ancestor. A retained descendant rules out an unlink
    // even on filesystems that check write permission before directory emptiness.
    let mut retained = Vec::new();
    while let Some(visit) = pending.pop() {
        let (prefix, overlay) = match visit {
            Visit::Directory(path, overlay) => (path, overlay),
            Visit::Finish(path) => {
                let kept = retained.pop().expect("directory visit has a finish");
                let Some(parent_kept) = retained.last_mut() else {
                    continue;
                };
                if kept {
                    *parent_kept = true;
                    continue;
                }
                let parent = crate::pinned_dir::open_relative(workspace, path.parent().unwrap())
                    .map_err(|e| checkpoint_error("open workspace parent", e))?;
                match parent.remove_dir(path.file_name().unwrap()) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => *parent_kept = true,
                    Err(e) => return Err(checkpoint_error("clear workspace dir", e)),
                }
                continue;
            }
        };
        let dir = crate::pinned_dir::open_relative(workspace, &prefix)
            .map_err(|e| checkpoint_error("open workspace directory", e))?;
        pending.push(Visit::Finish(prefix.clone()));
        let mut kept = false;
        for entry in dir
            .entries()
            .map_err(|e| checkpoint_error("read workspace", e))?
        {
            let entry = entry.map_err(|e| checkpoint_error("read workspace entry", e))?;
            let name = entry.file_name();
            let relative = prefix.join(&name);
            if restore_reserved(&dir, &name)
                .map_err(|e| checkpoint_error("identify workspace entry", e))?
            {
                kept = true;
                continue;
            }
            let kind = entry
                .file_type()
                .map_err(|e| checkpoint_error("stat workspace entry", e))?;
            let overlay = overlay
                || skip_capture(&relative, kind.is_dir())
                || (!captures_generated_filenames && should_skip(&relative, true));
            if overlay && !snapshot_covers(snapshot, &relative) {
                kept = true;
                continue;
            }
            match classify(kind.is_symlink(), kind.is_dir(), kind.is_file()) {
                Entry::Dir => pending.push(Visit::Directory(relative, overlay)),
                Entry::File => dir
                    .remove_file(&name)
                    .map_err(|e| checkpoint_error("clear workspace file", e))?,
                Entry::Symlink
                    if snapshot_can_capture_symlink() || snapshot_covers(snapshot, &relative) =>
                {
                    dir.remove_file_or_symlink(&name)
                        .map_err(|e| checkpoint_error("clear workspace symlink", e))?;
                }
                Entry::Uncapturable if snapshot_covers(snapshot, &relative) => {
                    dir.remove_file(&name)
                        .map_err(|e| checkpoint_error("clear workspace special file", e))?;
                }
                Entry::Symlink | Entry::Uncapturable => {
                    kept = true;
                    report.push(relative.display().to_string());
                }
            }
        }
        retained.push(kept);
    }
    Ok(())
}

/// Does the snapshot hold an entry at this workspace-relative path?
///
/// The one question both "may `clear` delete this?" arms ask. `symlink_metadata`
/// so that a link recorded IN the snapshot still counts as coverage — the
/// question is whether `copy_tree` will write something here, not what.
fn snapshot_covers(snapshot: &Dir, relative: &Path) -> bool {
    let (Some(parent), Some(name)) = (relative.parent(), relative.file_name()) else {
        return false;
    };
    crate::pinned_dir::open_relative(snapshot, parent)
        .and_then(|dir| dir.symlink_metadata(name))
        .is_ok()
}

fn checkpoint_error(action: &str, error: std::io::Error) -> ToolError {
    ToolError::exec_failed("checkpoint", format!("{action}: {error}"))
}

#[cfg(test)]
impl CheckpointStore {
    /// Test convenience: return the created snapshot's id and warnings.
    /// Tests never run with a cancelled token or an
    /// over-budget workspace, so a skip is a test bug rather than an outcome to
    /// handle.
    pub(crate) fn snapshot_created(
        &self,
        label: &str,
    ) -> Result<(CheckpointId, Vec<String>), ToolError> {
        match self.snapshot(label, &CancellationToken::new())? {
            SnapshotOutcome::Created {
                id, prune_warnings, ..
            } => Ok((id, prune_warnings)),
            SnapshotOutcome::Skipped(skip) => {
                panic!("test snapshot unexpectedly skipped: {skip:?}")
            }
        }
    }
}

#[cfg(test)]
mod tests;
