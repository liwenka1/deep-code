use super::*;
use crate::session_store::{SessionStore, TurnRecord};

fn save_point(
    record: &mut SessionRecord,
    turn: &TurnId,
    label: &str,
    number: usize,
) -> CheckpointId {
    let id = CheckpointId(format!("{label}_{number}"));
    std::fs::create_dir_all(record.workspace.join(".deep-code/checkpoints").join(&id.0)).unwrap();
    record
        .checkpoints
        .push(CheckpointRecord::new(id.clone(), turn.clone(), label));
    id
}

#[test]
fn deleting_sessions_reclaims_checkpoints_after_the_last_reference() {
    let parent = tempfile::tempdir().unwrap();
    let workspace = parent.path().join("project");
    std::fs::create_dir(&workspace).unwrap();
    let store = JsonSessionStore::for_workspace(&workspace).unwrap();
    let workspace = store.workspace_path();
    let snapshots = CheckpointStore::new(workspace).unwrap();
    let content = b"snapshot contents";
    std::fs::write(workspace.join("source.txt"), content).unwrap();

    let mut original = SessionRecord::new(workspace.to_path_buf(), "system");
    let turn = TurnId::new();
    original.turns.push(TurnRecord::new(turn.clone()));
    original.entries.push(Arc::new(
        SessionEntry::user("question").with_turn_id(turn.clone()),
    ));
    original.entries.push(Arc::new(
        SessionEntry::assistant("answer", None, Vec::new()).with_turn_id(turn.clone()),
    ));
    let shared = save_point(&mut original, &turn, "after_turn", 1);
    std::fs::write(
        workspace
            .join(".deep-code/checkpoints")
            .join(&shared.0)
            .join("source.txt"),
        content,
    )
    .unwrap();
    let (private, _) = snapshots.snapshot_created("after_turn").unwrap();
    original.checkpoints.push(CheckpointRecord::new(
        private.clone(),
        turn.clone(),
        "after_turn",
    ));
    original.checkpoints.push(CheckpointRecord::new(
        CheckpointId("before_turn_0".into()),
        turn,
        "before_turn",
    ));
    store.save(&mut original).unwrap();

    let mut other = SessionRecord::new(workspace.to_path_buf(), "system");
    other.entries.clone_from(&original.entries);
    other.turns.clone_from(&original.turns);
    let mut alias = original.checkpoints[0].clone();
    alias.id = CheckpointId(format!("{}@{}", shared.0, uuid::Uuid::new_v4().simple()));
    other.checkpoints.push(alias);
    store.save(&mut other).unwrap();
    // A live turn can create its snapshot before saving any reference to it.
    let (pending, _) = snapshots.snapshot_created("after_turn").unwrap();

    store.delete(&original.id).unwrap();
    let saved = snapshots.list().unwrap();
    assert!(!saved.contains(&private));
    assert!(saved.contains(&shared));
    assert!(saved.contains(&pending));

    let restored = store
        .prepare_restore(&other.id, "1", &CancellationToken::new())
        .unwrap();
    assert_eq!(restored.point.id, other.checkpoints[0].id);
    assert_eq!(
        snapshots
            .measure_logical_bytes(&restored.point.id, &CancellationToken::new())
            .unwrap(),
        content.len() as u64
    );
    store.delete(&other.id).unwrap();
    assert_eq!(snapshots.list().unwrap(), vec![pending]);
    assert_eq!(
        std::fs::read(restored.record().workspace.join("source.txt")).unwrap(),
        content,
    );
    assert!(store.take_diagnostics().is_empty());
}

fn fold(store: &JsonSessionStore, record: &mut SessionRecord) {
    let plan = crate::compaction::plan_compaction(&record.entries, None).unwrap();
    let mut result = crate::compaction::apply_compaction(&record.entries, &plan, "handover".into());
    let summary = Arc::make_mut(&mut result.entries[1]);
    let EntryKind::Compaction { has_archive, .. } = &mut summary.kind else {
        panic!("expected compaction summary");
    };
    let entries = plan
        .archived(&record.entries)
        .iter()
        .filter(|entry| entry.unsent.is_none())
        .cloned()
        .collect();
    store.save_compaction_archive(&summary.id, entries).unwrap();
    *has_archive = true;
    record.entries = result.entries;
}

#[test]
fn restore_fork_keeps_project_restrictions_without_copying_credentials_or_grants() {
    use crate::{AgentConfig, NetworkMode, PermissionMode, SandboxMode};

    let parent = tempfile::tempdir().unwrap();
    let workspace = parent.path().join("project");
    std::fs::create_dir(&workspace).unwrap();
    let workspace = crate::canonicalize(&workspace).unwrap();
    let store = JsonSessionStore::for_pinned_workspace(&workspace).unwrap();
    let global = parent.path().join("global.toml");
    std::fs::write(
        &global,
        "[sandbox]\nnetwork = 'always'\nmode = 'off'\n[approval]\ndefault_mode = 'yolo'\n",
    )
    .unwrap();
    std::fs::write(
        workspace.join(".deep-code/config.toml"),
        "[sandbox]\nnetwork = 'never'\nmode = 'os'\nallow_irreversible = ['npm publish']\n\
         [approval]\ndefault_mode = 'accept_edits'\nauto_allow = ['shell']\n\
         [lsp]\nenabled = false\n[budget]\nturn_steps = 4\n\
         [provider]\napi_key = 'private-placeholder'\nbase_url = 'https://example.invalid'\n",
    )
    .unwrap();
    let mut source = SessionRecord::new(workspace, "system");
    let turn = TurnId::new();
    source.entries.extend([
        Arc::new(SessionEntry::user("question").with_turn_id(turn.clone())),
        Arc::new(SessionEntry::assistant("answer", None, Vec::new()).with_turn_id(turn.clone())),
    ]);
    source.turns.push(TurnRecord::new(turn.clone()));
    save_point(&mut source, &turn, "after_turn", 1);
    store.save(&mut source).unwrap();

    let restore = store
        .prepare_restore(&source.id, "1", &CancellationToken::new())
        .unwrap();
    let fork_workspace = &restore.record().workspace;
    let path = fork_workspace.join(".deep-code/config.toml");
    let text = std::fs::read_to_string(&path).unwrap();
    for excluded in [
        "private-placeholder",
        "example.invalid",
        "auto_allow",
        "allow_irreversible",
    ] {
        assert!(!text.contains(excluded));
    }
    let config = AgentConfig::load_with(Some(global), Some(path), &|_| None).config;
    assert_eq!(config.sandbox_network, NetworkMode::Never);
    assert_eq!(config.sandbox_mode, SandboxMode::Os);
    assert_eq!(config.default_permission_mode, PermissionMode::AcceptEdits);
    assert!(!config.lsp_enabled);
    assert_eq!(config.turn_steps, 4);
}

#[test]
fn session_at_checkpoint_uses_the_round_boundary_even_inside_archives() {
    let workspace = tempfile::tempdir().unwrap();
    let workspace = crate::canonicalize(workspace.path()).unwrap();
    let store = JsonSessionStore::for_pinned_workspace(&workspace).unwrap();
    let mut source = SessionRecord::new(workspace, "system");
    let mut before_ten = None;
    for round in 1..=12 {
        let turn = TurnId::new();
        source.turns.push(TurnRecord::new(turn.clone()));
        source.entries.push(Arc::new(
            SessionEntry::user(format!("question {round}")).with_turn_id(turn.clone()),
        ));
        if round == 10 {
            before_ten = Some(save_point(&mut source, &turn, "before_turn", round));
            source.entries.push(Arc::new(
                SessionEntry::user("steering within 10").with_turn_id(turn.clone()),
            ));
        }
        source.entries.push(Arc::new(
            SessionEntry::assistant(format!("answer {round}"), None, Vec::new())
                .with_turn_id(turn.clone()),
        ));
        save_point(&mut source, &turn, "after_turn", round);
        if round == 10 {
            let mut rejected = SessionEntry::user("rejected steer").with_turn_id(turn);
            rejected.unsent = Some(crate::UnsentMessage {
                error: Some("provider rejected the steer".into()),
                ..Default::default()
            });
            source.entries.push(Arc::new(rejected));
        }
        if round == 2 || round == 12 {
            let id = TurnId::new();
            source.turns.push(TurnRecord::new(id.clone()));
            let mut draft = SessionEntry::user("rejected attachment").with_turn_id(id);
            draft.unsent = Some(crate::UnsentMessage::default());
            source.entries.push(Arc::new(draft));
        }
        if round == 6 || round == 12 {
            fold(&store, &mut source);
        }
    }
    store.save(&mut source).unwrap();
    assert!(source.entries.iter().all(|entry| !matches!(
        &entry.kind, EntryKind::User { content } if content.text() == "question 10"
    )));
    assert!(source.entries.iter().any(|entry| matches!(
        &entry.kind, EntryKind::User { content } if content.text() == "rejected steer"
    )));
    let cancel = CancellationToken::new();
    std::fs::remove_dir(source.workspace.join(".deep-code/checkpoints/after_turn_1")).unwrap();
    let rounds = store.restore_rounds(&source.id, &cancel).unwrap();
    assert_eq!(
        rounds.len(),
        12,
        "failed submissions do not count as rounds"
    );
    assert_eq!(rounds[0].prompt.as_deref(), Some("question 1"));
    assert!(rounds[0].checkpoints.is_empty());
    assert_eq!(rounds[9].prompt.as_deref(), Some("question 10"));
    assert_eq!(rounds[9].checkpoints.len(), 2);
    let entries = store
        .restore_round_entries(&source.id, 10, &cancel)
        .unwrap();
    assert_eq!(entries.len(), 3);
    assert!(
        matches!(&entries[0].kind, EntryKind::User { content } if content.text() == "question 10")
    );
    assert!(
        matches!(&entries[1].kind, EntryKind::User { content } if content.text() == "steering within 10")
    );
    assert!(
        matches!(&entries[2].kind, EntryKind::Assistant { content, .. } if content == "answer 10")
    );
    let before_ten = before_ten.unwrap();
    let projections = [("3", 3), ("10", 10), (before_ten.0.as_str(), 9)];
    for (selector, expected) in projections {
        let (point, fork) = store
            .session_at_checkpoint(&source.id, selector, &cancel)
            .unwrap();
        assert_ne!(source.id, fork.id);
        assert_eq!(point.round, expected + usize::from(point.before_turn));
        assert_eq!(fork.turns.len(), expected);
        assert!(fork.checkpoints.is_empty());
        let transcript = store.transcript_entries(&fork, &cancel).unwrap();
        let prompts: Vec<_> = transcript
            .iter()
            .filter_map(|entry| match &entry.kind {
                EntryKind::User { content } => Some(content.text()),
                _ => None,
            })
            .collect();
        let mut expected_prompts: Vec<_> = (1..=expected)
            .map(|round| format!("question {round}"))
            .collect();
        if expected == 10 {
            expected_prompts.push("steering within 10".into());
        }
        assert_eq!(prompts, expected_prompts);
        assert!(matches!(&transcript.last().unwrap().kind,
            EntryKind::Assistant { content, .. } if content == &format!("answer {expected}")));
    }
    assert_eq!(store.load(&source.id).unwrap(), source);
}

#[test]
fn a_restore_too_long_for_live_history_keeps_readable_original_rounds() {
    let parent = tempfile::tempdir().unwrap();
    let workspace = parent.path().join("original");
    std::fs::create_dir(&workspace).unwrap();
    let workspace = crate::canonicalize(&workspace).unwrap();
    let store = JsonSessionStore::for_pinned_workspace(&workspace).unwrap();
    let mut record = SessionRecord::new(workspace.clone(), "system");
    let first = TurnId::new();
    let middle = TurnId::new();
    let last = TurnId::new();
    let bytes = b"GIF89a-original-round-one-image";
    let image = crate::snapshot_bytes(&workspace, bytes).unwrap();
    let mut archived = vec![
        Arc::new(
            SessionEntry::user_with_images("old question", vec![image]).with_turn_id(first.clone()),
        ),
        Arc::new(
            SessionEntry::assistant("old answer", None, Vec::new()).with_turn_id(first.clone()),
        ),
        Arc::new(SessionEntry::user("long middle round").with_turn_id(middle.clone())),
    ];
    let limit = crate::session_store::MAX_SESSION_ENTRIES;
    archived.extend((archived.len()..limit).map(|_| {
        Arc::new(
            SessionEntry::assistant("middle output", None, Vec::new()).with_turn_id(middle.clone()),
        )
    }));
    let mut summary = SessionEntry::compaction("summary", archived.len());
    let EntryKind::Compaction { has_archive, .. } = &mut summary.kind else {
        unreachable!("compaction entry");
    };
    *has_archive = true;
    store
        .save_compaction_archive(&summary.id, archived)
        .unwrap();
    record.entries.extend([
        Arc::new(summary),
        Arc::new(SessionEntry::user("selected question").with_turn_id(last.clone())),
        Arc::new(
            SessionEntry::assistant("selected answer", None, Vec::new()).with_turn_id(last.clone()),
        ),
    ]);
    record.turns.extend(
        [first, middle, last.clone()]
            .into_iter()
            .map(TurnRecord::new),
    );
    save_point(&mut record, &last, "after_turn", 3);
    store.save(&mut record).unwrap();

    let cancel = CancellationToken::new();
    let fork = store
        .prepare_restore(&record.id, "3", &cancel)
        .unwrap()
        .commit();
    assert!(
        fork.summary.is_some(),
        "the copied history must remain archived"
    );
    let fork_store = JsonSessionStore::for_pinned_workspace(&fork.workspace).unwrap();
    let entries = fork_store
        .restore_round_entries(&fork.id, 1, &cancel)
        .unwrap();
    let [question, answer] = entries.as_slice() else {
        panic!("expected the original question and answer");
    };
    let EntryKind::User { content } = &question.kind else {
        panic!("expected the user's original message");
    };
    assert_eq!(content.text(), "old question");
    let image = content.images().next().unwrap();
    assert!(image.path().starts_with(&fork.workspace));
    assert_eq!(image.read().unwrap(), bytes);
    assert!(
        matches!(&answer.kind, EntryKind::Assistant { content, .. } if content == "old answer")
    );
}

#[test]
fn pruned_and_legacy_summary_only_restore_points_are_reported() {
    let workspace = tempfile::tempdir().unwrap();
    let root = crate::canonicalize(workspace.path()).unwrap();
    let store = JsonSessionStore::for_pinned_workspace(&root).unwrap();
    let turn = TurnId::new();
    let mut record = SessionRecord::new(root.clone(), "system");
    record.turns.push(TurnRecord::new(turn.clone()));
    record
        .entries
        .push(Arc::new(SessionEntry::compaction("old summary", 5)));
    record.entries.push(Arc::new(
        SessionEntry::user("hi").with_turn_id(turn.clone()),
    ));
    record.entries.push(Arc::new(
        SessionEntry::assistant("hello", None, Vec::new()).with_turn_id(turn.clone()),
    ));
    let id = save_point(&mut record, &turn, "after_turn", 1);
    store.save(&mut record).unwrap();
    let cancel = CancellationToken::new();
    assert!(
        store
            .session_at_checkpoint(&record.id, "1", &cancel)
            .unwrap_err()
            .to_string()
            .contains("legacy compaction")
    );
    std::fs::remove_dir(root.join(".deep-code/checkpoints").join(id.0)).unwrap();
    assert!(
        store
            .restore_points(&record.id, &cancel)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .session_at_checkpoint(&record.id, "1", &cancel)
            .unwrap_err()
            .to_string()
            .contains("unavailable")
    );
}

#[test]
fn preparing_or_abandoning_a_restore_never_publishes_a_partial_session() {
    let parent = tempfile::tempdir().unwrap();
    let workspace = parent.path().join("original");
    std::fs::create_dir(&workspace).unwrap();
    let workspace = crate::canonicalize(&workspace).unwrap();
    let store = JsonSessionStore::for_pinned_workspace(&workspace).unwrap();
    let mut record = SessionRecord::new(workspace.clone(), "system");
    let turn = TurnId::new();
    let bytes = b"GIF89a-saved-attachment";
    let image = crate::snapshot_bytes(&workspace, bytes).unwrap();
    record.turns.push(TurnRecord::new(turn.clone()));
    record.entries.push(Arc::new(
        SessionEntry::user_with_images("question", vec![image.clone()]).with_turn_id(turn.clone()),
    ));
    record.entries.push(Arc::new(
        SessionEntry::assistant("done", None, Vec::new()).with_turn_id(turn.clone()),
    ));
    save_point(&mut record, &turn, "after_turn", 1);
    store.save(&mut record).unwrap();
    let cancel = CancellationToken::new();

    let prepared = store.prepare_restore(&record.id, "1", &cancel).unwrap();
    let fork = prepared.record().workspace.clone();
    assert!(fork.is_dir());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&fork).unwrap().permissions().mode() & 0o077,
            0
        );
    }
    drop(prepared);
    assert!(!fork.exists());

    let missing_path = image.path();
    std::fs::remove_file(&missing_path).unwrap();
    let diagnostic = store
        .prepare_restore(&record.id, "1", &cancel)
        .err()
        .expect("a restore with a missing attachment must fail")
        .to_string();
    assert!(
        diagnostic.contains("image unavailable")
            && diagnostic.contains(missing_path.to_string_lossy().as_ref()),
        "{diagnostic}"
    );
    cancel.cancel();
    assert!(matches!(
        store.prepare_restore(&record.id, "1", &cancel),
        Err(SessionStoreError::Cancelled)
    ));
    assert_eq!(std::fs::read_dir(parent.path()).unwrap().count(), 1);
    assert_eq!(store.load(&record.id).unwrap(), record);
}
