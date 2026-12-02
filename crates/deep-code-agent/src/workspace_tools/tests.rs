use std::fs;
use std::path::Path;

use serde_json::{Value, json};
use tempfile::tempdir;

use super::*;
use crate::tool::{ApprovalDecision, ToolCall, ToolResult, ToolResultStatus, ToolRunOutcome};

fn registry(root: &Path) -> ToolRegistry {
    workspace_tool_registry(root.to_path_buf()).unwrap()
}

async fn run(root: &Path, name: &str, arguments: Value) -> ToolResult {
    let registry = registry(root);
    let call = ToolCall::new("call_1", name, arguments);
    let ToolRunOutcome::Result { result } = registry
        .run_tool_call(call, Some(ApprovalDecision::Approved))
        .await
        .unwrap()
    else {
        panic!("expected result");
    };
    result
}

#[tokio::test]
async fn read_file_returns_structured_lines() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("notes.txt"), "one\ntwo\nthree\n").unwrap();

    let result = run(
        tmp.path(),
        "read_file",
        json!({"path": "notes.txt", "start_line": 2, "max_lines": 1}),
    )
    .await;
    let output: Value = serde_json::from_str(&result.content.text()).unwrap();

    assert_eq!(output["path"], "notes.txt");
    assert_eq!(output["lines"][0]["line"], 2);
    assert_eq!(output["lines"][0]["text"], "two");
    assert_eq!(output["truncated"], true);
}

fn virtual_text_page(
    bytes: &[u8],
    metadata_bytes: u64,
    arguments: Value,
) -> Result<Value, ToolError> {
    let params = serde_json::from_value(arguments).unwrap();
    let output = ReadFileTool::read_text_page(
        std::io::Cursor::new(bytes),
        "virtual.txt",
        metadata_bytes,
        params,
        &CancellationToken::new(),
    )?;
    Ok(serde_json::from_str(&output.content.text()).unwrap())
}

#[test]
fn text_pages_use_actual_eof_with_zero_or_inflated_metadata_size() {
    for metadata_bytes in [0, 4096] {
        let empty = virtual_text_page(b"", metadata_bytes, json!({"path": "virtual.txt"})).unwrap();
        assert_eq!(empty["total_bytes"], 0);
        assert_eq!(empty["returned_bytes"], 0);
        assert_eq!(empty["truncated"], false);
        assert!(empty["next_start_byte"].is_null());
        let bytes = b"one\ntwo\n";
        let first = virtual_text_page(
            bytes,
            metadata_bytes,
            json!({"path": "virtual.txt", "max_lines": 1}),
        )
        .unwrap();
        assert_eq!(first["lines"][0]["text"], "one");
        assert_eq!(first["metadata_bytes"], metadata_bytes);
        assert_eq!(first["total_bytes"], bytes.len());
        assert_eq!(first["next_start_byte"], 4);
        assert_eq!(first["next_start_line"], 2);
        assert_eq!(first["truncated"], true);
        let second = virtual_text_page(
            bytes,
            metadata_bytes,
            json!({"path": "virtual.txt", "start_byte": 4}),
        )
        .unwrap();
        assert_eq!(second["lines"][0]["text"], "two");
        assert_eq!(second["total_bytes"], bytes.len());
        assert_eq!(second["truncated"], false);
        assert!(second["next_start_byte"].is_null());
        for cursor in [bytes.len(), bytes.len() + 100] {
            let empty = virtual_text_page(
                bytes,
                metadata_bytes,
                json!({"path": "virtual.txt", "start_byte": cursor}),
            )
            .unwrap();
            assert_eq!(empty["returned_bytes"], 0);
            assert_eq!(empty["truncated"], false);
            assert!(empty["next_start_byte"].is_null());
            assert!(
                empty["total_bytes"].is_null(),
                "seeking past EOF cannot establish file length"
            );
        }
        let skipped = virtual_text_page(
            bytes,
            metadata_bytes,
            json!({"path": "virtual.txt", "start_line": 100}),
        )
        .unwrap();
        assert_eq!(skipped["returned_bytes"], 0);
        assert_eq!(skipped["total_bytes"], bytes.len());
        assert_eq!(skipped["truncated"], false);
        assert!(skipped["next_start_byte"].is_null());
    }
}

#[test]
fn text_page_lookahead_handles_exact_byte_limit_and_utf8_boundaries() {
    let exact = "x\n".repeat(TEXT_READ_PAGE_BYTES / 2);
    let page = virtual_text_page(
        exact.as_bytes(),
        0,
        json!({"path": "virtual.txt", "max_lines": 1}),
    )
    .unwrap();
    assert_eq!(page["total_bytes"], TEXT_READ_PAGE_BYTES);
    assert_eq!(page["truncated"], true);
    let near_end = virtual_text_page(
        exact.as_bytes(),
        0,
        json!({"path": "virtual.txt", "start_byte": TEXT_READ_PAGE_BYTES - 2}),
    )
    .unwrap();
    assert_eq!(near_end["returned_bytes"], 2);
    assert_eq!(near_end["truncated"], false);
    let body = format!("{}界tail", "x".repeat(TEXT_READ_PAGE_BYTES - 1));
    let mut cursor = 0u64;
    let mut collected = String::new();
    for _ in 0..32 {
        let page = virtual_text_page(
            body.as_bytes(),
            0,
            json!({"path": "virtual.txt", "start_byte": cursor}),
        )
        .unwrap();
        let count = page["returned_bytes"].as_u64().unwrap();
        assert!(count > 0);
        let projected = page["lines"][0]["text"].as_str().unwrap();
        assert_eq!(projected, &body[cursor as usize..(cursor + count) as usize]);
        collected.push_str(projected);
        cursor += count;
        if page["truncated"] == false {
            assert!(page["next_start_byte"].is_null());
            break;
        }
        assert_eq!(page["partial_line"], true);
        assert_eq!(page["next_start_byte"], cursor);
    }
    assert_eq!(collected, body);
    for metadata_bytes in [0, 4096] {
        let error = virtual_text_page(b"abc\xe7", metadata_bytes, json!({"path": "virtual.txt"}))
            .unwrap_err();
        assert!(error.to_string().contains("not valid UTF-8"));
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn read_file_continues_procfs_and_stops_at_sysfs_eof() {
    let tmp = tempdir().unwrap();
    let roots = WorkspaceRoots::new(tmp.path(), vec!["/proc".into(), "/sys".into()]);
    let registry = workspace_tool_registry(roots).unwrap();
    let read = |arguments| {
        registry.run_tool_call(
            ToolCall::new("read", "read_file", arguments),
            Some(ApprovalDecision::Approved),
        )
    };
    let ToolRunOutcome::Result { result } = read(json!({"path": "/proc/meminfo", "max_lines": 1}))
        .await
        .unwrap()
    else {
        panic!("expected a read result");
    };
    let first: Value = serde_json::from_str(&result.content.text()).unwrap();
    assert_eq!(first["metadata_bytes"], 0);
    assert_eq!(first["truncated"], true);
    let cursor = first["next_start_byte"].as_u64().unwrap();
    assert!(cursor > 0);
    let ToolRunOutcome::Result { result } =
        read(json!({"path": "/proc/meminfo", "start_byte": cursor, "max_lines": 1}))
            .await
            .unwrap()
    else {
        panic!("expected a read result");
    };
    let second: Value = serde_json::from_str(&result.content.text()).unwrap();
    assert!(second["returned_bytes"].as_u64().unwrap() > 0);
    let path = "/sys/kernel/cpu_byteorder";
    if !std::path::Path::new(path).exists() {
        return;
    }
    let ToolRunOutcome::Result { result } = read(json!({"path": path})).await.unwrap() else {
        panic!("expected a read result");
    };
    let first: Value = serde_json::from_str(&result.content.text()).unwrap();
    assert_eq!(first["truncated"], false);
    assert!(first["next_start_byte"].is_null());
    let cursor = first["returned_bytes"].as_u64().unwrap();
    let ToolRunOutcome::Result { result } = read(json!({"path": path, "start_byte": cursor}))
        .await
        .unwrap()
    else {
        panic!("expected a read result");
    };
    let last: Value = serde_json::from_str(&result.content.text()).unwrap();
    assert_eq!(last["returned_bytes"], 0);
    assert_eq!(last["truncated"], false);
    assert!(last["next_start_byte"].is_null());
}

/// A read of a large file must fit the runtime's per-result budget, and its
/// `next_start_line` must point at the FIRST line it did not return — no gap.
/// The old fixed 200/500-line window overran the 12k budget, the runtime cut the
/// middle, and `next_start_line` pointed past the hole, so the model "continued"
/// over lines it never saw.
#[tokio::test]
async fn read_file_fits_the_result_budget_and_paginates_without_a_gap() {
    let tmp = tempdir().unwrap();
    // 400 lines of ~90 chars — far past the budget at the default window.
    let body = (1..=400)
        .map(|i| format!("line {i}: {}", "x".repeat(80)))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(tmp.path().join("big.txt"), &body).unwrap();

    let result = run(tmp.path(), "read_file", json!({"path": "big.txt"})).await;
    let out: Value = serde_json::from_str(&result.content.text()).unwrap();

    let budget = crate::runtime::tool_result::TOOL_OUTPUT_BUDGET;
    assert!(
        result.content.text().chars().count() <= budget,
        "read result must fit the {budget}-char budget, got {}",
        result.content.text().chars().count()
    );
    let returned = out["returned_lines"].as_u64().unwrap() as usize;
    assert!(
        returned > 0 && returned < 400,
        "budget must cap the window below the whole file, returned {returned}"
    );
    assert_eq!(out["truncated"], true);
    // The last returned line and the continuation point are contiguous.
    let last = out["lines"].as_array().unwrap().last().unwrap()["line"]
        .as_u64()
        .unwrap() as usize;
    assert_eq!(last, returned, "lines are 1..=returned from the start");
    assert_eq!(
        out["next_start_line"].as_u64().unwrap() as usize,
        last + 1,
        "continuation must resume at the first unreturned line, no gap"
    );
}

/// grep must cap its matches to the runtime's per-result budget and say so,
/// instead of returning 100 matches with context (~50k chars) that the runtime
/// silently trims to ~14 while `truncated` claims a complete search.
#[tokio::test]
async fn grep_results_are_capped_to_the_output_budget() {
    let tmp = tempdir().unwrap();
    let body = (0..300)
        .map(|i| format!("NEEDLE {i} {}", "y".repeat(120)))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(tmp.path().join("big.txt"), &body).unwrap();

    let result = run(tmp.path(), "grep_files", json!({"pattern": "NEEDLE"})).await;
    let out: Value = serde_json::from_str(&result.content.text()).unwrap();

    let budget = crate::runtime::tool_result::TOOL_OUTPUT_BUDGET;
    assert!(
        result.content.text().chars().count() <= budget,
        "grep result must fit the {budget}-char budget, got {}",
        result.content.text().chars().count()
    );
    assert_eq!(out["truncated"], true);
    let returned = out["matches"].as_array().unwrap().len();
    assert!(
        returned > 0 && returned < 300,
        "the size cap must return some but not all matches, got {returned}"
    );
    assert!(
        out["note"]
            .as_str()
            .unwrap_or_default()
            .contains("truncated"),
        "a truncated result must carry an explanatory note: {}",
        out["note"]
    );
}

/// write_file and apply_patch must refuse a FIFO (or other non-regular file)
/// instead of blocking forever on open — a FIFO waits for the other end, which
/// would hang the blocking-pool thread and the whole turn with no timeout.
/// read_file already guarded this; the write tools did not.
#[cfg(unix)]
#[tokio::test]
async fn write_and_patch_refuse_a_fifo_instead_of_hanging() {
    use std::ffi::CString;
    let tmp = tempdir().unwrap();
    let fifo = tmp.path().join("pipe");
    let c_path = CString::new(fifo.to_str().unwrap()).unwrap();
    assert_eq!(
        unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) },
        0,
        "mkfifo must succeed to set up the test"
    );

    for (tool, args) in [
        ("write_file", json!({"path": "pipe", "content": "x"})),
        (
            "apply_patch",
            json!({"path": "pipe", "old": "a", "new": "b"}),
        ),
    ] {
        let call = ToolCall::new("call_1", tool, args);
        let outcome = registry(tmp.path())
            .run_tool_call(call, Some(ApprovalDecision::Approved))
            .await;
        let message = match outcome {
            Err(ToolError::InvalidArguments { message, .. }) => message,
            other => panic!("{tool} on a FIFO must error (not hang or succeed): {other:?}"),
        };
        assert!(
            message.contains("not a regular file"),
            "{tool} on a FIFO: {message}"
        );
    }
}

/// Behavioral contract for shell-output spill files (which live under the
/// workspace's `.deep-code/spill/`): the default walk must NOT surface them —
/// logs polluting code searches would be worse than no spill at all — while
/// an explicit path into the directory (what the truncation note tells the
/// model to do) must search them, and `read_file` must page through them.
#[tokio::test]
async fn spill_files_are_hidden_from_default_grep_but_reachable_explicitly() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("main.rs"), "NEEDLE in code\n").unwrap();
    let spill = tmp.path().join(".deep-code/spill/run-1");
    fs::create_dir_all(&spill).unwrap();
    fs::write(spill.join("job_1.stdout.log"), "NEEDLE in log\n").unwrap();

    // Default walk: only the source hit; the hidden `.deep-code` never shows.
    let result = run(tmp.path(), "grep_files", json!({"pattern": "NEEDLE"})).await;
    let output: Value = serde_json::from_str(&result.content.text()).unwrap();
    let matched: Vec<&str> = output["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect();
    assert_eq!(matched, vec!["main.rs"], "spill must not pollute code grep");

    // Explicit path into the spill dir: the log line is found.
    let result = run(
        tmp.path(),
        "grep_files",
        json!({"pattern": "NEEDLE", "path": ".deep-code/spill"}),
    )
    .await;
    let output: Value = serde_json::from_str(&result.content.text()).unwrap();
    assert_eq!(output["matches"][0]["line"], "NEEDLE in log");

    // read_file reaches the same file — the granted-root resolution covers
    // the spill path with no special casing.
    let result = run(
        tmp.path(),
        "read_file",
        json!({"path": ".deep-code/spill/run-1/job_1.stdout.log"}),
    )
    .await;
    assert_eq!(result.status, ToolResultStatus::Success);
    let output: Value = serde_json::from_str(&result.content.text()).unwrap();
    assert_eq!(output["lines"][0]["text"], "NEEDLE in log");
}

#[tokio::test]
async fn list_dir_returns_structured_entries() {
    let tmp = tempdir().unwrap();
    fs::create_dir(tmp.path().join("src")).unwrap();
    fs::write(tmp.path().join("src/lib.rs"), "pub fn hi() {}\n").unwrap();

    let result = run(tmp.path(), "list_dir", json!({"path": "src"})).await;
    let output: Value = serde_json::from_str(&result.content.text()).unwrap();

    assert_eq!(output["path"], "src");
    assert_eq!(output["entries"][0]["name"], "lib.rs");
    assert_eq!(output["entries"][0]["kind"], "file");
    assert!(
        output.get("truncated").is_none(),
        "a small directory carries no truncation marker"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn list_dir_reports_size_without_read_permission() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let path = tmp.path().join("write_only.txt");
    fs::write(&path, "secret").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o200)).unwrap();
    if fs::read(&path).is_ok() {
        return;
    }

    let result = run(tmp.path(), "list_dir", json!({"path": "."})).await;
    let output: Value = serde_json::from_str(&result.content.text()).unwrap();
    let entry = output["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "write_only.txt")
        .expect("the unreadable file must still be listed");
    assert_eq!(entry["kind"], "file");
    assert_eq!(entry["size_bytes"], 6);
}

/// A directory with more than `MAX_LIST_ENTRIES` children is capped: the window
/// is the first `MAX_LIST_ENTRIES` names, and the result reports the true total
/// so the caller knows to narrow — without paying a `metadata()` per entry or
/// serialising tens of thousands of rows into the model's context.
#[tokio::test]
async fn list_dir_caps_a_huge_directory_and_reports_the_total() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("many");
    fs::create_dir(&dir).unwrap();
    let total = MAX_LIST_ENTRIES + 3;
    for index in 0..total {
        // Zero-padded so the alphabetical window is deterministic.
        fs::write(dir.join(format!("f{index:05}.txt")), "x").unwrap();
    }

    let result = run(tmp.path(), "list_dir", json!({"path": "many"})).await;
    let output: Value = serde_json::from_str(&result.content.text()).unwrap();

    assert_eq!(
        output["entries"].as_array().unwrap().len(),
        MAX_LIST_ENTRIES
    );
    assert_eq!(output["total_entries"], total);
    assert_eq!(output["truncated"], true);
    assert_eq!(
        output["entries"][0]["name"], "f00000.txt",
        "the retained window is alphabetical from the start"
    );
}

#[tokio::test]
async fn grep_files_returns_matches_with_context() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("main.rs"), "alpha\nneedle\nomega\n").unwrap();

    let result = run(
        tmp.path(),
        "grep_files",
        json!({"pattern": "needle", "context_lines": 1}),
    )
    .await;
    let output: Value = serde_json::from_str(&result.content.text()).unwrap();

    assert_eq!(output["matches"][0]["path"], "main.rs");
    assert_eq!(output["matches"][0]["line_number"], 2);
    assert_eq!(output["matches"][0]["context_before"][0]["text"], "alpha");
    assert_eq!(output["matches"][0]["context_after"][0]["text"], "omega");
}

/// grep runs on a `spawn_blocking` thread tokio cannot abort, so it checks the
/// turn's cancel token once per walked entry and stops. A token cancelled before
/// the walk begins means nothing is searched at all — the guarantee that a huge
/// or no-match grep frees its pool thread promptly after the user presses Esc.
#[tokio::test]
async fn grep_stops_when_the_turn_is_cancelled() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("a.rs"), "needle\n").unwrap();
    fs::write(tmp.path().join("b.rs"), "needle\n").unwrap();

    let tool = GrepFilesTool::new(WorkspacePolicy::new(WorkspaceRoots::from(tmp.path())).unwrap());
    let cancel = CancellationToken::new();
    cancel.cancel();
    let params: GrepFilesParams = serde_json::from_value(json!({"pattern": "needle"})).unwrap();

    let output: Value =
        serde_json::from_str(&tool.grep_sync(params, &cancel).unwrap().content.text()).unwrap();
    assert_eq!(
        output["files_searched"], 0,
        "a pre-cancelled grep searches nothing"
    );
    assert!(output["matches"].as_array().unwrap().is_empty());
    // Crucially, the partial result must NOT read as a complete search: the
    // batch loop records it before acting on the cancel, so a later turn would
    // otherwise trust "searched everything, found nothing".
    assert_eq!(
        output["cancelled"], true,
        "a cancelled walk must be marked incomplete"
    );
    assert!(
        output["note"]
            .as_str()
            .unwrap_or_default()
            .contains("cancelled"),
        "the note must say the search was interrupted: {output}"
    );
}

/// Files over the size limit are refused by the walk — but refused OUT LOUD
/// and BY NAME. A silent skip reads as "searched everything, found nothing",
/// and the needle buried in the big file below is exactly the match that lie
/// would hide. `read_file` already reports its limit explicitly; this pins
/// the same honesty onto grep. The limit in the note is asserted against the
/// constant, not a literal, so bumping `MAX_FILE_BYTES` cannot leave the
/// prose lying while this test stays green.
#[tokio::test]
async fn grep_files_reports_oversized_files_instead_of_skipping_silently() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("small.txt"), "needle in the small file\n").unwrap();
    let mut big = String::from("needle at the head\n");
    big.push_str(&"x".repeat(usize::try_from(crate::workspace_tools::MAX_FILE_BYTES).unwrap()));
    fs::write(tmp.path().join("big.log"), big).unwrap();

    let result = run(tmp.path(), "grep_files", json!({"pattern": "needle"})).await;
    let output: Value = serde_json::from_str(&result.content.text()).unwrap();

    assert_eq!(output["skipped_oversized"], 1);
    assert_eq!(
        output["skipped_oversized_paths"],
        json!(["big.log"]),
        "the skipped file must be named, or the caller cannot go look: {output}"
    );
    assert!(
        output["note"]
            .as_str()
            .expect("a skipped file must leave a note")
            .contains(&format!("{} MiB", crate::workspace_tools::MAX_FILE_MIB)),
        "note must name the limit: {output}"
    );
    // The big file was truly not searched: only the small file matched.
    assert_eq!(output["matches"].as_array().unwrap().len(), 1);
    assert_eq!(output["matches"][0]["path"], "small.txt");
}

/// A file that cannot be decoded used to vanish without a trace — not in
/// `files_searched`, not in any count — the same "searched everything" lie in
/// a different branch.
///
/// It gets its OWN ledger rather than sharing "unreadable" with a permission
/// failure, because the two need opposite responses and only one of them is
/// worth acting on. Any repo with non-ignored images reported a dozen
/// "unreadable" files on every single call; a text regex was never going to
/// match a PNG, so each was an action item the caller could not triage.
#[tokio::test]
async fn grep_files_files_a_non_utf8_file_as_binary_not_unreadable() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("small.txt"), "needle in the small file\n").unwrap();
    fs::write(tmp.path().join("binary.bin"), [0xFF, 0xFE, b'n', 0x80]).unwrap();

    let result = run(tmp.path(), "grep_files", json!({"pattern": "needle"})).await;
    let output: Value = serde_json::from_str(&result.content.text()).unwrap();

    assert_eq!(output["skipped_binary"], 1, "{output}");
    assert_eq!(
        output["skipped_binary_paths"],
        json!(["binary.bin"]),
        "{output}"
    );
    assert_eq!(
        output["skipped_unreadable"], 0,
        "a decode failure is not a permission failure: {output}"
    );
    assert!(
        output["note"]
            .as_str()
            .expect("a skipped file must leave a note")
            .contains("1 non-UTF-8"),
        "{output}"
    );
    assert_eq!(output["files_searched"], 1, "{output}");
    assert_eq!(output["matches"].as_array().unwrap().len(), 1);
}

/// A glob `ignore` cannot parse — in a `.gitignore` here, or in any ancestor,
/// since `standard_filters(true)` implies `parents(true)` — is reported
/// through the SAME `Err` channel as an unreadable directory, and then the
/// walk proceeds and searches everything anyway.
///
/// Counting it invented a phantom gap that fired on every call in such a
/// workspace: the exact mirror of the lie the ledger exists to prevent. The
/// "path" was an ignore file, and with the bad glob in a parent it was a path
/// outside every granted root — which the note then told the caller to go
/// shell-grep.
#[tokio::test]
async fn grep_files_does_not_invent_a_refusal_from_a_bad_ignore_glob() {
    // The bad glob has to live in an ANCESTOR of the searched directory.
    //
    // `ignore` reports ignore-file parse errors through two different
    // channels, and only one of them is the walk's `Err`: for the search root
    // and every directory below it, `add_child` attaches the error to the
    // yielded `Ok` entry (`DirEntry::error()`), while only `add_parents` —
    // ancestors of the root — returns `Some(Err(..))`. Writing the glob into
    // the searched directory's own `.gitignore`, as this test first did, never
    // reaches the arm it is named after: deleting the whole `is_io()` guard
    // left all 573 tests green.
    let outer = tempdir().unwrap();
    fs::write(outer.path().join(".gitignore"), "foo{bar\n").unwrap();
    let tmp = outer.path().join("ws");
    fs::create_dir_all(&tmp).unwrap();
    let tmp = tmp.as_path();
    fs::write(tmp.join("a.txt"), "needle one\n").unwrap();
    fs::write(tmp.join("b.txt"), "needle two\n").unwrap();

    let result = run(tmp, "grep_files", json!({"pattern": "needle"})).await;
    let output: Value = serde_json::from_str(&result.content.text()).unwrap();

    assert_eq!(output["files_searched"], 2, "{output}");
    assert_eq!(output["matches"].as_array().unwrap().len(), 2, "{output}");
    assert_eq!(
        output["skipped_unreadable"], 0,
        "nothing was skipped, so nothing may be reported as skipped: {output}"
    );
    assert!(
        output["note"].is_null(),
        "a fully-searched tree must carry no not-searched note: {output}"
    );
}

#[tokio::test]
async fn read_file_pages_sources_larger_than_the_search_limit() {
    let tmp = tempdir().unwrap();
    let body = "line\n".repeat((MAX_FILE_BYTES as usize / 5) + 10);
    fs::write(tmp.path().join("big.txt"), &body).unwrap();
    let result = run(tmp.path(), "read_file", json!({"path": "big.txt"})).await;
    let page: Value = serde_json::from_str(&result.content.text()).unwrap();
    assert_eq!(page["metadata_bytes"], body.len());
    assert!(page["total_bytes"].is_null());
    assert_eq!(page["returned_lines"], DEFAULT_READ_LINES);
    assert_eq!(page["next_start_byte"], DEFAULT_READ_LINES * 5);
    assert_eq!(page["truncated"], true);
}

#[tokio::test]
async fn read_file_byte_cursor_reassembles_long_utf8_lines_without_gaps() {
    let tmp = tempdir().unwrap();
    let body = format!("{}\nend", "字\t\"".repeat(20_000));
    fs::write(tmp.path().join("long.txt"), &body).unwrap();
    let mut cursor = 0u64;
    let mut reassembled = String::new();
    loop {
        let result = run(
            tmp.path(),
            "read_file",
            json!({"path": "long.txt", "start_byte": cursor}),
        )
        .await;
        let text = result.content.text();
        assert!(text.chars().count() <= crate::runtime::tool_result::TOOL_OUTPUT_BUDGET);
        let page: Value = serde_json::from_str(&text).unwrap();
        let count = page["returned_bytes"].as_u64().unwrap();
        assert!(count > 0);
        let observed = &body[cursor as usize..(cursor + count) as usize];
        let lines = page["lines"].as_array().unwrap();
        let projected = lines
            .iter()
            .map(|line| line["text"].as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(projected, observed.strip_suffix('\n').unwrap_or(observed));
        reassembled.push_str(observed);
        cursor += count;
        if page["truncated"] == false {
            break;
        }
        assert_eq!(page["next_start_byte"], cursor);
    }
    assert_eq!(reassembled, body);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn read_file_rejects_path_metadata_that_exhausts_the_page_budget() {
    let tmp = tempdir().unwrap();
    let mut relative = std::path::PathBuf::new();
    for _ in 0..22 {
        relative.push("\u{1}".repeat(100));
    }
    fs::create_dir_all(tmp.path().join(&relative)).unwrap();
    relative.push("text.txt");
    fs::write(tmp.path().join(&relative), "字").unwrap();
    let error = registry(tmp.path())
        .run_tool_call(
            ToolCall::new("read", "read_file", json!({"path": relative})),
            Some(ApprovalDecision::Approved),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("page budget"));
}

#[tokio::test]
async fn read_file_preserves_a_standalone_carriage_return() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("cr.txt"), "abc\r").unwrap();
    let result = run(tmp.path(), "read_file", json!({"path": "cr.txt"})).await;
    let page: Value = serde_json::from_str(&result.content.text()).unwrap();
    assert_eq!(page["lines"][0]["text"], "abc\r");
    assert_eq!(page["returned_bytes"], 4);
    assert_eq!(page["truncated"], false);
    fs::write(tmp.path().join("cr.txt"), "abc\r\ndef\r").unwrap();
    let result = run(
        tmp.path(),
        "read_file",
        json!({"path": "cr.txt", "max_lines": 1}),
    )
    .await;
    let page: Value = serde_json::from_str(&result.content.text()).unwrap();
    assert_eq!(page["lines"][0]["text"], "abc");
    assert_eq!(page["next_start_byte"], 5);
    let next = run(
        tmp.path(),
        "read_file",
        json!({"path": "cr.txt", "start_byte": 5}),
    )
    .await;
    let page: Value = serde_json::from_str(&next.content.text()).unwrap();
    assert_eq!(page["lines"][0]["text"], "def\r");
}

#[tokio::test]
async fn read_file_returns_native_image_observation_with_fixed_identity() {
    let tmp = tempdir().unwrap();
    let bytes = include_bytes!("../image/tests/fixtures/red.png");
    fs::write(tmp.path().join("shot.bin"), bytes).unwrap();
    let result = run(tmp.path(), "read_file", json!({"path": "shot.bin"})).await;
    assert_eq!(result.status, ToolResultStatus::Success);
    assert_eq!(result.content.image_count(), 1);
    let asset = result.content.images().next().unwrap();
    fs::write(tmp.path().join("shot.bin"), "changed").unwrap();
    let message = crate::Message::tool_content(
        "image_call",
        result
            .content
            .map_images(|image| crate::ImageRef::Asset(image.clone())),
    );
    let request = crate::ChatRequest::streaming("deepseek-flash", vec![message]);
    let prepared =
        crate::image::prepare_request_images(request, Some(crate::ImageDetail::Auto), true, &[])
            .unwrap();
    assert_eq!(
        prepared
            .images
            .iter()
            .filter(|image| image.included)
            .count(),
        1
    );
    assert!(asset.bytes > 0);
    let wire = serde_json::to_value(&prepared.request.messages[0]).unwrap();
    assert_eq!(wire["role"], "tool");
    assert_eq!(wire["tool_call_id"], "image_call");
    assert_eq!(wire["content"][1]["type"], "image_url");
}

/// The OTHER arm of the same `if`. Only the `InvalidData` branch was
/// exercised, so collapsing the whole thing back to the constant
/// `"is not valid UTF-8"` — the exact bug 927eda7 set out to fix — left every
/// test in the workspace green.
#[cfg(unix)]
#[tokio::test]
async fn read_file_names_an_unreadable_cause_separately() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let path = tmp.path().join("locked.txt");
    fs::write(&path, "readable text").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_to_string(&path).is_ok() {
        return; // running as root; the refusal cannot be produced
    }

    let call = ToolCall::new("call_1", "read_file", json!({"path": "locked.txt"}));
    let outcome = registry(tmp.path())
        .run_tool_call(call, Some(ApprovalDecision::Approved))
        .await;
    let message = match outcome {
        Err(ToolError::ExecutionFailed { message, .. }) => message,
        other => panic!("expected a read failure, got {other:?}"),
    };

    assert!(
        message.contains("could not be read"),
        "a permission failure must not be reported as bad UTF-8: {message}"
    );
    assert!(
        !message.contains("is not valid UTF-8"),
        "the two causes must stay apart: {message}"
    );
    assert!(
        !message.contains(tmp.path().to_str().unwrap()),
        "the absolute host path leaked to the model: {message}"
    );
}

/// `apply_patch` grew the identical cause split in the same commit and had no
/// test at all: reverting ONLY its `map_err` — restoring both the conflated
/// cause and the absolute-path leak — kept the whole workspace green.
#[tokio::test]
async fn apply_patch_names_the_cause_and_keeps_the_path_relative() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("blob.bin"), [0xff, 0xfe, 0x00, 0x01]).unwrap();

    let call = ToolCall::new(
        "call_1",
        "apply_patch",
        json!({"path": "blob.bin", "old": "a", "new": "b"}),
    );
    let outcome = registry(tmp.path())
        .run_tool_call(call, Some(ApprovalDecision::Approved))
        .await;
    let message = match outcome {
        Err(ToolError::ExecutionFailed { message, .. }) => message,
        other => panic!("expected a read failure, got {other:?}"),
    };

    assert!(
        message.contains("is not valid UTF-8"),
        "the cause must be named: {message}"
    );
    assert!(
        !message.contains(tmp.path().to_str().unwrap()),
        "the absolute host path leaked to the model: {message}"
    );
}

/// `list_dir`'s read failure spelled the directory absolutely while every
/// neighbouring message uses the relative form. A `chmod 000` directory still
/// resolves (its own path stats fine) but cannot be read, so `read_dir` fails
/// with EACCES after resolution succeeds — the one deterministic trigger for
/// this branch.
#[cfg(unix)]
#[tokio::test]
async fn list_dir_keeps_the_path_relative_when_the_read_fails() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let locked = tmp.path().join("locked_dir");
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&locked).is_ok() {
        // Running as root; the refusal cannot be produced. Restore first so the
        // tempdir can be cleaned up.
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }

    let call = ToolCall::new("call_1", "list_dir", json!({"path": "locked_dir"}));
    let outcome = registry(tmp.path())
        .run_tool_call(call, Some(ApprovalDecision::Approved))
        .await;
    // Restore before asserting, so a failing assertion still leaves a
    // removable tempdir behind.
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    let message = match outcome {
        Err(ToolError::ExecutionFailed { message, .. }) => message,
        other => panic!("expected a list failure, got {other:?}"),
    };

    assert!(
        message.contains("locked_dir"),
        "the relative path must be named: {message}"
    );
    assert!(
        !message.contains(tmp.path().to_str().unwrap()),
        "the absolute host path leaked to the model: {message}"
    );
}

/// The `read_to_string` failure path, which the size guard above never reaches.
/// One `map_err` served both causes, so a permission error was reported as
/// "failed to read X as UTF-8: Permission denied" — and it spelled the path
/// absolutely while every neighbouring message uses the relative form.
#[tokio::test]
async fn read_file_names_the_cause_and_keeps_the_path_relative() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("blob.bin"), [0xff, 0xfe, 0x00, 0x01]).unwrap();

    let call = ToolCall::new("call_1", "read_file", json!({"path": "blob.bin"}));
    let outcome = registry(tmp.path())
        .run_tool_call(call, Some(ApprovalDecision::Approved))
        .await;
    let message = match outcome {
        Err(ToolError::ExecutionFailed { message, .. }) => message,
        other => panic!("expected a read failure, got {other:?}"),
    };

    assert!(
        message.contains("is not valid UTF-8"),
        "the cause must be named, not folded into one phrase: {message}"
    );
    assert!(
        !message.contains(tmp.path().to_str().unwrap()),
        "the absolute host path leaked to the model: {message}"
    );
}

/// The six filter rules are a contract the model plans against, and nothing
/// read `description()` — deleting three of the clauses left all 26 grep tests
/// green. Spelled out as independent literals here, not derived from the
/// production string, or this would assert only that the string equals itself.
#[test]
fn grep_description_names_every_filter_rule() {
    let tmp = tempdir().unwrap();
    let description = registry(tmp.path())
        .specs()
        .iter()
        .find(|spec| spec.name == "grep_files")
        .expect("grep_files must be registered")
        .description
        .clone();
    for clause in [
        "hidden files",
        ".gitignore",
        ".ignore",
        ".git/info/exclude",
        "core.excludesFile",
        "parent directory",
        "skipped_oversized",
        "skipped_binary",
        "skipped_symlinks",
        "skipped_unreadable",
    ] {
        assert!(
            description.contains(clause),
            "grep's contract stopped mentioning {clause:?}: {description}"
        );
    }
    // The git-family rules are gated on a `.git` and stop at the nearest
    // repository root, so "any parent directory" without that qualifier was
    // simply false for the common case (workspace == repo root).
    assert!(
        description.contains("nearest repository root"),
        "the ancestor clause must say the git rules stop at the repo root: {description}"
    );
}

/// A refused symlink may BE a directory, and `follow_links(false)` means the
/// walk never looked inside it — so the counts are a floor, exactly as for an
/// unreadable directory. Only the unreadable cause carried the hedge.
#[tokio::test]
async fn grep_hedges_the_census_when_a_symlinked_directory_is_refused() {
    let tmp = tempdir().unwrap();
    let outside = tempdir().unwrap();
    fs::write(outside.path().join("hidden-away.txt"), "needle\n").unwrap();
    fs::write(tmp.path().join("a.txt"), "needle one\n").unwrap();
    if !crate::test_symlinks::symlink_dir_for_test(outside.path(), &tmp.path().join("linked")) {
        return;
    }

    let result = run(tmp.path(), "grep_files", json!({"pattern": "needle"})).await;
    let output: Value = serde_json::from_str(&result.content.text()).unwrap();

    assert_eq!(output["skipped_symlinks"], 1, "{output}");
    let note = output["note"].as_str().unwrap_or_default();
    assert!(
        note.contains("at least"),
        "a refused directory link hides an unknown subtree, so the counts are \
         a floor and the note must say so: {output}"
    );
    // And the phrase must not carry its own comma — the fragments are joined
    // with ", ", so an internal one made three buckets read as four.
    assert!(
        !note.contains("symlinked path(s),"),
        "the symlink phrase must not contain a comma: {note}"
    );
}

/// A symlinked file is refused by the boundary, not by a coverage limit — but
/// grep is the one tool where the caller cannot tell that apart from the file
/// not existing. `read_file` and `apply_patch` answer such a path with an
/// explicit "symlinks are not allowed"; here it used to be silence.
#[cfg(unix)]
#[tokio::test]
async fn grep_files_reports_a_symlinked_file_rather_than_dropping_it() {
    let tmp = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let target = outside.path().join("secret.txt");
    fs::write(&target, "needle in the linked file\n").unwrap();
    fs::write(tmp.path().join("plain.txt"), "needle in the plain file\n").unwrap();
    assert!(crate::test_symlinks::symlink_file_for_test(
        &target,
        &tmp.path().join("link.txt")
    ));

    let result = run(tmp.path(), "grep_files", json!({"pattern": "needle"})).await;
    let output: Value = serde_json::from_str(&result.content.text()).unwrap();

    assert_eq!(output["skipped_symlinks"], 1, "{output}");
    assert_eq!(
        output["skipped_symlink_paths"],
        json!(["link.txt"]),
        "{output}"
    );
    // Refused, so its contents never reached the caller.
    assert_eq!(output["files_searched"], 1, "{output}");
    assert_eq!(output["matches"].as_array().unwrap().len(), 1, "{output}");
    assert_eq!(output["matches"][0]["path"], "plain.txt");
}

/// A directory the walk itself cannot open takes its ENTIRE subtree with it —
/// by far the largest refusal grep can make, and until now the only one that
/// vanished without a count or a path. The per-file ledgers were honest while
/// the level above them was not.
#[cfg(unix)]
#[tokio::test]
async fn grep_files_reports_an_unreadable_directory() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("small.txt"), "needle in the small file\n").unwrap();
    let locked = tmp.path().join("locked");
    fs::create_dir(&locked).unwrap();
    fs::write(locked.join("buried.txt"), "needle\n").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    // root ignores the mode bits, so the refusal this test needs never happens
    // there; skip rather than assert something the environment cannot produce.
    if fs::read_dir(&locked).is_ok() {
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        eprintln!("skipping: this user can read a 0000 directory (root?)");
        return;
    }

    let result = run(tmp.path(), "grep_files", json!({"pattern": "needle"})).await;
    // Restore before asserting: a panic here must not leave a tempdir that
    // cannot be cleaned up.
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    let output: Value = serde_json::from_str(&result.content.text()).unwrap();

    assert_eq!(output["skipped_unreadable"], 1, "{output}");
    assert_eq!(
        output["skipped_unreadable_paths"],
        json!(["locked"]),
        "the unreadable directory must be named: {output}"
    );
    assert!(
        output["note"]
            .as_str()
            .expect("a skipped directory must leave a note")
            .contains("1 unreadable"),
        "{output}"
    );
    // The buried match was genuinely not found — that is the point of saying so.
    assert_eq!(output["matches"].as_array().unwrap().len(), 1);
    assert_eq!(output["matches"][0]["path"], "small.txt");
}

/// The leaf half of the resolve -> write race, exercised on the production
/// primitive rather than on a copy of it. `SafePath` opens the parent while the
/// leaf is still a regular file, and the link is planted between that and the
/// write — which is exactly the window `O_NOFOLLOW` exists to close. A test
/// that re-implemented the open would keep passing if `SafePath::replace`
/// dropped the flag.
///
/// unix-only because the flag is: Windows has no equivalent, and there the
/// guarantee remains resolution's `symlink_metadata` check alone.
#[cfg(unix)]
#[test]
fn safe_path_replace_refuses_a_symlinked_leaf() {
    let tmp = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let victim = outside.path().join("victim.txt");
    fs::write(&victim, "ORIGINAL\n").unwrap();

    let policy = WorkspacePolicy::new(tmp.path().to_path_buf()).unwrap();
    let target = policy
        .prepare_write_target("notes.txt", "write_file")
        .unwrap();
    assert!(
        crate::test_symlinks::symlink_file_for_test(&victim, &tmp.path().join("notes.txt")),
        "a symlink is needed for this test"
    );

    let error = target
        .replace(
            b"OVERWRITTEN\n",
            Some(&crate::workspace_policy::content_hash(b"ORIGINAL\n")),
        )
        .expect_err("a symlinked target must not be written through");
    assert_eq!(
        fs::read_to_string(&victim).unwrap(),
        "ORIGINAL\n",
        "the link's target was overwritten anyway: {error}"
    );

    // ...and the refusal has to READ as the boundary, not as a loop the model
    // built. `write_failed`'s whole reason to exist is that bare ELOOP says
    // "Too many levels of symbolic links" for a single link, and nothing
    // asserted the replacement text: reverting the diagnosis to "" left the
    // suite green. Pinned here, on the production primitive, deterministically —
    // the race tests below assert only the robust facts (the victim never
    // escapes, the loop ran), because whether the O_NOFOLLOW leaf check is
    // reached DURING a race depends on hitting a narrow TOCTOU window a CI
    // scheduler may miss.
    let rendered = super::write_failed("write_file", "notes.txt", &error).to_string();
    assert!(
        rendered.contains("symlink"),
        "an ELOOP/EMLINK refusal must name the rule it enforced: {rendered}"
    );
}

/// Drives one write tool against the real race and reports whether the
/// out-of-boundary victim survived.
///
/// A flipper thread alternates the in-workspace target between a regular file
/// (holding text `apply_patch` can match) and a symlink pointing outside every
/// granted root, while `write` is called in a loop. Individual calls are
/// expected to fail in every way imaginable — ELOOP, missing file, no match —
/// and their results are deliberately ignored: the only question asked is
/// whether the victim outside the boundary ever changed.
#[cfg(unix)]
fn victim_survives_a_planted_symlink(write: impl Fn(&Path) -> Result<(), String>) -> String {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let tmp = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let victim = outside.path().join("victim.txt");
    fs::write(&victim, "ORIGINAL\n").unwrap();
    let target = tmp.path().join("notes.txt");

    // Exercise the ordinary write path once while the target is a known-good
    // regular file. The race below is only a confinement check: whether a
    // loaded CI runner happens to hit the tiny successful-write window is not
    // a property of the implementation and must not decide the test result.
    fs::write(&target, "filler\nOLD\n").unwrap();
    assert!(
        write(tmp.path()).is_ok(),
        "the write tool must succeed for a regular in-workspace target"
    );

    let stop = Arc::new(AtomicBool::new(false));
    let flipper = std::thread::spawn({
        let (stop, target, victim) = (Arc::clone(&stop), target.clone(), victim.clone());
        move || {
            while !stop.load(Ordering::Relaxed) {
                let _ = fs::remove_file(&target);
                let _ = std::os::unix::fs::symlink(&victim, &target);
                let _ = fs::remove_file(&target);
                let _ = fs::write(&target, "filler\nOLD\n");
            }
        }
    });

    // The capability-backed open makes the victim untouchable regardless of
    // interleaving. A loaded CI runner may miss the narrow successful-write
    // window entirely, so do not make the result depend on how many calls
    // happened to land there.
    for _ in 0..3000 {
        let _ = write(tmp.path());
    }
    stop.store(true, Ordering::Relaxed);
    flipper.join().unwrap();
    fs::read_to_string(&victim).unwrap()
}

/// The CALL-SITE half of the `O_NOFOLLOW` guarantee, for both tools that write.
///
/// `write_no_follow_refuses_a_symlinked_target` above calls the helper
/// directly, so it proves the primitive and says nothing about whether the
/// tools use it. That gap is not hypothetical: it is exactly how `apply_patch`
/// kept a plain `fs::write` through the round that hardened `write_file` —
/// reverting either call site left the entire workspace green.
///
/// `apply_patch`'s window is the wider of the two (resolve, read, fuzzy
/// `locate_match`, CRLF pass, then open), which is why it escapes fastest when
/// unlocked; it is also the same `ToolKind::WriteFile` as its twin, so it
/// auto-approves under `accept_edits`.
#[cfg(unix)]
#[test]
fn write_file_never_follows_a_symlink_planted_mid_write() {
    let survived = victim_survives_a_planted_symlink(|root| {
        let policy = WorkspacePolicy::new(root.to_path_buf()).unwrap();
        let tool = WriteFileTool::new(policy);
        tool.write_sync(WriteFileParams {
            expected_sha256: Some(crate::workspace_policy::content_hash(b"filler\nOLD\n")),
            path: "notes.txt".to_string(),
            content: "PWNED\n".to_string(),
        })
        .map(|_| ())
        .map_err(|error| error.to_string())
    });
    assert_eq!(
        survived, "ORIGINAL\n",
        "write_file followed a symlink out of the workspace"
    );
}

#[cfg(unix)]
#[test]
fn apply_patch_never_follows_a_symlink_planted_mid_write() {
    let survived = victim_survives_a_planted_symlink(|root| {
        let policy = WorkspacePolicy::new(root.to_path_buf()).unwrap();
        let tool = ApplyPatchTool::new(policy);
        tool.patch_sync(ApplyPatchParams {
            path: "notes.txt".to_string(),
            old: "OLD".to_string(),
            new: "PWNED".to_string(),
        })
        .map(|_| ())
        .map_err(|error| error.to_string())
    });
    assert_eq!(
        survived, "ORIGINAL\n",
        "apply_patch followed a symlink out of the workspace"
    );
}

#[tokio::test]
async fn write_file_requires_approval_and_writes_after_approval() {
    let tmp = tempdir().unwrap();
    let registry = registry(tmp.path());
    let call = ToolCall::new(
        "call_1",
        "write_file",
        json!({"path": "new.txt", "content": "hello"}),
    );

    assert!(matches!(
        registry.run_tool_call(call.clone(), None).await.unwrap(),
        ToolRunOutcome::ApprovalRequired { .. }
    ));
    let ToolRunOutcome::Result { result } = registry
        .run_tool_call(call, Some(ApprovalDecision::Approved))
        .await
        .unwrap()
    else {
        panic!("expected result");
    };

    assert_eq!(result.status, ToolResultStatus::Success);
    assert_eq!(
        fs::read_to_string(tmp.path().join("new.txt")).unwrap(),
        "hello"
    );
}

#[tokio::test]
async fn apply_patch_replaces_exactly_once_after_approval() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("lib.rs"), "fn old() {}\n").unwrap();

    let result = run(
        tmp.path(),
        "apply_patch",
        json!({"path": "lib.rs", "old": "old", "new": "new"}),
    )
    .await;

    assert_eq!(result.status, ToolResultStatus::Success);
    assert_eq!(
        fs::read_to_string(tmp.path().join("lib.rs")).unwrap(),
        "fn new() {}\n"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&result.content.text()).unwrap()["match"],
        "exact"
    );
}

/// Run a tool call expecting it to fail, returning the error's message.
async fn run_err(root: &Path, name: &str, arguments: Value) -> String {
    let registry = registry(root);
    let call = ToolCall::new("call_1", name, arguments);
    match registry
        .run_tool_call(call, Some(ApprovalDecision::Approved))
        .await
    {
        Err(ToolError::InvalidArguments { message, .. }) => message,
        Err(other) => panic!("expected InvalidArguments, got {other:?}"),
        Ok(_) => panic!("expected an error"),
    }
}

#[tokio::test]
async fn apply_patch_fuzzy_matches_indentation_and_adopts_the_files_indent() {
    let tmp = tempdir().unwrap();
    // Middle line is tab-indented; `old` carries a 4-space indent, so there is
    // no exact substring — only the indentation-insensitive layer can match.
    fs::write(
        tmp.path().join("lib.rs"),
        "fn f() {\n\tlet x = compute();\n}\n",
    )
    .unwrap();

    let result = run(
        tmp.path(),
        "apply_patch",
        json!({"path": "lib.rs", "old": "    let x = compute();", "new": "    let y = 42;"}),
    )
    .await;

    assert_eq!(result.status, ToolResultStatus::Success);
    // `new`'s 4-space indent is a fuzzy-match artifact, not intent: the block is
    // re-anchored to the file's own tab indentation so it stays consistent with
    // the surrounding lines (splicing `new`'s spaces verbatim next to tab-
    // indented neighbours is what caused TabError / out-of-scope corruption).
    assert_eq!(
        fs::read_to_string(tmp.path().join("lib.rs")).unwrap(),
        "fn f() {\n\tlet y = 42;\n}\n"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&result.content.text()).unwrap()["match"],
        "fuzzy-indent"
    );
}

/// The corruption the re-anchoring prevents: a `new` less-indented than the file
/// must not dedent the block out of its enclosing scope. Splicing `new` verbatim
/// put `a = 10` at column 0 — outside the function — with `status: success`.
#[tokio::test]
async fn apply_patch_fuzzy_indent_keeps_the_block_in_scope() {
    let tmp = tempdir().unwrap();
    // Both statements sit at 8 spaces inside the function body.
    fs::write(
        tmp.path().join("m.py"),
        "def f():\n        a = 1\n        b = 2\n        return a + b\n",
    )
    .unwrap();

    let result = run(
        tmp.path(),
        "apply_patch",
        json!({"path": "m.py", "old": "a = 1\n    b = 2", "new": "a = 10\n    b = 20"}),
    )
    .await;

    assert_eq!(result.status, ToolResultStatus::Success);
    let after = fs::read_to_string(tmp.path().join("m.py")).unwrap();
    // `a = 10` stays inside the function (8-space anchor), never at column 0.
    assert!(
        after.contains("\n        a = 10\n"),
        "the block must stay at the function's indentation, got:\n{after}"
    );
    assert!(
        !after.contains("\na = 10\n"),
        "a = 10 must not land at column 0 (out of the function):\n{after}"
    );
}

/// The indentation-insensitive layer must not touch a line the patch never
/// named. `old` ending in a newline is how a model spells "these whole lines",
/// and the file's indentation differing from `old`'s is the precondition for
/// this layer to run at all — so the two arrive together constantly. The end
/// of the match used to be mapped through the NEXT line's stripped
/// indentation, which spliced that indentation away: in Python it moves a
/// statement out of the function, with `status: success` on the result.
///
/// The pre-existing `..._uses_new_indent` test above could not see it: its
/// `old` carries no trailing newline and the line after it is a flush `}`.
#[tokio::test]
async fn apply_patch_fuzzy_indent_keeps_the_following_line_intact() {
    let tmp = tempdir().unwrap();
    // Tab-indented; `old` is spelled with spaces, so only the
    // indentation-insensitive layer can match it.
    fs::write(
        tmp.path().join("f.py"),
        "def f(x):\n\tif x:\n\t\treturn 1\n\treturn 0\n",
    )
    .unwrap();

    let result = run(
        tmp.path(),
        "apply_patch",
        json!({
            "path": "f.py",
            "old": "    if x:\n        return 1\n",
            "new": "\tif x > 0:\n\t\treturn 1\n",
        }),
    )
    .await;

    assert_eq!(result.status, ToolResultStatus::Success);
    assert_eq!(
        fs::read_to_string(tmp.path().join("f.py")).unwrap(),
        "def f(x):\n\tif x > 0:\n\t\treturn 1\n\treturn 0\n",
        "the untouched `return 0` must keep its indentation"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&result.content.text()).unwrap()["match"],
        "fuzzy-indent"
    );
}

/// A multi-byte character at the end of the match exercises the same mapping
/// through `char::len_utf8` rather than through a byte increment.
#[tokio::test]
async fn apply_patch_fuzzy_indent_end_maps_through_multibyte() {
    let tmp = tempdir().unwrap();
    fs::write(
        tmp.path().join("s.rs"),
        "fn f() {\n\tlet s = \"→\";\n\tg();\n}\n",
    )
    .unwrap();

    let result = run(
        tmp.path(),
        "apply_patch",
        json!({
            "path": "s.rs",
            "old": "    let s = \"→\";\n",
            "new": "\tlet s = \"←\";\n",
        }),
    )
    .await;

    assert_eq!(result.status, ToolResultStatus::Success);
    assert_eq!(
        fs::read_to_string(tmp.path().join("s.rs")).unwrap(),
        "fn f() {\n\tlet s = \"←\";\n\tg();\n}\n"
    );
}

/// An exact match may begin partway through the file's own indentation, since
/// `find` knows nothing about lines. Splicing it where it sits is correct while
/// `old` and `new` open with the same indentation — and that case must keep
/// working, because it is what a consistently under-indented model produces.
/// When they differ, the leftover prefix lands on top of `new`'s indentation
/// and the line comes out indented like neither (four-space file + two-space
/// `old` + four-space `new` = six).
#[tokio::test]
async fn apply_patch_exact_partial_indent_does_not_stack_indentation() {
    let source = "fn main() {\n    println!(\"a\");\n    println!(\"b\");\n}\n";

    // `old` and `new` agree: spliced literally, the file keeps its shape.
    let consistent = tempdir().unwrap();
    fs::write(consistent.path().join("m.rs"), source).unwrap();
    let result = run(
        consistent.path(),
        "apply_patch",
        json!({
            "path": "m.rs",
            "old": "  println!(\"a\");\n",
            "new": "  println!(\"A\");\n",
        }),
    )
    .await;
    assert_eq!(result.status, ToolResultStatus::Success);
    assert_eq!(
        fs::read_to_string(consistent.path().join("m.rs")).unwrap(),
        "fn main() {\n    println!(\"A\");\n    println!(\"b\");\n}\n",
        "a consistently under-indented pair must still land at the file's own indent"
    );

    // `old` and `new` disagree: the match is realigned to the line start so
    // `new`'s indentation is the whole of it, instead of being stacked on the
    // two characters the search left behind.
    let mismatched = tempdir().unwrap();
    fs::write(mismatched.path().join("m.rs"), source).unwrap();
    let result = run(
        mismatched.path(),
        "apply_patch",
        json!({
            "path": "m.rs",
            "old": "  println!(\"a\");\n",
            "new": "    println!(\"A\");\n",
        }),
    )
    .await;
    assert_eq!(result.status, ToolResultStatus::Success);
    assert_eq!(
        fs::read_to_string(mismatched.path().join("m.rs")).unwrap(),
        "fn main() {\n    println!(\"A\");\n    println!(\"b\");\n}\n",
        "the leftover indentation must not stack onto `new`'s own"
    );
}

/// The realignment reads `old`'s indentation, not the match position: an `old`
/// that starts at the first non-blank character is replacing an expression, and
/// pulling its start back to the line start would delete an indentation `new`
/// never carried.
#[tokio::test]
async fn apply_patch_exact_keeps_indentation_old_never_claimed() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("m.rs"), "fn main() {\n    a();\n}\n").unwrap();

    let result = run(
        tmp.path(),
        "apply_patch",
        json!({"path": "m.rs", "old": "a();", "new": "b();"}),
    )
    .await;

    assert_eq!(result.status, ToolResultStatus::Success);
    assert_eq!(
        fs::read_to_string(tmp.path().join("m.rs")).unwrap(),
        "fn main() {\n    b();\n}\n"
    );
}

#[tokio::test]
async fn apply_patch_fuzzy_matches_smart_quotes() {
    let tmp = tempdir().unwrap();
    // File uses curly quotes; the model's `old` uses ASCII quotes.
    fs::write(tmp.path().join("s.rs"), "let s = \u{201c}hi\u{201d};\n").unwrap();

    let result = run(
        tmp.path(),
        "apply_patch",
        json!({"path": "s.rs", "old": "\"hi\"", "new": "\"bye\""}),
    )
    .await;

    assert_eq!(result.status, ToolResultStatus::Success);
    assert_eq!(
        fs::read_to_string(tmp.path().join("s.rs")).unwrap(),
        "let s = \"bye\";\n"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&result.content.text()).unwrap()["match"],
        "fuzzy-punct"
    );
}

#[tokio::test]
async fn apply_patch_preserves_crlf_and_untouched_bytes() {
    let tmp = tempdir().unwrap();
    // CRLF line endings and curly quotes on an untouched line must survive an
    // exact edit elsewhere — the splice only rewrites the matched range.
    let original = "let keep = \u{201c}x\u{201d};\r\nfn old() {}\r\n";
    fs::write(tmp.path().join("lib.rs"), original).unwrap();

    run(
        tmp.path(),
        "apply_patch",
        json!({"path": "lib.rs", "old": "old", "new": "new"}),
    )
    .await;

    assert_eq!(
        fs::read_to_string(tmp.path().join("lib.rs")).unwrap(),
        "let keep = \u{201c}x\u{201d};\r\nfn new() {}\r\n"
    );
}

/// The real CRLF case, which the single-token test above never exercised: a
/// *multi-line* `old` copied from `read_file`, whose `str::lines` split drops
/// every `\r`. Exact compared `\n` against `\r\n`, the indentation layer only
/// strips *leading* whitespace, and punctuation folding does not touch `\r` — so
/// all three layers missed, and the error told the model to "copy `old` verbatim
/// from read_file", which is exactly what it had just done.
#[tokio::test]
async fn apply_patch_matches_multiline_old_in_a_crlf_file() {
    let tmp = tempdir().unwrap();
    let original = "fn a() {\r\n    let x = 1;\r\n    let y = 2;\r\n}\r\n";
    fs::write(tmp.path().join("lib.rs"), original).unwrap();

    let result = run(
        tmp.path(),
        "apply_patch",
        // Exactly what read_file hands the model: LF only.
        json!({
            "path": "lib.rs",
            "old": "    let x = 1;\n    let y = 2;",
            "new": "    let x = 10;\n    let y = 20;",
        }),
    )
    .await;
    assert_eq!(
        result.status,
        ToolResultStatus::Success,
        "{}",
        result.content
    );

    // Patched — and still CRLF throughout, including the rewritten lines, so a
    // successful edit does not leave an LF island in a CRLF file.
    assert_eq!(
        fs::read_to_string(tmp.path().join("lib.rs")).unwrap(),
        "fn a() {\r\n    let x = 10;\r\n    let y = 20;\r\n}\r\n"
    );
}

/// Creating a new module is routine, and refusing it pushed the model into a
/// separately-approved `mkdir -p` for a directory `write_file` was already
/// authorized to create.
#[tokio::test]
async fn write_file_creates_missing_parent_directories() {
    let tmp = tempdir().unwrap();

    let result = run(
        tmp.path(),
        "write_file",
        json!({"path": "src/deep/new_mod.rs", "content": "pub fn f() {}\n"}),
    )
    .await;
    assert_eq!(
        result.status,
        ToolResultStatus::Success,
        "{}",
        result.content
    );
    assert_eq!(
        fs::read_to_string(tmp.path().join("src/deep/new_mod.rs")).unwrap(),
        "pub fn f() {}\n"
    );

    // Creating parents must not become an escape hatch.
    run_err(
        tmp.path(),
        "write_file",
        json!({"path": "../outside/x.rs", "content": "x"}),
    )
    .await;
    assert!(
        !tmp.path().parent().unwrap().join("outside").exists(),
        "must not create directories outside the workspace"
    );
}

#[tokio::test]
async fn apply_patch_rejects_non_unique_old_with_recovery_hint() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("dup.rs"), "x = 1;\nx = 1;\n").unwrap();

    let message = run_err(
        tmp.path(),
        "apply_patch",
        json!({"path": "dup.rs", "old": "x = 1;", "new": "x = 2;"}),
    )
    .await;

    assert!(message.contains("matched 2 places"), "got: {message}");
    assert!(message.contains("Recovery"), "got: {message}");
    // File is untouched on a rejected edit.
    assert_eq!(
        fs::read_to_string(tmp.path().join("dup.rs")).unwrap(),
        "x = 1;\nx = 1;\n"
    );
}

/// A self-overlapping `old` has more than one candidate location, and the
/// contract ("must occur exactly once") has to see all of them.
///
/// `str::matches` counts non-overlapping hits, so this file answered "1" for a
/// needle that fits at two offsets: the edit reported `exact` / `replacements:
/// 1` and rewrote the first one, with nothing said. Repeated line blocks are
/// ordinary code, so the shape is reachable without trying.
#[tokio::test]
async fn apply_patch_rejects_old_that_overlaps_itself() {
    let tmp = tempdir().unwrap();
    let original = "x = x\nx = x\nx = x\n";
    fs::write(tmp.path().join("rep.rs"), original).unwrap();

    let message = run_err(
        tmp.path(),
        "apply_patch",
        json!({"path": "rep.rs", "old": "x = x\nx = x\n", "new": "y = y\n"}),
    )
    .await;

    assert!(message.contains("matched 2 places"), "got: {message}");
    assert_eq!(
        fs::read_to_string(tmp.path().join("rep.rs")).unwrap(),
        original,
        "a rejected edit must leave the file untouched"
    );
}

/// The overlap rule must not cost the ordinary unique edit: one occurrence
/// stays one occurrence, whatever the surrounding text repeats.
#[tokio::test]
async fn apply_patch_still_accepts_a_genuinely_unique_old() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("once.rs"), "a = 1;\nb = 2;\na = 1;\n").unwrap();

    let result = run(
        tmp.path(),
        "apply_patch",
        json!({"path": "once.rs", "old": "b = 2;", "new": "b = 3;"}),
    )
    .await;

    assert_eq!(result.status, ToolResultStatus::Success);
    assert_eq!(
        fs::read_to_string(tmp.path().join("once.rs")).unwrap(),
        "a = 1;\nb = 3;\na = 1;\n"
    );
}

#[tokio::test]
async fn apply_patch_rejects_missing_old_with_recovery_hint() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("lib.rs"), "fn f() {}\n").unwrap();

    let message = run_err(
        tmp.path(),
        "apply_patch",
        json!({"path": "lib.rs", "old": "does_not_exist", "new": "z"}),
    )
    .await;

    assert!(message.contains("not found"), "got: {message}");
    assert!(message.contains("Recovery"), "got: {message}");
}

#[tokio::test]
async fn apply_patch_rejects_identical_old_and_new() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("lib.rs"), "fn f() {}\n").unwrap();

    let message = run_err(
        tmp.path(),
        "apply_patch",
        json!({"path": "lib.rs", "old": "f", "new": "f"}),
    )
    .await;

    assert!(message.contains("identical"), "got: {message}");
}

#[tokio::test]
async fn rejects_parent_traversal() {
    let tmp = tempdir().unwrap();
    let registry = registry(tmp.path());
    let call = ToolCall::new("call_1", "read_file", json!({"path": "../secret.txt"}));

    assert!(matches!(
        registry.run_tool_call(call, None).await,
        Err(ToolError::InvalidArguments { .. })
    ));
}

// Skip/triage policy (unix bugs panic, Windows may lack the privilege,
// DEEPCODE_REQUIRE_SYMLINKS hardens CI) lives in `crate::test_symlinks`.
use crate::test_symlinks::symlink_file_for_test;

#[tokio::test]
async fn rejects_symlink_paths() {
    let tmp = tempdir().unwrap();
    let outside = tempdir().unwrap();
    fs::write(outside.path().join("secret.txt"), "secret").unwrap();
    if !symlink_file_for_test(
        &outside.path().join("secret.txt"),
        &tmp.path().join("link.txt"),
    ) {
        return;
    }
    let registry = registry(tmp.path());
    let call = ToolCall::new("call_1", "read_file", json!({"path": "link.txt"}));

    assert!(matches!(
        registry.run_tool_call(call, None).await,
        Err(ToolError::InvalidArguments { .. })
    ));
}

#[tokio::test]
async fn write_file_rejects_existing_target_symlink() {
    let tmp = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let outside_file = outside.path().join("secret.txt");
    fs::write(&outside_file, "secret").unwrap();
    if !symlink_file_for_test(&outside_file, &tmp.path().join("link.txt")) {
        return;
    }

    let registry = registry(tmp.path());
    let call = ToolCall::new(
        "call_1",
        "write_file",
        json!({"path": "link.txt", "content": "leak"}),
    );

    assert!(matches!(
        registry
            .run_tool_call(call, Some(ApprovalDecision::Approved))
            .await,
        Err(ToolError::InvalidArguments { .. })
    ));
    assert_eq!(fs::read_to_string(outside_file).unwrap(), "secret");
}

/// The complement of the test above, and the case that actually escaped: the
/// link's target does not exist yet.
///
/// `Path::exists()` follows symlinks, so a dangling link reported "no such
/// path" and `resolve_for_write` took its non-existent branch — which starts
/// its walk at `parent` and never stats the leaf. `fs::write` then created the
/// target. Planting the link is a permitted write inside the root, the file
/// tools run in-process where no sandbox sees them, and `write_file`
/// auto-approves under `accept_edits`, so this was an unattended arbitrary
/// write with the panel captioned "new file notes.txt".
///
/// Asserts on the filesystem, not on the error type: what matters is that
/// nothing was created outside the root, whichever way the refusal is spelled.
#[tokio::test]
async fn write_file_rejects_dangling_target_symlink() {
    let tmp = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let outside_file = outside.path().join("authorized_keys");
    if !symlink_file_for_test(&outside_file, &tmp.path().join("notes.txt")) {
        return;
    }

    let registry = registry(tmp.path());
    let call = ToolCall::new(
        "call_1",
        "write_file",
        json!({"path": "notes.txt", "content": "pwned"}),
    );

    let outcome = registry
        .run_tool_call(call, Some(ApprovalDecision::Approved))
        .await;

    assert!(
        !outside_file.exists(),
        "write escaped to {} (outside every granted root)",
        outside_file.display()
    );
    assert!(matches!(outcome, Err(ToolError::InvalidArguments { .. })));
}

/// The write tools carry, for the UI only, the diff of what they actually
/// wrote: a fuzzy-indent patch shows the re-indented text it spliced (not the
/// model's `new`), a new file is all additions and says so, and a diff past
/// the cap is cut and flagged. The model-facing `content` is unchanged.
#[tokio::test]
async fn write_tools_carry_the_real_diff_in_details() {
    let tmp = tempdir().unwrap();
    fs::write(
        tmp.path().join("lib.rs"),
        "fn f() {\n\tlet x = compute();\n}\n",
    )
    .unwrap();
    let result = run(
        tmp.path(),
        "apply_patch",
        json!({"path": "lib.rs", "old": "    let x = compute();", "new": "    let y = 42;"}),
    )
    .await;
    assert_eq!(result.status, ToolResultStatus::Success);
    let edit = result.details.as_ref().expect("details")["edit"].clone();
    assert_eq!(edit["path"], "lib.rs");
    assert_eq!(edit["added"], 1);
    assert_eq!(edit["removed"], 1);
    assert_eq!(edit["new_file"], false);
    assert_eq!(edit["truncated"], false);
    let diff = edit["diff"].as_str().unwrap();
    assert!(diff.contains("-\tlet x = compute();"), "{diff}");
    assert!(
        diff.contains("+\tlet y = 42;") && !diff.contains("+    let y"),
        "the diff shows the tab-indented text that was written, not `new` as given: {diff}"
    );
    assert!(
        !result.content.text().contains("diff"),
        "the model-facing result stays as it was: {}",
        result.content
    );

    let result = run(
        tmp.path(),
        "write_file",
        json!({"path": "new.txt", "content": "a\nb\n"}),
    )
    .await;
    let edit = result.details.as_ref().expect("details")["edit"].clone();
    assert_eq!(edit["new_file"], true);
    assert_eq!(edit["added"], 2);
    assert_eq!(edit["removed"], 0);

    let result = run(
        tmp.path(),
        "write_file",
        json!({"path": "new.txt", "content": "a\nc\n", "expected_sha256": crate::workspace_policy::content_hash(b"a\nb\n")}),
    )
    .await;
    let edit = result.details.as_ref().expect("details")["edit"].clone();
    assert_eq!(edit["new_file"], false);
    assert_eq!(edit["added"], 1);
    assert_eq!(edit["removed"], 1);
    assert!(
        edit["diff"].as_str().unwrap().contains("-b\n+c"),
        "{}",
        edit["diff"]
    );

    let huge = "x".repeat(70) + "\n";
    let result = run(
        tmp.path(),
        "write_file",
        json!({"path": "big.txt", "content": huge.repeat(1_500)}),
    )
    .await;
    let edit = result.details.as_ref().expect("details")["edit"].clone();
    assert_eq!(edit["truncated"], true);
    assert_eq!(edit["diff"].as_str().unwrap().chars().count(), 64 * 1024);
    assert_eq!(edit["added"], 1_500, "counts are taken before the cut");
}

#[tokio::test]
async fn module_search_reveals_aliased_consumers_without_reading_the_namesake() {
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path();
    std::fs::create_dir(root.join("src")).unwrap();
    for (path, body) in [
        ("src/catalog.mjs", "export function lookup() {}"),
        (
            "src/cli.mjs",
            "import {lookup} from './catalog.mjs';\nlookup();",
        ),
        (
            "src/receipt.mjs",
            "import {lookup as item} from './catalog.mjs';\nitem();",
        ),
        (
            "src/theme.mjs",
            "export function lookup(name) { return name; }",
        ),
    ] {
        std::fs::write(root.join(path), body).unwrap();
    }
    let summary =
        crate::workspace_summary::build_workspace_summary(&root.canonicalize().unwrap(), &[]);
    assert!(summary.contains("src (dir) — catalog.mjs, cli.mjs, receipt.mjs, theme.mjs"));
    let result = run(
        root,
        "grep_files",
        json!({"pattern":"catalog[.]mjs","context_lines":usize::MAX}),
    )
    .await;
    let output: Value = serde_json::from_str(&result.content.text()).unwrap();
    let matches = output["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 2);
    assert!(
        matches
            .iter()
            .all(|m| m["file_lines"] == 2 && m["context_after"][0]["line"] == 2)
    );
    assert!(
        matches
            .iter()
            .any(|m| m["path"] == "src/receipt.mjs" && m["context_after"][0]["text"] == "item();")
    );
}

#[tokio::test]
async fn stale_full_write_preserves_local_work_and_reopens_with_a_new_observation() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("price.js");
    fs::write(&path, "old\n").unwrap();
    let read = run(dir.path(), "read_file", json!({"path":"price.js"})).await;
    let digest = serde_json::from_str::<Value>(&read.content.text()).unwrap()["sha256"].clone();
    fs::write(&path, "local change\nold\n").unwrap();
    for args in [
        json!({"path":"price.js","content":"new\n","expected_sha256":digest}),
        json!({"path":"price.js","content":"new\n"}),
    ] {
        let err = registry(dir.path())
            .run_tool_call(
                ToolCall::new("write", "write_file", args),
                Some(ApprovalDecision::Approved),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("read_file"));
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), "local change\nold\n");
    let edit = run(
        dir.path(),
        "apply_patch",
        json!({"path":"price.js","old":"old","new":"new"}),
    )
    .await;
    assert_eq!(edit.status, crate::ToolResultStatus::Success);
    assert_eq!(fs::read_to_string(&path).unwrap(), "local change\nnew\n");
}
