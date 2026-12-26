use crate::management_lease::{Manager, Reply, STOP_ANSWER};
use crate::management_record::{live, suffixed, tombstone};
use crate::support::*;
use orbit_protocol::management::{
    ClientMessage, LiveIdentity, ProcessOutcome, ServerMessage, TerminationReason,
};
use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
use std::path::PathBuf;

/// A managed run whose traced child the escalation cannot reap: the child's
/// zombie stays visible only to the check until the check waits on it.
struct Held {
    _directory: TempDir,
    server: Server,
    record: PathBuf,
    identity: LiveIdentity,
    lease: Manager,
    traced: i32,
}

/// Starts a run, traces its child and sends Stop through the lease; the
/// escalation's two seconds pass with no answer, and the run, its live record
/// and its lease remain.
fn held(resume: bool) -> Held {
    let directory = TempDir::new();
    let pid_file = directory.join("command.pid");
    let mut options = vec!["--management-v11", "terminal-3", "run-3", "component-3"];
    if resume {
        options.push("--resume-stops");
    }
    let shell = executable(
        &directory,
        "child.sh",
        "#!/bin/sh\necho $$ > \"$COMMAND_PID\"; exec sleep 60\n",
    );
    let server = Server::launch(
        &directory,
        &[shell.as_os_str()],
        &[("COMMAND_PID", &pid_file)],
        &[&pid_file],
        &options,
    );
    let record = suffixed(&server.path, ".record");
    wait_for(&record);
    let identity = live(&record);
    let traced = read_pid(&pid_file);
    assert_eq!(traced != server.child, resume);
    crate::native_process::seize(traced).expect("PTRACE_SEIZE");
    let mut lease = Manager::new(&record);
    assert_eq!(
        lease.acquire(),
        Reply::Message(ServerMessage::Lease(identity.clone()))
    );
    assert_eq!(lease.send(&ClientMessage::Stop), Reply::Timeout);
    let pid = Pid::from_raw(traced).expect("PID");
    let flags = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    wait_state("the traced child's death", || {
        waitid(WaitId::Pid(pid), flags)
            .expect("waitid")
            .is_some_and(|dead| dead.terminating_signal().is_some())
    });
    lease.set_timeout(2.5);
    assert_eq!(lease.read(), Reply::Timeout);
    assert_eq!(live(&record), identity);
    Held {
        _directory: directory,
        server,
        record,
        identity,
        lease,
        traced,
    }
}

/// Waits on the traced child until it has died, which releases it to Orbit.
fn release(child: i32) {
    loop {
        let pid = rustix::process::Pid::from_raw(child).expect("PID");
        let flags = rustix::process::WaitOptions::from_bits_retain(libc::__WALL as _);
        let (waited, status) = rustix::process::waitpid(Some(pid), flags)
            .expect("waitpid")
            .expect("traced child");
        assert_eq!(waited, pid);
        if status.exited() || status.signaled() {
            return;
        }
    }
}

pub fn run() {
    completes(false);
    interrupted(false);
    completes(true);
    interrupted(true);
}

fn completes(resume: bool) {
    // Once the killed child is released, Orbit reaps it and completes the
    // Stop.
    let Held {
        _directory,
        mut server,
        record,
        identity,
        mut lease,
        traced,
    } = held(resume);
    release(traced);
    let killed = (
        TerminationReason::ExplicitStop,
        ProcessOutcome::Signal(libc::SIGKILL),
    );
    lease.set_timeout(STOP_ANSWER);
    match lease.read() {
        Reply::Message(ServerMessage::Stopped(stopped)) => {
            assert_eq!((stopped.reason, stopped.outcome), killed, "{stopped:?}")
        }
        other => panic!("expected Stopped, received {other:?}"),
    }
    drop(lease);
    server.communicate(10.0).assert_silent(0);
    let tombstone = tombstone(&record);
    assert_eq!(
        (tombstone.reason, tombstone.outcome),
        killed,
        "{tombstone:?}"
    );
    assert_eq!(tombstone.identity, identity);
    assert!(!server.path.exists());
}

fn interrupted(resume: bool) {
    // A termination signal during the wait keeps ORB-C12's bound: the child
    // is still not reaped, so Orbit exits 128 plus the signal.
    let mut waiting = held(resume);
    signal(waiting.server.pid(), libc::SIGTERM);
    let finished = waiting.server.communicate(10.0);
    release(waiting.traced);
    assert_eq!(finished.code(), Some(128 + libc::SIGTERM));
    assert!(!waiting.record.exists() && !waiting.server.path.exists());
}
