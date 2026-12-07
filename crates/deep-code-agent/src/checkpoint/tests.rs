#![expect(
    deprecated,
    reason = "exercise compatibility with in-place checkpoint restoration"
)]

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

/// Whichever path runs (clone or plain copy), the destination must keep
/// the source's permission bits — a restored script loses nothing.
#[cfg(unix)]
#[test]
fn copy_preserves_executable_bit() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("run.sh");
    let dst = dir.path().join("copy.sh");
    fs::write(&src, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&src, fs::Permissions::from_mode(0o755)).unwrap();
    copy_file_retrying(&src, &dst).unwrap();
    let mode = fs::metadata(&dst).unwrap().permissions().mode();
    assert_ne!(mode & 0o111, 0, "executable bit must survive the copy");
}

/// A directory that is not a publishable snapshot must be invisible to both
/// `list` and `restore`. That is what keeps a crashed snapshot (which leaves
/// a `.staging_*` tree behind) from being offered as a rollback target and
/// then restored over a cleared workspace.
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
            .restore(&CheckpointId(".staging_before_turn_123".to_string()))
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
/// as a valid restore point — and since `restore` clears the workspace
/// first, restoring it deleted the files it had never captured.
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
    assert_eq!(fs::read_to_string(&file).unwrap(), "v2");

    store.restore(&id).unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "v1");
}

/// `should_skip` excludes `SKIP_DIRS` at any depth, so a NESTED `.git` is
/// never captured. The delete side used to match only top-level names and
/// reach it through `remove_dir_all` on the parent — deleting, with no
/// warning and an `Ok` from `restore`, the entire history of a vendored
/// clone that is normally gitignored and therefore unrecoverable.
///
/// The parent directory has to survive too: it is only there to hold the
/// thing being kept.
#[test]
fn restore_keeps_nested_skip_dirs_it_never_snapshotted() {
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    let nested = root.join("vendor/lib");
    fs::create_dir_all(nested.join(".git")).unwrap();
    fs::create_dir_all(nested.join("node_modules")).unwrap();
    fs::write(nested.join(".git/HEAD"), "ref: refs/heads/main").unwrap();
    fs::write(nested.join("node_modules/pkg.js"), "module.exports={}").unwrap();
    fs::write(nested.join("main.rs"), "v1").unwrap();

    let store = CheckpointStore::new(root).unwrap();
    let (id, _) = store.snapshot_created("before_turn").unwrap();
    fs::write(nested.join("main.rs"), "v2").unwrap();
    store.restore(&id).unwrap();

    // The tracked file round-trips, as always.
    assert_eq!(fs::read_to_string(nested.join("main.rs")).unwrap(), "v1");
    // And the untracked-by-design ones are still there. Existence is
    // asserted before contents so a deletion reports itself by name
    // instead of panicking inside `read_to_string`.
    assert!(
        nested.join(".git/HEAD").is_file(),
        "restore deleted a nested .git the snapshot never captured"
    );
    assert_eq!(
        fs::read_to_string(nested.join(".git/HEAD")).unwrap(),
        "ref: refs/heads/main"
    );
    assert!(
        nested.join("node_modules/pkg.js").is_file(),
        "restore deleted nested node_modules the snapshot never captured"
    );
}

/// A workspace symlink must survive snapshot → clear → restore as a link
/// (same target), not be silently dropped or traversed into.
#[cfg(unix)]
#[test]
fn restore_preserves_symlinks() {
    // Asserts a *capability*, so it is gated on the capability and not on
    // `cfg(unix)` alone. That also keeps the "hard-code the constant and
    // run the whole suite" check honest: now that one constant switches
    // both halves, forcing it off must not leave a test demanding the
    // behaviour the constant just withdrew.
    if !snapshot_can_capture_symlink() {
        return;
    }
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("shared.txt"), "external").unwrap();
    fs::write(workspace.path().join("real.txt"), "v1").unwrap();
    let link = workspace.path().join("link-out");
    std::os::unix::fs::symlink(outside.path(), &link).unwrap();

    let store = CheckpointStore::new(workspace.path()).unwrap();
    let (id, _) = store.snapshot_created("before_turn").unwrap();

    fs::remove_file(&link).unwrap();
    store.restore(&id).unwrap();

    assert_eq!(
        fs::read_link(&link).unwrap(),
        outside.path(),
        "restore must recreate the symlink with its original target"
    );
    // The link's external referent was never cleared or copied into.
    assert_eq!(
        fs::read_to_string(outside.path().join("shared.txt")).unwrap(),
        "external"
    );
}

/// The `clear` half of restore must delete a workspace symlink as the link
/// it is, never recurse through it into a workspace-external directory. The
/// link is created *after* the snapshot so it is still present when restore
/// clears the workspace (this is the path `restore_preserves_symlinks`
/// doesn't reach — it removes the link before restoring).
///
/// Runs on Windows too, and that is the point: `clear_workspace_contents`
/// is not cfg-gated, and a DIRECTORY symlink is the one case whose Windows
/// spelling genuinely differs (`remove_file` refuses it). Leaving this
/// `#[cfg(unix)]` is how that platform-specific abort stayed invisible
/// through the cross-platform pass in 93c4280/d84b22c.
///
/// The link's FATE is platform-split (see `snapshot_can_capture_symlink`);
/// the external target surviving is not, and that is the invariant this
/// test is really named after.
#[test]
fn restore_clears_symlink_without_deleting_external_target() {
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("shared.txt"), "external").unwrap();
    fs::write(workspace.path().join("real.txt"), "v1").unwrap();

    let store = CheckpointStore::new(workspace.path()).unwrap();
    let (id, _) = store.snapshot_created("before_turn").unwrap();

    // Introduce the external link only now, so it is live in the workspace
    // when `restore` clears it.
    let link = workspace.path().join("link-out");
    if !crate::test_symlinks::symlink_dir_for_test(outside.path(), &link) {
        return;
    }

    store.restore(&id).unwrap();

    // Clear may delete only what the snapshot could capture. On unix the
    // link is recreatable, so it goes and the workspace really returns to
    // the snapshot. On Windows it is not — a junction has no
    // privilege-free creation API in `std` — so deleting it would destroy
    // something `restore` cannot put back, and it is kept instead.
    if snapshot_can_capture_symlink() {
        assert!(
            !link.exists() && link.symlink_metadata().is_err(),
            "clear must remove a stray symlink the snapshot can recreate"
        );
    } else {
        assert!(
            link.symlink_metadata().is_ok(),
            "a link the snapshot cannot capture must be kept, not destroyed"
        );
    }
    // Platform-independent, and the real point of this test: whichever
    // branch ran, clear must never recurse THROUGH the link into a
    // workspace-external directory.
    assert!(
        outside.path().join("shared.txt").exists(),
        "clear must not follow the link and delete its external target"
    );
    assert_eq!(
        fs::read_to_string(outside.path().join("shared.txt")).unwrap(),
        "external"
    );
}

/// The complement the test above does not reach: a link standing where the
/// snapshot DOES hold an entry.
///
/// `restore` is clear-then-copy, and `copy_tree` writes with
/// `create_dir_all`/`fs::copy`, both of which follow a reparse point. So a
/// link kept by the clear half at a path the copy half is about to write
/// sent the snapshot's contents outside the workspace, with `restore`
/// returning `Ok`. A junction needs no privilege on Windows, which is the
/// platform whose keep-branch made this reachable.
///
/// Both assertions are platform-independent by design: the link is deleted
/// on either platform now (the snapshot covers the path, so `restore`
/// rebuilds it — recreating the *link* is not required), so the workspace
/// really returns to the snapshot and the external target is never touched.
#[test]
fn restore_never_writes_through_a_link_standing_on_snapshotted_content() {
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("untouched.txt"), "VICTIM").unwrap();
    let root = workspace.path();
    fs::create_dir_all(root.join("d")).unwrap();
    fs::write(root.join("d/f.txt"), "snapshot-content").unwrap();

    let store = CheckpointStore::new(root).unwrap();
    let (id, _) = store.snapshot_created("before_turn").unwrap();

    // Swap the captured directory for a link pointing out of the workspace.
    fs::remove_dir_all(root.join("d")).unwrap();
    if !crate::test_symlinks::symlink_dir_for_test(outside.path(), &root.join("d")) {
        return;
    }

    store.restore(&id).unwrap();

    assert!(
        !outside.path().join("f.txt").exists(),
        "restore wrote through the link into a workspace-external directory"
    );
    assert_eq!(
        fs::read_to_string(outside.path().join("untouched.txt")).unwrap(),
        "VICTIM"
    );
    assert_eq!(
        fs::read_to_string(root.join("d/f.txt")).unwrap(),
        "snapshot-content",
        "the snapshot's own content must be restored at that path"
    );
}

/// The recovery advice on a half-done restore is a promise to the user, and
/// nothing asserted either half of it: both strings appeared only in the
/// production `format!`. Pins the framing AND that re-running really does
/// finish the job — plus the absence of the doubled
/// `tool execution failed for checkpoint:` prefix that came from rendering
/// one `ToolError` inside another.
#[cfg(unix)]
#[test]
fn a_failed_clear_says_the_snapshot_is_intact_and_re_running_finishes_it() {
    use std::os::unix::fs::PermissionsExt;
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(root.join("sub/a.txt"), "v1").unwrap();

    let store = CheckpointStore::new(root).unwrap();
    let (id, _) = store.snapshot_created("before_turn").unwrap();
    fs::write(root.join("sub/a.txt"), "v2").unwrap();

    // Make the clear half fail part-way: an unreadable subdirectory.
    fs::set_permissions(root.join("sub"), fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(root.join("sub")).is_ok() {
        fs::set_permissions(root.join("sub"), fs::Permissions::from_mode(0o755)).unwrap();
        return; // running as root; the refusal cannot be produced
    }
    let error = store.restore(&id).expect_err("the clear half must fail");
    fs::set_permissions(root.join("sub"), fs::Permissions::from_mode(0o755)).unwrap();

    let rendered = error.to_string();
    assert!(
        rendered.contains("partially cleared") && rendered.contains("re-run the restore"),
        "a half-cleared workspace must say so and name the way out: {rendered}"
    );
    assert_eq!(
        rendered
            .matches("tool execution failed for checkpoint:")
            .count(),
        1,
        "the wrapper stuttered its own prefix: {rendered}"
    );
    // And the advice is true.
    store
        .restore(&id)
        .expect("re-running must finish the restore");
    assert_eq!(fs::read_to_string(root.join("sub/a.txt")).unwrap(), "v1");
}

/// A FIFO has no snapshot representation, so `clear` may not remove it.
/// The copy side ended in a guarded `else if is_file()` while the clear
/// side ended in a bare `else`, so this was captured by neither and
/// deleted by one — `restore` reported success and the socket was gone.
#[cfg(unix)]
#[test]
fn restore_keeps_entries_it_cannot_capture() {
    use std::os::unix::ffi::OsStrExt;
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    fs::write(root.join("real.txt"), "v1").unwrap();
    let fifo = root.join("dev.sock");
    let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: `c_path` is a valid NUL-terminated path in a fresh tempdir.
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) }, 0);

    let store = CheckpointStore::new(root).unwrap();
    let (id, _) = store.snapshot_created("before_turn").unwrap();
    fs::write(root.join("real.txt"), "v2").unwrap();
    let kept = store.restore(&id).unwrap();

    // ...and `restore` SAYS so. It used to answer a flat `Ok(())` while
    // three separate rules could leave things behind, and the UI printed
    // "workspace restored" on top of that.
    assert_eq!(
        kept,
        vec!["dev.sock".to_string()],
        "the entry that could not be restored must be reported, not implied"
    );
    assert_eq!(fs::read_to_string(root.join("real.txt")).unwrap(), "v1");
    assert!(
        fifo.symlink_metadata().is_ok(),
        "restore deleted a FIFO the snapshot never captured"
    );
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
        let err = store.restore(&CheckpointId(bad.to_string())).unwrap_err();
        assert!(
            format!("{err:?}").contains("invalid checkpoint id"),
            "id {bad:?} must be rejected before any workspace mutation"
        );
    }
    // The workspace was never cleared by a rejected restore.
    assert_eq!(fs::read_to_string(&file).unwrap(), "live");
}

/// `copy_tree`'s own guard, driven directly.
///
/// It has to be driven directly to be tested at all: whenever `clear` does
/// its job the guard is unreachable through `restore`, so before this test
/// the whole block could be deleted and every checkpoint test stayed green
/// on both branches of `snapshot_can_capture_symlink`. That is the state
/// this file's own comment calls "the second half of the same invariant" —
/// a second half nothing was holding. It earns its place against a
/// concurrent writer planting an entry between the clear and the copy.
///
/// Both members of the refusal set are exercised, because an `is_symlink()`
/// spelling here (what it used to be) passes the first and fails the second.
#[cfg(unix)]
#[test]
fn copy_tree_refuses_to_write_through_anything_that_is_not_a_plain_entry() {
    let source = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("untouched.txt"), "VICTIM").unwrap();
    fs::create_dir_all(source.path().join("d")).unwrap();
    fs::write(source.path().join("d/f.txt"), "snapshot-content").unwrap();

    // Asserting `is_err()` alone would be a false green for the socket:
    // with a narrower guard the copy reaches `fs::copy`, fails on its own
    // with EOPNOTSUPP, and returns Err anyway — the right answer for the
    // wrong reason, and only after the write side has already blocked on
    // the retry backoff. So both cases assert the REFUSAL, by its wording.
    const REFUSAL: &str = "refusing to write through it";

    // A directory symlink pointing out of the workspace.
    let linked = tempfile::tempdir().unwrap();
    crate::test_symlinks::symlink_dir_for_test(outside.path(), &linked.path().join("d"));
    let refused = fork::copy_in_place(
        &Dir::open_ambient_dir(source.path(), cap_std::ambient_authority()).unwrap(),
        &Dir::open_ambient_dir(linked.path(), cap_std::ambient_authority()).unwrap(),
    );
    let message = refused.expect_err("wrote through a symlink").to_string();
    assert!(message.contains(REFUSAL), "wrong cause: {message}");
    assert!(!outside.path().join("f.txt").exists());
    assert_eq!(
        fs::read_to_string(outside.path().join("untouched.txt")).unwrap(),
        "VICTIM"
    );

    // A socket standing where the source holds a regular file.
    let sock_dest = tempfile::tempdir().unwrap();
    fs::create_dir_all(sock_dest.path().join("d")).unwrap();
    let listener =
        std::os::unix::net::UnixListener::bind(sock_dest.path().join("d/f.txt")).unwrap();
    drop(listener);
    let refused = fork::copy_in_place(
        &Dir::open_ambient_dir(source.path(), cap_std::ambient_authority()).unwrap(),
        &Dir::open_ambient_dir(sock_dest.path(), cap_std::ambient_authority()).unwrap(),
    );
    let message = refused.expect_err("wrote through a socket").to_string();
    assert!(message.contains(REFUSAL), "wrong cause: {message}");
}

/// The complement of `restore_keeps_entries_it_cannot_capture`: there the
/// FIFO pre-dates the snapshot, so nothing was recorded at that path and
/// keeping it is right. Here the snapshot holds a REGULAR FILE at the path
/// and the special file appeared afterwards — so `clear` must remove it,
/// because `copy_tree` is about to put the captured file back.
///
/// Keeping it instead meant `fs::copy` ran onto a live socket: it fails
/// with the same error on every attempt (nothing ever removes the socket),
/// so the workspace stayed cleared with nothing restored while the message
/// promised that re-running would finish the job. A FIFO with no reader is
/// worse still — `fs::copy` opens it `O_WRONLY` and blocks forever, and
/// `restore_checkpoint` is called synchronously under `block_in_place`, so
/// the whole TUI hangs with no timeout. A socket is used here because it
/// fails fast rather than wedging the suite.
#[cfg(unix)]
#[test]
fn restore_removes_an_uncapturable_entry_standing_on_snapshotted_content() {
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    fs::write(root.join("dev.sock"), "was-a-regular-file").unwrap();
    let store = CheckpointStore::new(root).unwrap();
    let (id, _) = store.snapshot_created("before_turn").unwrap();

    fs::remove_file(root.join("dev.sock")).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(root.join("dev.sock")).unwrap();
    drop(listener);

    store
        .restore(&id)
        .expect("a special file the snapshot covers must be cleared, not written through");

    assert_eq!(
        fs::read_to_string(root.join("dev.sock")).unwrap(),
        "was-a-regular-file"
    );
}

/// The storage root lives inside the workspace, so the model can create
/// entries there. `restore` decided "is this a checkpoint?" with
/// `is_dir()`, which follows links — so an id naming a symlink cleared the
/// workspace and then copied the link's TARGET into it. `list()` has always
/// used the non-following `DirEntry::file_type`, so such an entry never
/// showed up there; the two disagreed.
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

    let refused = store.restore(&CheckpointId("evil_1".to_string()));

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
    assert!(store.restore(&ids[0]).is_err());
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
        Some(3),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(status, CopyStatus::Aborted, "over-budget copy must abort");

    // A pre-cancelled token aborts within one check interval (600 > 512).
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let status = copy_tree(root, &dest.path().join("cancel"), None, &cancelled).unwrap();
    assert_eq!(status, CopyStatus::Aborted, "cancelled copy must abort");

    // In-place restore has no snapshot budget or cancellation cutoff.
    let restore_dest = tempfile::tempdir().unwrap();
    fork::copy_in_place(
        &Dir::open_ambient_dir(root, cap_std::ambient_authority()).unwrap(),
        &Dir::open_ambient_dir(restore_dest.path(), cap_std::ambient_authority()).unwrap(),
    )
    .unwrap();
    assert_eq!(fs::read_dir(restore_dest.path()).unwrap().count(), 600);
}

/// A newly-skipped directory (`.venv`) is neither snapshotted nor cleared, so
/// `/restore` leaves a hand-edit inside it untouched rather than losing it —
/// the same snapshot/restore symmetry `target`/`node_modules` already rely on,
/// which `should_skip` guarantees for every name in `SKIP_DIRS`.
#[test]
fn restore_leaves_newly_skipped_directories_untouched() {
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    fs::write(root.join("tracked.txt"), "v1").unwrap();
    fs::create_dir_all(root.join(".venv/lib")).unwrap();
    fs::write(root.join(".venv/lib/pkg.py"), "snapshot-time").unwrap();

    let store = CheckpointStore::new(root).unwrap();
    let (id, _) = store.snapshot_created("before_turn").unwrap();

    // The snapshot did not capture the skipped tree.
    let snap = root.join(".deep-code/checkpoints").join(&id.0);
    assert!(
        !snap.join(".venv").exists(),
        "a SKIP_DIRS tree must not be copied into the snapshot"
    );

    // Change both the tracked file and the skipped file, then restore.
    fs::write(root.join("tracked.txt"), "v2").unwrap();
    fs::write(root.join(".venv/lib/pkg.py"), "post-edit").unwrap();
    store.restore(&id).unwrap();

    // The tracked file reverts; the skipped file is left exactly as it was —
    // not reverted (never captured) and not deleted (never cleared).
    assert_eq!(fs::read_to_string(root.join("tracked.txt")).unwrap(), "v1");
    assert_eq!(
        fs::read_to_string(root.join(".venv/lib/pkg.py")).unwrap(),
        "post-edit",
        "restore must neither revert nor delete a skipped tree"
    );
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
            .restore(&CheckpointId("before_turn_1".to_string()))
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

/// The `build`/`dist` ambiguity: a top-level generated `build/` is skipped (the
/// perf win), but a hand-edited `scripts/build/release.sh` deeper in the tree is
/// snapshotted and rolled back — matching those names at ANY depth (the c2371bf
/// regression) silently dropped such files from `/restore`.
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
    store.restore(&id).unwrap();
    assert_eq!(
        fs::read_to_string(root.join("scripts/build/release.sh")).unwrap(),
        "v1",
        "the nested build/ file must be rolled back"
    );
    assert_eq!(
        fs::read_to_string(root.join("build/artifact.o")).unwrap(),
        "obj-v2",
        "the top-level build/ (never snapshotted) is left untouched, not deleted"
    );
}

#[cfg(unix)]
#[test]
fn restore_waiting_for_a_lock_copies_from_that_same_directory() {
    let temp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(temp.path()).unwrap();
    fs::write(temp.path().join("source"), "original snapshot").unwrap();
    let (id, _) = store.snapshot_created("after_turn").unwrap();
    fs::write(temp.path().join("source"), "live").unwrap();
    let workspace = crate::pinned_dir::open_canonical(store.workspace()).unwrap();
    let storage = store.open_storage().unwrap();
    let lock = StoreLock::acquire(&storage, true, None).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn({
        let store = store.clone();
        let id = id.clone();
        move || {
            tx.send(()).unwrap();
            store.restore_from_storage(&workspace, storage, &id)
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
    worker.join().unwrap().unwrap();
    assert_eq!(
        fs::read_to_string(temp.path().join("source")).unwrap(),
        "original snapshot"
    );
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
        let result = store.restore(&id);
        fs::set_permissions(&store.storage_root, writable.clone()).unwrap();
        result.unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "captured");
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
    xattr(&file, &["-d", "org.deepcode.checkpoint-test"]);
    let fork = tempfile::tempdir().unwrap();
    store
        .copy_for_fork(
            &id,
            &fork.path().canonicalize().unwrap(),
            &CancellationToken::new(),
        )
        .unwrap();
    store.restore(&id).unwrap();
    for restored in [file, fork.path().join("source")] {
        assert_eq!(
            xattr(&restored, &["-p", "org.deepcode.checkpoint-test"]),
            b"captured\n"
        );
        assert_eq!(
            fs::read(restored.join("..namedfork/rsrc")).unwrap(),
            b"resource data"
        );
    }
}

#[test]
fn writable_legacy_checkpoint_creates_the_shared_pruning_lock() {
    let temp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(temp.path()).unwrap();
    let (id, _) = store.snapshot_created("before_turn").unwrap();
    fs::remove_file(store.storage_root.join(".store.lock")).unwrap();
    let opened = fork::OpenCheckpoint::open(store.open_storage().unwrap(), &id, None).unwrap();
    assert!(
        opened
            .stable_source(&id, store.workspace())
            .unwrap()
            .is_none()
    );
    assert!(StoreLock::try_exclusive(&store.open_storage().unwrap()).is_err());
    drop(opened);
    StoreLock::try_exclusive(&store.open_storage().unwrap()).unwrap();
}

#[cfg(unix)]
#[test]
fn legacy_staging_is_private_before_restoring_a_readable_file() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(temp.path()).unwrap();
    fs::write(
        temp.path().join("public-inside-private-parent"),
        b"private data",
    )
    .unwrap();
    let (id, _) = store.snapshot_created("after_turn").unwrap();
    fs::remove_file(store.storage_root.join(".store.lock")).unwrap();
    let before = fs::metadata(&store.storage_root).unwrap().permissions();
    fs::set_permissions(&store.storage_root, fs::Permissions::from_mode(0o555)).unwrap();
    let locked = fork::OpenCheckpoint::open(store.open_storage().unwrap(), &id, None).unwrap();
    let staged = locked.stable_source(&id, store.workspace());
    fs::set_permissions(&store.storage_root, before).unwrap();
    // Privileged test runners can create the shared lock even in a 0555 directory.
    if let Some((dir, temp)) = staged.unwrap() {
        assert_eq!(
            temp.path().metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            dir.read("public-inside-private-parent").unwrap(),
            b"private data"
        );
    } else {
        assert!(store.storage_root.join(".store.lock").exists());
    }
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
        // Clearing a FIFO requires checking that the deep snapshot path covers it.
        let fifo =
            std::ffi::CString::new(deep.join("original").as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: this is a NUL-terminated path inside the child's test workspace.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        fs::write(deep.join("extra"), "remove").unwrap();
        store.restore(&id).unwrap();
        assert_eq!(fs::read(deep.join("original")).unwrap(), b"saved");
        assert!(!deep.join("extra").exists());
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
fn windows_restore_replaces_nested_directories_and_preserves_ntfs_streams() {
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
    let fork = tempfile::tempdir().unwrap();
    store
        .copy_for_fork(
            &id,
            &crate::paths::canonicalize(fork.path()).unwrap(),
            &CancellationToken::new(),
        )
        .unwrap();
    assert_eq!(
        fs::read(fork.path().join("src/asset.txt:Zone.Identifier")).unwrap(),
        b"[ZoneTransfer]\r\nZoneId=3\r\n"
    );
    store.restore(&id).unwrap();
    assert_eq!(fs::read(data).unwrap(), b"main stream");
    assert_eq!(fs::read(ads).unwrap(), b"[ZoneTransfer]\r\nZoneId=3\r\n");
    assert!(!sub.join("extra").exists());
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
    store.restore(&id).unwrap();
    assert_eq!(
        fs::read(root.join(".turbo/cache/output")).unwrap(),
        b"rebuilt"
    );
    assert_eq!(
        fs::read(root.join(".turbo/settings.json")).unwrap(),
        b"saved"
    );

    // Recreate the layout of a checkpoint published before the exclusion.
    let id = CheckpointId("before_turn_1".into());
    let cache = store.storage_root.join(&id.0).join("app/.turbo/cache");
    fs::create_dir_all(&cache).unwrap();
    fs::write(cache.join("old"), b"historical").unwrap();
    store.restore(&id).unwrap();
    assert_eq!(
        fs::read(root.join("app/.turbo/cache/old")).unwrap(),
        b"historical"
    );
    assert_eq!(
        fs::read(root.join("app/.turbo/cache/output")).unwrap(),
        b"saved"
    );
    let fork = tempfile::tempdir().unwrap();
    store
        .copy_for_fork(
            &id,
            &fork.path().canonicalize().unwrap(),
            &CancellationToken::new(),
        )
        .unwrap();
    assert_eq!(
        fs::read(fork.path().join("app/.turbo/cache/old")).unwrap(),
        b"historical"
    );
    assert!(!fork.path().join("app/.turbo/cache/output").exists());
}

#[test]
fn in_place_restore_replays_captured_legacy_paths_and_keeps_uncaptured_neighbors() {
    let temp = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(temp.path()).unwrap();
    let id = CheckpointId("before_turn_1".into());
    let snapshot = store.storage_root.join(&id.0);
    for dir in ["build", "sub/.idea"] {
        fs::create_dir_all(snapshot.join(dir)).unwrap();
        fs::write(snapshot.join(dir).join("source.txt"), "original").unwrap();
        fs::create_dir_all(temp.path().join(dir)).unwrap();
        fs::write(temp.path().join(dir).join("source.txt"), "changed").unwrap();
        fs::write(temp.path().join(dir).join("keep.txt"), "uncaptured").unwrap();
    }
    fs::create_dir_all(snapshot.join(".deep-code")).unwrap();
    fs::write(snapshot.join(".deep-code/foreign"), "metadata").unwrap();
    store.restore(&id).unwrap();
    for dir in ["build", "sub/.idea"] {
        assert_eq!(
            fs::read(temp.path().join(dir).join("source.txt")).unwrap(),
            b"original"
        );
        assert_eq!(
            fs::read(temp.path().join(dir).join("keep.txt")).unwrap(),
            b"uncaptured"
        );
    }
    assert!(!temp.path().join(".deep-code/foreign").exists());
}

#[cfg(unix)]
#[test]
fn restore_keeps_read_only_ancestors_of_an_excluded_directory() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(root.path()).unwrap();
    let tracked = root.path().join("tracked");
    fs::write(&tracked, "before").unwrap();
    let vendor = root.path().join("vendor");
    let private = vendor.join("sub/.git");
    fs::create_dir_all(&private).unwrap();
    fs::write(private.join("HEAD"), "keep").unwrap();
    let (checkpoint, _) = store.snapshot_created("before_turn").unwrap();
    fs::write(&tracked, "after").unwrap();
    fs::set_permissions(&vendor, fs::Permissions::from_mode(0o555)).unwrap();
    let restored = store.restore(&checkpoint);
    fs::set_permissions(&vendor, fs::Permissions::from_mode(0o755)).unwrap();
    restored.unwrap();
    assert_eq!(fs::read(tracked).unwrap(), b"before");
    assert_eq!(fs::read(private.join("HEAD")).unwrap(), b"keep");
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
    let fork = tempfile::tempdir().unwrap();
    let dest = crate::paths::canonicalize(fork.path()).unwrap();
    store
        .copy_for_fork(&id, &dest, &CancellationToken::new())
        .unwrap();
    assert_eq!(fs::read(dest.join("build")).unwrap(), b"build script");
    assert_eq!(
        fs::read(dest.join("docs/target")).unwrap(),
        b"supported platforms"
    );
    assert!(!dest.join("docs/.git").exists());

    fs::write(root.join("dist"), "created later").unwrap();
    fs::write(root.join("build"), "changed").unwrap();
    store.restore(&id).unwrap();
    assert!(!root.join("dist").exists());
    assert_eq!(fs::read(root.join("build")).unwrap(), b"build script");

    let legacy = CheckpointId("after_turn_1".into());
    fs::create_dir(root.join(".deep-code/checkpoints").join(&legacy.0)).unwrap();
    store.restore(&legacy).unwrap();
    assert_eq!(fs::read(root.join("build")).unwrap(), b"build script");
    assert_eq!(
        fs::read(root.join("docs/target")).unwrap(),
        b"supported platforms"
    );
}
