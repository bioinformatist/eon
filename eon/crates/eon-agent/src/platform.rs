//! Operations without a behavior-equivalent safe std/rustix 1.1.4 API.
use rustix::process::{Pid, Signal, getpgid, getpgrp};
use std::fs::File;
use std::io::{self, Error};
use std::os::fd::{AsFd, AsRawFd, IntoRawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

pub(crate) static RUN_STOP: AtomicBool = AtomicBool::new(false);
pub(crate) static ROUTE_SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn request_stop(_: libc::c_int) {
    RUN_STOP.store(true, Ordering::SeqCst);
}

extern "C" fn cancel(signal: libc::c_int) {
    ROUTE_SIGNAL.store(signal, Ordering::Relaxed);
}

pub(crate) fn install_run_signals() {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: no safe handler-registration API exists; this handler only stores an atomic.
        unsafe { libc::signal(signal, request_stop as *const () as libc::sighandler_t) };
    }
}

pub struct SlotSignals {
    set: libc::sigset_t,
    mask: libc::sigset_t,
    child: libc::sigaction,
    previous: Option<Pid>,
    pub(crate) terminal: bool,
    pub(crate) route_session: Option<libc::pid_t>,
    pub(crate) started: bool,
    session_leader: bool,
    pub(crate) direct: Option<Pid>,
    pub(crate) first: Option<Signal>,
}

pub(crate) fn session(pid: libc::pid_t) -> io::Result<libc::pid_t> {
    // SAFETY: getsid takes only a number. A session leader outside the PID namespace yields zero.
    let sid = unsafe { libc::getsid(pid) };
    (sid >= 0).then_some(sid).ok_or_else(Error::last_os_error)
}

impl SlotSignals {
    pub(crate) fn routed(&self) -> bool {
        self.route_session.is_some()
    }

    pub(crate) fn block(terminal: bool) -> Option<Self> {
        use std::mem::zeroed;
        use std::ptr::{null, null_mut};
        let ok = |rc| (rc == 0).then_some(());
        // SAFETY: single thread, valid signals and zero-initialized Linux buffers.
        unsafe {
            let (mut mask, mut child) = (zeroed(), zeroed());
            ok(libc::sigprocmask(libc::SIG_BLOCK, null(), &mut mask))?;
            ok(libc::sigaction(libc::SIGCHLD, null(), &mut child))?;
            let mut s = Self {
                mask,
                child,
                set: zeroed(),
                first: None,
                terminal,
                route_session: None,
                started: false,
                session_leader: terminal && libc::getsid(0) == libc::getpid(),
                direct: None,
                previous: rustix::process::child_subreaper().ok()?,
            };
            let mut action: libc::sigaction = zeroed();
            libc::sigaddset(&mut s.set, libc::SIGCHLD);
            for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                ok(libc::sigaction(sig, null(), &mut action))?;
                if action.sa_sigaction != libc::SIG_IGN && libc::sigismember(&s.mask, sig) == 0 {
                    libc::sigaddset(&mut s.set, sig);
                }
            }
            ok(libc::sigprocmask(libc::SIG_BLOCK, &s.set, null_mut()))?;
            ok(libc::sigaction(libc::SIGCHLD, &zeroed(), null_mut()))?;
            if !terminal {
                rustix::process::set_child_subreaper(Some(Pid::INIT)).ok()?;
            }
            Some(s)
        }
    }

    pub(crate) fn next(&self, nanos: Option<libc::c_long>) -> Option<Signal> {
        self.next_event(nanos).map(|(signal, _)| signal)
    }

    pub(crate) fn next_event(&self, nanos: Option<libc::c_long>) -> Option<(Signal, bool)> {
        let timeout = nanos.map(|tv_nsec| libc::timespec { tv_sec: 0, tv_nsec });
        let limit = timeout.as_ref().map_or(std::ptr::null(), |t| t);
        loop {
            let mut info = std::mem::MaybeUninit::zeroed();
            // SAFETY: live buffers, blocked signals and a null or live Linux timeout.
            let sig = unsafe { libc::sigtimedwait(&self.set, info.as_mut_ptr(), limit) };
            let signal = Signal::from_named_raw(sig)?;
            // SAFETY: sigtimedwait filled info on success.
            let code = unsafe { info.assume_init() }.si_code;
            let kernel = self.terminal && self.started && code == libc::SI_KERNEL;
            let key = kernel && signal == Signal::INT;
            let routed_key = key && self.routed();
            // VINTR reaches only the foreground group. HUP can target the session leader alone.
            if (key || (kernel && sig == libc::SIGHUP && !self.session_leader))
                && self
                    .direct
                    .is_none_or(|pid| getpgid(Some(pid)) == Ok(getpgrp()))
            {
                if nanos == Some(0) {
                    continue;
                }
                // After reap a new key requests cleanup, never a replay of VINTR.
                if !routed_key || self.direct.is_some() {
                    return None;
                }
            }
            return (signal != Signal::CHILD).then_some((signal, routed_key));
        }
    }

    pub(crate) fn on_exec(&self, cmd: &mut Command) {
        let (mask, child) = (self.mask, self.child);
        // SAFETY: the copied state outlives fork and restore is async-signal-safe.
        unsafe { cmd.pre_exec(move || Self::restore(&mask, &child)) };
    }

    fn restore(mask: &libc::sigset_t, child: &libc::sigaction) -> io::Result<()> {
        use std::ptr::null_mut;
        // SAFETY: restore saved action and mask from live input buffers.
        unsafe {
            let rc = libc::sigaction(libc::SIGCHLD, child, null_mut());
            let mask_rc = libc::sigprocmask(libc::SIG_SETMASK, mask, null_mut());
            (rc == 0 && mask_rc == 0)
                .then_some(())
                .ok_or_else(io::Error::last_os_error)
        }
    }
}

impl Drop for SlotSignals {
    fn drop(&mut self) {
        let _ = rustix::process::set_child_subreaper(self.previous);
        // The route has finished its receipt. Don't redeliver later stops on unmask.
        while self.routed() && self.next(Some(0)).is_some() {}
        let _ = Self::restore(&self.mask, &self.child);
    }
}

pub(crate) struct RouteSignals(Vec<(i32, libc::sighandler_t)>);

impl RouteSignals {
    pub(crate) fn install() -> Self {
        ROUTE_SIGNAL.store(0, Ordering::Relaxed);
        Self(
            [libc::SIGINT, libc::SIGTERM, libc::SIGHUP]
                .into_iter()
                .map(|signal| {
                    // SAFETY: no safe handler-registration API exists; cancel only stores an atomic.
                    (signal, unsafe {
                        libc::signal(signal, cancel as *const () as libc::sighandler_t)
                    })
                })
                .collect(),
        )
    }
}

impl Drop for RouteSignals {
    fn drop(&mut self) {
        for (signal, previous) in &self.0 {
            // SAFETY: no safe disposition API exists; restore the value returned by signal.
            unsafe { libc::signal(*signal, *previous) };
        }
    }
}

pub(crate) fn foreground(tty: impl AsFd, group: Pid) -> io::Result<()> {
    // SAFETY: no safe disposition API exists; SIG_IGN is a valid static disposition.
    let previous = unsafe { libc::signal(libc::SIGTTOU, libc::SIG_IGN) };
    if previous == libc::SIG_ERR {
        return Err(io::Error::last_os_error());
    }
    let result = rustix::termios::tcsetpgrp(tty, group).map_err(io::Error::from);
    // SAFETY: no safe disposition API exists; restore the value returned by signal.
    unsafe { libc::signal(libc::SIGTTOU, previous) };
    result
}

pub(crate) fn foreground_on_exec(command: &mut Command, tty: &File) -> io::Result<()> {
    let tty = tty.try_clone()?;
    // SAFETY: pre_exec has no safe equivalent; the owned tty stays live and only
    // async-signal-safe signal/tcsetpgrp/getpid calls run in the forked child.
    unsafe { command.pre_exec(move || foreground(&tty, rustix::process::getpid())) };
    Ok(())
}

pub(crate) fn nice_on_exec(command: &mut Command, increment: i32) {
    // SAFETY: pre_exec has no safe equivalent; this captures only an integer
    // and calls the async-signal-safe nice wrapper without allocating.
    unsafe {
        command.pre_exec(move || {
            rustix::process::nice(increment)
                .map(|_| ())
                .map_err(Into::into)
        })
    };
}

pub(crate) fn close(file: File) -> io::Result<()> {
    // SAFETY: safe owners discard close errors; consume this sole owner, close
    // exactly once and never retry, even if Linux reports an error.
    if unsafe { libc::close(file.into_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(crate) fn check_write(file: &File) -> io::Result<()> {
    use rustix::fs::{Access, AtFlags};
    match rustix::fs::accessat(
        file,
        c".",
        Access::WRITE_OK | Access::EXEC_OK,
        AtFlags::EACCESS,
    ) {
        Err(rustix::io::Errno::NOSYS) => libc_check_write(file),
        result => result.map_err(Into::into),
    }
}

fn libc_check_write(file: &File) -> io::Result<()> {
    // SAFETY: rustix lacks libc's effective-ID emulation on pre-5.8 Linux when
    // IDs differ; the borrowed fd and static name stay live and retain no pointers.
    if unsafe {
        libc::faccessat(
            file.as_raw_fd(),
            c".".as_ptr(),
            libc::W_OK | libc::X_OK,
            libc::AT_EACCESS,
        )
    } == 0
    {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(crate) fn pidfd_signal(fd: impl AsFd, signal: i32) -> bool {
    if let Some(signal) = Signal::from_named_raw(signal) {
        return rustix::process::pidfd_send_signal(fd, signal).is_ok();
    }
    // SAFETY: rustix cannot represent signal zero or construct realtime signals
    // safely; this syscall borrows a live fd, passes no pointers and retains nothing.
    unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_fd().as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        ) == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_session_is_routed() {
        let mut signals = SlotSignals::block(true).unwrap();
        assert!(!signals.routed());
        signals.route_session = Some(0);
        assert!(signals.routed());
    }

    #[test]
    fn effective_access_fallback_keeps_success_and_directory_errors() {
        let root = tempfile::tempdir().unwrap();
        let directory = File::open(root.path()).unwrap();
        libc_check_write(&directory).unwrap();
        check_write(&directory).unwrap();
        let file = tempfile::tempfile().unwrap();
        assert_eq!(
            libc_check_write(&file).unwrap_err().raw_os_error(),
            Some(libc::ENOTDIR)
        );
        assert_eq!(
            check_write(&file).unwrap_err().raw_os_error(),
            Some(libc::ENOTDIR)
        );
    }
}
