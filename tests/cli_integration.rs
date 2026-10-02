//! End-to-end tests that run the actual compiled `cm` binary as a
//! subprocess (via `assert_cmd`) against a local loopback mock server (see
//! tests/support/mod.rs) - never a real network call, and definitely never
//! chatgpt.com. This is what exercises `main.rs`/`cli::run`'s process-level
//! behavior (argv parsing, exit codes, stdout/stderr, state-file
//! persistence) that the in-crate unit tests in src/cli.rs can't reach
//! without actually spawning the binary.

mod support;

use assert_cmd::Command;
use predicates::prelude::*;
use support::{
    json_response, request_body, spawn_mock_server, spawn_mock_server_multi,
    spawn_trickling_sse_server,
};

fn cm_cmd(state_dir: &std::path::Path, base_url: &str) -> Command {
    let mut cmd = Command::cargo_bin("cm").unwrap();
    cmd.env("CM_STATE_DIR", state_dir)
        .env("CM_BASE_URL", base_url)
        .env("CM_MODEL", "auto")
        .env("CM_THREAD", "default")
        .env("CM_STREAM", "true")
        .timeout(std::time::Duration::from_secs(15))
        // Never let a real .env (this crate ships an example one) or a real
        // MIRROR_API_KEY/OPENAI_API_KEY etc. leak into these tests.
        .env_remove("CM_API_KEY")
        .env_remove("MIRROR_API_KEY")
        .env_remove("MIRROR_API_KEYS")
        .env_remove("OPENAI_API_KEY")
        .current_dir(state_dir);
    cmd
}

#[test]
fn sends_a_message_and_prints_the_reply_non_streaming() {
    let dir = tempfile::tempdir().unwrap();
    let port = spawn_mock_server(|req| {
        let body = request_body(&req);
        assert_eq!(body["messages"][0]["content"], "hello there");
        json_response(r#"{"choices":[{"message":{"content":"hi back"}}]}"#)
    });
    cm_cmd(dir.path(), &format!("http://127.0.0.1:{port}"))
        .args(["--no-stream", "hello", "there"])
        .assert()
        .success()
        .stdout(predicate::str::contains("hi back"));
}

#[test]
fn reads_the_message_from_stdin_when_no_argv_message_is_given() {
    let dir = tempfile::tempdir().unwrap();
    let port = spawn_mock_server(|req| {
        let body = request_body(&req);
        assert_eq!(body["messages"][0]["content"], "piped message");
        json_response(r#"{"choices":[{"message":{"content":"ack"}}]}"#)
    });
    cm_cmd(dir.path(), &format!("http://127.0.0.1:{port}"))
        .arg("--no-stream")
        .write_stdin("piped message\n")
        .assert()
        .success()
        .stdout(predicate::str::contains("ack"));
}

#[test]
fn errors_with_no_message_and_empty_stdin() {
    let dir = tempfile::tempdir().unwrap();
    cm_cmd(dir.path(), "http://127.0.0.1:1")
        .write_stdin("")
        .assert()
        .failure()
        .stderr(predicate::str::contains("empty message"));
}

#[test]
fn errors_when_stdin_is_unreadable() {
    // Redirecting stdin to an open directory fd makes read_to_string() fail
    // with a genuine I/O error (EISDIR on Linux) instead of returning Ok(0)
    // the way a closed pipe/EOF would - this is the only practical way to
    // force cli::resolve_message's stdin-read error branch end-to-end,
    // since a real terminal or a piped EOF can't produce an Err here.
    // assert_cmd's own stdin helpers (write_stdin/pipe_stdin) both read the
    // content into a buffer up front rather than attaching a raw fd, so a
    // plain std::process::Command against the same compiled binary is used
    // here instead, via the CARGO_BIN_EXE_cm env var cargo test provides.
    let dir = tempfile::tempdir().unwrap();
    let stdin_dir = std::fs::File::open(dir.path()).unwrap();
    let bin = env!("CARGO_BIN_EXE_cm");
    let output = std::process::Command::new(bin)
        .env("CM_STATE_DIR", dir.path())
        .env("CM_BASE_URL", "http://127.0.0.1:1")
        .env("CM_MODEL", "auto")
        .env("CM_THREAD", "default")
        .env_remove("CM_API_KEY")
        .env_remove("MIRROR_API_KEY")
        .env_remove("MIRROR_API_KEYS")
        .env_remove("OPENAI_API_KEY")
        .current_dir(dir.path())
        .stdin(std::process::Stdio::from(stdin_dir))
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("reading stdin"));
}

#[test]
fn persists_and_reuses_the_conversation_id_across_two_calls() {
    let dir = tempfile::tempdir().unwrap();
    let port1 = spawn_mock_server(|req| {
        let body = request_body(&req);
        assert!(body["metadata"].get("conversation_id").is_none());
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nx-mirror-conversation-id: conv-1\r\ncontent-length: {}\r\n\r\n{}",
            r#"{"choices":[{"message":{"content":"first"}}]}"#.len(),
            r#"{"choices":[{"message":{"content":"first"}}]}"#
        )
        .into_bytes()
    });
    cm_cmd(dir.path(), &format!("http://127.0.0.1:{port1}"))
        .args(["--no-stream", "first message"])
        .assert()
        .success();

    let port2 = spawn_mock_server(|req| {
        let body = request_body(&req);
        assert_eq!(body["metadata"]["conversation_id"], "conv-1");
        json_response(r#"{"choices":[{"message":{"content":"second"}}]}"#)
    });
    cm_cmd(dir.path(), &format!("http://127.0.0.1:{port2}"))
        .args(["--no-stream", "second message"])
        .assert()
        .success()
        .stdout(predicate::str::contains("second"));
}

#[test]
fn dash_n_starts_a_fresh_thread_even_with_a_stored_conversation_id() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("state.json"),
        r#"{"threads":{"default":{"conversation_id":"old-conv"}}}"#,
    )
    .unwrap();
    let port = spawn_mock_server(|req| {
        let body = request_body(&req);
        assert!(body["metadata"].get("conversation_id").is_none());
        json_response(r#"{"choices":[{"message":{"content":"fresh"}}]}"#)
    });
    cm_cmd(dir.path(), &format!("http://127.0.0.1:{port}"))
        .args(["-n", "--no-stream", "hi"])
        .assert()
        .success();
}

#[test]
fn dash_t_uses_a_named_thread_independent_of_default() {
    let dir = tempfile::tempdir().unwrap();
    let port = spawn_mock_server(|_req| {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nx-mirror-conversation-id: work-conv\r\ncontent-length: {}\r\n\r\n{}",
            r#"{"choices":[{"message":{"content":"ok"}}]}"#.len(),
            r#"{"choices":[{"message":{"content":"ok"}}]}"#
        )
        .into_bytes()
    });
    cm_cmd(dir.path(), &format!("http://127.0.0.1:{port}"))
        .args(["-t", "work", "--no-stream", "hi"])
        .assert()
        .success();
    let state = std::fs::read_to_string(dir.path().join("state.json")).unwrap();
    assert!(state.contains("\"work\""));
    assert!(state.contains("work-conv"));
}

#[test]
fn dash_m_overrides_the_configured_model() {
    let dir = tempfile::tempdir().unwrap();
    let port = spawn_mock_server(|req| {
        let body = request_body(&req);
        assert_eq!(body["model"], "gpt-special");
        json_response(r#"{"choices":[{"message":{"content":"ok"}}]}"#)
    });
    cm_cmd(dir.path(), &format!("http://127.0.0.1:{port}"))
        .args(["-m", "gpt-special", "--no-stream", "hi"])
        .assert()
        .success();
}

#[test]
fn dash_s_seeds_a_new_thread_but_is_not_resent_on_a_continuation() {
    let dir = tempfile::tempdir().unwrap();
    let port1 = spawn_mock_server(|req| {
        let body = request_body(&req);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][0]["content"], "be terse");
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nx-mirror-conversation-id: c1\r\ncontent-length: {}\r\n\r\n{}",
            r#"{"choices":[{"message":{"content":"ok"}}]}"#.len(),
            r#"{"choices":[{"message":{"content":"ok"}}]}"#
        )
        .into_bytes()
    });
    cm_cmd(dir.path(), &format!("http://127.0.0.1:{port1}"))
        .args(["-s", "be terse", "--no-stream", "hi"])
        .assert()
        .success();

    let port2 = spawn_mock_server(|req| {
        let body = request_body(&req);
        assert_eq!(body["messages"][0]["role"], "user");
        json_response(r#"{"choices":[{"message":{"content":"ok"}}]}"#)
    });
    cm_cmd(dir.path(), &format!("http://127.0.0.1:{port2}"))
        .args(["--no-stream", "again"])
        .assert()
        .success();
}

#[test]
fn show_id_prints_the_thread_and_conversation_id_to_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let port = spawn_mock_server(|_req| {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nx-mirror-conversation-id: shown-conv\r\ncontent-length: {}\r\n\r\n{}",
            r#"{"choices":[{"message":{"content":"ok"}}]}"#.len(),
            r#"{"choices":[{"message":{"content":"ok"}}]}"#
        )
        .into_bytes()
    });
    cm_cmd(dir.path(), &format!("http://127.0.0.1:{port}"))
        .args(["--show-id", "--no-stream", "hi"])
        .assert()
        .success()
        .stderr(predicate::str::contains("default").and(predicate::str::contains("shown-conv")));
}

#[test]
fn reset_clears_a_thread_without_sending_anything() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("state.json"),
        r#"{"threads":{"default":{"conversation_id":"old"}}}"#,
    )
    .unwrap();
    cm_cmd(dir.path(), "http://127.0.0.1:1")
        .arg("--reset")
        .assert()
        .success()
        .stderr(predicate::str::contains("cleared"));
    let state = std::fs::read_to_string(dir.path().join("state.json")).unwrap();
    assert!(!state.contains("old"));
}

#[test]
fn list_threads_reports_none_when_empty_and_lists_saved_ones() {
    let dir = tempfile::tempdir().unwrap();
    cm_cmd(dir.path(), "http://127.0.0.1:1")
        .arg("--list-threads")
        .assert()
        .success()
        .stderr(predicate::str::contains("no threads yet"));

    std::fs::write(
        dir.path().join("state.json"),
        r#"{"threads":{"default":{"conversation_id":"conv-x"}}}"#,
    )
    .unwrap();
    cm_cmd(dir.path(), "http://127.0.0.1:1")
        .arg("--list-threads")
        .assert()
        .success()
        .stdout(predicate::str::contains("default").and(predicate::str::contains("conv-x")));
}

#[test]
fn attaches_a_file_by_extension_and_by_magic_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let disguised = dir.path().join("disguised.jpg");
    std::fs::write(&disguised, b"not actually a jpeg").unwrap();
    let notes = dir.path().join("notes.txt");
    std::fs::write(&notes, b"hello").unwrap();

    let port = spawn_mock_server(move |req| {
        let body = request_body(&req);
        let parts = body["messages"][0]["content"].as_array().unwrap().clone();
        // text + (-f disguised.jpg as image_url) + (-F disguised.jpg as text/*) + (notes.txt as file)
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(parts[2]["type"], "file"); // -F sniffed it as text, not an image
        assert_eq!(parts[3]["type"], "file");
        json_response(r#"{"choices":[{"message":{"content":"ok"}}]}"#)
    });
    cm_cmd(dir.path(), &format!("http://127.0.0.1:{port}"))
        .args(["--no-stream", "-v"])
        .arg("-f")
        .arg(&disguised)
        .arg("-F")
        .arg(&disguised)
        .arg("-f")
        .arg(&notes)
        .arg("check these")
        .assert()
        .success()
        .stderr(
            predicate::str::contains("by extension")
                .and(predicate::str::contains("by magic bytes")),
        );
}

#[test]
fn a_file_only_attachment_needs_no_message_text() {
    let dir = tempfile::tempdir().unwrap();
    let notes = dir.path().join("notes.txt");
    std::fs::write(&notes, b"hello").unwrap();
    let port = spawn_mock_server(|req| {
        let body = request_body(&req);
        let parts = body["messages"][0]["content"].as_array().unwrap().clone();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["type"], "file");
        json_response(r#"{"choices":[{"message":{"content":"ok"}}]}"#)
    });
    cm_cmd(dir.path(), &format!("http://127.0.0.1:{port}"))
        .args(["--no-stream", "-f"])
        .arg(&notes)
        .assert()
        .success();
}

#[test]
fn a_nonexistent_attachment_path_fails_before_any_request_is_sent() {
    let dir = tempfile::tempdir().unwrap();
    cm_cmd(dir.path(), "http://127.0.0.1:1")
        .args(["--no-stream", "-f", "/definitely/missing/file.png", "hi"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("reading attachment"));
}

#[test]
fn a_non_success_upstream_status_surfaces_as_a_failure() {
    let dir = tempfile::tempdir().unwrap();
    let port = spawn_mock_server(|_req| {
        let body = r#"{"error":"nope"}"#;
        format!(
            "HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
            body.len(),
            body
        )
        .into_bytes()
    });
    cm_cmd(dir.path(), &format!("http://127.0.0.1:{port}"))
        .args(["--no-stream", "hi"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("500"));
}

#[test]
fn streaming_mode_prints_the_reassembled_reply() {
    let dir = tempfile::tempdir().unwrap();
    let port = spawn_mock_server(|_req| {
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"Hi\"},\"finish_reason\":null}]}\r\n\r\ndata: [DONE]\r\n\r\n";
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{}",
            sse.len(),
            sse
        )
        .into_bytes()
    });
    // No --no-stream here: exercises the default streaming path end to end.
    cm_cmd(dir.path(), &format!("http://127.0.0.1:{port}"))
        .args(["hi there"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Hi"));
}

/// CM-07: when cm's own consumer goes away mid-reply - `cm ... | head` -
/// cm must stop quietly. Rust's `println!` panics on a closed pipe, which
/// used to turn this ordinary pipeline into a crash after the reply had
/// already streamed correctly.
#[test]
fn a_consumer_that_closes_the_pipe_mid_reply_does_not_crash_cm() {
    let dir = tempfile::tempdir().unwrap();
    // A long reply delivered slowly, so the pipe is still open when cm
    // starts writing and is definitely closed by the time it writes the
    // later pieces.
    let pieces: Vec<String> = (0..8)
        .map(|i| format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"piece{i} \"}}}}]}}\n\n"))
        .chain(std::iter::once("data: [DONE]\n\n".to_string()))
        .collect();
    let port = spawn_trickling_sse_server(pieces);

    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_cm"))
        .arg("hi there")
        .env("CM_STATE_DIR", dir.path())
        .env("CM_BASE_URL", format!("http://127.0.0.1:{port}"))
        .env("CM_MODEL", "auto")
        .env("CM_THREAD", "default")
        .env("CM_STREAM", "true")
        .env_remove("CM_API_KEY")
        .env_remove("MIRROR_API_KEY")
        .env_remove("MIRROR_API_KEYS")
        .env_remove("OPENAI_API_KEY")
        .current_dir(dir.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    // Take a sip of the reply, then drop the read end so every later write
    // from cm gets EPIPE - the same thing `| head -c N` does.
    {
        use std::io::Read;
        let mut stdout = child.stdout.take().unwrap();
        let mut buf = [0u8; 1];
        let _ = stdout.read(&mut buf);
    }

    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("panicked"),
        "cm panicked when its consumer closed the pipe: {stderr}"
    );
    assert!(
        output.status.success(),
        "cm should exit cleanly when its consumer leaves, got {:?}: {stderr}",
        output.status
    );
}

/// A stream that stops without ever sending [DONE] has to fail rather than
/// hand back a partial reply as if it were the whole answer.
#[test]
fn a_truncated_stream_fails_instead_of_returning_a_partial_reply() {
    let dir = tempfile::tempdir().unwrap();
    let port = spawn_mock_server(|_req| {
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\r\n\r\n";
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{}",
            sse.len(),
            sse
        )
        .into_bytes()
    });
    cm_cmd(dir.path(), &format!("http://127.0.0.1:{port}"))
        .args(["hi there"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("before [DONE]"));
}

/// Mirror signals a mid-stream failure with an error envelope and *then*
/// still sends [DONE]; that must not read as a successful empty answer.
#[test]
fn a_mid_stream_error_envelope_fails_the_command() {
    let dir = tempfile::tempdir().unwrap();
    let port = spawn_mock_server(|_req| {
        let sse = "data: {\"error\":{\"type\":\"server_error\",\"code\":\"upstream_failure\",\"message\":\"Generation failed\"}}\r\n\r\ndata: [DONE]\r\n\r\n";
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{}",
            sse.len(),
            sse
        )
        .into_bytes()
    });
    cm_cmd(dir.path(), &format!("http://127.0.0.1:{port}"))
        .args(["hi there"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Generation failed"));
}

#[test]
fn exec_mode_runs_the_reply_as_a_shell_command() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("exec-marker.txt");
    let reply = format!("touch {}", marker.display());
    // -e on a brand-new thread sends a throwaway "Hello" priming turn
    // before the real one (see cli::run) - serve both. -v additionally
    // exercises the verbose priming-turn log and the "executing ... with
    // {shell}" verbose log (no --shell-output here); the priming response
    // carries a conversation id so the "existing_conversation_id = Some(id)"
    // arm after the priming turn is exercised too.
    let port = spawn_mock_server_multi(2, move |index, req| {
        let body = request_body(&req);
        if index == 0 {
            assert_eq!(body["messages"][0]["content"], "Hello");
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nx-mirror-conversation-id: primed-conv\r\ncontent-length: {}\r\n\r\n{}",
                r#"{"choices":[{"message":{"content":"ok"}}]}"#.len(),
                r#"{"choices":[{"message":{"content":"ok"}}]}"#
            )
            .into_bytes()
        } else {
            assert_eq!(body["metadata"]["conversation_id"], "primed-conv");
            json_response(&format!(
                r#"{{"choices":[{{"message":{{"content":"{reply}"}}}}]}}"#
            ))
        }
    });
    cm_cmd(dir.path(), &format!("http://127.0.0.1:{port}"))
        .env("SHELL", "/bin/sh")
        .args(["-e", "-v", "make a file"])
        .assert()
        .success()
        .stderr(
            predicate::str::contains("sending an initial \"Hello\" turn").and(
                predicate::str::contains("executing assistant response with"),
            ),
        );
    assert!(marker.exists());
}

#[test]
fn exec_mode_surfaces_a_shell_spawn_failure() {
    let dir = tempfile::tempdir().unwrap();
    // Continuing thread (state.json pre-seeded) so no priming turn is sent -
    // this test only cares about the real turn's shell-spawn failure.
    std::fs::write(
        dir.path().join("state.json"),
        r#"{"threads":{"default":{"conversation_id":"already-exists"}}}"#,
    )
    .unwrap();
    let port = spawn_mock_server(|_req| {
        json_response(r#"{"choices":[{"message":{"content":"echo hi"}}]}"#)
    });
    cm_cmd(dir.path(), &format!("http://127.0.0.1:{port}"))
        .env("SHELL", "/definitely/not/a/real/shell")
        .args(["-e", "say hi"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("executing shell command"));
}

#[test]
fn exec_mode_on_a_brand_new_thread_sends_a_priming_turn_first() {
    let dir = tempfile::tempdir().unwrap();
    let call_count = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let counted = call_count.clone();
    // Two requests come in on a brand-new -e thread: the silent "Hello"
    // priming turn, then the real one. A single-shot mock server can only
    // answer one, so this test only asserts on the priming turn's shape
    // and lets the second connection attempt fail - cm surfaces that as a
    // command failure, which is still enough to prove the priming turn
    // itself was sent correctly.
    let port = spawn_mock_server(move |req| {
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let body = request_body(&req);
        assert_eq!(body["messages"][0]["content"], "Hello");
        json_response(r#"{"choices":[{"message":{"content":"echo hi"}}]}"#)
    });
    cm_cmd(dir.path(), &format!("http://127.0.0.1:{port}"))
        .env("SHELL", "/bin/sh")
        .args(["-e", "say hi"])
        .assert()
        .failure();
    assert_eq!(call_count.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
fn shell_output_writes_the_reply_to_a_file_instead_of_executing_it() {
    let dir = tempfile::tempdir().unwrap();
    let out_path = dir.path().join("out.sh");
    // Same brand-new-thread priming turn as above. -v here exercises the
    // "-v with --shell-output" verbose branch (the sibling of the -e-alone
    // one exercised above).
    let port = spawn_mock_server_multi(2, |index, req| {
        let body = request_body(&req);
        if index == 0 {
            assert_eq!(body["messages"][0]["content"], "Hello");
            json_response(r#"{"choices":[{"message":{"content":"ok"}}]}"#)
        } else {
            json_response(r#"{"choices":[{"message":{"content":"echo hi"}}]}"#)
        }
    });
    cm_cmd(dir.path(), &format!("http://127.0.0.1:{port}"))
        .env("SHELL", "/bin/sh")
        .args(["-e", "-v", "--shell-output"])
        .arg(&out_path)
        .arg("say hi")
        .assert()
        .success()
        .stderr(predicate::str::contains(
            "preparing assistant response for the current Bash shell",
        ));
    assert_eq!(std::fs::read_to_string(&out_path).unwrap(), "echo hi");
}

#[test]
fn invalid_utf8_stdin_is_reported_without_a_request() {
    let dir = tempfile::tempdir().unwrap();
    cm_cmd(dir.path(), "http://127.0.0.1:1")
        .write_stdin(vec![0xff, 0xfe])
        .assert()
        .failure()
        .stderr(predicate::str::contains("reading stdin"));
}

#[test]
fn streaming_preserves_an_existing_trailing_newline() {
    let dir = tempfile::tempdir().unwrap();
    let port = spawn_mock_server(|_| {
        let body = "data:{\"choices\":[{\"delta\":{\"content\":\"hello\\n\"}}]}\n\ndata:[DONE]\n\n";
        format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{body}", body.len()).into_bytes()
    });
    cm_cmd(dir.path(), &format!("http://127.0.0.1:{port}"))
        .arg("hello")
        .assert()
        .success()
        .stdout("hello\n");
}

#[test]
fn list_threads_displays_an_unassigned_thread_as_new() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("state.json"), r#"{"threads":{"fresh":{}}}"#).unwrap();
    cm_cmd(dir.path(), "http://127.0.0.1:1")
        .arg("--list-threads")
        .assert()
        .success()
        .stdout("fresh\t(new)\n");
}

#[test]
fn exec_uses_the_default_shell_when_shell_is_unset() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("state.json"),
        r#"{"threads":{"default":{"conversation_id":"existing"}}}"#,
    )
    .unwrap();
    std::fs::write(dir.path().join("prompts.yaml"), "exec: 'Use {shell}'\n").unwrap();
    let port = spawn_mock_server(|req| {
        assert_eq!(
            request_body(&req)["messages"][0]["content"],
            "hello\n\nUse unknown"
        );
        json_response(r#"{"choices":[{"message":{"content":"printf shell-fallback"}}]}"#)
    });
    cm_cmd(dir.path(), &format!("http://127.0.0.1:{port}"))
        .env_remove("SHELL")
        .args(["-e", "hello"])
        .assert()
        .success()
        .stdout("shell-fallback");
}

#[test]
fn corrupt_state_stops_before_contacting_the_server() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("state.json"), "{invalid").unwrap();
    cm_cmd(dir.path(), "http://127.0.0.1:1")
        .arg("hello")
        .assert()
        .failure()
        .stderr(predicate::str::contains("parsing"));
}

#[test]
fn failed_shell_output_write_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("state.json"),
        r#"{"threads":{"default":{"conversation_id":"existing"}}}"#,
    )
    .unwrap();
    let port = spawn_mock_server(|_| {
        json_response(r#"{"choices":[{"message":{"content":"echo safe"}}]}"#)
    });
    cm_cmd(dir.path(), &format!("http://127.0.0.1:{port}"))
        .args(["-e", "--shell-output"])
        .arg(dir.path())
        .arg("hello")
        .assert()
        .failure();
    assert!(dir.path().is_dir());
}

#[cfg(unix)]
#[test]
fn terminal_stdin_with_no_message_exits_instead_of_waiting_for_input() {
    use std::os::fd::FromRawFd;
    let dir = tempfile::tempdir().unwrap();
    let (mut master, mut slave) = (-1, -1);
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        0
    );
    let _master = unsafe { std::fs::File::from_raw_fd(master) };
    let slave = unsafe { std::fs::File::from_raw_fd(slave) };
    let output = std::process::Command::new(assert_cmd::cargo::cargo_bin!("cm"))
        .current_dir(dir.path())
        .env("CM_STATE_DIR", dir.path())
        .stdin(slave)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("stdin is a terminal"));
}

/// Compiles tests/support/fake_flock.c (an LD_PRELOAD fault-injection shim,
/// see its own doc comment) into a fresh .so, returning its path. Returns
/// None if `cc` isn't available in this environment, so callers can skip
/// gracefully rather than failing the whole suite on an unusual toolchain.
#[cfg(target_os = "linux")]
fn compile_fault_shim(out_dir: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
    if std::process::Command::new("cc")
        .arg("--version")
        .output()
        .is_err()
    {
        return None;
    }
    let so_path = out_dir.join(name);
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let c_src = std::path::Path::new(manifest_dir).join("tests/support/fake_flock.c");
    let compile = std::process::Command::new("cc")
        .args(["-shared", "-fPIC", "-o"])
        .arg(&so_path)
        .arg(&c_src)
        .arg("-ldl")
        .output()
        .unwrap();
    assert!(
        compile.status.success(),
        "failed to compile LD_PRELOAD shim: {}",
        String::from_utf8_lossy(&compile.stderr)
    );
    Some(so_path)
}

#[cfg(target_os = "linux")]
#[test]
fn locking_the_thread_fails_when_flock_itself_fails() {
    // Forces fs2::lock_exclusive()'s error branch (state.rs's lock(), the
    // one call in the whole crate genuinely hard to fail deterministically
    // from userspace - fs2::try_lock_exclusive would just report "would
    // block" if another process held it, not a real flock() failure) via
    // an LD_PRELOAD shim (tests/support/fake_flock.c) that makes every
    // flock() syscall fail with ENOLCK.
    let out_dir = tempfile::tempdir().unwrap();
    let Some(so_path) = compile_fault_shim(out_dir.path(), "fake_flock.so") else {
        eprintln!("skipping: no `cc` available to build the LD_PRELOAD shim");
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_cm");
    let output = std::process::Command::new(bin)
        .env("CM_STATE_DIR", dir.path())
        .env("CM_BASE_URL", "http://127.0.0.1:1")
        .env("CM_MODEL", "auto")
        .env("CM_THREAD", "default")
        .env_remove("CM_API_KEY")
        .env_remove("MIRROR_API_KEY")
        .env_remove("MIRROR_API_KEYS")
        .env_remove("OPENAI_API_KEY")
        .env("LD_PRELOAD", &so_path)
        .env("CM_TEST_FAIL_FLOCK", "1")
        .current_dir(dir.path())
        .arg("hi there")
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("locking thread"),
        "expected a locking-thread failure, got: {stderr}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn reset_surfaces_an_fsync_failure_while_saving_state() {
    // Forces StateFile::save()'s tmp.as_file().sync_all() error branch via
    // the same LD_PRELOAD shim, making every fsync() syscall fail with
    // EIO. `--reset` is used because it calls state.save() directly with
    // no network round-trip needed, keeping this fully offline.
    let out_dir = tempfile::tempdir().unwrap();
    let Some(so_path) = compile_fault_shim(out_dir.path(), "fake_fsync.so") else {
        eprintln!("skipping: no `cc` available to build the LD_PRELOAD shim");
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_cm");
    let output = std::process::Command::new(bin)
        .env("CM_STATE_DIR", dir.path())
        .env("CM_BASE_URL", "http://127.0.0.1:1")
        .env("CM_MODEL", "auto")
        .env("CM_THREAD", "default")
        .env_remove("CM_API_KEY")
        .env_remove("MIRROR_API_KEY")
        .env_remove("MIRROR_API_KEYS")
        .env_remove("OPENAI_API_KEY")
        .env("LD_PRELOAD", &so_path)
        .env("CM_TEST_FAIL_FSYNC", "1")
        .current_dir(dir.path())
        .arg("--reset")
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("flushing temporary state file"),
        "expected an fsync failure, got: {stderr}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn config_loading_tolerates_a_current_exe_failure() {
    // Forces config.rs's load_dotenv_files()'s
    // `if let Ok(exe) = std::env::current_exe() && let Some(dir) = ...`
    // to take its implicit-else path: std::env::current_exe() on Linux is
    // exactly one readlink("/proc/self/exe", ...) call, which the shim
    // makes fail with EACCES. The whole step is a best-effort .env lookup
    // next to the binary and its failure is silently ignored either way,
    // so the only observable assertion is that cm still runs normally.
    let out_dir = tempfile::tempdir().unwrap();
    let Some(so_path) = compile_fault_shim(out_dir.path(), "fake_current_exe.so") else {
        eprintln!("skipping: no `cc` available to build the LD_PRELOAD shim");
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_cm");
    let output = std::process::Command::new(bin)
        .env("CM_STATE_DIR", dir.path())
        .env("CM_BASE_URL", "http://127.0.0.1:1")
        .env("CM_MODEL", "auto")
        .env("CM_THREAD", "default")
        .env_remove("CM_API_KEY")
        .env_remove("MIRROR_API_KEY")
        .env_remove("MIRROR_API_KEYS")
        .env_remove("OPENAI_API_KEY")
        .env("LD_PRELOAD", &so_path)
        .env("CM_TEST_FAIL_CURRENT_EXE", "1")
        .current_dir(dir.path())
        .arg("--reset")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "expected --reset to still succeed with current_exe() failing: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
