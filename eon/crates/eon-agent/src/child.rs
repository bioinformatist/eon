//! Runs a short-lived check as the leader of its own process group, within a deadline and a
//! 1 MiB cap on the one stream it pipes. The child's exit decides: what the pipe holds then is
//! drained, so a descendant holding the pipe open never delays rota. The child stays unreaped
//! until the end, so its PID still names its group when the group is killed.

use rustix::process::{Pid, Signal, WaitId, WaitIdOptions};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

const MAX: usize = 1 << 20;
const TICK: Duration = Duration::from_millis(10);
/// How long rota waits for a process it killed to exit before giving up on it, so a process
/// stuck in uninterruptible I/O cannot hold rota up.
pub(crate) const REAP: Duration = Duration::from_secs(1);

pub enum Why {
    Spawn(io::Error),
    Timeout,
    TooLarge,
    Io(io::Error),
}

/// `problem`, then `and` and "still running after SIGKILL" when the child is not `gone`.
pub fn report(gone: bool, problem: &str, and: &str) -> String {
    match gone {
        true => problem.to_string(),
        false => format!("{problem}{and}still running after SIGKILL"),
    }
}

/// Runs `command` with stdin null, piping stderr when `stderr` and stdout otherwise (the other
/// is null). Returns its status and what the pipe held. Every return ends the group with `kill`;
/// an error says why, and whether the child is gone or outlived SIGKILL and was given up on.
pub fn run(
    command: &mut Command,
    limit: Duration,
    stderr: bool,
    kill: fn(&mut Child),
) -> Result<(ExitStatus, Vec<u8>), (Why, bool)> {
    run_with_clock(command, limit, stderr, false, kill, |_| Instant::now())
}

/// As `run` over stdout, but returns at the first whole line and ends the child there, so the
/// status says nothing then. Without a newline in what it returns, the child ended before one.
pub fn first_line(
    command: &mut Command,
    limit: Duration,
) -> Result<(ExitStatus, Vec<u8>), (Why, bool)> {
    run_with_clock(command, limit, false, true, kill_group, |_| Instant::now())
}

fn run_with_clock(
    command: &mut Command,
    limit: Duration,
    stderr: bool,
    line: bool,
    kill: fn(&mut Child),
    now: impl FnMut(&Child) -> Instant,
) -> Result<(ExitStatus, Vec<u8>), (Why, bool)> {
    let piped = |yes| if yes { Stdio::piped() } else { Stdio::null() };
    command.stdin(Stdio::null()).process_group(0);
    command.stdout(piped(!stderr)).stderr(piped(stderr));
    let mut child = command.spawn().map_err(|e| (Why::Spawn(e), true))?;
    let pipe = (child.stdout.take().map(OwnedFd::from)).or(child.stderr.take().map(OwnedFd::from));
    let gathered = gather(&child, pipe.map(File::from), limit, line, now);
    kill(&mut child);
    // A child ended at its first line may still be exiting, so its reap is bounded too.
    let gone = gather(&child, None, REAP, false, |_| Instant::now()).is_ok();
    let why = match gathered.map(|bytes| gone.then(|| child.wait().map(|st| (st, bytes)))) {
        Ok(Some(Ok(done))) => return Ok(done),
        Ok(Some(Err(e))) => Why::Io(e),
        Ok(None) => Why::Timeout,
        Err(why) => why,
    };
    Err((why, gone && child.wait().is_ok()))
}

/// SIGKILLs `child`'s group, and `child` in case it left it, only while `child` is unreaped so
/// its PID names only that group.
pub fn kill_group(child: &mut Child) {
    if exited(child).is_ok() {
        let _ = rustix::process::kill_process_group(Pid::from_child(child), Signal::KILL);
        let _ = child.kill();
    }
}

/// Whether `child` has exited, leaving it unreaped.
fn exited(child: &Child) -> io::Result<bool> {
    let flags = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    Ok(rustix::process::waitid(WaitId::Pid(Pid::from_child(child)), flags)?.is_some())
}

/// Reads `pipe` until `child` exits, or with `line` until a whole line, then returns what it held
/// within the deadline. The child stays unreaped. With no pipe, an observed exit still permits
/// reaping after the deadline.
fn gather(
    child: &Child,
    mut pipe: Option<File>,
    limit: Duration,
    line: bool,
    mut now: impl FnMut(&Child) -> Instant,
) -> Result<Vec<u8>, Why> {
    let (until, mut bytes) = (now(child).checked_add(limit), Vec::new());
    let collecting = pipe.is_some();
    if let Some(file) = &pipe {
        rustix::io::ioctl_fionbio(file, true).map_err(|e| Why::Io(e.into()))?;
    }
    loop {
        // Checked before the drain, so everything written before the exit is read below.
        let done = exited(child).map_err(Why::Io)?;
        if let Some(file) = &pipe {
            match file
                .take((MAX + 1 - bytes.len()) as u64)
                .read_to_end(&mut bytes)
            {
                Ok(_) => pipe = None,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(Why::Io(e)),
            }
        }
        let whole = line && bytes.get(..MAX).unwrap_or(&bytes).contains(&b'\n');
        if bytes.len() > MAX && !whole {
            return Err(Why::TooLarge);
        }
        if (collecting || !done) && until.is_some_and(|until| now(child) >= until) {
            return Err(Why::Timeout);
        }
        if done || whole {
            return Ok(bytes);
        }
        sleep(TICK);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_and_exit_must_be_observed_before_deadline() {
        let limit = Duration::from_secs(1);
        for elapsed in [limit - TICK, limit, limit + TICK] {
            let start = Instant::now();
            let mut times = [start, start + elapsed].into_iter();
            let result = run_with_clock(
                Command::new("sh").args(["-c", "printf ready"]),
                limit,
                false,
                false,
                |child| {
                    assert!(exited(child).unwrap());
                    kill_group(child);
                },
                |child| {
                    // Make exit and output ready without reaping or depending on scheduling.
                    let flags = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
                    assert!(
                        rustix::process::waitid(WaitId::Pid(Pid::from_child(child)), flags)
                            .unwrap()
                            .is_some()
                    );
                    times.next().unwrap()
                },
            );
            if elapsed < limit {
                let (status, bytes) = result.ok().unwrap();
                assert!(status.success());
                assert_eq!(bytes, b"ready");
            } else {
                assert!(matches!(result, Err((Why::Timeout, true))), "{elapsed:?}");
            }
        }
    }

    #[test]
    fn first_line_returns_early_and_collects_its_child() {
        let sh = |script: &str, ms| {
            let mut command = Command::new("sh");
            command.args(["-c", script]);
            first_line(&mut command, Duration::from_millis(ms))
        };
        // The shell names itself, then would run on far past the limit.
        let (status, bytes) = sh("echo $$; exec sleep 600", 30_000).ok().unwrap();
        assert!(!status.success());
        let pid = String::from_utf8(bytes).unwrap().trim().parse().unwrap();
        let gone = rustix::process::test_kill_process(Pid::from_raw(pid).unwrap());
        assert_eq!(gone, Err(rustix::io::Errno::SRCH));
        let (status, bytes) = sh("printf cut; exit 4", 30_000).ok().unwrap();
        assert_eq!((status.code(), &bytes[..]), (Some(4), &b"cut"[..]));
        assert!(sh("head -c 1048576 /dev/zero; echo", 30_000).is_err());
        let late = sh("printf cut; exec sleep 600", 50);
        assert!(matches!(late, Err((Why::Timeout, true))));
    }
}
