//! Immutable, authenticated transcript segments written before compaction.

use std::collections::HashSet;
use std::ops::ControlFlow;

use cap_fs_ext::DirExt;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::runtime::TurnId;
use crate::session_entry::{EntryKind, SessionEntry};

const ARCHIVES_DIR: &str = "archives";

#[derive(Clone, Copy)]
enum ArchiveWalk {
    Read,
    MarkSurvivor,
    Reclaim,
}

impl JsonSessionStore {
    pub(crate) fn save_compaction_archive(
        &self,
        summary_id: &str,
        entries: Vec<Arc<SessionEntry>>,
    ) -> Result<(), SessionStoreError> {
        let mut record = SessionRecord::new(self.workspace.clone(), "");
        record.id = SessionId::parse(summary_id)?;
        record.entries = entries;
        self.save_archive(&mut record)
    }

    pub(crate) fn discard_compaction_archive(&self, summary_id: &str) {
        if let Ok(id) = SessionId::parse(summary_id)
            && let Ok(store) = self.archive_store(false)
            && let Ok(_guard) = StoreLock::acquire(&store.directory, true, None)
        {
            let _ = store.remove_archive_indexes([id]);
        }
    }

    pub(in crate::session_store) fn save_archive(
        &self,
        record: &mut SessionRecord,
    ) -> Result<(), SessionStoreError> {
        self.archive_store(true)?.save(record)
    }

    pub(in crate::session_store) fn publish_archives(
        &self,
        primary: &StoreLock,
        cancel: &CancellationToken,
        archives: impl Iterator<Item = Result<SessionRecord, serde_json::Error>>,
    ) -> Result<(), SessionStoreError> {
        let store = self.archive_store(true)?;
        let guard = StoreLock::acquire_after(primary, &store.directory, Some(cancel))?;
        for archive in archives {
            check_scan_cancelled(cancel)?;
            let mut record = archive.map_err(|e| SessionStoreError::Serialization {
                message: e.to_string(),
            })?;
            store.publish_prepared(&super::super::prepare_record(&mut record)?, &guard)?;
        }
        Ok(())
    }

    pub(super) fn archive_store(&self, create: bool) -> Result<Self, SessionStoreError> {
        let directory = if create {
            crate::pinned_dir::owned_child(&self.directory, ARCHIVES_DIR)
        } else {
            self.directory.open_dir_nofollow(ARCHIVES_DIR)
        }
        .map_err(store_io)?;
        Ok(self.with_archive_dir(directory))
    }

    fn with_archive_dir(&self, directory: Dir) -> Self {
        Self {
            root: self.root.join(ARCHIVES_DIR),
            directory: Arc::new(directory),
            ..self.clone()
        }
    }

    /// The caller holds the primary store's exclusive lock. Consider only
    /// segments reachable from the deleted record. A compaction may already
    /// have written a segment whose new summary is still waiting to save.
    pub(super) fn reclaim_archive_head(
        &self,
        head: &SessionId,
        primary: &StoreLock,
    ) -> Result<(), SessionStoreError> {
        let store = match self.directory.open_dir_nofollow(ARCHIVES_DIR) {
            Ok(dir) => self.with_archive_dir(dir),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(store_io(e)),
        };
        let _guard = StoreLock::acquire_after(primary, &store.directory, None)?;
        let cancel = CancellationToken::new();
        let mut chain = Vec::new();
        store.walk_archive_chain(head.clone(), &cancel, ArchiveWalk::Reclaim, |archive| {
            chain.push(archive.id);
            Ok(ControlFlow::Continue(()))
        })?;
        let mut unused: HashSet<_> = chain.iter().cloned().collect();
        if !unused.is_empty() {
            for entry in self.directory.entries().map_err(store_io)? {
                let Some(name) =
                    reference_file_name(&self.directory, entry.map_err(store_io)?.file_name())
                else {
                    continue;
                };
                let (record, _) = self.read_while_locked(&self.root.join(name), None)?;
                if let Some(other) = archive_id(&record.entries)? {
                    // Any signed survivor protects its segments, including a
                    // conversation resumed after a workspace move.
                    store.walk_archive_chain(
                        other,
                        &cancel,
                        ArchiveWalk::MarkSurvivor,
                        |archive| {
                            unused.remove(&archive.id);
                            Ok(if unused.is_empty() {
                                ControlFlow::Break(())
                            } else {
                                ControlFlow::Continue(())
                            })
                        },
                    )?;
                }
                if unused.is_empty() {
                    break;
                }
            }
        }
        // Even an already unlinked head can have orphan chunks after a crash.
        store.remove_archive_indexes(chain.into_iter().rev().filter(|id| unused.contains(id)))
    }

    fn remove_archive_indexes(
        &self,
        archives: impl IntoIterator<Item = SessionId>,
    ) -> Result<(), SessionStoreError> {
        // Oldest first. The next newer index is the durable pointer on retry.
        for id in archives {
            match self.directory.remove_file(format!("{}.json", id.as_str())) {
                Ok(()) => self.sync_indexes()?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(store_io(e)),
            }
        }
        self.sync_indexes()?;
        chunks::collect(&self.directory)
    }

    /// Walk newest to oldest. A segment can carry the summary of its
    /// predecessor, so each compaction saves only the newly folded entries.
    pub(in crate::session_store) fn visit_archives(
        &self,
        entries: &[Arc<SessionEntry>],
        cancel: &CancellationToken,
        visit: impl FnMut(SessionRecord) -> Result<ControlFlow<()>, SessionStoreError>,
    ) -> Result<(), SessionStoreError> {
        let Some(head) = archive_id(entries)? else {
            return Ok(());
        };
        self.archive_store(false)?
            .walk_archive_chain(head, cancel, ArchiveWalk::Read, visit)
    }

    fn walk_archive_chain(
        &self,
        mut next: SessionId,
        cancel: &CancellationToken,
        mode: ArchiveWalk,
        mut visit: impl FnMut(SessionRecord) -> Result<ControlFlow<()>, SessionStoreError>,
    ) -> Result<(), SessionStoreError> {
        let mut seen = HashSet::new();
        loop {
            check_scan_cancelled(cancel)?;
            if !seen.insert(next.clone()) {
                return Err(store_io(std::io::Error::other("cyclic transcript archive")));
            }
            let path = self.path_for(&next)?;
            // Read the signed id directly. The normal resume loader permits
            // rebinding a copied session file to its filename.
            let read = match mode {
                ArchiveWalk::Read => self.read_sized(&path, Some(cancel)),
                ArchiveWalk::MarkSurvivor | ArchiveWalk::Reclaim => {
                    self.read_while_locked(&path, Some(cancel))
                }
            };
            let record = match read {
                Ok((record, _)) => record,
                Err(SessionStoreError::NotFound { .. }) if matches!(mode, ArchiveWalk::Reclaim) => {
                    return Ok(());
                }
                Err(e) => return Err(e),
            };
            // Cleanup follows authenticated IDs inside one pinned archive directory.
            // Its signed records can span several workspace names after a move.
            // Readers use paths in the transcript and must still bind the workspace.
            if record.id != next
                || (matches!(mode, ArchiveWalk::Read) && record.workspace != self.workspace)
            {
                return Err(SessionStoreError::AuthenticationFailed {
                    path: path.display().to_string(),
                });
            }
            let parent = archive_id(&record.entries)?;
            if visit(record)?.is_break() {
                return Ok(());
            }
            let Some(parent) = parent else {
                return Ok(());
            };
            next = parent;
        }
    }

    /// A turn can have a live rejected steer and an archived opening prompt.
    /// Keep only candidates with no confirmed user entry in either place.
    pub(crate) fn retain_unconfirmed_turns(
        &self,
        entries: &[Arc<SessionEntry>],
        turns: &mut HashSet<TurnId>,
        cancel: &CancellationToken,
    ) -> Result<(), SessionStoreError> {
        fn remove_confirmed(turns: &mut HashSet<TurnId>, entries: &[Arc<SessionEntry>]) {
            for entry in entries {
                if entry.unsent.is_none()
                    && matches!(entry.kind, EntryKind::User { .. })
                    && let Some(id) = &entry.turn_id
                {
                    turns.remove(id);
                }
            }
        }

        if !turns.is_empty() {
            remove_confirmed(turns, entries);
        }
        if !turns.is_empty() {
            self.visit_archives(entries, cancel, |archive| {
                remove_confirmed(turns, &archive.entries);
                Ok(if turns.is_empty() {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                })
            })?;
        }
        Ok(())
    }

    /// Handoff for a saved session, sampled in the caller's pinned workspace.
    pub fn session_evidence(
        &self,
        record: &SessionRecord,
        cancel: &CancellationToken,
    ) -> Result<crate::TaskEvidence, SessionStoreError> {
        let mut task = self.task_evidence(&record.entries, cancel)?;
        task.baseline = record.workspace_baseline.clone();
        task.workspace = Some(self.workspace.display().to_string());
        if task.commands.iter().any(|c| c.tree_before.is_some()) {
            task.current_tree = crate::WorkspaceBaseline::sample_tree(&self.workspace);
        }
        task.update_pending_checks();
        Ok(task)
    }

    /// Fold the authenticated originals in conversation order. Keep a single archive
    /// segment in memory; deep chains cost a second read of all but the oldest.
    pub fn task_evidence(
        &self,
        entries: &[Arc<SessionEntry>],
        cancel: &CancellationToken,
    ) -> Result<crate::TaskEvidence, SessionStoreError> {
        let mut evidence = crate::TaskEvidence::default();
        let mut users = HashSet::new();
        let mut fold = |segment: &[Arc<SessionEntry>]| {
            for entry in segment {
                if has_archive(entry)
                    || (matches!(entry.kind, EntryKind::User { .. })
                        && !users.insert(entry.id.clone()))
                {
                    continue;
                }
                evidence.entry(entry);
            }
        };
        let mut newer = Vec::new();
        let mut oldest: Option<SessionRecord> = None;
        self.visit_archives(entries, cancel, |record| {
            if let Some(previous) = oldest.replace(record) {
                newer.push(previous.id);
            }
            Ok(ControlFlow::Continue(()))
        })?;
        if let Some(record) = oldest {
            fold(&record.entries);
        }
        if !newer.is_empty() {
            let archives = self.archive_store(false)?;
            for id in newer.into_iter().rev() {
                check_scan_cancelled(cancel)?;
                let path = archives.path_for(&id)?;
                let (record, _) = archives.read_sized(&path, Some(cancel))?;
                if record.id != id || record.workspace != self.workspace {
                    return Err(SessionStoreError::AuthenticationFailed {
                        path: path.display().to_string(),
                    });
                }
                fold(&record.entries);
            }
        }
        fold(entries);
        evidence.update_pending_checks();
        Ok(evidence)
    }

    /// Expand the transcript of a loaded session for display. A summary from
    /// before transcript archiving remains in place.
    pub fn transcript_entries(
        &self,
        record: &SessionRecord,
        cancel: &CancellationToken,
    ) -> Result<Vec<Arc<SessionEntry>>, SessionStoreError> {
        Ok(self
            .collect_transcript(record, cancel, |_| true)?
            .expect("all transcript segments were accepted"))
    }

    pub(in crate::session_store) fn transcript_for_resume(
        &self,
        record: &SessionRecord,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<Arc<SessionEntry>>>, SessionStoreError> {
        let mut remaining_entries = MAX_SESSION_ENTRIES.saturating_sub(record.entries.len());
        let mut remaining_bytes = MAX_SESSION_BODY_BYTES;
        if !crate::session_store::charge_json(record, &mut remaining_bytes) {
            return Ok(None);
        }
        self.collect_transcript(record, cancel, |entries| {
            let Some(remaining) = remaining_entries.checked_sub(entries.len()) else {
                return false;
            };
            remaining_entries = remaining;
            crate::session_store::charge_json(&entries, &mut remaining_bytes)
        })
    }

    fn collect_transcript(
        &self,
        record: &SessionRecord,
        cancel: &CancellationToken,
        mut keep: impl FnMut(&[Arc<SessionEntry>]) -> bool,
    ) -> Result<Option<Vec<Arc<SessionEntry>>>, SessionStoreError> {
        let mut segments = Vec::new();
        let mut fits = true;
        self.visit_archives(&record.entries, cancel, |archive| {
            if !keep(&archive.entries) {
                fits = false;
                return Ok(ControlFlow::Break(()));
            }
            segments.push(archive.entries);
            Ok(ControlFlow::Continue(()))
        })?;
        if !fits {
            return Ok(None);
        }
        // The first summary sits after the system prompt. Replace it at that
        // position, preserving the system prompt and retained tail.
        let summary = record.entries.iter().position(has_archive);
        let Some(summary) = summary else {
            return Ok(Some(record.entries.clone()));
        };
        let mut transcript = record.entries[..summary].to_vec();
        for segment in segments.into_iter().rev() {
            transcript.extend(segment.into_iter().filter(|entry| !has_archive(entry)));
        }
        transcript.extend_from_slice(&record.entries[summary + 1..]);
        crate::session_store::restore::retain_original_users(&mut transcript);
        Ok(Some(transcript))
    }
}

pub(in crate::session_store) fn archive_id(
    entries: &[Arc<SessionEntry>],
) -> Result<Option<SessionId>, SessionStoreError> {
    entries
        .iter()
        .find(|entry| has_archive(entry))
        .map(|entry| SessionId::parse(&entry.id))
        .transpose()
}

fn has_archive(entry: &Arc<SessionEntry>) -> bool {
    matches!(
        entry.kind,
        EntryKind::Compaction {
            has_archive: true,
            ..
        }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive(store: &JsonSessionStore, entries: Vec<Arc<SessionEntry>>) -> Arc<SessionEntry> {
        let mut summary = SessionEntry::compaction("summary", entries.len());
        let EntryKind::Compaction { has_archive, .. } = &mut summary.kind else {
            panic!("expected compaction");
        };
        *has_archive = true;
        store.save_compaction_archive(&summary.id, entries).unwrap();
        Arc::new(summary)
    }

    #[test]
    fn deleting_sessions_reclaims_their_archives_after_the_last_reference() {
        let workspace = tempfile::tempdir().unwrap();
        let root = crate::canonicalize(workspace.path()).unwrap();
        let store = JsonSessionStore::for_pinned_workspace(&root).unwrap();
        let old = archive(&store, vec![Arc::new(SessionEntry::user("shared history"))]);
        let recent = archive(
            &store,
            vec![old.clone(), Arc::new(SessionEntry::user("newer history"))],
        );
        let pending = archive(&store, vec![Arc::new(SessionEntry::user("unpublished"))]);
        let archive_store = store.archive_store(false).unwrap();
        let present = |entry: &SessionEntry| {
            archive_store
                .load(&SessionId::parse(&entry.id).unwrap())
                .is_ok()
        };
        let mut original = SessionRecord::new(root.clone(), "system");
        original.entries.push(recent.clone());
        store.save(&mut original).unwrap();
        let mut sibling = SessionRecord::new(root, "system");
        sibling.entries.push(old.clone());
        store.save(&mut sibling).unwrap();

        for name in ["说明", "说明.txt", "笔记.无关", "说明.json", "καφές.JSON"] {
            store.directory.write(name, "unrelated note").unwrap();
        }
        store.delete(&original.id).unwrap();
        assert!(present(&old));
        assert!(!present(&recent));
        assert!(present(&pending));
        let entries = store
            .transcript_entries(&store.load(&sibling.id).unwrap(), &CancellationToken::new())
            .unwrap();
        assert!(
            matches!(&entries[1].kind, EntryKind::User { content } if content.text() == "shared history")
        );
        store.delete(&sibling.id).unwrap();
        assert!(!present(&old));
        assert!(present(&pending));
        assert!(store.take_diagnostics().is_empty());
    }
    #[test]
    fn a_fenced_compaction_reclaims_only_archives_unreferenced_by_survivors() {
        let root = tempfile::tempdir().unwrap();
        let store = JsonSessionStore::for_workspace(root.path()).unwrap();
        let shared = archive(
            &store,
            vec![Arc::new(SessionEntry::user("shared original"))],
        );
        let mut source = SessionRecord::new(store.workspace.clone(), "deleted");
        source.entries.push(shared.clone());
        store.save(&mut source).unwrap();
        let mut survivor = SessionRecord::new(store.workspace.clone(), "survivor");
        survivor.entries.push(shared.clone());
        store.save(&mut survivor).unwrap();
        let late = archive(
            &store,
            vec![
                shared.clone(),
                Arc::new(SessionEntry::user("private original")),
            ],
        );
        store.delete(&source.id).unwrap();
        let broken = store.root.join("broken.json");
        std::fs::write(&broken, "{").unwrap();
        source.entries = vec![late.clone()];
        assert!(matches!(
            store.save(&mut source),
            Err(SessionStoreError::Deleted { .. })
        ));
        let archives = store.root.join(ARCHIVES_DIR);
        assert!(archives.join(format!("{}.json", late.id)).exists());
        std::fs::remove_file(broken).unwrap();
        let peer = JsonSessionStore::for_workspace(root.path()).unwrap();
        peer.save(&mut survivor).unwrap();
        assert!(!archives.join(format!("{}.json", late.id)).exists());
        assert!(archives.join(format!("{}.json", shared.id)).exists());
        assert!(peer.transcript_entries(&survivor, &CancellationToken::new()).unwrap().iter()
            .any(|e| matches!(&e.kind, EntryKind::User{content} if content.text()=="shared original")));
    }

    #[test]
    fn moved_compacted_sessions_reclaim_private_snapshots_and_keep_shared_history() {
        let temp = tempfile::tempdir().unwrap();
        let old = temp.path().join("old");
        let moved = temp.path().join("moved");
        std::fs::create_dir(&old).unwrap();
        let store = JsonSessionStore::for_workspace(&old).unwrap();
        let snapshots = CheckpointStore::new(&old).unwrap();
        let (point, _) = snapshots.snapshot_created("after_turn").unwrap();
        let shared = archive(&store, vec![Arc::new(SessionEntry::user("shared"))]);
        let private = archive(
            &store,
            vec![shared.clone(), Arc::new(SessionEntry::user("private"))],
        );
        let mut source = SessionRecord::new(store.workspace.clone(), "source");
        source.entries.push(private.clone());
        source.checkpoints.push(crate::CheckpointRecord::new(
            point,
            TurnId::new(),
            "after_turn",
        ));
        store.save(&mut source).unwrap();
        let mut survivor = SessionRecord::new(store.workspace.clone(), "survivor");
        survivor.entries.push(shared.clone());
        store.save(&mut survivor).unwrap();
        drop((snapshots, store));
        std::fs::rename(&old, &moved).unwrap();
        let store = JsonSessionStore::for_workspace(&moved).unwrap();
        // Resuming a surviving record updates its workspace while its original
        // archive remains signed under the pre-move name.
        survivor.workspace.clone_from(&store.workspace);
        store.save(&mut survivor).unwrap();
        let archives = store.archive_store(false).unwrap();
        store.delete(&source.id).unwrap();
        assert!(
            CheckpointStore::new(&moved)
                .unwrap()
                .list()
                .unwrap()
                .is_empty()
        );
        assert!(
            archives
                .load(&SessionId::parse(&private.id).unwrap())
                .is_err()
        );
        assert!(
            archives
                .load(&SessionId::parse(&shared.id).unwrap())
                .is_ok()
        );
        store.delete(&survivor.id).unwrap();
        assert!(
            archives
                .load(&SessionId::parse(&shared.id).unwrap())
                .is_err()
        );
        assert!(store.take_diagnostics().is_empty());
    }

    #[test]
    fn deletion_reclaims_orphan_archive_chunks_after_head_unlink() {
        let root = tempfile::tempdir().unwrap();
        let store = JsonSessionStore::for_workspace(root.path()).unwrap();
        let archives = store.archive_store(true).unwrap();
        let mut items = Vec::new();
        for text in ["private archive", "surviving archive"] {
            let fold = archive(&store, vec![Arc::new(SessionEntry::user(text))]);
            let path = archives
                .path_for(&SessionId::parse(&fold.id).unwrap())
                .unwrap();
            let manifest =
                chunks::write(&archives.directory, &std::fs::read(&path).unwrap()).unwrap();
            let json: serde_json::Value = serde_json::from_slice(&manifest).unwrap();
            std::fs::write(&path, manifest).unwrap();
            let chunk = archives
                .root
                .join("chunks")
                .join(format!("{}.bin", json["chunks"][0].as_str().unwrap()));
            let mut record = SessionRecord::new(store.workspace.clone(), text);
            record.entries.push(fold);
            store.save(&mut record).unwrap();
            items.push((record, path, chunk));
        }
        std::fs::remove_file(&items[0].1).unwrap();
        assert!(items[0].2.exists());
        store.delete(&items[0].0.id).unwrap();
        assert!(!items[0].2.exists());
        assert!(items[1].2.exists());
        assert!(
            store
                .transcript_entries(&items[1].0, &CancellationToken::new())
                .is_ok()
        );
    }
}
