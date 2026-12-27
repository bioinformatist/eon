use crate::{platform::SlotSignals, slots::*};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, Signal, WaitOptions, kill_process, wait};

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
        && rustix::io::write(err, line.as_bytes()) == Ok(line.len())
}

pub(super) fn arm() -> Option<SlotSignals> {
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
    .then(|| SlotSignals::block(terminal))?
}

impl SlotSignals {
    pub(super) fn run(&mut self, cmd: &mut Command) -> io::Result<ExitStatus> {
        self.on_exec(cmd);
        if let Some(sig) = self.next(Some(0)) {
            return Ok(self.stop(sig));
        }
        let leader = Pid::from_child(&cmd.spawn()?);
        // A terminal key can still be pending after we reap the command it reached.
        self.started = true;
        self.direct = self.terminal.then_some(leader);
        loop {
            while let Ok(Some((pid, st))) = wait(WaitOptions::NOHANG) {
                if pid == leader && (st.exited() || st.signaled()) {
                    self.direct = None;
                    return Ok(ExitStatus::from_raw(st.as_raw()));
                }
            }
            if let Some(sig) = self.next(None) {
                return Ok(self.stop(sig));
            }
        }
    }

    pub(super) fn stop(&mut self, first: Signal) -> ExitStatus {
        let first = *self.first.get_or_insert(first);
        let until = Instant::now() + Duration::from_secs(60);
        let mut signals = vec![first];
        let mut sent = HashMap::<Pid, (usize, Option<Instant>)>::new();
        let mut warned = HashSet::new();
        loop {
            if self.terminal && self.direct.is_none() {
                return ExitStatus::from_raw(first.as_raw());
            }
            match wait(WaitOptions::NOHANG) {
                Err(rustix::io::Errno::CHILD) => return ExitStatus::from_raw(first.as_raw()),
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
            let children =
                (!self.terminal).then(|| fs::read_to_string(CHILDREN).unwrap_or_default());
            let mut survivors = HashSet::new();
            let adopted = children
                .iter()
                .flat_map(|s| s.split_whitespace())
                .filter_map(|s| s.parse().ok())
                .filter(|p| *p > 0)
                .filter_map(Pid::from_raw);
            for pid in self.direct.into_iter().chain(adopted) {
                let (n, killed) = sent.entry(pid).or_default();
                if Instant::now() >= until {
                    let _ = kill_process(pid, Signal::KILL);
                    if killed.get_or_insert_with(Instant::now).elapsed().as_secs() >= 5 {
                        survivors.insert(pid.as_raw_pid());
                    }
                } else {
                    for &sig in &signals[*n..] {
                        let _ = kill_process(pid, sig);
                    }
                    *n = signals.len();
                }
            }
            if survivors != warned && (survivors.is_empty() || warn(&survivors)) {
                warned = survivors;
            }
            let next = self.next(Some(200_000_000));
            if let Some(sig) = next.filter(|s| !signals.contains(s)) {
                signals.push(sig);
            }
        }
    }
}
