//! Private evidence for noninteractive, policy-eligible local fallbacks.

use rota::launch::atomic_write;
use rota::slots::{SECOND, Signals, now_ns};
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub(crate) fn status(command: &mut Command) -> io::Result<ExitStatus> {
    Signals::local()?.run_local(command, |_| {})
}

fn copy_output(
    mut input: impl Read + AsFd,
    mut log: File,
    stderr: bool,
    done: &AtomicBool,
) -> io::Result<bool> {
    let flags = rustix::fs::fcntl_getfl(&input)?;
    rustix::fs::fcntl_setfl(&input, flags | rustix::fs::OFlags::NONBLOCK)?;
    let mut remaining = None;
    let mut complete = true;
    let mut buffer = [0u8; 16384];
    loop {
        if remaining.is_none() && done.load(Ordering::Acquire) {
            // Drain foreground bytes, without waiting on detached descendants' open pipes.
            let available = rustix::io::ioctl_fionread(&input)? as i32;
            remaining = Some(available.max(0) as usize);
        }
        let limit = remaining.unwrap_or(buffer.len()).min(buffer.len());
        if limit == 0 {
            return Ok(complete);
        }
        match input.read(&mut buffer[..limit]) {
            Ok(0) => return Ok(complete),
            Ok(count) => {
                complete &= log.write_all(&buffer[..count]).is_ok();
                if stderr {
                    let _ = io::stderr().write_all(&buffer[..count]);
                } else {
                    let _ = io::stdout().write_all(&buffer[..count]);
                }
                if let Some(remaining) = &mut remaining {
                    *remaining -= count;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn run(
    root: &Path,
    command: &mut Command,
    reason: &str,
    tree: Option<&str>,
    program: &str,
) -> io::Result<ExitStatus> {
    if io::stdin().is_terminal() || io::stdout().is_terminal() || io::stderr().is_terminal() {
        return status(command);
    }
    let mut signals = Signals::local()?;
    let run_id = rota::run::random().map_err(|_| io::Error::other("cannot create run identity"))?;
    rota::slots::private::directory(&root.join("runs"), super::NOUN).map_err(io::Error::other)?;
    let directory = root.join("runs").join(&run_id);
    rota::slots::private::directory(&directory, super::NOUN).map_err(io::Error::other)?;
    let log = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(directory.join("output.log"))?;
    let started = now_ns() / SECOND;
    let mut receipt = serde_json::json!({
        "schema": 1, "run_id": run_id, "pid": std::process::id(), "where": "local",
        "phase": "running", "fallback_reason": reason, "started": started,
        "tree": tree, "exit_code": null, "output_complete": false
    });
    let receipt_path = directory.join("receipt.json");
    atomic_write(&receipt_path, &serde_json::to_vec(&receipt)?)?;
    signals.notice(format!(
        "{program} slot: local output {}\n",
        directory.join("output.log").display()
    ));
    let mut complete = false;
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let done = AtomicBool::new(false);
    let status = std::thread::scope(|scope| {
        let stderr_log = log.try_clone()?;
        let mut copies = None;
        let result = signals.run_local(command, |child| {
            let stdout = child.stdout.take().unwrap();
            let stderr = child.stderr.take().unwrap();
            copies = Some((
                scope.spawn(|| copy_output(stdout, log, false, &done)),
                scope.spawn(|| copy_output(stderr, stderr_log, true, &done)),
            ));
        });
        done.store(true, Ordering::Release);
        if let Some((stdout, stderr)) = copies {
            let stdout = stdout.join();
            let stderr = stderr.join();
            complete = matches!(stdout, Ok(Ok(true))) && matches!(stderr, Ok(Ok(true)));
        } else {
            complete = result.is_ok();
        }
        result
    });
    receipt["phase"] = "complete".into();
    receipt["duration_seconds"] = (now_ns() / SECOND).saturating_sub(started).into();
    receipt["output_complete"] = complete.into();
    if let Ok(status) = &status {
        receipt["exit_code"] = rota::slots::exit_code(*status).into();
    }
    if let Err(error) = atomic_write(&receipt_path, &serde_json::to_vec(&receipt)?) {
        let _ = writeln!(
            io::stderr(),
            "{program} slot: cannot finish local receipt: {error}"
        );
    }
    if !complete {
        let _ = writeln!(
            io::stderr(),
            "{program} slot: local output recording incomplete"
        );
    }
    status
}
