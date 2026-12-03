use super::*;

impl CheckpointStore {
    /// Report the available bytes once per low-space episode on the volume
    /// that actually contains the checkpoints. A failed probe is advisory.
    pub(crate) fn low_space_warning(&self) -> Option<u64> {
        let (available, capacity) = volume_space(&self.storage_root)?;
        new_low_space_warning(&self.low_space_warned, available, capacity).then_some(available)
    }

    /// Measure one published checkpoint's regular files without following links.
    /// Older checkpoints can be measured on demand without rewriting the session.
    pub fn measure_logical_bytes(
        &self,
        id: &CheckpointId,
        cancel: &CancellationToken,
    ) -> Result<u64, ToolError> {
        validate_checkpoint_id(id)?;
        let point = fork::OpenCheckpoint::open(self.open_storage()?, id, Some(cancel))?;
        let bytes = logical_bytes(&point.source, cancel)
            .map_err(|error| checkpoint_error("measure checkpoint", error))?;
        point.verify_publication(id)?;
        Ok(bytes)
    }
}

fn new_low_space_warning(warned: &AtomicBool, available: u64, capacity: u64) -> bool {
    // Scale down on small volumes so a nearly empty volume never warns.
    let low = available < (5u64 << 30).min(capacity / 20);
    let already_warned = warned.swap(low, Ordering::Relaxed);
    low && !already_warned
}

#[cfg(unix)]
fn volume_space(path: &Path) -> Option<(u64, u64)> {
    let stat = rustix::fs::statvfs(path).ok()?;
    let unit = if stat.f_frsize == 0 {
        stat.f_bsize
    } else {
        stat.f_frsize
    };
    Some((
        stat.f_bavail.saturating_mul(unit),
        stat.f_blocks.saturating_mul(unit),
    ))
}

#[cfg(windows)]
fn volume_space(path: &Path) -> Option<(u64, u64)> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let path: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let (mut available, mut capacity) = (0, 0);
    // The path is NUL-terminated. Both output pointers remain writable for the call.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut available,
            &mut capacity,
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some((available, capacity))
}

#[cfg(not(any(unix, windows)))]
fn volume_space(_path: &Path) -> Option<(u64, u64)> {
    None
}

fn logical_bytes(root: &Dir, cancel: &CancellationToken) -> io::Result<u64> {
    let mut pending = vec![PathBuf::new()];
    let mut bytes = 0u64;
    while let Some(path) = pending.pop() {
        if cancel.is_cancelled() {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        let dir = crate::pinned_dir::open_relative(root, &path)?;
        for entry in dir.entries()? {
            if cancel.is_cancelled() {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            let entry = entry?;
            let metadata = entry.metadata()?;
            if metadata.is_dir() {
                pending.push(path.join(entry.file_name()));
            } else if metadata.is_file() {
                bytes = bytes.saturating_add(metadata.len());
            }
        }
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_space_warns_once_until_the_volume_recovers() {
        let warned = AtomicBool::new(false);
        const GIB: u64 = 1 << 30;
        assert!(!new_low_space_warning(&warned, GIB, 2 * GIB));
        assert!(new_low_space_warning(&warned, 2 * GIB, 500 * GIB));
        assert!(!new_low_space_warning(&warned, GIB, 500 * GIB));
        assert!(!new_low_space_warning(&warned, 5 * GIB, 500 * GIB));
        assert!(new_low_space_warning(&warned, GIB / 32, 2 * GIB));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn reads_the_volume_containing_checkpoint_storage() {
        let ws = tempfile::tempdir().unwrap();
        let store = CheckpointStore::new(ws.path()).unwrap();
        let (available, capacity) = volume_space(&store.storage_root).unwrap();
        assert!(capacity > 0 && available <= capacity);
    }

    #[test]
    fn legacy_size_counts_captured_cache_and_does_not_follow_links() {
        let ws = tempfile::tempdir().unwrap();
        let store = CheckpointStore::new(ws.path()).unwrap();
        let id = CheckpointId("before_turn_1".into());
        let snapshot = store.storage_root.join(&id.0);
        let cache = snapshot.join("sub/.turbo/cache");
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("artifact"), b"cached").unwrap();
        fs::write(snapshot.join("source"), b"data").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(ws.path(), snapshot.join("link")).unwrap();
        let cancel = CancellationToken::new();
        assert_eq!(store.measure_logical_bytes(&id, &cancel).unwrap(), 10);
        cancel.cancel();
        assert!(store.measure_logical_bytes(&id, &cancel).is_err());
    }
}
