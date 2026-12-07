//! All cooperating stores share this permanent lock inode. Each operation
//! opens its own handle, including separate operations in the same process.

use super::*;

const LOCK_FILE: &str = ".store.lock";

#[derive(Debug)]
pub(crate) struct StoreLock(std::fs::File);

impl StoreLock {
    fn open(
        directory: &Dir,
        name: &str,
        exclusive: bool,
        create_missing: bool,
    ) -> std::io::Result<std::fs::File> {
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(exclusive)
            .follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NONBLOCK);
        }
        let file = match directory.open_with(name, &options) {
            Err(error) if create_missing && error.kind() == std::io::ErrorKind::NotFound => {
                let mut create = options.clone();
                create.write(true).create_new(true);
                match directory.open_with(name, &create) {
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                        directory.open_with(name, &options)
                    }
                    result => result,
                }
            }
            result => result,
        }?;
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::other("session lock is not a regular file"));
        }
        Ok(file.into_std())
    }

    pub(crate) fn reserve_checkpoint_cleanup(storage: &Dir) -> std::io::Result<()> {
        Self::open(storage, LOCK_FILE, false, true)?;
        Self::provision_purge(storage)
    }

    pub(crate) fn provision_purge(directory: &Dir) -> std::io::Result<()> {
        Self::open(directory, ".purge.lock", false, true).map(drop)
    }

    #[cfg(test)]
    pub(crate) fn try_exclusive(directory: &Dir) -> Result<Self, SessionStoreError> {
        Self::try_named_exclusive(directory, LOCK_FILE)
            .map_err(store_io)?
            .ok_or_else(|| store_io(std::io::Error::other("checkpoint storage is busy")))
    }

    pub(crate) fn try_named_exclusive(
        directory: &Dir,
        name: &str,
    ) -> std::io::Result<Option<Self>> {
        let file = Self::open(directory, name, true, true)?;
        Self::try_single_link(file)
    }

    fn try_single_link(file: std::fs::File) -> std::io::Result<Option<Self>> {
        use cap_fs_ext::MetadataExt;
        if cap_std::fs::Metadata::from_file(&file)?.nlink() != 1 {
            return Err(std::io::Error::other(
                "cleanup lock file has multiple hard links",
            ));
        }
        match file.try_lock() {
            Ok(()) => Ok(Some(Self(file))),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(error),
        }
    }

    pub(crate) fn checkpoint_for_cleanup(directory: &Dir) -> std::io::Result<Self> {
        Self::try_named_exclusive(directory, LOCK_FILE)?
            .ok_or_else(|| std::io::Error::other("checkpoint storage is busy"))
    }

    pub(crate) fn file(&self) -> &std::fs::File {
        &self.0
    }

    /// Legacy collections may have no lock file and may now be read-only.
    pub(crate) fn shared_checkpoint(
        directory: &Dir,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Option<Self>, SessionStoreError> {
        match Self::open(directory, LOCK_FILE, false, true) {
            Ok(file) => Self::lock(file, false, Some(cancel)).map(Some),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
                ) || crate::pinned_dir::allocation_failed(&error) =>
            {
                // Only a genuinely absent lock on non-writable storage permits
                // a lockless read. An unreadable existing lock still protects writers.
                match Self::open(directory, LOCK_FILE, false, false) {
                    Ok(file) => Self::lock(file, false, Some(cancel)).map(Some),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(error) => Err(store_io(error)),
                }
            }
            Err(error) => Err(store_io(error)),
        }
    }

    pub(crate) fn acquire(
        directory: &Dir,
        exclusive: bool,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<Self, SessionStoreError> {
        Self::lock(
            Self::open(directory, LOCK_FILE, exclusive, true).map_err(store_io)?,
            exclusive,
            cancel,
        )
    }

    /// Check the opened inode before a nested acquisition. Checking a pathname
    /// and then reopening it could block on our own primary lock after a rename.
    pub(super) fn acquire_after(
        held: &Self,
        directory: &Dir,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<Self, SessionStoreError> {
        let file = Self::open(directory, LOCK_FILE, true, true).map_err(store_io)?;
        let meta = cap_std::fs::Metadata::from_file;
        if crate::pinned_dir::same_file(
            &meta(held.file()).map_err(store_io)?,
            &meta(&file).map_err(store_io)?,
        ) {
            return Err(store_io(std::io::Error::other(
                "sessions and archives share a lock file",
            )));
        }
        Self::lock(file, true, cancel)
    }

    fn lock(
        file: std::fs::File,
        exclusive: bool,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<Self, SessionStoreError> {
        if let Some(cancel) = cancel {
            loop {
                check_scan_cancelled(cancel)?;
                let result = if exclusive {
                    file.try_lock()
                } else {
                    file.try_lock_shared()
                };
                match result {
                    Ok(()) => break,
                    Err(std::fs::TryLockError::WouldBlock) => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(std::fs::TryLockError::Error(error)) => return Err(store_io(error)),
                }
            }
        } else if exclusive {
            file.lock().map_err(store_io)?;
        } else {
            file.lock_shared().map_err(store_io)?;
        }
        Ok(Self(file))
    }
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        // Also release a description temporarily inherited by a concurrent fork.
        let _ = self.0.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_and_repeat_exports_respect_an_active_destination_writer() {
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let store = JsonSessionStore::for_workspace(source.path()).unwrap();
        let mut record = SessionRecord::new(store.workspace.clone(), "system");
        store.save(&mut record).unwrap();
        let target = JsonSessionStore::for_workspace(dest.path()).unwrap();
        let exported = store.export_bundle(&record.id, dest.path()).unwrap();
        let mut runtime = target.clone();
        runtime.claim_writer(&exported.id, None).unwrap();
        record
            .entries
            .push(Arc::new(crate::SessionEntry::user("updated")));
        store.save(&mut record).unwrap();
        assert!(target.save(&mut exported.clone()).is_err());
        assert!(store.export_bundle(&record.id, dest.path()).is_err());
        assert_eq!(target.load(&exported.id).unwrap(), exported);
        runtime.release_writer();
        assert_eq!(
            store.export_bundle(&record.id, dest.path()).unwrap().id,
            exported.id
        );
    }

    #[test]
    fn retiring_a_runtime_releases_its_writer_while_read_handles_remain() {
        let workspace = tempfile::tempdir().unwrap();
        let mut first = JsonSessionStore::for_workspace(workspace.path()).unwrap();
        let mut next = first.clone();
        let id = SessionId::parse("session").unwrap();
        first.claim_writer(&id, None).unwrap();
        let read_handle = first.clone();
        assert!(next.claim_writer(&id, None).is_err());
        first.release_writer();
        next.claim_writer(&id, None).unwrap();
        assert!(read_handle.live_writer().is_err());
    }

    #[test]
    fn concurrent_first_reader_and_writer_both_acquire_the_lock() {
        for _ in 0..128 {
            let workspace = tempfile::tempdir().unwrap();
            let store = JsonSessionStore::for_workspace(workspace.path()).unwrap();
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    start.wait();
                    StoreLock::acquire(&store.directory, true, None).unwrap();
                });
                start.wait();
                StoreLock::acquire(&store.directory, false, None).unwrap();
            });
        }
    }

    #[cfg(unix)]
    #[test]
    fn reading_an_existing_archive_does_not_require_writable_lock_access() {
        use std::os::unix::fs::PermissionsExt;
        let workspace = tempfile::tempdir().unwrap();
        let store = JsonSessionStore::for_workspace(workspace.path()).unwrap();
        let mut record = SessionRecord::new(workspace.path().to_path_buf(), "system");
        store.save(&mut record).unwrap();
        std::fs::set_permissions(
            store.root.join(LOCK_FILE),
            std::fs::Permissions::from_mode(0o400),
        )
        .unwrap();
        assert_eq!(store.load(&record.id).unwrap(), record);
    }

    #[test]
    fn independent_read_handles_keep_writers_excluded_until_the_last_reader_releases() {
        let workspace = tempfile::tempdir().unwrap();
        let store = JsonSessionStore::for_workspace(workspace.path()).unwrap();
        let first = StoreLock::acquire(&store.directory, false, None).unwrap();
        let second = StoreLock::acquire(&store.directory, false, None).unwrap();
        let writer = store
            .directory
            .open_with(LOCK_FILE, OpenOptions::new().read(true).write(true))
            .unwrap()
            .into_std();
        assert!(matches!(
            writer.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(first);
        assert!(matches!(
            writer.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(second);
        writer.try_lock().unwrap();
        writer.unlock().unwrap();
    }

    #[test]
    fn cancellation_interrupts_a_scan_waiting_for_another_writer() {
        let workspace = tempfile::tempdir().unwrap();
        let store = JsonSessionStore::for_workspace(workspace.path()).unwrap();
        let mut record = SessionRecord::new(workspace.path().to_path_buf(), "system");
        store.save(&mut record).unwrap();
        let writer = StoreLock::acquire(&store.directory, true, None).unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let worker_cancel = cancel.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            result_tx
                .send(store.list_cancellable(&worker_cancel))
                .unwrap();
        });
        started_rx.recv().unwrap();
        assert!(matches!(
            result_rx.recv_timeout(std::time::Duration::from_millis(50)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        cancel.cancel();
        assert!(matches!(
            result_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap(),
            Err(SessionStoreError::Cancelled)
        ));
        // Cancellation returned even though the exclusive writer is still held.
        drop(writer);
        worker.join().unwrap();
    }

    #[test]
    fn cancellation_interrupts_a_load_without_waiting_for_the_writer_to_release() {
        let workspace = tempfile::tempdir().unwrap();
        let store = JsonSessionStore::for_workspace(workspace.path()).unwrap();
        let mut record = SessionRecord::new(workspace.path().to_path_buf(), "system");
        record
            .entries
            .push(Arc::new(crate::SessionEntry::user("resume this session")));
        store.save(&mut record).unwrap();
        let writer = StoreLock::acquire(&store.directory, true, None).unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let worker_cancel = cancel.clone();
        let worker_store = store.clone();
        let id = record.id.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            result_tx
                .send(worker_store.load_cancellable(&id, &worker_cancel))
                .unwrap();
        });
        started_rx.recv().unwrap();
        assert!(matches!(
            result_rx.recv_timeout(std::time::Duration::from_millis(50)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        cancel.cancel();
        assert!(matches!(
            result_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap(),
            Err(SessionStoreError::Cancelled)
        ));
        worker.join().unwrap();
        // A request cancelled before loading must also return while the same
        // writer still holds the directory lock.
        assert!(matches!(
            store.load_cancellable(&record.id, &cancel),
            Err(SessionStoreError::Cancelled)
        ));
        drop(writer);
        assert_eq!(
            store
                .load_cancellable(&record.id, &tokio_util::sync::CancellationToken::new())
                .unwrap(),
            record
        );
    }
}
