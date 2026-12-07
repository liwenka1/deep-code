use std::borrow::Borrow;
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
#[cfg(unix)]
mod links;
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
/// turn. These directories are also excluded from restored workspaces.
///
/// These names are unambiguous — a `.venv`, `__pycache__` or `node_modules` at
/// ANY depth is generated — so they are pruned wherever a directory has that name. The
/// genuinely ambiguous names (`build`, `dist`) live in [`SKIP_DIRS_TOP_LEVEL`]
/// instead and match only at the workspace root, so a hand-edited
/// `scripts/build/release.sh` or `docs/dist/` is included in restored workspaces.
/// [`MAX_SNAPSHOT_ENTRIES`] bounds the size of the captured tree.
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
    #[cfg(any(target_os = "macos", target_os = "linux"))]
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
        let canonical = crate::canonicalize(&workspace).map_err(|error| {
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
        // Publish completed snapshots by rename. A crash leaves only an unlisted
        // staging directory, which another process may still be using.
        let staging = self.storage_root.join(format!(".staging_{id}"));
        let logical_bytes = match copy_tree(&self.workspace, &staging, MAX_SNAPSHOT_ENTRIES, cancel)
        {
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

/// Only a single storage name may be opened underneath the pinned collection.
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

// Generated directories are omitted when capturing and restoring a project.
fn skip_generated_dir(rel: &Path, is_dir: bool) -> bool {
    let Some(name) = rel.file_name().and_then(|part| part.to_str()) else {
        return false;
    };
    is_dir
        && (SKIP_DIRS.contains(&name)
            || (rel.parent() == Some(Path::new("")) && SKIP_DIRS_TOP_LEVEL.contains(&name)))
}

fn skip_capture<D: Borrow<Dir>>(
    rel: &Path,
    is_dir: bool,
    parent: impl FnOnce() -> io::Result<D>,
) -> io::Result<bool> {
    // Older snapshots can contain Turbo cache files. Restore replays those entries.
    if skip_generated_dir(rel, is_dir) || (is_dir && rel.ends_with(".turbo/cache")) {
        return Ok(true);
    }
    reserved_entry(rel.file_name().expect("non-root checkpoint entry"), parent)
}

// A case or Unicode variant is reserved only if it names the same entry on
// this volume. Open the parent lazily so ordinary names need no extra I/O.
fn reserved_entry<D: Borrow<Dir>>(
    name: &std::ffi::OsStr,
    parent: impl FnOnce() -> io::Result<D>,
) -> io::Result<bool> {
    let mut candidates = [".deep-code", ".git"]
        .into_iter()
        .filter(|reserved| !name.is_ascii() || name.eq_ignore_ascii_case(reserved))
        .peekable();
    match candidates.peek() {
        None => return Ok(false),
        Some(&reserved) if name == reserved => return Ok(true),
        _ => {}
    }
    let directory = parent()?;
    let parent = directory.borrow();
    for reserved in candidates {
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

/// Classify entries consistently when capturing a snapshot and checking it for reuse.
enum Entry {
    Symlink,
    Dir,
    File,
    /// FIFOs, sockets and device nodes have no snapshot representation.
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
    budget: usize,
    cancel: &CancellationToken,
) -> Result<CopyStatus, ToolError> {
    fs::create_dir_all(dest).map_err(|error| checkpoint_error("create snapshot dir", error))?;
    let mut walk = WalkDir::new(source).into_iter();
    // Excluded directories count toward neither the budget nor the copied size.
    let mut copied = 0usize;
    let mut logical_bytes = 0u64;
    while let Some(entry) = walk.next() {
        // An unreadable subtree must fail capture before the snapshot is published.
        let entry =
            entry.map_err(|error| checkpoint_error("walk snapshot source", error.into()))?;
        let rel = entry
            .path()
            .strip_prefix(source)
            .map_err(|error| ToolError::exec_failed("checkpoint", error.to_string()))?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        if skip_capture(rel, entry.file_type().is_dir(), || {
            crate::pinned_dir::open_canonical(entry.path().parent().expect("non-root entry"))
        })
        .map_err(|error| checkpoint_error("inspect snapshot entry", error))?
        {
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
        if copied > budget {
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
            Entry::Symlink => {
                #[cfg(unix)]
                {
                    let link_target = fs::read_link(entry.path())
                        .map_err(|error| checkpoint_error("read snapshot symlink", error))?;
                    let link_target = links::rebase(source, source, rel, link_target);
                    std::os::unix::fs::symlink(link_target, &target)
                        .map_err(|error| checkpoint_error("copy snapshot symlink", error))?;
                }
            }
            Entry::Uncapturable => {}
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

    pub(super) fn copy_metadata(
        source: &cap_std::fs::File,
        dest: &cap_std::fs::File,
    ) -> std::io::Result<()> {
        // A null state asks fcopyfile to manage its own state.
        let copied = unsafe {
            libc::fcopyfile(
                source.as_raw_fd(),
                dest.as_raw_fd(),
                std::ptr::null_mut(),
                libc::COPYFILE_METADATA,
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

    fn clone_content(source: &impl AsRawFd, dest: &impl AsRawFd) -> bool {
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

fn checkpoint_error(action: &str, error: std::io::Error) -> ToolError {
    ToolError::exec_failed("checkpoint", format!("{action}: {error}"))
}

#[cfg(test)]
impl CheckpointStore {
    /// Restore just the snapshot files into a fresh directory for assertions.
    pub(crate) fn copy_to_tempdir(
        &self,
        id: &CheckpointId,
    ) -> Result<tempfile::TempDir, ToolError> {
        let copy = tempfile::tempdir().unwrap();
        let destination = crate::paths::canonicalize(copy.path()).unwrap();
        self.copy_for_fork(id, &destination, &CancellationToken::new())?;
        Ok(copy)
    }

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
