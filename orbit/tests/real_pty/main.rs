//! The real-PTY checks: each starts the Orbit at `ORBIT_BIN` on
//! Orbit's command line, drives it through ORBS v16 and management
//! messages encoded and decoded by the canonical `eon-orbit-protocol` codec, and
//! checks how the session, its child and its socket end.
//!
//! The checks are ignored by default, so `cargo test` stays quick; nix/orbit-checks.nix
//! runs each as its own check, `real-pty --ignored --exact NAME`. A check's
//! child script, tests/NAME-shell.sh, comes from the variable nix/orbit-checks.nix sets,
//! or from the source tree.

#[expect(unsafe_code, reason = "the test needs native child-process probes")]
#[path = "../support/process.rs"]
mod native_process;
#[path = "../../src/pid.rs"]
mod pid;
#[path = "../support/temp_dir.rs"]
mod temp_dir;

mod kitty;
mod support;

// Declare the check modules outside `checks!` so cargo fmt and rustfmt
// traverse every real-PTY module under tests/real_pty.
mod attach_allow;
mod client_embed;
mod clipboard;
mod clipboard_pressure;
mod command_line;
mod delayed_output;
mod descendant_exit;
mod detached_exit;
mod detached_observer;
mod guardian_containment;
mod held_attach;
mod history;
mod history_text;
mod interactive_pressure;
mod job_control;
mod key_live;
mod kitty_cap;
mod kitty_erase;
mod kitty_exit;
mod kitty_placements;
mod kitty_pressure;
mod kitty_reattach;
mod kitty_replacement;
mod kitty_screens;
mod kitty_scroll;
mod late_observer;
mod lease_input;
mod lifecycle;
mod management_lease;
mod management_record;
mod mouse;
mod observer_finish;
mod palette_reset;
mod paste_flood;
mod pixel_size;
mod preview;
mod program_status;
mod pty_reopen;
mod refused_flush;
mod reply_pressure;
mod request_half_close;
mod return_to_live;
mod schema_mismatch;
mod scroll;
mod selection;
mod selection_tick;
mod silent_peer;
mod slow_observer;
mod stale_socket;
mod stopped_client_exit;
mod synchronized_output;
mod terminal_identity;
mod terminal_replies;
mod three_attach;
// Holds the child unreaped with Linux's PTRACE_SEIZE.
#[cfg(target_os = "linux")]
mod unreaped_stop;
mod unsupported;
mod visible_text;

macro_rules! checks {
    ($($(#[$gate:meta])* $check:ident),* $(,)?) => {$(
        $(#[$gate])*
        #[test]
        #[ignore = "drives the Orbit at ORBIT_BIN through a real PTY"]
        fn $check() {
            support::serial(stringify!($check), $check::run);
        }
    )*};
}

checks!(
    attach_allow,
    client_embed,
    clipboard,
    clipboard_pressure,
    command_line,
    delayed_output,
    descendant_exit,
    detached_exit,
    detached_observer,
    guardian_containment,
    held_attach,
    history,
    history_text,
    interactive_pressure,
    job_control,
    key_live,
    kitty_cap,
    kitty_erase,
    kitty_exit,
    kitty_placements,
    kitty_pressure,
    kitty_reattach,
    kitty_replacement,
    kitty_screens,
    kitty_scroll,
    late_observer,
    lease_input,
    lifecycle,
    management_lease,
    management_record,
    mouse,
    observer_finish,
    palette_reset,
    paste_flood,
    pixel_size,
    preview,
    program_status,
    pty_reopen,
    refused_flush,
    reply_pressure,
    request_half_close,
    return_to_live,
    schema_mismatch,
    scroll,
    selection,
    selection_tick,
    silent_peer,
    slow_observer,
    stale_socket,
    stopped_client_exit,
    synchronized_output,
    terminal_identity,
    terminal_replies,
    three_attach,
    // Holds the child unreaped with Linux's PTRACE_SEIZE.
    #[cfg(target_os = "linux")]
    unreaped_stop,
    unsupported,
    visible_text,
);

#[test]
fn running_host_identity() {
    use std::{env, fs, process::Command};
    use support::{TempDir, executable};

    eon_test_support::require_test_sandbox();
    let dir = TempDir::new();
    let launch = r#"#!/bin/sh
case "$2" in */inner.sock) if [ -x "$0-inner" ]; then exec "$0-inner" "$@"; fi;; esac
exec "$0-host" "$@"
"#;
    let launcher = executable(&dir, "run", launch);
    executable(&dir, "eon-orbit", "#!/bin/sh\nexit 42\n");
    let host = dir.join("run-host");
    let path = format!("{}:{}", dir.display(), env::var("PATH").unwrap());
    for (case, change) in [
        ("delayed_output", ""),
        ("delayed_output", "rm run-host"),
        ("delayed_output", "mv new run-host"),
        ("client_embed", ""),
        ("client_embed", "different inner host"),
    ] {
        if !host.exists() {
            fs::copy(env!("CARGO_BIN_EXE_eon-orbit"), &host).unwrap();
        }
        if change == "mv new run-host" {
            fs::copy(&host, dir.join("new")).unwrap();
        } else if change == "different inner host" {
            fs::copy(&host, dir.join("run-inner")).unwrap();
        }
        let script = format!(
            "#!{}\ncd \"$(dirname \"$0\")\"\ntrap '{change}' EXIT\n{}",
            support::bash().display(),
            include_str!("../delayed-output-shell.sh")
        );
        let shell = executable(&dir, "exit", &script);
        let result = Command::new(env::current_exe().unwrap())
            .args(["--ignored", "--exact", case, "--show-output"])
            .env("ORBIT_BIN", &launcher)
            .env("ORBIT_MEMCHECK", "unused-by-real-pty")
            .env("DELAY_SHELL", shell)
            .env("PATH", &path)
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&result.stdout);
        assert_eq!(result.status.success(), change.is_empty(), "{change} {log}");
        if change.is_empty() {
            let sum = Command::new("sha256sum").arg(&host).output().unwrap();
            let sha = std::str::from_utf8(&sum.stdout[..64]).unwrap();
            let path = host.canonicalize().unwrap();
            let (path, start) = (path.display(), launcher.display());
            let expected = format!("sha256={sha} path={path}; started as: {start}");
            let seen = log.lines().find(|l| l.starts_with("orbit host ")).unwrap();
            assert!(seen.ends_with(&expected), "{log}");
            if case == "client_embed" {
                println!("{seen}");
            }
        } else {
            assert!(log.contains("Orbit host changed"), "{log}");
        }
    }
}

#[test]
#[ignore = "the embedder process that client_embed starts, which does nothing on its own"]
fn orbit_client_embed_helper() {
    client_embed::helper();
}

#[test]
#[ignore = "runs the attach example for client_embed, and does nothing on its own"]
fn orbit_attach_example_helper() {
    client_embed::attach_example_helper();
}

#[test]
#[ignore = "the command launched by the job-control relay checks"]
fn orbit_relay_helper() {
    if let Some(path) = std::env::var_os("ORBIT_TEST_RELAY_PID") {
        job_control::relay_command(std::path::Path::new(&path));
    }
}
