#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]
//! Standalone `rota` has no slot route: the keys only a route acts on (`[slots.boat]`,
//! `slots.local_runner`) warn that they need `eon agent`, and every command runs on a local
//! slot. The suites with a route live in Eon's `eon-boat` crate.

use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use serde_json::Value;
use std::fs::{self, File, TryLockError};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const BOTH: &str = "rota: warning: [slots.boat] and slots.local_runner need eon agent; rota runs every slot command locally\n";
const BOAT: &str =
    "rota: warning: [slots.boat] needs eon agent; rota runs every slot command locally\n";
const RUNNER: &str =
    "rota: warning: slots.local_runner needs eon agent; rota runs every slot command locally\n";

/// One case at a time: each writes executables it then runs, and a sibling thread's fork
/// while one is open for writing makes its exec fail with ETXTBSY under libtest threads.
static CASE: Mutex<()> = Mutex::new(());

struct Root {
    dir: tempfile::TempDir,
    _case: MutexGuard<'static, ()>,
}

impl Root {
    fn path(&self) -> &Path {
        self.dir.path()
    }
}

/// A scratch root whose `[slots]` table holds `slots`; `boat` on PATH and the runner record
/// any call, `nix` records the local run. It holds the case lock until dropped.
fn root(slots: &str) -> Root {
    let case = CASE.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let path = root.display();
    fs::create_dir_all(root.join("fake")).unwrap();
    for (name, body) in [
        ("boat", "touch \"$ROOT/boat-called\"\nexit 1\n"),
        ("nix", "touch \"$ROOT/local-ran\"\n"),
        ("runner", "touch \"$ROOT/runner-called\"\nexec \"$@\"\n"),
    ] {
        fs::write(root.join("fake").join(name), format!("#!/bin/sh\n{body}")).unwrap();
        fs::set_permissions(
            root.join("fake").join(name),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    fs::create_dir_all(root.join("state/slots")).unwrap();
    // Boat's switch: a route would send `nix build` to Boat.
    fs::write(root.join("state/slots/boat-on"), "enabled").unwrap();
    let slots = slots.replace("<ROOT>", &path.to_string());
    fs::write(
        root.join("config.toml"),
        format!(
            r#"
state_file = '{path}/state/last-pick'
log_file = '{path}/state/decisions.jsonl'

[slots]
count = 1
{slots}

[[backends]]
name = 'fake'
roles = ['implement']
guard = ['false']
allow_unknown_quota = true
[backends.commands]
medium = ['never-start-this', '{{prompt}}']
high = ['never-start-this', '{{prompt}}']
"#
        ),
    )
    .unwrap();
    Root { dir, _case: case }
}

fn rota(root: &Path, args: &[&str]) -> Output {
    command(root, env!("CARGO_BIN_EXE_rota"))
        .args(args)
        .output()
        .unwrap()
}

fn command(root: &Path, program: &str) -> Command {
    let mut cmd = Command::new(program);
    let fake = root.join("fake");
    let path = std::env::var("PATH").unwrap();
    cmd.current_dir(root)
        .env("PATH", format!("{}:{path}", fake.display()))
        .env("ROOT", root)
        .env("ROTA_CONFIG", root.join("config.toml"))
        .env("ROTA_SLOT_POLL_MS", "50")
        .env_remove("ROTA_SLOT")
        .env_remove("ROTA_SLOT_TOKEN")
        .env_remove("ROTA_SLOT_DELEGATE");
    cmd
}

const BOAT_KEYS: &str = "[slots.boat]\nallow_shapes = ['any-shape']";
const RUNNER_KEY: &str = "local_runner = ['<ROOT>/fake/runner']";

/// The warning lines of a run's stderr (the slot line follows them).
fn warnings(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .filter(|line| line.contains(": warning: "))
        .map(|line| format!("{line}\n"))
        .collect()
}

fn list(root: &Path) -> (Value, String) {
    let output = rota(root, &["slot", "ls", "--json"]);
    assert!(output.status.success(), "{output:?}");
    (
        serde_json::from_slice(&output.stdout).unwrap(),
        warnings(&output.stderr),
    )
}

#[test]
fn quiet_status_uses_the_requested_epoch() {
    let dir = root("[slots.quiet]\nfleet_state_dir = '<ROOT>'");
    fs::write(dir.path().join("quiet-slots.txt"), "100 1 a p1 granted\n").unwrap();
    let out = rota(dir.path(), &["slot", "quiet", "status", "--now", "120"]);
    assert!(out.status.success(), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["now"], 120);
    assert_eq!(report["rolling_2h_quiet_s"], 20);
}

#[test]
fn route_keys_warn_and_every_command_runs_locally() {
    let dir = root(&format!("{RUNNER_KEY}\n{BOAT_KEYS}"));
    let root = dir.path();
    let output = rota(root, &["slot", "run", "--", "nix", "build", ".#default"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(warnings(&output.stderr), BOTH);
    assert!(root.join("local-ran").exists());
    assert!(!root.join("boat-called").exists());
    assert!(!root.join("runner-called").exists());
    let events = records(root, "state/slots/log.jsonl");
    assert_eq!(
        events
            .iter()
            .map(|e| e["event"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["queue", "grant", "exit"]
    );
    for event in &events {
        assert_eq!(event["where"], "local");
        assert!(event["fallback_reason"].is_null());
    }
    let (listing, stderr) = list(root);
    assert_eq!(stderr, BOTH, "slot ls warns too");
    let keys: Vec<_> = listing.as_object().unwrap().keys().cloned().collect();
    assert_eq!(keys, ["holders", "waiters"]);
}

#[test]
fn each_route_key_warns_alone() {
    for (slots, warning) in [(BOAT_KEYS, BOAT), (RUNNER_KEY, RUNNER)] {
        let dir = root(slots);
        let output = rota(
            dir.path(),
            &["slot", "run", "--", "nix", "build", ".#default"],
        );
        assert!(output.status.success(), "{slots}: {output:?}");
        assert_eq!(warnings(&output.stderr), warning);
        assert!(dir.path().join("local-ran").exists());
        assert!(!dir.path().join("runner-called").exists());
    }
}

#[test]
fn absent_or_inert_route_keys_stay_silent() {
    for slots in [
        "",
        "[slots.boat]\nallow_shapes = []\nlarge_max_memory_gib = 8",
    ] {
        let dir = root(slots);
        let output = rota(
            dir.path(),
            &["slot", "run", "--", "nix", "build", ".#default"],
        );
        assert!(output.status.success(), "{slots}: {output:?}");
        assert_eq!(warnings(&output.stderr), "", "{slots}");
        assert_eq!(list(dir.path()).1, "", "{slots}");
    }
}

#[test]
fn a_remote_ticket_from_a_shared_queue_lists_as_remote() {
    let dir = root("");
    let queue = dir.path().join("state/slots/queue");
    fs::create_dir_all(&queue).unwrap();
    let pid = std::process::id();
    let path = queue.join(format!("1-{pid}.json"));
    fs::write(
        &path,
        serde_json::json!({
            "queued_ns": 1, "pid": pid, "class": "run", "cwd": null,
            "argv": ["nix", "build"], "front": false, "quiet_exempt": false, "remote": true
        })
        .to_string(),
    )
    .unwrap();
    // A live ticket is one its owner holds locked.
    let owner = fs::File::open(&path).unwrap();
    owner.lock().unwrap();
    let (listing, _) = list(dir.path());
    let waiters = listing["waiters"].as_array().unwrap();
    assert_eq!(waiters.len(), 1, "{listing}");
    assert_eq!(waiters[0]["where"], "remote");
}

#[test]
fn standalone_local_exec_refuses_a_source() {
    // Only a host's route can check a prepared source; standalone `rota` refuses it.
    let dir = root("");
    let handoff = dir.path().join("handoff");
    fs::create_dir(&handoff).unwrap();
    fs::set_permissions(&handoff, fs::Permissions::from_mode(0o700)).unwrap();
    let ran = dir.path().join("ran");
    let argv = ["touch".to_owned(), ran.display().to_string()];
    let payload = handoff.join("command.json");
    fs::write(
        &payload,
        serde_json::json!({
            "argv": argv, "cwd": dir.path(), "source": {"a": 1}, "nesting_token_hash": "x"
        })
        .to_string(),
    )
    .unwrap();
    fs::set_permissions(&payload, fs::Permissions::from_mode(0o600)).unwrap();
    let output = rota(
        dir.path(),
        &[
            "_slot-local-exec",
            payload.to_str().unwrap(),
            "--",
            &argv[0],
            &argv[1],
        ],
    );
    assert_eq!(output.status.code(), Some(125), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("local source needs the host's slot route"),
        "{output:?}"
    );
    assert!(!ran.exists());
}

struct Job {
    root: Root,
    host: Child,
    pins: Vec<OwnedFd>,
}

impl Drop for Job {
    fn drop(&mut self) {
        for fd in self.pins.iter().rev() {
            let _ = pidfd_send_signal(fd, Signal::KILL);
        }
        let _ = self.host.wait();
    }
}

fn records(root: &Path, path: &str) -> Vec<Value> {
    let data = fs::read_to_string(root.join(path)).unwrap();
    data.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn reaped(fd: &OwnedFd) -> bool {
    let path = format!("/proc/self/fdinfo/{}", fd.as_raw_fd());
    fs::read_to_string(path).unwrap().contains("\nPid:\t-1\n")
}

impl Job {
    fn start(setup: &str, args: &[&str], stderr: Stdio) -> Self {
        let root = root("[slots.quiet]\nfleet_state_dir = '<ROOT>/fleet'\npriority_roots = ['/']");
        let fleet = root.path().join("fleet");
        fs::DirBuilder::new().mode(0o700).create(fleet).unwrap();
        let launch = format!(
            r#"import os, sys, signal
os.setsid()
for s in (signal.SIGTERM, signal.SIGHUP, signal.SIGINT, signal.SIGCHLD):
    signal.signal(s, signal.SIG_DFL)
signal.pthread_sigmask(signal.SIG_SETMASK, [])
{setup}
os.execv(sys.argv[1], sys.argv[1:])"#
        );
        let host = command(root.path(), "python3")
            .args(["-c", &launch, env!("CARGO_BIN_EXE_rota")])
            .args(["slot", "run", "--"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()
            .unwrap();
        let pins = vec![pidfd_open(Pid::from_child(&host), PidfdFlags::empty()).unwrap()];
        Self { root, host, pins }
    }

    fn file(&self, name: &str) -> std::path::PathBuf {
        self.root.path().join(name)
    }

    fn until(&mut self, ready: impl Fn(&mut Self) -> bool) {
        let end = Instant::now() + Duration::from_secs(120);
        while !ready(self) {
            assert!(Instant::now() < end, "job did not reach barrier");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn track(&mut self, name: &str) {
        let path = self.file(name);
        self.until(|_| fs::read_to_string(&path).is_ok_and(|s| s.ends_with('\n')));
        let pid = fs::read_to_string(path).unwrap().trim().parse().unwrap();
        let pid = Pid::from_raw(pid).unwrap();
        self.pins
            .push(pidfd_open(pid, PidfdFlags::empty()).unwrap());
    }

    fn send(&self, signal: Signal) {
        pidfd_send_signal(&self.pins[0], signal).unwrap();
    }

    fn held(&self) {
        let lock = File::open(self.file("state/slots/slot-1.lock")).unwrap();
        assert!(matches!(lock.try_lock(), Err(TryLockError::WouldBlock)));
        assert!(self.file("state/slots/holders/1.json").exists());
        let root = self.root.path();
        assert_eq!(records(root, "state/slots/log.jsonl").len(), 2);
        assert_eq!(records(root, "fleet/quarry-quiet-pass.jsonl").len(), 1);
    }

    fn finish(&mut self, code: i32) {
        self.until(|j| j.host.try_wait().unwrap().is_some());
        assert_eq!(self.host.wait().unwrap().code(), Some(code));
        let log = records(self.root.path(), "state/slots/log.jsonl");
        assert_eq!(log.len(), 3);
        assert_eq!(log[2]["event"], "exit");
        assert_eq!(log[2]["exit_code"], code);
        let quiet = records(self.root.path(), "fleet/quarry-quiet-pass.jsonl");
        assert_eq!(quiet.len(), 2);
        assert_eq!(quiet[0]["event"], "start");
        assert_eq!(quiet[1]["event"], "end");
        assert_eq!(quiet[0]["run_key"], quiet[1]["run_key"]);
        assert!(!self.file("state/slots/holders/1.json").exists());
        let lock = File::open(self.file("state/slots/slot-1.lock")).unwrap();
        lock.try_lock().unwrap();
    }
}

fn tree(mode: &str) -> Job {
    let script = r#"import os, signal, sys, threading, ctypes, time
if os.fork():
    print(os.getpid(), file=open('leader','w'))
    os.read(0,1)
    os._exit(0)
signal.signal(signal.SIGINT, signal.SIG_DFL)
if sys.argv[1] == 'setsid':
    os.setsid()
signal.signal(signal.SIGTERM, signal.SIG_IGN)
signal.pthread_sigmask(signal.SIG_BLOCK, [signal.SIGHUP])
def worker():
    if sys.argv[1] == 'thread':
        while open('/proc/self/stat').read().rsplit(')',1)[1].split()[0] != 'Z':
            time.sleep(.01)
    print(os.getpid(), file=open('survivor','w'))
    signal.sigwait([signal.SIGHUP])
    open('ack','w').close()
    os.read(0,1)
    os._exit(0)
if sys.argv[1] == 'thread':
    threading.Thread(target=worker).start()
    ctypes.CDLL(None).pthread_exit(None)
worker()"#;
    let mut job = Job::start("", &["python3", "-c", script, mode], Stdio::null());
    job.track("leader");
    job.track("survivor");
    job
}

fn stopped_tree(mode: &str) {
    let mut job = tree(mode);
    let start = Instant::now();
    job.send(Signal::TERM);
    job.until(|j| reaped(&j.pins[1]));
    job.send(Signal::HUP);
    job.until(|j| j.file("ack").exists());
    job.held();
    if mode != "setsid" {
        drop(job.host.stdin.take());
    }
    job.finish(143);
    assert!(mode != "setsid" || start.elapsed() >= Duration::from_secs(60));
    assert!(reaped(&job.pins[2]));
}

#[test]
fn term_holds_slot_until_grandchild_exits() {
    stopped_tree("plain");
}

#[test]
fn term_escalates_for_setsid_grandchild() {
    stopped_tree("setsid");
}

#[test]
fn term_waits_for_worker_after_main_thread_exit() {
    stopped_tree("thread");
}

#[test]
fn cancellation_while_waiting_for_cleanup_stops_adopted_child() {
    let mut job = tree("plain");
    let queue = File::open(job.file("state/slots/queue/.lock")).unwrap();
    queue.lock().unwrap();
    drop(job.host.stdin.take());
    job.until(|j| reaped(&j.pins[1]));
    job.send(Signal::INT);
    job.until(|j| reaped(&j.pins[2]));
    job.held();
    drop(queue);
    job.finish(130);
}

#[test]
fn term_before_spawn_skips_command_and_cleans_grant() {
    let (mut read, mut write) = io::pipe().unwrap();
    rustix::io::ioctl_fionbio(&write, true).unwrap();
    while write.write_all(&[0; 4096]).is_ok() {}
    rustix::io::ioctl_fionbio(&write, false).unwrap();
    let mut job = Job::start("", &["touch", "started"], write.into());
    job.until(|j| {
        fs::read_to_string(j.file("state/slots/log.jsonl")).is_ok_and(|s| s.contains("\"grant\""))
    });
    job.send(Signal::TERM);
    read.read_exact(&mut [0; 4096]).unwrap();
    job.finish(143);
    assert!(!job.file("started").exists());
}

#[test]
fn full_stderr_cannot_hold_slot_after_a_survivor_exits() {
    // Make the wrapper's kill(2) return EPERM. The child exits on its own timer.
    let setup = format!(
        r#"import ctypes as c, struct
prctl = c.CDLL(None).prctl
rules = [(0x20,0,0,0), (0x15,0,1,{}), (6,0,0,0x50001), (6,0,0,0x7fff0000)]
code = c.create_string_buffer(b''.join(struct.pack('HBBI', *r) for r in rules))
assert prctl(38, 1, 0, 0, 0) == 0
assert prctl(22, 2, struct.pack('HP', len(rules), c.addressof(code))) == 0"#,
        libc::SYS_kill
    );
    let script = r#"import os, signal
os.set_blocking(2, False)
try:
    while os.write(2, b'x'): pass
except BlockingIOError:
    os.set_blocking(2, True)
print(os.getpid(), file=open('pid','w'))
os.read(0,1)
signal.alarm(70)
signal.pause()"#;
    let mut job = Job::start(&setup, &["python3", "-c", script], Stdio::piped());
    job.track("pid");
    let child = fs::read_to_string(job.file("pid")).unwrap();
    let status = format!("/proc/{}/status", child.trim());
    let syscall = format!("/proc/{}/syscall", job.host.id());
    job.send(Signal::TERM);
    drop(job.host.stdin.take());
    job.until(|j| {
        if j.host.try_wait().unwrap().is_some() {
            return true;
        }
        let call = fs::read_to_string(&syscall).unwrap_or_default();
        if call.starts_with(&format!("{} 0x2 ", libc::SYS_write))
            && fs::read_to_string(&status).is_ok_and(|s| s.contains("State:\tZ"))
        {
            j.held();
            panic!("child exited, wrapper blocked in write(2) with slot held");
        }
        false
    });
    job.finish(143);
}

#[test]
fn ignored_chld_still_returns_child_status() {
    let script = "import signal; assert signal.getsignal(signal.SIGCHLD)==signal.SIG_IGN; exit(42)";
    let setup = "signal.signal(signal.SIGCHLD, signal.SIG_IGN)";
    Job::start(setup, &["python3", "-c", script], Stdio::null()).finish(42);
}

#[test]
fn ignored_hup_survives_in_wrapper_and_command() {
    let script = "import os,signal; assert signal.getsignal(signal.SIGHUP)==signal.SIG_IGN; print(os.getpid(),file=open('pid','w')); os.read(0,1)";
    let setup = "signal.signal(signal.SIGHUP, signal.SIG_IGN)";
    let mut job = Job::start(setup, &["python3", "-c", script], Stdio::null());
    job.track("pid");
    job.send(Signal::HUP);
    pidfd_send_signal(&job.pins[1], Signal::HUP).unwrap();
    drop(job.host.stdin.take());
    job.finish(0);
}

#[test]
fn direct_setsid_keeps_slot_until_command_exit() {
    let script = "import os; assert os.getsid(0)==os.getpid(); print(os.getpid(),file=open('pid','w')); os.read(0,1); exit(42)";
    let mut job = Job::start("", &["setsid", "python3", "-c", script], Stdio::null());
    job.track("pid");
    job.held();
    drop(job.host.stdin.take());
    job.finish(42);
}

#[test]
fn mixed_terminals_and_preexisting_child_keep_original_path() {
    let pty = "import fcntl,termios; m,s=os.openpty(); os.set_inheritable(m,True)";
    let script = r#"import os
p=os.getppid()
assert os.getpgrp()==p
for line in open(f'/proc/{p}/status'):
    if line.startswith(('SigBlk:', 'SigCgt:')):
        assert not int(line.split()[1],16) & 0x4003
os.read(0,1)"#;
    for setup in [
        format!("{pty}; fcntl.ioctl(s,termios.TIOCSCTTY,0)"),
        format!("{pty}; os.dup2(s,1)"),
        "if not os.fork():\n    print(os.getpid(),file=open('old','w'))\n    signal.pause()".into(),
    ] {
        let mut job = Job::start(&setup, &["python3", "-c", script], Stdio::null());
        if setup.starts_with("if") {
            job.track("old");
        }
        drop(job.host.stdin.take());
        job.finish(0);
        if let Some(old) = job.pins.get(1) {
            pidfd_send_signal(old, Signal::KILL).unwrap();
        }
    }
}
