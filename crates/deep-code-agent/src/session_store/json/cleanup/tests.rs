use super::*;
use crate::{CheckpointRecord, TurnId};

fn saved(store: &JsonSessionStore, snapshots: &CheckpointStore) -> SessionRecord {
    let mut record = SessionRecord::new(store.workspace.clone(), "private conversation");
    let (id, _) = snapshots.snapshot_created("after_turn").unwrap();
    record
        .checkpoints
        .push(CheckpointRecord::new(id, TurnId::new(), "after_turn"));
    store.save(&mut record).unwrap();
    record
}

#[cfg(unix)]
#[test]
fn replacing_only_sessions_defers_cleanup_from_the_old_handle() {
    let temp = tempfile::tempdir().unwrap();
    let old = JsonSessionStore::for_workspace(temp.path()).unwrap();
    let snapshots = CheckpointStore::new(temp.path()).unwrap();
    fs::write(temp.path().join("file"), "saved").unwrap();
    let record = saved(&old, &snapshots);
    let id = &record.checkpoints[0].id;
    fs::rename(&old.root, old.root.with_file_name("old-sessions")).unwrap();
    let new = JsonSessionStore::for_workspace(temp.path()).unwrap();
    let mut survivor = SessionRecord::new(new.workspace.clone(), "survivor");
    survivor.checkpoints = record.checkpoints.clone();
    new.save(&mut survivor).unwrap();

    old.delete(&record.id).unwrap();
    assert!(
        old.take_diagnostics()
            .iter()
            .any(|line| line.contains("sessions directory was replaced"))
    );
    assert_eq!(&new.load(&survivor.id).unwrap().checkpoints[0].id, id);
    assert!(snapshots.list().unwrap().contains(id));
    let copy = snapshots.copy_to_tempdir(id).unwrap();
    assert_eq!(fs::read(copy.path().join("file")).unwrap(), b"saved");
    new.delete(&survivor.id).unwrap();
    assert!(snapshots.list().unwrap().is_empty());
}

#[test]
fn a_unicode_filename_preserves_checkpoint_and_chunk_references() {
    let temp = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(temp.path()).unwrap();
    let snapshots = CheckpointStore::new(temp.path()).unwrap();
    let record = saved(&store, &snapshots);
    let body = fs::read(store.path_for(&record.id).unwrap()).unwrap();
    let manifest = chunks::write(&store.directory, &body).unwrap();
    let alias = store.root.join("Keep.json");
    fs::write(&alias, manifest).unwrap();
    let fork = SessionId::parse("Keep").unwrap();
    store.delete(&record.id).unwrap();
    assert_eq!(
        snapshots.list().unwrap(),
        vec![record.checkpoints[0].id.clone()]
    );
    let canonical = store.path_for(&fork).unwrap();
    if !canonical.exists() {
        // A case-sensitive filesystem can still preserve an uncertain index.
        fs::rename(&alias, &canonical).unwrap();
    }
    assert_eq!(store.load(&fork).unwrap().checkpoints, record.checkpoints);
    store.delete(&fork).unwrap();
    assert!(snapshots.list().unwrap().is_empty());
    assert!(store.take_diagnostics().is_empty());
}

#[test]
fn picker_discards_distinct_mixed_case_files_before_loading_the_canonical_id() {
    let temp = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(temp.path()).unwrap();
    let mut record = SessionRecord::new(store.workspace.clone(), "canonical");
    record.id = SessionId::parse("pick").unwrap();
    store.save(&mut record).unwrap();
    let canonical = store.path_for(&record.id).unwrap();
    let mixed = canonical.with_extension("JSON");
    if !mixed.exists() {
        fs::write(&mixed, "a distinct file").unwrap();
        assert!(session_file_name(&store.directory, "pick.JSON".into()).is_none());
    } else {
        assert_eq!(
            session_file_name(&store.directory, "pick.JSON".into()),
            Some("pick.json".into())
        );
    }
    assert_eq!(store.list().unwrap(), vec![record]);
    assert!(store.take_diagnostics().is_empty());
}

#[test]
fn repaired_reference_scan_replays_private_ids_and_preserves_shared_and_unpublished_snapshots() {
    let temp = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(temp.path()).unwrap();
    let snapshots = CheckpointStore::new(temp.path()).unwrap();
    let mut source = saved(&store, &snapshots);
    let shared = saved(&store, &snapshots);
    source.checkpoints.push(shared.checkpoints[0].clone());
    store.save(&mut source).unwrap();
    let (unpublished, _) = snapshots.snapshot_created("pending").unwrap();
    let broken = store.root.join("broken.json");
    fs::write(&broken, "{").unwrap();
    store.delete(&source.id).unwrap();
    assert_eq!(snapshots.list().unwrap().len(), 3);
    assert!(
        store
            .take_diagnostics()
            .iter()
            .any(|line| line.contains("broken.json"))
    );

    let reopened = JsonSessionStore::for_workspace(temp.path()).unwrap();
    fs::remove_file(broken).unwrap();
    reopened.delete(&source.id).unwrap();
    let remaining = snapshots.list().unwrap();
    assert_eq!(remaining.len(), 2);
    assert!(remaining.contains(&shared.checkpoints[0].id));
    assert!(remaining.contains(&unpublished));
    assert!(matches!(
        reopened.save(&mut source),
        Err(SessionStoreError::Deleted { .. })
    ));
    assert!(reopened.take_diagnostics().is_empty());
}

#[test]
fn interrupted_purge_releases_both_locks_and_is_retried_by_an_independent_writer() {
    let temp = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(temp.path()).unwrap();
    let snapshots = CheckpointStore::new(temp.path()).unwrap();
    let record = saved(&store, &snapshots);
    let storage = store.state.open_dir_nofollow("checkpoints").unwrap();
    let peer = JsonSessionStore::for_workspace(temp.path()).unwrap();
    let mut unrelated = SessionRecord::new(store.workspace.clone(), "unrelated");
    peer.save(&mut unrelated).unwrap();

    let work = store.delete_and_retire(&record.id).unwrap();
    drop(work); // Simulate exit after the durable renames, before recursive removal.
    assert!(snapshots.list().unwrap().is_empty());
    let hidden = storage
        .entries()
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .find(|name| name.to_string_lossy().starts_with(".retired_"))
        .unwrap();
    let session_lock = StoreLock::try_exclusive(&peer.directory).unwrap();
    let checkpoint_lock = StoreLock::try_exclusive(&storage).unwrap();
    drop((session_lock, checkpoint_lock));
    let active_purge = StoreLock::try_named_exclusive(&storage, ".purge.lock")
        .unwrap()
        .unwrap();
    peer.save(&mut unrelated).unwrap();
    assert_eq!(peer.load(&unrelated.id).unwrap(), unrelated);
    assert!(storage.symlink_metadata(&hidden).is_ok());
    drop(active_purge);
    peer.save(&mut unrelated).unwrap();
    assert!(storage.symlink_metadata(&hidden).is_err());
    assert!(peer.take_diagnostics().is_empty());
}

#[test]
fn aliased_checkpoint_lock_defers_cleanup_without_blocking_the_session_store() {
    let temp = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(temp.path()).unwrap();
    let snapshots = CheckpointStore::new(temp.path()).unwrap();
    let record = saved(&store, &snapshots);
    let cp_lock = store.workspace.join(".deep-code/checkpoints/.store.lock");
    fs::remove_file(&cp_lock).unwrap();
    fs::hard_link(store.root.join(".store.lock"), &cp_lock).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn({
        let store = store.clone();
        let id = record.id.clone();
        move || tx.send(store.delete(&id)).unwrap()
    });
    rx.recv_timeout(std::time::Duration::from_secs(5))
        .expect("delete deadlocked on its own lock")
        .unwrap();
    worker.join().unwrap();
    assert!(
        store
            .take_diagnostics()
            .iter()
            .any(|line| line.contains("multiple hard links"))
    );
    assert_eq!(snapshots.list().unwrap().len(), 1);
    fs::remove_file(cp_lock).unwrap();
    store.delete(&record.id).unwrap();
    assert!(snapshots.list().unwrap().is_empty());
}

#[test]
fn corrupt_session_deletion_reports_the_missing_cleanup_information() {
    let temp = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(temp.path()).unwrap();
    let id = SessionId::parse("broken").unwrap();
    fs::write(store.path_for(&id).unwrap(), "{").unwrap();
    store.delete(&id).unwrap();
    assert!(matches!(
        store.load(&id),
        Err(SessionStoreError::NotFound { .. })
    ));
    assert!(
        store
            .take_diagnostics()
            .iter()
            .any(|line| line.contains("cleanup skipped")
                && line.contains("failed to parse")
                && line.contains("broken"))
    );
}

#[test]
fn an_unauthenticated_receipt_cannot_nominate_a_checkpoint() {
    let temp = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(temp.path()).unwrap();
    let snapshots = CheckpointStore::new(temp.path()).unwrap();
    let (unpublished, _) = snapshots.snapshot_created("pending").unwrap();
    let markers = crate::pinned_dir::owned_child(&store.directory, DELETED).unwrap();
    let pending = crate::pinned_dir::owned_child(&markers, PENDING).unwrap();
    let receipt = Receipt {
        ids: vec![unpublished.clone()],
        mac: String::new(),
    };
    pending
        .write(
            uuid::Uuid::new_v4().simple().to_string(),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
    store
        .save(&mut SessionRecord::new(store.workspace.clone(), ""))
        .unwrap();
    assert_eq!(snapshots.list().unwrap(), vec![unpublished]);
    assert!(
        store
            .take_diagnostics()
            .iter()
            .any(|line| line.contains("integrity verification"))
    );
}

#[test]
fn checkpoints_published_between_delete_and_save_are_reclaimed_with_shared_ids_protected() {
    let temp = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(temp.path()).unwrap();
    let snapshots = CheckpointStore::new(temp.path()).unwrap();
    let mut deleted = saved(&store, &snapshots);
    let shared = saved(&store, &snapshots);
    let (late, _) = snapshots.snapshot_created("after_turn").unwrap();
    deleted
        .checkpoints
        .push(CheckpointRecord::new(late, TurnId::new(), "after_turn"));
    deleted.checkpoints.push(shared.checkpoints[0].clone());
    store.delete(&deleted.id).unwrap();
    let broken = store.root.join("broken.json");
    fs::write(&broken, b"{").unwrap();
    assert!(matches!(
        store.save(&mut deleted),
        Err(SessionStoreError::Deleted { .. })
    ));
    assert_eq!(snapshots.list().unwrap().len(), 2);
    fs::remove_file(broken).unwrap();
    let reopened = JsonSessionStore::for_workspace(temp.path()).unwrap();
    reopened
        .save(&mut SessionRecord::new(store.workspace.clone(), "peer"))
        .unwrap();
    assert_eq!(
        snapshots.list().unwrap(),
        vec![shared.checkpoints[0].id.clone()]
    );
    assert!(matches!(
        reopened.load(&deleted.id),
        Err(SessionStoreError::NotFound { .. })
    ));
}

#[test]
fn interrupted_index_rename_reuses_the_inode_and_replays_without_losing_chunks() {
    let temp = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(temp.path()).unwrap();
    let snapshots = CheckpointStore::new(temp.path()).unwrap();
    let record = saved(&store, &snapshots);
    let path = store.path_for(&record.id).unwrap();
    let manifest = chunks::write(&store.directory, &fs::read(&path).unwrap()).unwrap();
    fs::write(&path, manifest).unwrap();
    let filename = path.file_name().unwrap();
    let before = store.directory.symlink_metadata(filename).unwrap();
    assert!(store.root.join(fence(&record.id)).is_file());
    assert!(
        store
            .workspace
            .join(".deep-code/checkpoints/.purge.lock")
            .is_file()
    );
    {
        let _lock = StoreLock::acquire(&store.directory, true, None).unwrap();
        store.start_deletion(&record.id, filename).unwrap();
        let work = store.pending_journal(Some(&record.id)).unwrap().unwrap();
        assert!(crate::pinned_dir::same_file(
            &before,
            &store
                .work_dir()
                .unwrap()
                .symlink_metadata(work.name())
                .unwrap()
        ));
        chunks::collect(&store.directory).unwrap();
        // Simulate exit before the deleting process's parent-directory fsync.
    }
    let reopened = JsonSessionStore::for_workspace(temp.path()).unwrap();
    reopened.delete(&record.id).unwrap();
    assert!(snapshots.list().unwrap().is_empty());
    assert!(reopened.pending_journal(None).unwrap().is_none());
    assert!(reopened.take_diagnostics().is_empty());
}

#[test]
fn saving_an_unrelated_session_retries_a_receiptless_retention_purge() {
    let temp = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(temp.path()).unwrap();
    let snapshots = CheckpointStore::new(temp.path()).unwrap();
    let before = saved(&store, &snapshots);
    let storage = store.state.open_dir_nofollow("checkpoints").unwrap();
    let purge = StoreLock::try_named_exclusive(&storage, ".purge.lock")
        .unwrap()
        .unwrap();
    let bounded = snapshots.with_max_snapshots(1);
    bounded.snapshot_created("after_turn").unwrap();
    let retained = bounded.list().unwrap();
    assert_eq!(retained.len(), 1);
    let hidden = storage
        .entries()
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name())
        .find(|n| n.to_string_lossy().starts_with(".retired_"))
        .unwrap();
    drop(purge);
    store
        .save(&mut SessionRecord::new(
            store.workspace.clone(),
            "unrelated",
        ))
        .unwrap();
    assert!(storage.symlink_metadata(hidden).is_err());
    assert_eq!(bounded.list().unwrap(), retained);
    assert!(store.load(&before.id).is_ok());
}

#[test]
fn absent_collection_finishes_cleanup_even_with_an_unreadable_survivor() {
    let temp = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(temp.path()).unwrap();
    let snapshots = CheckpointStore::new(temp.path()).unwrap();
    let record = saved(&store, &snapshots);
    fs::write(store.root.join("broken.json"), "{").unwrap();
    fs::remove_dir_all(store.workspace.join(".deep-code/checkpoints")).unwrap();
    store.delete(&record.id).unwrap();
    assert!(store.pending_journal(None).unwrap().is_none());
    assert!(store.take_diagnostics().is_empty());
}

#[test]
fn receipt_decoding_and_the_number_processed_per_save_are_bounded() {
    let temp = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(temp.path()).unwrap();
    let snapshots = CheckpointStore::new(temp.path()).unwrap();
    let big = serde_json::json!({"ids": vec!["a"; PAGE + 1], "mac": ""});
    assert!(
        serde_json::from_str::<Receipt>(&big.to_string())
            .is_err_and(|e| e.to_string().contains(ID_LIMIT))
    );
    let mut ids = Vec::new();
    for _ in 0..RECEIPTS_PER_PASS + 2 {
        let (id, _) = snapshots.snapshot_created("pending").unwrap();
        store
            .queue_rejected_checkpoints(std::slice::from_ref(&id))
            .unwrap();
        ids.push(id);
    }
    let mut peer = SessionRecord::new(store.workspace.clone(), "peer");
    store.save(&mut peer).unwrap();
    assert_eq!(
        snapshots.list().unwrap().len(),
        ids.len() - RECEIPTS_PER_PASS
    );
    store.save(&mut peer).unwrap();
    assert!(snapshots.list().unwrap().is_empty());
}

#[test]
fn explicit_delete_drains_every_page_and_preserves_a_shared_last_page() {
    let temp = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(temp.path()).unwrap();
    let snapshots = CheckpointStore::new(temp.path()).unwrap();
    let shared = saved(&store, &snapshots);
    let mut source = SessionRecord::new(store.workspace.clone(), "source");
    let storage = store.state.open_dir_nofollow("checkpoints").unwrap();
    for i in 0..PAGE + 3 {
        let id = CheckpointId(format!("before_turn_{i}"));
        storage.create_dir(&id.0).unwrap();
        source
            .checkpoints
            .push(CheckpointRecord::new(id, TurnId::new(), "before_turn"));
    }
    source.checkpoints.push(shared.checkpoints[0].clone());
    store.save(&mut source).unwrap();
    store.delete(&source.id).unwrap();
    assert_eq!(
        snapshots.list().unwrap(),
        vec![shared.checkpoints[0].id.clone()]
    );
    assert!(store.pending_journal(None).unwrap().is_none());
}

#[test]
fn an_old_large_signed_receipt_is_verified_and_requeued_in_pages() {
    let temp = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(temp.path()).unwrap();
    let snapshots = CheckpointStore::new(temp.path()).unwrap();
    let (one, _) = snapshots.snapshot_created("pending").unwrap();
    let mut ids: Vec<_> = (0..PAGE + 3)
        .map(|n| CheckpointId(format!("old_{n}")))
        .collect();
    ids.push(one.clone());
    let markers = crate::pinned_dir::owned_child(&store.directory, DELETED).unwrap();
    let pending = crate::pinned_dir::owned_child(&markers, PENDING).unwrap();
    let name = uuid::Uuid::new_v4().simple().to_string();
    let mac = crate::session_integrity::sign_checkpoint_receipt(&name, &ids).unwrap();
    pending
        .write(&name, serde_json::to_vec(&Receipt { ids, mac }).unwrap())
        .unwrap();
    let mut peer = SessionRecord::new(store.workspace.clone(), "peer");
    store.save(&mut peer).unwrap();
    assert!(pending.symlink_metadata(&name).is_err());
    assert_eq!(snapshots.list().unwrap(), vec![one]);
    store.save(&mut peer).unwrap();
    assert!(snapshots.list().unwrap().is_empty());
    assert!(store.take_diagnostics().is_empty());
}

#[test]
fn a_copied_record_without_a_signed_deletion_cannot_nominate_any_snapshots() {
    let temp = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(temp.path()).unwrap();
    let snapshots = CheckpointStore::new(temp.path()).unwrap();
    let record = saved(&store, &snapshots);
    let original = store.path_for(&record.id).unwrap();
    let forged = format!(".gc.0.{}.unused", "0".repeat(64));
    store
        .directory
        .rename(
            original.file_name().unwrap(),
            &store.work_dir().unwrap(),
            forged,
        )
        .unwrap();
    store
        .save(&mut SessionRecord::new(store.workspace.clone(), "peer"))
        .unwrap();
    assert_eq!(
        snapshots.list().unwrap(),
        vec![record.checkpoints[0].id.clone()]
    );
    assert!(
        store
            .take_diagnostics()
            .iter()
            .any(|line| line.contains("integrity verification"))
    );
    // Background verification must not move the plaintext out of reach of
    // the subsequent explicit deletion.
    let unused = SessionId::parse("unused").unwrap();
    store.delete(&unused).unwrap();
    assert!(store.work_dir().unwrap().entries().unwrap().all(|entry| {
        let name = entry.unwrap().file_name();
        !journal_index(&name) && !name.to_string_lossy().starts_with(".invalid.")
    }));
    assert_eq!(
        snapshots.list().unwrap(),
        vec![record.checkpoints[0].id.clone()]
    );
}

#[test]
fn transcript_only_delete_finishes_even_with_invalid_checkpoint_storage() {
    let root = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(root.path()).unwrap();
    let mut record = SessionRecord::new(store.workspace.clone(), "transcript must be gone");
    store.save(&mut record).unwrap();
    store
        .state
        .write("checkpoints", "not a collection")
        .unwrap();
    store.delete(&record.id).unwrap();
    let queue = store.work_dir().unwrap();
    assert!(!journal::contains_session(&queue, &record.id).unwrap());
    assert!(!store.path_for(&record.id).unwrap().exists());
    assert_eq!(
        store.root.join(fence(&record.id)).metadata().unwrap().len(),
        0
    );
    assert!(store.take_diagnostics().is_empty());
}

#[test]
fn temporarily_missing_chunk_keeps_the_journal_until_archives_and_snapshots_are_reclaimed() {
    let root = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(root.path()).unwrap();
    let checkpoints = CheckpointStore::new(root.path()).unwrap();
    let mut record = saved(&store, &checkpoints);
    let mut fold = crate::SessionEntry::compaction("summary", 1);
    store
        .save_compaction_archive(
            &fold.id,
            vec![Arc::new(crate::SessionEntry::user("original"))],
        )
        .unwrap();
    if let crate::EntryKind::Compaction { has_archive, .. } = &mut fold.kind {
        *has_archive = true;
    }
    let archive = store
        .root
        .join("archives")
        .join(format!("{}.json", fold.id));
    record.entries.push(Arc::new(fold));
    store.save(&mut record).unwrap();
    let index = store.path_for(&record.id).unwrap();
    let manifest = chunks::write(&store.directory, &fs::read(&index).unwrap()).unwrap();
    let page: serde_json::Value = serde_json::from_slice(&manifest).unwrap();
    fs::write(index, manifest).unwrap();
    let chunk = store
        .root
        .join("chunks")
        .join(format!("{}.bin", page["chunks"][0].as_str().unwrap()));
    let lost = root.path().join("temporarily-moved");
    fs::rename(&chunk, &lost).unwrap();
    assert!(matches!(
        store.delete(&record.id),
        Err(SessionStoreError::DeletionIncomplete { .. })
    ));
    assert!(journal::contains_session(&store.work_dir().unwrap(), &record.id).unwrap());
    assert!(archive.is_file());
    assert_eq!(checkpoints.list().unwrap().len(), 1);
    fs::rename(&lost, &chunk).unwrap();
    let peer = JsonSessionStore::for_workspace(root.path()).unwrap();
    peer.save(&mut SessionRecord::new(
        store.workspace.clone(),
        "next save",
    ))
    .unwrap();
    assert!(!archive.exists());
    assert!(!chunk.exists());
    assert!(!journal::contains_session(&peer.work_dir().unwrap(), &record.id).unwrap());
    assert!(checkpoints.list().unwrap().is_empty());
}

#[test]
fn a_blocked_journal_does_not_starve_another_across_writer_restarts() {
    let root = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(root.path()).unwrap();
    let records = ["first", "second"].map(|text| {
        let mut record = SessionRecord::new(store.workspace.clone(), text);
        store.save(&mut record).unwrap();
        record
    });
    for record in records {
        let _guard = StoreLock::acquire(&store.directory, true, None).unwrap();
        store
            .start_deletion(
                &record.id,
                store.path_for(&record.id).unwrap().file_name().unwrap(),
            )
            .unwrap();
    }
    let queue = store.work_dir().unwrap();
    let mut names: Vec<_> = queue
        .entries()
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .filter(|name| journal_index(name))
        .collect();
    names.sort();
    assert_eq!(names.len(), 2);
    // Turn the first selected entry into an unreadable index without relying on uid.
    queue.rename(&names[0], &queue, ".saved").unwrap();
    queue.create_dir(&names[0]).unwrap();
    for _ in 0..2 {
        let peer = JsonSessionStore::for_workspace(root.path()).unwrap();
        peer.save(&mut SessionRecord::new(
            store.workspace.clone(),
            "independent",
        ))
        .unwrap();
    }
    assert!(queue.symlink_metadata(&names[0]).unwrap().is_dir());
    assert!(queue.symlink_metadata(&names[1]).is_err());
    queue.remove_dir(&names[0]).unwrap();
    queue.rename(".saved", &queue, &names[0]).unwrap();
    store
        .save(&mut SessionRecord::new(store.workspace.clone(), "repaired"))
        .unwrap();
    assert!(store.pending_journal(None).unwrap().is_none());
}

#[test]
fn both_interrupted_fence_formats_erase_the_transcript_before_completion() {
    let root = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(root.path()).unwrap();
    for legacy in [true, false] {
        let mut record = SessionRecord::new(store.workspace.clone(), "private transcript");
        store.save(&mut record).unwrap();
        let name = format!("{}.json", record.id.as_str());
        let marker = fence(&record.id);
        store.directory.remove_file(&marker).unwrap();
        let queue = store.work_dir().unwrap();
        if legacy {
            store
                .directory
                .rename(&name, &store.directory, &marker)
                .unwrap();
        } else {
            store
                .directory
                .rename(&name, &queue, format!(".erase.{}", record.id.as_str()))
                .unwrap();
        }
        let reopened = JsonSessionStore::for_workspace(root.path()).unwrap();
        reopened.delete(&record.id).unwrap();
        assert_eq!(store.directory.symlink_metadata(&marker).unwrap().len(), 0);
        assert!(!journal::contains_session(&queue, &record.id).unwrap());
        assert!(matches!(
            reopened.save(&mut record),
            Err(SessionStoreError::Deleted { .. })
        ));
    }
}

#[cfg(unix)]
#[test]
fn retirement_only_operates_on_the_collection_pinned_before_marking() {
    let root = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(root.path()).unwrap();
    let checkpoints = CheckpointStore::new(root.path()).unwrap();
    let record = saved(&store, &checkpoints);
    let id = &record.checkpoints[0].id;
    let old = store.state.open_dir_nofollow("checkpoints").unwrap();
    store
        .state
        .rename("checkpoints", &store.state, "moved")
        .unwrap();
    store.state.create_dir("checkpoints").unwrap();
    let current = store.state.open_dir_nofollow("checkpoints").unwrap();
    current.create_dir(&id.0).unwrap();
    let guard = StoreLock::acquire(&store.directory, true, None).unwrap();
    let work = CheckpointStore::retire_unreferenced(
        old,
        &store.state,
        &store.directory,
        &guard,
        &BTreeSet::from([id.clone()]),
        |message| panic!("{message}"),
    )
    .unwrap()
    .unwrap();
    drop(guard);
    assert!(work.purge(|message| panic!("{message}")));
    assert!(current.symlink_metadata(&id.0).unwrap().is_dir());
}

#[cfg(target_os = "linux")]
#[test]
fn an_idle_save_does_not_enumerate_retained_sessions_or_snapshots() {
    use std::os::fd::{AsRawFd, FromRawFd};
    let root = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(root.path()).unwrap();
    let checkpoints = CheckpointStore::new(root.path()).unwrap();
    let mut record = saved(&store, &checkpoints);
    let paths = [
        store.root.clone(),
        store.workspace.join(".deep-code/checkpoints"),
    ];
    // SAFETY: a successful inotify_init1 yields an owned descriptor.
    let raw = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
    assert!(raw >= 0);
    let mut watch = unsafe { std::fs::File::from_raw_fd(raw) };
    for path in &paths {
        let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: the path is NUL-terminated and the descriptor stays open.
        assert!(
            unsafe {
                libc::inotify_add_watch(
                    watch.as_raw_fd(),
                    path.as_ptr(),
                    libc::IN_ACCESS | libc::IN_ONLYDIR,
                )
            } >= 0
        );
    }
    let mut reads = || {
        let mut result = BTreeSet::new();
        let mut buffer = [0; 8192];
        loop {
            let len = match watch.read(&mut buffer) {
                Ok(len) => len,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("{e}"),
            };
            let mut offset = 0;
            while offset < len {
                let field = |n: usize| buffer[offset + n..offset + n + 4].try_into().unwrap();
                let wd = i32::from_ne_bytes(field(0));
                let mask = u32::from_ne_bytes(field(4));
                let name_bytes = u32::from_ne_bytes(field(12)) as usize;
                if name_bytes == 0 && mask & libc::IN_ISDIR != 0 {
                    result.insert(wd);
                }
                offset += std::mem::size_of::<libc::inotify_event>() + name_bytes;
            }
        }
        result
    };
    let peer = JsonSessionStore::for_workspace(root.path()).unwrap();
    peer.save(&mut record).unwrap();
    assert!(reads().is_empty());
    for path in paths {
        assert!(fs::read_dir(path).unwrap().count() > 0);
    }
    assert_eq!(
        reads().len(),
        2,
        "both watches must detect directory enumeration"
    );
}

#[test]
fn busy_snapshot_defers_only_ids_and_erases_inline_and_chunked_transcripts() {
    for chunked in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let store = JsonSessionStore::for_workspace(root.path()).unwrap();
        let snapshots = CheckpointStore::new(root.path()).unwrap();
        let mut record = saved(&store, &snapshots);
        let path = store.path_for(&record.id).unwrap();
        if chunked {
            let manifest = chunks::write(&store.directory, &fs::read(&path).unwrap()).unwrap();
            fs::write(&path, manifest).unwrap();
        }
        let cp = store.state.open_dir_nofollow("checkpoints").unwrap();
        let held = StoreLock::shared_checkpoint(&cp, &tokio_util::sync::CancellationToken::new())
            .unwrap()
            .unwrap();
        store.delete(&record.id).unwrap();
        assert!(!path.exists());
        assert!(!journal::contains_session(&store.work_dir().unwrap(), &record.id).unwrap());
        if chunked {
            assert_eq!(fs::read_dir(store.root.join("chunks")).unwrap().count(), 0);
        }
        assert_eq!(
            fs::metadata(store.root.join(fence(&record.id)))
                .unwrap()
                .len(),
            0
        );
        assert!(matches!(
            store.save(&mut record),
            Err(SessionStoreError::Deleted { .. })
        ));
        assert_eq!(snapshots.list().unwrap().len(), 1);
        drop(held);
        JsonSessionStore::for_workspace(root.path())
            .unwrap()
            .delete(&record.id)
            .unwrap();
        assert!(snapshots.list().unwrap().is_empty());
    }
}

#[test]
fn pending_deletion_fences_exactly_the_spellings_that_this_volume_aliases() {
    let root = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(root.path()).unwrap();
    let mut lower = SessionRecord::new(store.workspace.clone(), "lower");
    lower.id = SessionId::parse("lower").unwrap();
    let upper = SessionId::parse("LOWER").unwrap();
    store.save(&mut lower).unwrap();
    let insensitive = store.path_for(&upper).unwrap().is_file();
    if !insensitive {
        let mut distinct = SessionRecord::new(store.workspace.clone(), "independent");
        distinct.id = upper.clone();
        store.save(&mut distinct).unwrap();
    }
    // Pre-reservation sessions had no permanent fence until the journal finished.
    store.directory.remove_file(fence(&upper)).unwrap();
    {
        let _guard = StoreLock::acquire(&store.directory, true, None).unwrap();
        store.start_deletion(&upper, "LOWER.json".as_ref()).unwrap();
        let queue = store.work_dir().unwrap();
        assert_eq!(
            journal::contains_session(&queue, &lower.id).unwrap(),
            insensitive
        );
        assert!(journal::contains_session(&queue, &upper).unwrap());
    }
    if insensitive {
        assert!(matches!(
            store.save(&mut lower),
            Err(SessionStoreError::Deleted { .. })
        ));
        store.delete(&lower.id).unwrap();
        assert!(matches!(
            store.save(&mut lower),
            Err(SessionStoreError::Deleted { .. })
        ));
    } else {
        store.save(&mut lower).unwrap();
        assert_eq!(store.load(&lower.id).unwrap(), lower);
        assert!(store.load(&upper).is_err());
    }
}

#[test]
fn retirement_marks_snapshot_directory_identity_across_case_aliases() {
    let root = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(root.path()).unwrap();
    let snapshots = CheckpointStore::new(root.path()).unwrap();
    let storage = store.state.open_dir_nofollow("checkpoints").unwrap();
    storage.create_dir("snap_1").unwrap();
    let insensitive = storage.symlink_metadata("SNAP_1").is_ok();
    if !insensitive {
        storage.create_dir("SNAP_1").unwrap();
    }
    let mut records = ["SNAP_1", "snap_1"].map(|name| {
        let mut r = SessionRecord::new(store.workspace.clone(), name);
        r.checkpoints.push(CheckpointRecord::new(
            CheckpointId(name.into()),
            TurnId::new(),
            "before_turn",
        ));
        store.save(&mut r).unwrap();
        r
    });
    store.delete(&records[0].id).unwrap();
    assert!(storage.open_dir_nofollow("snap_1").is_ok());
    assert_eq!(storage.open_dir_nofollow("SNAP_1").is_ok(), insensitive);
    store.save(&mut records[1]).unwrap();
    store.delete(&records[1].id).unwrap();
    assert!(snapshots.list().unwrap().is_empty());
}

#[test]
fn unreadable_receipt_page_does_not_starve_valid_work_across_store_reopens() {
    let root = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(root.path()).unwrap();
    let snapshots = CheckpointStore::new(root.path()).unwrap();
    let (id, _) = snapshots.snapshot_created("before_turn").unwrap();
    store.queue_rejected_checkpoints(&[id]).unwrap();
    let dir = store
        .directory
        .open_dir(DELETED)
        .unwrap()
        .open_dir(PENDING)
        .unwrap();
    for i in 0..RECEIPTS_PER_PASS {
        dir.create_dir(format!("{i:032x}")).unwrap();
    }
    let mut peer = SessionRecord::new(store.workspace.clone(), "peer");
    for _ in 0..2 {
        JsonSessionStore::for_workspace(root.path())
            .unwrap()
            .save(&mut peer)
            .unwrap();
    }
    assert!(snapshots.list().unwrap().is_empty());
    assert!(
        dir.symlink_metadata(format!("{:032x}", 0))
            .unwrap()
            .is_dir()
    );
}

#[cfg(unix)]
#[test]
fn both_native_allocation_errors_preserve_their_recovery_classification() {
    for errno in [libc::ENOSPC, libc::EDQUOT] {
        let error = io::Error::from_raw_os_error(errno);
        assert!(crate::pinned_dir::allocation_failed(&error));
        assert!(matches!(
            store_io(error),
            SessionStoreError::AllocationFailed { .. }
        ));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn only_explicit_deletion_spends_reserved_space_and_preserves_shared_files() {
    let temp = tempfile::tempdir().unwrap();
    let store = JsonSessionStore::for_workspace(temp.path()).unwrap();
    let id = SessionId::parse("victim").unwrap();
    let reserve = store.root.join(DELETE_RESERVE);
    std::fs::write(&reserve, b"test reserve").unwrap();
    let exhausted = || store_io(io::Error::from_raw_os_error(libc::EDQUOT));
    let mut calls = 0;
    store
        .with_space_recovery(None, || {
            calls += 1;
            if calls == 1 { Err(exhausted()) } else { Ok(()) }
        })
        .unwrap();
    assert!(reserve.exists());
    store
        .with_space_recovery(Some(&id), || {
            if reserve.exists() {
                Err(exhausted())
            } else {
                Ok(())
            }
        })
        .unwrap();
    let other = temp.path().join("other");
    std::fs::write(&other, b"keep").unwrap();
    std::fs::hard_link(&other, &reserve).unwrap();
    let error = store
        .with_space_recovery(Some(&id), || Err(exhausted()))
        .unwrap_err();
    assert!(matches!(error, SessionStoreError::DeletionIncomplete { id, .. } if id == "victim"));
    assert_eq!(std::fs::read(&reserve).unwrap(), b"keep");
    std::fs::remove_file(&reserve).unwrap();
    std::os::unix::fs::symlink(&other, &reserve).unwrap();
    assert!(!store.release_deletion_space());
    assert_eq!(std::fs::read(other).unwrap(), b"keep");
}
