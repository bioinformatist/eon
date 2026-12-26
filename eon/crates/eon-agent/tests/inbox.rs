#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

use serde_json::{Value, from_str, json};
use std::{fs, path::Path, process::Command};

fn setup(root: &Path, nudge_log: &Path, alarm: i64) {
    fs::create_dir_all(root.join("state")).unwrap();
    fs::create_dir_all(root.join("work")).unwrap();
    let cfg = format!(
        "state_file = '{r}/state/anchor'\nlog_file = '{r}/state/decisions.jsonl'\n\
         [inbox]\nalarm_seconds = {alarm}\n\
         nudge_command = ['sh', '-c', 'printf \"%s|%s|%s|%s|%s\\n\" \"$1\" \"$2\" \"$3\" \"$4\" \"$5\" >> \"$0\"', \
         '{log}', '{{pane}}', '{{bead}}', '{{agent}}', '{{id}}', '{{inbox}}']\n\
         [[backends]]\nname = 'fake'\nroles = ['implement']\nguard = ['true']\nallow_unknown_quota = true\n\
         [backends.commands]\nmedium = ['true', '{{prompt}}']\nhigh = ['true', '{{prompt}}']\n",
        r = root.display(),
        log = nudge_log.display(),
    );
    fs::write(root.join("config.toml"), cfg).unwrap();
}

fn run(root: &Path, cmd: &str) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_rota"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", root)
        .env("ROTA_CONFIG", root.join("config.toml"))
        .current_dir(root)
        .args(cmd.split_whitespace())
        .output()
        .unwrap();
    let code = out.status.code().unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    (code, stdout, stderr)
}

fn file_ask(tail: &str) -> (tempfile::TempDir, Value) {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    setup(root, &root.join("log"), i64::MAX);
    let path = root.join("I");
    let ask = "inbox ask --bead b --agent a --kind REQUEST --pane test";
    let (c, out, _) = run(root, &format!("{ask} --inbox {} {tail}", path.display()));
    assert_eq!((c, out.trim()), (0, "1"), "{tail}");
    let rows: Value = from_str(&run(root, "inbox ls").1).unwrap();
    (d, rows[0].clone())
}

#[test]
fn help_flag_as_recommendation_is_stored() {
    let (_, row) = file_ask("--rec -h -- question");
    assert_eq!(row["recommendation"], "-h");
    assert_eq!(row["text"], "question");
}

#[test]
fn help_inside_implicit_question_is_stored() {
    assert_eq!(file_ask("try --help").1["text"], "try --help");
}

#[test]
fn help_inside_implicit_answer_is_delivered() {
    let (d, row) = file_ask("-- -h");
    assert_eq!(row["text"], "-h");
    let (c, out, _) = run(d.path(), "inbox answer 1 try --help");
    let line = fs::read_to_string(d.path().join("I")).unwrap_or_default();
    assert!(c == 0 && line.ends_with("try --help\n"), "{out}");
}

#[test]
fn explicit_alarm_overrides_configured_threshold() {
    let (d, _) = file_ask("--created 1970-01-01T00:00:00Z -- old");
    let root = d.path();
    assert_eq!(run(root, "inbox ls --alarm").0, 0);
    let (c, out, _) = run(root, "inbox ls --alarm 1s");
    let rows: Value = from_str(&out).unwrap();
    assert_eq!((c, rows[0]["id"].as_str()), (3, Some("1")));
    assert_eq!(rows[0]["overdue"], true);
}

#[test]
fn inbox_cli_round_trip_alarm_and_malformed_rejection() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (inb_p, log) = (root.join("work/INBOX.md"), root.join("nudge.log"));
    setup(root, &log, 900);
    let inb = inb_p.to_str().unwrap();

    // User help hides fleet/experimental inbox; inbox --help marks it fleet/experimental.
    assert!(!run(root, "--help").1.contains("inbox"));
    let (c, out, _) = run(root, "inbox --help");
    assert_eq!((c, out.contains("Fleet/experimental")), (0, true));

    // Register a builder without hand-editing any watch list.
    let w = format!("inbox watch --bead eon-test.1 --agent -h --pane test.1 --inbox {inb}");
    assert_eq!(run(root, &w).0, 0);
    let (c, out, _) = run(root, "inbox watched");
    let wrows: Value = from_str(&out).unwrap();
    let wlen = wrows.as_array().unwrap().len();
    assert_eq!((c, wlen, wrows[0]["pane"].as_str()), (0, 1, Some("test.1")));

    // File a fresh ask inheriting pane/inbox from watched.jsonl; fresh ask does not alarm (exit 0).
    let a1 = "inbox ask --bead eon-test.1 --agent -h --kind REQUEST --rec Approve -- Raise?";
    let (c, out, _) = run(root, a1);
    assert_eq!((c, out.trim()), (0, "1"));
    let (c, out, _) = run(root, "inbox ls --alarm --json");
    assert_eq!((c, from_str::<Value>(&out).unwrap()), (0, json!([])));

    // Overdue ask (>15 min) raises alarm (exit 3) with overdue JSON row.
    let a2 = "inbox ask --bead eon-test.1 --agent -h --kind BLOCKED --created 2026-01-01T00:00:00Z -- Stuck";
    let (c, out, _) = run(root, a2);
    assert_eq!((c, out.trim()), (0, "2"));
    let (c, out, _) = run(root, "inbox ls --alarm --json");
    let rows: Value = from_str(&out).unwrap();
    let r = (
        rows.as_array().unwrap().len(),
        rows[0]["id"].as_str(),
        rows[0]["overdue"].as_bool(),
    );
    assert_eq!((c, r), (3, (1, Some("2"), Some(true))));

    // Answer overdue ask: updates INBOX.md, invokes nudge_command, clears alarm, rejects re-answer.
    let (c, out, _) = run(root, "inbox answer 2 --json -- Unblocked");
    let aj: Value = from_str(&out).unwrap();
    let read = |p: &Path| fs::read_to_string(p).unwrap();
    let ans = (c, aj["answer"].as_str(), aj["answered"].is_string());
    assert_eq!(ans, (0, Some("Unblocked"), true));
    assert!(read(&inb_p).contains("lead [ask:2]: Unblocked\n"));
    let want_log = format!("test.1|eon-test.1|-h|2|{inb}");
    assert_eq!(read(&log).trim(), want_log);
    assert_eq!(run(root, "inbox ls --alarm --json").0, 0);
    assert_eq!(run(root, "inbox answer 2 -- Duplicate").0, 2);

    // Malformed record exits 1 with path:line on stderr, empty stdout, and file untouched.
    let req = root.join("state/inbox/requests.jsonl");
    let corrupt = format!("{}{{bad json\n", read(&req));
    fs::write(&req, &corrupt).unwrap();
    let (c, out, err) = run(root, "inbox ls --alarm --json");
    assert_eq!((c, out.is_empty()), (1, true));
    assert!(err.contains(&format!("{}:3: malformed inbox record:", req.display())));
    assert_eq!(read(&req), corrupt);
}
