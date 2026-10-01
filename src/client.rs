use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use bytes::Bytes;
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::Value;
use std::io::Write;
use std::path::Path;

use crate::config::Config;

/// How an Attachment's mime type was determined - purely cosmetic (only
/// affects -v/--verbose output) except for the one thing the user actually
/// wants it for: it's what lets a mismatched extension (e.g. a shell script
/// saved as "innocuous.jpg") get attached AS the extension claims (Extension)
/// or as what its bytes actually are (Magic) - deliberately, on request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MimeSource {
    Extension,
    Magic,
}

/// A file to attach to the outgoing message, already read off disk and
/// ready to base64-encode. Built from -f/--file and -F/--filemagic paths in
/// main.rs.
#[derive(Debug)]
pub struct Attachment {
    pub file_name: String,
    pub mime_type: String,
    pub mime_source: MimeSource,
    pub data: Vec<u8>,
}

impl Attachment {
    /// Reads `path` and guesses its mime type from its file extension only -
    /// the same (naive) approach ChatGPT's own UI uses. This is -f/--file.
    pub fn read(path: &Path) -> Result<Self> {
        Self::read_with(path, MimeSource::Extension)
    }

    /// Reads `path` and determines its mime type from its actual content
    /// (magic bytes), ignoring whatever its extension claims - shelling out
    /// to the system `file` command, the standard UNIX way of doing this
    /// (backed by libmagic's magic-number database), rather than adding a
    /// magic-byte-sniffing dependency to reimplement it in Rust. This is
    /// -F/--filemagic; see guess_mime_type_magic below for the fallback
    /// when `file` isn't available.
    pub fn read_magic(path: &Path) -> Result<Self> {
        Self::read_with(path, MimeSource::Magic)
    }

    fn read_with(path: &Path, source: MimeSource) -> Result<Self> {
        let data = std::fs::read(path)
            .with_context(|| format!("reading attachment {}", path.display()))?;
        // Invariant: std::fs::read() above only succeeds when `path` names
        // an openable regular file, and every such path has a file_name()
        // - a path with none (it terminates in "..", ".", or is "/") can
        // only ever refer to a directory, which fs::read() always rejects
        // (EISDIR/ENOTDIR) before this line is reached. So there is no
        // real fallback value to invent here; .expect() documents that as
        // an enforced invariant instead of a silently-wrong "attachment"
        // placeholder that could otherwise mask a real bug.
        let file_name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .expect("a path that was just read as a regular file has a file_name()");
        let mime_type = match source {
            MimeSource::Extension => guess_mime_type(path),
            MimeSource::Magic => guess_mime_type_magic(path),
        };
        Ok(Attachment {
            file_name,
            mime_type,
            mime_source: source,
            data,
        })
    }

    /// `pub` (rather than private) so benches/attachment_benches.rs can
    /// measure it directly, same rationale as guess_mime_type[_magic] above.
    pub fn data_url(&self) -> String {
        let encoded = base64::engine::general_purpose::STANDARD.encode(&self.data);
        format!("data:{};base64,{}", self.mime_type, encoded)
    }
}

/// Determines a file's real mime type from its content (magic bytes) via
/// the system `file` command (`file --brief --mime-type <path>`), which on
/// every UNIX cm targets (macOS and Linux both ship it, backed by
/// libmagic's own magic-number database) sniffs the actual bytes rather
/// than trusting the name. This deliberately does NOT look at the
/// extension at all, so a mismatched one (renamed, disguised, or just
/// wrong) is attached as what it actually is - that's the whole point of
/// -F/--filemagic as distinct from -f/--file.
///
/// Falls back to the extension-based guess (guess_mime_type) if `file`
/// isn't installed or exits non-zero, so -F degrades gracefully on a
/// stripped-down system rather than failing the whole attach.
/// Exposed `pub` (rather than private) so benches/attachment_benches.rs can
/// measure it directly - it has no meaningfully different "public API" shape,
/// this is purely a visibility widening for tooling.
pub fn guess_mime_type_magic(path: &Path) -> String {
    let output = std::process::Command::new("file")
        .arg("--brief")
        .arg("--mime-type")
        .arg("--")
        .arg(path)
        .output();
    match output {
        Ok(out) if out.status.success() => {
            let mime = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if mime.is_empty() {
                guess_mime_type(path)
            } else {
                mime
            }
        }
        _ => guess_mime_type(path),
    }
}

/// A small, dependency-free extension -> mime-type guess covering the file
/// kinds someone is likely to attach to a chat turn (images cm's Mirror
/// server routes to a vision-style upload; anything else goes through the
/// generic "file" content part - see PROTOCOL.md / COMPATIBILITY.md).
/// Falls back to application/octet-stream for anything unrecognized, which
/// still uploads fine - the server only cares whether the mime type starts
/// with "image/".
/// Exposed `pub` for the same reason as guess_mime_type_magic above.
pub fn guess_mime_type(path: &Path) -> String {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "txt" | "md" | "markdown" => "text/plain",
        "csv" => "text/csv",
        "json" => "application/json",
        "html" | "htm" => "text/html",
        "xml" => "application/xml",
        "zip" => "application/zip",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        _ => "application/octet-stream",
    }
    .to_string()
}

#[derive(Serialize)]
#[serde(untagged)]
enum MessageContent<'a> {
    Text(&'a str),
    Parts(Vec<ContentPart<'a>>),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ContentPart<'a> {
    Text { text: &'a str },
    ImageUrl { image_url: ImageUrl },
    File { file: FilePayload },
}

#[derive(Serialize)]
struct ImageUrl {
    url: String,
}

#[derive(Serialize)]
struct FilePayload {
    file_data: String,
    filename: String,
}

#[derive(Serialize)]
struct ChatMessage<'a> {
    role: &'a str,
    content: MessageContent<'a>,
}

#[derive(Serialize)]
struct Metadata<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    conversation_id: Option<&'a str>,
}

#[derive(Serialize)]
struct CompletionRequest<'a> {
    model: &'a str,
    messages: Vec<ChatMessage<'a>>,
    stream: bool,
    store: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<Metadata<'a>>,
}

#[derive(Debug)]
pub struct SendResult {
    /// Full assistant reply text (already printed to stdout as it streamed,
    /// or about to be printed once if non-streaming).
    pub reply: String,
    /// The upstream Mirror conversation id, if this call is threadable
    /// (store:true, which is always true for cm - "new" just omits the
    /// existing id so the server mints a fresh one).
    pub conversation_id: Option<String>,
}

pub async fn send_message(
    cfg: &Config,
    message: &str,
    system: Option<&str>,
    conversation_id: Option<&str>,
    model_override: Option<&str>,
    stream: bool,
    attachments: &[Attachment],
) -> Result<SendResult> {
    let client = reqwest::Client::builder()
        .build()
        .context("building HTTP client")?;

    let model = model_override.unwrap_or(&cfg.model);

    let mut messages = Vec::new();
    if let Some(sys) = system {
        messages.push(ChatMessage {
            role: "system",
            content: MessageContent::Text(sys),
        });
    }
    let user_content = if attachments.is_empty() {
        MessageContent::Text(message)
    } else {
        let mut parts = Vec::with_capacity(1 + attachments.len());
        if !message.is_empty() {
            parts.push(ContentPart::Text { text: message });
        }
        for attachment in attachments {
            if attachment.mime_type.starts_with("image/") {
                parts.push(ContentPart::ImageUrl {
                    image_url: ImageUrl {
                        url: attachment.data_url(),
                    },
                });
            } else {
                parts.push(ContentPart::File {
                    file: FilePayload {
                        file_data: attachment.data_url(),
                        filename: attachment.file_name.clone(),
                    },
                });
            }
        }
        MessageContent::Parts(parts)
    };
    messages.push(ChatMessage {
        role: "user",
        content: user_content,
    });

    let body = CompletionRequest {
        model,
        messages,
        stream,
        store: true,
        metadata: Some(Metadata { conversation_id }),
    };

    let url = format!("{}/v1/chat/completions", cfg.base_url);
    let mut req = client.post(&url).json(&body);
    if let Some(key) = &cfg.api_key {
        req = req.bearer_auth(key).header("x-mirror-session-token", key);
    }

    let resp = req
        .send()
        .await
        .with_context(|| format!("sending request to {url}"))?;

    let status = resp.status();
    let new_conversation_id = resp
        .headers()
        .get("x-mirror-conversation-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!("Mirror API returned {status}: {text}");
    }

    if stream {
        let (reply, stream_conversation_id) = read_sse_stream(resp).await?;
        Ok(SendResult {
            reply,
            // Mirror can't set the x-mirror-conversation-id HTTP header on a
            // streamed reply (headers are already flushed by the time the
            // conversation id is known for a brand-new thread), so it sends
            // an SSE comment line instead - see read_sse_stream. Prefer the
            // header if we somehow got one, else fall back to that.
            conversation_id: new_conversation_id.or(stream_conversation_id),
        })
    } else {
        let json: Value = resp.json().await.context("parsing JSON response")?;
        let reply = json["choices"][0]["message"]["content"]
            .as_str()
            .ok_or_else(|| anyhow!("unexpected response shape: {json}"))?
            .to_string();
        Ok(SendResult {
            reply,
            conversation_id: new_conversation_id,
        })
    }
}

/// Reads an OpenAI-style `data: {...}` SSE stream of chat.completion.chunk
/// objects, printing each delta's content to stdout as it arrives (flushed
/// per chunk for a responsive feel) and returning the full accumulated
/// reply text once `data: [DONE]` is seen or the stream ends.
///
/// Also watches for Mirror's out-of-band `: mirror-conversation-id <id>` SSE
/// comment line - a plain HTTP header can't be used here because, for a
/// brand-new conversation, Mirror doesn't know the id yet when it has to
/// flush the response headers to open the stream, so it sends the id as an
/// SSE comment (ignored by any spec-compliant SSE client) once it's known.
async fn read_sse_stream(resp: reqwest::Response) -> Result<(String, Option<String>)> {
    let mut byte_stream = resp.bytes_stream();
    let mut buf = String::new();
    let mut full_reply = String::new();
    let mut conversation_id: Option<String> = None;
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();

    while let Some(chunk) = byte_stream.next().await {
        let chunk: Bytes = chunk.context("reading response stream")?;
        buf.push_str(&String::from_utf8_lossy(&chunk));

        // Process complete lines; SSE frames are separated by blank lines
        // but each data line is independently parseable, so line-by-line is
        // sufficient here.
        while let Some(pos) = buf.find('\n') {
            let line = buf[..pos].trim_end_matches('\r').to_string();
            buf.drain(..=pos);

            if let Some(rest) = line.strip_prefix(':') {
                if let Some(id) = rest.trim().strip_prefix("mirror-conversation-id ") {
                    conversation_id = Some(id.trim().to_string());
                }
                continue;
            }

            let Some(data) = line
                .strip_prefix("data: ")
                .or_else(|| line.strip_prefix("data:"))
            else {
                continue;
            };
            let data = data.trim();
            if data.is_empty() {
                continue;
            }
            if data == "[DONE]" {
                let _ = lock.flush();
                return Ok((full_reply, conversation_id));
            }
            let Ok(json): Result<Value, _> = serde_json::from_str(data) else {
                continue;
            };
            if let Some(piece) = json["choices"][0]["delta"]["content"].as_str() {
                full_reply.push_str(piece);
                let _ = lock.write_all(piece.as_bytes());
                let _ = lock.flush();
            }
        }
    }
    let _ = lock.flush();
    Ok((full_reply, conversation_id))
}

#[cfg(test)]
#[coverage(off)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // guess_mime_type_magic_falls_back_when_the_file_command_is_missing
    // mutates the real process PATH env var, which races against any other
    // test in this module that shells out to the real `file` command
    // concurrently. All three PATH-sensitive tests take this guard.
    static PATH_GUARD: Mutex<()> = Mutex::new(());

    #[test]
    fn guess_mime_type_covers_known_extensions() {
        assert_eq!(guess_mime_type(Path::new("a.png")), "image/png");
        assert_eq!(guess_mime_type(Path::new("a.JPG")), "image/jpeg");
        assert_eq!(guess_mime_type(Path::new("a.jpeg")), "image/jpeg");
        assert_eq!(guess_mime_type(Path::new("a.gif")), "image/gif");
        assert_eq!(guess_mime_type(Path::new("a.webp")), "image/webp");
        assert_eq!(guess_mime_type(Path::new("a.bmp")), "image/bmp");
        assert_eq!(guess_mime_type(Path::new("a.svg")), "image/svg+xml");
        assert_eq!(guess_mime_type(Path::new("a.pdf")), "application/pdf");
        assert_eq!(guess_mime_type(Path::new("a.txt")), "text/plain");
        assert_eq!(guess_mime_type(Path::new("a.md")), "text/plain");
        assert_eq!(guess_mime_type(Path::new("a.markdown")), "text/plain");
        assert_eq!(guess_mime_type(Path::new("a.csv")), "text/csv");
        assert_eq!(guess_mime_type(Path::new("a.json")), "application/json");
        assert_eq!(guess_mime_type(Path::new("a.html")), "text/html");
        assert_eq!(guess_mime_type(Path::new("a.htm")), "text/html");
        assert_eq!(guess_mime_type(Path::new("a.xml")), "application/xml");
        assert_eq!(guess_mime_type(Path::new("a.zip")), "application/zip");
        assert_eq!(guess_mime_type(Path::new("a.doc")), "application/msword");
        assert_eq!(
            guess_mime_type(Path::new("a.docx")),
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        );
        assert_eq!(
            guess_mime_type(Path::new("a.xls")),
            "application/vnd.ms-excel"
        );
        assert_eq!(
            guess_mime_type(Path::new("a.xlsx")),
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
        );
    }

    #[test]
    fn guess_mime_type_falls_back_for_unknown_or_missing_extensions() {
        assert_eq!(
            guess_mime_type(Path::new("a.mystery")),
            "application/octet-stream"
        );
        assert_eq!(
            guess_mime_type(Path::new("no-extension")),
            "application/octet-stream"
        );
    }

    #[test]
    fn guess_mime_type_magic_sniffs_real_content_over_a_misleading_extension() {
        let _guard = PATH_GUARD.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disguised.jpg");
        std::fs::write(&path, b"just plain text, not a jpeg at all").unwrap();
        let mime = guess_mime_type_magic(&path);
        assert!(
            mime.starts_with("text/"),
            "expected a text/* mime type, got {mime}"
        );
    }

    #[test]
    fn guess_mime_type_magic_falls_back_when_the_file_command_is_missing() {
        let _guard = PATH_GUARD.lock().unwrap();
        // Point PATH somewhere with no `file` binary so Command::output() itself
        // fails to spawn, exercising the `_ => guess_mime_type(path)` arm.
        // set_var/remove_var are `unsafe` as of edition 2024 (process env
        // isn't synchronized against other threads) - this test mutates and
        // restores PATH within one function body with nothing else running
        // concurrently against it, which is the documented safe usage.
        let original_path = std::env::var("PATH").ok();
        unsafe { std::env::set_var("PATH", "/nonexistent-bin-dir") };
        let mime = guess_mime_type_magic(Path::new("whatever.png"));
        if let Some(path) = original_path {
            unsafe { std::env::set_var("PATH", path) };
        }
        assert_eq!(mime, "image/png");
    }

    #[cfg(unix)]
    #[test]
    fn guess_mime_type_magic_falls_back_when_file_succeeds_with_empty_output() {
        let _guard = PATH_GUARD.lock().unwrap();
        // A fake `file` on PATH that exits 0 but prints nothing - exercises
        // the `if mime.is_empty() { guess_mime_type(path) }` arm, distinct
        // from the "command isn't installed at all" fallback tested above.
        let fake_bin_dir = tempfile::tempdir().unwrap();
        let fake_file = fake_bin_dir.path().join("file");
        std::fs::write(
            &fake_file,
            "#!/bin/sh
exit 0
",
        )
        .unwrap();
        std::fs::set_permissions(
            &fake_file,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();

        let original_path = std::env::var("PATH").ok();
        unsafe { std::env::set_var("PATH", fake_bin_dir.path()) };
        let mime = guess_mime_type_magic(Path::new("whatever.pdf"));
        if let Some(path) = original_path {
            unsafe { std::env::set_var("PATH", path) };
        }
        assert_eq!(mime, "application/pdf");
    }

    #[test]
    fn attachment_read_uses_the_extension_and_captures_bytes_and_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, b"hello world").unwrap();
        let attachment = Attachment::read(&path).unwrap();
        assert_eq!(attachment.file_name, "notes.txt");
        assert_eq!(attachment.mime_type, "text/plain");
        assert_eq!(attachment.mime_source, MimeSource::Extension);
        assert_eq!(attachment.data, b"hello world");
    }

    #[test]
    fn attachment_read_magic_uses_sniffed_content_type() {
        let _guard = PATH_GUARD.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disguised.jpg");
        std::fs::write(&path, b"hello world").unwrap();
        let attachment = Attachment::read_magic(&path).unwrap();
        assert_eq!(attachment.mime_source, MimeSource::Magic);
        assert!(attachment.mime_type.starts_with("text/"));
    }

    #[test]
    fn attachment_read_errors_on_a_missing_file() {
        let err = Attachment::read(Path::new("/definitely/does/not/exist.png")).unwrap_err();
        assert!(err.to_string().contains("reading attachment"));
    }

    #[test]
    fn attachment_data_url_is_a_base64_data_uri() {
        let attachment = Attachment {
            file_name: "x.txt".to_string(),
            mime_type: "text/plain".to_string(),
            mime_source: MimeSource::Extension,
            data: b"hi".to_vec(),
        };
        assert_eq!(attachment.data_url(), "data:text/plain;base64,aGk=");
    }

    #[test]
    fn paths_with_no_file_name_are_never_readable_as_a_regular_file() {
        // Attachment::read_with()'s file_name() call relies on this holding:
        // every path with no file_name() (it terminates in "..", ".", or
        // is "/") can only refer to a directory, so std::fs::read() on it
        // always fails before file_name() is ever reached. This is a
        // regression check on that invariant itself, run against several
        // such path shapes, rather than on the removed runtime fallback.
        for path in [Path::new(".."), Path::new("."), Path::new("/")] {
            assert!(
                path.file_name().is_none(),
                "expected no file_name() for {path:?}"
            );
            assert!(
                std::fs::read(path).is_err(),
                "expected {path:?} to be unreadable as a regular file"
            );
        }
    }

    fn find_free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    /// Like find_free_port, but returns the still-bound listener alongside
    /// the port instead of dropping it - find_free_port's drop-then-rebind
    /// gap is a real TOCTOU race under parallel test execution (another
    /// test's server can grab the same port in between), which is exactly
    /// what serve_one used to redo via its own bind() call. Handing the
    /// same listener straight to serve_one closes that window entirely.
    fn reserve_port() -> (u16, std::net::TcpListener) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        (port, listener)
    }

    /// A tiny single-request-at-a-time raw HTTP/1.1 mock server, entirely
    /// local (127.0.0.1) - never touches chatgpt.com or any real network.
    /// Reads exactly one request, hands its body to `respond`, and writes
    /// back whatever bytes `respond` returns as the full HTTP response
    /// (status line, headers, and body all included) so both plain-JSON and
    /// SSE-stream responses can be produced by the same helper.
    async fn serve_one(
        listener: std::net::TcpListener,
        respond: impl FnOnce(String) -> Vec<u8> + Send + 'static,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        listener.set_nonblocking(true).unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let mut received = Vec::new();
            loop {
                let n = socket.read(&mut buf).await.unwrap();
                received.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&received);
                if let Some(header_end) = text.find("\r\n\r\n") {
                    let content_length = text
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().to_string())
                        })
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(0);
                    if received.len() >= header_end + 4 + content_length {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&received).into_owned();
            let response = respond(request);
            socket.write_all(&response).await.unwrap();
            socket.shutdown().await.ok();
        });
    }

    fn json_response(body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
            body.len(),
            body
        )
        .into_bytes()
    }

    fn request_body(raw_request: &str) -> serde_json::Value {
        let body = raw_request.split("\r\n\r\n").nth(1).unwrap_or("");
        serde_json::from_str(body).unwrap()
    }

    #[tokio::test]
    async fn send_message_posts_the_expected_body_and_parses_a_non_streaming_reply() {
        let (port, listener) = reserve_port();
        let mut cfg = test_config(port);
        cfg.api_key = Some("secret-key".to_string());
        serve_one(listener, |req| {
            let body = request_body(&req);
            assert_eq!(body["model"], "auto");
            assert_eq!(body["stream"], false);
            assert_eq!(body["store"], true);
            assert_eq!(body["messages"][0]["role"], "user");
            assert_eq!(body["messages"][0]["content"], "hi there");
            assert!(req.contains("authorization: Bearer secret-key"));
            assert!(req.contains("x-mirror-session-token: secret-key\r\n"));
            json_response(r#"{"choices":[{"message":{"content":"hello back"}}]}"#)
        })
        .await;

        let result = send_message(&cfg, "hi there", None, None, None, false, &[])
            .await
            .unwrap();
        assert_eq!(result.reply, "hello back");
        assert_eq!(result.conversation_id, None);
    }

    #[tokio::test]
    async fn send_message_includes_a_system_prompt_when_given() {
        let (port, listener) = reserve_port();
        let cfg = test_config(port);
        serve_one(listener, |req| {
            let body = request_body(&req);
            assert!(!req.contains("authorization:"));
            assert!(!req.contains("x-mirror-session-token:"));
            assert_eq!(body["messages"][0]["role"], "system");
            assert_eq!(body["messages"][0]["content"], "be terse");
            assert_eq!(body["messages"][1]["role"], "user");
            json_response(r#"{"choices":[{"message":{"content":"ok"}}]}"#)
        })
        .await;
        send_message(&cfg, "hi", Some("be terse"), None, None, false, &[])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn send_message_reads_the_conversation_id_header() {
        let (port, listener) = reserve_port();
        let cfg = test_config(port);
        serve_one(listener, |_req| {
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nx-mirror-conversation-id: conv-abc\r\ncontent-length: {}\r\n\r\n{}",
                r#"{"choices":[{"message":{"content":"ok"}}]}"#.len(),
                r#"{"choices":[{"message":{"content":"ok"}}]}"#
            )
            .into_bytes()
        })
        .await;
        let result = send_message(&cfg, "hi", None, None, None, false, &[])
            .await
            .unwrap();
        assert_eq!(result.conversation_id, Some("conv-abc".to_string()));
    }

    #[tokio::test]
    async fn send_message_forwards_an_existing_conversation_id_in_metadata() {
        let (port, listener) = reserve_port();
        let cfg = test_config(port);
        serve_one(listener, |req| {
            let body = request_body(&req);
            assert_eq!(body["metadata"]["conversation_id"], "conv-existing");
            json_response(r#"{"choices":[{"message":{"content":"ok"}}]}"#)
        })
        .await;
        send_message(&cfg, "hi", None, Some("conv-existing"), None, false, &[])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn send_message_uses_a_model_override_over_the_configured_default() {
        let (port, listener) = reserve_port();
        let cfg = test_config(port);
        serve_one(listener, |req| {
            let body = request_body(&req);
            assert_eq!(body["model"], "gpt-override");
            json_response(r#"{"choices":[{"message":{"content":"ok"}}]}"#)
        })
        .await;
        send_message(&cfg, "hi", None, None, Some("gpt-override"), false, &[])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn send_message_sends_image_and_file_attachments_as_content_parts() {
        let (port, listener) = reserve_port();
        let cfg = test_config(port);
        let image = Attachment {
            file_name: "cat.png".to_string(),
            mime_type: "image/png".to_string(),
            mime_source: MimeSource::Extension,
            data: b"pngbytes".to_vec(),
        };
        let file = Attachment {
            file_name: "notes.txt".to_string(),
            mime_type: "text/plain".to_string(),
            mime_source: MimeSource::Extension,
            data: b"hello".to_vec(),
        };
        serve_one(listener, |req| {
            let body = request_body(&req);
            let parts = body["messages"][0]["content"].as_array().unwrap().clone();
            assert_eq!(parts[0]["type"], "text");
            assert_eq!(parts[0]["text"], "what are these?");
            assert_eq!(parts[1]["type"], "image_url");
            assert!(
                parts[1]["image_url"]["url"]
                    .as_str()
                    .unwrap()
                    .starts_with("data:image/png;base64,")
            );
            assert_eq!(parts[2]["type"], "file");
            assert_eq!(parts[2]["file"]["filename"], "notes.txt");
            json_response(r#"{"choices":[{"message":{"content":"ok"}}]}"#)
        })
        .await;
        send_message(
            &cfg,
            "what are these?",
            None,
            None,
            None,
            false,
            &[image, file],
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn send_message_omits_the_text_part_for_an_attachment_only_empty_message() {
        let (port, listener) = reserve_port();
        let cfg = test_config(port);
        let file = Attachment {
            file_name: "notes.txt".to_string(),
            mime_type: "text/plain".to_string(),
            mime_source: MimeSource::Extension,
            data: b"hello".to_vec(),
        };
        serve_one(listener, |req| {
            let body = request_body(&req);
            let parts = body["messages"][0]["content"].as_array().unwrap().clone();
            assert_eq!(parts.len(), 1);
            assert_eq!(parts[0]["type"], "file");
            json_response(r#"{"choices":[{"message":{"content":"ok"}}]}"#)
        })
        .await;
        send_message(&cfg, "", None, None, None, false, &[file])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn send_message_bails_on_a_non_success_status_with_the_body_in_the_error() {
        let (port, listener) = reserve_port();
        let cfg = test_config(port);
        serve_one(listener, |_req| {
            let body = r#"{"error":"nope"}"#;
            format!(
                "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                body.len(),
                body
            )
            .into_bytes()
        })
        .await;
        let err = send_message(&cfg, "hi", None, None, None, false, &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"));
        assert!(err.to_string().contains("nope"));
    }

    #[tokio::test]
    async fn send_message_errors_when_the_response_shape_is_unexpected() {
        let (port, listener) = reserve_port();
        let cfg = test_config(port);
        serve_one(listener, |_req| {
            json_response(r#"{"not":"the expected shape"}"#)
        })
        .await;
        let err = send_message(&cfg, "hi", None, None, None, false, &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unexpected response shape"));
    }

    #[tokio::test]
    async fn send_message_errors_when_nothing_is_listening() {
        // Bind-and-drop to get a port nothing is listening on, rather than
        // guessing a "probably free" number.
        let port = find_free_port();
        let cfg = test_config(port);
        let err = send_message(&cfg, "hi", None, None, None, false, &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("sending request to"));
    }

    #[tokio::test]
    async fn send_message_streams_sse_deltas_and_reads_the_out_of_band_conversation_id() {
        let (port, listener) = reserve_port();
        let cfg = test_config(port);
        serve_one(listener, |_req| {
            let sse = ": mirror-conversation-id stream-conv-1\r\n\
                data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"},\"finish_reason\":null}]}\r\n\r\n\
                data: {\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":null}]}\r\n\r\n\
                data: [DONE]\r\n\r\n";
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{}",
                sse.len(),
                sse
            )
            .into_bytes()
        })
        .await;
        let result = send_message(&cfg, "hi", None, None, None, true, &[])
            .await
            .unwrap();
        assert_eq!(result.reply, "Hello");
        assert_eq!(result.conversation_id, Some("stream-conv-1".to_string()));
    }

    #[tokio::test]
    async fn send_message_streaming_ignores_a_plain_sse_comment_that_is_not_a_conversation_id() {
        // A `:`-prefixed SSE line that doesn't match "mirror-conversation-id
        // <id>" (e.g. a keep-alive ping) must be skipped without setting
        // conversation_id, exercising the inner `if let`'s implicit else.
        let (port, listener) = reserve_port();
        let cfg = test_config(port);
        serve_one(listener, |_req| {
            let sse = ": keep-alive\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"Hi\"},\"finish_reason\":null}]}\r\n\r\ndata: [DONE]\r\n\r\n";
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{}",
                sse.len(),
                sse
            )
            .into_bytes()
        })
        .await;
        let result = send_message(&cfg, "hi", None, None, None, true, &[])
            .await
            .unwrap();
        assert_eq!(result.reply, "Hi");
        assert_eq!(result.conversation_id, None);
    }

    #[tokio::test]
    async fn send_message_streaming_prefers_the_header_conversation_id_over_the_sse_comment() {
        let (port, listener) = reserve_port();
        let cfg = test_config(port);
        serve_one(listener, |_req| {
            let sse = ": mirror-conversation-id from-comment\r\ndata: [DONE]\r\n\r\n";
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nx-mirror-conversation-id: from-header\r\ncontent-length: {}\r\n\r\n{}",
                sse.len(),
                sse
            )
            .into_bytes()
        })
        .await;
        let result = send_message(&cfg, "hi", None, None, None, true, &[])
            .await
            .unwrap();
        assert_eq!(result.conversation_id, Some("from-header".to_string()));
    }

    #[tokio::test]
    async fn send_message_streaming_skips_unparseable_data_lines_and_lines_with_no_content() {
        let (port, listener) = reserve_port();
        let cfg = test_config(port);
        serve_one(listener, |_req| {
            let sse = "data: not json at all\r\n\r\n\
                data: {\"choices\":[{\"delta\":{},\"finish_reason\":null}]}\r\n\r\n\
                data: \r\n\r\n\
                data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\r\n\r\n\
                data: [DONE]\r\n\r\n";
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{}",
                sse.len(),
                sse
            )
            .into_bytes()
        })
        .await;
        let result = send_message(&cfg, "hi", None, None, None, true, &[])
            .await
            .unwrap();
        assert_eq!(result.reply, "ok");
    }

    #[tokio::test]
    async fn send_message_streaming_ends_cleanly_even_without_a_done_marker() {
        let (port, listener) = reserve_port();
        let cfg = test_config(port);
        serve_one(listener, |_req| {
            let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\r\n\r\n";
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{}",
                sse.len(),
                sse
            )
            .into_bytes()
        })
        .await;
        let result = send_message(&cfg, "hi", None, None, None, true, &[])
            .await
            .unwrap();
        assert_eq!(result.reply, "partial");
        assert_eq!(result.conversation_id, None);
    }

    fn test_config(port: u16) -> Config {
        Config {
            base_url: format!("http://127.0.0.1:{port}"),
            api_key: None,
            model: "auto".to_string(),
            thread: "default".to_string(),
            stream: true,
            state_dir: std::env::temp_dir(),
        }
    }
}
