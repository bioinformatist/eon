#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]
//! Standalone `rota` has no slot route: the keys only a route acts on (`[slots.boat]`,
//! `slots.local_runner`) warn that they need `eon agent`, and every command runs on a local
//! slot. The suites with a route live in Eon's `eon-boat` crate.

use rustix::fs::fcntl_getfl;
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use serde_json::Value;
use std::fs::{self, File, TryLockError};
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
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
fn memory_uses_queue_command_boundaries_without_losing_rune_high() {
    let dir = tempfile::tempdir().unwrap();
    let rune = dir.path().join("eon-rune");
    fs::create_dir(&rune).unwrap();
    let nix = b"1\0nix\x008\x000\0\0".as_slice();
    for (args, plain) in [
        (&["/bin/nix", "profile", "install"][..], nix),
        (&["sh", "-c", "true;nix build;true"], nix),
        (&["sh", "-c", "out=`nix build .#x --print-out-paths`"], nix),
        (&["sh", "-c", r"\nix build .#x"], nix),
        (&["unix", "build"], b"1\0default\x006\x000\0\0"),
    ] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rota"));
        cmd.env_clear().args(["_heavy-memory", "", "0", "--"]);
        cmd.args(args);
        for (cwd, expected) in [(dir.path(), plain), (&rune, b"1\0rune\x008\x007\0\0")] {
            let out = cmd.current_dir(cwd).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            assert_eq!(out.stdout, expected, "{cmd:?}");
        }
    }
}

#[test]
fn heavy_memory_rejects_read_only_outputs() {
    let run = |args: &[&str]| {
        let read = || File::open("/dev/null").unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rota"));
        cmd.env_clear().arg("_heavy-memory").args(args);
        cmd.stdout(read()).stderr(read()).status().unwrap().code()
    };
    let record = run(&["", "0", "--", "true"]);
    let oom = run(&["--oom-message", "rune", "8G"]);
    assert_eq!([record, oom], [Some(2); 2]);
}

#[test]
fn quiet_dir_repair_names_the_program() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("priority-roots"), "/priority").unwrap();
    let log = dir.path().join("quarry-quiet-pass.jsonl");
    fs::write(&log, "{").unwrap();
    fs::set_permissions(&log, fs::Permissions::from_mode(0o600)).unwrap();
    let args = "slot quiet record-start --dir . --cwd /priority --run-key x --pid 1";
    let out = rota(dir.path(), &args.split_whitespace().collect::<Vec<_>>());
    assert!(out.status.success() && out.stderr.starts_with(b"rota slot:"));
}

#[test]
fn heavy_memory_keeps_rune_high_behind_a_non_utf8_target() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let raw = std::ffi::OsStr::from_bytes(b"eon-rune/out-\xff");
    fs::create_dir_all(dir.path().join(raw)).unwrap();
    std::os::unix::fs::symlink(raw, dir.path().join("link")).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_rota"))
        .current_dir(dir.path())
        .env_clear()
        .args(["_heavy-memory", "", "0", "--"])
        .args(["cargo", "build", "--target-dir=link"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"1\0rune\x008\x007\0link\0");
}

#[test]
fn heavy_memory_record_resolves_a_link_without_path() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let rune = root.join("eon-rune");
    fs::create_dir(&rune).unwrap();
    std::os::unix::fs::symlink(&rune, root.join("link")).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_rota"))
        .current_dir(&root)
        .env_clear()
        .env("PATH", "")
        .args(["_heavy-memory", "", "0", "--"])
        .args(["cargo", "build", "--target-dir=link/new/target"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let record = format!("1\0rune\x008\x007\0{}/new/target\0", rune.display());
    assert_eq!(output.stdout, record.as_bytes());
}

#[test]
fn heavy_memory_reports_a_failed_record_flush() {
    let (_, writer) = io::pipe().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_rota"))
        .env_clear()
        .args(["_heavy-memory", "", "0", "--", "true"])
        .stdout(writer)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
}

#[test]
fn heavy_memory_handles_unwritable_oom_stderr() {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rota"));
    cmd.args(["_heavy-memory", "--oom-message", "rune", "8G"]);
    let output = cmd.output().unwrap();
    assert!(output.status.success());
    let message = b"heavy.sh: OOM-KILLED at cap 8G (class rune)";
    assert!(output.stderr.starts_with(message));
    let (_, writer) = io::pipe().unwrap();
    let output = cmd.stderr(writer).output().unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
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
        Self::watch(root, host)
    }

    fn watch(root: Root, mut host: Child) -> Self {
        let pin = pidfd_open(Pid::from_child(&host), PidfdFlags::empty()).unwrap_or_else(|e| {
            let _ = host.kill();
            let _ = host.wait();
            panic!("cannot watch wrapper: {e}");
        });
        let pins = vec![pin];
        Self { root, host, pins }
    }

    fn completes(&mut self) {
        let start = Instant::now();
        self.until(|j| {
            assert!(start.elapsed() < Duration::from_secs(15), "wrapper blocked");
            j.host.try_wait().unwrap().is_some()
        });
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
        assert_eq!(log[1]["run_key"], log[2]["run_key"]);
        self.free();
    }

    fn free(&self) {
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

fn fill(pipe: &io::PipeWriter) {
    let path = format!("/proc/self/fd/{}", pipe.as_raw_fd());
    let mut opt = fs::OpenOptions::new();
    opt.write(true).custom_flags(libc::O_NONBLOCK);
    let mut fd = opt.open(path).unwrap();
    while fd.write_all(&[0; 4096]).is_ok() {}
    while fd.write_all(b"x").is_ok() {}
    let error = fd.write(b"x").unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
}

fn stderr_call(job: &Job) -> String {
    fs::read_to_string(format!("/proc/{}/syscall", job.host.id())).unwrap_or_default()
}

fn writing(call: &str) -> bool {
    [libc::SYS_write, libc::SYS_writev]
        .iter()
        .any(|nr| call.starts_with(&format!("{nr} 0x2 ")))
}

#[test]
fn locked_audit_skips_job_events() {
    let mut job = Job::start("os.read(0,1)", &["touch", "started"], Stdio::piped());
    let path = "fleet/quarry-quiet-pass.jsonl";
    let audit = File::create(job.file(path)).unwrap();
    audit
        .set_permissions(fs::Permissions::from_mode(0o600))
        .unwrap();
    audit.lock().unwrap();
    let start = Instant::now();
    drop(job.host.stdin.take());
    job.completes();
    assert!(start.elapsed() >= Duration::from_secs(4));
    job.free();
    assert!(job.host.wait().unwrap().success() && job.file("started").exists());
    let warnings = io::read_to_string(job.host.stderr.take().unwrap()).unwrap();
    for ev in ["start", "end"] {
        assert!(
            warnings
                .lines()
                .any(|line| line.contains("quarry-quiet-pass.jsonl")
                    && line.contains(&format!("skipped {ev}"))),
            "{warnings}"
        );
    }
    let mut record = || {
        job.host = command(job.root.path(), env!("CARGO_BIN_EXE_rota"))
            .args(["slot", "quiet", "record-start"])
            .args(["--run-key", "retry", "--pid", "1"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        job.pins
            .push(pidfd_open(Pid::from_child(&job.host), PidfdFlags::empty()).unwrap());
        job.completes();
        let stderr = io::read_to_string(job.host.stderr.take().unwrap()).unwrap();
        (job.host.wait().unwrap(), stderr)
    };
    let (status, stderr) = record();
    assert_eq!(status.code(), Some(2));
    assert!(stderr.contains("skipped record-start"));
    assert_eq!(audit.metadata().unwrap().len(), 0);
    drop(audit);
    assert!(record().0.success());
    assert_eq!(records(job.root.path(), path)[0]["run_key"], "retry");
}

#[test]
fn locked_log_cannot_hold_slot() {
    let mut job = Job::start("os.read(0,1)", &["touch", "started"], Stdio::piped());
    let log = File::create(job.file("state/slots/log.jsonl")).unwrap();
    log.lock().unwrap();
    drop(job.host.stdin.take());
    job.completes();
    job.free();
    assert!(job.host.wait().unwrap().success() && job.file("started").exists());
    assert_eq!(log.metadata().unwrap().len(), 0);
    let warnings = io::read_to_string(job.host.stderr.take().unwrap()).unwrap();
    for event in ["queue", "grant", "exit"] {
        assert!(
            warnings.contains(&format!("cannot log {event}")),
            "{warnings}"
        );
    }
}

fn blocked_grant(write: impl AsFd) {
    let flags = fcntl_getfl(&write).unwrap();
    let stderr = write.as_fd().try_clone_to_owned().unwrap().into();
    let mut job = Job::start("", &["touch", "started"], stderr);
    job.until(|j| {
        assert!(
            j.host.try_wait().unwrap().is_none(),
            "job escaped backpressure"
        );
        let call = stderr_call(j);
        writing(&call) || call.starts_with(&format!("{} ", libc::SYS_rt_sigtimedwait))
    });
    job.held();
    assert_eq!(fcntl_getfl(&write).unwrap(), flags);
    job.send(Signal::TERM);
    job.completes();
    job.finish(143);
    assert!(!job.file("started").exists());
    assert_eq!(fcntl_getfl(&write).unwrap(), flags);
}

#[test]
fn term_before_spawn_skips_command_and_cleans_grant() {
    let (_read, write) = io::pipe().unwrap();
    fill(&write);
    blocked_grant(write);
}

#[test]
fn full_socket_accepts_term() {
    let (_read, mut write) = std::os::unix::net::UnixStream::pair().unwrap();
    write.set_nonblocking(true).unwrap();
    while write.write_all(&[0; 4096]).is_ok() {}
    write.set_nonblocking(false).unwrap();
    blocked_grant(write);
}

#[test]
fn denied_pipe_reopen_waits_for_term() {
    let (_read, write) = io::pipe().unwrap();
    fill(&write);
    let path = format!("/proc/self/fd/{}", write.as_raw_fd());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    match fs::OpenOptions::new().write(true).open(path) {
        Ok(_) => eprintln!("skipping denied reopen: this user can reopen a mode-zero pipe"),
        Err(e) => {
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
            blocked_grant(write);
        }
    }
}

#[test]
fn unavailable_stderr_allows_job() {
    for closed in [true, false] {
        let (reader, write) = io::pipe().unwrap();
        let _reader = (!closed).then_some(reader);
        if !closed {
            fill(&write);
            rustix::io::ioctl_fionbio(&write, true).unwrap();
        }
        let flags = fcntl_getfl(&write).unwrap();
        let mut job = Job::start("", &["touch", "started"], write.try_clone().unwrap().into());
        job.completes();
        job.finish(0);
        assert!(job.file("started").exists());
        assert_eq!(flags, fcntl_getfl(&write).unwrap());
    }
}

fn quiet_job(root: Root, args: &[&str], errors: Stdio) -> Job {
    let host = command(root.path(), env!("CARGO_BIN_EXE_rota"))
        .args(["slot", "quiet"])
        .args(args)
        .stderr(errors)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    Job::watch(root, host)
}

#[test]
fn landing_rejects_non_files() {
    for kind in ["fifo", "dir", "link"] {
        let dir = root("[slots.quiet]\nfleet_state_dir = '<ROOT>'");
        let path = dir.path().join("landing-timing.tsv");
        match kind {
            "fifo" => assert!(
                Command::new("mkfifo")
                    .arg(&path)
                    .status()
                    .unwrap()
                    .success()
            ),
            "dir" => fs::create_dir(&path).unwrap(),
            _ => std::os::unix::fs::symlink("absent", &path).unwrap(),
        }
        let errors = File::create(dir.path().join("errors")).unwrap();
        let mut job = quiet_job(dir, &["list"], errors.into());
        job.completes();
        let error = fs::read_to_string(job.file("errors")).unwrap();
        assert!(error.contains(path.to_str().unwrap()), "{kind}: {error}");
    }
}

fn failing_scheduler(closed: bool) -> Job {
    use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
    let dir = root("[slots.quiet]\nfleet_state_dir = '<ROOT>'");
    let queue = dir.path().join("boat-state/slots/queue");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&queue)
        .unwrap();
    let lock = File::create(queue.join(".lock")).unwrap();
    lock.set_permissions(fs::Permissions::from_mode(0o600))
        .unwrap();
    let file = dir.path().join("landing-timing.tsv");
    fs::write(&file, [0xff]).unwrap();
    assert_eq!(
        rota(dir.path(), &["slot", "quiet", "run", "--once"])
            .status
            .code(),
        Some(2)
    );
    let events = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).unwrap();
    inotify::add_watch(&events, &file, WatchFlags::CLOSE_NOWRITE).unwrap();
    let errors = if closed {
        let (_, writer) = io::pipe().unwrap();
        writer.into()
    } else {
        File::create(dir.path().join("errors")).unwrap().into()
    };
    let mut job = quiet_job(dir, &["run"], errors);
    for _ in 0..if closed { 1 } else { 2 } {
        job.until(|_| rustix::io::read(&events, &mut [0u8; 64][..]).is_ok());
        job.until(|j| {
            assert!(j.host.try_wait().unwrap().is_none(), "scheduler exited");
            let call = stderr_call(j);
            [libc::SYS_clock_nanosleep, libc::SYS_nanosleep]
                .iter()
                .any(|n| call.starts_with(&format!("{n} ")))
        });
    }
    job
}

#[test]
fn quiet_loop_closed_reader() {
    let mut job = failing_scheduler(true);
    fs::remove_file(job.file("landing-timing.tsv")).unwrap();
    job.until(|j| j.file("heavy-read-state/quiet/duty-state.json").exists());
}

#[test]
fn quiet_loop_survives_read_errors() {
    let mut job = failing_scheduler(false);
    let errors = job.file("errors");
    let book = job.file("quiet-slots.txt");
    let landing = job.file("landing-timing.tsv");
    let text = || fs::read_to_string(&errors).unwrap();
    assert_eq!(text().matches("landing-timing.tsv").count(), 1);
    fs::write(&book, [0xff]).unwrap();
    job.until(|_| text().contains("quiet-slots.txt"));
    fs::remove_file(book).unwrap();
    job.until(|_| text().matches("landing-timing.tsv").count() == 2);
    fs::remove_file(&landing).unwrap();
    job.until(|j| j.file("heavy-read-state/quiet/duty-state.json").exists());
    fs::write(landing, [0xff]).unwrap();
    job.until(|_| text().matches("landing-timing.tsv").count() == 3);
}

fn end_fault(exit: bool) {
    let (_reader, write) = io::pipe().unwrap();
    let flags = fcntl_getfl(&write).unwrap();
    let script = "import os; print(os.getpid(),file=open('pid','w')); os.read(0,1); exit(42)";
    let stderr = write.try_clone().unwrap().into();
    let mut job = Job::start("", &["python3", "-c", script], stderr);
    job.track("pid");
    job.held();
    fill(&write);
    let log = "state/slots/log.jsonl";
    let audit = "fleet/quarry-quiet-pass.jsonl";
    let target = job.file(if exit { log } else { audit });
    fs::rename(&target, job.file("saved")).unwrap();
    fs::create_dir(target).unwrap();
    drop(job.host.stdin.take());
    job.until(|j| {
        if writing(&stderr_call(j)) {
            assert!(j.file("state/slots/holders/1.json").exists());
            panic!("stderr write blocked before slot release");
        }
        j.host.try_wait().unwrap().is_some()
    });
    assert_eq!(job.host.wait().unwrap().code(), Some(42));
    assert_eq!(fcntl_getfl(&write).unwrap(), flags);
    job.free();
    let root = job.root.path();
    assert_eq!(records(root, "saved").len(), if exit { 2 } else { 1 });
    if exit {
        assert_eq!(records(root, audit)[1]["event"], "end");
    } else {
        assert_eq!(records(root, log)[2]["exit_code"], 42);
    }
}

#[test]
fn full_pipe_exit_fault() {
    end_fault(true);
}
#[test]
fn full_pipe_audit_fault() {
    end_fault(false);
}

#[test]
fn full_stderr_cannot_hold_slot_after_a_survivor_exits() {
    survivor_warning(WarningPipe::Fill);
}

#[test]
fn clearing_nonblock_cannot_stall_survivor_warning() {
    survivor_warning(WarningPipe::RestoreBlockingAndFill);
}

#[test]
fn survivor_warning_arrives_intact() {
    survivor_warning(WarningPipe::Writable);
}

#[test]
fn full_terminal_cannot_hold_slot_after_a_survivor_exits() {
    survivor_warning(WarningPipe::Terminal);
}

#[test]
fn denied_terminal_probe_cannot_stall_survivor_warning() {
    survivor_warning(WarningPipe::DeniedProbe);
}

enum WarningPipe {
    Writable,
    Fill,
    RestoreBlockingAndFill,
    Terminal,
    DeniedProbe,
}

fn survivor_warning(pipe: WarningPipe) {
    struct Peer(Child);
    impl Drop for Peer {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    // Pause the write or the terminal probe after the warning's readiness poll.
    let denied = matches!(pipe, WarningPipe::DeniedProbe);
    let terminal = denied || matches!(pipe, WarningPipe::Terminal);
    let setup = format!(
        r#"import ctypes as c, struct, socket
tty = []
if {}:
    master, slave = os.openpty()
    os.dup2(slave, 2)
    tty = [master, slave]
prctl = c.CDLL(None).prctl
rules = [(0x20,0,0,0), (0x15,0,1,{}), (6,0,0,0x50001),
         (0x15,0,1,{}), (6,0,0,0x7fc00000), (6,0,0,0x7fff0000)]
if {}:
    # Notify only for ioctl on fd 2, so setup can open 'ready' before passing the listener.
    rules[3:4] = [(0x15,0,3,{}), (0x20,0,0,16), (0x15,0,1,2)]
code = c.create_string_buffer(b''.join(struct.pack('HBBI', *r) for r in rules))
assert prctl(38, 1, 0, 0, 0) == 0
fd = c.CDLL(None).syscall({}, 1, 8, struct.pack('HP', len(rules), c.addressof(code)))
assert fd >= 0
s = socket.socket(socket.AF_UNIX)
s.bind('notify')
s.listen()
open('ready','w').close()
socket.send_fds(s.accept()[0], [b'x'], [fd, *tty])
os.close(fd)"#,
        u8::from(terminal),
        libc::SYS_kill,
        libc::SYS_write,
        u8::from(denied),
        libc::SYS_ioctl,
        libc::SYS_seccomp
    );
    let script = r#"import os
print(os.getpid(), file=open('pid','w'))
os.read(0,1)"#;
    let (read, write) = io::pipe().unwrap();
    let flags = fcntl_getfl(&write).unwrap();
    let restore = matches!(pipe, WarningPipe::RestoreBlockingAndFill);
    if restore {
        rustix::io::ioctl_fionbio(&write, true).unwrap();
    }
    let initial = fcntl_getfl(&write).unwrap();
    let stderr = write.try_clone().unwrap().into();
    let mut job = Job::start(&setup, &["python3", "-c", script], stderr);
    job.until(|j| {
        assert!(
            j.host.try_wait().unwrap().is_none(),
            "listener setup failed"
        );
        j.file("ready").exists()
    });
    let peer = r#"import fcntl, os, select, socket, struct, sys
from pathlib import Path
s = socket.socket(socket.AF_UNIX)
s.connect('notify')
fd, *tty = socket.recv_fds(s,1,3)[1]
deny_probe = sys.argv[2] == 'true'
p = select.poll()
p.register(fd, select.POLLIN)
observed = False
while p.poll()[0][1] & select.POLLIN:
    buf = bytearray(80)
    fcntl.ioctl(fd, 0xc0502100, buf) # SECCOMP_IOCTL_NOTIF_RECV
    token, pid, out, request, size = struct.unpack_from('QI20xQQQ', buf)
    target = str(pid) == sys.argv[1] and Path('pid').exists()
    deny = deny_probe and target and str(request) in sys.argv[3:]
    pause = (not observed and target and (not deny_probe or deny) and
             os.path.samefile(f'/proc/{pid}/fd/{out}', f'/proc/{pid}/fd/2'))
    if pause:
        observed = True
        if tty:
            import termios
            master, slave = tty
            assert os.get_blocking(slave)
            fill = os.open(os.ttyname(slave), os.O_WRONLY | os.O_NONBLOCK | os.O_NOCTTY)
            # Linux N_TTY can still drain the slave until its 4095-byte input queue fills.
            while True:
                try:
                    os.write(fill, b'x')
                except BlockingIOError:
                    queued = fcntl.ioctl(master, termios.FIONREAD, bytes(4))
                    if struct.unpack('I', queued)[0] >= 4095:
                        break
                    os.sched_yield()
            os.close(fill)
        Path('paused').write_text(str(request if deny_probe else size))
        sys.stdin.read()
    # Deny both TCGETS2 and a possible TCGETS fallback after the poll.
    error, flags = (-1, 0) if deny else (0, 1)
    fcntl.ioctl(fd, 0xc0182101, struct.pack('QqiI', token, 0, error, flags))
    if pause:
        Path('resumed').touch()
if tty:
    assert os.get_blocking(slave)"#;
    let mut peer = Peer(
        command(job.root.path(), "python3")
            .args(["-c", peer, &job.host.id().to_string()])
            .arg(denied.to_string())
            .args([libc::TCGETS.to_string(), libc::TCGETS2.to_string()])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    job.track("pid");
    let child = fs::read_to_string(job.file("pid")).unwrap();
    let line = format!(
        "slot: still alive after KILL: [{}] (0 omitted)\n",
        child.trim()
    );
    job.send(Signal::TERM);
    job.until(|j| j.file("paused").exists());
    job.held();
    assert_eq!(fcntl_getfl(&write).unwrap(), initial);
    if restore {
        rustix::io::ioctl_fionbio(&write, false).unwrap();
    }
    if !terminal && !matches!(pipe, WarningPipe::Writable) {
        fill(&write);
    }
    drop(peer.0.stdin.take());
    job.until(|j| j.file("resumed").exists());
    if !denied {
        assert_eq!(
            fs::read_to_string(job.file("paused")).unwrap(),
            line.len().to_string()
        );
    }
    job.held();
    drop(job.host.stdin.take());
    job.completes();
    job.finish(143);
    assert!(reaped(&job.pins[1]));
    assert!(peer.0.wait().unwrap().success());
    assert_eq!(fcntl_getfl(&write).unwrap(), flags);
    drop(write);
    if matches!(pipe, WarningPipe::Writable) {
        let stderr = io::read_to_string(read).unwrap();
        assert_eq!(stderr.split_once('\n').unwrap().1, line);
    }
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

fn terminal_job(mode: &str, code: i32) {
    // The session parent plays the shell so the foreground job isn't orphaned.
    let setup = r#"
import fcntl, select, socket, termios
mode = sys.argv[-1]
master, slave = os.openpty()
control, child = socket.socketpair(type=socket.SOCK_SEQPACKET)
signal.signal(signal.SIGTSTP, signal.SIG_DFL)
if mode != 'hangup':
    fcntl.ioctl(slave, termios.TIOCSCTTY, 0)
pid = os.fork()
if not pid:
    if mode == 'hangup':
        os.setsid()
        fcntl.ioctl(slave, termios.TIOCSCTTY, 0)
    else:
        os.setpgid(0, 0)
    os.dup2(slave, 0)
    if mode == 'held':
        os.dup2(slave, 2)
        os.write(master, b'\x13')
        while select.select([], [slave], [], 0)[1]:
            os.sched_yield()
    child.set_inheritable(True)
    sys.argv.append(str(child.fileno()))
    if mode == 'loop':
        loop = '''for job in first second; do
    "$@"
    set -- "$1" slot run -- touch second
done'''
        os.execvp('bash', ['bash', '--noprofile', '--norc', '-c', loop, 'bash', *sys.argv[1:]])
else:
    child.close()
    def timeout(*_):
        raise TimeoutError(mode)
    def finish():
        result = os.waitid(os.P_PID, pid, os.WEXITED | os.WNOWAIT)
        if mode == 'loop':
            assert not os.path.exists('second'), 'Ctrl+C started the second slot job'
        if mode != 'held':
            assert 'Pid:\t-1\n' in open(f'/proc/self/fdinfo/{pinned}').read()
        if mode in ('held', 'loop', 'split'):
            assert result.si_code == os.CLD_KILLED and result.si_status == signal.SIGINT, result
            sys.exit(130)
        assert result.si_code == os.CLD_EXITED, result
        sys.exit(result.si_status)
    signal.signal(signal.SIGALRM, timeout)
    try:
        signal.alarm(90)
        wrapper = os.pidfd_open(pid)
        if mode == 'held':
            import errno
            path = f'/proc/{pid}/syscall'
            holder = 'state/slots/holders/1.json'
            first_poll = True
            while True:
                try:
                    # During exec the kernel can briefly deny access to the wrapper's syscall.
                    if first_poll:
                        first_poll = False
                        raise PermissionError(errno.EACCES, os.strerror(errno.EACCES), path)
                    if os.path.exists(holder) and open(path).read().startswith('WAIT_NR '):
                        break
                except PermissionError:
                    pass
                assert not select.select([control, wrapper], [], [], 0)[0]
                os.sched_yield()
            assert os.path.exists(holder)
            assert len(open('state/slots/log.jsonl').readlines()) == 2
            assert not open(f'/proc/{pid}/task/{pid}/children').read().strip()
            os.tcsetpgrp(slave, pid)
            os.write(master, b'\x03')
            assert not control.recv(32), 'command started despite Ctrl+C at grant'
            finish()
        command = int(control.recv(32))
        pinned = os.pidfd_open(command)
        assert os.getpgid(pid) == pid
        if mode == 'split':
            assert os.getpgid(command) == pid
            control.sendall(b'p')
            assert control.recv(1) == b'r'
        assert os.getpgid(command) == (command if mode == 'split' else pid)
        if mode == 'background':
            assert os.tcgetpgrp(slave) == os.getpgrp()
        elif mode == 'hangup':
            os.close(master)
        else:
            os.tcsetpgrp(slave, pid)
            if mode == 'term':
                os.kill(pid, signal.SIGTERM)
            elif mode in ('interrupt', 'split', 'loop', 'own130'):
                os.write(master, b'\x03')
                if mode == 'loop':
                    finish()
                if mode == 'split':
                    # VINTR is sent before echo. TERM exposes a lost INT without a timeout.
                    assert os.read(master, 1)
                    os.kill(pid, signal.SIGTERM)
            else:
                os.write(master, b'\x1a')
                stopped = os.waitid(os.P_PID, pid, os.WSTOPPED | os.WNOWAIT)
                assert stopped.si_status == signal.SIGTSTP
                while open(f'/proc/{command}/stat').read().split()[2] != 'T':
                    os.sched_yield()
                os.killpg(pid, signal.SIGCONT)
                os.waitid(os.P_PID, pid, os.WCONTINUED)
        if mode != 'background':
            ready = select.select([control, wrapper], [], [])[0]
            if wrapper in ready:
                dead = os.waitid(os.P_PID, pid, os.WEXITED | os.WNOWAIT)
                alive = not select.select([pinned], [], [], 0)[0]
                raise AssertionError((mode, dead, 'command alive', alive))
            ack = control.recv(1)
            assert ack == b'+', (mode, 'unexpected signal or EOF', list(ack))
        with open('state/slots/slot-1.lock') as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                raise AssertionError('released while command alive')
            except BlockingIOError:
                pass
        assert os.path.exists('state/slots/holders/1.json')
        assert len(open('state/slots/log.jsonl').readlines()) == 2
        assert len(open('fleet/quarry-quiet-pass.jsonl').readlines()) == 1
        control.sendall(b'x')
        finish()
    finally:
        signal.alarm(0)
        if 'pinned' in locals():
            try:
                signal.pidfd_send_signal(pinned, signal.SIGKILL)
            except ProcessLookupError:
                pass
        # Keep the wrapper PID reserved until its whole test group is gone.
        try:
            os.killpg(pid, signal.SIGKILL)
        except ProcessLookupError:
            os.kill(pid, signal.SIGKILL)
        os.waitpid(pid, 0)
"#;
    let script = r#"
import os, signal, sys
mode, fd = sys.argv[1], int(sys.argv[2])
signals = dict(term=signal.SIGTERM, hangup=signal.SIGHUP, own130=signal.SIGINT,
               interrupt=signal.SIGINT, split=signal.SIGINT, suspend=signal.SIGCONT)
if mode == 'loop':
    signal.signal(signal.SIGINT, signal.SIG_DFL)
if mode in signals:
    sig = signals[mode]
    watched = [sig, signal.SIGTERM] if mode == 'split' else [sig]
    assert sig not in signal.pthread_sigmask(signal.SIG_BLOCK, watched)
os.write(fd, str(os.getpid()).encode())
if mode == 'split':
    assert os.read(fd, 1) == b'p'
    os.setpgid(0, 0)
    os.write(fd, b'r')
if mode in signals:
    received = signal.sigwait(watched)
    os.write(fd, b'+' if received == sig else bytes([received]))
assert os.read(fd, 1) == b'x'
sys.exit(130 if mode == 'own130' else 37)"#;
    let setup = setup.replace("WAIT_NR", &libc::SYS_rt_sigtimedwait.to_string());
    let mut job = Job::start(&setup, &["python3", "-c", script, mode], Stdio::inherit());
    job.host.wait().unwrap();
    job.finish(code);
}

#[test]
fn terminal_interrupt_stops_bash_slot_loop() {
    terminal_job("loop", 130);
}

#[test]
fn terminal_handled_interrupt_preserves_normal_exit_130() {
    terminal_job("own130", 130);
}

#[test]
fn child_sigint_returns_130_when_headless_or_inherited_ignored() {
    let script = r#"import os, signal
signal.signal(signal.SIGINT, signal.SIG_DFL)
os.kill(os.getpid(), signal.SIGINT)"#;
    let ignored = r#"signal.signal(signal.SIGINT, signal.SIG_IGN)
m, s = os.openpty()
os.set_inheritable(m, True)
os.dup2(s, 1)"#;
    for setup in ["", ignored] {
        Job::start(setup, &["python3", "-c", script], Stdio::null()).finish(130);
    }
}

#[test]
fn terminal_interrupt_during_held_grant_prevents_spawn() {
    terminal_job("held", 130);
}

#[test]
fn terminal_term_holds_slot_until_command_exits() {
    terminal_job("term", 143);
}

#[test]
fn terminal_interrupt_reaches_command_in_another_group() {
    terminal_job("split", 130);
}

#[test]
fn terminal_hangup_reaches_session_leaders_command() {
    terminal_job("hangup", 129);
}

#[test]
fn terminal_preserves_job_control_and_handled_interrupt() {
    for mode in ["suspend", "background", "interrupt"] {
        terminal_job(mode, 37);
    }
}

#[test]
fn mixed_terminals_arm_but_preexisting_child_keeps_original_path() {
    let pty = "import fcntl,termios; m,s=os.openpty(); os.set_inheritable(m,True)";
    let script = r#"import os, signal, sys
p=os.getppid()
assert os.getpgrp()==p
# sigtimedwait temporarily removes the waited signals from the visible SigBlk.
for line in open(f'/proc/{p}/status'):
    if line.startswith('SigCgt:') or (sys.argv[1]=='old' and line.startswith('SigBlk:')):
        assert not int(line.split()[1],16) & 0x4003
assert not signal.pthread_sigmask(signal.SIG_BLOCK, []) & {signal.SIGHUP, signal.SIGINT, signal.SIGTERM}
if sys.argv[1]=='tty':
    import subprocess
    probe = """import os, select
parent = os.pidfd_open(os.getpid())
if os.fork(): os._exit(0)
select.select([parent], [], [])
print(os.getppid())"""
    assert int(subprocess.check_output([sys.executable, '-c', probe])) != p
print(os.getpid(),file=open('command','w'))
os.read(0,1)"#;
    for setup in [
        format!("{pty}; fcntl.ioctl(s,termios.TIOCSCTTY,0)"),
        format!("{pty}; os.dup2(s,1)"),
        "if not os.fork():\n    print(os.getpid(),file=open('old','w'))\n    signal.pause()".into(),
    ] {
        let mode = if setup.starts_with("if") {
            "old"
        } else {
            "tty"
        };
        let start = || Job::start(&setup, &["python3", "-c", script, mode], Stdio::null());
        let mut job = start();
        if mode == "old" {
            job.track("old");
        }
        drop(job.host.stdin.take());
        job.finish(0);
        if let Some(old) = job.pins.get(1) {
            pidfd_send_signal(old, Signal::KILL).unwrap();
        } else {
            drop(job);
            let mut stopped = start();
            stopped.track("command");
            stopped.send(Signal::TERM);
            stopped.finish(143);
            assert!(reaped(&stopped.pins[1]));
        }
    }
}
