//! A pre-lock collection may first be opened with every inode allocated.
//! Atomically park one unreferenced tree at the missing lock name. A directory
//! cannot replace a concurrently created regular lock. Once parked, its normal
//! retirement and purge free space for that lock. The sessions lock's existing
//! inode records the identity before either rename, including across a crash.

use super::*;
use cap_fs_ext::MetadataExt;
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom, Write};

const LOCK: &str = ".store.lock";

#[derive(Serialize, Deserialize)]
struct Intent {
    storage: (u64, u64),
    tree: (u64, u64),
    retired: String,
}

fn identity(meta: cap_std::fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

fn tag(body: &str) -> io::Result<String> {
    crate::session_integrity::deletion_tag("checkpoint/retire-without-inode", body.as_bytes())
        .map_err(|error| io::Error::other(error.to_string()))
}

fn write_intent(lock: &StoreLock, bytes: &[u8]) -> io::Result<()> {
    let mut file = lock.file();
    if cap_std::fs::Metadata::from_file(file)?.nlink() != 1 {
        return Err(io::Error::other(
            "cannot journal in an aliased sessions lock",
        ));
    }
    file.seek(SeekFrom::Start(0))?;
    file.write_all(bytes)?;
    file.set_len(bytes.len() as u64)?;
    file.sync_all()
}

fn read_intent(lock: &StoreLock) -> io::Result<Intent> {
    let mut file = lock.file();
    file.seek(SeekFrom::Start(0))?;
    let mut raw = String::new();
    file.take(513).read_to_string(&mut raw)?;
    let (mac, body) = raw
        .split_once('\n')
        .filter(|_| raw.len() <= 512)
        .ok_or_else(|| io::Error::other("checkpoint lock is an unexpected directory"))?;
    if tag(body)? != mac {
        return Err(io::Error::other("invalid checkpoint retirement intent"));
    }
    serde_json::from_str(body).map_err(io::Error::other)
}

pub(super) fn retire_one(
    storage: Dir,
    lock: &StoreLock,
    ids: &BTreeSet<CheckpointId>,
    verify: impl Fn() -> io::Result<()>,
) -> io::Result<RetiredCheckpoints> {
    let mut selected = None;
    for id in ids.iter().filter(|id| is_snapshot_name(&id.0)) {
        match storage.symlink_metadata(&id.0) {
            Ok(meta) if meta.is_dir() => {
                selected = Some((id, meta));
                break;
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    let Some((id, meta)) = selected else {
        // All nominated trees may already be gone. Existing hidden names are
        // safe to purge even while allocation of the optional locks is impossible.
        return RetiredCheckpoints::prepare(storage, [], verify, |_| {});
    };
    let intent = Intent {
        storage: identity(storage.dir_metadata()?),
        tree: identity(meta),
        retired: format!(".retired_{}", uuid::Uuid::new_v4().simple()),
    };
    let body = serde_json::to_string(&intent).map_err(io::Error::other)?;
    write_intent(lock, format!("{}\n{body}", tag(&body)?).as_bytes())?;
    verify()?;
    // No valid lock is ever overwritten: renaming a directory onto a file
    // fails atomically. An existing directory belongs to an earlier recovery.
    match storage.symlink_metadata(LOCK) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        _ => {
            return Err(io::Error::other(
                "checkpoint lock appeared before retirement",
            ));
        }
    }
    invalidate_idle(&storage)?;
    storage.rename(&id.0, &storage, LOCK)?;
    if let Err(e) = verify() {
        storage.rename(LOCK, &storage, &id.0)?;
        return Err(e);
    }
    recover(storage, lock)
}

pub(super) fn recover(storage: Dir, lock: &StoreLock) -> io::Result<RetiredCheckpoints> {
    let intent = read_intent(lock)?;
    if !retired_name(&intent.retired)
        || identity(storage.dir_metadata()?) != intent.storage
        || identity(storage.symlink_metadata(LOCK)?) != intent.tree
    {
        return Err(io::Error::other(
            "checkpoint lock is an unexpected directory",
        ));
    }
    storage.rename(LOCK, &storage, &intent.retired)?;
    #[cfg(unix)]
    storage.open(".")?.sync_all()?;
    write_intent(lock, b"")?;
    Ok(RetiredCheckpoints {
        storage,
        names: BTreeMap::from([(intent.retired, None)]),
        retry_retirement: false,
        freed_lock_space: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{JsonSessionStore, SessionRecord, SessionStore};

    #[test]
    fn a_crash_with_a_tree_at_the_lock_name_recovers_only_the_recorded_inode() {
        let temp = tempfile::tempdir().unwrap();
        let sessions = JsonSessionStore::for_workspace(temp.path()).unwrap();
        let store = CheckpointStore::new(temp.path()).unwrap();
        let (orphan, _) = store.snapshot_created("after_turn").unwrap();
        let (keep, _) = store.snapshot_created("after_turn").unwrap();
        let storage = store.open_storage().unwrap();
        let records = crate::pinned_dir::open_canonical(&temp.path().canonicalize().unwrap())
            .unwrap()
            .open_dir(".deep-code/sessions")
            .unwrap();
        let lock = StoreLock::acquire(&records, true, None).unwrap();
        let intent = Intent {
            storage: identity(storage.dir_metadata().unwrap()),
            tree: identity(storage.symlink_metadata(&orphan.0).unwrap()),
            retired: format!(".retired_{}", uuid::Uuid::new_v4().simple()),
        };
        let body = serde_json::to_string(&intent).unwrap();
        write_intent(&lock, format!("{}\n{body}", tag(&body).unwrap()).as_bytes()).unwrap();
        storage.remove_file(LOCK).unwrap();
        storage.create_dir(LOCK).unwrap();
        assert!(recover(storage.try_clone().unwrap(), &lock).is_err());
        storage.remove_dir(LOCK).unwrap();
        storage.rename(&orphan.0, &storage, LOCK).unwrap();
        drop(lock);
        // A new process's ordinary save finishes the durable rename and purge.
        sessions
            .save(&mut SessionRecord::new(
                store.workspace().to_owned(),
                "peer",
            ))
            .unwrap();
        assert!(storage.symlink_metadata(LOCK).is_err());
        assert!(storage.symlink_metadata(&intent.retired).is_err());
        assert_eq!(store.list().unwrap(), vec![keep]);
    }
}
