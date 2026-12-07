use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::checkpoint::{CheckpointId, CheckpointStore, SnapshotOutcome, SnapshotSkip};
use crate::runtime::AgentRuntime;
use crate::runtime::event::{RuntimeEvent, TurnId, emit};
use crate::session_store::{
    CheckpointRecord, JsonSessionStore, PreparedRestore, SessionId, SessionStoreError,
};

impl AgentRuntime {
    /// Prepare a new workspace from a checkpoint, carrying this runtime's
    /// active restrictions into the copy. Run on a worker because it copies files.
    /// Call [`PreparedRestore::commit`] to keep the new workspace and session.
    pub fn prepare_restore(
        &self,
        session: &SessionId,
        selector: &str,
        cancel: &CancellationToken,
    ) -> Result<PreparedRestore, SessionStoreError> {
        let workspace = self
            .workspace
            .as_deref()
            .ok_or_else(|| SessionStoreError::Io {
                message: "restore: the runtime has no workspace".into(),
            })?;
        let active = crate::AgentConfig {
            default_permission_mode: self
                .config
                .default_permission_mode
                .stricter(self.permission_mode()),
            ..self.config.clone()
        };
        JsonSessionStore::for_pinned_workspace(workspace)?.prepare_restore_with_config(
            session,
            selector,
            Some(&active),
            cancel,
        )
    }

    /// Enable an automatic end-of-turn snapshot for the given workspace
    /// root.
    ///
    /// If checkpoint storage cannot be created, checkpoints stay disabled, the
    /// reason is pushed to `warnings`, and the runtime is still returned.
    #[must_use]
    pub fn with_checkpoints(
        mut self,
        workspace: impl Into<PathBuf>,
        warnings: &mut Vec<String>,
    ) -> Self {
        if !self.config.checkpoints_enabled || !crate::runtime_launch::tools_enabled() {
            return self;
        }
        match CheckpointStore::new(workspace) {
            Ok(store) => {
                self.checkpoints = Some(Arc::new(
                    store.with_max_snapshots(self.config.checkpoint_max_snapshots),
                ));
            }
            Err(error) => warnings.push(format!("checkpoints disabled: {error}")),
        }
        self
    }

    pub(super) async fn snapshot_completed_turn(
        &self,
        turn_id: &TurnId,
        cancel: &CancellationToken,
        tx: &mpsc::UnboundedSender<RuntimeEvent>,
    ) {
        let Some(store) = self.checkpoints.as_ref() else {
            return;
        };
        let label = "after_turn";
        // Full workspace copy: run it on the blocking pool so a large repo
        // can't stall the async executor for the duration of the copy. The
        // token lets Esc/quit abort the copy promptly (see `CheckpointStore::
        // snapshot`) rather than after the whole tree has been copied.
        let store = Arc::clone(store);
        let cancel = cancel.clone();
        let events = tx.clone();
        let lang = self.ui_lang();
        let previous = match &self.persistence {
            Some(persistence) => persistence
                .record
                .lock()
                .await
                .checkpoints
                .last()
                .filter(|point| point.label == label)
                .map(|point| point.id.clone()),
            None => None,
        };
        let idle_jobs = match &self.jobs {
            Some(jobs) => jobs.idle_workspace().await.map(Some),
            None => Ok(None),
        };
        let outcome = match idle_jobs {
            Ok(idle_jobs) => tokio::task::spawn_blocking(move || {
                let _idle_jobs = idle_jobs;
                if !cancel.is_cancelled()
                    && let Some(available) = store.low_space_warning()
                {
                    emit(
                        &events,
                        RuntimeEvent::Warning {
                            message: crate::tr_with(
                                lang,
                                crate::TextId::CheckpointLowSpace,
                                &[("mib", &(available >> 20).to_string())],
                            ),
                        },
                    );
                }
                store
                    .snapshot_after_turn(previous.as_ref(), &cancel)
                    .map_err(|error| error.to_string())
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result),
            Err(error) => Err(error.to_string()),
        };
        let failure = match outcome {
            Ok(SnapshotOutcome::Created {
                id,
                logical_bytes,
                prune_warnings,
            }) => {
                for message in prune_warnings {
                    emit(tx, RuntimeEvent::Warning { message });
                }
                self.record_checkpoint(id.clone(), turn_id.clone(), label, logical_bytes)
                    .await;
                emit(
                    tx,
                    RuntimeEvent::CheckpointCreated {
                        id,
                        label: label.to_string(),
                    },
                );
                return;
            }
            // Cancelled: the turn is being torn down anyway, so say nothing.
            Ok(SnapshotOutcome::Skipped(SnapshotSkip::Cancelled)) => return,
            // Over the entry budget: warn once (the turn it trips), then the
            // session latch keeps every later turn silent.
            Ok(SnapshotOutcome::Skipped(SnapshotSkip::TooLarge { first })) => {
                if first {
                    emit(
                        tx,
                        RuntimeEvent::Warning {
                            message: crate::tr_with(
                                self.ui_lang(),
                                crate::TextId::CheckpointDisabledTooLarge,
                                &[(
                                    "limit",
                                    &crate::checkpoint::MAX_SNAPSHOT_ENTRIES.to_string(),
                                )],
                            ),
                        },
                    );
                }
                return;
            }
            Err(error) => error,
        };
        // A checkpoint failure leaves the completed response usable.
        emit(
            tx,
            RuntimeEvent::Warning {
                message: crate::tr_with(
                    self.ui_lang(),
                    crate::TextId::CheckpointSnapshotFailed,
                    &[("label", label), ("error", &failure)],
                ),
            },
        );
    }

    async fn record_checkpoint(
        &self,
        id: CheckpointId,
        turn_id: TurnId,
        label: &str,
        logical_bytes: u64,
    ) {
        if self.persistence.is_none() {
            return;
        }
        let checkpoint = CheckpointRecord {
            logical_bytes: Some(logical_bytes),
            ..CheckpointRecord::new(id, turn_id, label)
        };
        // Save the checkpoint and the final assistant entry in one revision.
        self.persist_with(|record| {
            record.checkpoints.push(checkpoint);
            let cap = self.config.checkpoint_max_snapshots;
            if cap > 0 && record.checkpoints.len() > cap {
                let excess = record.checkpoints.len() - cap;
                record.checkpoints.drain(..excess);
            }
        })
        .await;
    }
}
