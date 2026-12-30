//! Rust-owned Codex app-server process transport.
//!
//! The protocol is newline-delimited JSON-RPC. This module does not interpret model prose; it
//! only establishes the configured session, delegates every approval decision to the native
//! authority, and persists bounded lifecycle facts.

use super::*;
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};

fn write_message(writer: &mut ChildStdin, message: &Value) -> Result<()> {
    serde_json::to_writer(&mut *writer, message)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

/// The most bytes one message line may hold, its newline included. A child that sends more,
/// or never sends a newline, is refused rather than buffered without bound.
const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// Reads one newline-terminated JSON-RPC line. A line longer than `MAX_MESSAGE_BYTES` is refused
/// once the cap is passed, so the reader never holds more than one byte past the cap. A refusal
/// leaves the stream mid-line: the caller ends the session rather than resynchronising.
fn read_message(reader: &mut impl BufRead) -> Result<Value> {
    let mut line = Vec::new();
    // One byte past the cap tells a line of exactly the cap apart from a longer one.
    let read = reader
        .by_ref()
        .take(MAX_MESSAGE_BYTES as u64 + 1)
        .read_until(b'\n', &mut line)?;
    if read == 0 {
        return Err(HarnessError::invalid(
            "Codex app-server closed stdout before the managed turn completed",
        ));
    }
    if line.len() > MAX_MESSAGE_BYTES {
        return Err(HarnessError::invalid(format!(
            "Codex app-server message exceeds {MAX_MESSAGE_BYTES} bytes without its end"
        )));
    }
    serde_json::from_slice(&line).map_err(HarnessError::from)
}

fn response_matches(message: &Value, expected: i64) -> bool {
    message.get("id").and_then(Value::as_i64) == Some(expected)
}

fn thread_id_from_start(result: &Value) -> Result<&str> {
    result
        .get("thread")
        .and_then(|thread| thread.get("id"))
        .and_then(Value::as_str)
        .or_else(|| result.get("threadId").and_then(Value::as_str))
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| {
            HarnessError::invalid("Codex thread/start response did not include a thread id")
        })
}

fn dispatch(
    writer: &mut ChildStdin,
    repo_root: &Path,
    task_id: &str,
    message: &Value,
    thread_bound: bool,
) -> Result<bool> {
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return Ok(false);
    };
    let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
    match method {
        "item/commandExecution/requestApproval"
        | "item/fileChange/requestApproval"
        | "item/permissions/requestApproval" => {
            let request_id = message
                .get("id")
                .ok_or_else(|| HarnessError::invalid("Codex approval request has no id"))?;
            let decision = decide_codex_app_server_approval(repo_root, task_id, method, &params)?;
            write_message(
                writer,
                &json!({"jsonrpc": "2.0", "id": request_id, "result": {"decision": decision.decision}}),
            )?;
        }
        "thread/started" | "turn/started" | "item/started" | "item/completed"
        | "turn/completed" => {
            // The server can emit thread/started before its thread/start response. The bind is
            // the durable start receipt, so never record an event before it is bound.
            if thread_bound {
                let receipt = record_codex_app_server_event(repo_root, task_id, method, &params)?;
                if method == "turn/completed" && receipt.turn_status.as_deref() == Some("failed") {
                    let class = receipt.turn_error_class.as_deref().unwrap_or("unknown");
                    return Err(HarnessError::invalid(format!(
                        "Codex app-server managed turn failed ({class}); task remains blocked for diagnosis or resume"
                    )));
                }
            }
            return Ok(method == "turn/completed");
        }
        _ => {}
    }
    Ok(false)
}

fn wait_for_response(
    reader: &mut impl BufRead,
    writer: &mut ChildStdin,
    repo_root: &Path,
    task_id: &str,
    expected_id: i64,
    thread_bound: bool,
) -> Result<Value> {
    loop {
        let message = read_message(reader)?;
        if response_matches(&message, expected_id) {
            if let Some(error) = message.get("error") {
                return Err(HarnessError::invalid(format!(
                    "Codex app-server request {expected_id} failed: {error}"
                )));
            }
            return message.get("result").cloned().ok_or_else(|| {
                HarnessError::invalid(format!(
                    "Codex app-server request {expected_id} returned no result"
                ))
            });
        }
        let _ = dispatch(writer, repo_root, task_id, &message, thread_bound)?;
    }
}

fn spawn(command: &str) -> Result<Child> {
    let executable = resolve_executable(command)?;
    #[cfg(windows)]
    let mut process = {
        let batch_shim = executable.to_ascii_lowercase().ends_with(".cmd")
            || executable.to_ascii_lowercase().ends_with(".bat");
        if batch_shim {
            // A batch shim is not a PE executable. `cmd /d /s /c` is the documented Windows
            // launcher and is intentionally used only for the concrete PATH-resolved shim; model
            // input never becomes part of this command line.
            let mut cmd = Command::new("cmd");
            // Command's normal Windows escaping changes the leading command quote into a literal
            // backslash for cmd.exe. Keep this fixed, PATH-resolved invocation raw instead; no
            // model or user input is interpolated here.
            cmd.raw_arg(format!(
                "/d /s /c \"\"{}\" app-server --listen stdio://\"",
                executable.replace('"', "\"\"")
            ));
            cmd
        } else {
            let mut direct = Command::new(executable);
            direct.args(["app-server", "--listen", "stdio://"]);
            direct
        }
    };
    #[cfg(not(windows))]
    let mut process = {
        let mut direct = Command::new(executable);
        direct.args(["app-server", "--listen", "stdio://"]);
        direct
    };
    process
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(HarnessError::from)
}

/// `CreateProcess` does not apply PATHEXT to a bare program name as consistently as the
/// interactive Windows shell does. Resolve through the platform's standard `where` utility
/// before spawning so managed Codex can use a normal `codex.cmd` installation. On Unix the
/// bare command remains deliberate: `Command` performs the normal PATH lookup.
fn resolve_executable(command: &str) -> Result<String> {
    #[cfg(windows)]
    {
        let output = Command::new("where")
            .arg(command)
            .output()
            .map_err(HarnessError::from)?;
        if !output.status.success() {
            return Err(HarnessError::invalid(format!(
                "Codex app-server program `{command}` is not available on PATH"
            )));
        }
        let candidates = String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        candidates
            .into_iter()
            .find(|value| {
                let lower = value.to_ascii_lowercase();
                lower.ends_with(".exe")
                    || lower.ends_with(".cmd")
                    || lower.ends_with(".bat")
                    || lower.ends_with(".com")
            })
            .ok_or_else(|| {
                HarnessError::invalid(format!(
                    "Codex app-server program `{command}` was not returned by where as a Windows executable"
                ))
            })
    }
    #[cfg(not(windows))]
    {
        Ok(command.to_owned())
    }
}

/// Run exactly one governed app-server turn. `app_server_command` exists for the standalone
/// binary and test fixture; the N-API production entry point always passes `codex`.
pub fn run(
    repo_root: &Path,
    task_id: &str,
    prompt: Option<&str>,
    app_server_command: &str,
) -> Result<()> {
    let task = task_status(repo_root, task_id)?;
    let prepared = codex_app_server_run(repo_root, task_id)?;
    let workspace = prepared.workspace_path;
    let prompt = prompt.unwrap_or(&task.objective);
    let mut child = spawn(app_server_command)?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| HarnessError::invalid("Codex app-server stdin was unavailable"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| HarnessError::invalid("Codex app-server stdout was unavailable"))?;
    let mut stdout = BufReader::new(stdout);

    record_adapter_lifecycle(repo_root, task_id, "adapter_session_started", None)?;
    let result = (|| {
        write_message(
            &mut stdin,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"clientInfo": {"name": "icarus-harness", "version": "0.1"}, "capabilities": {"experimentalApi": true}}}),
        )?;
        wait_for_response(&mut stdout, &mut stdin, repo_root, task_id, 1, false)?;
        write_message(
            &mut stdin,
            &json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        )?;
        let existing = codex_app_server_resume_session(repo_root, task_id)?;
        // `on-request` permits ordinary workspace file changes without emitting a request,
        // which cannot satisfy a pre-action governed adapter. The documented `untrusted`
        // mode asks the Rust bridge before every action that needs authorization.
        let request = match existing.as_ref() {
            Some(session) => {
                json!({"jsonrpc": "2.0", "id": 2, "method": "thread/resume", "params": {"threadId": session.thread_id, "cwd": workspace, "approvalPolicy": "untrusted", "approvalsReviewer": "user", "sandbox": "workspace-write", "developerInstructions": "This is a governed ICARUS task. The Rust harness controls authorization, verification, and sealing."}})
            }
            None => {
                json!({"jsonrpc": "2.0", "id": 2, "method": "thread/start", "params": {"cwd": workspace, "approvalPolicy": "untrusted", "approvalsReviewer": "user", "sandbox": "workspace-write", "developerInstructions": "This is a governed ICARUS task. The Rust harness controls authorization, verification, and sealing."}})
            }
        };
        write_message(&mut stdin, &request)?;
        // A resume notification can arrive before its response. Do not accept it as evidence
        // until the Rust binding verifies that Codex returned the persisted thread id.
        let started = wait_for_response(&mut stdout, &mut stdin, repo_root, task_id, 2, false)?;
        let thread_id = thread_id_from_start(&started)?.to_owned();
        match existing {
            Some(_) => {
                resume_codex_app_server_thread(repo_root, task_id, &thread_id)?;
            }
            None => {
                bind_codex_app_server_thread(repo_root, task_id, &thread_id)?;
            }
        }
        write_message(
            &mut stdin,
            &json!({"jsonrpc": "2.0", "id": 3, "method": "turn/start", "params": {"threadId": thread_id, "approvalPolicy": "untrusted", "approvalsReviewer": "user", "cwd": workspace, "input": [{"type": "text", "text": prompt}]}}),
        )?;
        wait_for_response(&mut stdout, &mut stdin, repo_root, task_id, 3, true)?;
        loop {
            let message = read_message(&mut stdout)?;
            if dispatch(&mut stdin, repo_root, task_id, &message, true)? {
                break;
            }
        }
        Ok(())
    })();
    // App-server remains process-like after a turn; this child belongs solely to this governed
    // execution and must never leak into subsequent tasks.
    let _ = child.kill();
    let exit_code = child.wait().ok().and_then(|status| status.code());
    record_adapter_lifecycle(repo_root, task_id, "adapter_session_ended", exit_code)?;
    result
}

#[cfg(test)]
mod fuzz_line_parser {
    //! Seeded mutation fuzzing of `read_message` (F11). The Codex app-server is a child process,
    //! so every line it writes is untrusted input. Each mutated input is read from a byte slice,
    //! which is a BufRead, so the test also sees how far the reader advanced. A refusal is an
    //! ordinary answer; a panic or a hang is a failure. A read must stop at the first newline (or
    //! at the end of the input): a read that went past its line would swallow the next message.
    //! `ICARUS_FUZZ_ITERATIONS=n` multiplies the counts. A failing input is saved to the temp
    //! folder.

    use super::*;
    use std::fs;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::time::{Duration, Instant};

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n.max(1) as u64) as usize
        }
    }

    /// A response with nested values, and a server request that carries a command and a path.
    const SAMPLES: [&str; 2] = [
        r#"{"jsonrpc":"2.0","id":3,"result":{"thread":{"id":"thr_01","name":null},"items":[1,2.5,-3e2,true,"caf\u00e9"]}}"#,
        r#"{"jsonrpc":"2.0","method":"item/commandExecution/requestApproval","id":41,"params":{"threadId":"thr_01","itemId":"item_7","command":["git","status"],"cwd":"/work/repo"}}"#,
    ];

    /// Numbers and words that change what a JSON value means.
    const TOKENS: [&str; 8] = [
        "18446744073709551616",
        "1e400",
        "-0",
        "null",
        "\\u0000",
        "\"\"",
        "[[[[",
        "9223372036854775807",
    ];

    fn scale(base: usize) -> usize {
        base * std::env::var("ICARUS_FUZZ_ITERATIONS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1)
    }

    fn mutate(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
        let mut out = base.to_vec();
        for _ in 0..1 + rng.below(4) {
            let at = rng.below(out.len().max(1));
            match rng.below(10) {
                0 if !out.is_empty() => out[at] ^= 1 << rng.below(8),
                1 if !out.is_empty() => out[at] = rng.next() as u8,
                2 if !out.is_empty() => {
                    const SYNTAX: &[u8] = b"{}[]:,\"\\\n\r 0-.eE\0";
                    out[at] = SYNTAX[rng.below(SYNTAX.len())];
                }
                3 if !out.is_empty() => {
                    let width = (rng.below(12) + 1).min(out.len() - at);
                    let token = TOKENS[rng.below(TOKENS.len())];
                    out.splice(at..at + width, token.bytes());
                }
                4 => out.truncate(at),
                5 => out.extend((0..1 + rng.below(32)).map(|_| rng.next() as u8)),
                6 if !out.is_empty() => {
                    let len = 1 + rng.below(out.len() - at);
                    out.drain(at..at + len);
                }
                7 if !out.is_empty() => {
                    let len = 1 + rng.below(out.len() - at);
                    let copy = out[at..at + len].to_vec();
                    out.splice(at..at, copy);
                }
                8 => out.insert(at, b'\n'),
                _ => {}
            }
        }
        out
    }

    fn save(label: &str, i: usize, input: &[u8]) -> std::path::PathBuf {
        let saved = std::env::temp_dir().join(format!(
            "icarus-fuzz-codex-line-{}-{i}.bin",
            label.replace(|c: char| !c.is_ascii_alphanumeric(), "_")
        ));
        let _ = fs::write(&saved, input);
        saved
    }

    /// Returns how many lines the reader accepted.
    fn fuzz(label: &str, pristine: &[u8], count: usize) -> usize {
        let mut rng = Rng(0x51CE ^ label.len() as u64);
        let mut accepted = 0;
        for i in 0..count {
            let input = if i == 0 {
                pristine.to_vec()
            } else {
                mutate(&mut rng, pristine)
            };
            let started = Instant::now();
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                let mut rest: &[u8] = &input;
                let ok = read_message(&mut rest).is_ok();
                (ok, input.len() - rest.len())
            }));
            let took = started.elapsed();
            if outcome.is_err() || took > Duration::from_secs(2) {
                let saved = save(label, i, &input);
                panic!(
                    "{label}: {} at iteration {i}, input saved to {}",
                    if outcome.is_err() { "panic" } else { "hang" },
                    saved.display()
                );
            }
            let (ok, consumed) = outcome.unwrap_or((false, 0));
            let input_end = input
                .iter()
                .position(|&b| b == b'\n')
                .map_or(input.len(), |p| p + 1);
            if consumed != input_end {
                let saved = save(label, i, &input);
                panic!(
                    "{label}: the reader took {consumed} bytes at iteration {i}, its line is {input_end} bytes; input saved to {}",
                    saved.display()
                );
            }
            accepted += usize::from(ok);
        }
        eprintln!("[fuzz] {label}: {count} iterations, {accepted} accepted, no panic, no hang");
        accepted
    }

    #[test]
    fn fuzz_codex_app_server_line_parser() {
        for (n, sample) in SAMPLES.iter().enumerate() {
            let pristine = format!("{sample}\n").into_bytes();
            assert!(
                read_message(&mut &pristine[..]).is_ok(),
                "sample {n} must read"
            );
            fuzz(
                &format!("codex app-server line {n}"),
                &pristine,
                scale(2_000),
            );
        }
        assert!(
            read_message(&mut &b""[..]).is_err(),
            "an empty stream is refused"
        );
    }
}

#[cfg(test)]
mod line_cap {
    //! `read_message` takes at most `MAX_MESSAGE_BYTES` (plus one byte to see the end) from a
    //! child that never sends a newline, and refuses the line; a line of exactly the cap reads.
    use super::*;
    use std::io::{self, Cursor};

    /// A child that never sends a newline: it writes `x` forever and counts what was taken.
    struct Endless {
        taken: usize,
    }

    impl Read for Endless {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            buf.fill(b'x');
            self.taken += buf.len();
            Ok(buf.len())
        }
    }

    /// One JSON line of exactly `total` bytes, its newline included.
    fn line_of(total: usize) -> Vec<u8> {
        // `{"s":"` is 6 bytes, `"}` is 2, the newline is 1.
        let mut line = Vec::with_capacity(total);
        line.extend_from_slice(br#"{"s":""#);
        line.extend(std::iter::repeat(b'a').take(total - 9));
        line.extend_from_slice(br#""}"#);
        line.push(b'\n');
        assert_eq!(line.len(), total);
        line
    }

    #[test]
    fn a_line_without_its_end_is_refused_at_the_cap() {
        let mut reader = BufReader::with_capacity(8 * 1024, Endless { taken: 0 });
        let err = read_message(&mut reader).expect_err("an endless line is refused");
        assert!(err.to_string().contains("without its end"), "{err}");
        let taken = reader.get_ref().taken;
        assert!(
            taken <= MAX_MESSAGE_BYTES + 1 + 8 * 1024,
            "the reader took {taken} bytes from the child"
        );
    }

    #[test]
    fn a_line_of_exactly_the_cap_is_read() {
        let value = read_message(&mut Cursor::new(line_of(MAX_MESSAGE_BYTES)))
            .expect("a line of exactly the cap reads");
        assert_eq!(
            value["s"].as_str().map(str::len),
            Some(MAX_MESSAGE_BYTES - 9)
        );
    }

    #[test]
    fn a_line_one_byte_past_the_cap_is_refused() {
        let line = line_of(MAX_MESSAGE_BYTES + 1);
        assert!(read_message(&mut Cursor::new(line)).is_err());
    }
}
