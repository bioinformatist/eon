//! Interactive pane launch (`eon agent launch --pane`, fleet/experimental, EON-C40 cl. 5 & 9).

use crate::admissions::Ledger;
use crate::config::{Backend, Config};
use crate::inbox::{self, WatchEntry};
use crate::launch::{self, AdmitMode, Failure, InnerOutcome, Options, io_failure, utf8_path};
use crate::{child, cli::Host, command, decision::Reading, readings, session, slots, wait};
use readings::QuotaMode;
use serde_json::{Value, json};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{ffi::OsString, fs, io::Write, process::Command};

const CLI_LIMIT: Duration = Duration::from_secs(15);
const CREATE_LIMIT: Duration = Duration::from_secs(80);
const POLL: Duration = Duration::from_secs(2);
const NO_START: &str = "cannot start eon";
const MAYBE: &str = "Eon may still have created a pane. Check eon session before trying again, because a retry can start a second agent";
type ReadFn<'a> = dyn FnMut(&Backend, &Path, QuotaMode, &Ledger) -> Reading + 'a;
#[derive(Clone, Debug)]
enum CliFailure {
    ReapedTimeout(String),
    Other(String),
}
type CliOut = Result<(Option<u8>, Vec<u8>), CliFailure>;
type CliFn<'a> = dyn FnMut(&[String], Duration) -> CliOut + 'a;
/// Exit status, Eon's own error code when it gave one, and the detail.
type CliErr = (u8, Option<String>, String);

enum Poll {
    Work,
    Inner(InnerOutcome),
    Dead(String),
    Fatal(String),
    Cli(CliErr),
}

struct Io<'a> {
    caller: &'a Path,
    json: bool,
    program: &'a str,
    load: &'a dyn Fn() -> Result<(Config, PathBuf), Failure>,
    rd: &'a mut ReadFn<'a>,
    cli: &'a mut CliFn<'a>,
    now: &'a dyn Fn() -> Instant,
    sleep: &'a mut dyn FnMut(Duration),
    emit: &'a mut dyn FnMut(bool, &str),
}

impl Io<'_> {
    /// Prints an error object, naming `pane` once its ID is known.
    fn out_json(&mut self, mut v: Value, pane: Option<&str>) {
        if let Some(p) = pane {
            v["error"]["pane"] = p.into();
        }
        if self.json {
            (self.emit)(true, &v.to_string());
        }
    }
    fn cli_err(&mut self, e: CliErr, pane: Option<&str>) -> Failure {
        let at = pane.map_or(String::new(), |p| format!("pane {p}: "));
        let code = e.1.as_deref().unwrap_or("eon-cli-failed");
        let v = json!({"error":{"code":code,"detail":format!("{at}{}", e.2)}});
        self.out_json(v, pane);
        (e.0, at + &human(&e))
    }
    fn admit_err(&mut self, code: u8, d: &str, reasons: &[Value], pane: Option<&str>) {
        let tag = match code {
            wait::HOLD => "agent-unavailable",
            wait::REFUSED => "agent-unsupported",
            _ => return,
        };
        let v = json!({"error":{"code":tag,"detail":d,"reasons":reasons}});
        self.out_json(v, pane);
    }
    fn not_working(&mut self, pane: &str, d: String) -> Failure {
        let v = json!({"error":{"code":"agent-not-working","detail":d}});
        self.out_json(v, Some(pane));
        (1, d)
    }
    fn inner_reasons(&mut self, reasons: &[Value]) {
        for r in reasons {
            if let (Some(b), Some(d)) = (r["backend"].as_str(), r["detail"].as_str()) {
                let why = readings::reason_line(d.as_bytes());
                (self.emit)(false, &format!("{}: {b} [{why}]", self.program));
            }
        }
    }
    fn handle_inner(&mut self, pane: &str, o: InnerOutcome, close: bool, path: &Path) -> Failure {
        if o.code == wait::HOLD || o.code == wait::REFUSED {
            let gone = if close {
                confirm_gone(pane, self.cli)
            } else {
                Ok(())
            };
            // After a confirmed close, only report an outcome that is still present.
            // An unconfirmed close reports `o` as it was read.
            if gone.is_ok()
                && !matches!(slots::private::read::<InnerOutcome>(path, "pane"), Ok(Some(now)) if now == o)
            {
                return self.not_working(pane, format!("pane {pane} exited before becoming ready"));
            }
            self.inner_reasons(&o.reasons);
            return match gone {
                Ok(()) => {
                    let d = format!("pane {pane}: {}", o.detail);
                    self.admit_err(o.code, &d, &o.reasons, Some(pane));
                    (o.code, d)
                }
                Err(ce) => {
                    let d = format!(
                        "inner launch exited {} ({}), but pane {pane} could not be confirmed closed: {ce}",
                        o.code, o.detail
                    );
                    let v = json!({"error":{"code":"pane-close-failed","detail":d,"inner_code":o.code,"reasons":o.reasons}});
                    self.out_json(v, Some(pane));
                    (1, d)
                }
            };
        }
        let clean = readings::reason_line(o.detail.as_bytes());
        let sep = if clean.is_empty() { "" } else { ": " };
        let detail = format!("pane {pane} inner launch exited {}{sep}{clean}", o.code);
        self.not_working(pane, detail)
    }
}

fn human((_, code, d): &CliErr) -> String {
    code.as_ref().map_or(d.clone(), |c| format!("{c}: {d}"))
}

/// Whether a failed create call certainly created nothing: `eon` never started, or it refused
/// before starting anything.
fn created_nothing((exit, code, d): &CliErr) -> bool {
    let refused = matches!(
        code.as_deref(),
        Some("caller-required" | "choose-directory-first")
    );
    matches!(exit, 2 | 3) || refused || (code.is_none() && d.starts_with(NO_START))
}

fn sv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

fn tab_dir(v: &Value) -> Option<PathBuf> {
    if let Some(s) = v.as_str() {
        return Some(PathBuf::from(s));
    }
    let bytes = v.as_array()?.iter().map(|x| u8::try_from(x.as_u64()?).ok());
    Some(PathBuf::from(OsString::from_vec(
        bytes.collect::<Option<_>>()?,
    )))
}

enum Place {
    At(String, Value, bool), // Tab, pane as listed, and if only the window lists it.
    Gone,
}

fn find_pane(snap: &Value, id: &str, moved: bool) -> Option<Place> {
    snap["tabs"].as_array()?.iter().find_map(|t| {
        let pane = t["panes"].as_array()?.iter().find(|p| p["id"] == id)?;
        Some(Place::At(t["id"].as_str()?.into(), pane.clone(), moved))
    })
}

/// Asks the session for pane `id` and, when it does not list it, the whole window, because the
/// pane may have moved. `None` says nothing about it. `left` limits each question.
fn locate(
    cli: &mut CliFn<'_>,
    id: &str,
    left: &dyn Fn() -> Option<Duration>,
) -> Result<Option<Place>, CliErr> {
    let Some(lim) = left() else { return Ok(None) };
    let snap = match cli(&sv(&["session", "--json"]), lim) {
        Err(CliFailure::ReapedTimeout(_)) if lim < CLI_LIMIT => return Ok(None),
        reply => decode(reply)?,
    };
    if let Some(here) = find_pane(&snap, id, false) {
        return Ok(Some(here));
    }
    let Some(lim) = left().filter(|_| snap["tabs"].is_array()) else {
        return Ok(None);
    };
    let ask = sv(&["events", "--json", "--target", id]);
    let (_, out) = cli(&ask, lim).map_err(cli_failure)?;
    let Some(end) = out.iter().position(|b| *b == b'\n') else {
        return Ok(None);
    };
    let line: Value =
        serde_json::from_slice(&out[..end]).map_err(|e| (1, None, format!("bad eon JSON: {e}")))?;
    let Some(code) = line["error"]["code"].as_str() else {
        return Ok(find_pane(&line, id, true));
    };
    // The child was ended, so its exit follows from the code: a refusal's (EON-C39), or that of
    // an error before any frame (EON-C10), whose `unknown-target` can mean another target.
    let refused = line["type"] == "refusal";
    let exit = match code {
        "unknown-target" if refused => return Ok(Some(Place::Gone)),
        "subscriber-limit" if refused => return Ok(None),
        "ambiguous-window-id" | "target-gone" => 3,
        c if c.starts_with("unknown-") || c.starts_with("stale-") => 3,
        "ambiguous-session" | "ambiguous-window" => 1,
        "command-failed" if !refused => 1,
        "invalid-arguments" if !refused => 2,
        _ => 4,
    };
    let detail = line["error"]["detail"].as_str().unwrap_or_default();
    Err((exit, Some(code.into()), detail.into()))
}

fn verdict(pane: &Value, id: &str) -> Result<Poll, String> {
    if pane["live"].as_bool() != Some(true) {
        return Ok(Poll::Dead(format!("pane {id} is no longer live")));
    }
    let Some(state) = pane["attention"]["state"].as_str() else {
        return Err("waiting".into());
    };
    match state {
        "working" => Ok(Poll::Work),
        "needs-input" | "error" | "finished" => {
            let att = &pane["attention"];
            let why = [att["message"].as_str(), att["title"].as_str()]
                .into_iter()
                .flatten()
                .map(|s| readings::reason_line(s.as_bytes()))
                .find(|s| !s.is_empty());
            let why = match why.as_deref() {
                Some(text) => text,
                None if state == "needs-input" => match att["kind"].as_str() {
                    Some("permission") => {
                        "the agent asks for a permission in that pane, and a person must answer it"
                    }
                    Some("question") => "answer the agent's question in that pane",
                    Some("auth") => "sign in through that pane",
                    _ => "provide input in that pane",
                },
                None => return Ok(Poll::Fatal(format!("pane {id} {state}"))),
            };
            Ok(Poll::Fatal(format!("pane {id} {state}: {why}")))
        }
        other => Err(other.into()),
    }
}

fn exec_eon(eon: &Path, args: &[String], lim: Duration) -> CliOut {
    let mut cmd = Command::new(eon);
    cmd.args(args);
    let sub = args.first().map_or("", |s| s);
    let ran = match sub {
        // A stream does not end by itself, and one without a line in time gave no answer.
        "events" => match child::first_line(&mut cmd, lim) {
            Err((child::Why::Timeout, true)) => return Ok((None, Vec::new())),
            ran => ran,
        },
        _ => child::run(&mut cmd, lim, false, child::kill_group),
    };
    let (st, out) = ran.map_err(|(why, gone)| {
        let reaped_timeout = gone && matches!(why, child::Why::Timeout);
        let problem = match why {
            child::Why::Spawn(e) => format!("{NO_START}: {e}"),
            child::Why::Timeout => format!("eon {sub} timed out"),
            child::Why::TooLarge => "eon output exceeds 1 MiB".into(),
            child::Why::Io(e) => format!("cannot wait for eon: {e}"),
        };
        if reaped_timeout {
            CliFailure::ReapedTimeout(problem)
        } else {
            CliFailure::Other(child::report(gone, &problem, "; "))
        }
    })?;
    Ok((st.code().map(|c| c.clamp(0, 255) as u8), out))
}

fn cli_failure(e: CliFailure) -> CliErr {
    let (CliFailure::ReapedTimeout(d) | CliFailure::Other(d)) = e;
    (1, None, d)
}

fn call(cli: &mut CliFn<'_>, args: &[String], lim: Duration) -> Result<Value, CliErr> {
    decode(cli(args, lim))
}

fn decode(reply: CliOut) -> Result<Value, CliErr> {
    let (code, out) = reply.map_err(cli_failure)?;
    if code == Some(0) {
        return serde_json::from_slice(&out).map_err(|e| (1, None, format!("bad eon JSON: {e}")));
    }
    let exit = code.filter(|&c| c != 0).unwrap_or(1);
    if let Ok(v) = serde_json::from_slice::<Value>(&out)
        && let (Some(c), Some(d)) = (v["error"]["code"].as_str(), v["error"]["detail"].as_str())
    {
        return Err((exit, Some(c.into()), d.into()));
    }
    let line = readings::reason_line(&out[..out.len().min(4096)]);
    let sep = if line.is_empty() { "" } else { ": " };
    Err((exit, None, format!("eon exited {exit}{sep}{line}")))
}

fn confirm_gone(pane: &str, cli: &mut CliFn<'_>) -> Result<(), String> {
    let close = sv(&["pane", "close", pane, "--yes", "--json"]);
    let Err(e) = call(cli, &close, CLI_LIMIT) else {
        return Ok(());
    };
    // A moved pane gives `unknown-pane` too. Listed, only an explicit `false` says it ended.
    let place = match locate(cli, pane, &|| Some(CLI_LIMIT)) {
        Ok(Some(Place::At(tab, p, _))) if p["live"] != false => format!("it is in tab {tab}"),
        Ok(Some(_)) => return Ok(()),
        _ => "Eon did not say where it is".into(),
    };
    Err(format!("{}; {place}", human(&e)))
}

fn inner_argv(
    cfg: &Config,
    o: &Options,
    prep: &launch::Prepared,
    host: &Host<'_>,
    p: [&str; 4],
) -> Vec<String> {
    let name = o.name.as_deref().unwrap_or("");
    let fills = [
        (command::NAME, name),
        (command::BEAD, o.bead.as_deref().unwrap_or("")),
        (command::MODEL, o.model.as_deref().unwrap_or("")),
        (command::EFFORT, o.effort.as_deref().unwrap_or("")),
    ];
    let mut a: Vec<String> = cfg
        .pane
        .wrapper
        .iter()
        .map(|s| command::fill(s, &fills))
        .collect();
    a.push(p[0].into());
    a.extend(host.reinvoke.iter().map(|s| (*s).to_owned()));
    a.extend(sv(&[
        "launch",
        "--role",
        o.role.name(),
        "--level",
        o.level.name(),
    ]));
    if let (Some(m), Some(e)) = (&o.model, &o.effort) {
        a.extend(sv(&["--model", m, "--effort", e]));
    }
    if let Some(only) = &o.only {
        a.extend(sv(&["--only", only]));
    }
    if let Some(project) = &o.project {
        a.extend(sv(&["--project", project]));
    }
    a.extend(sv(&["--name", name, "--cwd", &prep.cwd_text]));
    for d in &prep.dirs {
        a.extend(sv(&["--add-dir", d]));
    }
    a.extend(sv(&["--_pane-config", p[1], "--_pane-base", p[2]]));
    a.extend(sv(&["--_pane-outcome", p[3], "--brief", &prep.prompt_path]));
    a
}

pub fn run(
    o: &Options,
    host: &Host<'_>,
    load: &dyn Fn() -> Result<(Config, PathBuf), Failure>,
) -> Result<(), Failure> {
    let Some(eon) = host.eon.as_deref() else {
        return Err((2, "launch --pane requires eon agent".into()));
    };
    let caller = std::env::current_dir()
        .and_then(fs::canonicalize)
        .map_err(io_failure)?;
    let mut rd =
        |b: &Backend, c: &Path, m: QuotaMode, l: &Ledger| readings::check(b, c, m, l, host.session);
    let mut cli = |a: &[String], lim| exec_eon(eon, a, lim);
    let mut slp = std::thread::sleep;
    let mut emit = |stdout: bool, s: &str| {
        let _ = if stdout {
            writeln!(std::io::stdout().lock(), "{s}")
        } else {
            writeln!(std::io::stderr(), "{s}")
        };
    };
    let io = Io {
        caller: &caller,
        json: o.json,
        program: host.program,
        load,
        rd: &mut rd,
        cli: &mut cli,
        now: &Instant::now,
        sleep: &mut slp,
        emit: &mut emit,
    };
    run_with(o, host, io)
}

fn run_with(o: &Options, host: &Host<'_>, mut io: Io<'_>) -> Result<(), Failure> {
    let eon_s = utf8_path(host.eon.as_deref().expect("pane host"), "eon")?;
    let base_s = utf8_path(io.caller, "working directory")?;
    let prep = launch::prepare(o, Some(io.caller))?;
    let mut pre_r = Vec::new();
    let mut raw_sd = PathBuf::new();
    let pre = wait::retry_with(
        o.wait.as_ref(),
        host.program,
        io.now,
        &mut *io.sleep,
        |l| (io.emit)(false, l),
        |a| {
            let (mut cfg, path) = (io.load)()?;
            cfg.anchor_relative_paths(io.caller);
            raw_sd = session::state_dir(&cfg.state_file);
            slots::private::directory(&raw_sd, "pane").map_err(|m| (1, m))?;
            let sd = fs::canonicalize(&raw_sd).map_err(io_failure)?;
            a.retry_every(cfg.wait_retry());
            let r = launch::admit_with(&cfg, o, &prep, host, a, AdmitMode::Precheck, &mut *io.rd);
            if o.json {
                pre_r = a.reasons().to_vec();
            }
            Ok((cfg, path, sd, r?))
        },
    );
    let (cfg, cfg_path, sd) = match pre {
        Ok((c, p, s, _)) => (c, p, s),
        Err((c, mut d)) => {
            match (c, d.as_str()) {
                (1, "unsafe-pane-state-directory") => {
                    d = format!(
                        "Use an owner-only state folder at {raw_sd:?}. You must own it and it cannot be a symlink"
                    );
                    let uid = rustix::process::geteuid().as_raw();
                    if fs::symlink_metadata(&raw_sd)
                        .is_ok_and(|m| m.is_dir() && m.uid() == uid && m.mode() & 0o077 != 0)
                    {
                        d.push_str(". Use chmod 700 on this folder");
                    }
                    let v = json!({"error":{"code":"unsafe-pane-state-directory","detail":d}});
                    io.out_json(v, None);
                }
                (1, "pane-state-directory") => {
                    let v = json!({"error":{"code":"pane-state-error","detail":d}});
                    io.out_json(v, None);
                }
                _ => io.admit_err(c, &d, &pre_r, None),
            }
            return Err((c, d));
        }
    };
    // The project's own tab matters only when no tab is named.
    let repo = match (&o.tab, &o.project) {
        (None, Some(name)) => {
            let repo = fs::canonicalize(&cfg.projects[name].repo)
                .map_err(|e| io_failure(format!("bad project repo: {e}")))?;
            Some((utf8_path(&repo, "project repo")?, repo))
        }
        _ => None,
    };
    let cfg_s = utf8_path(&cfg_path, "config")?;
    let mut tb = tempfile::Builder::new();
    tb.prefix("pane-")
        .permissions(fs::Permissions::from_mode(0o700));
    let odir = tb.tempdir_in(&sd).map_err(io_failure)?;
    let opath = odir.path().join("outcome.json");
    let op_s = utf8_path(&opath, "outcome")?;
    let inner = inner_argv(&cfg, o, &prep, host, [&eon_s, &cfg_s, &base_s, &op_s]);

    let sess = sv(&["session", "--json"]);
    // Read for every placement: a caller that cannot reach Eon learns here that nothing exists.
    let snap = call(io.cli, &sess, CLI_LIMIT).map_err(|e| io.cli_err(e, None))?;
    let project_tab = repo.as_ref().and_then(|(_, repo)| {
        let mut tabs = snap["tabs"].as_array()?.iter();
        let hit = tabs.find(|t| {
            t["pending"].as_bool() == Some(false)
                && tab_dir(&t["directory"]).is_some_and(|d| {
                    d == *repo || fs::canonicalize(&d).ok().as_deref() == Some(repo.as_path())
                })
        })?;
        hit["id"].as_str()
    });
    let mut create = match (o.tab.as_deref().or(project_tab), &repo) {
        (Some(tab), _) => sv(&["pane", "create", "--tab", tab]),
        (None, Some((dir, _))) => sv(&["tab", "create", "--dir", dir]),
        (None, None) => sv(&["pane", "create"]),
    };
    create.extend(sv(&["--json", "--no-focus", "--"]));
    create.extend(inner);
    let indet = |why: String, pane: Option<&str>, io: &mut Io<'_>| -> Failure {
        let at = pane.map_or(String::new(), |p| format!("pane {p}: "));
        if let Ok(Some(o)) = slots::private::read::<InnerOutcome>(&opath, "pane")
            // A wrapper could still retry after this outcome.
            && cfg.pane.wrapper.is_empty()
            && matches!(o.code, wait::HOLD | wait::REFUSED)
        {
            io.inner_reasons(&o.reasons);
            let d = at + &o.detail;
            io.admit_err(o.code, &d, &o.reasons, pane);
            return (o.code, d);
        }
        let d = format!("{at}{why}; {MAYBE}");
        let v = json!({"error":{"code":"pane-create-indeterminate","detail":d}});
        io.out_json(v, pane);
        (1, d)
    };
    let cr = match call(io.cli, &create, CREATE_LIMIT) {
        Ok(v) => v,
        Err(e) if created_nothing(&e) => return Err(io.cli_err(e, None)),
        // The request may have been sent before Eon stopped answering.
        Err((4, c, d)) => return Err(io.cli_err((4, c, format!("{d}; {MAYBE}")), None)),
        Err(e) => return Err(indet(human(&e), None, &mut io)),
    };
    let pane = cr["created"]["pane"].as_str();
    let (Some(tab), Some(pane)) = (cr["created"]["tab"].as_str(), pane) else {
        return Err(indet(
            "eon create reply omitted tab/pane id".into(),
            pane,
            &mut io,
        ));
    };
    let (mut tab, pane, name) = (tab.to_owned(), pane.to_owned(), o.name.as_deref().unwrap());
    let mut ren = sv(&["pane", "rename", "--json"]);
    if let Some(b) = &o.bead {
        ren.extend(sv(&["--tag", b]));
    }
    ren.extend(sv(&["--", &pane, name]));
    let resolve = |cl: bool, fb: Result<String, CliErr>, io: &mut Io<'_>| match slots::private::read(
        &opath, "pane",
    ) {
        Ok(Some(inc)) => io.handle_inner(&pane, inc, cl, &opath),
        Err(m) => io.not_working(&pane, format!("pane {pane}: {m}")),
        Ok(None) => match fb {
            Ok(msg) => io.not_working(&pane, msg),
            Err(e) => io.cli_err(e, Some(&pane)),
        },
    };
    if let Err(e) = call(io.cli, &ren, CLI_LIMIT) {
        if e.0 != 3 || e.1.as_deref() != Some("unknown-pane") {
            return Err(resolve(true, Err(e), &mut io));
        }
        // The rename decides the code (EON-C40), so a failed lookup only leaves the place open.
        let outside = "was outside the caller's session at rename, last seen in tab";
        let (open, why) = match locate(io.cli, &pane, &|| Some(CLI_LIMIT)) {
            Ok(Some(Place::Gone)) => (false, "exited before rename".into()),
            Ok(Some(Place::At(tab, _, true))) => (true, format!("{outside} {tab}")),
            Ok(Some(Place::At(tab, ..))) => (true, format!("was not renamed and is in tab {tab}")),
            _ => (true, "was not renamed. Eon did not say where it is".into()),
        };
        return Err(resolve(open, Ok(format!("pane {pane} {why}")), &mut io));
    }

    let lim = Duration::from_secs(cfg.pane.check_seconds);
    let cw = wait::Wait {
        limit: lim,
        text: format!("{}s", cfg.pane.check_seconds),
    };
    let deadline = (io.now)() + lim;
    let mut last = format!(
        "pane {pane} did not reach working within {}s",
        cfg.pane.check_seconds
    );
    let polled = wait::retry_with(
        Some(&cw),
        host.program,
        io.now,
        &mut *io.sleep,
        |_| {},
        |att| {
            att.retry_every(POLL);
            match slots::private::read(&opath, "pane") {
                Ok(Some(inc)) => return Ok(Poll::Inner(inc)),
                Err(m) => return Ok(Poll::Dead(format!("pane {pane}: {m}"))),
                Ok(None) => {}
            }
            let left = || {
                let left = deadline.saturating_duration_since((io.now)());
                let left = left.checked_sub(child::REAP).filter(|d| !d.is_zero());
                left.map(|d| d.min(CLI_LIMIT))
            };
            let ended = format!("pane {pane} exited before becoming ready");
            let seen;
            (tab, seen) = match locate(io.cli, &pane, &left) {
                Ok(Some(Place::At(tab, seen, _))) => (tab, seen),
                Ok(Some(Place::Gone)) => return Ok(Poll::Dead(ended)),
                Ok(None) => return Err((wait::HOLD, last.clone())),
                Err(e) => return Ok(Poll::Cli(e)),
            };
            match verdict(&seen, &pane) {
                Ok(done) => Ok(done),
                Err(st) => {
                    last = format!("pane {pane} still {st}");
                    Err((wait::HOLD, last.clone()))
                }
            }
        },
    );
    match polled {
        Ok(Poll::Work) => {}
        Ok(Poll::Inner(inc)) => return Err(io.handle_inner(&pane, inc, true, &opath)),
        Ok(Poll::Dead(r)) => return Err(resolve(false, Ok(r), &mut io)),
        Ok(Poll::Fatal(r)) => return Err(resolve(true, Ok(r), &mut io)),
        Ok(Poll::Cli(e)) => return Err(resolve(true, Err(e), &mut io)),
        Err((_, d)) => {
            let msg = d.replace("; still held after waiting ", " after ");
            return Err(resolve(true, Ok(msg), &mut io));
        }
    }
    if let Some(bead) = &o.bead {
        let dir = prep.brief.as_ref().and_then(|(p, _)| p.parent()).unwrap();
        let w = WatchEntry {
            bead: bead.clone(),
            agent: name.into(),
            pane: name.into(),
            inbox: dir.join("INBOX.md"),
            cwd: prep.cwd.clone(),
        };
        if let Err((_, m)) = inbox::register_watch(&cfg.state_file, w) {
            let p = host.program;
            (io.emit)(
                false,
                &format!("{p}: warning: could not register agent with inbox: {m}"),
            );
        }
    }
    let out = if o.json {
        json!({"pane":pane,"tab":tab,"name":name,"bead":o.bead}).to_string()
    } else {
        pane
    };
    (io.emit)(true, &out);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota::now_ms;
    use std::cell::{Cell, RefCell};
    use std::os::unix::ffi::OsStrExt;

    fn okj(v: Value) -> CliOut {
        Ok((Some(0), v.to_string().into_bytes()))
    }
    /// An `eon` failure: its JSON, or plain text when it gives no code.
    fn errj(e: u8, c: &str, d: &str) -> CliOut {
        if c.is_empty() {
            return Ok((Some(e), d.into()));
        }
        Ok((
            Some(e),
            json!({"error":{"code":c,"detail":d}})
                .to_string()
                .into_bytes(),
        ))
    }
    fn tj(id: &str, d: &Path, pend: bool, ps: Value) -> Value {
        json!({"id":id,"directory":d.to_str().unwrap(),"pending":pend,"panes":ps})
    }
    fn pj(id: &str, live: bool, att: Value) -> Value {
        json!({"id":id,"live":live,"attention":att})
    }
    fn s1(id: &str, d: &Path, ps: Value) -> Value {
        json!({"tabs":[tj(id, d, false, ps)]})
    }
    fn sp(s: &str) -> Vec<&str> {
        s.split_whitespace().collect()
    }
    fn mk_env(extra: &str, rel: bool) -> (tempfile::TempDir, [PathBuf; 5]) {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        let (c, repo, w) = (r.join("c"), r.join("r"), r.join("w"));
        for p in [&c, &repo, &w] {
            fs::create_dir_all(p).unwrap();
        }
        let br = w.join("prompt.md");
        fs::write(&br, "task\n").unwrap();
        let rd = r.display();
        let (sf, lf) = if rel {
            ("s/a".into(), "s/d".into())
        } else {
            (format!("{rd}/s/a"), format!("{rd}/s/d"))
        };
        let cfg = r.join("agent.toml");
        fs::write(
            &cfg,
            format!(
                "state_file='{sf}'\nlog_file='{lf}'\n{extra}\n[projects.eon]\nrepo='{}'\nagents_root='{}'\n",
                repo.display(),
                w.display()
            ),
        )
        .unwrap();
        (d, [c, repo, w, br, cfg])
    }
    fn drive(
        p: &[PathBuf; 5],
        args: &str,
        sess: &readings::SessionReader<'_>,
        cli: &mut CliFn<'_>,
    ) -> (Result<(), Failure>, Vec<String>, Vec<String>, Vec<u64>) {
        drive_at(p, args, sess, cli, &Cell::new(Instant::now()))
    }
    fn drive_at(
        p: &[PathBuf; 5],
        args: &str,
        sess: &readings::SessionReader<'_>,
        cli: &mut CliFn<'_>,
        clk: &Cell<Instant>,
    ) -> (Result<(), Failure>, Vec<String>, Vec<String>, Vec<u64>) {
        let mut a = sv(&sp(args));
        if !a.iter().any(|x| x == "--brief") {
            a.extend(sv(&["--brief", p[3].to_str().unwrap()]));
        }
        let opts = launch::parse(&a).unwrap();
        let host = Host {
            program: "eon agent",
            reinvoke: &["agent"],
            eon: Some("/bin/eon".into()),
            ..Host::rota(sess)
        };
        let cp = fs::canonicalize(&p[4]).unwrap();
        let load = || {
            let txt = fs::read_to_string(&cp).map_err(|x| (2, x.to_string()))?;
            Ok((
                Config::parse(&txt, "eon agent").map_err(|x| (2, x))?,
                cp.clone(),
            ))
        };
        let slp = RefCell::new(Vec::new());
        let (outs, errs) = (RefCell::new(Vec::new()), RefCell::new(Vec::new()));
        let mut rd = |b: &Backend, c: &Path, m: QuotaMode, l: &Ledger| {
            readings::check_quota_only(b, c, m, l, sess)
        };
        let mut sf = |d: Duration| {
            slp.borrow_mut().push(d.as_secs());
            clk.set(clk.get() + d);
        };
        let mut em = |o: bool, s: &str| (if o { &outs } else { &errs }).borrow_mut().push(s.into());
        let io = Io {
            caller: &p[0],
            json: opts.json,
            program: host.program,
            load: &load,
            rd: &mut rd,
            cli,
            now: &|| clk.get(),
            sleep: &mut sf,
            emit: &mut em,
        };
        (
            run_with(&opts, &host, io),
            outs.into_inner(),
            errs.into_inner(),
            slp.into_inner(),
        )
    }
    fn no_cli(_: &[String], _: Duration) -> CliOut {
        panic!("no CLI")
    }
    /// Reusable mock Eon CLI for create -> rename -> poll -> close flows.
    struct Mock {
        tabs: Value,
        tab: &'static str,
        pane: &'static str,
        create_res: Option<CliOut>,
        rename_err: Option<(u8, &'static str)>,
        poll_err: Option<(u8, &'static str)>,
        close_err: Option<(u8, &'static str)>,
        polls: Vec<Value>,
        /// Answers of `eon events`, in turn.
        events: Vec<CliOut>,
        outcome: Option<u8>,
        outcome_mode: u32,
        outcome_at: usize,
        opath: Option<PathBuf>,
        calls: Vec<Vec<String>>,
        limits: Vec<u64>,
        create_lim: u64,
        closes: usize,
        dir_mode: u32,
    }
    impl Mock {
        fn new(repo: &Path, polls: Vec<Value>) -> Self {
            Self {
                tabs: s1("t2", repo, json!([])),
                tab: "t2",
                pane: "p9",
                create_res: None,
                rename_err: None,
                poll_err: None,
                close_err: None,
                polls,
                events: vec![refusal("unknown-target")],
                outcome: None,
                outcome_mode: 0o600,
                outcome_at: 2,
                opath: None,
                calls: Vec::new(),
                limits: Vec::new(),
                create_lim: 0,
                closes: 0,
                dir_mode: 0,
            }
        }
        fn maybe_write(&self, step: usize) {
            if let (Some(code), Some(op)) = (self.outcome, &self.opath)
                && self.outcome_at == step
            {
                if code == 0 {
                    fs::write(op, "not a record").unwrap();
                } else {
                    let rec = InnerOutcome {
                        code,
                        detail: "why".into(),
                        reasons: vec![json!({"backend":"b1","detail":"cap"})],
                    };
                    launch::write_outcome(op, &rec);
                }
                fs::set_permissions(op, fs::Permissions::from_mode(self.outcome_mode)).unwrap();
            }
        }
        fn step(&mut self, a: &[String], lim: Duration) -> CliOut {
            self.calls.push(a.to_vec());
            if a.first().map(String::as_str) == Some("pane")
                && a.get(1).map(String::as_str) == Some("close")
            {
                assert_eq!(a, &sv(&["pane", "close", self.pane, "--yes", "--json"]));
                self.closes += 1;
                return match self.close_err {
                    None => okj(json!({})),
                    Some((e, c)) => errj(e, c, "fail"),
                };
            }
            if a[0] == "events" {
                assert_eq!(a, sp("events --json --target p9"));
                self.events.rotate_left(1);
                return self.events.last().unwrap().clone();
            }
            let n = self.calls.iter().filter(|c| c[0] != "events").count();
            match n {
                1 => okj(self.tabs.clone()),
                2 => {
                    self.create_lim = lim.as_secs();
                    let i = a.iter().position(|x| x == "--_pane-outcome").unwrap();
                    let op = PathBuf::from(&a[i + 1]);
                    self.dir_mode = fs::metadata(op.parent().unwrap())
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777;
                    self.opath = Some(op);
                    self.maybe_write(2);
                    self.create_res.take().unwrap_or_else(|| {
                        okj(json!({"created":{"tab":self.tab,"pane":self.pane}}))
                    })
                }
                3 => {
                    self.maybe_write(3);
                    match self.rename_err {
                        None => okj(json!({})),
                        Some((e, c)) => errj(e, c, "gone"),
                    }
                }
                _ => {
                    self.maybe_write(n);
                    if n == 4
                        && let Some((e, c)) = self.poll_err.take()
                    {
                        return errj(e, c, "down");
                    }
                    self.limits.push(lim.as_secs());
                    let idx = (n - 4).min(self.polls.len() - 1);
                    okj(self.polls[idx].clone())
                }
            }
        }
    }
    /// The first line of `eon events`, whose child was then ended.
    fn line(v: Value) -> CliOut {
        Ok((None, format!("{v}\n").into_bytes()))
    }
    fn refusal(code: &str) -> CliOut {
        line(json!({"type":"refusal","error":{"code":code,"detail":"why"}}))
    }
    fn jv(s: &str) -> Value {
        serde_json::from_str(s).unwrap()
    }
    fn wk(tab: &str, d: &Path, pane: &str) -> Value {
        s1(tab, d, json!([pj(pane, true, json!({"state":"working"}))]))
    }
    fn run_m(
        p: &[PathBuf; 5],
        a: &str,
        m: &mut Mock,
    ) -> (Result<(), Failure>, Vec<String>, Vec<String>, Vec<u64>) {
        drive(p, a, &|_| Err("no".into()), &mut |x, l| m.step(x, l))
    }
    const OK_B: &str = "[pane]\nwrapper=['scope.sh','{name}','{bead}']\n[[backends]]\nname='b1'\nroles=['implement','review','lead']\nguard=['true']\nallow_unknown_quota=true\n[backends.commands]\nmedium=['codex','{prompt}']\nhigh=['codex','{prompt}']\n";

    #[test]
    fn pane_launch_tab_discovery_name_tag_and_focus() {
        use CliFailure::{Other, ReapedTimeout};
        let (_d, p) = mk_env(OK_B, true);
        let cwds = p[2].to_str().unwrap();
        let mut m = Mock::new(&p[1], vec![wk("t2", &p[1], "p9")]);
        let t0 = json!({"id":"t0","directory":p[1].to_str().unwrap(),"panes":[]});
        let t2 =
            json!({"id":"t2","directory":p[1].as_os_str().as_bytes(),"pending":false,"panes":[]});
        m.tabs = json!({"tabs":[t0, tj("t1",&p[1],true,json!([])), t2]});
        let cmd =
            format!("--pane --project eon --name short-name --bead eon-4q2ww --json --cwd {cwds}");
        let (res, out, _, _) = run_m(&p, &cmd, &mut m);
        res.unwrap();
        assert_eq!(m.calls[0], ["session", "--json"]);
        assert_eq!(m.create_lim, CREATE_LIMIT.as_secs());
        let want = sp(
            "pane create --tab t2 --json --no-focus -- scope.sh short-name eon-4q2ww /bin/eon agent launch",
        );
        assert_eq!(&m.calls[1][..13], want.as_slice());
        let inner = &m.calls[1][13..];
        let cpath = fs::canonicalize(&p[4]).unwrap();
        for pair in [
            ["--role", "implement"],
            ["--level", "high"],
            ["--project", "eon"],
            ["--name", "short-name"],
            ["--_pane-config", cpath.to_str().unwrap()],
            ["--_pane-base", p[0].to_str().unwrap()],
            ["--cwd", cwds],
            ["--brief", p[3].to_str().unwrap()],
        ] {
            assert!(inner.windows(2).any(|w| w == pair), "{pair:?}");
        }
        assert!(
            !inner
                .iter()
                .any(|x| matches!(x.as_str(), "--pane" | "--json" | "--bead" | "--wait"))
        );
        assert_eq!(
            m.calls[2],
            sp("pane rename --json --tag eon-4q2ww -- p9 short-name").as_slice()
        );
        assert!(m.calls.iter().all(|c| {
            !c.iter()
                .any(|x| matches!(x.as_str(), "switch" | "focus" | "popup"))
        }));
        assert_eq!(
            jv(&out[0]),
            json!({"pane":"p9","tab":"t2","name":"short-name","bead":"eon-4q2ww"})
        );
        assert!(!p[0].join("s/d").exists());

        let mut m2 = Mock::new(&p[1], vec![wk("t3", &p[1], "p10")]);
        (m2.tabs, m2.tab, m2.pane) = (json!({"tabs":[tj("t1",&p[1],true,json!([]))]}), "t3", "p10");
        let (r2, o2, _, _) = run_m(
            &p,
            "--pane --project eon --name lead-1 --role lead",
            &mut m2,
        );
        r2.unwrap();
        let tab_c = [
            "tab",
            "create",
            "--dir",
            p[1].to_str().unwrap(),
            "--json",
            "--no-focus",
            "--",
            "scope.sh",
            "lead-1",
            "",
            "/bin/eon",
            "agent",
            "launch",
        ];
        assert_eq!(
            (&m2.calls[1][..13], o2.as_slice()),
            (&tab_c.map(String::from)[..], &["p10".into()][..])
        );

        let broken = Err(Other("cannot wait for eon: broken pipe".into()));
        // Only a refusal before anything starts promises that no pane exists.
        let ind = "pane-create-indeterminate";
        let (caller, choose) = ("caller-required", "choose-directory-first");
        let down = "supervisor-unavailable";
        let spawn = Err(Other(format!("{NO_START}: no such file")));
        let cases = [
            (spawn, 1, "eon-cli-failed"),
            (errj(1, "terminal-start", "x"), 1, ind),
            (errj(1, "terminal-start", "cannot start eon here"), 1, ind),
            (errj(1, caller, "x"), 1, caller),
            (errj(1, choose, "x"), 1, choose),
            (errj(2, "invalid-arguments", "x"), 2, "invalid-arguments"),
            (errj(2, "", "x"), 2, "eon-cli-failed"),
            (Err(ReapedTimeout("eon pane timed out".into())), 1, ind),
            (okj(json!({})), 1, ind),
            (Ok((Some(0), b"{".to_vec())), 1, ind),
            (Ok((None, Vec::new())), 1, ind),
            (broken, 1, ind),
            (errj(3, "unknown-tab", "x"), 3, "unknown-tab"),
            (errj(4, down, "x"), 4, down),
        ];
        let start = || errj(1, "terminal-start", "x");
        let partial = || okj(json!({"created":{"pane":"p9"}}));
        let lost = || Err(ReapedTimeout("eon pane timed out".into()));
        let hold = "agent-unavailable";
        let records = [
            (start(), 1, ind, Some(0), 0o600, None),
            (start(), 1, ind, Some(75), 0o644, None),
            (start(), 1, ind, Some(2), 0o600, None),
            (errj(4, down, "x"), 4, down, Some(75), 0o600, None),
            (start(), 1, ind, Some(75), 0o600, None),
            (lost(), 1, ind, Some(75), 0o600, None),
            (partial(), 1, ind, Some(75), 0o600, Some("p9")),
            (partial(), 1, ind, None, 0o600, Some("p9")),
            (partial(), 1, ind, Some(75), 0o644, Some("p9")),
        ];
        let (_dir, direct) = mk_env(&OK_B[OK_B.find("[[backends]]").unwrap()..], true);
        let unwrapped = [
            (start(), 1, ind, Some(75), 0o644, None),
            (start(), 1, ind, Some(2), 0o600, None),
            (start(), 75, hold, Some(75), 0o600, None),
            (start(), 69, "agent-unsupported", Some(69), 0o600, None),
            (partial(), 75, hold, Some(75), 0o600, Some("p9")),
            (lost(), 69, "agent-unsupported", Some(69), 0o600, None),
        ];
        let absent = cases.map(|(r, e, c)| (r, e, c, None, 0o600, None));
        let wrapped = absent.into_iter().chain(records).map(|row| (&p, row));
        for (p, (bad, ex, code, outcome, mode, pane)) in
            wrapped.chain(unwrapped.map(|row| (&direct, row)))
        {
            let mut mt = Mock::new(&p[1], vec![]);
            (mt.outcome, mt.outcome_mode) = (outcome, mode);
            mt.create_res = Some(bad);
            let (rt, ot, errs, _) = run_m(p, "--pane --project eon --name t1 --json", &mut mt);
            let (e, v) = (rt.unwrap_err(), jv(&ot[0]));
            let got = (e.0, v["error"]["code"].clone(), mt.calls.len());
            assert_eq!(got, (ex, json!(code), 2), "{}", e.1);
            assert_eq!(v["error"]["pane"], json!(pane));
            if matches!(ex, 75 | 69) {
                assert_eq!(e.1, pane.map_or("why", |_| "pane p9: why"));
                assert_eq!(v["error"]["detail"], e.1);
                let reasons = json!([{"backend":"b1","detail":"cap"}]);
                assert_eq!(v["error"]["reasons"], reasons);
                assert!(errs.iter().any(|line| line.contains("b1 [cap]")));
            }
            for text in [&e.1, v["error"]["detail"].as_str().unwrap()] {
                if let Some(id) = pane {
                    assert!(text.contains(id), "{text}");
                }
                assert_eq!(text.contains(MAYBE), code == ind || ex == 4, "{text}");
            }
        }
    }

    #[test]
    fn placement_changes_only_the_create_call() {
        let (_d, p) = mk_env(OK_B, false);
        fs::create_dir(p[1].join(".git")).unwrap();
        let inner = |options: &str, place: &str, project: &str| {
            let mut m = Mock::new(&p[1], vec![wk("t2", &p[1], "p9")]);
            let (r, _, errs, _) = run_m(&p, &format!("--pane --name n1 {options}"), &mut m);
            r.unwrap();
            assert_eq!(m.calls.len(), 4, "read, create, rename, poll");
            let at = m.calls[1].iter().position(|x| x == "--").unwrap();
            let mut inner = m.calls[1].split_off(at);
            let want = format!("{place} --json --no-focus");
            assert_eq!(m.calls[1].join(" "), want, "{options}");
            let mut lines = errs.iter().filter_map(|l| l.split_once("project: "));
            assert_eq!(lines.next().map_or("", |l| l.1), project, "{options}");
            let outcome = inner.iter().position(|x| x == "--_pane-outcome").unwrap();
            inner.remove(outcome + 1);
            inner
        };
        let repo = format!("--cwd {}", p[1].display());
        let by_cwd = "eon (from the working directory's repository)";
        for (options, default, project) in [
            (
                "--project eon",
                "pane create --tab t2",
                "eon (from --project)",
            ),
            ("", "pane create", ""),
            (&repo, "pane create", by_cwd),
        ] {
            let named = format!("{options} --tab t7");
            let named = inner(&named, "pane create --tab t7", project);
            assert_eq!(named, inner(options, default, project), "{options}");
            let passed = named.iter().any(|x| x == "--project");
            assert_eq!(passed, options.contains("--project"));
        }
    }

    #[test]
    fn pane_launch_guard_floors_stale_and_early_refusals() {
        let cx = "[[backends]]\nname='cx'\naccount='cx'\nroles=['implement']\nguard=['true']\n[backends.commands]\nmedium=['codex','{prompt}']\nhigh=['codex','{prompt}']\n[backends.quota]\nparser='eon_codex'\n[backends.limits.implement.min_remaining]\n'*'=20\n";
        let (d, p) = mk_env(cx, false);
        let at = now_ms() - 60_000;
        let low = format!(
            r#"{{"codex_quota":{{"state":"fresh","observed_at":{at},"windows":[{{"duration_minutes":300,"remaining_percent":10}}]}}}}"#
        );
        let ls = |_: Instant| Ok(low.clone());
        let (r, out, _, _) = drive(
            &p,
            "--pane --project eon --name b1 --json",
            &ls,
            &mut no_cli,
        );
        let v = jv(&out[0]);
        assert_eq!(
            (r.unwrap_err().0, v["error"]["code"].as_str()),
            (wait::HOLD, Some("agent-unavailable"))
        );
        assert!(!v["error"]["reasons"].as_array().unwrap().is_empty());
        assert!(
            fs::read_to_string(d.path().join("s/d"))
                .unwrap()
                .contains("\"REFUSAL\"")
        );

        let cat = d.path().join("m.toml");
        fs::write(
            &cat,
            "[[model]]\nid='m1'\ncli='codex'\neffort_levels=['high']\n",
        )
        .unwrap();
        let (d69, p69) = mk_env(&format!("catalog='{}'\n{cx}", cat.display()), false);
        let opts = OK_B
            .replace("guard=", "add_dir=['{dir}']\nguard=")
            .replace("'codex',", "'codex','{model}','{effort}','{add_dirs}',");
        let (_dir, paths) = mk_env(&format!("catalog='{}'\n{opts}", cat.display()), false);
        let (a, b) = (paths[1].display(), paths[2].display());
        let dirs = format!("--add-dir {a} --add-dir {b}");
        let flags = "--model m1 --effort high --only b1";
        let cmd = format!("--pane --name opts --project eon {flags} {dirs}");
        let mut m = Mock::new(&paths[1], vec![wk("t2", &paths[1], "p9")]);
        run_m(&paths, &cmd, &mut m).0.unwrap();
        for pair in sp(&format!("{flags} {dirs}")).as_chunks::<2>().0 {
            assert!(m.calls[1].windows(2).any(|w| w == pair), "{pair:?}");
        }
        let cases = [
            "--project missing",
            "--project eon --only no",
            "--project eon --model m1 --effort high",
        ];
        for (i, ex) in cases.into_iter().enumerate() {
            let cmd = format!("--pane --name b1 --json {ex}");
            let (r, out, _, _) = drive(&p69, &cmd, &ls, &mut no_cli);
            assert_eq!(
                (r.unwrap_err().0, jv(&out[0])["error"]["code"].as_str()),
                (wait::REFUSED, Some("agent-unsupported"))
            );
            assert_eq!(
                fs::read_to_string(d69.path().join("s/d"))
                    .unwrap()
                    .lines()
                    .count(),
                i + 1
            );
        }
        // Early 69 appends only after acquiring the admission lock: an unusable lock appends nothing.
        let (lk, lines) = (d69.path().join("s/a.lock"), || {
            let log = fs::read_to_string(d69.path().join("s/d")).unwrap();
            log.lines().map(jv).count()
        });
        let _ = fs::remove_file(&lk);
        fs::create_dir(&lk).unwrap();
        let r_lk = drive(&p69, "--pane --project missing --name b1", &ls, &mut no_cli).0;
        assert_eq!((r_lk.unwrap_err().0, lines()), (1, 3));
        fs::remove_dir(&lk).unwrap();
        // A refusal started while another writer holds the lock logs one clean line once released.
        let cfg69 = Config::parse(&fs::read_to_string(&p69[4]).unwrap(), "eon agent").unwrap();
        let held = launch::lock(&cfg69, true, "eon agent").unwrap();
        let r_lock = std::thread::scope(|s| {
            let t =
                s.spawn(|| drive(&p69, "--pane --project missing --name b1", &ls, &mut no_cli).0);
            drop(held);
            t.join().unwrap()
        });
        assert_eq!((r_lock.unwrap_err().0, lines()), (wait::REFUSED, 4));

        let cl = "[[backends]]\nname='cl'\naccount='cl'\nroles=['implement']\nguard=['true']\n[backends.commands]\nmedium=['claude','{prompt}']\nhigh=['claude','{prompt}']\n[backends.quota]\nparser='eon_claude'\n[backends.limits.implement.min_remaining]\n'*'=20\n";
        let (dcl, pcl) = mk_env(cl, false);
        let mk = |age: u64, rem: u64| {
            let o = now_ms() - age * 1000;
            let j = format!(
                r#"{{"claude_quota":{{"state":"fresh","observed_at":{o},"windows":[{{"duration_minutes":300,"remaining_percent":{rem}}}]}},"claude_quota_failure":{{"at":{},"reason":"err"}}}}"#,
                o + 5000
            );
            (o, j)
        };
        let (o15, f15) = mk(15 * 60, 50);
        let s15 = |_: Instant| Ok(f15.clone());
        let mut m = Mock::new(&pcl[1], vec![wk("t2", &pcl[1], "p9")]);
        drive(&pcl, "--pane --project eon --name c1", &s15, &mut |a, l| {
            m.step(a, l)
        })
        .0
        .unwrap();
        assert!(!dcl.path().join("s/d").exists());
        let (_, f15l) = mk(15 * 60, 5);
        let start = Instant::now();
        let clk = Cell::new(start);
        let quota = |_: Instant| Ok((if clk.get() == start { &f15l } else { &f15 }).clone());
        let mut m = Mock::new(&pcl[1], vec![wk("t2", &pcl[1], "p9")]);
        let cmd = "--pane --project eon --name waited --wait 12s";
        let mut step = |a: &[String], l| {
            assert!(clk.get() > start);
            m.step(a, l)
        };
        drive_at(&pcl, cmd, &quota, &mut step, &clk).0.unwrap();
        assert_eq!(m.calls.iter().filter(|a| a[1] == "create").count(), 1);
        assert!(!m.calls[1].iter().any(|a| a == "--wait"));
        Ledger::load(&dcl.path().join("s/a"))
            .record("cl", o15)
            .unwrap();
        let r2 = drive(&pcl, "--pane --project eon --name c2", &s15, &mut no_cli).0;
        assert_eq!(r2.unwrap_err().0, wait::HOLD);
        let (_, f31) = mk(31 * 60, 50);
        let reads = Cell::new(0usize);
        let s31 = |_: Instant| {
            reads.set(reads.get() + 1);
            Ok(f31.clone())
        };
        let r3 = drive(&pcl, "--pane --project eon --name c3", &s31, &mut no_cli).0;
        assert_eq!((r3.unwrap_err().0, reads.replace(0)), (wait::HOLD, 2));
        let r4 = drive(
            &pcl,
            "--pane --project eon --name c4",
            &|_| Ok(f15l.clone()),
            &mut no_cli,
        )
        .0;
        assert_eq!(r4.unwrap_err().0, wait::HOLD);
        // An empty or blank brief is refused before any reading or Eon call.
        let refused = ["", " \t\r\n"].map(|brief| {
            fs::write(&pcl[3], brief).unwrap();
            let mut m = Mock::new(&pcl[1], vec![wk("t2", &pcl[1], "p9")]);
            let s1 = |_: Instant| {
                reads.set(reads.get() + 1);
                Ok(mk(60, 50).1)
            };
            let r = drive(&pcl, "--pane --name c5", &s1, &mut |a, l| m.step(a, l)).0;
            (r, reads.replace(0), m.calls.len())
        });
        let want = (Err((2, "prompt file is empty".to_string())), 0, 0);
        assert_eq!(refused, [want.clone(), want]);
    }

    #[test]
    fn launch_check_verdicts_budget_bound_and_inner_hold() {
        let no_s = |_: Instant| Err("no".into());
        let setup = |secs| {
            let cfg = OK_B.replace("[pane]", &format!("[pane]\ncheck_seconds={secs}"));
            let (d, p) = mk_env(&cfg, false);
            let bg = s1(
                "t2",
                &p[1],
                json!([pj("p9", true, json!({"state":"background"}))]),
            );
            let m = Mock::new(&p[1], vec![bg]);
            (d, p, m)
        };
        for (secs, want) in [(5u64, vec![4u64, 2]), (2, vec![1])] {
            let (_d, p, mut m) = setup(secs);
            let (r, out, _, _) = run_m(&p, "--pane --project eon --name b1 --json", &mut m);
            assert_eq!((r.unwrap_err().0, m.limits, out.len()), (1, want, 1));
            assert_eq!(jv(&out[0])["error"]["code"], "agent-not-working");
        }
        for (secs, limit) in [(30, CLI_LIMIT), (5, Duration::from_millis(15))] {
            let (_d, p, mut m) = setup(secs);
            let clk = Cell::new(Instant::now());
            let mut cli = |a: &[String], l| {
                let reply = m.step(a, l);
                if m.calls.len() == 4 {
                    clk.set(clk.get() + Duration::from_millis(1985));
                } else if m.calls.len() == 5 {
                    assert_eq!(a, ["session", "--json"]);
                    assert_eq!(l, limit);
                    clk.set(clk.get() + l);
                    // Force the child deadline on its first drain, even if it already exited.
                    return exec_eon(Path::new("true"), a, Duration::ZERO);
                }
                reply
            };
            let cmd = "--pane --project eon --name slow --json";
            let (r, out, _, _) = drive_at(&p, cmd, &no_s, &mut cli, &clk);
            let e = &jv(&out[0])["error"];
            assert_eq!((r.unwrap_err().0, m.closes, m.calls.len()), (1, 0, 5));
            assert_eq!(e["pane"], "p9");
            if limit == CLI_LIMIT {
                assert_eq!(e["code"], "eon-cli-failed");
                assert_eq!(e["detail"], "pane p9: eon session timed out");
            } else {
                assert_eq!(e["code"], "agent-not-working");
                assert!(e["detail"].as_str().unwrap().contains("background"));
            }
        }

        let (_d, p) = mk_env(OK_B, false);
        let ps = |st: &str| s1("t2", &p[1], json!([pj("p9", true, json!({"state":st}))]));
        let mut m = Mock::new(&p[1], vec![ps("background"), ps("future"), ps("working")]);
        run_m(&p, "--pane --project eon --name ok1", &mut m)
            .0
            .unwrap();

        let permission = Some("permission");
        for (kind, title, message, action) in [
            (
                permission,
                None,
                None,
                "a permission in that pane, and a person must answer it",
            ),
            (Some("question"), None, None, "answer the agent's question"),
            (Some("auth"), None, None, "sign in"),
            (None, None, None, "provide input"),
            (permission, Some("\x1bapprove"), Some("  \t\n"), "approve"),
            (permission, Some("approve"), Some("choose"), "choose"),
        ] {
            let att = json!({"state":"needs-input","kind":kind,"title":title,"message":message});
            let mut mf = Mock::new(&p[1], vec![s1("t2", &p[1], json!([pj("p9", true, att)]))]);
            let (rf, outf, _, _) = run_m(&p, "--pane --project eon --name f1 --json", &mut mf);
            let (code, detail) = rf.unwrap_err();
            assert_eq!((code, mf.closes, outf.len()), (1, 0, 1));
            let e = &jv(&outf[0])["error"];
            assert_eq!(e["code"], "agent-not-working");
            assert_eq!(e["pane"], "p9");
            assert_eq!(e["detail"], detail);
            assert!(detail.starts_with("pane p9 needs-input: ") && !detail.contains('\x1b'));
            assert_eq!(detail.matches("needs-input").count(), 1, "{detail}");
            assert!(detail.contains(action), "{detail}");
            if title == Some("approve") {
                assert!(!detail.contains("approve"));
            }
        }
        let dead = pj("p9", false, Value::Null);
        assert!(matches!(verdict(&dead, "p9"), Ok(Poll::Dead(_))));
        for (att, expected) in [
            (json!({"state":"error","title":"x"}), "pane p9 error: x"),
            (json!({"state":"error"}), "pane p9 error"),
            (json!({"state":"finished"}), "pane p9 finished"),
        ] {
            let v = verdict(&pj("p9", true, att), "p9");
            assert!(matches!(v, Ok(Poll::Fatal(d)) if d == expected));
        }

        let mut ce = |_: &[String], _: Duration| errj(4, "supervisor-unavailable", "down");
        let (rh, oh, _, _) = drive(&p, "--pane --project eon --name e1", &no_s, &mut ce);
        let (rj, oj, _, _) = drive(&p, "--pane --project eon --name e1 --json", &no_s, &mut ce);
        assert_eq!(
            (rh.unwrap_err().0, oh.is_empty(), rj.unwrap_err().0),
            (4, true, 4)
        );
        assert_eq!(jv(&oj[0])["error"]["code"], "supervisor-unavailable");

        let check = |tag: &str, mut mi: Mock, w_ex: u8, w_code: &str, w_cl: usize| {
            let (res, out, errs, sl) = run_m(&p, "--pane --project eon --name c1 --json", &mut mi);
            let v = jv(&out[0]);
            let e = res.unwrap_err();
            let got = (e.0, mi.closes, sl.is_empty(), out.len());
            assert_eq!(got, (w_ex, w_cl, true, 1), "{tag}: {v}");
            assert_eq!(v["error"]["code"].as_str(), Some(w_code), "{tag}: {v}");
            assert_eq!(v["error"]["pane"], "p9", "{tag}: {v}");
            for text in [&e.1, v["error"]["detail"].as_str().unwrap()] {
                assert!(text.contains("pane p9"), "{tag}: {text}");
            }
            if mi.outcome.is_some() && w_code != "agent-not-working" {
                assert_eq!(v["error"]["reasons"][0]["backend"], "b1", "{tag}: {v}");
                assert!(
                    errs.iter().any(|l| l.contains("eon agent: b1 [cap]")),
                    "{tag}"
                );
            }
            if w_code == "pane-close-failed" {
                assert_eq!(v["error"]["inner_code"], 75);
            }
        };
        let mk_m = |ic, at, poll| {
            let mut mi = Mock::new(&p[1], vec![poll]);
            (mi.outcome, mi.outcome_at) = (ic, at);
            mi
        };
        let empty = s1("t2", &p[1], json!([]));
        let live = s1("t2", &p[1], json!([pj("p9", true, Value::Null)]));
        let (unk, busy, down) = (
            Some((3, "unknown-pane")),
            Some((1, "busy")),
            Some((4, "supervisor-unavailable")),
        );
        let m0 = mk_m(Some(75), 2, empty.clone());
        check("hold-ok", m0, 75, "agent-unavailable", 1);
        let mut retry = mk_m(Some(75), 2, empty.clone());
        let (result, out, _, _) = drive(
            &p,
            "--pane --project eon --name retry --json",
            &no_s,
            &mut |args, limit| {
                let reply = retry.step(args, limit);
                if retry.closes == 1 {
                    fs::remove_file(retry.opath.as_ref().unwrap()).unwrap();
                }
                reply
            },
        );
        assert_eq!(result.unwrap_err().0, 1);
        assert_eq!(jv(&out[0])["error"]["code"], "agent-not-working");
        let mut mi = mk_m(Some(69), 2, empty.clone());
        mi.close_err = unk;
        check("ref-unk", mi, 69, "agent-unsupported", 1);
        let mut mi = mk_m(Some(75), 2, live);
        mi.close_err = busy;
        check("cl-live", mi, 1, "pane-close-failed", 1);
        let mut mi = mk_m(Some(75), 2, json!({}));
        mi.close_err = busy;
        check("cl-bad-snap", mi, 1, "pane-close-failed", 1);
        let ended = s1("t2", &p[1], json!([pj("p9", false, Value::Null)]));
        let mut mi = mk_m(Some(75), 2, ended);
        mi.close_err = busy;
        check("cl-gone", mi, 75, "agent-unavailable", 1);
        let mut mi = mk_m(Some(75), 2, empty.clone());
        mi.rename_err = unk;
        check("ren-75", mi, 75, "agent-unavailable", 0);
        let mut mi = mk_m(None, 2, empty.clone());
        mi.rename_err = unk;
        check("ren-none", mi, 1, "agent-not-working", 0);
        let mc = mk_m(Some(2), 2, empty.clone());
        check("code-2", mc, 1, "agent-not-working", 0);
        let mut mi = mk_m(Some(75), 3, empty.clone());
        mi.rename_err = down;
        check("ren-cli-75", mi, 75, "agent-unavailable", 1);
        let mut mi = mk_m(Some(75), 4, empty.clone());
        mi.poll_err = down;
        check("poll-cli-75", mi, 75, "agent-unavailable", 1);
        // Eon is lost without an inner outcome, with and without JSON of its own.
        for (code, w_code) in [("lost", "lost"), ("", "eon-cli-failed")] {
            let mut mi = mk_m(None, 2, empty.clone());
            mi.rename_err = Some((4, code));
            check("ren-lost", mi, 4, w_code, 0);
            let mut mi = mk_m(None, 2, empty.clone());
            mi.poll_err = Some((4, code));
            check("poll-lost", mi, 4, w_code, 0);
        }
        let bad_record = mk_m(Some(0), 2, empty.clone());
        check("bad-record", bad_record, 1, "agent-not-working", 0);
        let mf = mk_m(Some(75), 4, ps("finished"));
        check("poll-fat-75", mf, 75, "agent-unavailable", 1);

        let mut mh = mk_m(Some(75), 2, empty);
        let (rhm, ohm, ehm, _) = run_m(&p, "--pane --project eon --name h1", &mut mh);
        assert_eq!(
            (rhm.unwrap_err().0, ohm.is_empty(), mh.closes),
            (75, true, 1)
        );
        assert!(ehm.iter().any(|l| l.contains("eon agent: b1 [cap]")));
    }

    type Ran = (u8, Value, usize, usize);
    /// Answers with `polls` and `events`. Gives exit, output, window questions and closes.
    fn moved(polls: Vec<Value>, events: Vec<CliOut>, set: fn(&mut Mock)) -> Ran {
        let (_d, p) = mk_env(OK_B, false);
        let mut m = Mock::new(&p[1], polls);
        m.events = events;
        set(&mut m);
        let (res, out, _, _) = run_m(&p, "--pane --project eon --name c1 --json", &mut m);
        let asked = m.calls.iter().filter(|c| c[0] == "events").count();
        let exit = res.map_or_else(|e| e.0, |()| 0);
        (exit, jv(&out[0]), asked, m.closes)
    }
    /// An answer that lists one pane in one tab.
    fn at(tab: &str, pane: &str, state: &str) -> Value {
        let panes = json!([pj(pane, true, json!({"state":state}))]);
        s1(tab, Path::new("/r"), panes)
    }
    /// A cut line, a timeout as `exec_eon` gives it, and a full supervisor.
    fn silent() -> [CliOut; 3] {
        let cut = br#"{"type":"snapshot","tabs":[]"#.to_vec();
        let full = refusal("subscriber-limit");
        [Ok((Some(4), cut)), Ok((None, Vec::new())), full]
    }

    #[test]
    fn a_move_of_the_pane_or_its_launcher_is_followed_until_it_works() {
        // The pane moves to t5, or the launcher to t7, away from the pane in t2.
        for (own, tab, states) in [
            ("t2", "t5", &["background", "working"][..]),
            ("t7", "t2", &["working"]),
        ] {
            let polls = vec![at("t2", "p9", "background"), at(own, "p4", "working")];
            let events = states.iter().map(|st| line(at(tab, "p9", st))).collect();
            let (exit, v, asked, _) = moved(polls, events, |_| {});
            let want = (0, Some(tab), states.len());
            assert_eq!((exit, v["tab"].as_str(), asked), want, "{v}");
        }
    }

    #[test]
    fn a_moved_pane_that_ends_is_reported_as_ended() {
        let there = line(at("t5", "p9", "background"));
        let events = vec![there, refusal("unknown-target")];
        let (exit, v, asked, closes) = moved(vec![at("t2", "p4", "working")], events, |_| {});
        assert_eq!((exit, asked, closes), (1, 2, 0), "{v}");
        assert!(v.to_string().contains("p9 exited before"), "{v}");
    }

    #[test]
    fn cleanup_reports_a_pane_that_moved_or_cannot_be_found() {
        let mut cases = silent().map(|s| (s, "did not say")).to_vec();
        cases.push((line(at("t5", "p9", "background")), "tab t5"));
        let unclear = json!([{"id":"p9","live":null}]);
        cases.push((line(s1("t6", Path::new("/r"), unclear)), "tab t6"));
        for (events, text) in cases {
            let (exit, v, asked, closes) = moved(vec![at("t2", "p4", "x")], vec![events], |m| {
                (m.outcome, m.close_err) = (Some(75), Some((3, "unknown-pane")));
            });
            assert_eq!((exit, asked, closes), (1, 1, 1), "{v}");
            assert_eq!(v["error"]["code"], "pane-close-failed");
            assert!(v.to_string().contains(text), "{v}");
        }
    }

    #[test]
    fn a_pane_that_moves_before_its_name_is_set_says_so() {
        for (own, answer, text) in [
            ("p4", line(at("t5", "p9", "x")), "last seen in tab t5"),
            ("p4", refusal("unknown-caller"), "did not say where"),
            ("p4", Ok((None, Vec::new())), "did not say where"),
            ("p9", refusal("not-asked"), "not renamed and is in tab t2"),
        ] {
            let (exit, v, _, closes) = moved(vec![at("t2", own, "x")], vec![answer], |m| {
                m.rename_err = Some((3, "unknown-pane"));
            });
            assert_eq!((exit, closes), (1, 0), "{v}");
            assert_eq!(v["error"]["code"], "agent-not-working");
            assert!(v.to_string().contains(text), "{v}");
        }
    }

    #[test]
    fn a_failed_window_lookup_is_forwarded_and_silence_is_asked_again() {
        // Refusals, then errors before any frame, where `unknown-target` is not about the pane.
        for (exit, code, early) in [
            (3, "unknown-caller", false),
            (3, "target-gone", false),
            (1, "ambiguous-window", false),
            (4, "invalid-arguments", false),
            (4, "command-failed", false),
            (4, "supervisor-unavailable", false),
            (4, "supervisor-unavailable", true),
            (3, "unknown-target", true),
            (2, "invalid-arguments", true),
            (1, "command-failed", true),
        ] {
            let first = json!({"error":{"code":code,"detail":"why"}});
            let first = if early { line(first) } else { refusal(code) };
            let got = moved(vec![at("t2", "p4", "x")], vec![first], |_| {});
            assert_eq!((got.0, got.2, got.3), (exit, 1, 0), "{}", got.1);
            assert_eq!(got.1["error"]["code"], code);
        }
        for quiet in silent() {
            let (exit, v, asked, closes) = moved(vec![at("t2", "p4", "x")], vec![quiet], |_| {});
            assert_eq!((exit, closes, asked > 2), (1, 0, true), "{v}");
            assert!(v.to_string().contains("did not reach working"), "{v}");
        }
    }

    #[test]
    fn events_end_at_their_first_line_and_a_timeout_is_no_answer() {
        // `yes events` prints endless lines, soon more than the cap on what is read.
        let ask = |lim| exec_eon(Path::new("yes"), &sv(&["events"]), lim);
        assert!(ask(CLI_LIMIT).unwrap().1.starts_with(b"events\n"));
        assert_eq!(ask(Duration::ZERO).unwrap(), (None, Vec::new()));
    }

    #[test]
    fn state_dir_permissions_and_inbox_registration() {
        let no_rd = |_: Instant| -> Result<String, String> { panic!("precheck touched state_dir") };
        let (dl, pl) = mk_env(OK_B, false);
        let sd = dl.path().join("s");
        fs::create_dir_all(&sd).unwrap();
        fs::set_permissions(&sd, fs::Permissions::from_mode(0o755)).unwrap();
        let refused = |paths, cmd, dir: &Path| {
            let (result, out, _, _) = drive(paths, cmd, &no_rd, &mut no_cli);
            let (code, detail) = result.unwrap_err();
            let e = &jv(&out[0])["error"];
            assert_eq!(code, 1);
            assert_eq!(e["code"], "unsafe-pane-state-directory");
            assert_eq!(e["detail"], detail);
            assert!(detail.contains(dir.to_str().unwrap()), "{detail}");
            detail
        };
        let loose = refused(&pl, "--pane --project missing --name s1 --json", &sd);
        assert!(loose.contains("owner-only") && loose.contains("chmod 700"));
        let mode = fs::metadata(&sd).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        assert!(!sd.join("a.lock").exists() && !sd.join("d").exists());

        let (ds, ps) = mk_env(OK_B, false);
        let real = ds.path().join("real");
        fs::create_dir_all(&real).unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o755)).unwrap();
        let link = ds.path().join("s");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let linked = refused(&ps, "--pane --project eon --name s2 --json", &link);
        assert!(!linked.contains("chmod"));
        assert!(!real.join("a.lock").exists());

        for pre in [true, false] {
            let (d, p) = mk_env(OK_B, false);
            let sd = d.path().join("s");
            if pre {
                fs::create_dir_all(&sd).unwrap();
                fs::set_permissions(&sd, fs::Permissions::from_mode(0o700)).unwrap();
            }
            let w1 = wk("t2", &p[1], "p9");
            let mut m = Mock::new(&p[1], vec![w1.clone()]);
            run_m(
                &p,
                "--pane --project eon --name b-name --bead eon-4q2ww",
                &mut m,
            )
            .0
            .unwrap();
            let mode = fs::metadata(&sd).unwrap().permissions().mode() & 0o077;
            assert_eq!((m.dir_mode, m.closes, mode), (0o700, 0, 0));
            let w = sd.join("inbox/watched.jsonl");
            let rec = jv(fs::read_to_string(&w).unwrap().trim());
            assert_eq!(
                (&rec["bead"], &rec["agent"], &rec["pane"]),
                (&json!("eon-4q2ww"), &json!("b-name"), &json!("b-name"))
            );
            assert_eq!(rec["inbox"], p[2].join("INBOX.md").to_str().unwrap());
            if !pre {
                fs::write(&w, "{corrupt\n").unwrap();
                let mut m2 = Mock::new(&p[1], vec![w1]);
                let (r, o, e, _) = run_m(
                    &p,
                    "--pane --project eon --name b-name --bead eon-4q2ww",
                    &mut m2,
                );
                assert!(r.is_ok() && o == ["p9"] && m2.closes == 0);
                assert!(
                    e.iter()
                        .any(|x| x.contains("warning: could not register agent with inbox:"))
                );
            }
        }
    }
}
