use super::*;

impl CheckpointStore {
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
