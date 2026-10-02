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

/// Upper bound on the bytes cm will buffer for a single SSE line or event
/// before declaring the stream broken. Real servers send small frames; this
/// exists so a malfunctioning or hostile one cannot grow cm's memory
/// without limit.
const MAX_SSE_EVENT_BYTES: usize = 8 * 1024 * 1024;

/// Holds back the bytes of a multi-byte UTF-8 character that a network chunk
/// split in half.
///
/// A chunk boundary can land anywhere, including in the middle of a
/// character. Decoding each chunk on its own - the obvious
/// `String::from_utf8_lossy` per chunk - turns every character that happens
/// to straddle a boundary into U+FFFD, so emoji and non-Latin text come back
/// corrupted depending only on where the network happened to split. This
/// carries the incomplete tail forward to the next chunk instead.
#[derive(Default)]
struct Utf8Tail {
    pending: Vec<u8>,
}

impl Utf8Tail {
    /// Appends a network chunk and returns the longest prefix of the buffer
    /// that is complete, valid UTF-8, keeping any trailing partial character
    /// for the following call.
    fn push(&mut self, chunk: &[u8]) -> String {
        self.pending.extend_from_slice(chunk);

        // A character truncated by the end of the buffer and a byte that can
        // never be valid look alike until you ask for the error length:
        // `None` means "ran out of input mid-character", `Some(n)` means
        // "these n bytes are never going to become valid".
        let (valid_up_to, invalid_len) = match std::str::from_utf8(&self.pending) {
            Ok(_) => (self.pending.len(), None),
            Err(err) => (err.valid_up_to(), err.error_len()),
        };

        // `valid_up_to` is always a character boundary, so this prefix is
        // valid UTF-8 and from_utf8_lossy copies it through unchanged.
        let mut text = String::from_utf8_lossy(&self.pending[..valid_up_to]).into_owned();
        self.pending.drain(..valid_up_to);

        match invalid_len {
            // A character cut in half by the end of this chunk: keep its
            // bytes so the next one can complete it.
            None => {}
            // A byte that cannot start or continue any character: emit one
            // replacement character and step over it, so a single bad byte
            // cannot wedge the rest of the stream.
            Some(len) => {
                text.push(char::REPLACEMENT_CHARACTER);
                self.pending.drain(..len);
            }
        }

        text
    }

    /// The bytes of an unfinished character still being held, if any.
    fn pending(&self) -> &[u8] {
        &self.pending
    }
}

/// One dispatched SSE event: the `data:` payload, with multiple `data:` lines
/// joined by newlines as the spec requires, plus the last comment line that
/// appeared in it.
#[derive(Debug)]
struct SseEvent {
    data: String,
    comment: Option<String>,
}

/// A small SSE framer that turns an arbitrarily chunked byte stream into
/// whole events.
///
/// Line endings may be LF or CRLF, which is all Mirror and any HTTP
/// intermediary in front of it actually produce; `data:` fields accumulate
/// across lines until a blank line dispatches the event, and comments are
/// captured rather than dropped because Mirror smuggles the conversation id
/// through one.
struct SseFramer {
    utf8: Utf8Tail,
    line: String,
    data: String,
    comment: Option<String>,
}

impl SseFramer {
    fn new() -> Self {
        Self {
            utf8: Utf8Tail::default(),
            line: String::new(),
            data: String::new(),
            comment: None,
        }
    }

    /// Feeds one network chunk, returning every event it completed.
    fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>> {
        let text = self.utf8.push(chunk);
        let mut events = Vec::new();

        for ch in text.chars() {
            if ch == '\n' {
                if let Some(event) = self.take_line()? {
                    events.push(event);
                }
            } else {
                self.line.push(ch);
                if self.line.len() > MAX_SSE_EVENT_BYTES {
                    bail!("SSE line exceeded {MAX_SSE_EVENT_BYTES} bytes");
                }
            }
        }

        Ok(events)
    }

    /// Flushes an event that arrived without its closing blank line, which an
    /// intermediary may strip. Real servers send the blank line, but
    /// tolerating its absence costs nothing and avoids a spurious
    /// "truncated stream" failure.
    fn finish(&mut self) -> Result<Vec<SseEvent>> {
        if !self.utf8.pending().is_empty() {
            bail!("SSE stream ended in the middle of a UTF-8 character");
        }

        let mut events = Vec::new();
        if !self.line.is_empty()
            && let Some(event) = self.take_line()?
        {
            events.push(event);
        }
        if let Some(event) = self.take_event() {
            events.push(event);
        }
        Ok(events)
    }

    /// Consumes one complete line, returning an event if that line was the
    /// blank separator closing the event being accumulated.
    fn take_line(&mut self) -> Result<Option<SseEvent>> {
        let line = std::mem::take(&mut self.line);
        let line = line.strip_suffix('\r').unwrap_or(&line);

        if !line.is_empty() {
            if let Some(comment) = line.strip_prefix(':') {
                self.comment = Some(comment.trim().to_string());
            } else if let Some((field, value)) = line.split_once(':') {
                // The spec allows exactly one optional space after the
                // colon, and servers are inconsistent about using it.
                let value = value.strip_prefix(' ').unwrap_or(value);
                if field == "data" {
                    if !self.data.is_empty() {
                        self.data.push('\n');
                    }
                    self.data.push_str(value);
                    if self.data.len() > MAX_SSE_EVENT_BYTES {
                        bail!("SSE event exceeded {MAX_SSE_EVENT_BYTES} bytes");
                    }
                }
                // `event:`, `id:`, and `retry:` carry nothing cm needs, and
                // ignoring unknown fields is what the spec asks for.
            }
            return Ok(None);
        }

        // A blank line dispatches whatever this event accumulated.
        Ok(self.take_event())
    }

    fn take_event(&mut self) -> Option<SseEvent> {
        let data = std::mem::take(&mut self.data);
        let comment = self.comment.take();
        if data.is_empty() && comment.is_none() {
            None
        } else {
            Some(SseEvent { data, comment })
        }
    }
}

/// What the stream reader should do after a batch of events.
#[derive(Debug)]
enum StreamControl {
    /// Keep reading.
    Continue,
    /// The stream finished cleanly on `[DONE]`.
    Done,
    /// stdout's reader has gone away, as in `cm ... | head`.
    ConsumerGone,
}

/// Applies a batch of decoded events, writing reply text to `out` as it
/// arrives and accumulating it in `full_reply`.
///
/// Split out from the network loop so the reply, error-envelope, and
/// broken-pipe rules can be exercised without a socket.
fn handle_events(
    events: &[SseEvent],
    full_reply: &mut String,
    conversation_id: &mut Option<String>,
    out: &mut impl Write,
) -> Result<StreamControl> {
    for event in events {
        // Mirror's out-of-band `: mirror-conversation-id <id>` comment - a
        // plain HTTP header can't be used here because, for a brand-new
        // conversation, Mirror doesn't know the id yet when it has to flush
        // the response headers to open the stream, so it sends the id as an
        // SSE comment (ignored by any spec-compliant SSE client) once known.
        if let Some(comment) = &event.comment
            && let Some(id) = comment.strip_prefix("mirror-conversation-id ")
        {
            *conversation_id = Some(id.trim().to_string());
        }

        if event.data == "[DONE]" {
            return match out.flush() {
                Ok(()) => Ok(StreamControl::Done),
                Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => {
                    Ok(StreamControl::ConsumerGone)
                }
                Err(err) => Err(anyhow::Error::new(err)).context("flushing the reply to stdout"),
            };
        }

        if event.data.trim().is_empty() {
            continue;
        }

        // A data line cm can't parse is skipped rather than fatal, so one odd
        // frame doesn't cost the user an otherwise complete reply.
        let Ok(json) = serde_json::from_str::<Value>(&event.data) else {
            continue;
        };

        // Mirror reports a mid-stream failure as a data event carrying an
        // OpenAI-shaped error envelope, and then still sends `[DONE]` - so
        // without this check a failed generation looks exactly like a
        // successful empty answer.
        if let Some(err) = json.get("error") {
            let message = err["message"].as_str().unwrap_or_default();
            let message = if message.is_empty() {
                err.to_string()
            } else {
                message.to_string()
            };
            let code = err["code"].as_str().unwrap_or("upstream_error");
            bail!("Mirror reported a streaming error ({code}): {message}");
        }

        if let Some(piece) = json["choices"][0]["delta"]["content"].as_str() {
            full_reply.push_str(piece);
            if let Err(err) = out.write_all(piece.as_bytes()).and_then(|()| out.flush()) {
                // The consumer closed the pipe on purpose (`cm ... | head`),
                // so report what it already got rather than an error.
                if err.kind() == std::io::ErrorKind::BrokenPipe {
                    return Ok(StreamControl::ConsumerGone);
                }
                return Err(anyhow::Error::new(err)).context("writing the reply to stdout");
            }
        }
    }

    Ok(StreamControl::Continue)
}

/// Reads an OpenAI-style `data: {...}` SSE stream of chat.completion.chunk
/// objects, printing each delta's content to stdout as it arrives (flushed
/// per chunk for a responsive feel) and returning the full accumulated
/// reply text once `data: [DONE]` is seen.
///
/// A stream that ends without `[DONE]` was cut short - a dropped connection,
/// a proxy timeout - so it fails rather than handing back half an answer as
/// if it were the whole thing.
async fn read_sse_stream(resp: reqwest::Response) -> Result<(String, Option<String>)> {
    // A server that answers a streaming request with anything other than an
    // event stream (an HTML error page, a JSON body) would otherwise parse as
    // "no deltas and no error" and report an empty but successful reply.
    if let Some(content_type) = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        && !content_type
            .to_ascii_lowercase()
            .starts_with("text/event-stream")
    {
        bail!("expected a text/event-stream response, got content-type {content_type:?}");
    }

    let mut byte_stream = resp.bytes_stream();
    let mut framer = SseFramer::new();
    let mut full_reply = String::new();
    let mut conversation_id: Option<String> = None;
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();

    while let Some(chunk) = byte_stream.next().await {
        let chunk: Bytes = chunk.context("reading response stream")?;
        let events = framer.push(&chunk)?;
        match handle_events(&events, &mut full_reply, &mut conversation_id, &mut lock)? {
            StreamControl::Continue => {}
            StreamControl::Done => return Ok((full_reply, conversation_id)),
            // Stop pulling the generation rather than spending the whole of
            // it on a pipe nobody is reading.
            StreamControl::ConsumerGone => {
                return Ok((full_reply, conversation_id));
            }
        }
    }

    let events = framer.finish()?;
    match handle_events(&events, &mut full_reply, &mut conversation_id, &mut lock)? {
        StreamControl::Done => {}
        StreamControl::ConsumerGone => return Ok((full_reply, conversation_id)),
        StreamControl::Continue => {}
    }

    bail!(
        "Mirror's stream ended before [DONE] ({} bytes of reply received); \
         the response was truncated",
        full_reply.len()
    );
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
    async fn send_message_streaming_fails_when_the_stream_ends_before_done() {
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
        let err = send_message(&cfg, "hi", None, None, None, true, &[])
            .await
            .expect_err("a stream cut off before [DONE] must not look like success");
        let message = format!("{err:#}");
        assert!(
            message.contains("before [DONE]"),
            "unhelpful error for a truncated stream: {message}"
        );
    }

    /// A `Write` sink that fails the way a closed pipe does, so the
    /// broken-pipe path can be tested without racing a real reader.
    struct BrokenPipe;

    impl Write for BrokenPipe {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "reader went away",
            ))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A sink that fails for a reason that is *not* the consumer leaving, so
    /// those errors must not be mistaken for a closed pipe.
    struct BrokenSink;

    impl Write for BrokenSink {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("disk on fire"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn delta_event(content: &str) -> SseEvent {
        SseEvent {
            data: serde_json::json!({ "choices": [{ "delta": { "content": content } }] })
                .to_string(),
            comment: None,
        }
    }

    /// CM-02: a multi-byte character split across two network chunks has to
    /// come back intact. One whole-buffer push is the baseline; every
    /// possible two-way split of the same bytes must decode identically.
    #[test]
    fn framer_survives_a_multibyte_character_split_at_every_byte_boundary() {
        let fixture = "data: {\"choices\":[{\"delta\":{\"content\":\"héllo 🌍 世界\"}}]}\r\n\r\n\
                       data: [DONE]\r\n\r\n";
        let bytes = fixture.as_bytes();

        let decode = |split: usize| {
            let mut framer = SseFramer::new();
            let mut events = framer.push(&bytes[..split]).unwrap();
            events.extend(framer.push(&bytes[split..]).unwrap());
            events.extend(framer.finish().unwrap());
            events
        };

        let baseline: Vec<String> = decode(bytes.len()).into_iter().map(|e| e.data).collect();
        assert_eq!(baseline.len(), 2, "fixture should decode to two events");

        for split in 0..=bytes.len() {
            let split_events: Vec<String> = decode(split).into_iter().map(|e| e.data).collect();
            assert_eq!(
                split_events, baseline,
                "splitting the stream at byte {split} changed the decoded events"
            );
        }
    }

    /// The same guarantee for the worst case: the server hands over one byte
    /// per chunk, so every multi-byte character is split.
    #[test]
    fn framer_reassembles_a_stream_delivered_one_byte_at_a_time() {
        let fixture = "data: {\"delta\":\"日本語テスト\"}\r\n\r\ndata: [DONE]\r\n\r\n";
        let mut framer = SseFramer::new();
        let mut events = Vec::new();
        for byte in fixture.as_bytes() {
            events.extend(framer.push(&[*byte]).unwrap());
        }
        events.extend(framer.finish().unwrap());

        let data: Vec<String> = events.into_iter().map(|e| e.data).collect();
        assert_eq!(data, vec![r#"{"delta":"日本語テスト"}"#, "[DONE]"]);
    }

    /// Multiple `data:` lines are one event, joined by newlines per the spec.
    #[test]
    fn framer_joins_multiline_data_fields_into_one_event() {
        let mut framer = SseFramer::new();
        let events = framer
            .push(b"data: {\"a\":\r\ndata: 1}\r\n\r\ndata: [DONE]\r\n\r\n")
            .unwrap();
        let data: Vec<String> = events.into_iter().map(|e| e.data).collect();
        assert_eq!(data, vec!["{\"a\":\n1}", "[DONE]"]);
    }

    /// A comment-only event still carries Mirror's conversation id.
    #[test]
    fn framer_captures_a_comment_that_arrives_as_its_own_event() {
        let mut framer = SseFramer::new();
        let events = framer
            .push(b": mirror-conversation-id abc123\r\n\r\n")
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].comment.as_deref(),
            Some("mirror-conversation-id abc123")
        );
        assert_eq!(events[0].data, "");
    }

    /// A stream that stops mid-character is a broken stream, not a short one.
    #[test]
    fn framer_rejects_a_stream_that_ends_mid_character() {
        let mut framer = SseFramer::new();
        // The first byte of a 4-byte emoji, with nothing after it.
        framer.push(&[0xF0, 0x9F]).unwrap();
        let err = framer
            .finish()
            .expect_err("a truncated character must not pass");
        assert!(format!("{err:#}").contains("middle of a UTF-8 character"));
    }

    /// CM-07: a consumer that closes the pipe (`cm ... | head`) is not an
    /// error - cm reports what it already printed and stops reading.
    #[test]
    fn handle_events_reports_a_broken_pipe_as_the_consumer_leaving() {
        let events = [delta_event("partial")];
        let mut reply = String::new();
        let mut conversation_id = None;
        let mut sink = BrokenPipe;
        let control = handle_events(&events, &mut reply, &mut conversation_id, &mut sink).unwrap();
        assert!(matches!(control, StreamControl::ConsumerGone));
        assert_eq!(reply, "partial");
    }

    /// A write failure that is *not* a closed pipe is a real failure and must
    /// not be swallowed as one.
    #[test]
    fn handle_events_propagates_a_write_failure_that_is_not_a_broken_pipe() {
        let events = [delta_event("partial")];
        let mut reply = String::new();
        let mut conversation_id = None;
        let mut sink = BrokenSink;
        let err = handle_events(&events, &mut reply, &mut conversation_id, &mut sink)
            .expect_err("a real write failure must surface");
        assert!(format!("{err:#}").contains("disk on fire"));
    }

    /// CM-01: Mirror's mid-stream error envelope is a failure, not an empty
    /// successful answer.
    #[test]
    fn handle_events_turns_an_error_envelope_into_a_failure() {
        let events = [SseEvent {
            data: r#"{"error":{"type":"server_error","code":"upstream_failure","message":"Generation failed"}}"#.to_string(),
            comment: None,
        }];
        let mut reply = String::new();
        let mut conversation_id = None;
        let mut out = Vec::new();
        let err = handle_events(&events, &mut reply, &mut conversation_id, &mut out)
            .expect_err("an error envelope must not look like success");
        let message = format!("{err:#}");
        assert!(message.contains("upstream_failure"), "{message}");
        assert!(message.contains("Generation failed"), "{message}");
    }

    /// An `error` that is a bare string still produces a useful message
    /// rather than a panic or an empty error.
    #[test]
    fn handle_events_describes_a_non_object_error_value() {
        let events = [SseEvent {
            data: r#"{"error":"something broke"}"#.to_string(),
            comment: None,
        }];
        let mut reply = String::new();
        let mut conversation_id = None;
        let mut out = Vec::new();
        let err = handle_events(&events, &mut reply, &mut conversation_id, &mut out)
            .expect_err("an error envelope must not look like success");
        assert!(format!("{err:#}").contains("something broke"));
    }

    /// Ordinary deltas still stream through to the sink in order.
    #[test]
    fn handle_events_writes_deltas_and_accumulates_the_reply() {
        let events = [
            delta_event("Hel"),
            delta_event("lo"),
            SseEvent {
                data: "[DONE]".to_string(),
                comment: None,
            },
        ];
        let mut reply = String::new();
        let mut conversation_id = None;
        let mut out = Vec::new();
        let control = handle_events(&events, &mut reply, &mut conversation_id, &mut out).unwrap();
        assert!(matches!(control, StreamControl::Done));
        assert_eq!(reply, "Hello");
        assert_eq!(String::from_utf8(out).unwrap(), "Hello");
    }

    /// Serves one response body as HTTP/1.1 chunked transfer-encoding, one
    /// HTTP chunk per element of `pieces`. `serve_one` writes the whole body
    /// in a single `content-length` write, which the client usually sees as
    /// one stream item; this deliberately hands over separate items so a test
    /// can cut the byte stream where it likes.
    async fn serve_chunked(listener: std::net::TcpListener, pieces: Vec<Vec<u8>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        listener.set_nonblocking(true).unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            // Drain the request headers; the body isn't needed here.
            let mut buf = vec![0u8; 65536];
            loop {
                let n = socket.read(&mut buf).await.unwrap();
                if n == 0 || String::from_utf8_lossy(&buf[..n]).contains("\r\n\r\n") {
                    break;
                }
            }
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n",
                )
                .await
                .unwrap();
            for piece in pieces {
                socket
                    .write_all(format!("{:x}\r\n", piece.len()).as_bytes())
                    .await
                    .unwrap();
                socket.write_all(&piece).await.unwrap();
                socket.write_all(b"\r\n").await.unwrap();
                socket.flush().await.unwrap();
                // Space the writes out so the client's runtime hands the SSE
                // reader each piece separately instead of coalescing them.
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            socket.write_all(b"0\r\n\r\n").await.unwrap();
            socket.flush().await.ok();
            socket.shutdown().await.ok();
        });
    }

    /// End-to-end proof that a multi-byte reply survives a chunked response
    /// whose boundaries land inside its characters.
    #[tokio::test]
    async fn send_message_streaming_keeps_multibyte_text_across_chunk_boundaries() {
        let (port, listener) = reserve_port();
        let cfg = test_config(port);
        // Every piece boundary falls inside the emoji or the CJK run.
        let pieces: Vec<Vec<u8>> = [
            "data: {\"choices\":[{\"delta\":{\"content\":\"héllo ",
            "🌍 ",
            "世界\"}}]}\n\ndata: [DONE]\n\n",
        ]
        .iter()
        .map(|s| s.as_bytes().to_vec())
        .collect();
        serve_chunked(listener, pieces).await;

        let result = send_message(&cfg, "hi", None, None, None, true, &[])
            .await
            .unwrap();
        assert_eq!(result.reply, "héllo 🌍 世界");
    }

    /// A non-event-stream response to a streaming request is an error, not an
    /// empty successful reply.
    #[tokio::test]
    async fn send_message_streaming_rejects_a_non_event_stream_content_type() {
        let (port, listener) = reserve_port();
        let cfg = test_config(port);
        serve_one(listener, |_req| {
            let body = "<html>gateway error</html>";
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\n\r\n{}",
                body.len(),
                body
            )
            .into_bytes()
        })
        .await;
        let err = send_message(&cfg, "hi", None, None, None, true, &[])
            .await
            .expect_err("an HTML error page must not look like an empty reply");
        assert!(format!("{err:#}").contains("text/event-stream"), "{err:#}");
    }

    /// A response with no content-type at all is tolerated; some proxies drop
    /// the header, and that alone shouldn't fail a working stream.
    #[tokio::test]
    async fn send_message_streaming_tolerates_a_missing_content_type() {
        let (port, listener) = reserve_port();
        let cfg = test_config(port);
        serve_one(listener, |_req| {
            let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n";
            format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{}",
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

    /// The real-world shape of a failed generation: Mirror emits the error
    /// envelope and *then* `[DONE]`, so the completion marker must not paper
    /// over the failure and return an empty successful answer.
    #[tokio::test]
    async fn send_message_streaming_fails_on_an_error_envelope_followed_by_done() {
        let (port, listener) = reserve_port();
        let cfg = test_config(port);
        serve_one(listener, |_req| {
            let sse = "data: {\"error\":{\"type\":\"server_error\",\"code\":\"upstream_failure\",\"message\":\"Generation failed\"}}\r\n\r\ndata: [DONE]\r\n\r\n";
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{}",
                sse.len(),
                sse
            )
            .into_bytes()
        })
        .await;
        let err = send_message(&cfg, "hi", None, None, None, true, &[])
            .await
            .expect_err("a failed generation must not report an empty success");
        let message = format!("{err:#}");
        assert!(message.contains("Generation failed"), "{message}");
    }

    /// A stream that ends without `[DONE]`, but with real content already
    /// printed, is a truncation - and the error says how much arrived.
    #[tokio::test]
    async fn send_message_streaming_reports_how_much_of_a_truncated_reply_arrived() {
        let (port, listener) = reserve_port();
        let cfg = test_config(port);
        serve_one(listener, |_req| {
            let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\r\n\r\n";
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{}",
                sse.len(),
                sse
            )
            .into_bytes()
        })
        .await;
        let err = send_message(&cfg, "hi", None, None, None, true, &[])
            .await
            .expect_err("a truncated stream must fail");
        let message = format!("{err:#}");
        assert!(message.contains("7 bytes of reply received"), "{message}");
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
