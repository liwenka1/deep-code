use super::*;

#[test]
fn job_output_buffer_is_bounded_with_omitted_count() {
    let buffer = SharedBuffer::default();
    buffer.push(&vec![b'a'; JOB_BUFFER_BYTES + 10]);

    assert_eq!(buffer.total_len(), JOB_BUFFER_BYTES + 10);
    assert_eq!(buffer.omitted_len(), 10);
    assert_eq!(buffer.text().len(), JOB_BUFFER_BYTES);
}

#[test]
fn snapshot_distinguishes_inline_omission_from_ring_eviction_in_source_bytes() {
    for (source, max_chars, omitted, expected) in [
        (vec![b'x'; 6000], 4976, 1024, "x".repeat(4976)),
        (
            "界".repeat(2000).into_bytes(),
            1000,
            3000,
            "界".repeat(1000),
        ),
        (vec![b'a', 0xff, b'b', 0xe2, 0x82], 2, 2, "b�".into()),
    ] {
        let buffer = SharedBuffer::default();
        buffer.push(&source);
        let snapshot = buffer.snapshot(max_chars, false);
        assert_eq!(snapshot.omitted_bytes, 0, "the ring still holds all bytes");
        assert_eq!(snapshot.inline_omitted_bytes, omitted);
        assert_eq!(snapshot.text, expected);
        assert!(snapshot.inline_truncated);
    }
    let buffer = SharedBuffer(Arc::new(Mutex::new(RingBuffer::new(4))));
    buffer.push("界xy".as_bytes());
    let snapshot = buffer.snapshot(2, false);
    assert_eq!(snapshot.text, "xy");
    assert_eq!(snapshot.omitted_bytes, 1);
    assert_eq!(snapshot.inline_omitted_bytes, 3);
    let page = buffer
        .page(super::super::JobStream::Stdout, Some(0), 10)
        .unwrap();
    assert_eq!(page.retained_start_byte, 1);
    assert_eq!(page.end_byte, 5);
}

#[test]
fn retained_pages_report_eviction_and_never_split_utf8_scalars() {
    let buffer = SharedBuffer::default();
    let source = "界😀".repeat(JOB_BUFFER_BYTES / 7 + 100);
    buffer.push(source.as_bytes());
    buffer.finish_stream(None);
    let mut cursor = Some(0);
    let mut text = String::new();
    let first = buffer
        .page(super::super::JobStream::Stdout, cursor, 37)
        .unwrap();
    assert!(first.retained_start_byte > 0);
    assert!(first.start_byte >= first.retained_start_byte);
    assert_eq!(first.unavailable_before_byte, first.start_byte);
    let available_start = first.start_byte;
    loop {
        let page = buffer
            .page(super::super::JobStream::Stdout, cursor, 37)
            .unwrap();
        assert!(!page.lossy_utf8);
        assert!(!page.text.contains('�'));
        assert_eq!(page.end_byte - page.start_byte, page.text.len());
        text.push_str(&page.text);
        let Some(next) = page.next_start_byte else {
            break;
        };
        assert!(page.has_more && next > page.start_byte);
        cursor = Some(next as u64);
    }
    assert_eq!(text, source[available_start..]);
    assert!(
        buffer
            .page(
                super::super::JobStream::Stdout,
                Some((available_start + 1) as u64),
                20
            )
            .is_err()
    );
}

#[test]
fn running_pages_wait_for_new_complete_text_and_keep_absolute_cursors() {
    let buffer = SharedBuffer::default();
    buffer.push(b"first");
    let first = buffer
        .page(super::super::JobStream::Stderr, None, 100)
        .unwrap();
    assert_eq!(first.text, "first");
    assert_eq!(first.next_start_byte, Some(5));
    assert!(!first.has_more && !first.finished);
    let waiting = buffer
        .page(super::super::JobStream::Stderr, Some(5), 100)
        .unwrap();
    assert!(waiting.text.is_empty() && !waiting.has_more);
    assert_eq!(waiting.next_start_byte, Some(5));
    let unicode = "😀".as_bytes();
    buffer.push(&unicode[..2]);
    let partial = buffer
        .page(super::super::JobStream::Stderr, Some(5), 100)
        .unwrap();
    assert!(partial.text.is_empty() && !partial.has_more);
    assert_eq!(partial.next_start_byte, Some(5));
    buffer.push(&unicode[2..]);
    buffer.push(b"next");
    let next = buffer
        .page(super::super::JobStream::Stderr, Some(5), 100)
        .unwrap();
    assert_eq!(next.text, "😀next");
    assert_eq!(next.next_start_byte, Some(13));
    buffer.finish_stream(None);
    let done = buffer
        .page(super::super::JobStream::Stderr, Some(13), 100)
        .unwrap();
    assert!(done.text.is_empty() && done.finished && !done.has_more);
    assert_eq!(done.next_start_byte, None);
    assert!(
        buffer
            .page(super::super::JobStream::Stderr, Some(14), 100)
            .is_err()
    );
}

#[test]
fn retained_pages_bound_json_escaping_and_advance_across_invalid_utf8() {
    let buffer = SharedBuffer::default();
    let source = "\u{1}界😀".repeat(2000);
    buffer.push(source.as_bytes());
    buffer.finish_stream(None);
    let page = buffer
        .page(
            super::super::JobStream::Stdout,
            Some(0),
            INLINE_STREAM_CHARS,
        )
        .unwrap();
    assert!(serde_json::to_vec(&page.text).unwrap().len() <= 8 * 1024);
    assert!(page.text.chars().count() <= INLINE_STREAM_CHARS);
    assert!(page.has_more && page.end_byte > 0);
    let invalid = SharedBuffer::default();
    invalid.push(&vec![0xff; 10_000]);
    invalid.finish_stream(None);
    let first = invalid
        .page(super::super::JobStream::Stdout, Some(0), 2000)
        .unwrap();
    let second = invalid
        .page(
            super::super::JobStream::Stdout,
            first.next_start_byte.map(|at| at as u64),
            2000,
        )
        .unwrap();
    assert!(first.lossy_utf8 && second.lossy_utf8);
    assert_eq!(first.end_byte, 2000);
    assert_eq!(second.start_byte, 2000);
    assert_eq!(second.end_byte, 4000);
}

#[test]
fn evicted_invalid_continuation_bytes_stay_available_to_ring_paging() {
    let buffer = SharedBuffer::default();
    buffer.push(&vec![0x80; JOB_BUFFER_BYTES + 100]);
    buffer.finish_stream(None);
    let mut cursor = None;
    let mut consumed = 0;
    loop {
        let page = buffer
            .page(super::super::JobStream::Stdout, cursor, INLINE_STREAM_CHARS)
            .unwrap();
        assert_eq!(page.retained_start_byte, 100);
        assert_eq!(page.unavailable_before_byte, 100);
        assert!(page.lossy_utf8 && !page.text.is_empty());
        assert_eq!(page.text.chars().count(), page.end_byte - page.start_byte);
        assert!(page.text.chars().all(|character| character == '�'));
        consumed += page.end_byte - page.start_byte;
        let Some(next) = page.next_start_byte else {
            break;
        };
        assert!(page.has_more && next > page.start_byte);
        cursor = Some(next as u64);
    }
    assert_eq!(consumed, JOB_BUFFER_BYTES);
}

#[test]
fn spill_below_threshold_touches_no_disk() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("spill/job_1.stdout.log");
    let buffer = SharedBuffer::with_spill(path.clone());
    // Exactly at the threshold is still fully visible inline — no file,
    // and crucially no directory either (`echo hi` must stay diskless).
    buffer.push(&vec![b'a'; SPILL_THRESHOLD_BYTES]);
    assert!(!path.exists());
    assert!(!tmp.path().join("spill").exists());
    assert!(buffer.spill_info().is_none());
}

/// The spill tree sits inside the workspace, so the model can plant a
/// symlink at the *next* job's path — the run directory is disclosed in
/// every truncation note and job ids are sequential. Writing the file is
/// done by the unconfined parent, so following that link would write the
/// command's own output to any path the uid can reach, with every sandbox
/// bypassed. Both spellings of the plant are refused, and the failure is
/// silent-and-honest: no file is claimed.
///
/// Runs on Windows too. The doc above says "no sandbox on any platform
/// refuses it", yet this stayed `#[cfg(unix)]` and left the one platform
/// with no filesystem confinement at all completely uncovered. Both locks
/// that matter here are cross-platform: `ensure_real_dir` uses
/// `symlink_metadata`, whose `is_dir()` is false for a Windows directory
/// symlink, and `create_new(true)` refuses an existing entry at the final
/// component. (`O_NOFOLLOW` and the 0600 mode are the unix-only extras.)
#[test]
fn spill_refuses_to_write_through_a_planted_symlink() {
    for plant_the_directory in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("victim.txt");
        std::fs::write(&victim, "ORIGINAL\n").unwrap();

        let run = tmp.path().join(".deep-code/spill/run-1");
        let path = run.join("job_1.stdout.log");
        if plant_the_directory {
            std::fs::create_dir_all(run.parent().unwrap()).unwrap();
            if !crate::test_symlinks::symlink_dir_for_test(outside.path(), &run) {
                return;
            }
        } else {
            std::fs::create_dir_all(&run).unwrap();
            if !crate::test_symlinks::symlink_file_for_test(&victim, &path) {
                return;
            }
        }

        let buffer = SharedBuffer::with_spill(path);
        buffer.push(&vec![b'a'; SPILL_THRESHOLD_BYTES + 1]);

        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "ORIGINAL\n",
            "spill overwrote a file outside the workspace \
                 (directory planted: {plant_the_directory})"
        );
        // A planted *directory* link cannot truncate `victim.txt` past
        // `O_EXCL`, but it can still land the command's output beside it,
        // in a directory the attacker chose — `~/.ssh`, `/etc/cron.d`.
        let leaked: Vec<_> = std::fs::read_dir(outside.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .filter(|name| name != "victim.txt")
            .collect();
        assert!(
            leaked.is_empty(),
            "spill wrote outside the workspace through a planted symlink \
                 (directory planted: {plant_the_directory}): {leaked:?}"
        );
        assert!(
            buffer.spill_info().is_none(),
            "a refused spill must not claim a file"
        );
    }
}

/// A finished stream never re-creates its file, even after the orphan
/// discard reset `written` to zero. The guard used to read `written > 0`,
/// which the discard itself falsified — so a late chunk would take the
/// create branch and write a file holding only the ring tail, while
/// `info()` announced it as the complete stream. Unreachable with one
/// pusher, which is exactly why the guard should not rely on that.
#[test]
fn a_finished_spill_never_reopens_even_after_its_file_was_discarded() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(".deep-code/spill/run-1/job_1.stdout.log");
    let buffer = SharedBuffer::with_spill(path.clone());
    buffer.push(&vec![b'a'; SPILL_THRESHOLD_BYTES + 1]);
    assert!(path.exists(), "precondition: a file was written");

    buffer.finish_stream(None);
    buffer.discard_unreported_spill();
    assert!(!path.exists(), "precondition: the orphan was discarded");

    buffer.push(&vec![b'b'; SPILL_THRESHOLD_BYTES + 1]);
    assert!(
        !path.exists(),
        "a finished stream resurrected its spill file"
    );
    assert!(
        buffer.spill_info().is_none(),
        "and must not claim one either"
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_drain_timeout_marks_only_the_blocked_stream_incomplete() {
    for blocked_stdout in [true, false] {
        let stdout = SharedBuffer::default();
        let stderr = SharedBuffer::default();
        let (mut out_writer, out_pipe) = tokio::io::duplex(64);
        let (mut err_writer, err_pipe) = tokio::io::duplex(64);
        let out_reader = spawn_buffer_reader(out_pipe, stdout.clone(), None, SpillOwner::Caller);
        let err_reader = spawn_buffer_reader(err_pipe, stderr.clone(), None, SpillOwner::Caller);
        out_writer.write_all(b"stdout output").await.unwrap();
        err_writer.write_all(b"stderr output").await.unwrap();
        let held_writer = if blocked_stdout {
            drop(err_writer);
            out_writer
        } else {
            drop(out_writer);
            err_writer
        };

        let started = tokio::time::Instant::now();
        assert!(
            !super::super::drain_readers(Some(out_reader), Some(err_reader), &stdout, &stderr)
                .await
        );
        assert_eq!(started.elapsed(), std::time::Duration::from_millis(500));
        stdout.finish_stream(None);
        stderr.finish_stream(None);

        let (blocked, complete) = if blocked_stdout {
            (stdout.snapshot(64, false), stderr.snapshot(64, false))
        } else {
            (stderr.snapshot(64, false), stdout.snapshot(64, false))
        };
        assert!(complete.finished);
        assert!(complete.capture_complete);
        assert!(complete.read_error.is_none(), "EOF is not a drain error");
        assert_eq!(complete.total_bytes, 13);
        assert!(blocked.finished);
        assert!(!blocked.capture_complete);
        assert!(
            blocked
                .read_error
                .as_deref()
                .unwrap()
                .contains("drain deadline")
        );
        drop(held_writer);
        tokio::task::yield_now().await;
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_reader_join_failure_marks_only_its_own_stream_incomplete() {
    for failed_stdout in [true, false] {
        let stdout = SharedBuffer::default();
        let stderr = SharedBuffer::default();
        let (mut writer, pipe) = tokio::io::duplex(64);
        writer.write_all(b"captured output").await.unwrap();
        drop(writer);
        let healthy_buffer = if failed_stdout { &stderr } else { &stdout };
        let healthy = spawn_buffer_reader(pipe, healthy_buffer.clone(), None, SpillOwner::Caller);
        let failed = tokio::spawn(std::future::pending::<()>());
        failed.abort();
        let (out_reader, err_reader) = if failed_stdout {
            (failed, healthy)
        } else {
            (healthy, failed)
        };

        assert!(
            !super::super::drain_readers(Some(out_reader), Some(err_reader), &stdout, &stderr)
                .await
        );
        stdout.finish_stream(None);
        stderr.finish_stream(None);
        let (failed, complete, stream) = if failed_stdout {
            (
                stdout.snapshot(64, false),
                stderr.snapshot(64, false),
                "stdout",
            )
        } else {
            (
                stderr.snapshot(64, false),
                stdout.snapshot(64, false),
                "stderr",
            )
        };
        assert!(complete.capture_complete);
        assert!(complete.read_error.is_none());
        assert_eq!(complete.text, "captured output");
        assert!(!failed.capture_complete);
        let error = failed.read_error.as_deref().unwrap();
        assert!(
            error.contains(stream) && error.contains("reader task failed"),
            "{error}"
        );
        assert!(
            !error.contains("deadline"),
            "a task failure is not a timeout"
        );
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_drain_timeout_keeps_the_foreground_spills_writable_for_later_steps() {
    for first_step_bytes in [0, SPILL_THRESHOLD_BYTES + 1] {
        let tmp = tempfile::tempdir().unwrap();
        let out_path = tmp.path().join("stdout.log");
        let err_path = tmp.path().join("stderr.log");
        let stdout = SharedBuffer::with_spill(out_path.clone());
        let stderr = SharedBuffer::with_spill(err_path.clone());
        let (mut first_out, out_pipe) = tokio::io::duplex(8192);
        let (mut first_err, err_pipe) = tokio::io::duplex(8192);
        let out_reader = spawn_buffer_reader(out_pipe, stdout.clone(), None, SpillOwner::Caller);
        let err_reader = spawn_buffer_reader(err_pipe, stderr.clone(), None, SpillOwner::Caller);
        let mut expected_out = vec![b'a'; first_step_bytes];
        let mut expected_err = vec![b'b'; first_step_bytes];
        first_out.write_all(&expected_out).await.unwrap();
        first_err.write_all(&expected_err).await.unwrap();

        // An inherited pipe stays open after the first step exits. Use paused
        // time to reach the actual foreground drain-timeout path deterministically.
        assert!(
            !super::super::drain_readers(Some(out_reader), Some(err_reader), &stdout, &stderr)
                .await
        );
        drop((first_out, first_err));
        tokio::task::yield_now().await;

        // A later step evicts its head from both rings, so only the spill can
        // preserve all of its output. Cover both lazy creation and an existing file.
        let later_out = vec![b'o'; JOB_BUFFER_BYTES + 100];
        let later_err = vec![b'e'; JOB_BUFFER_BYTES + 200];
        expected_out.extend_from_slice(&later_out);
        expected_err.extend_from_slice(&later_err);
        let (mut next_out, out_pipe) = tokio::io::duplex(8192);
        let (mut next_err, err_pipe) = tokio::io::duplex(8192);
        let out_reader = spawn_buffer_reader(out_pipe, stdout.clone(), None, SpillOwner::Caller);
        let err_reader = spawn_buffer_reader(err_pipe, stderr.clone(), None, SpillOwner::Caller);
        let writer = tokio::spawn(async move {
            next_out.write_all(&later_out).await.unwrap();
            next_err.write_all(&later_err).await.unwrap();
        });
        assert!(
            super::super::drain_readers(Some(out_reader), Some(err_reader), &stdout, &stderr).await
        );
        writer.await.unwrap();

        for (buffer, path, expected) in [
            (&stdout, &out_path, &expected_out),
            (&stderr, &err_path, &expected_err),
        ] {
            assert_eq!(std::fs::read(path).unwrap(), *expected);
            let running = buffer.snapshot(32, false);
            assert!(
                !running.finished,
                "only the whole run can finish its streams"
            );
            assert!(running.omitted_bytes > 0);
            assert_eq!(running.total_bytes, expected.len());
            assert!(running.read_error.is_some());

            buffer.finish_stream(None);
            let finished = buffer.snapshot(32, false);
            assert!(finished.finished);
            assert_eq!(finished.read_error, running.read_error);
            assert!(
                !finished.capture_complete,
                "a prior drain error stays visible"
            );
            assert_eq!(finished.spill.unwrap().bytes, expected.len() as u64);
        }
    }
}

/// Spill content is raw command output — `env`, registry logins, tokens a
/// build prints. It must not be readable by other users on the host.
#[cfg(unix)]
#[test]
fn spill_file_and_directory_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(".deep-code/spill/run-1/job_1.stdout.log");
    let buffer = SharedBuffer::with_spill(path.clone());
    buffer.push(&vec![b'a'; SPILL_THRESHOLD_BYTES + 1]);

    let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    let dir_mode = std::fs::metadata(path.parent().unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        file_mode, 0o600,
        "spill file must not be group/world readable"
    );
    assert_eq!(
        dir_mode, 0o700,
        "spill run dir must not be group/world readable"
    );
}

#[test]
fn spill_preserves_the_complete_stream_from_byte_zero() {
    let tmp = tempfile::tempdir().unwrap();
    // Nested path exercises the lazy create_dir_all.
    let path = tmp.path().join("run-1/job_2.stdout.log");
    let buffer = SharedBuffer::with_spill(path.clone());
    let mut expected = Vec::new();
    for index in 0..4u8 {
        // 4 × 8 KiB crosses the threshold mid-stream: the first chunks
        // arrive before any file exists and must be backfilled.
        let chunk = vec![b'a' + index; 8 * 1024];
        buffer.push(&chunk);
        expected.extend_from_slice(&chunk);
    }
    assert_eq!(
        std::fs::read(&path).unwrap(),
        expected,
        "spill file must hold the byte-exact stream from byte zero"
    );
    let info = buffer.spill_info().expect("spill was written");
    assert_eq!(info.bytes, expected.len() as u64);
    assert!(!info.capped);
}

#[test]
fn spill_write_caps_at_max_bytes_and_stops() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("capped.log");
    let mut spill = Spill::new(path.clone());
    let backlog: VecDeque<u8> = vec![b'h'; SPILL_THRESHOLD_BYTES].into();
    spill.offer(backlog.len(), &backlog, b"-tail");
    assert!(path.exists());

    // Fake being two bytes short of the cap; a three-byte chunk must be
    // clipped to the cap, mark the spill capped, and further offers are
    // no-ops (the file keeps the HEAD; the ring keeps the live tail).
    spill.written = SPILL_MAX_BYTES - 2;
    spill.offer(0, &VecDeque::new(), b"xyz");
    let info = spill.info().expect("spill exists");
    assert_eq!(info.bytes, SPILL_MAX_BYTES);
    assert!(info.capped);
    spill.offer(0, &VecDeque::new(), b"more");
    assert_eq!(spill.written, SPILL_MAX_BYTES);
}

/// A stream can cross the BYTE threshold while staying well under the CHAR
/// window (multi-byte output): the file is written defensively, but every
/// rendering shows the whole stream, so no note or details entry will ever
/// name it. That orphan must be removed rather than left as unreferenced
/// disk for retention to find a week later.
///
/// Removed when the RESULT is rendered, not at stream end. At stream end
/// only one stream is known, and one stream is not what the runtime
/// bounds — see the asymmetric case below.
#[test]
fn unnamed_fully_inline_spill_is_removed_once_the_result_is_rendered() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("job_5.stdout.log");
    let buffer = SharedBuffer::with_spill(path.clone());
    buffer.push("好".repeat(4_000).as_bytes()); // 15,000 bytes, 5,000 chars
    assert!(path.exists(), "crossed the byte threshold — file written");

    let job = plain_job(buffer.clone());
    buffer.finish_stream(None);
    assert!(path.exists(), "stream end alone decides nothing");

    let rendered = shell_text_output("job_5", &job, 20_000);
    assert!(
        !rendered.contains(&path.display().to_string()),
        "precondition: nothing named the file: {rendered}"
    );
    assert!(!path.exists(), "an unnamed fully-inline spill is an orphan");
    assert!(
        buffer.spill_info().is_none(),
        "no later rendering may name a removed file"
    );
}

/// The canonical two-stream case, end to end: neither stream is remarkable
/// on its own, their sum is over budget, and a file must exist.
///
/// This exact command was in the constant's own doc comment as the bug it
/// was meant to prevent, while the code still created files against the
/// full budget: two 6,893-byte streams, a 12,872-char result, a 12,000-char
/// budget — and no file on either stream, so the only thing the model was
/// told was to try `job action=tail`, whose window is capped at the same
/// budget and cannot show the head either.
#[test]
fn a_joint_overflow_always_leaves_a_file_to_read() {
    let budget = crate::runtime::tool_result::TOOL_OUTPUT_BUDGET;
    let tmp = tempfile::tempdir().unwrap();
    let out_path = tmp.path().join("job_j.stdout.log");
    let err_path = tmp.path().join("job_j.stderr.log");
    let stdout = SharedBuffer::with_spill(out_path.clone());
    let stderr = SharedBuffer::with_spill(err_path.clone());
    // `seq 1 1500` twice: 6,893 bytes each, neither near the budget alone.
    let stream: String = (1..=1500).map(|n| format!("{n}\n")).collect();
    assert!(stream.len() < budget, "precondition: one stream fits");
    stdout.push(stream.as_bytes());
    stderr.push(stream.as_bytes());

    let job = two_stream_job(stdout.clone(), stderr.clone());
    stdout.finish_stream(None);
    stderr.finish_stream(None);
    let rendered = shell_text_output("job_j", &job, 20_000);

    assert!(
        rendered.chars().count() <= budget,
        "rendering must reserve room for framing and spill references"
    );
    assert!(
        rendered.contains(&out_path.display().to_string())
            || rendered.contains(&err_path.display().to_string()),
        "an over-budget result must name a file the model can actually read, \
             not just suggest `job action=tail`: {rendered}"
    );
}

/// The write-denial note is 386 characters and is appended to the result
/// AFTER the truncation note has been decided, so its length has to be
/// counted before the decision, not after. Measuring without it put a
/// failed sandboxed build at 12,039 rendered chars against a 12,000-char
/// budget with `result_elided` computed as false: 4,039 characters were
/// elided by the runtime with no note, no file and no tail hint.
#[test]
fn the_denial_note_counts_toward_the_budget_it_pushes_the_result_past() {
    let budget = crate::runtime::tool_result::TOOL_OUTPUT_BUDGET;
    let tmp = tempfile::tempdir().unwrap();
    let err_path = tmp.path().join("job_d.stderr.log");
    let stderr = SharedBuffer::with_spill(err_path.clone());
    // Just under budget on its own; the denial note is what tips it over.
    let denial_len = crate::sandbox::WRITE_DENIAL_NOTE.chars().count();
    stderr.push(b"mkdir: /etc/x: Operation not permitted\n");
    stderr.push(&vec![b'e'; budget - denial_len / 2]);

    let mut job = two_stream_job(SharedBuffer::default(), stderr.clone());
    job.status = JobStatus::Failed;
    job.exit_code = Some(1);
    job.sandboxed = true;
    stderr.finish_stream(None);

    let rendered = shell_text_output("job_d", &job, 20_000);
    assert!(
        rendered.contains(crate::sandbox::WRITE_DENIAL_NOTE),
        "precondition: this job carries the denial note"
    );
    assert!(
        rendered.chars().count() <= budget,
        "the denial note must fit inside the shared result budget"
    );
    assert!(
        rendered.contains(&err_path.display().to_string()),
        "over budget means content is being elided — say so and name the file: {rendered}"
    );
}

/// The same budget, through the OTHER rendering — `job action=tail` /
/// `job action=status` rather than the shell result.
///
/// The fix that taught the budget about the 386-char denial note landed in
/// `shell_text_output` only; `job_text_snapshot` kept measuring a bare
/// `out.chars().count()` and appending the note afterwards, so a failed
/// sandboxed job inspected with `job action=tail` still crossed the budget
/// with `result_elided` false — no truncation note, no file named, and the
/// runtime then elided ~4k chars out of the only copy. The commit that
/// fixed the sibling claimed both renderings had been unified.
#[test]
fn the_denial_note_counts_toward_the_budget_in_the_job_snapshot_too() {
    let budget = crate::runtime::tool_result::TOOL_OUTPUT_BUDGET;
    let tmp = tempfile::tempdir().unwrap();
    let err_path = tmp.path().join("job_t.stderr.log");
    let stderr = SharedBuffer::with_spill(err_path.clone());
    let denial_len = crate::sandbox::WRITE_DENIAL_NOTE.chars().count();
    stderr.push(b"mkdir: /etc/x: Operation not permitted\n");
    stderr.push(&vec![b'e'; budget - denial_len / 2]);

    let mut job = two_stream_job(SharedBuffer::default(), stderr.clone());
    job.status = JobStatus::Failed;
    job.exit_code = Some(1);
    job.sandboxed = true;
    stderr.finish_stream(None);

    let rendered = job_text_snapshot("job_t", &job, 20_000);
    assert!(
        rendered.contains(crate::sandbox::WRITE_DENIAL_NOTE),
        "precondition: this job carries the denial note"
    );
    assert!(
        rendered.chars().count() <= budget,
        "the denial note must fit inside the shared result budget"
    );
    assert!(
        rendered.contains(&err_path.display().to_string()),
        "over budget means content is being elided — say so and name the file: {rendered}"
    );
}

/// Two streams that each look harmless keep their files, because what the
/// runtime bounds is their SUM.
///
/// The asymmetric pair is the case a per-stream rule cannot get right: a
/// 4,100-char CJK stderr crosses the byte threshold, then judges itself
/// entirely visible inline and deletes its file — while the 9,000-char
/// stdout beside it pushes the rendered result past the budget and the
/// middle is elided out of the only copy left. Both files must survive.
#[test]
fn an_asymmetric_pair_keeps_both_files_when_their_sum_is_over_budget() {
    let budget = crate::runtime::tool_result::TOOL_OUTPUT_BUDGET;
    let tmp = tempfile::tempdir().unwrap();
    let out_path = tmp.path().join("job_6.stdout.log");
    let err_path = tmp.path().join("job_6.stderr.log");
    let stdout = SharedBuffer::with_spill(out_path.clone());
    let stderr = SharedBuffer::with_spill(err_path.clone());
    stdout.push(&vec![b'y'; 9_000]); // 9,000 chars, comfortably under budget
    stderr.push("好".repeat(4_100).as_bytes()); // 12,300 bytes, 4,100 chars
    assert!(out_path.exists() && err_path.exists(), "both files written");

    let job = two_stream_job(stdout.clone(), stderr.clone());
    stdout.finish_stream(None);
    stderr.finish_stream(None);

    let rendered = shell_text_output("job_6", &job, 20_000);
    assert!(
        rendered.chars().count() <= budget,
        "both streams and framing must fit the result budget"
    );
    assert!(
        out_path.exists(),
        "a truncated stream must retain its spill file"
    );
    assert!(
        rendered.contains(&out_path.display().to_string()),
        "the truncation note must name {}: {rendered}",
        out_path.display()
    );
}

/// The band between what a tool result actually retains
/// (`TOOL_OUTPUT_BUDGET`) and the shell layer's own wider window.
///
/// Content past the budget has its middle elided by the runtime, so it IS
/// lost and needs both a file and a note pointing at it. Keying the spill
/// decisions to the wider window made this whole band silent: multi-byte
/// output produced a complete file that stream end then deleted as
/// redundant, and ASCII output in the band produced no file at all —
/// unrecoverable, and with no note either, which is precisely the failure
/// spill exists to end.
#[test]
fn output_past_the_retained_budget_keeps_its_file_and_names_it() {
    let budget = crate::runtime::tool_result::TOOL_OUTPUT_BUDGET;
    let tmp = tempfile::tempdir().unwrap();

    // Multi-byte: crosses the BYTE threshold long before the char count,
    // so this is the case that used to be written and then removed.
    let cjk_path = tmp.path().join("job_7.stdout.log");
    let cjk = SharedBuffer::with_spill(cjk_path.clone());
    cjk.push("好".repeat(budget + 1_000).as_bytes());
    let job = plain_job(cjk.clone());
    assert_eq!(job.stdout.omitted_len(), 0, "precondition: ring intact");
    cjk.finish_stream(None);
    assert!(
        cjk_path.exists(),
        "past the retained budget the stream is NOT fully inline — keep the file"
    );
    let text = shell_text_output("job_7", &job, 20_000);
    assert!(
        text.contains(&cjk_path.display().to_string()),
        "and the note must name it rather than stay silent: {text}"
    );

    // ASCII in the same band: bytes == chars, so it sat under the old
    // byte threshold and no file was ever created.
    let ascii_path = tmp.path().join("job_8.stdout.log");
    let ascii = SharedBuffer::with_spill(ascii_path.clone());
    ascii.push(&vec![b'y'; budget + 3_000]);
    assert!(
        ascii_path.exists(),
        "ASCII output past the retained budget must be archived too"
    );
    let ascii_job = plain_job(ascii.clone());
    ascii.finish_stream(None);
    assert!(ascii_path.exists(), "and must survive stream end");
    let ascii_text = shell_text_output("job_8", &ascii_job, 20_000);
    assert!(
        ascii_text.contains(&ascii_path.display().to_string()),
        "with a note naming it: {ascii_text}"
    );
}

/// A capped file is not the whole stream, so the note must not call it
/// one — the model is told to read the file "for the parts not shown",
/// and past the cap those parts are not there to read.
///
/// The job's buffer carries the capped spill, so the rendering really takes
/// the capped arm. An earlier version of this test built a standalone
/// `Spill` and then rendered a job whose buffer had no spill at all: the
/// assertion landed on the `lost_without_file` fallback and passed no
/// matter what the capped arm said. Reverting the wording left the whole
/// suite green.
#[test]
fn capped_spill_note_does_not_claim_the_complete_stream() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("job_9.stdout.log");
    let buffer = SharedBuffer::with_spill(path.clone());
    buffer.push(&vec![
        b'z';
        crate::runtime::tool_result::TOOL_OUTPUT_BUDGET + 5
    ]);
    assert!(path.exists(), "precondition: a file was written");
    // Reach the cap without writing 64 MB.
    buffer
        .0
        .lock()
        .expect("output buffer lock poisoned")
        .spill
        .as_mut()
        .expect("precondition: the buffer has a spill")
        .written = SPILL_MAX_BYTES;

    let job = plain_job(buffer);
    let text = shell_text_output("job_9", &job, 20_000);
    assert!(
        text.contains("the file holds the head only"),
        "a capped file must be described as a head, not a whole stream: {text}"
    );
    assert!(
        !text.contains("complete stream saved"),
        "the uncapped wording must not appear for a capped file: {text}"
    );
}

/// The counter-case: once a rendering handed the path out (a tail with a
/// small window can do that mid-run), the file must survive stream end —
/// the model may come back and grep it any time later.
#[test]
fn reported_spill_survives_stream_end_even_when_fully_inline() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("job_6.stdout.log");
    let stdout = SharedBuffer::with_spill(path.clone());
    stdout.push("好".repeat(8_400).as_bytes());
    let job = plain_job(stdout.clone());

    // A 100-char window loses content → the snapshot names the file.
    let snapshot = job_text_snapshot("job_6", &job, 100);
    assert!(
        snapshot.contains(&path.display().to_string()),
        "precondition: the path escaped to the model: {snapshot}"
    );

    stdout.finish_stream(None);
    assert!(
        path.exists(),
        "a named path must stay valid after the stream"
    );
}

fn two_stream_job(stdout: SharedBuffer, stderr: SharedBuffer) -> JobState {
    JobState {
        stderr,
        ..plain_job(stdout)
    }
}

#[test]
fn failed_streams_surface_numbered_diagnostics_evicted_from_the_tail() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("replay.log");
    let stdout = SharedBuffer::with_spill(path.clone());
    let mut log =
        b"PASS error_handler\n0 failed\nFAIL sample 347 expected 1250, got None\n".to_vec();
    log.extend_from_slice("FAIL sample 498 错误\n".as_bytes());
    log.extend(
        "PASS verified sample\n"
            .repeat(JOB_BUFFER_BYTES / 12)
            .bytes(),
    );
    log.extend_from_slice(b"FAIL sample 899 (already in tail)\n");
    for piece in log.chunks(31) {
        stdout.push(piece);
    }
    stdout.finish_stream(None);
    let mut job = plain_job(stdout);
    job.status = JobStatus::Failed;
    job.exit_code = Some(1);
    let out = job_output("job_replay", &job, INLINE_STREAM_CHARS);
    let text = out.content.text();
    assert!(text.contains("[earlier stdout diagnostic lines]\n3 | FAIL sample 347 expected 1250, got None\n4 | FAIL sample 498 错误\n"));
    assert_eq!(text.matches("FAIL sample 899").count(), 1);
    assert!(text.chars().count() <= crate::runtime::tool_result::TOOL_OUTPUT_BUDGET);
    let details = out.details.unwrap();
    let stream = &details["stdout"];
    assert!(stream["omitted_bytes"].as_u64().unwrap() > 0);
    assert_eq!(std::fs::read(path).unwrap(), log);
    assert!(!stream["text"].as_str().unwrap().contains("347"));
    assert!(
        crate::tool::details::compact_details(&details)["stdout"]["diagnostic_lines"]
            .as_str()
            .unwrap()
            .contains("FAIL sample 347")
    );

    for status in [
        JobStatus::Completed,
        JobStatus::Cancelled,
        JobStatus::Running,
        JobStatus::TimedOut,
    ] {
        job.status = status;
        assert!(
            !job_output("job_replay", &job, INLINE_STREAM_CHARS)
                .content
                .text()
                .contains("earlier stdout diagnostic")
        );
    }
}

#[test]
fn diagnostic_capture_bounds_long_lines_and_leaves_cursor_pages_byte_exact() {
    let buffer = SharedBuffer::default();
    let mut bytes = b"error[E0308]: expected number ".to_vec();
    bytes.extend(vec![b'x'; JOB_BUFFER_BYTES * 2]);
    buffer.push(&bytes);
    buffer.finish_stream(None);
    let snap = buffer.snapshot(INLINE_STREAM_CHARS, true);
    assert!(snap.diagnostic_lines.starts_with("1 | error[E0308]"));
    assert!(snap.diagnostic_lines.ends_with("…\n"));
    assert!(snap.diagnostic_lines.len() < 300);
    assert!(snap.text.len() + snap.diagnostic_lines.chars().count() <= INLINE_STREAM_CHARS);
    let page = buffer
        .page(
            super::super::JobStream::Stderr,
            Some(snap.inline_omitted_bytes as u64),
            128,
        )
        .unwrap();
    assert_eq!(page.text, "x".repeat(128));
}

#[test]
fn a_diagnostic_displaced_from_the_tail_still_appears_once() {
    for failure in ["FAIL two", "FAIL two: expected 1"] {
        let buffer = SharedBuffer::default();
        buffer.push(b"FAIL first\n");
        buffer.push(&[b'x'; 200]);
        buffer.push(format!("\n{failure}\n").as_bytes());
        buffer.push(&vec![b'.'; 159 - failure.len()]);
        // The plain tail starts exactly at the second failure. Showing the
        // first diagnostic shifts either part or all of that line out.
        let stream = buffer.snapshot(160, true);
        assert!(stream.diagnostic_lines.contains("1 | FAIL first"));
        assert!(
            stream
                .diagnostic_lines
                .contains(&format!("3 | {failure}\n"))
        );
        assert!(!stream.text.contains("FAIL two"));
        assert!(stream.text.len() + stream.diagnostic_lines.len() <= 160);
    }
}

fn plain_job(stdout: SharedBuffer) -> JobState {
    JobState {
        verification: false,
        tree_before: None,
        kind: JobKind::Foreground,
        command: "cargo test".to_string(),
        cwd: ".".to_string(),
        started_at: Instant::now(),
        finished_at: None,
        status: JobStatus::Completed,
        exit_code: Some(0),
        sandboxed: true,
        network: false,
        stdout,
        stderr: SharedBuffer::default(),
        child: None,
        input: None,
        input_error: None,
        job_guard: None,
    }
}

/// A child that finishes spawning after `shutdown` swept the store must not
/// outlive it: the store is closed, so the insert kills the child the way the
/// sweep would have and records it as cancelled. An open store, by contrast,
/// keeps a running insert running.
#[cfg(unix)]
#[tokio::test]
async fn insert_after_shutdown_kills_the_late_child() {
    let spawn_sleep = || {
        tokio::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    let running = |child: tokio::process::Child| JobState {
        verification: false,
        tree_before: None,
        kind: JobKind::Background,
        status: JobStatus::Running,
        exit_code: None,
        child: Some(child),
        input: None,
        input_error: None,
        ..plain_job(SharedBuffer::default())
    };

    let closed = JobStore::default();
    closed.shutdown();
    let id = closed.reserve_id();
    closed.insert_with_id(&id, running(spawn_sleep()));
    let state = closed.get(&id, "job").unwrap();
    let (status, mut child) = {
        let mut state = state.lock().unwrap();
        (state.status, state.child.take().unwrap())
    };
    assert_eq!(status, JobStatus::Cancelled);
    let exit = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await;
    assert!(
        exit.is_ok(),
        "the late child must have been killed, not left to run"
    );

    let open = JobStore::default();
    let id = open.reserve_id();
    open.insert_with_id(&id, running(spawn_sleep()));
    let state = open.get(&id, "job").unwrap();
    let status = state.lock().unwrap().status;
    assert_eq!(
        status,
        JobStatus::Running,
        "control: an open store keeps the child"
    );
    open.shutdown();
}

#[cfg(unix)]
#[tokio::test]
async fn completed_background_leader_cannot_leave_a_writer_during_checkpoint_capture() {
    let workspace = tempfile::tempdir().unwrap();
    let child = tokio::process::Command::new("sh")
        .args(["-c", "(touch ready; while [ ! -f release ]; do sleep 0.01; done; echo late > late) & while [ ! -f ready ]; do sleep 0.01; done"])
        .current_dir(workspace.path())
        .process_group(0)
        .kill_on_drop(true)
        .spawn().unwrap();
    let jobs = JobStore::default();
    let id = jobs.reserve_id();
    jobs.insert_with_id(
        &id,
        JobState {
            verification: false,
            tree_before: None,
            kind: JobKind::Background,
            status: JobStatus::Running,
            exit_code: None,
            child: Some(child),
            input: None,
            input_error: None,
            ..plain_job(SharedBuffer::default())
        },
    );
    let capture = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Ok(guard) = jobs.idle_workspace().await {
                break guard;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(workspace.path().join("ready").exists());
    assert_eq!(
        jobs.get(&id, "job").unwrap().lock().unwrap().status,
        JobStatus::Completed
    );
    std::fs::write(workspace.path().join("release"), "capture started").unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(
        !workspace.path().join("late").exists(),
        "a completed job's descendant wrote during checkpoint capture"
    );
    drop(capture);
}

#[test]
fn truncation_note_names_the_spill_file() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("job_9.stdout.log");
    let stdout = SharedBuffer::with_spill(path.clone());
    stdout.push(&vec![b'x'; SPILL_THRESHOLD_BYTES + 5]);
    let job = plain_job(stdout);

    let text = shell_text_output("job_9", &job, SPILL_THRESHOLD_BYTES);
    assert!(
        text.contains(&path.display().to_string()),
        "note must carry the absolute spill path: {text}"
    );
    assert!(
        !text.contains("job action=tail"),
        "the file pointer supersedes the tail hint: {text}"
    );
    assert!(
        job_text_snapshot("job_9", &job, SPILL_THRESHOLD_BYTES)
            .contains(&path.display().to_string())
    );
    let details = job_details("job_9", &job);
    assert_eq!(
        details["stdout"]["spill"]["path"].as_str(),
        Some(path.display().to_string().as_str())
    );
    assert!(details["stderr"]["spill"]["path"].is_null());
}

/// Two streams that each fit the budget can still overflow it together, and
/// that overflow used to be reported by nobody.
///
/// `seq 1 1500; seq 1 1500 >&2` is the shape: 6,393 characters per stream,
/// neither over the 12,000-char budget, ~12.8k rendered into one result,
/// ~4.8k characters elided out of the middle by the runtime — with no note,
/// no spill file, and not even the `job action=tail` fallback. Judging the
/// streams one at a time cannot see it; the note is keyed to the rendered
/// total instead.
#[test]
fn two_streams_that_each_fit_the_budget_still_report_their_joint_loss() {
    let stdout = SharedBuffer::default();
    let stderr = SharedBuffer::default();
    stdout.push(&vec![b'o'; 6_393]);
    stderr.push(&vec![b'e'; 6_393]);
    let mut job = plain_job(stdout);
    job.stderr = stderr;

    let budget = crate::runtime::tool_result::TOOL_OUTPUT_BUDGET;
    assert!(
        job.stdout.text().chars().count() < budget && job.stderr.text().chars().count() < budget,
        "precondition: neither stream alone exceeds what a result retains"
    );
    assert_eq!(job.stdout.omitted_len(), 0, "precondition: ring intact");

    let text = shell_text_output("job_7", &job, 20_000);
    assert!(
        text.chars().count() <= budget,
        "the shared window must keep the combined result within budget"
    );
    assert!(
        text.contains("job action=tail job_id=job_7"),
        "a joint overflow with no spill file must still point somewhere: {text}"
    );
}

#[test]
fn silent_tail_cut_now_carries_a_truncation_note() {
    // 20k–128k bytes: the ring drops nothing (omitted == 0) but
    // `tail_chars` cuts — this range previously truncated with NO note.
    let stdout = SharedBuffer::default();
    stdout.push(&vec![b'y'; 30_000]);
    let job = plain_job(stdout);
    assert_eq!(job.stdout.omitted_len(), 0, "precondition: ring intact");

    let text = shell_text_output("job_3", &job, 20_000);
    assert!(
        text.contains("job action=tail job_id=job_3"),
        "cut without a spill file must fall back to the tail hint: {text}"
    );
}

#[test]
fn wrapped_check_output_prompts_for_the_missing_exit_status() {
    let mut job = finished_job(JobStatus::Completed, true, "");
    job.command = "npm test; echo \"EXIT=$?\"".into();
    let output = shell_text_output("job_1", &job, 4096);
    assert!(output.contains("run \"npm test\" as a standalone command"));
    assert_eq!(job_details("job_1", &job)["exit_code"], 0);
}

fn finished_job(status: JobStatus, sandboxed: bool, stderr_text: &str) -> JobState {
    let stderr = SharedBuffer::default();
    stderr.push(stderr_text.as_bytes());
    JobState {
        verification: false,
        tree_before: None,
        kind: JobKind::Foreground,
        command: "printf x > /outside/f".to_string(),
        cwd: ".".to_string(),
        started_at: Instant::now(),
        finished_at: None,
        status,
        exit_code: Some(if status == JobStatus::Completed { 0 } else { 1 }),
        sandboxed,
        network: false,
        stdout: SharedBuffer::default(),
        stderr,
        child: None,
        input: None,
        input_error: None,
        job_guard: None,
    }
}

/// The denial note reaches the model through BOTH renderings — the
/// foreground result and the job status/tail snapshot — and only when the
/// failure was a sandboxed run whose stderr carries a denial signature.
/// The exact constant matters: the runtime classifies boundary denials by
/// finding it in the content.
#[test]
fn denial_note_lands_in_shell_output_and_job_snapshot_only_when_it_applies() {
    let denied = finished_job(JobStatus::Failed, true, "sh: Operation not permitted");
    assert!(shell_text_output("job_1", &denied, 4096).contains(crate::sandbox::WRITE_DENIAL_NOTE));
    assert!(job_text_snapshot("job_1", &denied, 4096).contains(crate::sandbox::WRITE_DENIAL_NOTE));

    // Same failure without the sandbox: a plain permission problem — the
    // granted-roots fence was not involved, so no note.
    let bare = finished_job(JobStatus::Failed, false, "sh: Operation not permitted");
    assert!(!shell_text_output("job_2", &bare, 4096).contains(crate::sandbox::WRITE_DENIAL_NOTE));

    // Sandboxed failure with an unrelated stderr: no note.
    let unrelated = finished_job(JobStatus::Failed, true, "error: expected `;`");
    assert!(
        !shell_text_output("job_3", &unrelated, 4096).contains(crate::sandbox::WRITE_DENIAL_NOTE)
    );

    // Success never carries the note, whatever stderr says.
    let ok = finished_job(
        JobStatus::Completed,
        true,
        "warning: Operation not permitted",
    );
    assert!(!shell_text_output("job_4", &ok, 4096).contains(crate::sandbox::WRITE_DENIAL_NOTE));
}

/// The misdirection-chain regression: a no-network run's failure must get
/// the NETWORK note, never the write note — even when EPERM noise is also
/// present. Both stderr shapes below were captured under the real Seatbelt
/// profile: git under the sandbox always carries xcrun's "Operation not
/// permitted" cache-write warnings next to its real DNS error, and a port
/// bind fails as a bare PermissionError with "bind" only in the traceback.
/// Before this note existed, both matched the write signature and the
/// model was told to request_write_root — exactly wrong.
#[test]
fn offline_network_failures_get_the_network_note_not_the_write_note() {
    let git_offline = finished_job(
        JobStatus::Failed,
        true,
        "git: error: couldn't create cache file '/tmp/xcrun_db-x' (errno=Operation not \
             permitted)\nfatal: unable to access 'https://github.com/x/y.git/': Could not \
             resolve host: github.com",
    );
    let rendered = shell_text_output("job_5", &git_offline, 8192);
    assert!(
        rendered.contains(crate::sandbox::NETWORK_DENIAL_NOTE),
        "offline DNS failure must get the network note: {rendered}"
    );
    assert!(
        !rendered.contains(crate::sandbox::WRITE_DENIAL_NOTE),
        "the xcrun EPERM noise must not misdirect to request_write_root: {rendered}"
    );

    let bind_offline = finished_job(
        JobStatus::Failed,
        true,
        "    import socket; s=socket.socket(); s.bind((\"127.0.0.1\", 0))\nPermissionError: \
             [Errno 1] Operation not permitted",
    );
    let rendered = shell_text_output("job_6", &bind_offline, 8192);
    assert!(
        rendered.contains(crate::sandbox::NETWORK_DENIAL_NOTE),
        "a socket EPERM in a no-network run is the network fence: {rendered}"
    );
    assert!(!rendered.contains(crate::sandbox::WRITE_DENIAL_NOTE));

    // Both renderings agree, same as the write note.
    assert!(
        job_text_snapshot("job_6", &bind_offline, 8192)
            .contains(crate::sandbox::NETWORK_DENIAL_NOTE)
    );
}

/// A run that HAD the network grant never gets the network note: its
/// EPERM can only be the write fence (or a real remote-side problem), so
/// the write signature keeps judging it — and a write denial in a plain
/// offline run (no network words in stderr) keeps its note unchanged.
#[test]
fn granted_runs_and_plain_write_denials_keep_the_write_note() {
    let mut granted = finished_job(
        JobStatus::Failed,
        true,
        "PermissionError: [Errno 1] Operation not permitted while calling bind",
    );
    granted.network = true;
    let rendered = shell_text_output("job_7", &granted, 8192);
    assert!(
        !rendered.contains(crate::sandbox::NETWORK_DENIAL_NOTE),
        "a granted run must not be told it lacks the grant: {rendered}"
    );
    assert!(
        rendered.contains(crate::sandbox::WRITE_DENIAL_NOTE),
        "EPERM under a granted run falls through to the write check: {rendered}"
    );

    // The pre-existing shape: offline run, write EPERM, no network words.
    let write_denied = finished_job(
        JobStatus::Failed,
        true,
        "mkdir: /etc/x: Operation not permitted",
    );
    let rendered = shell_text_output("job_8", &write_denied, 8192);
    assert!(rendered.contains(crate::sandbox::WRITE_DENIAL_NOTE));
    assert!(!rendered.contains(crate::sandbox::NETWORK_DENIAL_NOTE));
}

/// `as_str` hand-spells what `#[serde(rename_all = "snake_case")]` derives;
/// the two are the same word on the wire and in the model-facing text, so pin
/// them together rather than trusting the duplication to stay in step.
#[test]
fn job_status_as_str_is_its_serde_spelling() {
    for status in [
        JobStatus::Running,
        JobStatus::Completed,
        JobStatus::Failed,
        JobStatus::TimedOut,
        JobStatus::Cancelled,
    ] {
        assert_eq!(
            serde_json::to_value(status).unwrap(),
            serde_json::Value::String(status.as_str().to_string()),
            "{status:?}"
        );
    }
}

/// Credentials are the one denial class judged with AND without the sandbox:
/// `mode = "off"` runs bare, and a failing push there needs the same diagnosis
/// as a sandboxed one. The neighbouring promise is pinned too — an unsandboxed
/// `Operation not permitted` is an ordinary permission error and must stay
/// silent, or every bare-mode EPERM would be read as a boundary denial.
#[test]
fn credential_denial_is_noted_with_or_without_a_sandbox() {
    const SSH_FAILURE: &str = "git@github.com: Permission denied (publickey).\nfatal: Could not read from remote repository.";
    let sandboxed = finished_job(JobStatus::Failed, true, SSH_FAILURE);
    assert!(
        shell_text_output("job_1", &sandboxed, 4096)
            .contains(crate::sandbox::CREDENTIAL_DENIAL_NOTE)
    );
    let bare = finished_job(JobStatus::Failed, false, SSH_FAILURE);
    assert!(
        shell_text_output("job_2", &bare, 4096).contains(crate::sandbox::CREDENTIAL_DENIAL_NOTE),
        "an unsandboxed credential failure needs the note as much as a sandboxed one"
    );

    let bare_eperm = finished_job(JobStatus::Failed, false, "sh: Operation not permitted");
    let text = shell_text_output("job_3", &bare_eperm, 4096);
    assert!(
        !text.contains(crate::sandbox::CREDENTIAL_DENIAL_NOTE)
            && !text.contains(crate::sandbox::WRITE_DENIAL_NOTE),
        "an unsandboxed permission error is neither note: {text}"
    );
}

#[tokio::test]
async fn checkpoint_capture_excludes_new_spawns_and_running_jobs() {
    let jobs = JobStore::default();
    let capture = jobs.idle_workspace().await.unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), jobs.begin_spawn())
            .await
            .is_err()
    );
    drop(capture);
    let spawning = jobs.begin_spawn().await.unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), jobs.idle_workspace())
            .await
            .is_err()
    );
    let id = jobs.reserve_id();
    jobs.insert_with_id(
        &id,
        JobState {
            status: JobStatus::Running,
            ..plain_job(SharedBuffer::default())
        },
    );
    drop(spawning);
    assert!(jobs.idle_workspace().await.is_err());
    jobs.get(&id, "job").unwrap().lock().unwrap().status = JobStatus::Completed;
    assert!(jobs.idle_workspace().await.is_ok());
}

#[cfg(unix)]
#[tokio::test]
async fn completed_turn_skips_its_checkpoint_while_a_background_job_is_running() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("file.txt");
    std::fs::write(&file, "current").unwrap();
    let store = crate::checkpoint::CheckpointStore::new(workspace.path()).unwrap();
    let jobs = JobStore::default();
    let child = tokio::process::Command::new("sleep")
        .arg("30")
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let job_id = jobs.reserve_id();
    jobs.insert_with_id(
        &job_id,
        JobState {
            verification: false,
            tree_before: None,
            kind: JobKind::Background,
            status: JobStatus::Running,
            child: Some(child),
            input: None,
            input_error: None,
            ..plain_job(SharedBuffer::default())
        },
    );
    let runtime = crate::AgentRuntime::new(
        crate::echo_client::EchoClient::new(crate::i18n::SharedLang::default()),
        crate::ToolRegistry::default(),
    )
    .with_job_store(jobs.clone())
    .with_checkpoints(workspace.path(), &mut Vec::new());
    let mut turn = runtime.submit_user("first turn").await;
    let mut warned = false;
    while let Some(event) = turn.recv().await {
        if let crate::RuntimeEvent::Warning { message } = event {
            warned |= message.contains("a job is still running");
        }
    }
    assert!(warned);
    assert!(store.list().unwrap().is_empty());
    cancel_job(&jobs.get(&job_id, "job").unwrap(), "job")
        .await
        .unwrap();
    let mut turn = runtime.submit_user("second turn").await;
    while turn.recv().await.is_some() {}
    let points = store.list().unwrap();
    assert_eq!(points.len(), 1);
    let copy = store.copy_to_tempdir(&points[0]).unwrap();
    assert_eq!(
        std::fs::read(copy.path().join("file.txt")).unwrap(),
        b"current"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn closing_input_cancels_backpressure_and_a_waiting_writer() {
    let mut child = tokio::process::Command::new("sleep")
        .arg("30")
        .stdin(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let input = JobInput::new(child.stdin.take().unwrap());
    let first_input = input.clone();
    let first = tokio::spawn(async move {
        first_input
            .send(
                &vec![b'x'; 1024 * 1024],
                false,
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    let second_input = input.clone();
    let second = tokio::spawn(async move {
        second_input
            .send(
                b"second",
                false,
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    input.close();
    let both = tokio::time::timeout(std::time::Duration::from_millis(500), async {
        (first.await.unwrap(), second.await.unwrap())
    })
    .await
    .expect("closing stdin must interrupt both blocked writers");
    assert!(both.0.is_err() && both.1.is_err());
    assert!(!input.is_open());
    assert!(input.stream.lock().await.is_none());
    child.kill().await.unwrap();
}

#[test]
fn execution_snapshot_keeps_terminal_time_and_capture_facts() {
    let stdout = SharedBuffer::default();
    stdout.push(b"output");
    stdout.finish_stream(None);
    let mut job = plain_job(stdout);
    let now = Instant::now();
    job.started_at = now - std::time::Duration::from_secs(2);
    job.finished_at = Some(now - std::time::Duration::from_secs(1));
    let snapshot = ExecutionSnapshot::capture("job_test", &job, 3);
    assert_eq!(snapshot.duration_ms, 1000);
    assert_eq!(snapshot.stdout.text, "put");
    assert_eq!(snapshot.stdout.total_bytes, 6);
    assert!(snapshot.stdout.inline_truncated);
    assert!(snapshot.stdout.capture_complete);
    let output = job_output("job_test", &job, 3);
    let details = output.details.unwrap();
    assert_eq!(details["duration_ms"], 1000);
    assert_eq!(details["stdout"]["text"], "put");
    assert!(output.content.text().contains("put"));
}

#[cfg(unix)]
#[tokio::test]
async fn cancelled_input_never_writes_and_closes_the_pipe() {
    let mut child = tokio::process::Command::new("cat")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let input = JobInput::new(child.stdin.take().unwrap());
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    assert!(
        input
            .send(b"must not arrive", false, &cancel)
            .await
            .is_err()
    );
    let output = tokio::time::timeout(std::time::Duration::from_secs(1), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(output.stdout.is_empty());
    assert!(!input.is_open());
}
