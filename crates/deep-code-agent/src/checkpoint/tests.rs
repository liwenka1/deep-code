use super::*;
use std::fs;

#[test]
fn shared_round_ids_resolve_only_to_published_snapshot_names() {
    let suffix = "1234567890abcdef1234567890abcdef";
    let name = "after_turn_123";
    let id = CheckpointId(format!("{name}@{suffix}"));
    assert_eq!(id.storage_name(), name);
    assert!(!is_snapshot_name(&id.0));
    for invalid in [
        format!("../{name}@{suffix}"),
        format!(".staging_123@{suffix}"),
        format!("{name}@{suffix}@{suffix}"),
        format!("junk@{suffix}"),
        format!("{name}@bad"),
    ] {
        assert!(validate_checkpoint_id(&CheckpointId(invalid)).is_err());
    }
}

#[test]
fn copy_file_retrying_copies_contents() {
    // On macOS/Linux this exercises the CoW clone fast path (falling back
    // to fs::copy on non-CoW filesystems); the contract is identical
    // either way: same contents, fs::copy's byte count.
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("a.txt");
    let dst = dir.path().join("b.txt");
    fs::write(&src, "payload").unwrap();
    let bytes = copy_file_retrying(&src, &dst).unwrap();
    assert_eq!(bytes, "payload".len() as u64);
    assert_eq!(fs::read_to_string(&dst).unwrap(), "payload");
}

#[cfg(unix)]
#[test]
fn restored_script_keeps_the_captured_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let workspace = tempfile::tempdir().unwrap();
    let script = workspace.path().join("run.sh");
    fs::write(&script, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o751)).unwrap();
    let store = CheckpointStore::new(workspace.path()).unwrap();
    let (id, _) = store.snapshot_created("after_turn").unwrap();

    fs::set_permissions(&script, fs::Permissions::from_mode(0o600)).unwrap();
    let copy = store.copy_to_tempdir(&id).unwrap();
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&copy.path().join("run.sh")), 0o751);
    assert_eq!(mode(&script), 0o600);
}

/// Listing and copying must both reject an incomplete staging directory.
#[test]
fn staging_and_junk_directories_are_neither_listed_nor_restorable() {
    let workspace = tempfile::tempdir().unwrap();
    fs::write(workspace.path().join("note.txt"), "v1").unwrap();
    let store = CheckpointStore::new(workspace.path()).unwrap();
    let storage = store.storage_root.clone();

    let (good, _) = store.snapshot_created("before_turn").unwrap();

    // Simulate the crash residue and some hand-dropped junk.
    fs::create_dir_all(storage.join(".staging_before_turn_123")).unwrap();
    fs::create_dir_all(storage.join("has.dot")).unwrap();

    let listed = store.list().unwrap();
    assert_eq!(
        listed,
        vec![good.clone()],
        "only publishable snapshots are listed"
    );
    assert!(
        store
            .copy_to_tempdir(&CheckpointId(".staging_before_turn_123".to_string()))
            .is_err(),
        "a staging tree must never be restorable"
    );
    // The workspace was not touched by the rejected restore.
    assert_eq!(
        fs::read_to_string(workspace.path().join("note.txt")).unwrap(),
        "v1"
    );
}

#[test]
fn capture_recognizes_git_and_state_names_using_the_volume_case_rules() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join(".Deep-Code")).unwrap();
    fs::write(root.join(".Deep-Code/note"), "s").unwrap();
    fs::create_dir_all(root.join("sub/.GiT")).unwrap();
    fs::write(root.join("sub/.GiT/note"), "g").unwrap();
    fs::create_dir(root.join("worktree")).unwrap();
    fs::write(root.join("worktree/.GiT"), "w").unwrap();
    fs::write(root.join("file"), "p").unwrap();
    let state_is_reserved = root.join(".deep-code").exists();
    let git_is_reserved = root.join("sub/.git").exists();
    let gitfile_is_reserved = root.join("worktree/.git").exists();

    let store = CheckpointStore::new(root).unwrap();
    let (id, _) = store.snapshot_created("after_turn").unwrap();
    let snapshot = store.storage_root.join(id.storage_name());
    let restored = store.copy_to_tempdir(&id).unwrap();
    for tree in [snapshot.as_path(), restored.path()] {
        assert_eq!(fs::read(tree.join("file")).unwrap(), b"p");
        assert_eq!(tree.join(".Deep-Code/note").exists(), !state_is_reserved);
        assert_eq!(tree.join("sub/.GiT/note").exists(), !git_is_reserved);
        assert_eq!(tree.join("worktree/.GiT").exists(), !gitfile_is_reserved);
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    assert_eq!(
        reuse::match_previous(&store, &id, &CancellationToken::new()),
        Some(
            1 + u64::from(!state_is_reserved)
                + u64::from(!git_is_reserved)
                + u64::from(!gitfile_is_reserved)
        )
    );
}

#[test]
fn snapshot_publishes_atomically() {
    let workspace = tempfile::tempdir().unwrap();
    fs::write(workspace.path().join("note.txt"), "v1").unwrap();
    let store = CheckpointStore::new(workspace.path()).unwrap();
    let storage = store.storage_root.clone();

    let (id, _) = store.snapshot_created("before_turn").unwrap();

    // Published under its real id, with no staging residue left behind.
    assert!(storage.join(&id.0).is_dir());
    let leftovers: Vec<_> = fs::read_dir(&storage)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".staging_"))
        .collect();
    assert!(leftovers.is_empty(), "staging residue: {leftovers:?}");
}

/// An unreadable directory must fail the snapshot, not silently vanish from
/// it. Before this, `filter_map(Result::ok)` dropped the directory *and its
/// whole subtree* and still returned `Ok`, so a partial tree was published
/// as a valid restore point with missing project files.
#[cfg(unix)]
#[test]
fn unreadable_directory_fails_the_snapshot_instead_of_being_skipped() {
    use std::os::unix::fs::PermissionsExt;

    let workspace = tempfile::tempdir().unwrap();
    fs::write(workspace.path().join("keep.txt"), "v1").unwrap();
    let secret = workspace.path().join("locked");
    fs::create_dir(&secret).unwrap();
    fs::write(secret.join("inner.txt"), "hidden").unwrap();
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();

    let store = CheckpointStore::new(workspace.path()).unwrap();
    let result = store.snapshot_created("before_turn");

    // Restore permissions first so tempdir cleanup can succeed regardless.
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o755)).unwrap();

    // Running as root ignores the permission bits entirely; only assert the
    // real behavior when the directory is genuinely unreadable.
    if fs::read_dir(workspace.path().join("locked")).is_ok() && result.is_ok() {
        let ran_as_root = unsafe { libc::geteuid() } == 0;
        assert!(ran_as_root, "unreadable dir was silently skipped");
        return;
    }
    let error = result.expect_err("snapshot must fail on an unreadable subtree");
    assert!(
        error.to_string().contains("walk snapshot source"),
        "unexpected error: {error}"
    );
    // Nothing publishable may be left behind.
    assert!(store.list().unwrap().is_empty());
}

#[test]
fn snapshot_and_restore_round_trip() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("note.txt");
    fs::write(&file, "v1").unwrap();

    let store = CheckpointStore::new(workspace.path()).unwrap();
    let (id, _) = store.snapshot_created("before_turn").unwrap();

    fs::write(&file, "v2").unwrap();
    let copy = store.copy_to_tempdir(&id).unwrap();
    assert_eq!(
        fs::read_to_string(copy.path().join("note.txt")).unwrap(),
        "v1"
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), "v2");
}

#[test]
fn restored_workspace_omits_excluded_directories_at_any_depth() {
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    let excluded = [
        "vendor/lib/.git/HEAD",
        "vendor/lib/node_modules/pkg.js",
        ".venv/lib/pkg.py",
    ];
    for path in excluded {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "local").unwrap();
    }
    fs::write(root.join("vendor/lib/main.rs"), "v1").unwrap();
    let store = CheckpointStore::new(root).unwrap();
    let (id, _) = store.snapshot_created("before_turn").unwrap();
    fs::write(root.join("vendor/lib/main.rs"), "v2").unwrap();

    let copy = store.copy_to_tempdir(&id).unwrap();
    assert_eq!(
        fs::read(copy.path().join("vendor/lib/main.rs")).unwrap(),
        b"v1"
    );
    assert_eq!(fs::read(root.join("vendor/lib/main.rs")).unwrap(), b"v2");
    for file in excluded {
        assert!(!copy.path().join(file).exists());
        assert_eq!(fs::read(root.join(file)).unwrap(), b"local");
    }
}

#[cfg(unix)]
#[test]
fn restore_rebases_internal_absolute_links_and_keeps_other_link_targets() {
    use std::os::unix::fs::symlink;
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(workspace.path()).unwrap();
    let root = store.workspace();
    fs::write(root.join("real.txt"), "v1").unwrap();
    symlink(root.join("real.txt"), root.join("absolute")).unwrap();
    symlink("real.txt", root.join("relative")).unwrap();
    symlink(outside.path(), root.join("external")).unwrap();
    let (id, _) = store.snapshot_created("before_turn").unwrap();
    // Older snapshots kept the original spelling of an absolute link verbatim.
    let alias = outside.path().join("project-alias");
    symlink(root, &alias).unwrap();
    let snapshot = store.storage_root.join(id.storage_name());
    symlink(alias.join("real.txt"), snapshot.join("older-link")).unwrap();
    fs::write(root.join("real.txt"), "v2").unwrap();

    let copy = store.copy_to_tempdir(&id).unwrap();
    let dest = crate::paths::canonicalize(copy.path()).unwrap();
    assert_eq!(
        fs::read_link(dest.join("absolute")).unwrap(),
        dest.join("real.txt")
    );
    assert_eq!(
        fs::read_link(dest.join("relative")).unwrap(),
        Path::new("real.txt")
    );
    assert_eq!(
        fs::read_link(dest.join("external")).unwrap(),
        outside.path()
    );
    assert_eq!(fs::read(dest.join("older-link")).unwrap(), b"v1");
    assert_eq!(fs::read(dest.join("absolute")).unwrap(), b"v1");
    assert_eq!(fs::read(root.join("absolute")).unwrap(), b"v2");
}

#[cfg(unix)]
#[test]
fn restored_links_stay_in_the_copy_when_the_project_was_reached_through_an_alias() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let parent = crate::canonicalize(temp.path()).unwrap();
    let project = parent.join("project");
    fs::create_dir_all(project.join("sub")).unwrap();
    let alias = parent.join("short");
    symlink(&project, &alias).unwrap();
    fs::write(project.join("data"), "captured").unwrap();
    symlink("data", project.join("chain")).unwrap();
    symlink(alias.join("chain"), project.join("absolute")).unwrap();
    symlink(alias.join("missing"), project.join("dangling")).unwrap();
    symlink("../../short/data", project.join("sub/back")).unwrap();
    symlink("../data", project.join("sub/relative")).unwrap();

    let store = CheckpointStore::new(&project).unwrap();
    let (point, _) = store.snapshot_created("after_turn").unwrap();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    assert_eq!(
        reuse::match_previous(&store, &point, &CancellationToken::new()),
        Some(8)
    );
    fs::remove_file(&alias).unwrap();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    assert_eq!(
        reuse::match_previous(&store, &point, &CancellationToken::new()),
        None
    );
    fs::write(project.join("data"), "edited").unwrap();
    fs::write(project.join("missing"), "new").unwrap();

    let copy = store.copy_to_tempdir(&point).unwrap();
    let fork = crate::canonicalize(copy.path()).unwrap();
    assert_eq!(
        fs::read_link(fork.join("absolute")).unwrap(),
        fork.join("chain")
    );
    assert_eq!(fs::read(fork.join("absolute")).unwrap(), b"captured");
    assert_eq!(fs::read(fork.join("sub/back")).unwrap(), b"captured");
    assert!(fs::read_link(fork.join("sub/back")).unwrap().is_relative());
    assert_eq!(
        fs::read_link(fork.join("sub/relative")).unwrap(),
        Path::new("../data")
    );
    assert_eq!(
        fs::read_link(fork.join("dangling")).unwrap(),
        fork.join("missing")
    );
    assert!(!fork.join("dangling").exists());
}

#[test]
fn restore_uses_the_saved_directory_when_the_live_entry_is_a_link() {
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = workspace.path();
    fs::create_dir(root.join("dir")).unwrap();
    fs::write(root.join("dir/file"), "saved").unwrap();
    let store = CheckpointStore::new(root).unwrap();
    let (id, _) = store.snapshot_created("before_turn").unwrap();

    fs::remove_dir_all(root.join("dir")).unwrap();
    if !crate::test_symlinks::symlink_dir_for_test(outside.path(), &root.join("dir")) {
        return;
    }
    let copy = store.copy_to_tempdir(&id).unwrap();
    assert_eq!(fs::read(copy.path().join("dir/file")).unwrap(), b"saved");
    assert!(root.join("dir").symlink_metadata().unwrap().is_symlink());
    assert!(!outside.path().join("file").exists());
}

#[cfg(unix)]
#[test]
fn restore_omits_live_special_files() {
    use std::os::unix::fs::FileTypeExt;
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    let socket = root.join("server.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    fs::write(root.join("source"), "saved").unwrap();
    let store = CheckpointStore::new(root).unwrap();
    let (id, _) = store.snapshot_created("before_turn").unwrap();
    let copy = store.copy_to_tempdir(&id).unwrap();
    assert_eq!(fs::read(copy.path().join("source")).unwrap(), b"saved");
    assert!(!copy.path().join("server.sock").exists());
    assert!(socket.symlink_metadata().unwrap().file_type().is_socket());
}

/// The walk is pruned at a skipped directory, not merely `continue`d past.
/// A bare `continue` still descends, so an unreadable directory inside
/// `node_modules` failed the whole snapshot — every turn, over content the
/// snapshot does not even want. (The same descent is why each before-turn
/// snapshot also walked every retained snapshot under `.deep-code`.)
#[cfg(unix)]
#[test]
fn snapshot_does_not_descend_into_skipped_directories() {
    use std::os::unix::fs::PermissionsExt;
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    fs::write(root.join("main.rs"), "v1").unwrap();
    let locked = root.join("node_modules/.cache");
    fs::create_dir_all(&locked).unwrap();
    fs::write(locked.join("blob"), "x").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

    let store = CheckpointStore::new(root).unwrap();
    let taken = store.snapshot_created("before_turn");
    // Restore permissions before any assertion can panic and leak them.
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(
        taken.is_ok(),
        "an unreadable directory inside a skipped tree failed the snapshot: {:?}",
        taken.err()
    );
}

#[test]
fn restore_rejects_traversal_ids_without_touching_workspace() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("keep.txt");
    fs::write(&file, "live").unwrap();
    let store = CheckpointStore::new(workspace.path()).unwrap();

    for bad in ["../escape", "..", "a/b", "a\\b", "", "with space"] {
        let err = store
            .copy_to_tempdir(&CheckpointId(bad.to_string()))
            .unwrap_err();
        assert!(
            format!("{err:?}").contains("invalid checkpoint id"),
            "id {bad:?} must be rejected before any workspace mutation"
        );
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), "live");
}

#[test]
fn copying_a_checkpoint_refuses_existing_files_and_directories() {
    let workspace = tempfile::tempdir().unwrap();
    fs::write(workspace.path().join("file"), "saved").unwrap();
    fs::create_dir(workspace.path().join("dir")).unwrap();
    fs::write(workspace.path().join("dir/nested"), "saved").unwrap();
    let store = CheckpointStore::new(workspace.path()).unwrap();
    let (id, _) = store.snapshot_created("after_turn").unwrap();

    for collision in ["file", "dir"] {
        let copy = tempfile::tempdir().unwrap();
        let dest = crate::paths::canonicalize(copy.path()).unwrap();
        let path = dest.join(collision);
        if collision == "dir" {
            fs::create_dir(&path).unwrap();
        } else {
            fs::write(&path, "existing").unwrap();
        }
        assert!(
            store
                .copy_for_fork(&id, &dest, &CancellationToken::new())
                .is_err()
        );
        if collision == "dir" {
            assert!(!path.join("nested").exists());
        } else {
            assert_eq!(fs::read(path).unwrap(), b"existing");
        }
    }
}

/// Only a directory opened inside the checkpoint collection can supply a copy.
#[test]
fn restore_refuses_a_checkpoint_id_that_is_a_symlink() {
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("planted.txt"), "FROM-OUTSIDE").unwrap();
    let root = workspace.path();
    fs::write(root.join("mine.txt"), "ORIGINAL").unwrap();
    let store = CheckpointStore::new(root).unwrap();
    let link = root.join(".deep-code/checkpoints/evil_1");
    if !crate::test_symlinks::symlink_dir_for_test(outside.path(), &link) {
        return;
    }

    let refused = store.copy_to_tempdir(&CheckpointId("evil_1".to_string()));

    assert!(
        refused.is_err(),
        "a symlinked checkpoint id must be refused"
    );
    assert_eq!(
        fs::read_to_string(root.join("mine.txt")).unwrap(),
        "ORIGINAL",
        "the workspace must not have been cleared"
    );
    assert!(!root.join("planted.txt").exists());
}

/// Snapshots of the entire workspace are written under the storage root, so
/// a symlinked `.deep-code` copied the whole tree outside the workspace —
/// `create_dir_all` follows a link at any component. Same rule, same
/// helper, as the session store and the stderr log.
#[test]
fn a_symlinked_state_dir_does_not_relocate_the_store() {
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let state_dir = workspace.path().join(".deep-code");
    if !crate::test_symlinks::symlink_dir_for_test(outside.path(), &state_dir) {
        return;
    }

    let refused = CheckpointStore::new(workspace.path());

    assert!(
        refused.is_err(),
        "a symlinked .deep-code must be refused, not followed"
    );
    assert!(
        !outside.path().join("checkpoints").exists(),
        "checkpoint storage was created outside the workspace"
    );
}

#[test]
fn checkpoint_storage_lives_under_deep_code_dir() {
    let workspace = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(workspace.path()).unwrap();
    store.snapshot_created("probe").unwrap();
    assert!(workspace.path().join(".deep-code/checkpoints").is_dir());
}

#[test]
fn prunes_oldest_snapshots_beyond_cap() {
    let workspace = tempfile::tempdir().unwrap();
    fs::write(workspace.path().join("f.txt"), "x").unwrap();
    let store = CheckpointStore::new(workspace.path())
        .unwrap()
        .with_max_snapshots(3);

    let mut ids = Vec::new();
    for index in 0..5 {
        ids.push(store.snapshot_created(&format!("s{index}")).unwrap().0);
        // Distinct millisecond timestamps so retention order is stable.
        std::thread::sleep(std::time::Duration::from_millis(2));
    }

    let kept = store.list().unwrap();
    assert_eq!(kept.len(), 3, "retention cap must prune to max_snapshots");
    assert!(kept.contains(&ids[4]), "newest snapshot survives");
    assert!(!kept.contains(&ids[0]), "oldest snapshot is pruned");
    // Pruned snapshots can no longer be restored.
    assert!(store.copy_to_tempdir(&ids[0]).is_err());
}

/// The entry budget bails the copy instead of walking the whole tree, and the
/// cancel token aborts a copy in progress. Both surface as `Aborted`, which
/// `snapshot` maps to `Skipped` (the turn continues without a restore point)
/// rather than to an error.
#[test]
fn snapshot_copy_bails_on_budget_and_on_cancel() {
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    for index in 0..600 {
        fs::write(root.join(format!("f{index}.txt")), "x").unwrap();
    }
    let dest = tempfile::tempdir().unwrap();

    // Budget of 3 over a 600-file tree aborts almost immediately.
    let status = copy_tree(
        root,
        &dest.path().join("budget"),
        3,
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(status, CopyStatus::Aborted, "over-budget copy must abort");

    // A pre-cancelled token aborts within one check interval (600 > 512).
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let status = copy_tree(
        root,
        &dest.path().join("cancel"),
        MAX_SNAPSHOT_ENTRIES,
        &cancelled,
    )
    .unwrap();
    assert_eq!(status, CopyStatus::Aborted, "cancelled copy must abort");
}

/// A storage root swapped for a symlink AFTER construction must not let the
/// unsandboxed snapshot/prune write or delete through it. The startup check is a
/// snapshot in time; the storage root sits inside a tree a sandboxed command can
/// write, so every operation re-validates.
#[cfg(unix)]
#[test]
fn snapshot_refuses_a_symlinked_storage_root_planted_after_construction() {
    let base = tempfile::tempdir().unwrap();
    let ws = base.path().join("ws");
    let victim = base.path().join("victim");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(ws.join("src/main.rs"), "fn main() {}").unwrap();
    for i in 0..25 {
        let repo = victim.join(format!("repo{i:02}"));
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("README"), "precious").unwrap();
    }
    let store = CheckpointStore::new(&ws).unwrap();
    // What a repo's build.rs (run by a default-trusted `cargo check`) can do
    // inside the sandbox: an ordinary permitted write inside the workspace.
    let storage = ws.join(".deep-code").join("checkpoints");
    fs::remove_dir_all(&storage).unwrap();
    std::os::unix::fs::symlink(&victim, &storage).unwrap();

    let before: Vec<_> = fs::read_dir(&victim).unwrap().flatten().collect();
    assert!(
        store
            .snapshot("before_turn", &CancellationToken::new())
            .is_err(),
        "snapshot must refuse a symlinked storage root"
    );
    assert!(store.list().is_err(), "list must refuse it too");
    assert!(
        store
            .copy_to_tempdir(&CheckpointId("before_turn_1".to_string()))
            .is_err(),
        "restore must refuse it too"
    );

    // Nothing under the victim was deleted, and no snapshot was written through
    // the link.
    let after: Vec<_> = fs::read_dir(&victim).unwrap().flatten().collect();
    assert_eq!(before.len(), after.len(), "no victim entry may be deleted");
    for i in 0..25 {
        assert!(
            victim.join(format!("repo{i:02}")).join("README").exists(),
            "repo{i:02} was deleted through the symlink"
        );
    }
}

/// A directory whose name is not a `{label}_{millis}` snapshot (an ordinary
/// repo name) is neither listed nor eligible for prune-deletion, so a lost
/// TOCTOU race cannot turn retention into deletion of the user's folders.
#[test]
fn list_ignores_directories_that_are_not_snapshots() {
    let base = tempfile::tempdir().unwrap();
    let ws = base.path();
    fs::write(ws.join("f.txt"), "x").unwrap();
    let store = CheckpointStore::new(ws).unwrap();
    let (real, _) = store.snapshot_created("before_turn").unwrap();
    // Junk directories that pass the character check but are not snapshots.
    let storage = ws.join(".deep-code").join("checkpoints");
    for name in ["repo00", "my-project", "node_modules"] {
        fs::create_dir_all(storage.join(name)).unwrap();
    }
    let listed = store.list().unwrap();
    assert!(listed.contains(&real), "the real snapshot must be listed");
    for name in ["repo00", "my-project", "node_modules"] {
        assert!(
            !listed.iter().any(|id| id.0 == name),
            "{name} must not count as a checkpoint"
        );
    }
}

/// A nested hand-edited build directory must be present in the restored copy.
#[test]
fn ambiguous_generated_names_are_skipped_only_at_the_workspace_root() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("scripts/build")).unwrap();
    fs::write(root.join("scripts/build/release.sh"), "v1").unwrap();
    fs::create_dir_all(root.join("build")).unwrap();
    fs::write(root.join("build/artifact.o"), "obj-v1").unwrap();

    let store = CheckpointStore::new(root).unwrap();
    let (id, _) = store.snapshot_created("before_turn").unwrap();
    let snap = root.join(".deep-code/checkpoints").join(&id.0);
    assert!(
        snap.join("scripts/build/release.sh").exists(),
        "a nested build/ dir must be snapshotted"
    );
    assert!(
        !snap.join("build").exists(),
        "a top-level build/ dir must be skipped"
    );

    fs::write(root.join("scripts/build/release.sh"), "v2").unwrap();
    fs::write(root.join("build/artifact.o"), "obj-v2").unwrap();
    let copy = store.copy_to_tempdir(&id).unwrap();
    assert_eq!(
        fs::read(copy.path().join("scripts/build/release.sh")).unwrap(),
        b"v1"
    );
    assert!(!copy.path().join("build").exists());
    assert_eq!(
        fs::read(root.join("scripts/build/release.sh")).unwrap(),
        b"v2"
    );
    assert_eq!(
        fs::read_to_string(root.join("build/artifact.o")).unwrap(),
        "obj-v2",
        "the top-level build/ (never snapshotted) is left untouched, not deleted"
    );
}

#[cfg(unix)]
#[test]
fn waiting_for_a_shared_lock_reads_the_pinned_checkpoint_collection() {
    let temp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(temp.path()).unwrap();
    fs::write(temp.path().join("source"), "original snapshot").unwrap();
    let (id, _) = store.snapshot_created("after_turn").unwrap();
    fs::write(temp.path().join("source"), "live").unwrap();
    let storage = store.open_storage().unwrap();
    let lock = StoreLock::acquire(&storage, true, None).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn({
        let id = id.clone();
        move || {
            tx.send(()).unwrap();
            let opened =
                fork::OpenCheckpoint::open(storage, &id, &CancellationToken::new()).unwrap();
            opened.verify_publication(&id).unwrap();
            opened.source.read("source").unwrap()
        }
    });
    rx.recv().unwrap();
    fs::rename(
        &store.storage_root,
        store.storage_root.with_file_name("old-checkpoints"),
    )
    .unwrap();
    let replacement = store.storage_root.join(&id.0);
    fs::create_dir_all(&replacement).unwrap();
    fs::write(replacement.join("source"), "replacement").unwrap();
    drop(lock);
    assert_eq!(worker.join().unwrap(), b"original snapshot");
    assert_eq!(fs::read(temp.path().join("source")).unwrap(), b"live");
}

#[cfg(unix)]
#[test]
fn restore_reads_both_current_and_legacy_read_only_collections() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(temp.path()).unwrap();
    let file = temp.path().join("source");
    fs::write(&file, "captured").unwrap();
    let (id, _) = store.snapshot_created("after_turn").unwrap();
    let lock = store.storage_root.join(".store.lock");
    assert!(lock.is_file());
    let writable = fs::metadata(&store.storage_root).unwrap().permissions();
    for legacy in [false, true] {
        if legacy {
            fs::remove_file(&lock).unwrap();
        }
        fs::write(&file, "live").unwrap();
        fs::set_permissions(&store.storage_root, fs::Permissions::from_mode(0o555)).unwrap();
        let probe = store.storage_root.join(".write-probe");
        let can_create = fs::File::create_new(&probe).is_ok();
        if can_create {
            fs::remove_file(probe).unwrap();
        }
        let result = store.copy_to_tempdir(&id);
        fs::set_permissions(&store.storage_root, writable.clone()).unwrap();
        let copy = result.unwrap();
        assert_eq!(fs::read(copy.path().join("source")).unwrap(), b"captured");
        assert_eq!(fs::read(&file).unwrap(), b"live");
        assert_eq!(lock.exists(), !legacy || can_create);
    }
}

#[test]
fn retention_retries_abandoned_retirements_even_below_the_cap() {
    let temp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(temp.path())
        .unwrap()
        .with_max_snapshots(10);
    let abandoned = store
        .storage_root
        .join(format!(".retired_{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir(&abandoned).unwrap();
    fs::write(abandoned.join("remaining"), "data").unwrap();
    let unrelated = store.storage_root.join(".retired_notes");
    fs::create_dir(&unrelated).unwrap();
    let (id, warnings) = store.snapshot_created("after_turn").unwrap();
    assert!(warnings.is_empty());
    assert!(!abandoned.exists());
    assert!(unrelated.is_dir());
    assert_eq!(store.list().unwrap(), vec![id]);
}

#[test]
fn changing_session_directory_during_retirement_rolls_back_the_batch() {
    let temp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(temp.path()).unwrap();
    let (id, _) = store.snapshot_created("after_turn").unwrap();
    let first_check = std::cell::Cell::new(true);
    let result = RetiredCheckpoints::prepare(
        store.open_storage().unwrap(),
        [&id],
        || {
            if first_check.replace(false) {
                Ok(())
            } else {
                Err(io::Error::other("replaced"))
            }
        },
        |line| panic!("{line}"),
    );
    assert!(result.is_err());
    assert_eq!(store.list().unwrap(), vec![id]);
}

#[cfg(target_os = "macos")]
#[test]
fn restore_preserves_file_extended_attributes_from_pinned_storage() {
    let temp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(temp.path()).unwrap();
    let file = temp.path().join("source");
    fs::write(&file, "captured").unwrap();
    let xattr = |path: &Path, args: &[&str]| {
        let output = std::process::Command::new("/usr/bin/xattr")
            .args(args)
            .arg(path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    xattr(&file, &["-w", "org.deepcode.checkpoint-test", "captured"]);
    fs::write(file.join("..namedfork/rsrc"), b"resource data").unwrap();
    let (id, _) = store.snapshot_created("after_turn").unwrap();
    xattr(&file, &["-w", "org.deepcode.checkpoint-test", "edited"]);
    fs::write(file.join("..namedfork/rsrc"), b"edited resource").unwrap();
    let copy = store.copy_to_tempdir(&id).unwrap();
    let restored = copy.path().join("source");
    assert_eq!(
        xattr(&restored, &["-p", "org.deepcode.checkpoint-test"]),
        b"captured\n"
    );
    assert_eq!(
        fs::read(restored.join("..namedfork/rsrc")).unwrap(),
        b"resource data"
    );
    assert_eq!(
        xattr(&file, &["-p", "org.deepcode.checkpoint-test"]),
        b"edited\n"
    );
    assert_eq!(
        fs::read(file.join("..namedfork/rsrc")).unwrap(),
        b"edited resource"
    );
}

#[test]
fn writable_legacy_checkpoint_creates_the_shared_pruning_lock() {
    let temp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(temp.path()).unwrap();
    let (id, _) = store.snapshot_created("before_turn").unwrap();
    fs::remove_file(store.storage_root.join(".store.lock")).unwrap();
    let opened = fork::OpenCheckpoint::open(
        store.open_storage().unwrap(),
        &id,
        &CancellationToken::new(),
    )
    .unwrap();
    assert!(store.storage_root.join(".store.lock").is_file());
    assert!(StoreLock::try_exclusive(&store.open_storage().unwrap()).is_err());
    drop(opened);
    StoreLock::try_exclusive(&store.open_storage().unwrap()).unwrap();
}

#[cfg(unix)]
#[test]
fn deeply_nested_restore_completes_with_a_small_descriptor_limit() {
    const CHILD: &str = "DEEPCODE_DEEP_RESTORE_TEST_WORKSPACE";
    if let Some(root) = std::env::var_os(CHILD) {
        let root = PathBuf::from(root);
        let deep = (0..70).fold(root.clone(), |path, _| path.join("d"));
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("original"), "saved").unwrap();
        let store = CheckpointStore::new(&root).unwrap();
        let (id, _) = store.snapshot_created("after_turn").unwrap();
        fs::remove_file(deep.join("original")).unwrap();
        fs::write(deep.join("extra"), "later").unwrap();
        let copy = store.copy_to_tempdir(&id).unwrap();
        let restored = copy.path().join(deep.strip_prefix(&root).unwrap());
        assert_eq!(fs::read(restored.join("original")).unwrap(), b"saved");
        assert!(!restored.join("extra").exists());
        assert!(!deep.join("original").exists());
        assert_eq!(fs::read(deep.join("extra")).unwrap(), b"later");
        let sessions = crate::JsonSessionStore::for_workspace(&root).unwrap();
        let mut record = crate::SessionRecord::new(root.clone(), "deep snapshot");
        record.checkpoints.push(crate::CheckpointRecord::new(
            id,
            crate::TurnId::new(),
            "after_turn",
        ));
        crate::SessionStore::save(&sessions, &mut record).unwrap();
        crate::SessionStore::delete(&sessions, &record.id).unwrap();
        assert!(sessions.take_diagnostics().is_empty());
        assert!(store.list().unwrap().is_empty());
        assert!(
            !store
                .open_storage()
                .unwrap()
                .entries()
                .unwrap()
                .any(|entry| entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".retired_"))
        );
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let child = std::process::Command::new("sh")
        .args(["-c", "ulimit -n 64 && exec \"$@\"", "restore-test"])
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "checkpoint::tests::deeply_nested_restore_completes_with_a_small_descriptor_limit",
        ])
        .env(CHILD, root.path())
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "{}{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
}

#[cfg(windows)]
#[test]
fn windows_restore_preserves_ntfs_streams_in_nested_files() {
    let root = tempfile::tempdir().unwrap();
    let sub = root.path().join("src");
    fs::create_dir(&sub).unwrap();
    let data = sub.join("asset.txt");
    let ads = sub.join("asset.txt:Zone.Identifier");
    fs::write(&data, b"main stream").unwrap();
    fs::write(&ads, b"[ZoneTransfer]\r\nZoneId=3\r\n").unwrap();
    let store = CheckpointStore::new(root.path()).unwrap();
    let (id, _) = store.snapshot_created("after_turn").unwrap();
    fs::write(&data, b"edited").unwrap();
    fs::remove_file(&ads).unwrap();
    fs::write(sub.join("extra"), b"extra").unwrap();
    let copy = store.copy_to_tempdir(&id).unwrap();
    assert_eq!(
        fs::read(copy.path().join("src/asset.txt")).unwrap(),
        b"main stream"
    );
    assert_eq!(
        fs::read(copy.path().join("src/asset.txt:Zone.Identifier")).unwrap(),
        b"[ZoneTransfer]\r\nZoneId=3\r\n"
    );
    assert!(!copy.path().join("src/extra").exists());
    assert_eq!(fs::read(data).unwrap(), b"edited");
    assert!(!ads.exists());
    assert_eq!(fs::read(sub.join("extra")).unwrap(), b"extra");
}

#[test]
fn turbo_cache_is_pruned_from_new_snapshots_and_legacy_copies_still_restore() {
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    let store = CheckpointStore::new(root).unwrap();
    for path in [
        ".turbo/cache/output",
        "app/.turbo/cache/output",
        ".turbo/settings.json",
        "app/.turbo/cache-info",
        "src/cache/output",
        "file/.turbo/cache",
        "local.env",
    ] {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"saved").unwrap();
    }
    fs::write(root.join(".gitignore"), ".turbo\nlocal.env\n").unwrap();
    let (id, _) = store.snapshot_created("after_turn").unwrap();
    let saved = store.storage_root.join(&id.0);
    for cache in [".turbo/cache", "app/.turbo/cache"] {
        assert!(!saved.join(cache).exists());
    }
    for kept in [
        ".turbo/settings.json",
        "app/.turbo/cache-info",
        "src/cache/output",
        "file/.turbo/cache",
        "local.env",
    ] {
        assert_eq!(fs::read(saved.join(kept)).unwrap(), b"saved");
    }
    fs::write(root.join(".turbo/cache/output"), b"rebuilt").unwrap();
    fs::write(root.join(".turbo/settings.json"), b"changed").unwrap();
    let current = store.copy_to_tempdir(&id).unwrap();
    assert!(!current.path().join(".turbo/cache").exists());
    assert_eq!(
        fs::read(current.path().join(".turbo/settings.json")).unwrap(),
        b"saved"
    );
    assert_eq!(
        fs::read(root.join(".turbo/cache/output")).unwrap(),
        b"rebuilt"
    );
    assert_eq!(
        fs::read(root.join(".turbo/settings.json")).unwrap(),
        b"changed"
    );

    // Recreate the layout of a checkpoint published before the exclusion.
    let id = CheckpointId("before_turn_1".into());
    let cache = store.storage_root.join(&id.0).join("app/.turbo/cache");
    fs::create_dir_all(&cache).unwrap();
    fs::write(cache.join("old"), b"historical").unwrap();
    let legacy = store.copy_to_tempdir(&id).unwrap();
    assert_eq!(
        fs::read(legacy.path().join("app/.turbo/cache/old")).unwrap(),
        b"historical"
    );
    assert!(!legacy.path().join("app/.turbo/cache/output").exists());
    assert_eq!(
        fs::read(root.join("app/.turbo/cache/output")).unwrap(),
        b"saved"
    );
}

#[test]
fn retired_sweep_rotates_past_a_full_page_that_survived_the_last_purge() {
    let root = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(root.path()).unwrap();
    let storage = store.open_storage().unwrap();
    let names: Vec<_> = (0..257).map(|i| format!(".retired_{i:032x}")).collect();
    for name in &names {
        storage.create_dir(name).unwrap();
    }
    let first =
        RetiredCheckpoints::prepare(storage.try_clone().unwrap(), [], || Ok(()), |_| {}).unwrap();
    drop(first); // The previous purge was interrupted; all selected names remain.
    let second =
        RetiredCheckpoints::prepare(storage.try_clone().unwrap(), [], || Ok(()), |_| {}).unwrap();
    assert!(second.purge(|message| panic!("{message}")));
    assert!(storage.symlink_metadata(&names[256]).is_err());
    assert_eq!(
        names
            .iter()
            .filter(|n| storage.symlink_metadata(n).is_ok())
            .count(),
        1
    );
}

#[test]
fn generated_names_on_regular_files_survive_capture_and_fork() {
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    fs::create_dir(root.join("docs")).unwrap();
    fs::write(root.join("build"), "build script").unwrap();
    fs::write(root.join("docs/target"), "supported platforms").unwrap();
    fs::write(root.join("docs/.git"), "worktree metadata").unwrap();
    let store = CheckpointStore::new(root).unwrap();
    let (id, _) = store.snapshot_created("after_turn").unwrap();
    fs::write(root.join("dist"), "created later").unwrap();
    fs::write(root.join("build"), "changed").unwrap();
    let copy = store.copy_to_tempdir(&id).unwrap();
    let dest = copy.path();
    assert_eq!(fs::read(dest.join("build")).unwrap(), b"build script");
    assert_eq!(
        fs::read(dest.join("docs/target")).unwrap(),
        b"supported platforms"
    );
    assert!(!dest.join("docs/.git").exists());
    assert!(!dest.join("dist").exists());
    assert_eq!(fs::read(root.join("build")).unwrap(), b"changed");
    assert_eq!(fs::read(root.join("dist")).unwrap(), b"created later");
}
