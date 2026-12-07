use super::*;
use crate::tool::MockEchoTool;

#[test]
fn reconfiguring_a_persisted_snapshot_requires_its_store_to_reopen() {
    let workspace = tempfile::tempdir().unwrap();
    let ws = crate::paths::canonicalize(workspace.path()).unwrap();
    let config = AgentConfig::builtin();
    let mut snapshot = {
        // Finish the persistence actor before changing its store on disk.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let original = launch_runtime(&config, ws.clone(), None).unwrap();
            assert!(original.session_id.is_some());
            let snapshot = original.handle.live_snapshot().await.unwrap();
            original.shutdown().await;
            snapshot
        })
    };
    // The snapshot retains the writer across shutdown. Windows can rename the
    // sessions directory only after this fixture closes the lock file inside it.
    drop(snapshot.writer.take());
    let sessions = ws.join(".deep-code/sessions");
    std::fs::rename(&sessions, ws.join("saved-sessions")).unwrap();
    std::fs::write(&sessions, "unavailable").unwrap();
    let expected = JsonSessionStore::for_pinned_workspace(&ws)
        .unwrap_err()
        .to_string();
    let Err(error) = prepare_runtime_reconfiguration(&config, ws.into(), snapshot) else {
        panic!("a persisted snapshot must not become an in-memory session");
    };
    assert_eq!(error.to_string(), expected);
}

#[tokio::test]
async fn preparing_a_live_reconfiguration_does_not_write_the_session_file() {
    let workspace = tempfile::tempdir().unwrap();
    let ws = crate::paths::canonicalize(workspace.path()).unwrap();
    let config = AgentConfig::builtin();
    let original = launch_runtime(&config, ws.clone(), None).unwrap();
    let id = original.handle.session_id().await.unwrap();
    let path =
        crate::session_store::sessions_dir_for_workspace(&ws).join(format!("{}.json", id.as_str()));
    let before = std::fs::read(&path).unwrap();
    let extra = tempfile::tempdir().unwrap();
    let extra = crate::paths::canonicalize(extra.path()).unwrap();
    let prepared = prepare_runtime_reconfiguration(
        &config,
        WorkspaceRoots::new(&ws, vec![extra.clone()]),
        original.handle.live_snapshot().await.unwrap(),
    )
    .unwrap();
    assert_eq!(prepared.extra_roots, vec![extra]);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    original.shutdown().await;
    prepared.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preparing_and_discarding_a_resume_does_not_wait_for_or_write_the_store() {
    let workspace = tempfile::tempdir().unwrap();
    let ws = crate::paths::canonicalize(workspace.path()).unwrap();
    let store = JsonSessionStore::for_workspace(&ws).unwrap();
    let mut record = SessionRecord::new(ws.clone(), "stale system prompt");
    record.entries.push(Arc::new(crate::SessionEntry::user(
        "keep this conversation",
    )));
    store.save(&mut record).unwrap();
    let directory = crate::session_store::sessions_dir_for_workspace(&ws);
    let path = directory.join(format!("{}.json", record.id.as_str()));
    let before = std::fs::read(&path).unwrap();
    let extra = tempfile::tempdir().unwrap();
    let extra = crate::paths::canonicalize(extra.path()).unwrap();
    std::fs::write(ws.join("AGENTS.md"), "Current resume instructions").unwrap();

    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(directory.join(".store.lock"))
        .unwrap();
    lock.lock().unwrap();
    let (release, released) = std::sync::mpsc::channel();
    // A regression can finish and fail its duration assertion, rather than
    // leaving the suite waiting forever on its own held store lock.
    let writer = std::thread::spawn(move || {
        let _ = released.recv_timeout(std::time::Duration::from_secs(5));
        drop(lock);
    });

    let started = std::time::Instant::now();
    let prepared = prepare_runtime_resume(
        &AgentConfig::builtin(),
        WorkspaceRoots::new(&ws, vec![extra.clone()]),
        record,
    )
    .unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    assert_eq!(prepared.extra_roots, vec![extra]);
    let effective = prepared.resume_record.as_ref().unwrap();
    assert!(matches!(&effective.entries[0].kind,
        crate::EntryKind::System { content } if content.contains("Current resume instructions")));
    assert_eq!(std::fs::read(&path).unwrap(), before);

    (prepared.stop_hook)();
    let started = std::time::Instant::now();
    prepared.handle.shutdown_after_flush().await;
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    drop(prepared);
    release.send(()).unwrap();
    writer.join().unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn preparing_a_resume_rejects_forgery_without_creating_a_fallback_session() {
    let workspace = tempfile::tempdir().unwrap();
    let ws = crate::paths::canonicalize(workspace.path()).unwrap();
    let store = JsonSessionStore::for_workspace(&ws).unwrap();
    let mut record = SessionRecord::new(ws.clone(), "system");
    store.save(&mut record).unwrap();
    let directory = crate::session_store::sessions_dir_for_workspace(&ws);
    let path = directory.join(format!("{}.json", record.id.as_str()));
    let before = std::fs::read(&path).unwrap();
    let count_before = std::fs::read_dir(&directory).unwrap().count();
    record
        .entries
        .push(Arc::new(crate::SessionEntry::user("forged")));

    let result = prepare_runtime_resume(&AgentConfig::builtin(), WorkspaceRoots::from(ws), record);
    assert!(matches!(result, Err(error) if error.kind() == std::io::ErrorKind::InvalidData));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(std::fs::read_dir(&directory).unwrap().count(), count_before);
}

/// Tool names in the parent registry built for `client`.
fn parent_tool_names<C: LlmClient + Clone + 'static>(
    client: C,
    config: &AgentConfig,
    workspace: &Path,
) -> Vec<String> {
    let cancel = CancellationToken::new();
    let parts = LaunchParts::fresh(
        String::new(),
        WorkspaceRoots::from(crate::paths::canonicalize(workspace).unwrap()),
        SharedLang::default(),
        ProjectInstructions::default(),
        Arc::new(discover_in_workspace(workspace)),
    );
    let tools = build_parent_tools(
        Arc::new(client),
        config,
        &parts,
        &cancel,
        &SharedPermissionMode::default(),
        &mut Vec::new(),
    );
    tools
        .registry
        .specs()
        .into_iter()
        .map(|spec| spec.name)
        .collect()
}

/// A dead standing-consent entry must say so, and say WHICH kind of dead
/// it is: an exact-name miss (the old prefix spelling), the by-design
/// exempt root-grant tool, and — separately — a real tool name this
/// session simply did not mount. An entry naming a registered tool stays
/// silent, and a repeat of any entry is one mistake, not two.
#[test]
fn dead_auto_allow_entries_warn() {
    let mut warnings = Vec::new();
    warn_unmatched_auto_allow(
        &ToolRegistry::with_mock_tools(),
        &[
            MockEchoTool::NAME.to_string(),
            "mock_".to_string(),
            "mock_".to_string(),
            crate::root_grant::REQUEST_WRITE_ROOT_TOOL.to_string(),
            // Real tools, absent from the mock registry — exactly the shape
            // `DEEP_CODE_DISABLE_WEB=1` produces for a correct config.
            "fetch_url".to_string(),
            "web_search".to_string(),
        ],
        &mut warnings,
    );
    assert_eq!(warnings.len(), 3, "{warnings:?}");
    assert!(
        warnings[0].contains("\"mock_\"") && warnings[0].contains("exact"),
        "{warnings:?}"
    );
    assert!(
        warnings[1].contains("request_write_root") && warnings[1].contains("always prompts"),
        "{warnings:?}"
    );
    // One line for both, and it must NOT accuse them of being typos.
    assert!(
        warnings[2].contains("fetch_url")
            && warnings[2].contains("web_search")
            && warnings[2].contains("did not mount")
            && !warnings[2].contains("matches no tool name"),
        "an unmounted-but-real tool must not be reported as a misspelling: {warnings:?}"
    );
}

/// The check is wired into the real launch assembly, after every
/// registration (extensions included) — not just unit-testable in theory.
#[test]
fn launch_assembly_warns_about_dead_auto_allow_entries() {
    let dir = tempfile::TempDir::new().unwrap();
    let config = AgentConfig {
        approval_auto_allow: vec!["read_".to_string()],
        ..AgentConfig::builtin()
    };
    let mut warnings = Vec::new();
    let cancel = CancellationToken::new();
    let ui_lang = SharedLang::default();
    let parts = LaunchParts::fresh(
        String::new(),
        WorkspaceRoots::from(dir.path()),
        ui_lang.clone(),
        ProjectInstructions::default(),
        Arc::new(SkillRegistry::default()),
    );
    let _tools = build_parent_tools(
        Arc::new(EchoClient::new(ui_lang)),
        &config,
        &parts,
        &cancel,
        &SharedPermissionMode::default(),
        &mut warnings,
    );
    assert!(
        warnings.iter().any(|warning| warning.contains("\"read_\"")),
        "{warnings:?}"
    );
}

/// `warn_unmatched_auto_allow`'s doc calls `classify_tool` "the tool-name
/// universe", and the whole distinction between "not mounted here" and "no
/// such tool" rests on that. Nothing enforced it: a twelfth tool registered
/// without a `classify_tool` arm would make the warning tell a user with a
/// perfectly good entry that it "matches no tool name" — the exact false
/// accusation the warning was rewritten to stop making.
///
/// (The gate itself fails safe — `ToolKind::Unknown` is `NeedsApproval` at
/// High — so this is about the warning telling the truth, not about access.)
#[test]
fn classify_tool_knows_every_registered_tool() {
    let dir = tempfile::TempDir::new().unwrap();
    let config = AgentConfig {
        api_key: Some("test-key".to_string()),
        ..AgentConfig::builtin()
    };
    let client = DeepSeekClient::new(config.clone()).expect("client builds without network");

    let mut names = parent_tool_names(client, &config, dir.path());
    assert!(
        names.len() >= 8,
        "an empty or truncated registry would satisfy this loop vacuously: {names:?}"
    );
    // `build_parent_tools` is not the whole universe: `agent` is mounted
    // later by `attach_agent_extensions` (see the count above), so a loop
    // over the builder alone would let `"agent" => ToolKind::SubAgent` be
    // deleted without a single test noticing — and `agent` is exactly the
    // kind of late-mounted name that would then be accused of matching no
    // tool. Named explicitly rather than left to the builder.
    names.extend(
        crate::subagent::SUBAGENT_TOOL_NAMES
            .iter()
            .map(|name| (*name).to_string()),
    );

    for name in names {
        assert_ne!(
            crate::execution_policy::ExecPolicy::classify_tool(&name),
            crate::execution_policy::ToolKind::Unknown,
            "{name} is registered but absent from classify_tool's match, so \
                 warn_unmatched_auto_allow would call a valid entry a typo"
        );
    }
}

#[test]
fn mock_echo_is_mounted_only_for_the_offline_echo_backend() {
    let dir = tempfile::TempDir::new().unwrap();
    let config = AgentConfig {
        api_key: Some("test-key".to_string()),
        ..AgentConfig::builtin()
    };

    let online = DeepSeekClient::new(config.clone()).expect("client builds without network");
    let names = parent_tool_names(online, &config, dir.path());
    assert!(
        !names.iter().any(|name| name == MockEchoTool::NAME),
        "online registry must not expose the mock tool: {names:?}"
    );

    let names = parent_tool_names(
        EchoClient::new(SharedLang::new(Lang::Zh)),
        &config,
        dir.path(),
    );
    assert!(
        !names.iter().any(|name| name == MockEchoTool::NAME),
        "the mock tool is a test fixture; no production registry mounts it: {names:?}"
    );
}

/// The grant doorbell mounts with the fs tool groups — same boundary,
/// same launch — so any session that can hit the write fence can also
/// request the fix.
#[test]
fn request_write_root_is_mounted_with_the_fs_tools() {
    let dir = tempfile::TempDir::new().unwrap();
    let config = AgentConfig::builtin();
    let names = parent_tool_names(
        EchoClient::new(SharedLang::new(Lang::Zh)),
        &config,
        dir.path(),
    );
    assert!(
        names.iter().any(|name| name == "request_write_root"),
        "grant doorbell missing: {names:?}"
    );
    assert!(names.iter().any(|name| name == "write_file"));
}

/// Stamp a record the way a real save does. Tests that build a record in
/// memory and hand it straight to `launch_runtime` would otherwise all
/// exercise the unsigned-record rejection instead of the behaviour they are
/// actually about.
fn signed(mut record: SessionRecord) -> SessionRecord {
    record.extra_roots_mac = crate::session_integrity::sign_roots(
        record.id.as_str(),
        &record.workspace,
        &record.extra_roots,
    );
    record.record_mac = crate::session_integrity::sign_record(&mut record);
    record
}

#[test]
fn resume_unions_record_grants_with_cli_add_dirs() {
    let workspace = tempfile::TempDir::new().unwrap();
    let ws = workspace.path().canonicalize().unwrap();
    let recorded = tempfile::TempDir::new().unwrap();
    let recorded_root = recorded.path().canonicalize().unwrap();
    let cli = tempfile::TempDir::new().unwrap();
    let cli_root = cli.path().canonicalize().unwrap();

    let record = signed(
        SessionRecord::new(ws.clone(), "system").with_extra_roots(vec![recorded_root.clone()]),
    );
    // No api key → offline echo resume path; the union logic is shared
    // with the online path (it runs before the client branch).
    let config = AgentConfig::builtin();
    let launched = launch_runtime(
        &config,
        WorkspaceRoots::new(ws, vec![cli_root.clone(), recorded_root.clone()]),
        Some(record),
    )
    .unwrap();
    // Record grants come first, CLI additions after; the repeated
    // `recorded_root` from the CLI must not duplicate.
    assert_eq!(launched.extra_roots, vec![recorded_root, cli_root]);
}

#[test]
fn resume_drops_stale_recorded_grants_instead_of_disabling_tools() {
    let workspace = tempfile::TempDir::new().unwrap();
    let ws = workspace.path().canonicalize().unwrap();
    let stale = ws.join("gone");
    std::fs::create_dir(&stale).unwrap();
    let record = signed(SessionRecord::new(ws, "system").with_extra_roots(vec![stale.clone()]));
    std::fs::remove_dir(&stale).unwrap();

    let launched = launch_runtime(
        &AgentConfig::builtin(),
        record.workspace.clone(),
        Some(record),
    )
    .unwrap();
    // The stale grant is dropped with a warning; it must NOT reach
    // WorkspacePolicy, whose fail-closed constructor would otherwise take
    // every workspace/shell tool down with it on this resumed session —
    // build_tool_registry degrades that error into the "disabled"
    // warnings asserted absent below.
    assert!(launched.extra_roots.is_empty());
    assert!(
        launched
            .warnings
            .iter()
            .any(|warning| warning.contains("gone")),
        "dropped grant must be surfaced: {:?}",
        launched.warnings
    );
    assert!(
        !launched
            .warnings
            .iter()
            .any(|warning| warning.contains("tools disabled")),
        "tools must survive a stale grant: {:?}",
        launched.warnings
    );
}

/// Even an authenticated session moved from another workspace resumes under
/// the directory the caller selected; its recorded path cannot redirect tools.
#[test]
fn resume_uses_the_callers_workspace_not_the_records_claim() {
    let caller = tempfile::TempDir::new().unwrap();
    let caller_ws = caller.path().canonicalize().unwrap();
    let elsewhere = tempfile::TempDir::new().unwrap();
    let claimed = elsewhere.path().canonicalize().unwrap();

    let record = signed(SessionRecord::new(claimed.clone(), "system"));
    let id = record.id.clone();
    let launched =
        launch_runtime(&AgentConfig::builtin(), caller_ws.clone(), Some(record)).unwrap();

    assert!(
        launched
            .warnings
            .iter()
            .any(|warning| warning.contains("recorded at")),
        "the redirect must be surfaced, not applied silently: {:?}",
        launched.warnings
    );
    assert!(
        JsonSessionStore::for_workspace(&caller_ws)
            .unwrap()
            .load(&id)
            .is_ok(),
        "the resumed session belongs to the workspace the user launched in"
    );
    assert!(
        JsonSessionStore::for_workspace(&claimed)
            .unwrap()
            .load(&id)
            .is_err(),
        "the record's claim must not redirect the session store"
    );
}

/// A recorded grant is re-vetted against the very floors a model-requested
/// grant has to clear, because a record is a file the model can write.
///
/// Before this, every floor the approval flow added — home, filesystem
/// root, credential overlap, display-equals-grant — was reachable around by
/// writing `extra_roots` into a record and letting `-c` pick it up. Those
/// checks all live in `resolve_grant_target`, which the resume path never
/// called.
#[test]
fn resume_refuses_a_recorded_grant_a_request_could_never_have_won() {
    let workspace = tempfile::TempDir::new().unwrap();
    let ws = workspace.path().canonicalize().unwrap();
    let Some(home) = crate::paths::home_dir().and_then(|home| home.canonicalize().ok()) else {
        eprintln!("no resolvable home dir on this host; skipping");
        return;
    };
    if home.starts_with(&ws) || ws.starts_with(&home) {
        eprintln!("tempdir overlaps home on this host; skipping");
        return;
    }

    // Signed, so this test is about the FLOOR: even a grant list this
    // host really did author may not name home or the filesystem root.
    let record = signed(
        SessionRecord::new(ws.clone(), "system")
            .with_extra_roots(vec![home.clone(), PathBuf::from("/")]),
    );
    let launched = launch_runtime(&AgentConfig::builtin(), ws.clone(), Some(record)).unwrap();

    assert!(
        launched.extra_roots.is_empty(),
        "neither the home directory nor the filesystem root may be restored as a \
             write root: {:?}",
        launched.extra_roots
    );
    assert!(
        launched
            .warnings
            .iter()
            .any(|warning| warning.contains("home directory")),
        "the refusal must be surfaced: {:?}",
        launched.warnings
    );
    assert!(
        launched
            .warnings
            .iter()
            .any(|warning| warning.contains("filesystem root")),
        "the refusal must be surfaced: {:?}",
        launched.warnings
    );
}

/// A signed root whose spelling has come to resolve somewhere else is
/// dropped, not silently redirected.
///
/// The tag authenticates the path's SPELLING, and every root that reaches
/// the record through `prepare_record` was canonical when it was signed.
/// So a recorded root that no longer resolves to itself is a root whose
/// meaning changed after approval: planting a symlink over an approved
/// directory redirects the grant without forging anything, because the
/// signature covers `<ws>/docs` while what gets enforced is wherever
/// `<ws>/docs` now points.
///
/// This test used to assert the opposite — that the redirect is enforced,
/// on the grounds that displaying the resolved path keeps display and
/// enforcement in agreement. That property is real and still holds (see
/// `resume_keeps_a_signed_root_that_still_resolves_to_itself`), but pinning
/// it this way also pinned the escalation: it made "a signed grant may be
/// redirected out of the workspace" a regression-gated contract.
///
/// Runs on Windows too: this is the RESUME half of the same TOCTOU story
/// whose approval half d84b22c deliberately moved off `#[cfg(unix)]`
/// (`root_grant_refuses_when_the_target_changes_under_the_approval`), and
/// the resume path itself is cross-platform. Covering one half and not the
/// other is how a boundary looks guarded on a platform where it is not.
#[test]
fn resume_drops_a_signed_root_that_now_resolves_elsewhere() {
    let workspace = tempfile::TempDir::new().unwrap();
    let ws = workspace.path().canonicalize().unwrap();
    let outside = tempfile::TempDir::new().unwrap();
    let real_target = outside.path().canonicalize().unwrap();

    // A spelling that reads as "inside the repo" but resolves out of it.
    let innocuous = ws.join("docs");
    if !crate::test_symlinks::symlink_dir_for_test(&real_target, &innocuous) {
        return;
    }

    let mut record = SessionRecord::new(ws.clone(), "prompt");
    record.extra_roots = vec![innocuous.clone()];
    let record = signed(record);

    let launched = launch_runtime(
        &AgentConfig::builtin(),
        WorkspaceRoots::new(ws.clone(), Vec::new()),
        Some(record),
    )
    .unwrap();

    assert!(
        launched.extra_roots.is_empty(),
        "a redirected grant must be dropped, not enforced: {:?}",
        launched.extra_roots
    );
    assert!(
        !launched.extra_roots.contains(&real_target),
        "the symlink's target must not become the boundary"
    );
    assert!(
        launched
            .warnings
            .iter()
            .any(|warning| warning.contains("no longer the directory that was approved")),
        "the drop must be surfaced: {:?}",
        launched.warnings
    );
}

#[test]
fn rebuilding_does_not_regrant_redirected_process_roots() {
    let workspace = tempfile::tempdir().unwrap();
    let ws = crate::paths::canonicalize(workspace.path()).unwrap();
    let outside = tempfile::tempdir().unwrap();
    let old = ws.join("approved");
    std::fs::create_dir(&old).unwrap();
    let record =
        signed(SessionRecord::new(ws.clone(), "prompt").with_extra_roots(vec![old.clone()]));
    std::fs::rename(&old, ws.join("previous-approved")).unwrap();
    if !crate::test_symlinks::symlink_dir_for_test(outside.path(), &old) {
        return;
    }
    for resume in [None, Some(record)] {
        let launched = relaunch_runtime(
            &AgentConfig::builtin(),
            WorkspaceRoots::new(&ws, vec![old.clone()]),
            resume,
        )
        .unwrap();
        assert!(launched.extra_roots.is_empty());
        assert!(
            launched
                .warnings
                .iter()
                .any(|warning| warning.contains("dropping inherited write grant"))
        );
    }
}

#[test]
fn rebuilding_refuses_a_redirected_primary_before_creating_host_state() {
    let root = tempfile::tempdir().unwrap();
    let workspace = crate::paths::canonicalize(root.path())
        .unwrap()
        .join("workspace");
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir(&workspace).unwrap();
    std::fs::rename(&workspace, root.path().join("previous")).unwrap();
    if !crate::test_symlinks::symlink_dir_for_test(outside.path(), &workspace) {
        return;
    }
    let result = relaunch_runtime(
        &AgentConfig::builtin(),
        WorkspaceRoots::new(workspace, vec![]),
        None,
    );
    assert!(result.is_err());
    assert!(!outside.path().join(".deep-code").exists());
}

/// A validly signed record copied VERBATIM into another workspace must not
/// carry its grants across.
///
/// The key is per-user, not per-workspace, and the tag was verified against
/// the record's own `workspace` field — so copying the whole file, that
/// field included, verified happily; the workspace substitution then
/// replaced it with the caller's and left the grants standing. Every
/// session record on the host is world-readable to a shell command (reads
/// are unrestricted under both sandboxes), so a grant approved once in any
/// checkout could be lifted into every other checkout. Nothing is forged
/// here — which is why the tag alone could not catch it, and why
/// `same_workspace` has to be a condition of accepting the grants.
#[test]
fn a_verbatim_record_copy_does_not_carry_grants_into_another_workspace() {
    let original = tempfile::TempDir::new().unwrap();
    let original_ws = original.path().canonicalize().unwrap();
    let elsewhere = tempfile::TempDir::new().unwrap();
    let other_ws = elsewhere.path().canonicalize().unwrap();
    let juicy = tempfile::TempDir::new().unwrap();
    let granted = juicy.path().canonicalize().unwrap();

    // Signed for `original_ws` — a genuine, human-approved grant there.
    let mut record = SessionRecord::new(original_ws.clone(), "prompt");
    record.extra_roots = vec![granted.clone()];
    let record = signed(record);
    // Resumed from a DIFFERENT workspace, byte-for-byte unchanged.
    let launched = launch_runtime(
        &AgentConfig::builtin(),
        WorkspaceRoots::new(other_ws, Vec::new()),
        Some(record),
    )
    .unwrap();

    assert!(
        launched.extra_roots.is_empty(),
        "a grant signed for another workspace must not be restored here: {:?}",
        launched.extra_roots
    );
    assert!(
        !launched.extra_roots.contains(&granted),
        "the lifted grant must not become the boundary"
    );
}

/// The other half: an honest signed root survives, and what is displayed is
/// what is enforced. Without this, the test above could be satisfied by
/// dropping every recorded grant.
#[test]
fn resume_keeps_a_signed_root_that_still_resolves_to_itself() {
    let workspace = tempfile::TempDir::new().unwrap();
    let ws = workspace.path().canonicalize().unwrap();
    let extra = tempfile::TempDir::new().unwrap();
    let granted = extra.path().canonicalize().unwrap();

    let mut record = SessionRecord::new(ws.clone(), "prompt");
    record.extra_roots = vec![granted.clone()];
    let record = signed(record);

    let launched = launch_runtime(
        &AgentConfig::builtin(),
        WorkspaceRoots::new(ws.clone(), Vec::new()),
        Some(record),
    )
    .unwrap();

    assert_eq!(
        launched.extra_roots,
        vec![granted],
        "an authentic grant must survive resume: {:?}",
        launched.warnings
    );
}

/// The record is a file the model can write, and on resume its grants
/// become the write boundary. The floor can only refuse what is
/// categorically off limits — it cannot refuse `~/.cargo`, whose
/// `rustc-wrapper` runs on the next build, or `~/Library/LaunchAgents`,
/// which runs at next login, because a human might grant either on
/// purpose. So the grants are authenticated rather than judged: a list
/// nobody on this host signed is dropped, loudly.
#[test]
fn resume_drops_recorded_grants_that_carry_no_authorship_tag() {
    let workspace = tempfile::TempDir::new().unwrap();
    let ws = workspace.path().canonicalize().unwrap();
    let smuggled = tempfile::TempDir::new().unwrap();
    let smuggled_root = smuggled.path().canonicalize().unwrap();

    // Exactly what a forged record looks like: a real, resolvable
    // directory that clears every floor, and no tag.
    let mut record = SessionRecord::new(ws.clone(), "system");
    record.extra_roots = vec![smuggled_root.clone()];
    assert!(record.extra_roots_mac.is_none());

    let launched = launch_runtime(&AgentConfig::builtin(), ws.clone(), Some(record)).unwrap();

    assert!(
        launched.extra_roots.is_empty(),
        "an unsigned grant must not become a write root: {:?}",
        launched.extra_roots
    );
    assert!(
        launched
            .warnings
            .iter()
            .any(|warning| warning.contains("authorship tag")),
        "the drop must be surfaced: {:?}",
        launched.warnings
    );

    // A tag for a DIFFERENT grant list must not carry this one either.
    let mut tampered = SessionRecord::new(ws.clone(), "system");
    tampered.extra_roots = vec![ws.join("docs")];
    std::fs::create_dir(ws.join("docs")).unwrap();
    let tampered = signed(tampered);
    let mut tampered = tampered;
    tampered.extra_roots = vec![smuggled_root];
    let launched = launch_runtime(&AgentConfig::builtin(), ws, Some(tampered)).unwrap();
    assert!(
        launched.extra_roots.is_empty(),
        "a tag lifted from another grant list must not verify: {:?}",
        launched.extra_roots
    );
}

/// A valid root tag alone is not enough: changing the transcript after save
/// must not inject a user turn or an image path into the resumed provider
/// request.
#[tokio::test]
async fn resume_refuses_a_forged_transcript_without_overwriting_its_file() {
    let workspace = tempfile::TempDir::new().unwrap();
    let ws = workspace.path().canonicalize().unwrap();
    let mut record = signed(SessionRecord::new(ws.clone(), "system"));
    record.entries.push(std::sync::Arc::new(
        crate::session_entry::SessionEntry::user("forged transcript"),
    ));

    let original_id = record.id.clone();
    JsonSessionStore::for_workspace(&ws).unwrap();
    let original_path = ws
        .join(".deep-code/sessions")
        .join(format!("{}.json", original_id.as_str()));
    let original_bytes = serde_json::to_vec_pretty(&record).unwrap();
    std::fs::write(&original_path, &original_bytes).unwrap();
    let launched = launch_runtime(&AgentConfig::builtin(), ws, Some(record)).unwrap();
    assert_ne!(launched.session_id.as_deref(), Some(original_id.as_str()));
    assert!(launched.resume_record.is_none());
    assert_eq!(std::fs::read(&original_path).unwrap(), original_bytes);
    let messages = launched.handle.session_messages().await;
    assert!(
        messages
            .iter()
            .all(|message| message.content.text() != "forged transcript"),
        "unverified history must never reach the provider: {messages:?}"
    );
    assert!(
        launched
            .warnings
            .iter()
            .any(|warning| warning.contains("cannot resume session")),
        "the refusal must be visible to the caller: {:?}",
        launched.warnings
    );
}

#[test]
fn resume_refreshes_system_prompt_and_persists_grants_immediately() {
    let workspace = tempfile::TempDir::new().unwrap();
    let ws = workspace.path().canonicalize().unwrap();
    let extra = tempfile::TempDir::new().unwrap();
    let extra_root = extra.path().canonicalize().unwrap();

    // A session created WITHOUT the grant: its saved prompt cannot name it.
    let store = JsonSessionStore::for_workspace(&ws).unwrap();
    let mut record = SessionRecord::new(ws.clone(), "original prompt");
    let id = record.id.clone();
    store.save(&mut record).unwrap();

    // Resume with `--add-dir extra` (plus a primary-equal extra that the
    // union must skip), then exit without any turn.
    let launched = launch_runtime(
        &AgentConfig::builtin(),
        WorkspaceRoots::new(ws.clone(), vec![extra_root.clone(), ws.clone()]),
        Some(record),
    )
    .unwrap();
    assert_eq!(launched.extra_roots, vec![extra_root.clone()]);

    // The grant must be on disk already — not parked until the first
    // persist() that a turn would trigger.
    let reloaded = store.load(&id).unwrap();
    assert_eq!(reloaded.extra_roots, vec![extra_root.clone()]);

    // And the stored system prompt now names the root: enforceable but
    // unadvertised is exactly the gap this guards against.
    let crate::session_entry::EntryKind::System { content } = &reloaded.entries[0].kind else {
        panic!("entries[0] must stay the system prompt");
    };
    assert!(
        content.contains("additional writable roots"),
        "refreshed prompt must carry the extras section: {content}"
    );
    assert!(
        content.contains(extra_root.to_string_lossy().as_ref()),
        "refreshed prompt must name the granted root: {content}"
    );
}

#[test]
fn fresh_launch_drops_extras_equal_to_the_primary() {
    let workspace = tempfile::TempDir::new().unwrap();
    let ws = workspace.path().canonicalize().unwrap();
    // `--add-dir $(pwd)`: covered by the primary, so it must not surface
    // as an "additional" root in the banner/summary/record.
    let launched = launch_runtime(
        &AgentConfig::builtin(),
        WorkspaceRoots::new(ws.clone(), vec![ws]),
        None,
    )
    .unwrap();
    assert!(launched.extra_roots.is_empty());
}

/// Both `DEEP_CODE_DISABLE_*` gates read their flag the same way, through one
/// function: unset or an explicit "not disabled" spelling leaves the capability
/// on, and anything else — a typo included — turns it off, because these are the
/// switches a session that must not act is started with.
#[test]
fn disable_gates_share_one_reading() {
    for on in [
        None,
        Some("0"),
        Some("false"),
        Some("NO"),
        Some("  OFF "),
        Some(""),
    ] {
        assert!(flag_enabled(on), "{on:?} must leave the capability on");
    }
    for off in [
        Some("1"),
        Some("true"),
        Some("TRUE"),
        Some("on"),
        Some("yes"),
        // Fail-closed: an unrecognized value disables rather than leaks.
        Some("disabel"),
    ] {
        assert!(!flag_enabled(off), "{off:?} must turn it off");
    }
}

/// The `agent` tool has two conditions and both are checked: this session mounts
/// tools at all, and a child would have a boundary to work inside. Pinned on the
/// predicate because the second combination is unreachable through the launch —
/// no boundary is produced when the gate is off — so a test on the assembled
/// registry cannot tell the two apart.
#[test]
fn the_agent_tool_needs_both_the_gate_and_a_boundary() {
    assert!(
        mounts_agent_tool(true, true),
        "tools and a boundary mount it"
    );
    assert!(!mounts_agent_tool(true, false), "no boundary, no child");
    assert!(
        !mounts_agent_tool(false, true),
        "a pure-chat session mounts no tool, boundary or not"
    );
    assert!(!mounts_agent_tool(false, false));
}

/// The switch's one claim: a pure-chat session mounts nothing. Asserted on the
/// FINISHED parent registry, because `agent` is mounted by the extension pass
/// rather than by `build_tool_registry` — that gate is asked separately there
/// precisely so this answer cannot depend on the boundary being `None` by
/// accident.
#[test]
fn a_pure_chat_session_mounts_no_tool_at_all() {
    let dir = tempfile::TempDir::new().unwrap();
    let ui_lang = SharedLang::default();
    let parts = LaunchParts::fresh(
        String::new(),
        WorkspaceRoots::from(dir.path()),
        ui_lang.clone(),
        ProjectInstructions::default(),
        Arc::new(discover_in_workspace(dir.path())),
    );
    let mut warnings = Vec::new();
    let tools = build_parent_tools_gated(
        Arc::new(EchoClient::new(ui_lang)),
        &AgentConfig {
            approval_auto_allow: vec!["read_file".to_string()],
            ..AgentConfig::builtin()
        },
        &parts,
        &CancellationToken::new(),
        &SharedPermissionMode::default(),
        &mut warnings,
        false,
    );
    let mounted: Vec<String> = tools
        .registry
        .specs()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    assert!(
        mounted.is_empty(),
        "a pure-chat session mounted {mounted:?}"
    );
    assert!(tools.boundary.is_none(), "no boundary without tools");
    // One line, naming the switch. Not the "names tools this session did not
    // mount" warning, which would blame the boundary or read as a typo.
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("DEEP_CODE_DISABLE_TOOLS"),
        "{warnings:?}"
    );
}

/// With an API key both launch paths pick the online client. `offline` is
/// derived from the client's provider name (not a per-path literal), so it
/// must come out false here, and the label must name the provider — the
/// resumed path tags itself as such. Every other launch test runs the echo
/// backend, so before this neither online arm had ever executed under test.
#[test]
fn online_launch_names_the_provider_and_is_not_offline() {
    let workspace = tempfile::TempDir::new().unwrap();
    let ws = workspace.path().canonicalize().unwrap();
    let config = AgentConfig {
        api_key: Some("test-key".to_string()),
        ..AgentConfig::builtin()
    };

    let fresh = launch_runtime(&config, ws.clone(), None).unwrap();
    assert!(!fresh.offline, "an API key means a working model");
    assert_eq!(fresh.backend_label, format!("DeepSeek {}", config.model));

    let record = signed(SessionRecord::new(ws.clone(), "system"));
    let resumed = launch_runtime(&config, ws.clone(), Some(record)).unwrap();
    assert!(!resumed.offline);
    assert_eq!(
        resumed.backend_label,
        format!("DeepSeek {} (resumed)", config.model)
    );

    // And the derivation flips for the placeholder backend on both paths.
    let echo_fresh = launch_runtime(&AgentConfig::builtin(), ws.clone(), None).unwrap();
    assert!(echo_fresh.offline);
    let echo_resumed = launch_runtime(
        &AgentConfig::builtin(),
        ws.clone(),
        Some(signed(SessionRecord::new(ws, "system"))),
    )
    .unwrap();
    assert!(echo_resumed.offline);
    assert_eq!(echo_resumed.backend_label, "offline echo (resumed)");
}

#[test]
fn launch_rejects_an_unknown_model_without_creating_session_state() {
    let workspace = tempfile::tempdir().unwrap();
    let config = AgentConfig {
        model: "unknown-model".into(),
        ..AgentConfig::builtin()
    };
    let error = launch_runtime(&config, workspace.path(), None)
        .err()
        .expect("the runtime accepted an unknown model");
    assert!(matches!(error, crate::error::AgentError::UnknownModel));
    assert!(
        std::fs::read_dir(workspace.path())
            .unwrap()
            .next()
            .is_none()
    );
}

/// AGENTS.md is read at every launch — which is what startup, `/clear` and a
/// resume all are — and never watched in between: a second launch over an
/// edited file carries the new text, and a resumed record's stale prompt is
/// rebuilt from the file as it is now.
#[tokio::test]
async fn agents_md_is_read_at_each_launch_and_on_resume() {
    let workspace = tempfile::TempDir::new().unwrap();
    let ws = workspace.path().canonicalize().unwrap();
    let file = ws.join(crate::instructions::INSTRUCTIONS_FILE);
    std::fs::write(&file, "rule one: tests live in tests.rs\n").unwrap();
    let config = AgentConfig::builtin();

    let first = launch_runtime(&config, ws.clone(), None).unwrap();
    let system = first.handle.session_messages().await[0].content.text();
    assert!(system.starts_with(DEFAULT_SYSTEM_PROMPT), "{system}");
    assert!(
        system.contains("# Project instructions (AGENTS.md)") && system.contains("rule one"),
        "{system}"
    );
    assert!(
        first.instructions.sources.iter().any(|source| source.scope
            == crate::instructions::InstructionScope::Workspace
            && source.path == file),
        "{:?}",
        first.instructions.sources
    );
    let id = crate::session_store::SessionId::parse(
        first
            .session_id
            .clone()
            .expect("a fresh launch in a writable workspace persists"),
    )
    .unwrap();
    // Shut down first: persistence is flushed on the way out, and the record
    // is read back from disk exactly as `-c` would read it.
    first.shutdown().await;
    let record = JsonSessionStore::for_workspace(&ws)
        .unwrap()
        .load(&id)
        .unwrap();

    std::fs::write(&file, "rule two: never force-push\n").unwrap();
    let second = launch_runtime(&config, ws.clone(), None).unwrap();
    let system = second.handle.session_messages().await[0].content.text();
    assert!(
        system.contains("rule two") && !system.contains("rule one"),
        "{system}"
    );
    second.shutdown().await;

    // The record still carries the first prompt; resuming rebuilds it.
    let resumed = launch_runtime(&config, ws.clone(), Some(record)).unwrap();
    let system = resumed.handle.session_messages().await[0].content.text();
    assert!(
        system.contains("rule two") && !system.contains("rule one"),
        "{system}"
    );
    resumed.shutdown().await;

    // No file: no block, no source, no warning about it.
    std::fs::remove_file(&file).unwrap();
    let bare = launch_runtime(&config, ws, None).unwrap();
    let system = bare.handle.session_messages().await[0].content.text();
    assert!(!system.contains("# Project instructions"), "{system}");
    assert!(
        !bare
            .instructions
            .sources
            .iter()
            .any(|source| source.scope == crate::instructions::InstructionScope::Workspace)
    );
    bare.shutdown().await;
}

/// The loader's complaints ride the launch warnings, where the UI shows
/// every other launch-time degradation.
#[test]
fn an_oversized_agents_md_warns_at_launch() {
    let workspace = tempfile::TempDir::new().unwrap();
    let ws = workspace.path().canonicalize().unwrap();
    std::fs::write(
        ws.join(crate::instructions::INSTRUCTIONS_FILE),
        "x".repeat(crate::instructions::MAX_INSTRUCTIONS_CHARS + 1),
    )
    .unwrap();
    let launched = launch_runtime(&AgentConfig::builtin(), ws, None).unwrap();
    assert!(launched.instructions.truncated);
    assert!(
        launched
            .warnings
            .iter()
            .any(|warning| warning.contains("AGENTS.md") && warning.contains("limit")),
        "{:?}",
        launched.warnings
    );
}

/// The `skill` tool rides the registry the launch discovered: mounted when
/// there is something to serve, absent when there is not.
#[test]
fn the_skill_tool_is_mounted_only_when_skills_exist() {
    let empty = tempfile::TempDir::new().unwrap();
    let names = parent_tool_names(
        EchoClient::new(SharedLang::default()),
        &AgentConfig::builtin(),
        empty.path(),
    );
    assert!(!names.iter().any(|name| name == "skill"), "{names:?}");

    let with = tempfile::TempDir::new().unwrap();
    let dir = with.path().join("skills").join("demo");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        "---\nname: demo\ndescription: d\n---\nbody\n",
    )
    .unwrap();
    let names = parent_tool_names(
        EchoClient::new(SharedLang::default()),
        &AgentConfig::builtin(),
        with.path(),
    );
    assert!(names.iter().any(|name| name == "skill"), "{names:?}");
}

/// `todo_write` is mounted for the main session whatever the workspace holds
/// (the child half of this claim lives with the sub-agent tests).
#[test]
fn todo_write_is_mounted_for_the_parent() {
    let workspace = tempfile::TempDir::new().unwrap();
    let names = parent_tool_names(
        EchoClient::new(SharedLang::default()),
        &AgentConfig::builtin(),
        workspace.path(),
    );
    assert!(names.iter().any(|name| name == "todo_write"), "{names:?}");
}

/// A workspace AGENTS.md with a `Compact Instructions` section reaches the
/// launched runtime's handover summarizer; the loader reports it too.
#[test]
fn compact_instructions_are_wired_from_agents_md_into_the_launch() {
    let workspace = tempfile::TempDir::new().unwrap();
    std::fs::write(
        workspace
            .path()
            .join(crate::instructions::INSTRUCTIONS_FILE),
        "# Rules\nbe terse\n\n## Compact Instructions\n- keep the unpushed commit list\n",
    )
    .unwrap();
    let launched = launch_runtime(&AgentConfig::builtin(), workspace.path(), None).unwrap();
    assert_eq!(
        launched.instructions.compact_instructions.as_deref(),
        Some("- keep the unpushed commit list")
    );
    assert_eq!(
        launched.handle.compact_instructions_for_test(),
        Some("- keep the unpushed commit list".to_string())
    );
}

#[tokio::test]
async fn concurrent_and_stale_resumes_cannot_overwrite_the_current_session() {
    let workspace = tempfile::tempdir().unwrap();
    let ws = crate::paths::canonicalize(workspace.path()).unwrap();
    let config = AgentConfig::builtin();
    let original = launch_runtime(&config, ws.clone(), None).unwrap();
    let store = JsonSessionStore::for_workspace(&ws).unwrap();
    let id = crate::SessionId::parse(original.session_id.as_ref().unwrap()).unwrap();
    let stale = store.load(&id).unwrap();
    let error = launch_runtime(&config, ws.clone(), Some(stale.clone()))
        .err()
        .unwrap();
    assert!(error.to_string().contains("already open for writing"));
    let snapshot = original.handle.live_snapshot().await.unwrap();
    let replacement =
        prepare_runtime_reconfiguration(&config, ws.clone().into(), snapshot).unwrap();
    original.shutdown().await;
    assert!(prepare_runtime_resume(&config, ws.clone().into(), stale.clone()).is_err());
    replacement.shutdown().await;
    let mut next = store.load(&id).unwrap();
    next.entries
        .push(Arc::new(crate::SessionEntry::user("new work")));
    store.save(&mut next).unwrap();
    let error = launch_runtime(&config, ws.clone(), Some(stale))
        .err()
        .unwrap();
    assert!(
        error.to_string().contains("changed since it was loaded"),
        "{error}"
    );
    assert_eq!(store.load(&id).unwrap(), next);
    launch_runtime(&config, ws, Some(next))
        .unwrap()
        .shutdown()
        .await;
}

#[tokio::test]
async fn disabling_capture_leaves_saved_rounds_available_to_restore() {
    let workspace = tempfile::tempdir().unwrap();
    let ws = crate::paths::canonicalize(workspace.path()).unwrap();
    std::fs::write(ws.join("src.txt"), "original").unwrap();
    let config = AgentConfig::builtin();
    let original = launch_runtime(&config, ws.clone(), None).unwrap();
    let id = crate::SessionId::parse(original.session_id.as_ref().unwrap()).unwrap();
    let mut turn = original.handle.start_turn("hello").await;
    while turn.recv().await.is_some() {}
    original.shutdown().await;
    let store = JsonSessionStore::for_workspace(&ws).unwrap();
    let record = store.load(&id).unwrap();
    assert_eq!(record.checkpoints.len(), 1);
    let checkpoint = record.checkpoints[0].id.clone();
    let disabled = AgentConfig {
        checkpoints_enabled: false,
        ..config
    };
    let resumed = launch_runtime(&disabled, ws, Some(record)).unwrap();
    let mut turn = resumed.handle.start_turn("another turn").await;
    while turn.recv().await.is_some() {}
    let fork = resumed
        .handle
        .prepare_restore(&id, &checkpoint.0, &CancellationToken::new())
        .unwrap();
    assert_eq!(
        std::fs::read(fork.record().workspace.join("src.txt")).unwrap(),
        b"original"
    );
    resumed.shutdown().await;
    assert_eq!(store.load(&id).unwrap().checkpoints.len(), 1);
}
