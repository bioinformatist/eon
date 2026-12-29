use crate::{platform::SlotSignals, slots::*};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::kill_process_group as kill_group;
use rustix::process::{Pid, Signal, WaitOptions, getpgid, getpgrp, kill_process, wait};

const CHILDREN: &str = "/proc/thread-self/children";

fn warn(pids: &HashSet<i32>) -> bool {
    // At most 12 bytes per positive i32 with separators, leaving 136 of Linux PIPE_BUF.
    let shown: Vec<_> = pids.iter().take(330).collect();
    let omitted = pids.len() - shown.len();
    let line = format!("slot: still alive after KILL: {shown:?} ({omitted} omitted)\n");
    let err = io::stderr();
    let mut fds = [PollFd::new(&err, PollFlags::OUT)];
    poll(&mut fds, Some(&Timespec::default())) == Ok(1)
        && fds[0].revents() == PollFlags::OUT
        && matches!(write_slot_stderr(line, None), Some(Ok(())))
}

pub(super) fn arm() -> Option<SlotSignals> {
    try_arm()?.ok()
}

pub(super) fn try_arm() -> Option<io::Result<SlotSignals>> {
    let status = fs::read_to_string("/proc/thread-self/status").ok()?;
    let pid = format!("NSpid:\t{}", process::id());
    let terminal = io::stdin().is_terminal()
        || io::stdout().is_terminal()
        || io::stderr().is_terminal()
        || match File::open("/dev/tty") {
            Ok(_) => true,
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) => false,
            Err(_) => return None,
        };
    (status.lines().any(|s| s == "Threads:\t1")
        && status.lines().any(|s| s == pid)
        && fs::read(CHILDREN).ok()?.is_empty())
    .then(|| SlotSignals::block(terminal).ok_or(io::ErrorKind::Unsupported.into()))
}

fn child_pids(text: &str) -> impl Iterator<Item = Pid> {
    text.split_whitespace()
        .filter_map(|s| Pid::from_raw(s.parse().ok().filter(|p| *p > 0)?))
}

pub struct LocalSignals(pub(super) Option<SlotSignals>);

impl LocalSignals {
    pub fn notice(&mut self, line: String) {
        slot_stderr(line, self.0.as_mut());
    }

    /// Only supervised headless commands own a private group.
    pub fn run_local(
        &mut self,
        cmd: &mut Command,
        capture: impl FnOnce(&mut process::Child),
    ) -> io::Result<ExitStatus> {
        let Some(signals) = &mut self.0 else {
            let mut child = cmd.spawn()?;
            capture(&mut child);
            return child.wait();
        };
        if !signals.terminal {
            cmd.process_group(0);
        }
        signals.run_with(cmd, capture)
    }
}

impl SlotSignals {
    pub(super) fn run(&mut self, cmd: &mut Command) -> io::Result<ExitStatus> {
        self.run_with(cmd, |_| {})
    }

    fn run_with(
        &mut self,
        cmd: &mut Command,
        started: impl FnOnce(&mut process::Child),
    ) -> io::Result<ExitStatus> {
        self.on_exec(cmd);
        if let Some(sig) = self.first.or_else(|| self.next(Some(0))) {
            return Ok(self.stop(sig));
        }
        let mut child = cmd.spawn()?;
        let leader = Pid::from_child(&child);
        started(&mut child);
        drop(child);
        // A terminal key can still be pending after we reap the command it reached.
        self.started = true;
        self.direct = (self.terminal || self.routed()).then_some(leader);
        loop {
            while let Ok(Some((pid, st))) = wait(WaitOptions::NOHANG) {
                if pid == leader && (st.exited() || st.signaled()) {
                    self.direct = None;
                    let status = ExitStatus::from_raw(st.as_raw());
                    if !self.routed() {
                        return Ok(status);
                    }
                    let pending = self.next_event(Some(0));
                    return Ok(self.cleanup(pending.map_or(Ok(status), Err)));
                }
            }
            if let Some(event) = self.next_event(None) {
                return Ok(self.cleanup(Err(event)));
            }
        }
    }

    pub(super) fn stop(&mut self, first: Signal) -> ExitStatus {
        self.cleanup(Err((first, false)))
    }

    fn cleanup(&mut self, result: Result<ExitStatus, (Signal, bool)>) -> ExitStatus {
        let key = matches!(result, Err((_, true)));
        let mut status = result.unwrap_or_else(|(sig, _)| {
            ExitStatus::from_raw(self.first.get_or_insert(sig).as_raw())
        });
        let mut signals = vec![(self.first.unwrap_or(Signal::TERM), key)];
        let until = Instant::now() + Duration::from_secs(60);
        let routed = self.routed();
        let scan_children = !self.terminal || routed;
        let mut sent = HashMap::<Pid, (usize, Option<Instant>)>::new();
        let mut warned = HashSet::new();
        loop {
            if !scan_children && self.direct.is_none() {
                return status;
            }
            match wait(WaitOptions::NOHANG) {
                Err(rustix::io::Errno::CHILD) => return status,
                Ok(Some((pid, st))) if st.exited() || st.signaled() => {
                    if self.direct == Some(pid) {
                        self.direct = None;
                    }
                    sent.remove(&pid);
                    continue;
                }
                Ok(Some(_)) => continue,
                _ => (),
            }
            // Only this thread reaps. Each child keeps its PID through this pass.
            let children = scan_children.then(|| fs::read_to_string(CHILDREN).unwrap_or_default());
            let mut survivors = HashSet::new();
            let adopted = children
                .iter()
                .flat_map(|s| child_pids(s))
                .filter(|&pid| Some(pid) != self.direct);
            let mut detached_only = children.as_ref().is_some_and(|s| !s.is_empty());
            for pid in self.direct.into_iter().chain(adopted) {
                // timeout changes group. Only a new session detaches an adopted worker.
                let sid = routed.then(|| crate::platform::session(pid.as_raw_pid()));
                if matches!(sid, Some(Ok(s)) if Some(s) != self.route_session) {
                    continue;
                }
                detached_only = false;
                if matches!(sid, Some(Err(_))) {
                    continue;
                }
                let leader = self.direct == Some(pid);
                let kill = if !self.terminal && leader && getpgid(Some(pid)) == Ok(pid) {
                    kill_group
                } else {
                    kill_process
                };
                let send = |sig| kill(pid, sig);
                let (n, killed) = sent.entry(pid).or_default();
                if Instant::now() >= until {
                    let _ = send(Signal::KILL);
                    if killed.get_or_insert_with(Instant::now).elapsed().as_secs() >= 5 {
                        survivors.insert(pid.as_raw_pid());
                    }
                } else {
                    // A new adoptee may have been born after a private broadcast.
                    for &(sig, key) in &signals[*n..] {
                        let headless_int = routed && !self.terminal && sig == Signal::INT;
                        let sig = if !leader && (key || headless_int) {
                            if key && getpgid(Some(pid)) == Ok(getpgrp()) {
                                continue;
                            }
                            Signal::TERM
                        } else {
                            sig
                        };
                        let _ = send(sig);
                        if routed {
                            let _ = send(Signal::CONT);
                        }
                    }
                    *n = signals.len();
                }
            }
            if detached_only {
                return status;
            }
            if survivors != warned && (survivors.is_empty() || warn(&survivors)) {
                warned = survivors;
            }
            if let Some(event @ (sig, _)) = self.next_event(Some(200_000_000)) {
                if self.first.is_none() {
                    self.first = Some(sig);
                    status = ExitStatus::from_raw(sig.as_raw());
                }
                // Forward repeats without growing the history replayed to new adoptees.
                if routed && signals.contains(&event) {
                    signals.retain(|&s| s != event);
                    for (n, _) in sent.values_mut() {
                        *n = signals.len();
                    }
                }
                if !signals.contains(&event) {
                    signals.push(event);
                }
            }
        }
    }
}
