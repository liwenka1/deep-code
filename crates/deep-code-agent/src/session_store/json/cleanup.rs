//! Deletion receipts survive process exits and deferred reference scans. A
//! completed deletion retains only an empty marker to fence stale writers.

use super::*;
use crate::checkpoint::{CheckpointId, RetiredCheckpoints};
use serde::{Deserialize, Serialize};
use std::io;

mod journal;
mod legacy;
pub(super) use journal::WORK;
use journal::{Work, sync};

const DELETED: &str = ".deleted";
const PENDING: &str = ".pending-checkpoints";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    #[serde(deserialize_with = "read_ids")]
    ids: Vec<CheckpointId>,
    mac: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RequestedWork<'a> {
    Delete(&'a SessionId),
    FencedArchive(&'a SessionId),
}

pub(super) struct CheckpointCleanup {
    retired: Vec<RetiredCheckpoints>,
    more_for: Option<SessionId>,
    legacy: Option<(Dir, String)>,
}

fn optional_dir(parent: &Dir, name: &str) -> Result<Option<Dir>, SessionStoreError> {
    match parent.open_dir_nofollow(name) {
        Ok(dir) => Ok(Some(dir)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(store_io(error)),
    }
}

// Moving an existing index needs no new inode. Its signed body (or chunk
// manifest) is the crash journal. The cursor is committed by a same-directory
// rename under the sessions lock after the checkpoint renames are durable.
const PAGE: usize = 256;
const RECEIPTS_PER_PASS: usize = 4;
const RECEIPT_BYTES: u64 = 72 * 1024;
const ID_LIMIT: &str = "checkpoint receipt exceeds its ID limit";

// At a Btrfs block quota even renaming an existing index can return EDQUOT.
// Hold a small, physically allocated extent for the next explicit delete.
// Ordinary saves never spend it to publish a new conversation.
#[cfg(target_os = "linux")]
const DELETE_RESERVE: &str = ".deletion-reserve-v1";

#[cfg(target_os = "linux")]
pub(super) fn reserve_deletion_space(directory: &Dir) {
    use cap_std::fs::OpenOptionsExt;
    use rustix::fs::{FallocateFlags, fallocate, fstatfs};

    if !fstatfs(directory)
        .is_ok_and(|fs| fs.f_type == libc::BTRFS_SUPER_MAGIC as rustix::fs::FsWord)
    {
        return;
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    if let Ok(file) = directory.open_with(DELETE_RESERVE, &options)
        && fallocate(&file, FallocateFlags::empty(), 0, 256 * 1024).is_err()
    {
        let _ = directory.remove_file(DELETE_RESERVE);
    }
}

#[cfg(target_os = "linux")]
impl JsonSessionStore {
    pub(super) fn release_deletion_space(&self) -> bool {
        use cap_fs_ext::MetadataExt;
        let Ok(guard) = StoreLock::acquire(&self.directory, true, None) else {
            return false;
        };
        if !self
            .directory
            .symlink_metadata(DELETE_RESERVE)
            .is_ok_and(|m| m.is_file() && m.nlink() == 1)
            || self.directory.remove_file(DELETE_RESERVE).is_err()
        {
            return false;
        }
        drop(guard);
        // Btrfs charges freed extents until the transaction commits. This
        // filesystem-wide sync is needed only on the allocation failure path.
        if let Err(error) = rustix::fs::syncfs(&*self.directory) {
            self.diagnose(format!("could not sync released deletion space: {error}"));
        }
        true
    }
}

struct Journal {
    tag: String,
    id: SessionId,
    offset: usize,
}
impl Journal {
    fn name(&self) -> String {
        format!(".gc.{}.{}.{}", self.offset, self.tag, self.id.as_str())
    }
}

fn journal_name(name: &std::ffi::OsStr) -> Option<Journal> {
    let (offset, rest) = name.to_str()?.strip_prefix(".gc.")?.split_once('.')?;
    let (tag, id) = rest.split_once('.')?;
    if tag.len() != 64 || !tag.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let offset_value = offset.parse::<usize>().ok()?;
    if offset_value.to_string() != offset {
        return None;
    }
    Some(Journal {
        id: SessionId::parse(id).ok()?,
        tag: tag.to_owned(),
        offset: offset_value,
    })
}

pub(super) fn journal_index(name: &std::ffi::OsStr) -> bool {
    journal_name(name).is_some()
}

fn deletion_tag(id: &SessionId, raw: &str) -> Result<String, SessionStoreError> {
    crate::session_integrity::deletion_tag(id.as_str(), raw.as_bytes()).map_err(|error| {
        SessionStoreError::KeyUnavailable {
            detail: error.to_string(),
        }
    })
}

fn fence(id: &SessionId) -> String {
    format!(".dead.{}", id.as_str())
}

impl JsonSessionStore {
    #[cfg(test)]
    fn pending_journal(
        &self,
        preferred: Option<&SessionId>,
    ) -> Result<Option<Journal>, SessionStoreError> {
        Ok(
            match journal::next_work(&self.work_dir()?, preferred.map(RequestedWork::Delete))? {
                Some((_, Work::Record(journal))) => Some(journal),
                _ => None,
            },
        )
    }

    pub(super) fn reserve_fence(&self, id: &SessionId) -> io::Result<()> {
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match self.directory.open_with(fence(id), &options) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(e),
        }
    }

    pub(super) fn was_deleted(&self, id: &SessionId) -> Result<bool, SessionStoreError> {
        match self.directory.symlink_metadata(fence(id)) {
            Ok(_) => return Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(store_io(e)),
        }
        if let Some(markers) = optional_dir(&self.directory, DELETED)? {
            match markers.symlink_metadata(id.as_str()) {
                Ok(_) => return Ok(true),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(store_io(e)),
            }
        }
        journal::contains_session(&self.work_dir()?, id)
    }

    pub(super) fn start_deletion(
        &self,
        id: &SessionId,
        filename: &std::ffi::OsStr,
    ) -> Result<(), SessionStoreError> {
        let queue = self.work_dir()?;
        let tag = read_index(&self.directory, filename)
            .map_err(store_io)
            .and_then(|(raw, large)| {
                if large {
                    return Err(store_io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "index exceeds its byte limit",
                    )));
                }
                deletion_tag(id, &raw)
            });
        let tag = match tag {
            Ok(tag) => tag,
            Err(error) => {
                self.diagnose(format!(
                    "checkpoint and archive cleanup skipped for deleted session {}: {error}",
                    id.as_str()
                ));
                return self.finish_deletion(&self.directory, filename, id, &queue);
            }
        };
        let journal = Journal {
            id: id.clone(),
            tag,
            offset: 0,
        };
        self.directory
            .rename(filename, &queue, journal.name())
            .map_err(store_io)?;
        sync(&queue)?;
        self.sync_indexes()
    }

    fn advance_journal(
        &self,
        queue: &Dir,
        journal: &Journal,
        next: Option<usize>,
    ) -> Result<(), SessionStoreError> {
        let name = journal.name();
        if let Some(offset) = next {
            let next = Journal {
                id: journal.id.clone(),
                tag: journal.tag.clone(),
                offset,
            };
            queue.rename(name, queue, next.name()).map_err(store_io)?;
            sync(queue)
        } else {
            self.finish_deletion(queue, name.as_ref(), &journal.id, queue)
        }
    }

    pub(super) fn queue_rejected_archive(&self, head: &SessionId) -> Result<(), SessionStoreError> {
        self.queue_archive(&self.work_dir()?, head)
    }

    pub(super) fn recover_old_fence(&self, id: &SessionId) -> Result<(), SessionStoreError> {
        self.migrate_nonempty_fence(&self.work_dir()?, id)
            .map(|_| ())
    }

    // The rejected writer owns a host-sealed snapshot. Remember its candidates
    // before returning Deleted; the live reference scan still decides ownership.
    pub(super) fn queue_rejected_checkpoints(
        &self,
        ids: &[CheckpointId],
    ) -> Result<(), SessionStoreError> {
        if ids.is_empty() {
            return Ok(());
        }
        let Some(storage) = optional_dir(&self.state, "checkpoints")? else {
            return Ok(());
        };
        self.queue_checkpoint_ids(ids, Some(&storage))
    }

    fn queue_checkpoint_ids(
        &self,
        ids: &[CheckpointId],
        storage: Option<&Dir>,
    ) -> Result<(), SessionStoreError> {
        let markers = crate::pinned_dir::owned_child(&self.directory, DELETED).map_err(store_io)?;
        let pending = crate::pinned_dir::owned_child(&markers, PENDING).map_err(store_io)?;
        for group in ids.chunks(PAGE) {
            let ids: Vec<_> = group
                .iter()
                .filter(|id| {
                    id.0.len() <= 255
                        && crate::checkpoint::is_snapshot_name(&id.0)
                        && !storage.is_some_and(|dir| {
                            dir.symlink_metadata(&id.0)
                                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
                        })
                })
                .cloned()
                .collect();
            if ids.is_empty() {
                continue;
            }
            queue_page(&pending, ids)?;
        }
        #[cfg(unix)]
        markers
            .open(".")
            .and_then(|file| file.sync_all())
            .map_err(store_io)?;
        self.sync_indexes()
    }

    pub(super) fn sync_indexes(&self) -> Result<(), SessionStoreError> {
        #[cfg(unix)]
        self.directory
            .open(".")
            .and_then(|file| file.sync_all())
            .map_err(store_io)?;
        Ok(())
    }

    pub(super) fn checkpoint_cleanup(
        &self,
        preferred: Option<RequestedWork<'_>>,
        guard: &StoreLock,
    ) -> Option<CheckpointCleanup> {
        if !self.is_primary() {
            return None;
        }
        let mut cleanup = CheckpointCleanup {
            retired: Vec::new(),
            more_for: None,
            legacy: None,
        };
        if let Err(error) = self.process_journal(preferred, guard, &mut cleanup) {
            self.diagnose(format!("checkpoint cleanup skipped: {error}"));
        }
        if cleanup.more_for.is_some()
            && let Some(RequestedWork::Delete(id)) = preferred
        {
            cleanup.more_for = Some(id.clone());
        }
        if let Err(error) = self.process_receipts(guard, &mut cleanup) {
            self.diagnose(format!("checkpoint cleanup skipped: {error}"));
        }
        Some(cleanup)
    }

    fn process_journal(
        &self,
        preferred: Option<RequestedWork<'_>>,
        guard: &StoreLock,
        cleanup: &mut CheckpointCleanup,
    ) -> Result<(), SessionStoreError> {
        let queue = self.work_dir()?;
        let Some((name, item)) = journal::next_work(&queue, preferred)? else {
            return Ok(());
        };
        sync(&queue)?;
        self.sync_indexes()?;
        let work = match item {
            Work::Erase(id) => return self.finish_erasing(&queue, &id),
            Work::Archive { id, tag } => {
                if journal::archive_tag(&id)? != tag {
                    queue
                        .rename(&name, &queue, format!(".invalid.{}", uuid::Uuid::new_v4()))
                        .map_err(store_io)?;
                    return Err(SessionStoreError::AuthenticationFailed { path: name });
                }
                self.reclaim_archive_head(&id, guard)?;
                queue.remove_file(&name).map_err(store_io)?;
                return sync(&queue);
            }
            Work::Record(work) => work,
        };
        let (raw, oversized) = read_index(&queue, name.as_ref()).map_err(store_io)?;
        let tag = match deletion_tag(&work.id, &raw) {
            Err(error @ SessionStoreError::KeyUnavailable { .. })
                if matches!(preferred, Some(RequestedWork::Delete(_))) =>
            {
                self.diagnose(format!(
                    "checkpoint and archive cleanup skipped for deleted session {}: {error}",
                    work.id.as_str()
                ));
                return self.advance_journal(&queue, &work, None);
            }
            result => result?,
        };
        if oversized || tag != work.tag {
            if matches!(preferred, Some(RequestedWork::Delete(_))) {
                self.diagnose(format!("checkpoint and archive cleanup skipped for deleted session {}: unverified index", work.id.as_str()));
                return self.advance_journal(&queue, &work, None);
            }
            // Retain the owner association until an explicit delete can erase
            // these bytes. A quarantine under a random name would lose it.
            return Err(SessionStoreError::AuthenticationFailed { path: name });
        }
        let record = match self.decode_index(&self.root.join(&name), raw, false, None) {
            Ok((record, _)) => record,
            Err(
                error @ (SessionStoreError::Io { .. }
                | SessionStoreError::AllocationFailed { .. }
                | SessionStoreError::KeyUnavailable { .. }),
            ) => return Err(error),
            Err(error) => {
                self.diagnose(format!(
                    "checkpoint and archive cleanup skipped for deleted session {}: {error}",
                    work.id.as_str()
                ));
                return self.advance_journal(&queue, &work, None);
            }
        };
        let remaining = record.checkpoints.get(work.offset..).unwrap_or_default();
        let next = (remaining.len() > PAGE).then(|| work.offset + PAGE);
        let ids: Vec<_> = remaining
            .iter()
            .take(PAGE)
            .map(|point| point.id.storage_id())
            .collect();
        if !ids.is_empty() {
            let defer = match self.retire_candidates(ids.iter().cloned().collect(), guard) {
                Ok(Some(batch)) => {
                    let defer = !batch.retirement_complete();
                    let bootstrap = batch.freed_lock_space;
                    cleanup.retired.push(batch);
                    if bootstrap {
                        cleanup.more_for = Some(work.id);
                        return Ok(());
                    }
                    defer
                }
                Ok(None) => false,
                Err(error) => {
                    self.diagnose(format!("checkpoint cleanup deferred: {error}"));
                    true
                }
            };
            if defer {
                // Never retain the transcript merely because restore holds a
                // checkpoint lock. Persist only the authenticated candidate IDs.
                self.queue_checkpoint_ids(&ids, None)?;
            }
        }
        if next.is_none()
            && let Some(head) = archive_id(&record.entries)?
        {
            self.reclaim_archive_head(&head, guard)?;
        }
        self.advance_journal(&queue, &work, next)?;
        if next.is_some() {
            cleanup.more_for = Some(work.id);
        }
        Ok(())
    }

    fn process_receipts(
        &self,
        guard: &StoreLock,
        cleanup: &mut CheckpointCleanup,
    ) -> Result<(), SessionStoreError> {
        let mut candidates = BTreeSet::new();
        let pending = match optional_dir(&self.directory, DELETED)? {
            Some(dir) => optional_dir(&dir, PENDING)?,
            None => None,
        };
        let mut receipts = Vec::new();
        let mut legacy = None;
        if let Some(dir) = &pending {
            let names = crate::pinned_dir::rotating_names(
                dir,
                ".receipt-cursor-v1",
                RECEIPTS_PER_PASS,
                |_, name| Ok(name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit())),
            )
            .map_err(store_io)?;
            for name in names {
                let key = name.as_str();
                match read_receipt(dir, key) {
                    Ok(Some(receipt)) => {
                        candidates.extend(receipt.ids);
                        receipts.push(name);
                    }
                    Ok(None) => {}
                    Err(error)
                        if matches!(&error, SessionStoreError::TooLarge { .. })
                            || matches!(&error, SessionStoreError::Serialization { message } if message.contains(ID_LIMIT)) =>
                    {
                        if legacy.is_none() {
                            legacy = Some((dir.try_clone().map_err(store_io)?, key.to_owned()));
                        }
                    }
                    Err(error) => {
                        self.diagnose(format!("checkpoint cleanup receipt {key} skipped: {error}"));
                        // Quarantine invalid data so it cannot starve later valid work.
                        if matches!(
                            error,
                            SessionStoreError::AuthenticationFailed { .. }
                                | SessionStoreError::Serialization { .. }
                                | SessionStoreError::TooLarge { .. }
                        ) {
                            let _ = dir.rename(&name, dir, format!(".invalid.{key}"));
                        }
                    }
                }
            }
        }
        if !receipts.is_empty() {
            self.sync_indexes()?;
        }
        cleanup.legacy = legacy;
        if (!candidates.is_empty() || cleanup.retired.is_empty())
            && let Some(batch) = self.retire_candidates(candidates, guard)?
        {
            let complete = batch.retirement_complete();
            cleanup.retired.push(batch);
            if !complete {
                return Ok(());
            }
        }
        if let Some(dir) = pending
            && !receipts.is_empty()
        {
            for name in receipts {
                if let Err(e) = dir.remove_file(name)
                    && e.kind() != io::ErrorKind::NotFound
                {
                    return Err(store_io(e));
                }
            }
            sync(&dir)?;
        }
        Ok(())
    }

    fn retire_candidates(
        &self,
        mut candidates: BTreeSet<CheckpointId>,
        guard: &StoreLock,
    ) -> Result<Option<RetiredCheckpoints>, SessionStoreError> {
        let storage = match self.state.open_dir_nofollow("checkpoints") {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if !candidates.is_empty() {
                    let current = self.state.open_dir_nofollow("sessions").map_err(store_io)?;
                    if !crate::pinned_dir::same_directory(&current, &self.directory)
                        .map_err(store_io)?
                    {
                        return Err(store_io(io::Error::other(
                            "sessions directory was replaced",
                        )));
                    }
                }
                return Ok(None);
            }
            Err(e)
                if candidates.is_empty()
                    && matches!(
                        e.kind(),
                        io::ErrorKind::NotADirectory | io::ErrorKind::PermissionDenied
                    ) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(store_io(e)),
        };
        if !candidates.is_empty() {
            use cap_fs_ext::MetadataExt;
            // Retirement renames using filesystem lookup. Mark that same object,
            // including references using another casing on APFS or NTFS.
            let identity = |id: &CheckpointId| -> Result<Option<(u64, u64)>, SessionStoreError> {
                if !crate::checkpoint::is_snapshot_name(&id.0) {
                    return Ok(None);
                }
                match storage.symlink_metadata(&id.0) {
                    Ok(meta) => Ok(meta.is_dir().then(|| (meta.dev(), meta.ino()))),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(store_io(e)),
                }
            };
            let mut by_object = std::collections::HashMap::<_, Vec<_>>::new();
            for id in std::mem::take(&mut candidates) {
                if let Some(object) = identity(&id)? {
                    by_object.entry(object).or_default().push(id.clone());
                    candidates.insert(id);
                }
            }
            if candidates.is_empty() {
                return Ok(None);
            }
            for entry in self.directory.entries().map_err(store_io)? {
                let Some(name) =
                    reference_file_name(&self.directory, entry.map_err(store_io)?.file_name())
                else {
                    continue;
                };
                let (record, _) = self.read_while_locked(&self.root.join(name), None)?;
                for point in &record.checkpoints {
                    let snapshot = point.id.storage_id();
                    candidates.remove(&snapshot);
                    if let Some(object) = identity(&snapshot)?
                        && let Some(aliases) = by_object.remove(&object)
                    {
                        for alias in aliases {
                            candidates.remove(&alias);
                        }
                    }
                }
                if candidates.is_empty() {
                    return Ok(None);
                }
            }
        }
        CheckpointStore::retire_unreferenced(
            storage,
            &self.state,
            &self.directory,
            guard,
            &candidates,
            |line| self.diagnose(line),
        )
        .map_err(|e| store_io(io::Error::other(e.to_string())))
    }

    pub(super) fn purge_after_allocation_failure(&self) {
        let retired = StoreLock::acquire(&self.directory, true, None)
            .and_then(|guard| self.retire_candidates(BTreeSet::new(), &guard));
        match retired {
            Ok(Some(batch)) => {
                batch.purge(|line| self.diagnose(line));
            }
            Ok(None) => {}
            Err(e) => self.diagnose(format!("checkpoint purge after allocation failure: {e}")),
        }
    }

    pub(super) fn confirm_deletion(&self, id: &SessionId) -> Result<(), SessionStoreError> {
        let _guard = StoreLock::acquire(&self.directory, true, None)?;
        let incomplete = |detail| SessionStoreError::DeletionIncomplete {
            id: id.as_str().to_owned(),
            detail,
        };
        if journal::contains_session(&self.work_dir()?, id)? {
            return Err(incomplete(
                "the transcript is still in the deletion journal".into(),
            ));
        }
        chunks::collect(&self.directory).map_err(|error| incomplete(error.to_string()))
    }

    pub(super) fn finish_checkpoint_cleanup(
        &self,
        cleanup: Option<CheckpointCleanup>,
    ) -> Option<SessionId> {
        let cleanup = cleanup?;
        for batch in cleanup.retired {
            let bootstrap = batch.freed_lock_space;
            if !batch.purge(|line| self.diagnose(line)) && bootstrap {
                return None;
            }
        }
        if let Some((dir, name)) = cleanup.legacy
            && let Err(error) = legacy::repaginate(self, &dir, &name)
        {
            self.diagnose(format!("legacy checkpoint cleanup receipt {name}: {error}"));
        }
        cleanup.more_for
    }
}

fn queue_page(pending: &Dir, ids: Vec<CheckpointId>) -> Result<(), SessionStoreError> {
    let hash = ring::digest::digest(
        &ring::digest::SHA256,
        &serde_json::to_vec(&ids).expect("strings serialize"),
    );
    let name = uuid::Uuid::from_bytes(hash.as_ref()[..16].try_into().expect("SHA-256 digest"))
        .simple()
        .to_string();
    if let Ok(Some(queued)) = read_receipt(pending, &name)
        && queued.ids == ids
    {
        return Ok(());
    }
    let mac = crate::session_integrity::sign_checkpoint_receipt(&name, &ids).map_err(|error| {
        SessionStoreError::KeyUnavailable {
            detail: error.to_string(),
        }
    })?;
    let bytes = serde_json::to_vec(&Receipt { ids, mac })
        .map_err(io::Error::other)
        .map_err(store_io)?;
    write_atomic_in(pending, name.as_ref(), &bytes).map_err(store_io)?;
    Ok(())
}

fn read_receipt(dir: &Dir, name: &str) -> Result<Option<Receipt>, SessionStoreError> {
    let (body, oversized) = match read_index_bounded(dir, name.as_ref(), RECEIPT_BYTES) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result.map_err(store_io)?,
    };
    if oversized {
        return Err(SessionStoreError::TooLarge {
            path: name.to_owned(),
            bytes: RECEIPT_BYTES + 1,
            limit: RECEIPT_BYTES,
        });
    }
    let receipt: Receipt =
        serde_json::from_str(&body).map_err(|error| SessionStoreError::Serialization {
            message: error.to_string(),
        })?;
    if !crate::session_integrity::verify_checkpoint_receipt(name, &receipt.ids, &receipt.mac)
        .map_err(|e| SessionStoreError::KeyUnavailable {
            detail: e.to_string(),
        })?
    {
        return Err(SessionStoreError::AuthenticationFailed {
            path: name.to_owned(),
        });
    }
    Ok(Some(receipt))
}

fn read_ids<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<CheckpointId>, D::Error> {
    struct Ids;
    impl<'de> serde::de::Visitor<'de> for Ids {
        type Value = Vec<CheckpointId>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a bounded page of checkpoint IDs")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            use serde::de::Error;
            let mut ids = Vec::new();
            while let Some(id) = seq.next_element::<&str>()? {
                if ids.len() == PAGE || id.len() > 255 {
                    return Err(A::Error::custom(ID_LIMIT));
                }
                ids.push(CheckpointId(id.to_owned()));
            }
            Ok(ids)
        }
    }
    deserializer.deserialize_seq(Ids)
}

#[cfg(test)]
mod tests;
