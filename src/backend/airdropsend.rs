//! AirDrop send jobs stream bounded NDJSON from the bundled CLI.
#[path = "airdropsession.rs"]
mod session;
use crate::backend::menu_actions::Selected;
use crate::backend::opsreq::OpMsg;
use flea::ui_logic_send_share::airdrop::{self, Verdict};
use flea::ui_logic_send_share::omdrop::{self, Stack, Tool};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::Duration;

// Omdrop teardown after cancel can take up to 75 s for radio handback; allow 150 s before sweeping the session.
const OMDROP_CANCEL_GRACE: Duration = Duration::from_secs(150);
const SIGNAL_EXIT_BASE: i32 = 128;
const KEPT_MAX: usize = 16 * 1024;

pub(crate) struct Send {
    // The discovered device handle.
    pub peer: String,
    pub paths: Vec<String>,
    pub request: usize,
    pub items: Vec<Selected>,
}

// Sample output: {"t":"airdropsent","id":4,"ok":false,"code":"declined","reason":""}
pub(crate) fn sent_line(request: usize, code: &str, reason: &str) -> String {
    format!(
        r#"{{"t":"airdropsent","id":{},"ok":{},"code":"{}","reason":"{}"}}"#,
        request,
        code == "delivered",
        code,
        crate::json::escape(reason)
    )
}

fn read_events(
    stdout: impl std::io::Read,
    id: usize,
    total: usize,
    file: String,
    tx: Sender<OpMsg>,
) -> Option<(String, String)> {
    let mut result = None;
    airdrop::lines(stdout, airdrop::EVENT_LIMIT, |line| {
        if let Some((bytes, total_bytes)) = airdrop::progress(line) {
            let _ = tx.send(OpMsg::JobEntries {
                id,
                done: 0,
                total,
                file: file.clone(),
                bytes,
                total_bytes,
                item_bytes: bytes,
            });
        } else if airdrop::event(line, "sent").is_some() {
            result = Some(("delivered".into(), String::new()));
        } else if let Some(failed) = airdrop::failure(line) {
            result = Some(failed);
        }
    });
    result
}

#[cfg(test)]
pub(crate) fn run(
    program: Option<String>,
    id: usize,
    send: &Send,
    cancel: &AtomicBool,
    tx: &Sender<OpMsg>,
) -> (String, String) {
    let tool = program.map(|path| Tool {
        stack: Stack::Flea,
        path,
    });
    run_tool(tool, id, send, cancel, tx)
}

pub(crate) fn run_tool(
    tool: Option<Tool>,
    id: usize,
    send: &Send,
    cancel: &AtomicBool,
    tx: &Sender<OpMsg>,
) -> (String, String) {
    if cancel.load(Ordering::Relaxed) {
        return ("cancelled".into(), String::new());
    }
    let Some(Tool {
        stack,
        path: program,
    }) = tool
    else {
        return ("missing".into(), String::new());
    };
    let argv = match stack {
        Stack::Flea => {
            if !airdrop::is_peer(&send.peer) {
                return ("stale".into(), String::new());
            }
            airdrop::send_argv(&program, &send.peer, &send.paths)
        }
        Stack::Omdrop => {
            if send.peer.is_empty() {
                return ("stale".into(), String::new());
            }
            omdrop::send_argv(&program, &send.peer, &send.paths)
        }
    };
    let mut command = crate::backend::locale::command(&*flea::bytename::text_name(&argv[0]));
    command
        .args(flea::bytename::args(&argv[1..]))
        .stdin(Stdio::null())
        .stdout(match stack {
            Stack::Flea => Stdio::piped(),
            Stack::Omdrop => Stdio::null(),
        })
        .stderr(Stdio::piped());
    let mut child = match session::spawn(&mut command) {
        Ok(child) => child,
        Err(error) => return ("failed".into(), crate::error::io_message(&error)),
    };
    let file = send
        .paths
        .first()
        .map(|p| p.rsplit('/').next().unwrap_or(p).to_string())
        .unwrap_or_default();
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let total = send.paths.len();
    let events = stdout.map(|stdout| {
        let file = file.clone();
        let progress = tx.clone();
        std::thread::spawn(move || read_events(stdout, id, total, file, progress))
    });
    let progress = tx.clone();
    let diagnostics = std::thread::spawn(move || match (stack, stderr) {
        (Stack::Flea, Some(stderr)) => read_flea_stderr(stderr),
        (Stack::Omdrop, Some(stderr)) => read_omdrop_stderr(stderr, id, total, &file, &progress),
        (_, None) => String::new(),
    });
    let grace = match stack {
        Stack::Flea => session::CANCEL_GRACE,
        Stack::Omdrop => OMDROP_CANCEL_GRACE,
    };
    let status = session::wait(child, cancel, grace);
    let result = events.and_then(|handle| handle.join().ok().flatten());
    let diagnostics = diagnostics.join().unwrap_or_default();
    match stack {
        Stack::Flea => match (status, result) {
            (Ok((status, _)), Some((code, reason))) if status.success() && code == "delivered" => {
                (code, reason)
            }
            (Ok((_, true)), _) => ("cancelled".into(), String::new()),
            (Ok((status, false)), Some((code, reason)))
                if (code == "delivered") == status.success() =>
            {
                (code, reason)
            }
            (Err(error), _) => ("failed".into(), crate::error::io_message(&error)),
            _ => ("failed".into(), diagnostics),
        },
        Stack::Omdrop => match status {
            Ok((_, true)) => ("cancelled".into(), String::new()),
            Ok((status, false)) => {
                use std::os::unix::process::ExitStatusExt;
                let code = status
                    .code()
                    .or_else(|| status.signal().map(|s| SIGNAL_EXIT_BASE + s))
                    .unwrap_or(-1);
                match omdrop::verdict(&diagnostics, code) {
                    Verdict::Delivered => ("delivered".into(), String::new()),
                    Verdict::Declined => ("declined".into(), String::new()),
                    Verdict::Failed(reason) => ("failed".into(), reason),
                }
            }
            Err(error) => ("failed".into(), crate::error::io_message(&error)),
        },
    }
}

fn read_flea_stderr(stderr: impl std::io::Read) -> String {
    let mut kept = String::new();
    airdrop::lines(stderr, airdrop::DIAGNOSTIC_LIMIT, |line| {
        let why = airdrop::reason(line);
        if !why.is_empty() {
            kept = why;
        }
    });
    kept
}

// Omdrop writes upload progress as "\r<sent> / <total> bytes" on stderr; split on both \r and \n.
fn read_omdrop_stderr(
    mut stderr: impl std::io::Read,
    id: usize,
    total: usize,
    file: &str,
    tx: &Sender<OpMsg>,
) -> String {
    let mut kept = String::new();
    let mut step = Vec::new();
    let mut overflow = false;
    let mut buf = [0u8; 4096];
    let mut flush = |step: &mut Vec<u8>, overflow: &mut bool| {
        if !*overflow && !step.is_empty() {
            let text = String::from_utf8_lossy(step);
            if let Some((bytes, total_bytes)) = omdrop::progress(&text) {
                let _ = tx.send(OpMsg::JobEntries {
                    id,
                    done: 0,
                    total,
                    file: file.to_string(),
                    bytes,
                    total_bytes,
                    item_bytes: bytes,
                });
            } else if !text.trim().is_empty() {
                kept.push_str(&text);
                kept.push('\n');
                if let Some(over) = kept.len().checked_sub(KEPT_MAX) {
                    let cut = kept.as_bytes()[over..]
                        .iter()
                        .position(|&b| b == b'\n')
                        .map_or(kept.len(), |at| over + at + 1);
                    kept.drain(..cut);
                }
            }
        }
        step.clear();
        *overflow = false;
    };
    loop {
        match stderr.read(&mut buf) {
            Ok(0) => {
                flush(&mut step, &mut overflow);
                return kept;
            }
            Ok(n) => {
                for &byte in &buf[..n] {
                    if byte == b'\r' || byte == b'\n' {
                        flush(&mut step, &mut overflow);
                    } else if !overflow && step.len() < airdrop::DIAGNOSTIC_LIMIT {
                        step.push(byte);
                    } else {
                        overflow = true;
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => {
                flush(&mut step, &mut overflow);
                return kept;
            }
        }
    }
}

// The failed job's sentence in the jobs list; backend job reasons are English, as LocalSend's "Send cancelled." is.
fn job_reason(code: &str, reason: &str) -> String {
    match code {
        _ if !reason.is_empty() => reason.to_string(),
        // The backend holds only the device's handle; the window's status line names the device.
        "declined" => "The device declined the files.".into(),
        "cancelled" => "Send cancelled.".into(),
        "missing" => "The bundled flea-airdrop executable is missing.".into(),
        _ => "AirDrop could not finish the transfer.".into(),
    }
}

pub(crate) fn background(
    id: usize,
    send: Send,
    cancel: std::sync::Arc<AtomicBool>,
    tx: Sender<OpMsg>,
) {
    let sources: Vec<PathBuf> = send.paths.iter().map(flea::bytename::exact).collect();
    let (code, reason) =
        match crate::backend::menu_actions::validate_sources(Some(&send.items), &sources) {
            Ok(()) => run_tool(omdrop::discover(), id, &send, &cancel, &tx),
            Err(error) => ("stale".into(), error),
        };
    let ok = code == "delivered";
    let _ = tx.send(OpMsg::JobDone {
        id,
        failed: if ok {
            Vec::new()
        } else {
            super::failures(&send.items)
        },
        error: if ok {
            String::new()
        } else {
            job_reason(&code, &reason)
        },
        line: sent_line(send.request, &code, &reason),
    });
}

#[cfg(test)]
#[path = "airdropsend_tests.rs"]
mod tests;
