//! Publish retirement under the checkpoint lock. Recursive removal uses
//! the pinned directory after all checkpoint and session locks are released.

use super::*;
use std::collections::{BTreeMap, BTreeSet};
mod bootstrap;

pub(crate) struct RetiredCheckpoints {
    storage: Dir,
    names: BTreeMap<String, Option<CheckpointId>>,
    retry_retirement: bool,
    pub(crate) freed_lock_space: bool,
}

impl CheckpointStore {
    pub(super) fn prune_old_snapshots(&self) -> Result<Vec<String>, ToolError> {
        if self.max_snapshots == 0 {
            return Ok(Vec::new());
        }
        let directory = self.open_storage()?;
        let mut warnings = Vec::new();
        let retired = {
            let _lock = StoreLock::acquire(&directory, true, None)
                .map_err(|error| ToolError::exec_failed("checkpoint", error.to_string()))?;
            let mut ids = Self::list_in(&directory)?;
            ids.sort_by_key(|id| snapshot_timestamp(&id.0));
            let excess = ids.len().saturating_sub(self.max_snapshots);
            RetiredCheckpoints::prepare(
                directory,
                &ids[..excess],
                || Ok(()),
                |line| warnings.push(line),
            )
            .map_err(|error| checkpoint_error("retire old checkpoints", error))?
        };
        retired.purge(|line| warnings.push(line));
        Ok(warnings)
    }

    /// The caller holds the sessions lock. Defer on contention, including a
    /// checkpoint lock file that is a hard link to that already-held lock.
    pub(crate) fn retire_unreferenced(
        storage: Dir,
        state: &Dir,
        sessions: &Dir,
        session_lock: &StoreLock,
        ids: &BTreeSet<CheckpointId>,
        warn: impl FnMut(String),
    ) -> Result<Option<RetiredCheckpoints>, ToolError> {
        let verify_sessions = || {
            let current = state.open_dir_nofollow("sessions")?;
            if crate::pinned_dir::same_directory(&current, sessions)? {
                Ok(())
            } else {
                Err(io::Error::other("sessions directory was replaced"))
            }
        };
        // Retention and interrupted processes can leave retired directories
        // without any session receipt. A completed scan is cached under the lock.
        // A legacy bootstrap can be interrupted while the first retired tree
        // temporarily occupies the lock name. Recover it before opening the lock.
        if storage
            .symlink_metadata(".store.lock")
            .is_ok_and(|m| m.is_dir())
        {
            verify_sessions()
                .map_err(|e| checkpoint_error("verify sessions before recovery", e))?;
            return bootstrap::recover(storage, session_lock)
                .map(Some)
                .map_err(|e| checkpoint_error("recover checkpoint lock", e));
        }
        if ids.is_empty() && storage.symlink_metadata(IDLE).is_ok_and(|m| m.is_file()) {
            return Ok(None);
        }
        verify_sessions()
            .map_err(|e| checkpoint_error("verify sessions before checkpoint cleanup", e))?;
        let _guard = match StoreLock::checkpoint_for_cleanup(&storage) {
            Ok(guard) => guard,
            Err(e) if crate::pinned_dir::allocation_failed(&e) => {
                return bootstrap::retire_one(storage, session_lock, ids, verify_sessions)
                    .map(Some)
                    .map_err(|e| checkpoint_error("make space for checkpoint lock", e));
            }
            Err(e)
                if ids.is_empty()
                    && matches!(
                        e.kind(),
                        io::ErrorKind::ReadOnlyFilesystem | io::ErrorKind::PermissionDenied
                    ) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(checkpoint_error("lock checkpoint storage", e)),
        };
        let batch = RetiredCheckpoints::prepare(storage, ids, verify_sessions, warn)
            .map_err(|error| checkpoint_error("retire unreferenced checkpoints", error))?;
        if ids.is_empty() && batch.names.is_empty() {
            // Only the holder of the checkpoint lock can publish a clean scan.
            // A failed hint only costs a later scan.
            let _ = batch.storage.open_with(
                IDLE,
                cap_std::fs::OpenOptions::new().write(true).create_new(true),
            );
        }
        Ok(Some(batch))
    }
}

// Absence means that an earlier retirement or migration may still need a sweep.
const IDLE: &str = ".retired-idle-v1";

fn invalidate_idle(storage: &Dir) -> io::Result<()> {
    match storage.remove_file(IDLE) {
        Ok(()) => {
            #[cfg(unix)]
            storage.open(".")?.sync_all()?;
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn retired_name(name: &str) -> bool {
    name.strip_prefix(".retired_")
        .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

impl RetiredCheckpoints {
    pub(crate) fn retirement_complete(&self) -> bool {
        !self.retry_retirement && !self.freed_lock_space
    }

    pub(super) fn prepare<'a>(
        storage: Dir,
        ids: impl IntoIterator<Item = &'a CheckpointId>,
        verify_sessions: impl Fn() -> io::Result<()>,
        mut warn: impl FnMut(String),
    ) -> io::Result<Self> {
        let recovered = crate::pinned_dir::rotating_names(
            &storage,
            ".retired-cursor-v1",
            256,
            |entry, name| {
                if !retired_name(name) {
                    return Ok(false);
                }
                match entry.file_type() {
                    Ok(kind) => Ok(kind.is_dir()),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
                    Err(e) => Err(e),
                }
            },
        )?;
        let mut names: BTreeMap<_, _> = recovered.into_iter().map(|name| (name, None)).collect();
        verify_sessions()?;
        let mut ids = ids.into_iter().peekable();
        if ids.peek().is_some() || !names.is_empty() {
            invalidate_idle(&storage)?;
        }
        let mut retry_retirement = false;
        for id in ids {
            if !is_snapshot_name(&id.0) {
                continue;
            }
            let name = format!(".retired_{}", uuid::Uuid::new_v4().simple());
            let result = match storage.symlink_metadata(&id.0) {
                Ok(metadata) if metadata.is_dir() => storage.rename(&id.0, &storage, &name),
                Ok(_) => continue,
                Err(error) => Err(error),
            };
            match result {
                Ok(()) => {
                    names.insert(name, Some(id.clone()));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    retry_retirement = true;
                    warn(format!("could not retire checkpoint {}: {error}", id.0));
                }
            }
        }
        // An out-of-band directory replacement does not take either lock.
        // If it crossed this batch, put its newly retired IDs back before
        // releasing the checkpoint lock or handing anything to the purger.
        if let Err(error) = verify_sessions() {
            for (name, id) in &names {
                if let Some(id) = id
                    && storage
                        .symlink_metadata(&id.0)
                        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
                    && let Err(rollback) = storage.rename(name, &storage, &id.0)
                {
                    warn(format!(
                        "could not restore checkpoint {} after directory replacement: {rollback}",
                        id.0
                    ));
                }
            }
            #[cfg(unix)]
            storage.open(".")?.sync_all()?;
            return Err(error);
        }
        #[cfg(unix)]
        if !names.is_empty() {
            storage.open(".")?.sync_all()?;
        }
        Ok(Self {
            storage,
            names,
            retry_retirement,
            freed_lock_space: false,
        })
    }

    pub(crate) fn purge(self, mut warn: impl FnMut(String)) -> bool {
        let mut complete = !self.retry_retirement;
        if self.names.is_empty() {
            return complete;
        }
        // A different process may be purging a previous batch. Its work
        // must not delay an unrelated session save that also observed it.
        let _purge = match StoreLock::try_named_exclusive(&self.storage, ".purge.lock") {
            Ok(Some(guard)) => Some(guard),
            Ok(None) => return false,
            // This lock only avoids duplicate recursive work. Retired names
            // are already durable and never selectable. Free space even on
            // older collections that did not reserve a purge-lock inode.
            Err(error) if crate::pinned_dir::allocation_failed(&error) => None,
            Err(error) => {
                warn(format!("could not lock retired checkpoint purge: {error}"));
                return false;
            }
        };
        for (name, id) in self.names {
            if let Err(error) = purge_tree(&self.storage, &name)
                && !(error.kind() == io::ErrorKind::NotFound
                    && self
                        .storage
                        .symlink_metadata(&name)
                        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound))
            {
                complete = false;
                let label = id.map_or_else(|| name.clone(), |id| format!("{} ({name})", id.0));
                warn(format!(
                    "could not remove retired checkpoint {label}: {error}"
                ));
            }
        }
        #[cfg(unix)]
        if let Err(error) = self.storage.open(".").and_then(|file| file.sync_all()) {
            complete = false;
            warn(format!(
                "could not sync checkpoint storage after removal: {error}"
            ));
        }
        complete
    }
}

// Reopen descendants from the pinned root in postorder. Peak descriptor use
// is independent of depth, and each unlink uses the known parent and name.
fn purge_tree(storage: &Dir, name: &str) -> io::Result<()> {
    let root = storage.open_dir_nofollow(name)?;
    let mut pending = vec![(PathBuf::new(), false)];
    while let Some((path, visited)) = pending.pop() {
        if visited {
            let parent = crate::pinned_dir::open_relative(&root, path.parent().unwrap())?;
            parent.remove_dir(path.file_name().unwrap())?;
            continue;
        }
        let dir = crate::pinned_dir::open_relative(&root, &path)?;
        if !path.as_os_str().is_empty() {
            pending.push((path.clone(), true));
        }
        for entry in dir.entries()? {
            let entry = entry?;
            let child = entry.file_name();
            if entry.file_type()?.is_dir() {
                pending.push((path.join(child), false));
            } else {
                dir.remove_file_or_symlink(child)?;
            }
        }
    }
    drop(root);
    storage.remove_dir(name)
}
