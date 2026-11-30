//! Pending work lives apart from retained sessions and their permanent fences.
//! All operations here run under the primary store's exclusive lock.
use super::*;

pub(in crate::session_store::json) const WORK: &str = ".deletion-work";
const CURSOR: &str = ".deletion-cursor-v1";

pub(super) enum Work {
    Record(Journal),
    Erase(SessionId),
    Archive { id: SessionId, tag: String },
}

impl Work {
    fn parse(name: &std::ffi::OsStr) -> Option<Self> {
        if let Some(journal) = journal_name(name) {
            return Some(Self::Record(journal));
        }
        let name = name.to_str()?;
        if let Some(id) = name.strip_prefix(".erase.") {
            return Some(Self::Erase(SessionId::parse(id).ok()?));
        }
        let (tag, id) = name.strip_prefix(".archive.")?.split_once('.')?;
        if tag.len() != 64 || !tag.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        Some(Self::Archive {
            id: SessionId::parse(id).ok()?,
            tag: tag.to_owned(),
        })
    }

    pub(super) fn owner(&self) -> Option<&SessionId> {
        match self {
            Self::Record(journal) => Some(&journal.id),
            Self::Erase(id) => Some(id),
            Self::Archive { .. } => None,
        }
    }
}

pub(super) fn sync(dir: &Dir) -> Result<(), SessionStoreError> {
    #[cfg(unix)]
    dir.open(".").and_then(|f| f.sync_all()).map_err(store_io)?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

impl JsonSessionStore {
    pub(in crate::session_store::json) fn same_deleted_id(
        &self,
        left: &SessionId,
        right: &SessionId,
    ) -> Result<bool, SessionStoreError> {
        if left == right {
            return Ok(true);
        }
        if !left.as_str().eq_ignore_ascii_case(right.as_str()) {
            return Ok(false);
        }
        if same_entry(&self.directory, &fence(left), &fence(right)).map_err(store_io)? {
            return Ok(true);
        }
        if let Some(legacy) = optional_dir(&self.directory, DELETED)?
            && same_entry(&legacy, left.as_str(), right.as_str()).map_err(store_io)?
        {
            return Ok(true);
        }
        let queue = self.work_dir()?;
        if let Some((name, work)) = requested_work(&queue, RequestedWork::Delete(left))? {
            return owned_by(&queue, &name, &work, right).map_err(store_io);
        }
        Ok(false)
    }

    pub(in crate::session_store::json) fn work_dir(&self) -> Result<Dir, SessionStoreError> {
        let queue = match self.directory.open_dir_nofollow(WORK) {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                match crate::pinned_dir::owned_child(&self.directory, WORK) {
                    Ok(dir) => dir,
                    // A pre-queue collection can be completely inode-exhausted.
                    // Rename in its existing directory until space becomes available.
                    Err(e) if crate::pinned_dir::allocation_failed(&e) => {
                        return self.directory.try_clone().map_err(store_io);
                    }
                    Err(e) => return Err(store_io(e)),
                }
            }
            Err(e) => return Err(store_io(e)),
        };
        match queue.symlink_metadata(CURSOR) {
            Ok(meta) if meta.is_file() => return Ok(queue),
            Ok(_) => return Err(store_io(io::Error::other("invalid deletion queue cursor"))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(store_io(e)),
        }
        // Replay interrupted migrations before declaring the new layout ready.
        // Repeat the scan if a directory iterator skipped an entry across a rename.
        loop {
            let mut moved = false;
            for entry in self.directory.entries().map_err(store_io)? {
                let entry = entry.map_err(store_io)?;
                let name = entry.file_name();
                if Work::parse(&name).is_some() {
                    self.directory
                        .rename(&name, &queue, &name)
                        .map_err(store_io)?;
                    moved = true;
                } else if let Some(id) = name.to_str().and_then(|n| n.strip_prefix(".dead."))
                    && let Ok(id) = SessionId::parse(id)
                {
                    moved |= self.migrate_nonempty_fence(&queue, &id)?;
                }
            }
            if !moved {
                break;
            }
        }
        sync(&queue)?;
        self.sync_indexes()?;
        // On a full legacy store the directory may exist without a cursor.
        match write_atomic_in(&queue, CURSOR.as_ref(), b"") {
            Ok(()) => {}
            Err(e) if crate::pinned_dir::allocation_failed(&e) => {}
            Err(e) => return Err(store_io(e)),
        }
        Ok(queue)
    }

    pub(super) fn migrate_nonempty_fence(
        &self,
        queue: &Dir,
        id: &SessionId,
    ) -> Result<bool, SessionStoreError> {
        let name = fence(id);
        match self.directory.symlink_metadata(&name) {
            Ok(meta) if meta.is_file() && meta.len() != 0 => {
                self.directory
                    .rename(name, queue, format!(".erase.{}", id.as_str()))
                    .map_err(store_io)?;
                sync(queue)?;
                self.sync_indexes()?;
                Ok(true)
            }
            Ok(_) => Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(store_io(e)),
        }
    }

    pub(super) fn queue_archive(
        &self,
        queue: &Dir,
        id: &SessionId,
    ) -> Result<(), SessionStoreError> {
        let tag = archive_tag(id)?;
        let name = format!(".archive.{tag}.{}", id.as_str());
        match queue.symlink_metadata(&name) {
            Ok(meta) if meta.is_file() => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                write_atomic_in(queue, name.as_ref(), b"").map_err(store_io)
            }
            Ok(_) => Err(store_io(io::Error::other("invalid archive receipt"))),
            Err(e) => Err(store_io(e)),
        }
    }

    pub(super) fn finish_deletion(
        &self,
        source: &Dir,
        name: &std::ffi::OsStr,
        id: &SessionId,
        queue: &Dir,
    ) -> Result<(), SessionStoreError> {
        match self.reserve_fence(id) {
            Ok(()) => {
                self.sync_indexes()?;
                source.remove_file(name).map_err(store_io)?;
                sync(source)
            }
            Err(e) if crate::pinned_dir::allocation_failed(&e) => {
                let erasing = format!(".erase.{}", id.as_str());
                source.rename(name, queue, &erasing).map_err(store_io)?;
                sync(queue)?;
                sync(source)?;
                self.finish_erasing(queue, id)
            }
            Err(e) => Err(store_io(e)),
        }
    }

    pub(super) fn finish_erasing(
        &self,
        queue: &Dir,
        id: &SessionId,
    ) -> Result<(), SessionStoreError> {
        let name = format!(".erase.{}", id.as_str());
        match self.reserve_fence(id) {
            Ok(()) => {
                self.sync_indexes()?;
                queue.remove_file(name).map_err(store_io)?;
            }
            Err(e) if crate::pinned_dir::allocation_failed(&e) => {
                let mut options = OpenOptions::new();
                options.write(true).follow(FollowSymlinks::No);
                #[cfg(unix)]
                {
                    use cap_std::fs::OpenOptionsExt;
                    options.custom_flags(libc::O_NONBLOCK);
                }
                let file = queue.open_with(&name, &options).map_err(store_io)?;
                let meta = file.metadata().map_err(store_io)?;
                use cap_fs_ext::MetadataExt;
                if !meta.is_file() || meta.nlink() != 1 {
                    return Err(store_io(io::Error::other(
                        "cannot truncate a shared deletion marker",
                    )));
                }
                file.set_len(0)
                    .and_then(|()| file.sync_all())
                    .map_err(store_io)?;
                drop(file);
                queue
                    .rename(name, &self.directory, fence(id))
                    .map_err(store_io)?;
                self.sync_indexes()?;
            }
            Err(e) => return Err(store_io(e)),
        }
        sync(queue)
    }
}

pub(super) fn archive_tag(id: &SessionId) -> Result<String, SessionStoreError> {
    crate::session_integrity::deletion_tag("cleanup/archive", id.as_str().as_bytes()).map_err(|e| {
        SessionStoreError::KeyUnavailable {
            detail: e.to_string(),
        }
    })
}

// The same inode can also have two separately named hard links on a
// case-sensitive volume. Inspect the actual spellings only in that rare case.
fn same_entry(dir: &Dir, left: &str, right: &str) -> io::Result<bool> {
    use cap_fs_ext::MetadataExt;
    let lookup = |name| match dir.symlink_metadata(name) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    };
    let (Some(a), Some(b)) = (lookup(left)?, lookup(right)?) else {
        return Ok(false);
    };
    if !crate::pinned_dir::same_file(&a, &b) {
        return Ok(false);
    }
    if a.nlink() <= 1 || left == right {
        return Ok(true);
    }
    let mut exact_left = false;
    let mut exact_right = false;
    for entry in dir.entries()? {
        let name = entry?.file_name();
        exact_left |= name == left;
        exact_right |= name == right;
        if exact_left && exact_right {
            return Ok(false);
        }
    }
    Ok(true)
}

// The journal suffix is the user-supplied ID. Ask this volume whether the
// alternative spelling denotes this entry, including during inode exhaustion
// when a legacy store cannot create the permanent fence yet.
fn owned_by(queue: &Dir, name: &str, work: &Work, id: &SessionId) -> io::Result<bool> {
    let Some(owner) = work.owner() else {
        return Ok(false);
    };
    if owner == id {
        return Ok(true);
    }
    if !owner.as_str().eq_ignore_ascii_case(id.as_str()) {
        return Ok(false);
    }
    let prefix = name
        .strip_suffix(owner.as_str())
        .expect("validated journal suffix");
    let alternate = format!("{prefix}{}", id.as_str());
    same_entry(queue, name, &alternate)
}

fn requested_work(
    queue: &Dir,
    preferred: RequestedWork<'_>,
) -> Result<Option<(String, Work)>, SessionStoreError> {
    for entry in queue.entries().map_err(store_io)? {
        let name = entry.map_err(store_io)?.file_name();
        let Some(work) = Work::parse(&name) else {
            continue;
        };
        let name = name.into_string().expect("validated work name");
        let matches = match preferred {
            RequestedWork::Delete(id) => owned_by(queue, &name, &work, id).map_err(store_io)?,
            RequestedWork::FencedArchive(head) => {
                matches!(&work, Work::Archive { id, .. } if id == head)
            }
        };
        if matches {
            return Ok(Some((name, work)));
        }
    }
    Ok(None)
}

pub(super) fn next_work(
    queue: &Dir,
    preferred: Option<RequestedWork<'_>>,
) -> Result<Option<(String, Work)>, SessionStoreError> {
    if let Some(preferred) = preferred {
        // A retry of an explicit delete must only acknowledge its own transcript.
        return requested_work(queue, preferred);
    }
    let names = crate::pinned_dir::rotating_names(queue, CURSOR, 1, |_, name| {
        Ok(Work::parse(name.as_ref()).is_some())
    })
    .map_err(store_io)?;
    Ok(names.into_iter().next().map(|name| {
        let work = Work::parse(name.as_ref()).expect("selected work name");
        (name, work)
    }))
}

pub(super) fn contains_session(queue: &Dir, id: &SessionId) -> Result<bool, SessionStoreError> {
    Ok(requested_work(queue, RequestedWork::Delete(id))?.is_some())
}
