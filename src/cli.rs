use anyhow::{Result, bail};
use clap::Parser;
use std::io::{IsTerminal, Read, Write};
use std::process::Command;

use crate::client;
use crate::config::Config;
use crate::state::StateFile;

/// cm - a non-interactive CLI for persistent GPT conversations against a
/// Mirror (chatgpt-mirror) OpenAI-compatible chat-completions API.
///
/// By default, the first run starts a new conversation thread and every
/// run after that continues it - no flags needed. Pass -n/--new to start a
/// fresh thread deliberately (e.g. to change topic).
#[derive(Parser, Debug)]
#[command(name = "cm", version, about, long_about = None)]
pub struct Cli {
    /// The message to send. If omitted, cm reads the message from stdin
    /// (so `echo "hi" | cm` and `cm < prompt.txt` both work).
    #[arg(trailing_var_arg = true)]
    pub message: Vec<String>,

    /// Start a brand-new conversation thread instead of continuing the
    /// previous one. Only affects the named thread (see --thread).
    #[arg(short = 'n', long)]
    pub new: bool,

    /// Named thread to use, so you can keep several independent persistent
    /// conversations going at once. Defaults to CM_THREAD or "default".
    #[arg(short = 't', long)]
    pub thread: Option<String>,

    /// Model (or gizmo/project id) to use for this message. Defaults to
    /// CM_MODEL or "auto".
    #[arg(short = 'm', long)]
    pub model: Option<String>,

    /// System prompt to seed a brand-new conversation with. Only sent when
    /// this call actually starts a new thread (first run, or with --new).
    #[arg(short = 's', long)]
    pub system: Option<String>,

    /// Disable streaming output; print the full reply once it's ready.
    #[arg(long)]
    pub no_stream: bool,

    /// Print the thread's conversation id to stderr after the reply.
    #[arg(long)]
    pub show_id: bool,

    /// Treat the assistant response as shell commands: print it to stderr and execute it
    /// immediately using the current user's $SHELL without prompting.
    #[arg(short = 'e', long)]
    pub exec: bool,

    /// Print additional execution diagnostics to stderr.
    #[arg(short = 'v', long)]
    pub verbose: bool,

    /// Write execution-mode source for the Bash integration instead of spawning a shell.
    #[arg(long, hide = true)]
    pub shell_output: Option<std::path::PathBuf>,

    /// Forget the stored conversation id for a thread (use --thread to pick
    /// which one; defaults to the default thread) and exit without sending
    /// anything. Equivalent to guaranteeing the *next* call starts fresh.
    #[arg(long)]
    pub reset: bool,

    /// List all known threads and their stored conversation ids, then exit.
    #[arg(long)]
    pub list_threads: bool,

    /// Attach a file to this message (images are sent as vision input,
    /// anything else as a generic file attachment). The mime type is
    /// guessed from the file's extension - the same (naive) thing ChatGPT's
    /// own UI does. Repeatable: pass -f/--file multiple times to attach
    /// several files to the same turn; combine freely with -F/--filemagic.
    #[arg(short = 'f', long = "file", value_name = "PATH")]
    pub file: Vec<std::path::PathBuf>,

    /// Same as -f/--file, except the mime type is determined from the
    /// file's actual content (magic bytes) via the system `file` command,
    /// ignoring its extension entirely - so a mismatched or missing
    /// extension still attaches as what the file really is (or, just as
    /// deliberately, lets you attach something AS a different type than
    /// its extension would suggest). Repeatable, and combinable with -f.
    #[arg(short = 'F', long = "filemagic", value_name = "PATH")]
    pub filemagic: Vec<std::path::PathBuf>,
}

/// Resolves the message text to send: the trailing CLI args joined with
/// spaces if any were given, otherwise stdin (unless attachments alone
/// make an empty message acceptable, or stdin is a terminal, in which case
/// this errors rather than hanging waiting for interactive input).
///
/// Pulled out of `run` as a pure function (no real stdin/tty access) so
/// every branch - args present, attachments-only, piped stdin, empty
/// stdin, and the "stdin is a terminal" guard - is unit-testable without
/// spawning the actual binary or a real pty. `read_stdin` is only called
/// when it's actually needed (args empty, not a terminal).
pub fn resolve_message(
    args: &[String],
    has_attachments: bool,
    stdin_is_terminal: bool,
    read_stdin: impl FnOnce() -> Result<String>,
) -> Result<String> {
    let message = if !args.is_empty() {
        args.join(" ")
    } else if has_attachments {
        String::new()
    } else {
        if stdin_is_terminal {
            bail!(
                "no message given and stdin is a terminal - pass a message, e.g. `cm what's up`, or pipe one in"
            );
        }
        read_stdin()?.trim().to_string()
    };
    if message.is_empty() && !has_attachments {
        bail!("empty message - nothing to send");
    }
    Ok(message)
}

/// Builds the -e/--exec turn's actual message text: the user's request,
/// followed by the exec prompt template (with `{shell}` substituted), plus
/// an extra clause when writing shell-output source (`--shell-output`)
/// rather than spawning a shell directly. Pulled out as a pure function so
/// both branches of `shell_output_requested` are trivially unit-testable.
pub fn build_exec_message(
    message: &str,
    exec_prompt_template: &str,
    shell: &str,
    shell_output_requested: bool,
) -> String {
    let execution_context = if shell_output_requested {
        "\n\nThe generated program will be sourced in the user's current Bash shell. Preserve requested changes to the working directory, variables, and functions. For routine failure use return, not exit; invoke programs normally rather than using exec. Do not exit or replace the interactive shell unless explicitly requested."
    } else {
        ""
    };
    format!(
        "{}\n\n{}{}",
        message,
        exec_prompt_template.replace("{shell}", shell),
        execution_context
    )
}

/// Formats a -v/--verbose attachment log line. Pulled out as a pure
/// function purely so both MimeSource branches get direct unit coverage
/// without needing to actually attach a file end-to-end.
pub fn attachment_log_line(attachment: &client::Attachment) -> String {
    let via = match attachment.mime_source {
        client::MimeSource::Extension => "by extension",
        client::MimeSource::Magic => "by magic bytes",
    };
    format!(
        "cm: attaching {} as {} ({via})",
        attachment.file_name, attachment.mime_type
    )
}

pub async fn run(cli: Cli) -> Result<()> {
    let cfg = Config::load()?;
    let thread = cli.thread.clone().unwrap_or_else(|| cfg.thread.clone());

    // Serialize all state read/modify/write operations across concurrent cm invocations.
    let _state_lock = crate::state::lock(&cfg.state_dir, &thread)?;
    let mut state = StateFile::load(&cfg.state_dir)?;

    if cli.list_threads {
        let threads = state.list_threads();
        if threads.is_empty() {
            eprintln!("(no threads yet)");
        } else {
            for (name, id) in threads {
                println!("{name}\t{}", id.unwrap_or("(new)"));
            }
        }
        return Ok(());
    }

    if cli.reset {
        state.clear(&thread);
        state.save(&cfg.state_dir)?;
        eprintln!("cm: cleared thread '{thread}' - next message starts a new conversation");
        return Ok(());
    }

    let attachments = cli
        .file
        .iter()
        .map(|path| client::Attachment::read(path))
        .chain(
            cli.filemagic
                .iter()
                .map(|path| client::Attachment::read_magic(path)),
        )
        .collect::<Result<Vec<_>>>()?;
    if cli.verbose {
        for attachment in &attachments {
            eprintln!("{}", attachment_log_line(attachment));
        }
    }

    let message = resolve_message(
        &cli.message,
        !attachments.is_empty(),
        std::io::stdin().is_terminal(),
        || {
            let mut input = String::new();
            std::io::stdin()
                .read_to_string(&mut input)
                .map_err(|e| anyhow::anyhow!("reading stdin: {e}"))?;
            Ok(input)
        },
    )?;

    let mut existing_conversation_id = if cli.new {
        None
    } else {
        state.conversation_id(&thread).map(|s| s.to_string())
    };
    let is_new_thread = existing_conversation_id.is_none();

    // Mirror's API starts spewing a lot of automatic first-turn output (file
    // loading/searching, etc.) when a brand-new conversation is opened
    // against a Custom GPT/gizmo or a Project. In -e/--exec mode that output
    // would get executed as shell commands, which we don't want. So when
    // we're both starting a new thread AND running with -e/--exec, do a
    // harmless priming turn first (just saying "Hello") to absorb that
    // automatic output, then send the real message as a follow-up in the
    // same (now-established) conversation.
    if is_new_thread && cli.exec {
        if cli.verbose {
            eprintln!(
                "cm: starting a new conversation with -e/--exec - sending an initial \"Hello\" turn first to absorb the API's automatic first-turn output"
            );
        }
        // No system prompt here - it belongs on the real message below,
        // localized to the turn where -e's execution instructions actually
        // live, not on this throwaway priming turn.
        let priming =
            client::send_message(&cfg, "Hello", None, None, cli.model.as_deref(), false, &[])
                .await?;
        if let Some(id) = priming.conversation_id {
            existing_conversation_id = Some(id);
        }
    }

    let message = if cli.exec {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "unknown".to_string());
        let prompts = crate::config::Prompts::load(&cfg.state_dir)?;
        build_exec_message(&message, &prompts.exec, &shell, cli.shell_output.is_some())
    } else {
        message
    };

    // Streaming is disabled in exec mode so only complete responses are executed.
    let stream = !cli.exec && !cli.no_stream && cfg.stream;

    let result = client::send_message(
        &cfg,
        &message,
        if is_new_thread {
            cli.system.as_deref()
        } else {
            None
        },
        existing_conversation_id.as_deref(),
        cli.model.as_deref(),
        stream,
        &attachments,
    )
    .await?;

    if cli.exec {
        eprintln!("{}", result.reply);
        std::io::stderr().flush().ok();

        let shell = std::env::var("SHELL").unwrap_or_else(|_| "sh".to_string());
        if cli.verbose {
            if cli.shell_output.is_some() {
                eprintln!("cm: preparing assistant response for the current Bash shell");
            } else {
                eprintln!("cm: executing assistant response with {shell}");
            }
        }
        if cli.shell_output.is_none() {
            Command::new(&shell)
                .arg("-c")
                .arg(&result.reply)
                .status()
                .map_err(|e| anyhow::anyhow!("executing shell command: {e}"))?;
        }
    } else {
        // Deliberately not `println!`: those macros panic outright when stdout
        // is a closed pipe, which is exactly what `cm ... | head` produces.
        // The SSE reader already treats a vanished consumer as "the consumer
        // got what it asked for", so this trailing newline has to be just as
        // forgiving - while any other write failure is still a real failure
        // and gets reported.
        let mut out = std::io::stdout().lock();
        let written = if !stream {
            out.write_all(result.reply.as_bytes())
        } else if !result.reply.ends_with('\n') {
            out.write_all(b"\n")
        } else {
            Ok(())
        };
        match written.and_then(|()| out.flush()) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => {}
            Err(err) => return Err(anyhow::anyhow!("writing the reply to stdout: {err}")),
        }
    }

    if let Some(id) = &result.conversation_id {
        state.set_conversation_id(&thread, id.clone());
        state.save(&cfg.state_dir)?;
        if cli.show_id {
            eprintln!("cm: thread '{thread}' -> {id}");
        }
    }

    // Publish source only after the request and state persistence have succeeded.
    if cli.exec
        && let Some(path) = &cli.shell_output
    {
        std::fs::write(path, &result.reply)?;
    }

    Ok(())
}

#[cfg(test)]
#[coverage(off)]
mod tests {
    use super::*;

    #[test]
    fn resolve_message_uses_args_when_given() {
        let args = vec!["hello".to_string(), "world".to_string()];
        let msg =
            resolve_message(&args, false, false, || unreachable!("must not read stdin")).unwrap();
        assert_eq!(msg, "hello world");
    }

    #[test]
    fn resolve_message_allows_empty_when_attachments_present() {
        let msg =
            resolve_message(&[], true, false, || unreachable!("must not read stdin")).unwrap();
        assert_eq!(msg, "");
    }

    #[test]
    fn resolve_message_reads_stdin_when_no_args() {
        let msg = resolve_message(&[], false, false, || Ok("  piped in  \n".to_string())).unwrap();
        assert_eq!(msg, "piped in");
    }

    #[test]
    fn resolve_message_rejects_terminal_stdin_with_no_args() {
        let err =
            resolve_message(&[], false, true, || unreachable!("must not read stdin")).unwrap_err();
        assert!(err.to_string().contains("stdin is a terminal"));
    }

    #[test]
    fn resolve_message_rejects_empty_stdin_with_no_attachments() {
        let err = resolve_message(&[], false, false, || Ok(String::new())).unwrap_err();
        assert!(err.to_string().contains("empty message"));
    }

    #[test]
    fn resolve_message_propagates_stdin_read_errors() {
        let err = resolve_message(&[], false, false, || Err(anyhow::anyhow!("boom"))).unwrap_err();
        assert_eq!(err.to_string(), "boom");
    }

    #[test]
    fn build_exec_message_without_shell_output() {
        let out = build_exec_message("do the thing", "Shell is {shell}.", "/bin/zsh", false);
        assert_eq!(out, "do the thing\n\nShell is /bin/zsh.");
    }

    #[test]
    fn build_exec_message_with_shell_output_appends_context() {
        let out = build_exec_message("do the thing", "Shell is {shell}.", "/bin/bash", true);
        assert!(out.contains("Shell is /bin/bash."));
        assert!(out.contains("sourced in the user's current Bash shell"));
    }

    #[test]
    fn attachment_log_line_reports_extension_source() {
        let attachment = client::Attachment {
            file_name: "cat.png".to_string(),
            mime_type: "image/png".to_string(),
            mime_source: client::MimeSource::Extension,
            data: vec![],
        };
        assert_eq!(
            attachment_log_line(&attachment),
            "cm: attaching cat.png as image/png (by extension)"
        );
    }

    #[test]
    fn attachment_log_line_reports_magic_source() {
        let attachment = client::Attachment {
            file_name: "mystery.bin".to_string(),
            mime_type: "application/octet-stream".to_string(),
            mime_source: client::MimeSource::Magic,
            data: vec![],
        };
        assert_eq!(
            attachment_log_line(&attachment),
            "cm: attaching mystery.bin as application/octet-stream (by magic bytes)"
        );
    }
}
