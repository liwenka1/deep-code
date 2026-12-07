//! Compare the workspace with the last round's published tree. The saved tree
//! is also read, so an externally removed or edited checkpoint is never assumed
//! to contain what the session originally captured.

use super::*;
use std::collections::HashMap;
use std::ffi::OsStr;

#[cfg(target_os = "macos")]
mod apfs;

#[cfg(target_os = "macos")]
type Pairs = std::collections::HashSet<[apfs::FileVersion; 2]>;

#[cfg(target_os = "macos")]
#[derive(Debug, Default)]
pub(super) struct VerifiedFiles {
    snapshot: String,
    pairs: Arc<Pairs>,
}

pub(super) fn match_previous(
    store: &CheckpointStore,
    previous: &CheckpointId,
    cancel: &CancellationToken,
) -> Option<u64> {
    let name = previous.storage_name();
    if cancel.is_cancelled() || !is_snapshot_name(name) {
        return None;
    }
    let storage = store.open_storage().ok()?;
    let _lock = StoreLock::shared_checkpoint(&storage, cancel).ok()??;
    let saved = storage.open_dir_nofollow(name).ok()?;
    // Other sessions may enforce a workspace-wide count cap. Only the newest
    // tree has the retention priority a newly published round would receive.
    for entry in storage.entries().ok()? {
        let entry = entry.ok()?;
        let other = entry.file_name();
        if cancel.is_cancelled() {
            return None;
        }
        if let Some(other) = other.to_str()
            && other != name
            && is_snapshot_name(other)
            && snapshot_timestamp(other) >= snapshot_timestamp(name)
            && entry.file_type().ok()?.is_dir()
        {
            return None;
        }
    }
    let live = crate::pinned_dir::open_canonical(&store.workspace).ok()?;
    let mut files = FileComparison::default();
    #[cfg(target_os = "macos")]
    if let Ok(verified) = store.verified_files.lock()
        && verified.snapshot == name
    {
        files.previous = verified.pairs.clone();
    }
    let bytes = matching_tree(&store.workspace, &live, &saved, cancel, &mut files)?;
    let published = store.open_storage().ok()?.open_dir_nofollow(name).ok()?;
    if !crate::pinned_dir::same_directory(&saved, &published).ok()? || cancel.is_cancelled() {
        return None;
    }
    #[cfg(target_os = "macos")]
    if let Ok(mut verified) = store.verified_files.lock() {
        *verified = VerifiedFiles {
            snapshot: name.to_owned(),
            pairs: Arc::new(files.confirmed),
        };
    }
    Some(bytes)
}

fn matching_tree(
    workspace: &Path,
    live: &Dir,
    saved: &Dir,
    cancel: &CancellationToken,
    files: &mut FileComparison,
) -> Option<u64> {
    let mut pending = vec![PathBuf::new()];
    let mut total = 0u64;
    let mut visited = 0;
    let mut saved_entries = 0;
    while let Some(path) = pending.pop() {
        let live = crate::pinned_dir::open_relative(live, &path).ok()?;
        let saved = crate::pinned_dir::open_relative(saved, &path).ok()?;
        // Compare names exactly even on a case-insensitive volume. Unmatched
        // saved entries also catch deletions and older capture policies.
        let mut remaining = HashMap::new();
        for entry in saved.entries().ok()? {
            saved_entries += 1;
            if cancel.is_cancelled() || saved_entries > MAX_SNAPSHOT_ENTRIES {
                return None;
            }
            let entry = entry.ok()?;
            remaining.insert(entry.file_name(), entry.file_type().ok()?);
        }
        for entry in live.entries().ok()? {
            if cancel.is_cancelled() {
                return None;
            }
            let entry = entry.ok()?;
            let name = entry.file_name();
            let kind = entry.file_type().ok()?;
            let relative = path.join(&name);
            if skip_capture(&relative, kind.is_dir(), || Ok(&live)).ok()? {
                continue;
            }
            visited += 1;
            if visited > MAX_SNAPSHOT_ENTRIES {
                return None;
            }
            match classify(kind.is_symlink(), kind.is_dir(), kind.is_file()) {
                Entry::Uncapturable => continue,
                Entry::Dir if remaining.remove(&name)?.is_dir() => pending.push(relative),
                Entry::Symlink if remaining.remove(&name)?.is_symlink() => {
                    let target = live.read_link_contents(&name).ok()?;
                    let captured = links::rebase(workspace, workspace, &relative, target);
                    if captured.as_os_str() != saved.read_link_contents(&name).ok()?.as_os_str() {
                        return None;
                    }
                }
                Entry::File if remaining.remove(&name)?.is_file() => {
                    total = total.saturating_add(files.same(&live, &saved, &name, cancel)?);
                }
                _ => return None,
            }
        }
        if !remaining.is_empty() {
            return None;
        }
    }
    Some(total)
}

fn open_file(dir: &Dir, name: &OsStr) -> Option<fs::File> {
    use rustix::fs::{Mode, OFlags, openat};
    // `name` is one component returned by readdir on this pinned parent.
    // NOFOLLOW and NONBLOCK still reject a substituted link or avoid waiting
    // on a FIFO; the caller checks the opened file before reading.
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    Some(openat(dir, name, flags, Mode::empty()).ok()?.into())
}

#[derive(Default)]
struct FileComparison {
    buffers: [Vec<u8>; 2],
    #[cfg(target_os = "macos")]
    previous: Arc<Pairs>,
    #[cfg(target_os = "macos")]
    confirmed: Pairs,
}

impl FileComparison {
    fn same(
        &mut self,
        live: &Dir,
        saved: &Dir,
        name: &OsStr,
        cancel: &CancellationToken,
    ) -> Option<u64> {
        use std::os::unix::fs::MetadataExt;
        #[cfg(target_os = "macos")]
        if !self.previous.is_empty()
            && let Some(pair) = apfs::FileVersion::at_pair(live, saved, name)
            && self.previous.contains(&pair)
        {
            self.confirmed.insert(pair);
            return Some(pair[0].length);
        }
        let left = open_file(live, name)?;
        let right = open_file(saved, name)?;
        let a = left.metadata().ok()?;
        let b = right.metadata().ok()?;
        if !a.is_file()
            || !b.is_file()
            || a.len() != b.len()
            || a.mode() != b.mode()
            || (a.dev(), a.ino()) == (b.dev(), b.ino())
        {
            return None;
        }
        #[cfg(target_os = "macos")]
        {
            // Sample the actual open files before proving equality. A later
            // rename or write cannot seed the cache for a different revision.
            let versions = apfs::FileVersion::open_pair(&left, &right);
            apfs::same_metadata(&left, &right)?;
            // Clone IDs are local to the volume that allocated the data.
            if a.dev() == b.dev() && apfs::shared_data(&left, &right) {
                if let Some(pair) = versions {
                    self.confirmed.insert(pair);
                }
                return Some(a.len());
            }
            if a.len() == 0 {
                return Some(a.len());
            }
        }
        // Without a proven shared stream, compare the actual contents.
        use std::io::Read;
        let (mut left, mut right) = (left, right);
        let mut remaining = a.len();
        for buffer in &mut self.buffers {
            buffer.resize(64 * 1024, 0);
        }
        let [a_buf, b_buf] = &mut self.buffers;
        while remaining > 0 {
            if cancel.is_cancelled() {
                return None;
            }
            let n = remaining.min(a_buf.len() as u64) as usize;
            left.read_exact(&mut a_buf[..n]).ok()?;
            right.read_exact(&mut b_buf[..n]).ok()?;
            if a_buf[..n] != b_buf[..n] {
                return None;
            }
            remaining -= n as u64;
        }
        (left.metadata().ok()?.len() == a.len() && right.metadata().ok()?.len() == b.len())
            .then_some(a.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn compares_names_links_permissions_and_the_actual_saved_tree() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let store = CheckpointStore::new(root).unwrap();
        let cancel = CancellationToken::new();
        fs::write(root.join("file"), "123").unwrap();
        fs::create_dir(root.join("empty")).unwrap();
        symlink("file", root.join("link")).unwrap();
        let cache = root.join(".turbo/cache");
        fs::create_dir_all(&cache).unwrap();
        let (point, _) = store.snapshot_created("after_turn").unwrap();
        let matches = || match_previous(&store, &point, &cancel);
        let tree = store.storage_root.join(&point.0);
        fs::write(cache.join("ignored"), "generated").unwrap();
        assert_eq!(matches(), Some(3));
        fs::rename(root.join("empty"), root.join("Empty")).unwrap();
        assert_eq!(matches(), None);
        fs::rename(root.join("Empty"), root.join("empty")).unwrap();
        fs::remove_file(root.join("link")).unwrap();
        symlink("./file", root.join("link")).unwrap();
        assert_eq!(matches(), None);
        fs::remove_file(root.join("link")).unwrap();
        symlink("file", root.join("link")).unwrap();
        let mode = fs::metadata(root.join("file")).unwrap().permissions();
        fs::set_permissions(
            root.join("file"),
            fs::Permissions::from_mode(mode.mode() ^ 0o100),
        )
        .unwrap();
        assert_eq!(matches(), None);
        fs::set_permissions(root.join("file"), mode).unwrap();
        assert_eq!(matches(), Some(3));
        fs::create_dir(tree.join(".turbo/cache")).unwrap();
        assert_eq!(
            matches(),
            None,
            "a legacy tree would restore extra cache entries"
        );
        fs::remove_dir(tree.join(".turbo/cache")).unwrap();
        fs::write(tree.join("file"), "XYZ").unwrap();
        assert_eq!(
            matches(),
            None,
            "an edited checkpoint cannot stand in for the workspace"
        );
        fs::remove_dir_all(tree).unwrap();
        assert_eq!(matches(), None);
        assert!(matches!(
            store.snapshot_after_turn(Some(&point), &cancel).unwrap(),
            SnapshotOutcome::Created { .. }
        ));
        cancel.cancel();
        assert!(matches!(
            store.snapshot_after_turn(Some(&point), &cancel).unwrap(),
            SnapshotOutcome::Skipped(SnapshotSkip::Cancelled)
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn full_data_clones_with_different_extended_attributes_get_a_fresh_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let store = CheckpointStore::new(temp.path()).unwrap();
        let path = temp.path().join("file");
        fs::write(&path, "unchanged data").unwrap();
        let tag = "com.deepcode.test";
        let set = |data: &[u8]| {
            rustix::fs::setxattr(&path, tag, data, rustix::fs::XattrFlags::empty()).unwrap()
        };
        set(b"aa");
        let (point, _) = store.snapshot_created("after_turn").unwrap();
        let original = fs::File::open(&path).unwrap();
        let copy = fs::File::open(store.storage_root.join(&point.0).join("file")).unwrap();
        // The positive cache deliberately excludes the current clock tick.
        if apfs::shared_data(&original, &copy) {
            std::thread::sleep(Duration::from_secs(1));
        }
        let cancel = CancellationToken::new();
        assert_eq!(match_previous(&store, &point, &cancel), Some(14));
        if apfs::shared_data(&original, &copy)
            && let Some(pair) = apfs::FileVersion::open_pair(&original, &copy)
        {
            assert!(store.verified_files.lock().unwrap().pairs.contains(&pair));
            assert_eq!(match_previous(&store, &point, &cancel), Some(14));
        }
        set(b"bb");
        let SnapshotOutcome::Created { id, .. } =
            store.snapshot_after_turn(Some(&point), &cancel).unwrap()
        else {
            panic!()
        };
        assert_ne!(id.storage_id(), point);
        let restored = store.copy_to_tempdir(&point).unwrap();
        let mut value = [0; 2];
        assert_eq!(
            rustix::fs::getxattr(restored.path().join("file"), tag, &mut value[..]).unwrap(),
            2
        );
        assert_eq!(&value, b"aa");
        assert_eq!(rustix::fs::getxattr(path, tag, &mut value[..]).unwrap(), 2);
        assert_eq!(&value, b"bb");
    }
}
