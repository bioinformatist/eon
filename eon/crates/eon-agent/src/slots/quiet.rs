//! Fleet/experimental quiet-slot scheduler (Linux-only; hidden from user help).
use super::{Slots, private};
use crate::config::{QuietConfig, SlotConfig};
use crate::launch::{Failure, atomic_write, io_failure};
use crate::run::{now, random, rfc3339, utc};
use private::Access;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const OPEN_GAP_S: u64 = 1_800;
const WINDOW_S: u64 = 7_200;
const CAP_S: u64 = 3_600;
const MAX_MIN: u64 = 60;
const DRAIN_S: u64 = 900;
const FRESH_S: u64 = 86_400;
type Span = (u64, u64);
const KINDS: &str = "tier2-gate tier2-baseline terminals-timing multiplexer-timing \
    frames-measure frames-control floor-timing orbit-timing response-idle-timing";

pub(super) fn has_root(cwd: Option<&str>, roots: &[PathBuf]) -> bool {
    cwd.is_some_and(|c| roots.iter().any(|r| Path::new(c).starts_with(r)))
}

fn base(w: &str) -> &str {
    Path::new(w)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
}

pub(super) fn is_docs_only_check(argv: &[String]) -> bool {
    let Some((exe, rest)) = argv.split_first() else {
        return false;
    };
    match base(exe) {
        "python3" => {
            let tail = if rest.first().is_some_and(|s| s == "-I") {
                &rest[1..]
            } else {
                rest
            };
            tail.first().is_some_and(|s| {
                !s.starts_with('-') && matches!(base(s), "privacy-guard.py" | "size-report.py")
            })
        }
        "review-tier" => {
            matches!(rest.get(0..2), Some([a, b]) if a == "record" && matches!(b.as_str(), "render" | "check"))
        }
        "nix" if rest.first().is_some_and(|s| s == "build") => {
            let (mut it, mut n) = (rest[1..].iter().map(String::as_str), 0);
            while let Some(a) = it.next() {
                if matches!(a, "--no-link" | "-L" | "--print-build-logs") {
                    continue;
                }
                if matches!(a, "--max-jobs" | "-j") && it.next() == Some("0") {
                    continue;
                }
                let ok = a.strip_prefix(".#checks.").and_then(|r| r.split_once('.'));
                if !ok.is_some_and(|(s, k)| !s.is_empty() && k == "lint") {
                    return false;
                }
                n += 1;
            }
            n > 0
        }
        _ => false,
    }
}

pub(super) fn is_landing_job(cwd: Option<&str>, argv: &[String], wt: Option<&Path>) -> bool {
    let in_wt = cwd.is_some_and(|c| {
        wt.is_some_and(|w| Path::new(c).starts_with(w))
            || c.split('/').any(|k| k.starts_with("eon-overseer-land-"))
    });
    let rt = argv.iter().any(|w| base(w) == "review-tier")
        && argv
            .windows(2)
            .any(|w| w[0] == "record" && matches!(w[1].as_str(), "render" | "check"));
    in_wt || rt
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SlotRow {
    start: u64,
    minutes: u64,
    agent: String,
    pane: String,
    state: String,
    priority: String,
    kind: String,
}

impl SlotRow {
    fn parse(line: &str) -> Option<Self> {
        let p: Vec<&str> = line.split_ascii_whitespace().collect();
        if p.len() < 5 {
            return None;
        }
        let is_p = |x: &&str| matches!(*x, "P0" | "P1" | "P2");
        let f = |want| p[5..].iter().find(|x| is_p(x) == want).copied();
        Some(Self {
            start: p[0].parse().ok()?,
            minutes: p[1].parse().ok()?,
            agent: p[2].into(),
            pane: p[3].into(),
            state: p[4].into(),
            priority: f(true).unwrap_or("P1").into(),
            kind: f(false).unwrap_or("").into(),
        })
    }

    fn queued(start: u64, minutes: u64, a: &str, p: &str, pr: &str, k: &str) -> Self {
        let (agent, pane, state) = (a.into(), p.into(), "queued".into());
        let (priority, kind) = (pr.into(), k.into());
        Self {
            start,
            minutes,
            agent,
            pane,
            state,
            priority,
            kind,
        }
    }

    fn transition(
        &mut self,
        state: &str,
        journal: Option<(PathBuf, GrantRecord)>,
        now: u64,
    ) -> Result<(), String> {
        if state == "queued" {
            (self.start, self.state) = match journal.and_then(|(_, g)| g.booked_start) {
                Some(start) => (start, "booked".into()),
                None => (self.start.max(now).saturating_add(1), "queued".into()),
            };
        } else {
            if let Some((path, mut g)) = journal
                && g.booked_start.take().is_some()
            {
                save_json(&path, &g)?;
            }
            self.state = state.into();
        }
        Ok(())
    }

    fn format(&self) -> String {
        let mut out = format!(
            "{} {} {} {} {}",
            self.start, self.minutes, self.agent, self.pane, self.state
        );
        if matches!(self.state.as_str(), "queued" | "pending" | "booked") || self.priority != "P1" {
            out += &format!(" {}", self.priority);
        }
        if !self.kind.is_empty() {
            out += &format!(" {}", self.kind);
        }
        out
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
struct HoldRecord {
    schema: u8,
    before: u64,
    until: u64,
    owner: String,
    token: String,
}

// Only a visible grant journal commits a grant. Manual holds and releases commit at hold.json.
#[derive(Default, Deserialize, Serialize)]
enum HoldAction {
    #[default]
    Grant,
    Covered(String),
    Finish,
}

#[derive(Deserialize, Serialize)]
struct HoldChange {
    #[serde(default)]
    action: HoldAction,
    previous: HoldRecord,
    from: u64,
    next: HoldRecord,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct GrantRecord {
    schema: u8,
    phase: String,
    id: String,
    agent: String,
    start: u64,
    end: u64,
    pane: String,
    kind: String,
    hold: Option<HoldRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    notice: Option<String>,
    hold_start: Option<u64>,
    hold_end: Option<u64>,
    ended_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rebook_start: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    booked_start: Option<u64>,
}

type Live<'a> = &'a dyn Fn(u32, Option<u64>) -> bool;
type QInfo = (bool, u64, usize, u64, usize);

fn live_pid(pid: u32, ps: Option<u64>) -> bool {
    let cur = super::proc_start(pid).ok().flatten();
    cur.is_some_and(|t| ps.is_none_or(|w| w == t))
}

pub(super) fn is_quarry_cwd(c: &SlotConfig, r: &Path, cwd: Option<&str>) -> bool {
    let cur = std::env::current_dir().ok();
    let wd = cwd.or_else(|| cur.as_deref().and_then(Path::to_str));
    has_root(wd, &super::legacy::priority_roots(c, Some(r)))
}

const AUDIT: &str = "quarry-quiet-pass.jsonl";

fn append_quarry(
    r: &Path,
    ev: &str,
    rk: &str,
    p: (u32, Option<u64>, u64),
    program: Option<&str>,
) -> Result<bool, String> {
    let err = |e: io::Error| e.to_string();
    let f = private::lockfile(&r.join(AUDIT), Access::Append, false);
    let f = f.map_err(err)?.ok_or("quarry-log-unavailable")?;
    let mut v = json!({"event": ev, "run_key": rk, "pid": p.0, "ts": p.2});
    if let Some(s) = p.1 {
        v["proc_start"] = s.into();
    }
    let line = format!("{v}\n");
    super::append_log(f, program, AUDIT, |f, _| f.write_all(line.as_bytes())).map_err(err)
}

pub(super) fn record_job(slots: &Slots<'_>, ev: &str, h: &super::Holder) -> Result<(), String> {
    let (c, program) = (slots.config, slots.program);
    let r = c.quiet.fleet_state_dir.as_deref();
    let r = r.or(c.legacy_dir.as_deref());
    if let Some(r) = r.filter(|r| is_quarry_cwd(c, r, h.ticket.cwd.as_deref())) {
        let p = (h.ticket.pid, Some(h.process_start), now());
        if !append_quarry(r, ev, &h.ticket.run_key(), p, Some(program))? {
            let line = format!("{program} slot: {AUDIT}: lock timed out, skipped {ev}\n");
            super::slot_stderr(line, None);
        }
    }
    Ok(())
}

fn quarry_info(r: &Path, w: Span, now: u64, alive: Live<'_>) -> Result<QInfo, String> {
    let err = |e: io::Error| e.to_string();
    const LIMIT: u64 = 16 * 1024 * 1024;
    let f = private::lockfile(&r.join(AUDIT), Access::Read, false);
    let Some(f) = f.map_err(err)? else {
        return Ok((false, 0, 0, 0, 0));
    };
    let mut bytes = Vec::new();
    (&f).take(LIMIT + 1).read_to_end(&mut bytes).map_err(err)?;
    if bytes.len() as u64 > LIMIT {
        let size = f.metadata().map_err(err)?.len().max(bytes.len() as u64);
        return Err(format!(
            "{AUDIT} is {size} bytes (limit {LIMIT}). Wait until no job runs, then move the file away."
        ));
    }
    let (mut open, mut sp, mut live, mut unc) = (HashMap::<String, _>::new(), Vec::new(), false, 0);
    for l in bytes.split(|&b| b == b'\n') {
        let Ok(v) = serde_json::from_slice::<Value>(l) else {
            continue;
        };
        match (v["event"].as_str(), v["run_key"].as_str(), v["ts"].as_u64()) {
            (Some("start"), Some(rk), Some(ts)) => {
                if let Some(pid) = v["pid"].as_u64().and_then(|n| u32::try_from(n).ok()) {
                    let e = (pid, v["proc_start"].as_u64(), ts);
                    let c = open.entry(rk.into()).or_insert(e);
                    if ts < c.2 {
                        *c = e;
                    }
                }
            }
            (Some("end"), Some(rk), Some(ts)) => {
                if let Some((_, _, t0)) = open.remove(rk) {
                    sp.push((t0, ts.max(t0.saturating_add(1))));
                }
            }
            _ => {}
        }
    }
    for (pid, ps, t0) in open.into_values() {
        let ok = alive(pid, ps);
        (live, unc) = (live || ok, unc + usize::from(!ok && w.0 <= t0 && t0 < w.1));
        let end = t0.saturating_add(1);
        sp.push((t0, if ok { now.max(end) } else { end }));
    }
    let act = live || sp.iter().any(|&(a, b)| a <= now && now < b);
    let jobs = sp.iter().filter(|&&(a, b)| b.min(w.1) > a.max(w.0)).count();
    let last = sp
        .iter()
        .fold(0, |m, &(a, b)| m.max(b * u64::from(a < now)));
    Ok((act, overlap(&merge_spans(&sp), w.0, w.1), jobs, last, unc))
}

fn kind_ok(k: &str) -> bool {
    !k.is_empty() && KINDS.split(' ').any(|x| x == k)
}

fn merge_spans(spans: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut s: Vec<_> = spans.iter().copied().filter(|(a, b)| b > a).collect();
    s.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(s.len());
    for (a, b) in s {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

fn overlap(m: &[(u64, u64)], start: u64, end: u64) -> u64 {
    m.iter()
        .map(|&(s, e)| e.min(end).saturating_sub(s.max(start)))
        .sum()
}

fn open_gap_until(spans: &[(u64, u64)]) -> u64 {
    merge_spans(spans)
        .into_iter()
        .map(|(s, e)| e.saturating_add((e - s).max(OPEN_GAP_S)))
        .max()
        .unwrap_or(0)
}

fn window_end(start: u64, minutes: u64) -> Result<u64, &'static str> {
    let end = minutes.checked_mul(60).and_then(|s| start.checked_add(s));
    end.ok_or("quiet-time-overflow")
}

fn check_policy(
    spans: &[(u64, u64)],
    extra_cap: Option<Span>,
    active: Option<u64>,
    (land, quarry): (bool, bool),
    (start, end): Span,
    kind: &str,
    now: u64,
) -> Result<(), (&'static str, Option<u64>)> {
    let gap = open_gap_until(spans);
    if !kind_ok(kind) {
        return Err(("disallowed-work-kind", None));
    }
    if active.is_some_and(|e| e > now) {
        return Err(("active-grant", active));
    }
    if land {
        return Err(("landing-waiting", None));
    }
    if quarry {
        return Err(("quarry-active", None));
    }
    if now < gap {
        return Err(("open-gap", Some(gap)));
    }
    let mut all = spans.to_vec();
    all.extend(extra_cap);
    all.push((start, end));
    let m = merge_spans(&all);
    let limit = end.saturating_add(WINDOW_S);
    let bad =
        |t: u64| t > start && t <= limit && overlap(&m, t.saturating_sub(WINDOW_S), t) > CAP_S;
    if m.iter()
        .any(|&(s, e)| bad(e) || bad(s.saturating_add(WINDOW_S)))
    {
        return Err(("rolling-2h-cap", None));
    }
    Ok(())
}

fn choose(
    rows: &[SlotRow],
    spans: &[(u64, u64)],
    active: Option<u64>,
    (land, quarry, q_last): (bool, bool, u64),
    now: u64,
) -> Option<(usize, u64)> {
    if active.is_some_and(|e| e > now) || land || quarry || now < open_gap_until(spans) {
        return None;
    }
    let now_min = now - (now % 60);
    let mut ord: Vec<_> = (0..rows.len())
        .filter(|&i| matches!(rows[i].state.as_str(), "queued" | "booked") && rows[i].start <= now)
        .collect();
    ord.sort_by_key(|&i| {
        let r = &rows[i];
        (
            r.state != "booked",
            r.start * u64::from(r.state == "booked"),
            &r.priority,
            i,
        )
    });
    for i in ord {
        let r = &rows[i];
        let st = now_min.max(r.start);
        let st = if st < q_last { now } else { st };
        let Ok(end) = window_end(st, r.minutes) else {
            continue;
        };
        let fl = if r.state == "booked" { r.start } else { now };
        let blk = rows
            .iter()
            .any(|o| o.state == "booked" && o.start > fl && end > o.start);
        let (z, p) = ((false, false), (now, end));
        if !blk
            && (1..=MAX_MIN).contains(&r.minutes)
            && check_policy(spans, None, None, z, p, &r.kind, now).is_ok()
        {
            return Some((i, st));
        }
    }
    None
}

fn grant_key(s: u64, m: u64, a: &str) -> String {
    format!("{:x}", Sha256::digest(format!("{s}:{m}:{a}").as_bytes()))
}

fn valid_id(a: &str, p: &str) -> bool {
    let a_ok = !a.is_empty()
        && a.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    let p_ok = p == "none"
        || p.strip_prefix('p')
            .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()));
    a_ok && p_ok
}

fn read_json<T: DeserializeOwned>(p: &Path) -> Result<Option<T>, String> {
    private::read(p, "quiet")
}

fn save_json<T: Serialize>(p: &Path, val: &T) -> Result<(), String> {
    #[cfg(test)]
    if p.ends_with("hold.json") && fs::remove_file(p.with_file_name("fail-hold")).is_ok() {
        return Err("injected hold error".into());
    }
    #[cfg(test)]
    if p.ends_with("active.json")
        && let Some(phase) = serde_json::to_value(val).unwrap()["phase"].as_str()
        && p.with_file_name(format!("fail-{phase}")).exists()
    {
        return Err("injected mirror error".into());
    }
    let b = serde_json::to_vec(val).map_err(|e| e.to_string())?;
    // Two valid holds together can exceed private::read's limit and block every later lock.
    if p.ends_with("hold-change.json") && b.len() > 65536 {
        return Err("unsafe-or-unreadable-quiet-record".into());
    }
    #[cfg(test)]
    if p.with_file_name(".fail-sync").exists() {
        atomic_write(p, &b).map_err(|e| e.to_string())?;
        return Err("injected directory sync failure".into());
    }
    atomic_write(p, &b).map_err(|e| e.to_string())?;
    #[cfg(test)]
    if p.ends_with("hold.json") && fs::remove_file(p.with_file_name("stop-after-hold")).is_ok() {
        panic!("hold written");
    }
    Ok(())
}

fn flock(p: &Path, acc: Access, loose: bool) -> Result<File, String> {
    let l = private::lockfile(p, acc, loose)
        .map_err(|e| e.to_string())?
        .ok_or("lock-unavailable")?;
    l.lock().map_err(|e| e.to_string())?;
    Ok(l)
}

fn jres(c: u8, st: &str, id: &str, end: u64, rsn: &str) -> (u8, Value) {
    (
        c,
        json!({"status": st, "id": id, "end": end, "reason": rsn}),
    )
}
fn jiss(id: &str, end: u64, new: bool) -> (u8, Value) {
    (
        0,
        json!({"status": "issued", "id": id, "end": end, "new": new}),
    )
}

fn read_optional(path: &Path) -> Result<String, String> {
    let error = |e: io::Error| format!("{}: {e}", path.display());
    match private::lockfile(path, Access::Read, true).map_err(error)? {
        None => Ok(String::new()),
        Some(f) => io::read_to_string(f).map_err(error),
    }
}

fn read_rows(book: &Path) -> Result<Vec<SlotRow>, String> {
    Ok(read_optional(book)?
        .lines()
        .filter_map(SlotRow::parse)
        .collect())
}

fn grant_history(st: &Path) -> Result<impl Iterator<Item = Result<GrantRecord, String>>, String> {
    let dir = match fs::read_dir(st.join("grants")) {
        Ok(dir) => Some(dir),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.to_string()),
    };
    Ok(dir.into_iter().flatten().filter_map(|entry| {
        let path = match entry {
            Ok(e) => e.path(),
            Err(e) => return Some(Err(e.to_string())),
        };
        let name = path.file_name()?;
        if name.as_encoded_bytes().starts_with(b".") {
            return None;
        }
        match read_json::<GrantRecord>(&path) {
            Ok(Some(g)) if name == std::ffi::OsStr::new(&g.id) => Some(Ok(g)),
            Ok(_) => None,
            Err(e) => Some(Err(format!("{}: {e}", path.display()))),
        }
    }))
}

fn save_rows(book: &Path, rows: &[SlotRow]) -> Result<(), String> {
    let body: String = rows.iter().map(|r| format!("{}\n", r.format())).collect();
    atomic_write(book, body.as_bytes()).map_err(|e| e.to_string())
}

#[derive(Clone, Copy)]
struct Ctx<'a> {
    root: &'a Path,
    slots: Option<&'a Slots<'a>>,
    cfg: &'a QuietConfig,
    now: u64,
    alive: Live<'a>,
    clock: Option<&'a dyn Fn() -> u64>,
    wake_limit: Duration,
    pending: Option<(&'a Path, &'a [SlotRow], usize, &'a SlotRow)>,
}

struct Wakes<'a>(&'a Ctx<'a>, Vec<String>);

impl Drop for Wakes<'_> {
    fn drop(&mut self) {
        for pane in &self.1 {
            self.0.wake(pane);
        }
    }
}

impl Ctx<'_> {
    fn now_at(&self) -> u64 {
        self.clock.map_or(self.now, |f| f()).max(self.now)
    }

    fn quarry_hit(&self, r: &GrantRecord) -> Result<bool, String> {
        let from = r.start.max(r.hold_start.unwrap_or(r.start));
        let (act, secs, _, _, unc) = self.quarry(from, r.end)?;
        Ok(act || secs > 0 || unc > 0)
    }
    fn admission_path(&self) -> PathBuf {
        self.root.join("boat-state/slots/queue/.lock")
    }
    fn lock(&self) -> Result<File, String> {
        for rel in ["boat-state", "boat-state/slots", "boat-state/slots/queue"] {
            private::check(&self.root.join(rel), "admission")?;
        }
        let lock = flock(&self.admission_path(), Access::Read, false)?;
        self.recover_hold(&self.quiet_dir(false)?)?;
        Ok(lock)
    }

    fn same_queue(admission: &File, slots: &Slots<'_>) -> Result<Option<bool>, String> {
        let err = |e: io::Error| e.to_string();
        let queue = private::lockfile(&slots.queue.join(".lock"), Access::Read, true);
        let Some(queue) = queue.map_err(err)? else {
            return Ok(None);
        };
        let id = |f: &File| f.metadata().map(|m| super::lock_id(&m)).map_err(err);
        Ok(Some(id(admission)? == id(&queue)?))
    }

    fn grant_lock(&self) -> Result<File, String> {
        let admission = self.lock()?;
        if let Some(slots) = self.slots
            && Self::same_queue(&admission, slots)? != Some(true)
        {
            return Err("Quiet grants require fleet_state_dir (or legacy_dir) and state_file to use the same queue lock.".into());
        }
        Ok(admission)
    }

    fn state_dir(&self) -> Result<PathBuf, String> {
        self.quiet_dir(true)
    }

    fn quiet_dir(&self, create: bool) -> Result<PathBuf, String> {
        let mut path = self.root.to_owned();
        for name in ["heavy-read-state", "quiet", "grants"] {
            path.push(name);
            if create {
                private::directory(&path, "quiet")?;
            } else if !path
                .symlink_metadata()
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            {
                private::check(&path, "quiet")?;
            }
        }
        path.pop();
        Ok(path)
    }

    fn expired(&self, r: &GrantRecord) -> bool {
        self.now >= r.hold_start.unwrap_or(r.start).saturating_add(DRAIN_S) || self.now >= r.end
    }

    fn quarry(&self, s: u64, e: u64) -> Result<QInfo, String> {
        quarry_info(self.root, (s, e), self.now, self.alive)
    }

    fn read_until(&self) -> Result<u64, String> {
        super::load_repro::read_epoch(&self.root.join("quiet-until")).map_err(|e| e.to_string())
    }

    fn write_until(&self, until: u64) -> Result<(), String> {
        let txt = format!("{until}\n");
        atomic_write(&self.root.join("quiet-until"), txt.as_bytes()).map_err(|e| e.to_string())?;
        #[cfg(test)]
        if fs::remove_file(self.root.join("stop-after-fence")).is_ok() {
            panic!("fence written");
        }
        Ok(())
    }

    fn recover_hold(&self, st: &Path) -> Result<(), String> {
        let path = st.join("hold-change.json");
        let Some(change): Option<HoldChange> = read_json(&path)? else {
            return Ok(());
        };
        let key = match &change.action {
            HoldAction::Grant => &change.next.owner,
            HoldAction::Covered(key) => key,
            HoldAction::Finish => {
                if read_json::<HoldRecord>(&st.join("hold.json"))?.as_ref() == Some(&change.next)
                    && self.read_until()? == change.from
                {
                    self.write_until(change.next.until)?;
                }
                return fs::remove_file(path).map_err(|e| e.to_string());
            }
        };
        if key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("quiet-record-format".into());
        }
        if read_json::<GrantRecord>(&st.join("grants").join(key))?.is_none()
            && read_json::<GrantRecord>(&st.join("active.json"))?.is_none_or(|a| a.id != *key)
        {
            self.undo_hold(st, &change)?;
            fs::remove_file(path).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn undo_hold(&self, st: &Path, change: &HoldChange) -> Result<(), String> {
        let hp = st.join("hold.json");
        if read_json::<HoldRecord>(&hp)?.as_ref() == Some(&change.next) {
            let until = self.read_until()?;
            if until != change.from {
                if until != change.next.until {
                    return Ok(());
                }
                self.write_until(change.from)?;
            }
            let mut previous = change.previous.clone();
            if matches!(change.action, HoldAction::Covered(_)) {
                previous.owner.clone_from(&change.next.owner);
            }
            save_json(&hp, &previous)?;
        }
        Ok(())
    }

    // Commit the booking only after the admission reads, under both locks.
    fn save_pending(&self) -> Result<(), String> {
        if let Some((book, rows, ..)) = self.pending {
            save_rows(book, rows)?;
        }
        Ok(())
    }

    fn undo_pending(
        &self,
        st: &Path,
        path: &Path,
        change: Option<&HoldChange>,
    ) -> Result<(), String> {
        // Directory sync can fail after rename. A visible journal owns recovery.
        if read_json::<GrantRecord>(path)?.is_some() {
            return Ok(());
        }
        if let Some(change) = change {
            self.undo_hold(st, change)?;
        }
        let Some((book, rows, i, original)) = self.pending else {
            return Ok(());
        };
        let mut visible = read_rows(book)?;
        if visible.get(i) == Some(&rows[i]) {
            visible[i] = original.clone();
            save_rows(book, &visible)?;
        }
        Ok(())
    }

    fn extend_hold(&self, until: u64, owner: &str) -> Result<HoldRecord, String> {
        let mut wakes = Wakes(self, Vec::new());
        let _g = self.lock()?;
        let (hold, change) = self.prepare_hold(until, owner, &mut wakes.1)?;
        if let Some(mut change) = change {
            change.action = HoldAction::Finish;
            self.apply_hold(&change)?;
        }
        Ok(hold)
    }

    fn apply_hold(&self, change: &HoldChange) -> Result<(), String> {
        let st = self.state_dir()?;
        let path = st.join("hold-change.json");
        save_json(&path, change)?;
        save_json(&st.join("hold.json"), &change.next)?;
        if change.next.until != change.from {
            self.write_until(change.next.until)?;
        }
        if matches!(change.action, HoldAction::Finish) {
            fs::remove_file(path).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn prepare_hold(
        &self,
        until: u64,
        owner: &str,
        wakes: &mut Vec<String>,
    ) -> Result<(HoldRecord, Option<HoldChange>), String> {
        let (cur, st) = (self.read_until()?, self.state_dir()?);
        let hp = st.join("hold.json");
        let prev: Option<HoldRecord> = read_json(&hp)?;
        let mk = |before, until, owner: &str, token| HoldRecord {
            schema: 1,
            before,
            until,
            owner: owner.into(),
            token,
        };
        if until <= cur {
            if let Some(mut p) = prev.filter(|p| p.owner != "released" && p.until == cur) {
                let change = (until > p.before).then(|| {
                    let mut previous = p.clone();
                    previous.owner.clear(); // A covered hold keeps the same owner, which can be large.
                    p.before = until;
                    HoldChange {
                        action: HoldAction::Covered(owner.into()),
                        previous,
                        from: cur,
                        next: p.clone(),
                    }
                });
                p.token.clear();
                return Ok((p, change));
            }
            return Ok((mk(cur, cur, "preserved", String::new()), None));
        }
        let before = if let Some(p) = prev
            .as_ref()
            .filter(|p| p.owner == "released" && p.until == cur)
        {
            // A manual hold may be the first operation after an interrupted replacement.
            self.recover_active(&st, None, wakes)?;
            p.before
        } else {
            cur
        };
        let rec = mk(before, until, owner, random().map_err(|e| e.1)?);
        let change = HoldChange {
            action: HoldAction::Grant,
            previous: prev.unwrap_or_else(|| mk(cur, cur, "released", String::new())),
            from: cur,
            next: rec.clone(),
        };
        Ok((rec, Some(change)))
    }

    fn restore_hold(&self, owned: &HoldRecord) -> Result<(), String> {
        let hp = self.state_dir()?.join("hold.json");
        let Some(mut cur): Option<HoldRecord> = read_json(&hp)? else {
            return Ok(());
        };
        let ok = cur.token == owned.token && cur.owner == owned.owner && cur.until == owned.until;
        if ok && self.read_until()? == owned.until {
            let previous = cur.clone();
            let back = cur.before.max(owned.before);
            (cur.before, cur.until, cur.owner, cur.token) =
                (back, back, "released".into(), random().map_err(|e| e.1)?);
            self.apply_hold(&HoldChange {
                action: HoldAction::Finish,
                previous,
                from: owned.until,
                next: cur,
            })?;
        }
        Ok(())
    }

    fn open_inbox(&self, agent: &str) -> Result<File, String> {
        let p = self
            .root
            .parent()
            .unwrap_or(self.root)
            .join(format!("{agent}-work/INBOX.md"));
        let mut o = OpenOptions::new();
        o.read(true)
            .append(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let f = o.open(&p).map_err(|e| format!("inbox-open: {e}"))?;
        let m = f.metadata().map_err(|e| e.to_string())?;
        if !m.is_file() || m.uid() != rustix::process::geteuid().as_raw() {
            return Err("unsafe-notice-file".into());
        }
        Ok(f)
    }

    fn grant_inbox(&self, agent: &str, tag: &str) -> Result<(File, bool), String> {
        let mut f = self.open_inbox(agent)?;
        let mut bytes = Vec::new();
        f.read_to_end(&mut bytes)
            .map_err(|e| format!("inbox-read: {e}"))?;
        Ok((f, bytes.windows(tag.len()).any(|w| w == tag.as_bytes())))
    }

    // False defers admission while an unreadable inbox might contain a live notice.
    fn recover_active(
        &self,
        st: &Path,
        ending: Option<&str>,
        wakes: &mut Vec<String>,
    ) -> Result<bool, String> {
        let ap = st.join("active.json");
        let Some(act): Option<GrantRecord> = read_json(&ap)? else {
            return self.recover_waiting(st, true);
        };
        let p = st.join("grants").join(&act.id);
        let mut rec: GrantRecord = read_json(&p)?.unwrap_or_else(|| act.clone());
        if rec.phase == "publishing" {
            let tag = format!("[quiet-grant:{}]", rec.id);
            match self.grant_inbox(&rec.agent, &tag).map(|(_, seen)| seen) {
                Ok(true) => {
                    rec.phase = "issued".into();
                    save_json(&p, &rec)?;
                }
                Ok(false) if self.now >= rec.end => self.finish_grant(&p, &mut rec, "expired")?,
                Ok(false) => self.finish_grant(&p, &mut rec, "abandoned")?,
                Err(_) if !self.expired(&rec) => return Ok(false),
                Err(e) => {
                    let notice = rec.notice.get_or_insert_default();
                    notice.push_str(&format!("\n{e}"));
                    self.finish_grant(&p, &mut rec, "expired")?;
                }
            }
        } else if rec.phase == "waiting" && self.expired(&rec) {
            self.finish_grant(&p, &mut rec, "expired")?;
        } else if matches!(rec.phase.as_str(), "waiting" | "issued")
            // Let end_grant send the notice and wake the requested pane on retry.
            && (rec.phase == "waiting" || ending != Some(rec.agent.as_str()))
            && rec.rebook_start.is_none()
            && let Some(h) = &rec.hold
            && h.owner == rec.id
            && !h.token.is_empty()
            && h.until == rec.end
            && let Some(back) = read_json::<HoldRecord>(&st.join("hold.json"))?
            && back.owner == "released"
            && back.before == back.until
            && h.before <= back.until
            && back.until < rec.end
            && self.read_until()? == back.until
        {
            // A release can stop before the journal records the end or supersession.
            if rec.phase == "issued" {
                self.finish_end(&p, &mut rec, None, wakes)?;
            } else {
                self.finish_grant(&p, &mut rec, "abandoned")?;
            }
        }
        if rec.phase != act.phase || rec.rebook_start != act.rebook_start {
            if rec.phase == "ended" {
                rec.end = rec.ended_at.unwrap_or(self.now).min(rec.end);
            }
            save_json(&ap, &rec)?;
        }
        let inactive = rec.rebook_start.is_none()
            && (rec.end <= self.now || !matches!(rec.phase.as_str(), "issued" | "waiting"));
        self.recover_waiting(st, inactive)
    }

    fn recover_waiting(&self, st: &Path, mut inactive: bool) -> Result<bool, String> {
        // A crash can leave the first waiting journal ahead of the active pointer.
        for entry in fs::read_dir(st.join("grants")).map_err(|e| e.to_string())? {
            let path = entry.map_err(|e| e.to_string())?.path();
            if let Ok(Some(mut g)) = read_json::<GrantRecord>(&path)
                && g.phase == "waiting"
                && path.file_name() == Some(g.id.as_ref())
            {
                if self.expired(&g) {
                    self.finish_grant(&path, &mut g, "expired")?;
                } else if inactive {
                    save_json(&st.join("active.json"), &g)?;
                    inactive = false;
                }
            }
        }
        Ok(true)
    }

    fn find_grant(&self, st: &Path, r: &SlotRow) -> Result<Option<(PathBuf, GrantRecord)>, String> {
        let gdir = st.join("grants");
        let p = gdir.join(grant_key(r.start, r.minutes, &r.agent));
        if let Some(rec) = read_json::<GrantRecord>(&p)? {
            return Ok(Some((p, rec)));
        }
        let end = window_end(r.start, r.minutes)?;
        for rec in grant_history(st)? {
            let g = rec?;
            if (g.start, g.end, g.agent.as_str()) == (r.start, end, r.agent.as_str()) {
                return Ok(Some((gdir.join(&g.id), g)));
            }
        }
        Ok(None)
    }

    fn supersede(&self, path: &Path, rec: &mut GrantRecord) -> Result<&'static str, String> {
        let expired = self.read_until()? < rec.end;
        let phase = if expired { "expired" } else { "abandoned" };
        self.finish_grant(path, rec, phase)?;
        Ok(if expired { "expired" } else { "queued" })
    }

    fn finish_grant(&self, path: &Path, rec: &mut GrantRecord, phase: &str) -> Result<(), String> {
        if let Some(h) = &rec.hold {
            self.restore_hold(h)?;
        }
        rec.phase = phase.into();
        rec.hold_end.get_or_insert(self.now.min(rec.end));
        if phase == "ended" {
            rec.ended_at.get_or_insert(self.now);
        }
        save_json(path, rec)?;
        let ap = self.state_dir()?.join("active.json");
        if read_json::<GrantRecord>(&ap)?.is_some_and(|a| a.id == rec.id) {
            let mut a = rec.clone();
            if phase == "ended" {
                a.end = rec.ended_at.unwrap_or(self.now).min(rec.end);
                // Recovery repairs this mirror. A committed end still needs its notice and wake.
                let _ = save_json(&ap, &a);
            } else {
                save_json(&ap, &a)?;
            }
        }
        Ok(())
    }

    fn spans_and_active(
        &self,
        skip: Option<&str>,
    ) -> Result<(Vec<Span>, Option<GrantRecord>), String> {
        let st = self.quiet_dir(false)?;
        let active: Option<GrantRecord> = read_json(&st.join("active.json"))?;
        let (mut seen, mut out) = (HashSet::new(), Vec::new());
        for rec in grant_history(&st)? {
            let g = rec?;
            let skip_w = g.phase == "waiting"
                && active.as_ref().is_some_and(|a| a.id == g.id)
                && skip.is_some();
            if skip != Some(g.id.as_str()) && !skip_w {
                let s0 = g.hold_start.unwrap_or(g.start);
                let sp = match g.phase.as_str() {
                    "waiting" => Some((s0, s0.saturating_add(DRAIN_S).max(self.now))),
                    "issued" | "publishing" => Some((s0, g.end)),
                    "ended" => Some((s0, g.ended_at.or(g.hold_end).unwrap_or(g.end))),
                    "expired" | "refused" | "abandoned" => g.hold_start.zip(g.hold_end),
                    _ => None,
                };
                let span = sp.map(|(s, e)| (s, e.min(g.end)));
                out.extend(span.filter(|(s, e)| e > s));
            }
            seen.insert((g.start, g.end, g.agent));
        }
        for r in read_rows(&self.root.join("quiet-slots.txt"))? {
            if r.state != "granted" {
                continue;
            }
            let end = window_end(r.start, r.minutes)?;
            if !seen.contains(&(r.start, end, r.agent)) {
                out.push((r.start, end));
            }
        }
        Ok((out, active))
    }

    /// Single authoritative landing-detector source: `landing-timing.tsv`.
    fn landing_waiting(&self) -> Result<bool, String> {
        let tsv = read_optional(&self.root.join("landing-timing.tsv"))?;
        let ts = |s: &str| {
            let n = if s.len() == 17 && s.ends_with('Z') {
                format!("{}:00Z", &s[..16])
            } else {
                s.into()
            };
            rfc3339(&n).ok()
        };
        Ok(tsv.lines().skip(1).any(|line| {
            let c: Vec<&str> = line.split('\t').collect();
            let open = c.len() >= 7
                && c[4].trim().is_empty()
                && c[5].trim().is_empty()
                && c.get(7).is_none_or(|s| s.trim().is_empty());
            open && [c[2].trim(), c[3].trim()]
                .into_iter()
                .filter_map(ts)
                .max()
                .is_some_and(|t| self.now.saturating_sub(t) < FRESH_S)
        }))
    }

    fn wake(&self, pane: &str) {
        if let Some([cmd, args @ ..]) = self.cfg.wake_command.as_deref()
            && pane != "none"
        {
            let a: Vec<_> = args.iter().map(|w| w.replace("{pane}", pane)).collect();
            let mut c = Command::new(cmd);
            let _ = crate::child::run(c.args(a), self.wake_limit, true, crate::child::kill_group);
        }
    }

    fn execute_grant(
        &self,
        minutes: u64,
        agent: &str,
        pane: &str,
        kind: &str,
        booked: Option<u64>,
        drain_fn: impl FnOnce() -> Result<Option<String>, String>,
    ) -> Result<(u8, Value), String> {
        if !valid_id(agent, pane) {
            return Err("invalid-quiet-grant".into());
        }
        let refused = |r: &str, ra: Option<u64>| {
            (
                4,
                json!({"status": "refused", "reason": r, "retry_after": ra}),
            )
        };
        let scheduled = self.pending.map(|(.., r)| r);
        let booked_start = scheduled.filter(|r| r.state == "booked").map(|r| r.start);
        let mut start = booked.unwrap_or(self.now);
        if start > self.now {
            return Ok(refused("future-booked-start", None));
        }
        if !(1..=MAX_MIN).contains(&minutes) {
            return Ok(refused("duration-exceeds-cap", None));
        }
        let mut end = window_end(start, minutes)?;
        let st = self.quiet_dir(end > self.now)?;
        let (ap, gpath) = (st.join("active.json"), |id: &str| {
            st.join("grants").join(id)
        });
        let mut wakes = Wakes(self, Vec::new());
        let (key, path) = {
            let _g = self.grant_lock()?;
            let (land, quarry) = (self.landing_waiting()?, self.quarry(0, 0)?.0);
            if end <= self.now
                && read_json::<GrantRecord>(&gpath(&grant_key(start, minutes, agent)))?.is_none()
            {
                return Ok(refused("elapsed-booking", None));
            }
            if !self.recover_active(&st, None, &mut wakes.1)? {
                return Ok((1, json!({"status": "busy", "reason": "publishing"})));
            }
            let active: Option<GrantRecord> = read_json(&ap)?;
            if let Some(a) = &active {
                let g = read_json::<GrantRecord>(&gpath(&a.id))?;
                if a.rebook_start.or(g.and_then(|r| r.rebook_start)).is_some() {
                    return Ok((4, json!({"status": "refused", "reason": "rebook-pending"})));
                }
                if a.agent == agent && a.end > self.now && a.phase == "waiting" {
                    if a.end.checked_sub(a.start) != Some(end - start) {
                        return Ok(jres(1, "busy", &a.id, a.end, "waiting-duration-mismatch"));
                    }
                    if booked.is_none() {
                        (start, end) = (a.start, a.end);
                        if start > self.now {
                            return Ok(refused("future-booked-start", None));
                        }
                    }
                }
            }
            let key = grant_key(start, minutes, agent);
            let path = gpath(&key);
            let mut cur: Option<GrantRecord> = read_json(&path)?;
            if cur.is_none()
                && let Some(a) = &active
                && a.id == key
                && a.phase == "waiting"
            {
                save_json(&path, a)?;
                cur = Some(a.clone());
            }
            if let Some(r) = cur.as_ref() {
                if r.phase == "issued" {
                    return Ok(jiss(&r.id, r.end, false));
                }
                // Same-minute recovery can pick the abandoned key again before the clock advances.
                if r.phase == "abandoned"
                    && booked_start.is_some()
                    && r.booked_start == booked_start
                {
                    return Ok(jres(1, "busy", &key, end, "terminal"));
                }
                if r.phase != "waiting" {
                    let c = if r.phase == "refused" { 4 } else { 3 };
                    return Ok(jres(c, &r.phase, &r.id, r.end, "terminal"));
                }
            }
            let (spans, _) = self.spans_and_active(Some(&key))?;
            let act_end = active
                .as_ref()
                .filter(|a| a.id != key && a.phase == "issued" && a.end > self.now)
                .map(|a| a.end);
            let prev_drain = active
                .as_ref()
                .filter(|a| a.id != key && a.phase == "waiting")
                .map(|a| (a.hold_start.unwrap_or(a.start), self.now))
                .filter(|(s, e)| e > s);
            if cur.as_ref().is_none_or(|r| r.phase != "waiting")
                && let Err((r, ra)) = check_policy(
                    &spans,
                    prev_drain,
                    act_end,
                    (land, quarry),
                    (self.now, end),
                    kind,
                    self.now,
                )
            {
                return Ok(refused(r, ra));
            }
            if let Some(a) = active
                .as_ref()
                .filter(|a| a.id != key && a.phase == "waiting")
            {
                let p = gpath(&a.id);
                let mut ar = read_json::<GrantRecord>(&p)?.unwrap_or_else(|| a.clone());
                self.supersede(&p, &mut ar)?;
            }
            let retry = cur.is_some();
            let mut r = if let Some(mut r) = cur {
                if r.booked_start.is_none() && booked_start.is_some() {
                    r.booked_start = booked_start;
                    save_json(&path, &r)?;
                    save_json(&ap, &r)?;
                }
                r
            } else {
                let (hold, change) = self.prepare_hold(end, &key, &mut wakes.1)?;
                let rollback = |error| match self.undo_pending(&st, &path, change.as_ref()) {
                    Ok(()) => error,
                    Err(e) => format!("{error} (booking rollback failed: {e})"),
                };
                self.save_pending().map_err(rollback)?;
                if let Some(change) = &change {
                    self.apply_hold(change).map_err(rollback)?;
                }
                let r = GrantRecord {
                    schema: 1,
                    phase: "waiting".into(),
                    booked_start,
                    id: key.clone(),
                    agent: agent.into(),
                    start,
                    end,
                    pane: pane.into(),
                    kind: kind.into(),
                    hold: Some(hold),
                    hold_start: Some(self.now),
                    ..Default::default()
                };
                save_json(&path, &r).map_err(rollback)?;
                save_json(&ap, &r)?;
                r
            };
            if retry && scheduled.is_some_and(|r| r.state != "pending") {
                self.save_pending()?;
            }
            if self.read_until()? < end {
                self.finish_grant(&path, &mut r, "expired")?;
                return Ok(jres(2, "unknown", &key, end, "quiet-fence-changed"));
            }
            if retry && (land || quarry || self.quarry_hit(&r)?) {
                self.finish_grant(&path, &mut r, "abandoned")?;
                return Ok(if land {
                    jres(4, "refused", &key, end, "landing-waiting")
                } else {
                    jres(1, "busy", &key, end, "quarry-active")
                });
            }
            (key, path)
        };
        let blocked = |result: Result<Option<String>, String>| match result {
            Ok(None) => None,
            Ok(Some(r)) => Some(jres(1, "busy", &key, end, &r)),
            Err(r) => Some(jres(2, "unknown", &key, end, &r)),
        };
        if let Some(answer) = blocked(drain_fn()) {
            return Ok(answer);
        }
        let out = {
            let pctx = Ctx {
                now: self.now_at(),
                ..*self
            };
            let (_g, land) = (pctx.grant_lock()?, pctx.landing_waiting()?);
            if !pctx.recover_active(&st, None, &mut wakes.1)? {
                return Ok(jres(1, "busy", &key, end, "publishing"));
            }
            let Some(mut rec): Option<GrantRecord> = read_json(&path)? else {
                return Ok(jres(3, "expired", &key, end, "missing"));
            };
            if rec.phase == "issued" {
                return Ok(jiss(&key, end, false));
            }
            if rec.phase != "waiting" {
                let c = if rec.phase == "refused" { 4 } else { 3 };
                return Ok(jres(c, &rec.phase, &key, end, "terminal"));
            }
            let (active, cur_f): (Option<GrantRecord>, u64) = (read_json(&ap)?, pctx.read_until()?);
            if cur_f < end {
                pctx.finish_grant(&path, &mut rec, "expired")?;
                return Ok(jres(2, "unknown", &key, end, "quiet-fence-changed"));
            }
            let quarry = pctx.quarry_hit(&rec)?;
            let stale = active.as_ref().is_none_or(|a| a.id != key)
                || pctx.expired(&rec)
                || pctx.now >= cur_f.min(end);
            let fail = [
                (land, 4, "refused", "landing-waiting"),
                (quarry, 1, "busy", "quarry-active"),
                (stale, 3, "expired", "drain-expired"),
            ]
            .into_iter()
            .find(|t| t.0);
            if let Some((_, c, s, r)) = fail {
                let retry = land || quarry;
                let phase = if retry { "abandoned" } else { "expired" };
                pctx.finish_grant(&path, &mut rec, phase)?;
                return Ok(jres(c, s, &key, end, r));
            }
            // A job can take a slot after the drain and time out writing its audit start.
            if let Some(slots) = pctx.slots
                && let Some(answer) = blocked(slots.observe_drain_locked())
            {
                return Ok(answer);
            }
            let owns_pending = || -> Result<bool, String> {
                let rows = read_rows(&self.root.join("quiet-slots.txt"))?;
                let owns = |r: &SlotRow| {
                    r.state == "pending" && grant_key(r.start, r.minutes, &r.agent) == key
                };
                Ok(rows.iter().any(owns))
            };
            // A joining scheduler may have died after saving the origin but before saving pending.
            if scheduled.is_none() && rec.booked_start.is_some() && !owns_pending()? {
                return Ok(jres(1, "busy", &key, end, "booking-repair-pending"));
            }
            let (st_s, until, rd) = (utc(pctx.now), utc(end), pctx.root.display());
            let tag = format!("[quiet-grant:{key}]");
            let notice = format!(
                "{st_s} eon-lead: Quiet window granted: start={st_s} expiry={until}. Queue timed runs with HEAVY_QUIET_EXEMPT=1 bash {rd}/heavy.sh; write QUIET DONE to STATUS.md. {tag}"
            );
            let retry = scheduled.is_some() || rec.booked_start.is_some();
            let (mut inbox, already) = match pctx.grant_inbox(agent, &tag) {
                Ok(pair) => pair,
                Err(err)
                    if err != "unsafe-notice-file"
                        && (retry || owns_pending().unwrap_or(false)) =>
                {
                    if rec.notice.as_ref() != Some(&err) {
                        rec.notice = Some(err.clone());
                        save_json(&path, &rec)?;
                    }
                    if scheduled.is_none() {
                        return Ok(jres(4, "refused", &key, end, &err));
                    }
                    return Ok(jres(1, "busy", &key, end, &err));
                }
                Err(err) => {
                    pctx.finish_grant(&path, &mut rec, "refused")?;
                    return Ok(jres(4, "refused", &key, end, &err));
                }
            };
            rec.notice = Some(notice.clone());
            if !already {
                rec.phase = "publishing".into();
                save_json(&path, &rec)?;
                save_json(&ap, &rec)?;
                if let Err(e) = writeln!(inbox, "{notice}") {
                    pctx.finish_grant(&path, &mut rec, "refused")?;
                    return Ok(jres(4, "refused", &key, end, &format!("inbox-write: {e}")));
                }
            }
            rec.phase = "issued".into();
            save_json(&path, &rec)?;
            // The journal commits the wake. Recovery can repair the active mirror.
            let _ = save_json(&ap, &rec);
            jiss(&key, end, !already)
        };
        Ok(out)
    }

    fn notify_ended(&self, agent: &str, id: &str, msg: &str) {
        if let Ok(mut f) = self.open_inbox(agent) {
            let tag = format!("[quiet-ended:{id}]");
            let mut bytes = Vec::new();
            if f.read_to_end(&mut bytes).is_ok()
                && !bytes.windows(tag.len()).any(|w| w == tag.as_bytes())
            {
                let _ = writeln!(f, "{msg} {tag}");
            }
        }
    }

    fn end_grant(&self, agent: &str, pane: Option<&str>) -> Result<bool, String> {
        let mut wakes = Wakes(self, Vec::new());
        let (_g, st) = (self.lock()?, self.state_dir()?);
        if !self.recover_active(&st, Some(agent), &mut wakes.1)? {
            return Err("cannot read the quiet grant inbox, try again".into());
        }
        let act = read_json::<GrantRecord>(&st.join("active.json"))?
            .filter(|a| a.agent == agent)
            .ok_or("quiet-grant-owner-mismatch")?;
        let path = st.join("grants").join(&act.id);
        let mut rec: GrantRecord = read_json(&path)?.ok_or("missing-quiet-grant-record")?;
        let phase = rec.phase.as_str();
        if matches!(phase, "ended" | "expired" | "refused" | "abandoned") {
            return Ok(false);
        }
        self.finish_end(&path, &mut rec, pane, &mut wakes.1)
    }

    fn finish_end(
        &self,
        path: &Path,
        rec: &mut GrantRecord,
        pane: Option<&str>,
        wakes: &mut Vec<String>,
    ) -> Result<bool, String> {
        let issued = rec.phase == "issued";
        let result = self.finish_grant(path, rec, "ended");
        // A directory sync can fail after the rename made the end visible.
        let visible = result.is_ok()
            || matches!(read_json::<GrantRecord>(path), Ok(Some(g)) if g.phase == "ended");
        if issued && visible {
            let msg = "Quiet window ended; heavy.sh respects remaining holds.";
            self.notify_ended(&rec.agent, &rec.id, msg);
            wakes.push(pane.unwrap_or(&rec.pane).to_string());
        }
        result.map(|()| issued)
    }

    /// Exposes the duty-cycle breach numbers required by Acceptance #3 (meta watcher).
    fn duty_state(&self) -> Result<Value, String> {
        let (spans, active) = self.spans_and_active(None)?;
        let (gap, land, w0) = (
            open_gap_until(&spans),
            self.landing_waiting()?,
            self.now.saturating_sub(WINDOW_S),
        );
        let roll = overlap(&merge_spans(&spans), w0, self.now);
        let (q_act, q_s, q_jobs, _, _) = self.quarry(w0, self.now)?;
        let act = active.is_some_and(|a| {
            matches!(a.phase.as_str(), "issued" | "publishing") && a.end > self.now
        });
        let mut split = false;
        if let Some(slots) = self.slots
            && let Some(lock) = private::lockfile(&self.admission_path(), Access::Read, false)
                .map_err(|e| e.to_string())?
        {
            split = Self::same_queue(&lock, slots)? == Some(false);
        }
        let blocked = [
            (split, "queue-lock-mismatch"),
            (act, "active-grant"),
            (land, "landing-waiting"),
            (q_act, "quarry-active"),
            (self.now < gap, "open-gap"),
            (roll >= CAP_S, "rolling-2h-cap"),
        ]
        .into_iter()
        .find_map(|(c, r)| c.then_some(r));
        let val = json!({
            "schema": 1, "fleet_root": self.root.to_string_lossy(), "now": self.now,
            "rolling_2h_quiet_s": roll, "rolling_2h_share": roll as f64 / WINDOW_S as f64, "cap_share": 0.5,
            "open_gap_until": gap, "in_open_gap": self.now < gap, "landing_waiting": land,
            "quarry_active": q_act, "quarry_overlap_2h_s": q_s, "quarry_overlap_2h_jobs": q_jobs,
            "blocked_reason": blocked,
        });
        Ok(val)
    }

    fn rebook_busy(
        &self,
        (st, book): (&Path, &Path),
        act: Option<&GrantRecord>,
        rows: &mut Vec<SlotRow>,
    ) -> Result<Option<String>, String> {
        let Some(a) = act else { return Ok(None) };
        let gp = st.join("grants").join(&a.id);
        let mut rec = read_json::<GrantRecord>(&gp)?.unwrap_or_else(|| a.clone());
        let dur = rec.end.saturating_sub(rec.start);
        let st_t = if let Some(s) = rec.rebook_start.or(a.rebook_start) {
            s
        } else {
            let from = rec.start.max(rec.hold_start.unwrap_or(rec.start));
            let (_, q, _, _, unc) = self.quarry(from, self.now.min(rec.end))?;
            let ok = rec.phase == "issued" && rec.start <= self.now && dur > 0;
            if !ok || (q.saturating_mul(2) <= dur && unc == 0) {
                return Ok(None);
            }
            let s = self.now.max(rec.start.saturating_add(1));
            rec.rebook_start = Some(s);
            save_json(&gp, &rec)?;
            save_json(&st.join("active.json"), &rec)?;
            s
        };
        let m = dur / 60;
        let has = |r: &SlotRow| r.agent == rec.agent && r.start == st_t && r.minutes == m;
        if !rows.iter().any(has) {
            let src = rows.iter().rev().find(|r| {
                r.agent == rec.agent
                    && r.start == rec.start
                    && r.minutes.checked_mul(60) == Some(dur)
            });
            let (pr, sk) = src.map_or(("P1", ""), |r| (&r.priority, &r.kind));
            let k = if rec.kind.is_empty() { sk } else { &rec.kind };
            rows.push(SlotRow::queued(st_t, m, &rec.agent, &rec.pane, pr, k));
            save_rows(book, rows)?;
        }
        let wake = rec.phase != "ended";
        let mut ended = rec.clone();
        ended.rebook_start = None;
        if let Err(err) = self.finish_grant(&gp, &mut ended, "ended") {
            // Undo the visible end, but keep the time the fence was released.
            (rec.hold_end, rec.ended_at) = (ended.hold_end, ended.ended_at);
            let _ = save_json(&gp, &rec);
            return Err(err);
        }
        let msg = "Quiet window ended early (>50% Quarry overlap) and rebooked.";
        self.notify_ended(&rec.agent, &rec.id, msg);
        Ok(wake.then_some(rec.pane))
    }

    fn tick(
        &self,
        drain_fn: impl FnOnce() -> Result<Option<String>, String>,
    ) -> Result<(), String> {
        let mut wakes = Wakes(self, Vec::new());
        let _bl = flock(&self.root.join("quiet-slots.lock"), Access::Create, true)?;
        let book = self.root.join("quiet-slots.txt");
        let (dirty, mut rows) = {
            let (_g, st) = (self.lock()?, self.state_dir()?);
            if !self.recover_active(&st, None, &mut wakes.1)? {
                return Ok(());
            }
            let mut rows = read_rows(&book)?;
            let mut active: Option<GrantRecord> = read_json(&st.join("active.json"))?;
            if let Some(a) = active.as_mut().filter(|a| a.phase == "waiting")
                && rows.iter().any(|r| {
                    r.state == "pending" && grant_key(r.start, r.minutes, &r.agent) == a.id
                })
                && read_json::<GrantRecord>(&st.join("grants").join(&a.id))?.is_none()
            {
                self.supersede(&st.join("grants").join(&a.id), a)?;
            }
            wakes
                .1
                .extend(self.rebook_busy((&st, &book), active.as_ref(), &mut rows)?);
            let mut dirty = false;
            if rows.iter().any(|r| r.state == "booked") {
                for rec in grant_history(&st)? {
                    let g = rec?;
                    if let Some(start) = g.booked_start
                        && g.phase != "abandoned"
                        && let Some(r) = rows.iter_mut().find(|r| {
                            r.state == "booked"
                                && (r.start, &r.agent) == (start, &g.agent)
                                && window_end(g.start, r.minutes) == Ok(g.end)
                        })
                    {
                        // Persist the attempt key before consuming its origin in transition.
                        (r.start, r.state) = (g.start, "pending".into());
                        save_rows(&book, &rows)?;
                    }
                }
            }
            for r in rows.iter_mut().filter(|r| r.state == "pending") {
                let mut journal = self.find_grant(&st, r)?;
                let next = if let Some((p, rec)) = &mut journal {
                    let sup = active
                        .as_ref()
                        .is_some_and(|a| a.id != rec.id && a.end > self.now);
                    match rec.phase.as_str() {
                        "waiting" if self.expired(rec) => {
                            self.finish_grant(p, rec, "expired")?;
                            Some("expired")
                        }
                        "waiting" if sup => Some(self.supersede(p, rec)?),
                        "issued" | "ended" => Some("granted"),
                        "refused" => Some("refused"),
                        "expired" => Some("expired"),
                        "abandoned" => Some("queued"),
                        _ => None,
                    }
                } else {
                    Some("queued")
                };
                if let Some(s) = next {
                    r.transition(s, journal, self.now)?;
                    dirty = true;
                }
            }
            (dirty, rows)
        };
        if dirty {
            save_rows(&book, &rows)?;
        }
        let (spans, active) = self.spans_and_active(None)?;
        let act_end = active
            .filter(|a| a.phase == "issued" && a.end > self.now)
            .map(|a| a.end);
        let q = self.quarry(0, 0)?;
        let fl = (self.landing_waiting()?, q.0, q.3);
        let picked = rows
            .iter()
            .position(|r| r.state == "pending")
            .map(|i| (i, rows[i].start))
            .or_else(|| choose(&rows, &spans, act_end, fl, self.now));
        if let Some((i, start)) = picked {
            let mut grant = *self;
            let original = rows[i].clone();
            if original.state != "pending" {
                (rows[i].start, rows[i].state) = (start, "pending".into());
                #[cfg(test)]
                if let Ok(bytes) = fs::read(self.root.join("break-landing")) {
                    fs::write(self.root.join("landing-timing.tsv"), bytes).unwrap();
                }
            }
            grant.pending = Some((&book, &rows, i, &original));
            let r = &rows[i];
            let (code, val) = grant.execute_grant(
                r.minutes,
                &r.agent,
                &r.pane,
                &r.kind,
                Some(start),
                drain_fn,
            )?;
            if val["new"] == true {
                wakes.1.push(r.pane.clone());
            }
            let next = match (code, val["reason"].as_str()) {
                (_, Some("quiet-fence-changed" | "elapsed-booking")) => "expired",
                (_, Some("future-booked-start")) => "",
                (_, Some("quarry-active" | "landing-waiting" | "active-grant")) => "queued",
                (_, Some("open-gap" | "rolling-2h-cap" | "rebook-pending")) => "queued",
                (3, _) if val["status"] == "abandoned" => "queued",
                (0, _) => "granted",
                (3, _) => "expired",
                (4, _) => "refused",
                _ => "",
            };
            if !next.is_empty() {
                if next == "queued" && original.state == "booked" {
                    rows[i] = original;
                } else if original.state == "queued" {
                    rows[i].transition(next, None, self.now_at())?;
                } else {
                    let _g = self.lock()?;
                    let journal = self.find_grant(&self.state_dir()?, r)?;
                    rows[i].transition(next, journal, self.now_at())?;
                }
                save_rows(&book, &rows)?;
            }
        }
        let report = self.duty_state()?;
        let _ = save_json(&self.state_dir()?.join("duty-state.json"), &report);
        Ok(())
    }
}

pub(crate) fn run(slots: Option<&Slots<'_>>, args: &[String]) -> Result<u8, Failure> {
    run_with_program(slots, args, slots.map(|s| s.program))
}

pub(crate) fn run_with_program(
    slots: Option<&Slots<'_>>,
    args: &[String],
    program: Option<&str>,
) -> Result<u8, Failure> {
    let (bad, err) = (|m: &str| (2, m.to_owned()), |e: String| (2, e));
    let (sub, rest) = args
        .split_first()
        .ok_or_else(|| bad("usage: slot quiet <subcommand>"))?;
    let (mut pos, mut kind, mut prio, mut booked, mut once, mut json_out) =
        (Vec::new(), None, "P1", None, false, false);
    let (mut dir, mut key, mut pid, mut cwd, mut now_s) = (None, None, None, None, None);
    let num = |s: &str| s.parse::<u64>().map_err(|_| bad("invalid number"));
    let mut it = rest.iter().map(String::as_str);
    while let Some(a) = it.next() {
        match a {
            "--kind" => kind = it.next(),
            "--priority" => prio = it.next().unwrap_or("P1"),
            "--booked-start" => booked = Some(num(it.next().unwrap_or(""))?),
            "--once" => once = true,
            "--json" => json_out = true,
            "--dir" => dir = Some(it.next().unwrap_or("")),
            "--run-key" => key = it.next(),
            "--pid" => pid = Some(it.next().unwrap_or("")),
            "--cwd" => cwd = it.next(),
            "--now" => now_s = Some(it.next().unwrap_or("")),
            s if s.starts_with('-') => return Err((2, format!("unknown option: {s}"))),
            _ => pos.push(a),
        }
    }
    let def_cfg = SlotConfig::default();
    let sc = slots.map_or(&def_cfg, |s| s.config);
    let cfg_root = sc.quiet.fleet_state_dir.as_deref();
    let cfg_root = cfg_root.or(sc.legacy_dir.as_deref());
    let root = match dir {
        Some("") => return Err(bad("missing --dir")),
        Some(d) => Path::new(d),
        None => cfg_root.ok_or_else(|| bad("set fleet_state_dir or legacy_dir"))?,
    };
    let ts = now_s.map(num).transpose()?.unwrap_or_else(now);
    match (sub.as_str(), pos.as_slice(), kind) {
        (s @ ("record-start" | "record-end"), [], None) => {
            if s == "record-start" && ts == u64::MAX {
                return Err(bad("quiet-time-overflow"));
            }
            let rk = key
                .filter(|k| !k.is_empty())
                .ok_or_else(|| bad("missing --run-key"))?;
            let p: u32 = pid.unwrap_or("").parse().map_err(|_| bad("bad --pid"))?;
            if is_quarry_cwd(sc, root, cwd) {
                let info = (p, super::proc_start(p).ok().flatten(), ts);
                if !append_quarry(root, &s[7..], rk, info, program).map_err(err)? {
                    return Err(bad(&format!("{AUDIT}: lock timed out, skipped {s}")));
                }
            }
            return Ok(0);
        }
        ("quarry-overlap", [s, e], None) => {
            let (s, e) = (num(s)?, num(e)?);
            if s > e {
                return Err(bad("start > end"));
            }
            let (_, secs, jobs, _, unc) = quarry_info(root, (s, e), ts, &live_pid).map_err(err)?;
            let ov = secs > 0 || unc > 0;
            if json_out {
                let j = json!({"overlapped": ov, "seconds": secs, "jobs": jobs, "unclosed": unc});
                println!("{j}");
            } else {
                println!("overlapped={ov} seconds={secs} jobs={jobs} unclosed={unc}");
            }
            return Ok(u8::from(ov));
        }
        _ => {}
    }
    let bad_arg = || (2, format!("invalid slot quiet arguments: {sub}"));
    let slots = slots.ok_or_else(bad_arg)?;
    let mut ctx = Ctx {
        root,
        slots: Some(slots),
        cfg: &sc.quiet,
        now: ts,
        wake_limit: Duration::from_secs(30),
        pending: None,
        alive: &live_pid,
        clock: now_s.is_none().then_some(&now as &dyn Fn() -> u64),
    };
    match (sub.as_str(), pos.as_slice(), kind) {
        ("book", [a, p, m], Some(k)) => {
            if booked.is_some() {
                return Err(bad("--booked-start requires grant"));
            }
            let (mins, pok) = (num(m)?, matches!(prio, "P0" | "P1" | "P2"));
            if !(valid_id(a, p) && (1..=MAX_MIN).contains(&mins) && pok && kind_ok(k)) {
                return Err((2, "invalid booking or disallowed work kind".into()));
            }
            window_end(ctx.now, mins).map_err(bad)?;
            let _l = flock(&root.join("quiet-slots.lock"), Access::Create, true).map_err(err)?;
            let book = root.join("quiet-slots.txt");
            let mut rows = read_rows(&book).map_err(err)?;
            rows.push(SlotRow::queued(ctx.now, mins, a, p, prio, k));
            save_rows(&book, &rows).map_err(err)?;
            println!("queued {a} ({p}) {prio} {k} {mins}m");
            Ok(0)
        }
        ("list", [], None) => {
            if let Err(e) = ctx.landing_waiting() {
                eprintln!("{e}");
            }
            for r in read_rows(&root.join("quiet-slots.txt")).map_err(err)? {
                let (t, m, a, p) = (utc(r.start), r.minutes, r.agent, r.pane);
                println!("{t} {m:>3}m {a} ({p}) {} {}", r.state, r.kind);
            }
            Ok(0)
        }
        ("run", [], None) if now_s.is_some() => {
            Err(bad("--now is not supported with slot quiet run"))
        }
        ("run", [], None) => {
            let mut last = None;
            loop {
                ctx.now = now();
                let result = ctx.tick(|| slots.observe_drain());
                if once {
                    return result.map(|()| 0).map_err(err);
                }
                let error = result.err();
                if error != last
                    && let Some(e) = &error
                {
                    super::slot_stderr(format!("{e}\n"), None);
                }
                last = error;
                std::thread::sleep(Duration::from_secs(30));
            }
        }
        ("grant", [m, a, p], Some(k)) => {
            let (c, v) = ctx
                .execute_grant(num(m)?, a, p, k, booked, || slots.observe_drain())
                .map_err(err)?;
            if v["new"] == true {
                ctx.wake(p);
            }
            println!("{v}");
            Ok(c)
        }
        ("end", [a, rest @ ..], None) => {
            ctx.end_grant(a, rest.first().copied()).map_err(err)?;
            Ok(0)
        }
        ("hold", [u, o], None) => {
            let until = num(u)?;
            if o.is_empty() {
                return Err(bad("invalid-quiet-hold"));
            }
            let h = ctx.extend_hold(until, o).map_err(err)?;
            println!("{}", serde_json::to_string(&h).map_err(io_failure)?);
            Ok(0)
        }
        ("status", [], None) => {
            let report = ctx.duty_state().unwrap_or_else(|error| {
                json!({
                    "schema":1,"now":ctx.now,"blocked_reason":"unavailable","error":error
                })
            });
            println!("{report}");
            Ok(if report.get("error").is_some() { 2 } else { 0 })
        }
        _ => Err(bad_arg()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn setup() -> (tempfile::TempDir, PathBuf) {
        let td = tempfile::tempdir().unwrap();
        let (root, q) = (
            td.path().join("eon-overseer"),
            td.path().join("eon-overseer/boat-state/slots/queue"),
        );
        fs::create_dir_all(&q).unwrap();
        for d in [
            &root,
            &root.join("boat-state"),
            &root.join("boat-state/slots"),
            &q,
        ] {
            fs::set_permissions(d, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(q.join(".lock"), b"").unwrap();
        fs::set_permissions(q.join(".lock"), fs::Permissions::from_mode(0o600)).unwrap();
        for a in ["agent-a", "agent-b"] {
            let w = td.path().join(format!("{a}-work"));
            fs::create_dir_all(&w).unwrap();
            fs::write(w.join("INBOX.md"), "").unwrap();
        }
        (td, root)
    }

    fn row(start: u64, minutes: u64, agent: &str) -> SlotRow {
        SlotRow {
            start,
            minutes,
            agent: agent.into(),
            pane: "p1".into(),
            state: "queued".into(),
            priority: "P1".into(),
            kind: "tier2-gate".into(),
        }
    }

    fn ws(s: &str) -> Vec<String> {
        s.split_whitespace().map(Into::into).collect()
    }

    fn cx<'a>(root: &'a Path, cfg: &'a QuietConfig, now: u64) -> Ctx<'a> {
        Ctx {
            root,
            slots: None,
            cfg,
            now,
            alive: &live_pid,
            clock: None,
            wake_limit: Duration::from_secs(2),
            pending: None,
        }
    }

    fn mk_ticket(q: u64, class: &str, cwd: &str, cmd: &str) -> super::super::Ticket {
        let mut t = super::super::tests::ticket(q, class, cwd);
        t.argv = ws(cmd);
        t
    }

    fn read_act(root: &Path) -> GrantRecord {
        read_json(&root.join("heavy-read-state/quiet/active.json"))
            .unwrap()
            .unwrap()
    }

    fn set_phase(root: &Path, id: &str, phase: &str) {
        let gp = root.join("heavy-read-state/quiet/grants").join(id);
        let mut rec: GrantRecord = read_json(&gp).unwrap().unwrap();
        rec.phase = phase.into();
        save_json(&gp, &rec).unwrap();
        save_json(&root.join("heavy-read-state/quiet/active.json"), &rec).unwrap();
    }

    fn mk_grant(id: &str, phase: &str, agent: &str, start: u64, end: u64) -> GrantRecord {
        GrantRecord {
            schema: 1,
            phase: phase.into(),
            id: id.into(),
            agent: agent.into(),
            start,
            end,
            pane: "p1".into(),
            ..Default::default()
        }
    }

    fn add_land(root: &Path, bead: &str, ts: u64) {
        fs::write(
            root.join("landing-timing.tsv"),
            format!(
                "b\tt\tr\tp\tg\tu\tf\tk\tn\n{bead}\thigh\t{}\t\t\t\t\t\t\n",
                utc(ts)
            ),
        )
        .unwrap();
    }

    fn rows_of(root: &Path) -> Vec<SlotRow> {
        read_rows(&root.join("quiet-slots.txt")).unwrap()
    }

    impl Ctx<'_> {
        fn ok(&self, m: u64, a: &str, bs: u64) -> (u8, Value) {
            self.execute_grant(m, a, "p1", "tier2-gate", Some(bs), || Ok(None))
                .unwrap()
        }
        fn busy(&self, m: u64, a: &str, bs: u64) -> (u8, Value) {
            self.execute_grant(m, a, "p1", "tier2-gate", Some(bs), || Ok(Some("h".into())))
                .unwrap()
        }
        fn tk(&self) {
            self.tick(|| Ok(None)).unwrap();
        }
        fn ru(&self) -> u64 {
            self.read_until().unwrap()
        }
    }

    #[test]
    fn rules_1_2_3_open_gap_landing_first_and_rolling_2h_cap() {
        let t0 = 1_796_360_040;
        let (q, q30) = (vec![row(t0, 20, "b")], vec![row(t0, 30, "b")]);
        let (s40, s15, s45) = ([(t0, t0 + 2400)], [(t0, t0 + 900)], [(t0, t0 + 2700)]);
        for (rows, sp, land, t, want) in [
            (&q, &s40[..], false, t0 + 2400, None),
            (&q, &s40[..], false, t0 + 4799, None),
            (&q, &s40[..], false, t0 + 4800, Some((0, t0 + 4800))),
            (&q, &s15[..], false, t0 + 2640, None),
            (&q, &s15[..], false, t0 + 2700, Some((0, t0 + 2700))),
            (&q, &s40[..], true, t0 + 7200, None),
            (&q30, &s45[..], false, t0 + 5400, None),
            (&q30, &s45[..], false, t0 + 6300, Some((0, t0 + 6300))),
        ] {
            assert_eq!(choose(rows, sp, None, (land, false, 0), t), want);
        }
    }

    #[test]
    fn rule_4_docs_only_allowlist_and_landing_priority() {
        for ok in [
            "python3 -I /o/privacy-guard.py a",
            "python3 /o/size-report.py diff",
            "/bin/review-tier record check",
            "nix build --no-link .#checks.x86_64-linux.lint",
            "nix build -L --max-jobs 0 .#checks.aarch64-darwin.lint",
        ] {
            assert!(is_docs_only_check(&ws(ok)), "{ok}");
        }
        for bad in [
            "nix build --no-link .#checks.x86_64-linux.unsafe-policy",
            "nix build --no-link .#checks.x86_64-linux.orbit-governance",
            "nix develop -c cargo run -- review-tier record check",
            "cargo test",
            "nix build .#default",
            "bash -c true",
            "python3 -c 1",
        ] {
            assert!(!is_docs_only_check(&ws(bad)), "{bad}");
        }
        assert!(is_landing_job(
            Some("/tmp/x"),
            &ws("cargo run -p review-tier -- record check"),
            None
        ));
    }

    #[test]
    fn rule_5_booking_guard_and_zero_bypass_direct_grant() {
        let (_td, root) = setup();
        let (cfg, now) = (QuietConfig::default(), 1_796_370_000);
        let mut sc = crate::config::SlotConfig::default();
        sc.quiet.fleet_state_dir = Some(root.clone());
        let slots = super::super::tests::test_slots(&sc, Path::new(""));
        assert!(run(Some(&slots), &ws("book agent-a p1 30 --kind tier2-gate")).is_ok());
        for bad in [
            "book agent-a p1 30 --kind loaded-repro",
            "book agent-a p1 30 --kind memory-check",
            "book agent-a p1 61 --kind tier2-gate",
        ] {
            assert!(run(Some(&slots), &ws(bad)).is_err());
        }
        let c = |t| cx(&root, &cfg, t);
        let bad_k = c(now)
            .execute_grant(30, "agent-a", "p1", "loaded-repro", Some(now), || Ok(None))
            .unwrap();
        assert_eq!((bad_k.0, c(now).ok(45, "agent-a", now).0), (4, 0));
        c(now + 2700).end_grant("agent-a", Some("p1")).unwrap();
        assert_eq!(
            c(now + 3600).ok(20, "agent-b", now + 3600).1["reason"],
            "open-gap"
        );
        assert_eq!(
            c(now + 5400).ok(30, "agent-b", now + 5400).1["reason"],
            "rolling-2h-cap"
        );
        add_land(&root, "eon-test1", now + 10_740);
        assert_eq!(
            c(now + 10_800).ok(20, "agent-b", now + 10_800).1["reason"],
            "landing-waiting"
        );
        assert_eq!(c(now).ru(), 0);
    }

    fn snapshot(dir: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
        let mut out = Vec::new();
        for entry in fs::read_dir(dir).unwrap() {
            let p = entry.unwrap().path();
            if p.is_dir() {
                out.extend(snapshot(&p));
                out.push((p, None));
            } else {
                let bytes = fs::read(&p).unwrap();
                out.push((p, Some(bytes)));
            }
        }
        out.sort();
        out
    }

    #[test]
    fn invalid_grants_leave_recovery_and_notices_untouched() {
        let (td, root) = setup();
        let cfg = QuietConfig::default();
        cx(&root, &cfg, 10000).busy(30, "agent-b", 10000);
        qspan(&root, "prior", 1, 2);
        let before = snapshot(td.path());
        let later = cx(&root, &cfg, 20000);
        for (start, mins, why) in [
            (20001, 30, "future-booked-start"),
            (20000, 0, "duration-exceeds-cap"),
            (20000, 61, "duration-exceeds-cap"),
            (20000, u64::MAX, "duration-exceeds-cap"),
        ] {
            let (code, v) = later.ok(mins, "agent-a", start);
            assert_eq!((code, v["reason"].as_str()), (4, Some(why)));
            assert_eq!(snapshot(td.path()), before);
        }
    }

    #[test]
    fn invalid_quiet_arguments_never_write() {
        let (td, root) = setup();
        let mut sc = SlotConfig::default();
        sc.quiet.fleet_state_dir = Some(root.clone());
        let slots = super::super::tests::test_slots(&sc, &root.join("boat-state/slots/queue"));
        fs::write(root.join("priority-roots"), "/priority").unwrap();
        let before = snapshot(td.path());
        let max = u64::MAX;
        let grant = "grant 1 agent-a p1 --kind tier2-gate";
        let book = "book agent-a p1 1 --kind tier2-gate";
        let record = "record-start --run-key x --pid 1 --cwd /priority";
        let overflow = "quiet-time-overflow";
        let check = |args: String, error: &str| {
            assert_eq!(run(Some(&slots), &ws(&args)), Err((2, error.into())));
            assert_eq!(snapshot(td.path()), before);
        };
        let bad = format!("{grant} --now 10 --booked-start {max}0");
        check(bad, "invalid number");
        check(format!("{book} --now {max}"), overflow);
        check(format!("{grant} --now {max}"), overflow);
        let dir = root.display();
        check(format!("{record} --dir {dir} --now {max}"), overflow);
        let bad = format!("{book} --booked-start 1");
        check(bad, "--booked-start requires grant");
    }

    #[test]
    fn status_is_read_only_and_run_refuses_a_simulated_clock() {
        let (td, root) = setup();
        let mut sc = SlotConfig::default();
        sc.quiet.fleet_state_dir = Some(root.clone());
        let slots = super::super::tests::test_slots(&sc, &root);
        let query = || {
            let before = snapshot(td.path());
            assert_eq!(run(Some(&slots), &ws("status --now 90")), Ok(0));
            snapshot(td.path()) == before
        };
        let pristine = query();
        cx(&root, &sc.quiet, 100).tk();
        let report = root.join("heavy-read-state/quiet/duty-state.json");
        assert!(report.is_file());
        let published = query();
        let before = snapshot(td.path());
        let once = run(Some(&slots), &ws("run --once --now 90"));
        assert_eq!(
            (pristine, published, once.map_err(|e| e.0)),
            (true, true, Err(2))
        );
        assert_eq!(snapshot(td.path()), before);
    }

    #[test]
    fn implicit_retry_preserves_the_waiting_window() {
        let (td, root) = setup();
        let cfg = QuietConfig::default();
        let (_, first) = cx(&root, &cfg, 10000).busy(30, "agent-a", 10000);
        let retry = |m| {
            cx(&root, &cfg, 10120)
                .execute_grant(m, "agent-a", "p1", "tier2-gate", None, || Ok(None))
                .unwrap()
        };
        let before = snapshot(td.path());
        let (code, busy) = retry(1);
        assert_eq!(code, 1);
        assert_eq!(busy["reason"], "waiting-duration-mismatch");
        assert_eq!(busy["status"], "busy");
        assert_eq!(busy["id"], first["id"]);
        assert_eq!(busy["end"], 11800);
        assert_eq!(snapshot(td.path()), before);
        let (code, issued) = retry(30);
        assert_eq!(code, 0);
        assert_eq!(issued["id"], first["id"]);
        assert_eq!(issued["end"], 11800);
        assert_eq!(read_act(&root).start, 10000);
        assert_eq!(inb(&td).matches("[quiet-grant:").count(), 1);
    }

    #[test]
    fn rollback_keeps_the_booking_pending_until_its_start() {
        let (td, root) = setup();
        let cfg = QuietConfig::default();
        let c = |t| cx(&root, &cfg, t);
        put(&root, &[row(10000, 30, "agent-a")]);
        c(10000).tick(|| Ok(Some("busy".into()))).unwrap();
        c(9990).tk();
        assert_eq!(rows_of(&root)[0].state, "pending");
        let (_, reply) = c(9990)
            .execute_grant(30, "agent-a", "p1", "tier2-gate", None, || Ok(None))
            .unwrap();
        assert_eq!(reply["reason"], "future-booked-start");
        assert!(inb(&td).is_empty());
        c(10000).tk();
        assert_eq!(rows_of(&root)[0].state, "granted");
    }

    #[test]
    fn elapsed_booking_cannot_replace_a_live_wait() {
        let (td, root) = setup();
        let cfg = QuietConfig::default();
        cx(&root, &cfg, 10000).busy(30, "agent-a", 10000);
        let before = snapshot(td.path());
        let c = cx(&root, &cfg, 10120);
        let (code, v) = c.ok(30, "agent-a", 0);
        assert_eq!(code, 4);
        assert_eq!(v["reason"], "elapsed-booking");
        assert_eq!(snapshot(td.path()), before);
        assert_eq!(c.ok(30, "agent-a", 10000).0, 0);
        assert_eq!(
            cx(&root, &cfg, 11800).ok(30, "agent-a", 10000).1["new"],
            false
        );
    }

    #[test]
    fn charge_only_the_backdated_window_actually_held() {
        let (_td, root) = setup();
        let cfg = QuietConfig::default();
        let c = |t| cx(&root, &cfg, t);
        let mut prior = row(7000, 10, "agent-b");
        prior.state = "granted".into();
        put(&root, &[prior]);
        assert_eq!(c(13000).ok(60, "agent-a", 10000).0, 0);
        assert_eq!(c(13600).duty_state().unwrap()["rolling_2h_quiet_s"], 1200);
        c(14000).end_grant("agent-a", None).unwrap();
        let report = c(14800).duty_state().unwrap();
        assert_eq!(report["rolling_2h_quiet_s"], 600);
        assert_eq!(report["open_gap_until"], 15400);
    }

    #[test]
    fn late_closure_counts_only_the_grant() {
        for phase in ["ended", "expired", "refused", "abandoned"] {
            let (_td, root) = setup();
            let cfg = QuietConfig::default();
            let c = cx(&root, &cfg, 13600);
            if phase == "ended" {
                // Control: an issued grant ended late already counts correctly.
                assert_eq!(cx(&root, &cfg, 10000).ok(30, "agent-a", 10000).0, 0);
                c.end_grant("agent-a", None).unwrap();
            } else {
                let mut g = mk_grant("old", phase, "agent-a", 10000, 11800);
                (g.hold_start, g.hold_end) = (Some(10000), Some(13600));
                save_json(&c.state_dir().unwrap().join("grants/old"), &g).unwrap();
            }
            let grants = c.state_dir().unwrap().join("grants");
            let before = snapshot(&grants);
            let v = c.duty_state().unwrap();
            assert_eq!(v["rolling_2h_quiet_s"], 1800, "{phase}");
            assert_eq!(v["open_gap_until"], 13600);
            assert_eq!(snapshot(&grants), before);
        }
    }

    #[test]
    fn extreme_epochs_do_not_wrap_policy_or_quarry_history() {
        let (_td, root) = setup();
        let m = u64::MAX;
        qspan(&root, "closed", m, m);
        qev(&root, "start", "open", (1, None, m));
        assert_eq!(quarry_info(&root, (0, m), m, &|_, _| false).unwrap().1, 0);
        assert_eq!(open_gap_until(&[(m - 2, m - 1)]), m);
        let row = row(m - 60, 1, "agent-a");
        assert_eq!(
            choose(&[row], &[], None, (false, false, 0), m - 60),
            Some((0, m - 60))
        );
    }

    #[test]
    fn rule_6_leftover_hold_supersession_drain_accounting_and_phase2_abort() {
        let (_td, root) = setup();
        let (cfg, t0) = (QuietConfig::default(), 1_796_390_000);
        let c = |t| cx(&root, &cfg, t);
        assert_eq!(c(t0).busy(55, "agent-a", t0).0, 1);
        assert_eq!(c(t0 + 240).ok(40, "agent-b", t0 + 240).0, 0);
        c(t0 + 1800).end_grant("agent-b", Some("p1")).unwrap();
        assert_eq!(c(t0 + 1800).ru(), 0);
        let (_td2, r2) = setup();
        let c2 = |t| cx(&r2, &cfg, t);
        assert_eq!(
            (
                c2(t0).busy(30, "agent-a", t0).0,
                c2(t0 + 900).ok(30, "agent-a", t0).0
            ),
            (1, 3)
        );
        let ds = c2(t0 + 900).duty_state().unwrap();
        assert_eq!(
            (&ds["rolling_2h_quiet_s"], &ds["open_gap_until"]),
            (&json!(900), &json!(t0 + 2700))
        );
        let (_td3, r3) = setup();
        let c3 = cx(&r3, &cfg, t0);
        let (ca, va) = c3
            .execute_grant(30, "agent-a", "p1", "tier2-gate", Some(t0), || {
                add_land(&r3, "eon-race", t0);
                Ok(None)
            })
            .unwrap();
        assert_eq!(
            (ca, va["reason"].as_str(), c3.ru()),
            (4, Some("landing-waiting"), 0)
        );
    }

    #[test]
    fn quarry_busy_slot_not_overlapped_or_rebooked_by_mistake() {
        let (_td, root) = setup();
        let (cfg, now) = (QuietConfig::default(), 1_796_380_000);
        let c = |t| cx(&root, &cfg, t);
        save_rows(&root.join("quiet-slots.txt"), &[row(now, 20, "agent-a")]).unwrap();
        c(now).tick(|| Ok(Some("held-slot-1".into()))).unwrap();
        assert_eq!(rows_of(&root)[0].state, "pending");
        let inbox =
            fs::read_to_string(root.parent().unwrap().join("agent-a-work/INBOX.md")).unwrap();
        assert!(!inbox.contains("granted"));
        c(now + 60).tk();
        let rows = rows_of(&root);
        assert_eq!((rows.len(), rows[0].state.as_str()), (1, "granted"));
        c(now + 600).tk();
        assert_eq!(rows_of(&root).len(), 1);
    }

    #[test]
    fn dec_4_multi_log_replay_holds_duty_cycle_and_never_delays_eon_wta9f() {
        let (_td, root) = setup();
        let (cfg, ws_t, we_t) = (QuietConfig::default(), 1_796_374_800u64, 1_796_394_600u64);
        let mut sc = crate::config::SlotConfig::default();
        sc.quiet.fleet_state_dir = Some(root.clone());
        let reqs = [
            (1_796_376_600, 35, "agent-a"),
            (1_796_379_000, 45, "agent-b"),
            (1_796_384_160, 25, "agent-a"),
            (1_796_385_660, 40, "agent-b"),
            (1_796_388_720, 35, "agent-a"),
            (1_796_390_820, 55, "agent-b"),
            (1_796_394_120, 40, "agent-a"),
            (1_796_394_840, 35, "agent-b"),
        ];
        let lands = [
            ("eon-zujqn", 1_796_375_940, 1_796_376_180),
            ("eon-4zh96", 1_796_381_220, 1_796_381_460),
        ];
        let (mut open_admits, mut quiet_docs_ok) = (0usize, 0usize);
        let builder = mk_ticket(1, "run", "/work/eon-builder", "cargo test");
        let docs = mk_ticket(
            2,
            "nix",
            "/work/eon-overseer-land-1",
            "nix build --no-link .#checks.x86_64-linux.lint",
        );
        let has_slot = |rk: &[super::super::Ranked<'_>], q| {
            !rk.iter()
                .find(|r| r.ticket.queued_ns == q)
                .unwrap()
                .slots
                .is_empty()
        };
        for t in (ws_t..=we_t).step_by(60) {
            let mut rows = rows_of(&root);
            for &(s, m, a) in &reqs {
                if s >= t.saturating_sub(59) && s <= t {
                    rows.push(row(s, m, a));
                }
            }
            save_rows(&root.join("quiet-slots.txt"), &rows).unwrap();
            let mut tsv = String::from("b\tt\tr\tp\tg\tu\tf\tk\tn\n");
            for &(b, s, g) in &lands {
                if t >= s {
                    let gs = if t >= g { utc(g) } else { String::new() };
                    tsv.push_str(&format!("{b}\thigh\t{}\t\t{gs}\t\t\t\t\n", utc(s)));
                }
            }
            fs::write(root.join("landing-timing.tsv"), &tsv).unwrap();
            cx(&root, &cfg, t).tk();
            let pol = super::super::legacy::policy(&sc, Path::new("/proc")).unwrap();
            let rk = super::super::rank([&builder, &docs], &pol, t * super::super::SECOND);
            assert!(has_slot(&rk, 2));
            if pol.guard.quiet_until > t {
                quiet_docs_ok += 1;
                assert!(!has_slot(&rk, 1));
            } else {
                open_admits += usize::from(has_slot(&rk, 1));
            }
        }
        let m = merge_spans(&cx(&root, &cfg, we_t).spans_and_active(None).unwrap().0);
        assert!(m.len() >= 3 && open_admits > 0 && quiet_docs_ok > 0);
        assert!(overlap(&m, ws_t, we_t) * 2 <= we_t - ws_t);
        for p in m.windows(2) {
            assert!(p[1].0 >= p[0].1 + (p[0].1 - p[0].0).max(1800));
        }
        for t in (ws_t..=we_t).step_by(60) {
            assert!(overlap(&m, t - 7200, t) <= 3600);
        }
        add_land(&root, "eon-wta9f", 1_796_374_500);
        let gcount = || {
            rows_of(&root)
                .iter()
                .filter(|r| r.state == "granted")
                .count()
        };
        let (mut rows, g_before) = (rows_of(&root), gcount());
        rows.push(row(1_796_399_580, 30, "agent-a"));
        save_rows(&root.join("quiet-slots.txt"), &rows).unwrap();
        let wta = mk_ticket(10, "run", "/work/eon-overseer-land-wta9f", "cargo test");
        for t in (1_796_399_580..1_796_402_580).step_by(60) {
            cx(&root, &cfg, t).tk();
            let pol = super::super::legacy::policy(&sc, Path::new("/proc")).unwrap();
            let rk = super::super::rank([&builder, &wta], &pol, t * super::super::SECOND);
            assert!(
                pol.guard.quiet_until <= t
                    && rk[0].ticket.queued_ns == 10
                    && !rk[0].slots.is_empty()
            );
        }
        assert_eq!(gcount(), g_before);
        let gtsv = format!(
            "b\tt\tr\tp\tg\tu\tf\tk\tn\neon-wta9f\thigh\t{}\t{}\t{}\t\t\t\t\n",
            utc(1_796_374_500),
            utc(1_796_399_760),
            utc(1_796_402_580)
        );
        fs::write(root.join("landing-timing.tsv"), gtsv).unwrap();
        cx(&root, &cfg, 1_796_402_580).tk();
        assert_eq!(gcount(), g_before + 1);
    }

    #[test]
    fn goal1_replacement_counts_superseded_waiting_drain_in_rolling_cap() {
        let (_td, root) = setup();
        let (cfg, t0) = (QuietConfig::default(), 1_796_410_000);
        let c = |t| cx(&root, &cfg, t);
        assert_eq!(c(t0).busy(55, "agent-a", t0).0, 1);
        let (code, val) = c(t0 + 600).ok(60, "agent-b", t0 + 600);
        assert_eq!((code, val["reason"].as_str()), (4, Some("rolling-2h-cap")));
        assert_eq!(c(t0 + 600).ok(50, "agent-b", t0 + 600).0, 0);
    }

    #[test]
    fn goal2_direct_busy_grant_expires_at_drain_timeout_without_booking_row() {
        let (_td, root) = setup();
        let (cfg, t0) = (QuietConfig::default(), 1_796_420_000);
        let c = |t| cx(&root, &cfg, t);
        assert_eq!(c(t0).busy(45, "agent-a", t0).0, 1);
        c(t0 + 899).tk();
        assert_eq!(c(t0 + 899).ru(), t0 + 2700);
        c(t0 + 900).tk();
        assert_eq!(
            (c(t0 + 900).ru(), read_act(&root).phase.as_str()),
            (0, "expired")
        );
        assert!(!c(t0 + 960).end_grant("agent-a", None).unwrap());
        assert_eq!(read_act(&root).phase, "expired");
    }

    #[test]
    fn goal3_publishing_crash_recovery_and_inbox_write_failure_release_hold() {
        let (td, root) = setup();
        let (cfg, t0) = (QuietConfig::default(), 1_796_430_000);
        let c = |t| cx(&root, &cfg, t);
        let (rc, v) = c(t0).busy(30, "agent-a", t0);
        let id = v["id"].as_str().unwrap();
        assert_eq!(rc, 1);
        set_phase(&root, id, "publishing");
        let inbox = td.path().join("agent-a-work/INBOX.md");
        fs::write(&inbox, format!("sent [quiet-grant:{id}]\n")).unwrap();
        c(t0 + 950).tk();
        assert_eq!(
            (c(t0 + 950).ru(), read_act(&root).phase.as_str()),
            (t0 + 1800, "issued")
        );
        assert_eq!(c(t0 + 960).ok(30, "agent-a", t0).1["new"], false);
        assert_eq!(fs::read_to_string(&inbox).unwrap().matches(id).count(), 1);
        let (_td2, r2) = setup();
        let c2 = |t| cx(&r2, &cfg, t);
        let (_, v2) = c2(t0).busy(30, "agent-a", t0);
        set_phase(&r2, v2["id"].as_str().unwrap(), "publishing");
        c2(t0 + 60).tk();
        assert_eq!(
            (c2(t0 + 60).ru(), read_act(&r2).phase.as_str()),
            (0, "abandoned")
        );
        let (td3, r3) = setup();
        let mode = fs::Permissions::from_mode(0o400);
        fs::set_permissions(td3.path().join("agent-a-work/INBOX.md"), mode).unwrap();
        let c3 = cx(&r3, &cfg, t0);
        assert_eq!((c3.ok(30, "agent-a", t0).0, c3.ru()), (4, 0));
        let (td4, r4) = setup();
        let (c4, in4) = (cx(&r4, &cfg, t0), td4.path().join("agent-a-work/INBOX.md"));
        let (r4c, r4v) = c4
            .execute_grant(30, "agent-a", "p1", "tier2-gate", Some(t0), || {
                let id4 = read_act(&r4).id;
                set_phase(&r4, &id4, "publishing");
                fs::write(&in4, format!("sent [quiet-grant:{id4}]\n")).unwrap();
                Ok(None)
            })
            .unwrap();
        let act4 = read_act(&r4);
        assert_eq!(
            (r4c, r4v["new"].as_bool(), c4.ru(), act4.phase.as_str()),
            (0, Some(false), t0 + 1800, "issued")
        );
        assert_eq!(
            fs::read_to_string(&in4).unwrap().matches(&act4.id).count(),
            1
        );
    }

    #[test]
    fn goal7_robustness_tsv_load_hold_double_end_and_legacy_10char_ids() {
        let (_td, root) = setup();
        let (cfg, t0) = (QuietConfig::default(), 1_796_440_000);
        let c = |t| cx(&root, &cfg, t);
        fs::write(
            root.join("landing-timing.tsv"),
            "b\tt\tr\tp\tg\tu\tf\tk\tn\n\n# c\nshort\trow\n",
        )
        .unwrap();
        assert!(!c(t0).landing_waiting().unwrap());
        assert_eq!(c(t0).ok(30, "agent-a", t0).0, 0);
        c(t0 + 60).extend_hold(t0 + 120, "load-hold").unwrap();
        assert!(c(t0 + 600).end_grant("agent-a", Some("p1")).unwrap());
        assert_eq!(c(t0 + 600).ru(), t0 + 120);
        assert!(!c(t0 + 1200).end_grant("agent-a", Some("p1")).unwrap());
        assert_eq!(read_act(&root).ended_at, Some(t0 + 600));
        let (_td2, r2) = setup();
        let c2 = |t| cx(&r2, &cfg, t);
        let mut leg_w = mk_grant("a800771fcb", "waiting", "agent-a", t0, t0 + 3300);
        let h = c2(t0).extend_hold(t0 + 3300, "a800771fcb").unwrap();
        (leg_w.hold, leg_w.hold_start) = (Some(h), Some(t0));
        let leg_i = mk_grant("c715b6edc8", "issued", "agent-b", t0 + 60, t0 + 2460);
        let mut leg_e = mk_grant("317ce32529", "ended", "agent-b", t0 - 7200, t0 - 4800);
        leg_e.ended_at = Some(t0 - 6600);
        let gdir = r2.join("heavy-read-state/quiet/grants");
        for g in [&leg_w, &leg_i, &leg_e] {
            save_json(&gdir.join(&g.id), g).unwrap();
        }
        save_json(&r2.join("heavy-read-state/quiet/active.json"), &leg_i).unwrap();
        let (mut r_e, mut r_w, mut r_i) = (
            row(t0 - 7200, 40, "agent-b"),
            row(t0, 55, "agent-a"),
            row(t0 + 60, 40, "agent-b"),
        );
        (r_e.state, r_w.state, r_i.state) = ("granted".into(), "pending".into(), "pending".into());
        save_rows(&r2.join("quiet-slots.txt"), &[r_e, r_w, r_i]).unwrap();
        c2(t0 + 60).tk();
        let rs = rows_of(&r2);
        assert_eq!(
            (c2(t0 + 60).ru(), rs[1].state.as_str(), rs[2].state.as_str()),
            (0, "queued", "granted")
        );
        let (spans, _) = c2(t0 + 60).spans_and_active(None).unwrap();
        assert!(
            spans.contains(&(t0 - 7200, t0 - 6600)) && !spans.contains(&(t0 - 7200, t0 - 4800))
        );
    }

    fn qev(r: &Path, ev: &str, k: &str, p: (u32, Option<u64>, u64)) {
        assert!(append_quarry(r, ev, k, p, None).unwrap());
    }
    fn qspan(r: &Path, k: &str, a: u64, b: u64) {
        qev(r, "start", k, (1, None, a));
        qev(r, "end", k, (1, None, b));
    }
    fn read_failure(name: &str) {
        let (td, root) = setup();
        let cfg = QuietConfig::default();
        let c = cx(&root, &cfg, 1_796_460_000);
        assert!(c.duty_state().is_ok());
        let st = c.state_dir().unwrap();
        let path = match name {
            "history" => st.join("grants").join(grant_key(1, 1, "agent-b")),
            _ => root.join(name),
        };
        let row = row(c.now, 10, "agent-a");
        put(&root, std::slice::from_ref(&row));
        fs::write(&path, [0xff]).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let status = c.duty_state();
        let direct = c.execute_grant(10, "agent-a", "p1", "tier2-gate", None, || Ok(None));
        let tick = c.tick(|| Ok(None));
        assert!(
            status.is_err() && direct.is_err() && tick.is_err(),
            "{status:?}"
        );
        assert!(inb(&td).is_empty());
        if name == "history" {
            assert!(c.find_grant(&st, &row).is_err());
        }
        fs::remove_file(&path).unwrap();
        if name == "quiet-slots.txt" {
            put(&root, std::slice::from_ref(&row));
        }
        assert_eq!(rows_of(&root), [row]);
        c.tk();
        assert_eq!(rows_of(&root)[0].state, "granted");
    }

    #[test]
    fn book_read() {
        read_failure("quiet-slots.txt");
    }
    #[test]
    fn history_read() {
        read_failure("history");
    }
    #[test]
    fn landing_read() {
        read_failure("landing-timing.tsv");
    }

    #[test]
    fn direct_journal_error_restores_previous_hold() {
        let (_td, root) = setup();
        let cfg = QuietConfig::default();
        let c = cx(&root, &cfg, 1_796_460_000);
        let old = c.extend_hold(c.now + 60, "manual").unwrap();
        let st = c.state_dir().unwrap();
        let dir = st.join("grants");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        let result = c.execute_grant(10, "agent-a", "p1", "tier2-gate", None, || panic!());
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.unwrap_err().contains("Permission denied"));
        assert_eq!(c.ru(), old.until);
        let h: HoldRecord = read_json(&st.join("hold.json")).unwrap().unwrap();
        assert_eq!(h.token, old.token);
    }

    #[test]
    fn failed_booking_keeps_identical_manual_hold() {
        let intact = ["hold", "journal", "restart"].map(|fault| {
            let (_td, root) = setup();
            let cfg = QuietConfig::default();
            let c = cx(&root, &cfg, 1_796_460_000);
            let st = c.state_dir().unwrap();
            let dir = st.join("grants");
            let key = grant_key(c.now, 10, "agent-a");
            let old = c.extend_hold(c.now + 600, &key).unwrap();
            let mut r = row(c.now, 10, "agent-a");
            if fault == "restart" {
                r.state = "pending".into();
                put(&root, &[r]);
                add_land(&root, "blocked", c.now);
                c.tk();
                assert_eq!(rows_of(&root).len(), 1);
            } else {
                put(&root, std::slice::from_ref(&r));
                let error = if fault == "hold" {
                    fs::write(st.join("fail-hold"), "").unwrap();
                    "injected hold error"
                } else {
                    fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
                    "Permission denied"
                };
                let err = c.tick(|| panic!()).unwrap_err();
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
                assert!(err.contains(error), "{err}");
                assert_eq!(rows_of(&root), [r]);
            }
            let h: HoldRecord = read_json(&st.join("hold.json")).unwrap().unwrap();
            c.ru() == old.until && h.owner == key && h.token == old.token && h.before == old.before
        });
        assert_eq!(intact, [true; 3]);
    }

    #[test]
    fn first_grant_failure_keeps_first_booking() {
        for fault in ["hold", "journal", "longer", "sync", "loose", "landing"] {
            let (td, root) = setup();
            let cfg = QuietConfig::default();
            let c = cx(&root, &cfg, 1_796_460_000);
            let mut first = row(c.now - 60, 10, "agent-a");
            first.state = "booked".into();
            let rows = [first, row(c.now, 10, "agent-b")];
            put(&root, &rows);
            let st = c.state_dir().unwrap();
            let hold = st.join("hold.json");
            let grants = st.join("grants");
            let sync = grants.join(".fail-sync");
            let mode = |p: &Path, m| fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
            match fault {
                "hold" => mode(&st, 0o500),
                "journal" => mode(&grants, 0o500),
                "longer" => {
                    let key = grant_key(c.now, rows[0].minutes, &rows[0].agent);
                    c.extend_hold(c.now + 1200, &key).unwrap();
                    mode(&grants, 0o500);
                }
                "sync" => fs::write(&sync, "").unwrap(),
                "loose" => {
                    c.extend_hold(c.now - 1, "previous").unwrap();
                    mode(&hold, 0o644);
                }
                _ => fs::write(root.join("break-landing"), [0xff]).unwrap(),
            }
            let err = c.tick(|| panic!("reached drain")).unwrap_err();
            match fault {
                "longer" => {
                    mode(&grants, 0o700);
                    assert!(
                        err.contains("Permission denied") && !err.contains("rollback"),
                        "{err}"
                    );
                    let h: HoldRecord = read_json(&hold).unwrap().unwrap();
                    assert_eq!((c.ru(), h.until), (c.now + 1200, c.now + 1200));
                    assert_eq!(h.owner, grant_key(c.now, rows[0].minutes, &rows[0].agent));
                    assert_eq!(rows_of(&root), rows);
                    assert!(inb(&td).is_empty());
                    continue;
                }
                "hold" | "journal" => {
                    mode(&st, 0o700);
                    mode(&grants, 0o700);
                    assert!(err.contains("Permission denied"), "{err}");
                    assert_eq!(c.ru(), 0, "{fault}");
                }
                "sync" => {
                    fs::remove_file(sync).unwrap();
                    assert!(err.contains("directory sync"), "{err}");
                    assert_eq!(rows_of(&root)[0].state, "pending");
                    assert!(c.ru() > c.now);
                }
                "loose" => {
                    assert!(err.contains("unreadable"), "{err}");
                    mode(&hold, 0o600);
                }
                _ => {
                    assert!(err.contains("landing-timing.tsv"));
                    assert_eq!(c.ru(), 0);
                    fs::remove_file(root.join("break-landing")).unwrap();
                    fs::remove_file(root.join("landing-timing.tsv")).unwrap();
                }
            }
            if fault != "sync" {
                assert_eq!(rows_of(&root), rows, "{fault}");
            }
            c.tk();
            assert!(inb(&td).contains("[quiet-grant:"));
            assert_eq!(rows_of(&root)[1], rows[1]);
        }
    }

    #[test]
    fn failed_book_read_still_expires_drain() {
        let (_td, root) = setup();
        let cfg = QuietConfig::default();
        let c = cx(&root, &cfg, 10000);
        assert_eq!(c.busy(60, "agent-a", c.now).0, 1);
        fs::write(root.join("quiet-slots.txt"), [0xff]).unwrap();
        assert!(cx(&root, &cfg, c.now + DRAIN_S).tick(|| Ok(None)).is_err());
        assert_eq!(c.ru(), 0);
    }

    #[test]
    fn landing_read_during_drain_retains_place() {
        let (td, root) = setup();
        let cfg = QuietConfig::default();
        let c = cx(&root, &cfg, 1_796_460_000);
        let rows = [row(c.now, 10, "agent-a"), row(c.now, 10, "agent-b")];
        put(&root, &rows);
        let path = root.join("landing-timing.tsv");
        let fail = || {
            fs::write(&path, [0xff])
                .map(|_| None)
                .map_err(|e| e.to_string())
        };
        assert!(c.tick(fail).is_err());
        let pending = rows_of(&root);
        assert!(c.tick(|| Ok(None)).is_err());
        assert_eq!(rows_of(&root), pending);
        assert!(inb(&td).is_empty());
        fs::remove_file(path).unwrap();
        c.tk();
        assert_eq!(rows_of(&root)[0].state, "granted");
    }

    #[test]
    fn audit_start_after_partial_line_blocks_grant() {
        let (td, root) = setup();
        let (cfg, t) = (QuietConfig::default(), 1_796_460_000);
        let c = cx(&root, &cfg, t);
        let path = root.join("quarry-quiet-pass.jsonl");
        let pid = std::process::id();
        for tail in [b"{\"event\":".as_slice(), b"{\"run_key\":\"\xc3"] {
            fs::write(&path, tail).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            qev(&root, "start", "live", (pid, None, t));
            let (_, v) = c.ok(10, "agent-a", t);
            assert_eq!(v["reason"], "quarry-active");
            assert!(inb(&td).is_empty());
            let data = fs::read(&path).unwrap();
            let line = data
                .strip_prefix(tail)
                .unwrap()
                .strip_prefix(b"\n")
                .unwrap();
            let event: Value = serde_json::from_slice(line).unwrap();
            assert_eq!(
                event,
                json!({"event":"start","run_key":"live","pid":pid,"ts":t})
            );
        }
    }

    #[test]
    fn queue_grant_after_partial_line_keeps_running_slot_visible() {
        let (td, root) = setup();
        let cfg = SlotConfig::default();
        let dir = root.join("boat-state/slots/queue");
        let slots = crate::slots::tests::test_slots(&cfg, &dir);
        let file = slots.open_slot(1).unwrap();
        file.lock().unwrap();
        let path = dir.join("log.jsonl");
        fs::write(&path, b"{\"event\":").unwrap();
        let ticket = mk_ticket(1, "run", "/", "build");
        slots
            .append_event("grant", &ticket, Some(1), None, None)
            .unwrap();
        let c = cx(&root, &cfg.quiet, 1_796_460_000);
        let (code, v) = c
            .execute_grant(10, "agent-a", "p1", "tier2-gate", None, || {
                slots.observe_drain()
            })
            .unwrap();
        assert_eq!(code, 1);
        assert_eq!(v["reason"], "held-slot-1");
        assert!(inb(&td).is_empty());
        let data = fs::read(&path).unwrap();
        let event: Value =
            serde_json::from_slice(data.strip_prefix(b"{\"event\":\n").unwrap()).unwrap();
        assert_eq!(event["event"], "grant");
        assert_eq!(event["run_key"], ticket.run_key());
        assert_eq!(event["slot"], 1);
    }

    #[test]
    fn linked_job_state_uses_legacy_quiet_root() {
        let (td, root) = setup();
        let cfg = SlotConfig {
            legacy_dir: Some(root.clone()),
            ..Default::default()
        };
        let alias = td.path().join("alias");
        std::os::unix::fs::symlink(root.join("boat-state"), &alias).unwrap();
        let mut slots = crate::slots::tests::test_slots(&cfg, &alias.join("slots"));
        slots.queue = slots.root.join("queue");
        let args = ws("grant 10 agent-a p1 --kind tier2-gate --now 1796460000");
        assert_eq!(run(Some(&slots), &args), Ok(0));
        assert!(inb(&td).contains("[quiet-grant:"));
    }

    #[test]
    fn split_job_queue_keeps_booking_waiting() {
        let (td, root) = setup();
        let mut cfg = SlotConfig::default();
        cfg.quiet.fleet_state_dir = Some(root.clone());
        let mut slots = crate::slots::tests::test_slots(&cfg, &root.join("state/slots"));
        slots.queue = slots.root.join("queue");
        fs::create_dir_all(&slots.queue).unwrap();
        File::create(slots.queue.join(".lock")).unwrap();
        let rows = [row(1, 10, "agent-a")];
        put(&root, &rows);
        let result = run(Some(&slots), &ws("run --once"));
        let (code, msg) = result.unwrap_err();
        assert_eq!(code, 2);
        assert!(
            msg.contains("fleet_state_dir")
                && msg.contains("state_file")
                && msg.lines().count() == 1
        );
        assert_eq!(rows_of(&root), rows);
        assert!(inb(&td).is_empty() && !root.join("quiet-until").exists());
        let mut c = cx(&root, &cfg.quiet, 1_796_460_000);
        c.slots = Some(&slots);
        assert_eq!(
            c.duty_state().unwrap()["blocked_reason"],
            "queue-lock-mismatch"
        );
    }

    #[test]
    fn grant_rechecks_queue_identity_after_drain() {
        use std::os::unix::fs::symlink;
        let (td, root) = setup();
        let cfg = SlotConfig::default();
        let mut slots = crate::slots::tests::test_slots(&cfg, &root.join("state/slots"));
        slots.queue = root.join("alias");
        symlink(root.join("boat-state/slots/queue"), &slots.queue).unwrap();
        let mut c = cx(&root, &cfg.quiet, 1_796_460_000);
        c.slots = Some(&slots);
        let result = c.execute_grant(10, "agent-a", "p1", "tier2-gate", None, || {
            fs::remove_file(&slots.queue).unwrap();
            fs::create_dir(&slots.queue).unwrap();
            File::create(slots.queue.join(".lock")).unwrap();
            Ok(None)
        });
        assert!(!slots.queue.is_symlink());
        assert!(result.unwrap_err().contains("same queue lock"));
        assert!(inb(&td).is_empty());
    }

    fn final_slot_error(scheduled: bool) {
        let (td, root) = setup();
        let cfg = SlotConfig::default();
        let mut slots = crate::slots::tests::test_slots(&cfg, &root.join("boat-state/slots"));
        slots.queue = slots.root.join("queue");
        let t = 1_796_460_000;
        let mut c = cx(&root, &cfg.quiet, t);
        c.slots = Some(&slots);
        let drain = || {
            fs::create_dir(slots.root.join("slot-1.lock")).unwrap();
            Ok(None)
        };
        if scheduled {
            put(&root, &[row(t, 10, "agent-a")]);
            c.tick(drain).unwrap();
            let report = c.state_dir().unwrap().join("duty-state.json");
            assert_eq!(read_json::<Value>(&report).unwrap().unwrap()["now"], t);
        } else {
            let result = c.execute_grant(10, "agent-a", "p1", "tier2-gate", None, drain);
            let key = grant_key(t, 10, "agent-a");
            let reason = "slot 1 lock is not a file";
            assert_eq!(result, Ok(jres(2, "unknown", &key, t + 600, reason)));
        }
        assert_eq!(read_act(&root).phase, "waiting");
        assert!(inb(&td).is_empty());
    }

    #[test]
    fn final_slot_error_returns_unknown() {
        final_slot_error(false);
    }

    #[test]
    fn final_slot_error_refreshes_report() {
        final_slot_error(true);
    }

    #[test]
    fn skipped_start_after_drain_blocks_publication() {
        use crate::slots::{Listing, tests};
        let (td, root) = setup();
        let mut cfg = SlotConfig::default();
        cfg.quiet.fleet_state_dir = Some(root.clone());
        cfg.quiet.priority_roots.push("/".into());
        let path = root.join("quarry-quiet-pass.jsonl");
        let log = private::lockfile(&path, Access::Append, false)
            .unwrap()
            .unwrap();
        log.lock().unwrap();
        let holder = crate::slots::Holder {
            slot: 1,
            granted_ns: 1,
            process_start: 1,
            pid_namespace: crate::slots::pid_namespace(42),
            nesting_token_hash: None,
            ticket: mk_ticket(1, "run", "/", "build"),
        };
        let mut slots = tests::test_slots(&cfg, &root.join("boat-state/slots"));
        slots.queue = slots.root.join("queue");
        let queue = File::open(slots.queue.join(".lock")).unwrap();
        let slot = slots.open_slot(1).unwrap();
        let scans = std::cell::Cell::new(0);
        let route = tests::Listed(|| {
            assert!(matches!(
                queue.try_lock(),
                Err(fs::TryLockError::WouldBlock)
            ));
            scans.set(scans.get() + 1);
            // The local drain snapshot is already clear. Start before publication.
            if scans.get() == 1 {
                slot.lock().unwrap();
                record_job(&tests::test_slots(&cfg, &root), "start", &holder).unwrap();
            }
            let mut listing = Listing::default();
            listing
                .fields
                .insert("boat_lease_held".into(), false.into());
            listing
        });
        slots.route = Some(&route);
        let args = ws("grant 10 agent-a p1 --kind tier2-gate --now 1796460000");
        assert_eq!(run(Some(&slots), &args), Ok(1));
        assert!(inb(&td).is_empty());
        assert_eq!(log.metadata().unwrap().len(), 0);
        slot.unlock().unwrap();
        assert_eq!(run(Some(&slots), &args), Ok(0));
        assert_eq!(scans.get(), 3); // First drain, retry drain and final scan.
        assert!(inb(&td).contains("[quiet-grant:"));
    }

    #[test]
    fn quarry_mode() {
        let (_td, root) = setup();
        let replay = || quarry_info(&root, (0, 1), 1, &live_pid);
        assert!(replay().is_ok());
        assert!(append_quarry(&root, "start", "key", (1, None, 0), None).unwrap());
        assert!(replay().is_ok());
        let path = root.join("quarry-quiet-pass.jsonl");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            replay()
                .unwrap_err()
                .contains(&format!("chmod 600 {}", path.display()))
        );
    }

    #[test]
    fn quarry_size() {
        let (_td, root) = setup();
        let name = "quarry-quiet-pass.jsonl";
        let file = File::create(root.join(name)).unwrap();
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .unwrap();
        let replay = || quarry_info(&root, (0, 1), 1, &live_pid);
        file.set_len(16_777_216).unwrap();
        assert!(replay().is_ok());
        file.set_len(16_777_217).unwrap();
        let error = replay().unwrap_err();
        for part in [name, "16777217", "move"] {
            assert!(error.contains(part), "{error}");
        }
    }

    #[test]
    fn boat_drain_matches_cleanup_lease() {
        use crate::slots::{Listing, tests};
        let (td, root) = setup();
        let cfg = SlotConfig::default();
        let c = cx(&root, &cfg.quiet, 1_796_460_000);
        let grant = |start: u64, own: bool, peer: bool| {
            let route = tests::Listed(|| {
                let cleanup = json!({"boat_slot":1,"phase":"cleanup-unknown","started":start});
                let stopped = json!({"phase":"stopped","started":2});
                let latest = if start > 2 { &cleanup } else { &stopped };
                let fields = json!({"boat_lease_held":own||peer, "boat":latest,
                    "boat_leases":[{"slot":1,"held":own},{"slot":2,"held":peer}]});
                Listing {
                    fields: serde_json::from_value(fields).unwrap(),
                    holders: (start != 0).then_some(cleanup).into_iter().collect(),
                    ..Listing::default()
                }
            });
            let mut slots = tests::test_slots(&cfg, &root);
            slots.route = Some(&route);
            let drain = || slots.observe_drain();
            let (code, v) = c
                .execute_grant(10, "agent-a", "p1", "tier2-gate", None, drain)
                .unwrap();
            (code, v["status"].clone())
        };
        assert_eq!(grant(1, true, false), (1, json!("busy")));
        let outcomes = [(1, false), (1, true), (3, true)].map(|(t, p)| grant(t, false, p));
        assert!(inb(&td).is_empty());
        assert_eq!(read_act(&root).phase, "waiting");
        assert_eq!(
            outcomes,
            std::array::from_fn::<_, 3, _>(|_| (2, json!("unknown")))
        );
        assert_eq!(grant(0, false, false).0, 0);
    }

    fn put(r: &Path, rows: &[SlotRow]) {
        save_rows(&r.join("quiet-slots.txt"), rows).unwrap();
    }
    fn inb(td: &tempfile::TempDir) -> String {
        fs::read_to_string(td.path().join("agent-a-work/INBOX.md")).unwrap()
    }

    #[test]
    fn rule_7_quarry_record_overlap_prevents_grant_and_aborts_phase2_race() {
        let ((_td, root), (td2, r2)) = (setup(), setup());
        let (cfg, t0, pid) = (QuietConfig::default(), 1_796_450_000u64, std::process::id());
        let (c, c2) = (|t| cx(&root, &cfg, t), |t| cx(&r2, &cfg, t));
        let ps = super::super::proc_start(pid).unwrap();
        let ch = |r, q, t| choose(&[r], &[], None, (false, q, 0), t).is_none();
        qev(&root, "start", "q1", (pid, ps, t0));
        assert!(ch(row(t0, 20, "agent-a"), true, t0) && ch(row(t0 + 1, 20, "agent-a"), false, t0));
        let (rc, v) = c(t0).ok(20, "agent-a", t0);
        assert!(rc == 4 && v["reason"] == "quarry-active" && c(t0).ru() == 0);
        assert!(c(t0).duty_state().unwrap()["blocked_reason"] == "quarry-active");
        qev(&root, "end", "q1", (pid, ps, t0));
        let q1 = c(t0 + 5).quarry(t0, t0 + 10).unwrap();
        assert_eq!(q1, (false, 1, 1, t0 + 1, 0));
        assert_eq!(c(t0 + 60).busy(20, "agent-a", t0 + 60).0, 1);
        qev(&root, "start", "q2", (pid, ps, t0 + 70));
        let (rc2, v2) = c(t0 + 80).ok(20, "agent-a", t0 + 60);
        assert!(rc2 == 1 && v2["reason"] == "quarry-active" && c(t0 + 80).ru() == 0);
        qev(&root, "end", "q2", (pid, ps, t0 + 90));
        put(&r2, &[row(t0, 60, "agent-a")]);
        c2(t0).tick(|| Ok(Some("held-slot-1".into()))).unwrap();
        qev(&r2, "start", "w1", (pid, ps, t0));
        c2(t0).tk();
        let r0 = &rows_of(&r2)[0];
        assert!(r0.state == "queued" && r0.start == t0 + 1 && c2(t0).ru() == 0);
        qev(&r2, "end", "w1", (pid, ps, t0));
        for step in 1..3u64 {
            let (k, t) = (format!("race{step}"), t0 + step);
            c2(t)
                .tick(|| {
                    qev(&r2, "start", &k, (pid, ps, t));
                    Ok(None)
                })
                .unwrap();
            let r0 = &rows_of(&r2)[0];
            assert!(r0.state == "queued" && r0.start == t + 1 && c2(t).ru() == 0);
            qev(&r2, "end", &k, (pid, ps, t));
        }
        assert!(!inb(&td2).contains("granted"));
        c2(t0 + 3).tk();
        let r2s = c2(t0 + 3603).duty_state().unwrap()["rolling_2h_quiet_s"].as_u64();
        assert!(rows_of(&r2)[0].state == "granted" && r2s.is_some_and(|s| s <= CAP_S));
        let qlog = r2.join("quarry-quiet-pass.jsonl");
        fs::set_permissions(&qlog, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(append_quarry(&r2, "start", "bad", (pid, ps, t0), None).is_err());
        fs::remove_file(&qlog).unwrap();
        std::os::unix::fs::symlink(r2.join("quiet-slots.txt"), &qlog).unwrap();
        assert!(append_quarry(&r2, "start", "bad", (pid, ps, t0), None).is_err());
    }

    #[test]
    fn rule_7_busy_quarry_rebooks_past_half_and_preserves_quiet_slot() {
        let ((td, root), (_td2, r2)) = (setup(), setup());
        let (cfg, t0) = (QuietConfig::default(), 1_796_460_000u64);
        let (c, c2) = (|t| cx(&root, &cfg, t), |t| cx(&r2, &cfg, t));
        let ph = |r: &Path| (read_act(r).phase, rows_of(r).len());
        let mut r0 = row(t0, 20, "agent-a");
        r0.priority = "P0".into();
        put(&root, &[r0]);
        c(t0).tk();
        qspan(&root, "q50", t0 + 100, t0 + 700);
        c(t0 + 700).tk();
        assert_eq!(ph(&root), ("issued".into(), 1));
        qspan(&root, "q51", t0 + 700, t0 + 701);
        c(t0 + 701).tk();
        let (rs, ok) = (rows_of(&root), inb(&td).contains("[quiet-ended:"));
        assert!(read_act(&root).phase == "ended" && c(t0 + 701).ru() == 0 && rs.len() == 2);
        assert!(rs[1].state == "queued" && rs[1].start == t0 + 701 && rs[1].minutes == 20);
        assert!(rs[1].priority == "P0" && rs[1].kind == "tier2-gate" && ok);
        c(t0 + 731).tk();
        c(t0 + 2501).tk();
        assert!(rows_of(&root).len() == 2 && rows_of(&root)[1].state == "granted");
        put(&r2, &[row(t0, 20, "agent-a")]);
        c2(t0).tk();
        qspan(&r2, "qfin", t0 + 580, t0 + 1200);
        c2(t0 + 1170).tk();
        assert_eq!(ph(&r2), ("issued".into(), 1));
        c2(t0 + 1200).tk();
        assert_eq!(ph(&r2), ("ended".into(), 2));
        c2(t0 + 1230).tk();
        assert_eq!(rows_of(&r2).len(), 2);
    }

    #[test]
    fn rule_7_day_replay_zero_quarry_overlap_and_busy_rebook_and_cli() {
        let (_td, root) = setup();
        let (cfg, t0) = (QuietConfig::default(), 1_796_470_020u64);
        fs::write(root.join("priority-roots"), "/work/quarry\n").unwrap();
        let mut sc = SlotConfig::default();
        sc.quiet.fleet_state_dir = Some(root.clone());
        let q = [(300u64, 1140u64), (2700, 3000), (5400, 6000)];
        let init = [row(t0, 20, "agent-a"), row(t0 + 2800, 20, "agent-b")];
        put(&root, &init);
        let qt = mk_ticket(1, "run", "/work/quarry/app", "cargo test");
        let ap = root.join("heavy-read-state/quiet/active.json");
        let (mut ids, hit) = (HashSet::new(), |s, e, t| t >= t0 + s && t < t0 + e);
        for t in (t0..=t0 + 10_800).step_by(60) {
            for (i, &(qs, qe)) in q.iter().enumerate() {
                if t == t0 + qs || t == t0 + qe {
                    let e = if t == t0 + qs { "start" } else { "end" };
                    qev(&root, e, &format!("d{i}"), ((i + 10) as u32, None, t));
                }
            }
            let al = |p: u32, _: Option<u64>| hit(q[p as usize - 10].0, q[p as usize - 10].1, t);
            let mut ctx = cx(&root, &cfg, t);
            ctx.alive = &al;
            ctx.tk();
            let pol = super::super::legacy::policy(&sc, Path::new("/proc")).unwrap();
            let rk = super::super::rank([&qt], &pol, t * super::super::SECOND);
            assert!(!rk[0].slots.is_empty());
            if let Ok(Some(a)) = read_json::<GrantRecord>(&ap) {
                let busy = q.iter().any(|&(s, e)| hit(s, e, t));
                assert!(a.phase != "issued" || !ids.insert(a.id) || !busy);
            }
        }
        let rs = rows_of(&root);
        assert!(rs.len() >= 3 && rs.iter().filter(|r| r.state == "granted").count() >= 3);
        let c_end = cx(&root, &cfg, t0 + 10_800);
        let m = merge_spans(&c_end.spans_and_active(None).unwrap().0);
        for t in (t0..=t0 + 10_800).step_by(60) {
            assert!(overlap(&m, t - WINDOW_S, t) <= CAP_S);
        }
        let (rd, pid) = (root.display(), std::process::id());
        let go = |s: &str| run(None, &ws(s));
        let kw = format!("--dir {rd} --run-key k9 --pid {pid} --cwd /work/quarry/x");
        assert_eq!(go(&format!("record-start {kw} --now 500")).unwrap(), 0);
        assert_eq!(go(&format!("record-end {kw} --now 520")).unwrap(), 0);
        let ov = |a, b, f| go(&format!("quarry-overlap {a} {b} --dir {rd} {f}"));
        assert!(ov(500, 600, "--now 600 --json") == Ok(1) && ov(600, 700, "--now 700") == Ok(0));
        assert_eq!(ov(700, 600, "").unwrap_err().0, 2);
    }

    #[test]
    fn rule_7_pre_grant_quarry_in_now_min_has_zero_overlap_or_rebook() {
        let ((_td, root), (_td2, r2)) = (setup(), setup());
        let (cfg, t0) = (QuietConfig::default(), 1_796_460_000u64);
        let (c, c2) = (|t| cx(&root, &cfg, t), |t| cx(&r2, &cfg, t));
        qspan(&root, "qpre", t0, t0 + 40);
        qspan(&r2, "qpre2", t0, t0 + 40);
        put(&root, &[row(t0, 1, "agent-a")]);
        c(t0 + 45).tk();
        let a = read_act(&root);
        assert!(a.phase == "issued" && a.start == t0 + 45 && a.end == t0 + 105);
        assert_eq!(c(t0 + 45).quarry(a.start, a.end).unwrap().1, 0);
        c(t0 + 50).tk();
        assert!(read_act(&root).phase == "issued" && rows_of(&root).len() == 1);
        let r41 = [row(t0 + 41, 1, "a")];
        let ch = choose(&r41, &[], None, (false, false, t0 + 40), t0 + 45);
        assert!(ch == Some((0, t0 + 41)) && c2(t0 + 45).ok(1, "agent-a", t0).0 == 0);
        c2(t0 + 50).tk();
        assert!(read_act(&r2).phase == "issued" && rows_of(&r2).is_empty());
    }

    #[test]
    fn rule_7_dead_unclosed_quarry_retains_contamination_without_blocking_future_grants() {
        let (_td, root) = setup();
        let (cfg, t0, pid) = (QuietConfig::default(), 1_796_461_000u64, std::process::id());
        let ps = super::super::proc_start(pid).unwrap();
        let c = |t| cx(&root, &cfg, t);
        put(&root, &[row(t0, 20, "agent-a")]);
        c(t0).tk();
        qev(&root, "start", "killed", (pid, ps.map(|x| x + 1), t0 + 100));
        let (e, d, n) = (t0 + 1200, root.display(), t0 + 150);
        assert_eq!(c(n).quarry(t0, e).unwrap(), (false, 1, 1, t0 + 101, 1));
        let cmd = format!("quarry-overlap {t0} {e} --dir {d} --now {n} --json");
        assert_eq!(run(None, &ws(&cmd)).unwrap(), 1);
        c(n).tk();
        assert!(read_act(&root).phase == "ended" && rows_of(&root).len() == 2);
        c(t0 + 2000).tk();
        assert_eq!(rows_of(&root)[1].state, "granted");
    }

    #[test]
    fn rule_7_rebook_interruption_recovers_without_loss_or_duplication() {
        let ((_td, root), (_td2, r2)) = (setup(), setup());
        let (cfg, t0) = (QuietConfig::default(), 1_796_462_000u64);
        let (c, c2) = (|t| cx(&root, &cfg, t), |t| cx(&r2, &cfg, t));
        for r in [&root, &r2] {
            put(r, &[row(t0, 20, "agent-a")]);
            cx(r, &cfg, t0).tk();
            qspan(r, "qb", t0 + 100, t0 + 701);
        }
        let (st, act) = (root.join("heavy-read-state/quiet"), read_act(&root));
        let (mut rs, bad) = (rows_of(&root), root.join("quiet-slots.txt/x"));
        let e = c(t0 + 701).rebook_busy((&st, &bad), Some(&act), &mut rs);
        let (a1, n) = (read_act(&root), rows_of(&root).len());
        assert!(e.is_err() && n == 1 && a1.phase == "issued" && a1.rebook_start == Some(t0 + 701));
        let (rc, v) = c(t0 + 3100).ok(20, "agent-b", t0 + 3100);
        assert!(rc == 4 && v["reason"] == "rebook-pending" && read_act(&root).id == act.id);
        c(t0 + 3130).tk();
        c(t0 + 3160).tk();
        let (gp, rs) = (st.join("grants").join(&act.id), rows_of(&root));
        let g1: GrantRecord = read_json(&gp).unwrap().unwrap();
        assert!(g1.phase == "ended" && g1.rebook_start.is_none() && rs.len() == 2);
        assert!(rs[1].agent == "agent-a" && rs[1].state == "granted");
        let (mut a2, g2) = (read_act(&r2), r2.join("heavy-read-state/quiet"));
        a2.rebook_start = Some(t0 + 701);
        save_json(&g2.join("grants").join(&a2.id), &a2).unwrap();
        save_json(&g2.join("active.json"), &a2).unwrap();
        let rs2 = [rows_of(&r2)[0].clone(), row(t0 + 701, 20, "agent-a")];
        put(&r2, &rs2);
        c2(t0 + 731).tk();
        let (a2, r2u) = (read_act(&r2), c2(t0 + 731).ru());
        assert!(a2.phase == "ended" && r2u == 0 && rows_of(&r2).len() == 2);
    }

    #[test]
    fn unreadable_quarry_releases_orphan_fence() {
        let (_td, root) = setup();
        let (cfg, t) = (QuietConfig::default(), 1_796_460_000);
        assert_eq!(cx(&root, &cfg, t - 7200).ok(10, "agent-b", t - 7200).0, 0);
        let c = cx(&root, &cfg, t);
        put(&root, &[row(t, 20, "agent-a")]);
        stop_after_fence(&root, || c.tk());
        assert_eq!(c.ru(), t + 1200);
        fs::create_dir(root.join(AUDIT)).unwrap();
        assert!(c.tick(|| Ok(None)).is_err());
        assert_eq!(c.ru(), t - 6600);
    }

    #[test]
    fn direct_grant_after_interrupted_placement() {
        let (cfg, t) = (QuietConfig::default(), 1_796_460_000);
        let results = [10, 30].map(|minutes| {
            let (td, root) = setup();
            let c = cx(&root, &cfg, t);
            put(&root, &[row(t, 20, "agent-a")]);
            stop_after_fence(&root, || c.tk());
            let st = c.state_dir().unwrap();
            let a = &rows_of(&root)[0];
            assert_eq!((a.state.as_str(), c.ru()), ("pending", t + 1200));
            assert!(c.find_grant(&st, a).unwrap().is_none());
            assert_eq!(c.ok(minutes, "agent-b", t).0, 0);
            c.tk();
            assert_eq!(rows_of(&root)[0].state, "queued");
            assert!(inb(&td).is_empty());
            let held = c.ru();
            c.end_grant("agent-b", None).unwrap();
            (held, c.ru())
        });
        assert_eq!(results, [(t + 600, 0), (t + 1800, 0)]);
    }

    fn stop_after_fence(root: &Path, op: impl FnOnce()) {
        stop_after(root, "fence", op);
    }

    fn stop_after<T: std::fmt::Debug>(dir: &Path, what: &str, op: impl FnOnce() -> T) {
        fs::write(dir.join(format!("stop-after-{what}")), "").unwrap();
        let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(op)).unwrap_err();
        let message = *err.downcast_ref::<&str>().unwrap();
        assert_eq!(message, format!("{what} written"));
    }

    #[test]
    fn split_hold_writes_recover_once() {
        let (cfg, t) = (QuietConfig::default(), 1_796_460_000);
        let results = ["release", "manual", "covered", "direct", "later"].map(|case| {
            let (_td, root) = setup();
            let c = cx(&root, &cfg, t);
            let st = c.state_dir().unwrap();
            let hp = st.join("hold.json");
            let read = || read_json::<HoldRecord>(&hp).unwrap().unwrap();
            let (e, l) = (t + 600, t + 1200);
            let mut manual = None;
            match case {
                "release" => {
                    assert_eq!(c.ok(10, "agent-a", t).0, 0);
                    stop_after(&st, "hold", || c.end_grant("agent-a", None).unwrap());
                }
                "manual" => {
                    c.extend_hold(e, &"a".repeat(33000)).unwrap();
                    assert!(c.extend_hold(l, &"b".repeat(33000)).is_err());
                    stop_after(&st, "hold", || c.extend_hold(l, "longer").unwrap());
                }
                "covered" => {
                    manual = Some(c.extend_hold(l, "manual").unwrap());
                    put(&root, &[row(t, 10, "agent-a")]);
                    stop_after(&st, "hold", || c.tk());
                    add_land(&root, "blocked", t);
                }
                _ => {
                    stop_after_fence(&root, || drop(c.ok(10, "agent-a", t)));
                    if case == "later" {
                        let mut later = read();
                        later.token = "later".into();
                        save_json(&hp, &later).unwrap();
                    }
                }
            }
            cx(&root, &cfg, t).tk();
            cx(&root, &cfg, t).tk();
            if let Some(h) = manual {
                assert_eq!(rows_of(&root).len(), 1);
                assert_eq!((c.ru(), read().token), (l, h.token.clone()));
                c.restore_hold(&h).unwrap();
            }
            c.ru()
        });
        assert_eq!(results, [0, t + 1200, 0, 0, t + 600]);
    }

    #[test]
    fn quiet_recovery_boundaries() {
        let ok = ["journal", "end", "long", "invalid"].map(|case| {
            let (td, root) = setup();
            let mut sc = SlotConfig::default();
            sc.quiet.fleet_state_dir = Some(root.clone());
            let c = cx(&root, &sc.quiet, 1_796_460_000);
            let st = c.state_dir().unwrap();
            match case {
                "journal" => {
                    put(&root, &[row(c.now, 10, "agent-a")]);
                    c.tk();
                    fs::remove_file(st.join("grants").join(read_act(&root).id)).unwrap();
                    c.tk();
                    c.ru() == c.now + 600
                }
                "end" => {
                    assert_eq!(c.ok(10, "agent-a", c.now).0, 0);
                    stop_after(&st, "hold", || c.end_grant("agent-a", None).unwrap());
                    c.ok(10, "agent-a", c.now).1["status"] == "ended"
                        && read_act(&root).phase == "ended"
                }
                "long" => {
                    c.extend_hold(c.now + 1200, &"a".repeat(33000)).unwrap();
                    put(&root, &[row(c.now, 10, "agent-a")]);
                    c.tick(|| Ok(None)).is_ok() && rows_of(&root)[0].state == "granted"
                }
                _ => {
                    let queue = root.join("boat-state/slots/queue");
                    let slots = crate::slots::tests::test_slots(&sc, &queue);
                    stop_after_fence(&root, || drop(c.ok(10, "agent-a", c.now)));
                    let before = snapshot(td.path());
                    let args = ws("hold invalid manual --now 1796460000");
                    run(Some(&slots), &args).is_err() && snapshot(td.path()) == before
                }
            }
        });
        assert_eq!(ok, [true; 4]);
    }

    #[test]
    fn manual_hold_does_not_require_waiting_journal_repair() {
        let (_td, root) = setup();
        let mut sc = SlotConfig::default();
        sc.quiet.fleet_state_dir = Some(root.clone());
        let slots = crate::slots::tests::test_slots(&sc, &root.join("boat-state/slots/queue"));
        let c = cx(&root, &sc.quiet, 1_796_460_000);
        assert_eq!(c.busy(10, "agent-a", c.now).0, 1);
        let dir = c.state_dir().unwrap().join("grants");
        let journal = dir.join(read_act(&root).id);
        fs::remove_file(&journal).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        let args = ws(&format!("hold {} manual --now {}", c.now + 1200, c.now));
        let result = run(Some(&slots), &args);
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(result, Ok(0));
        assert_eq!(c.ru(), c.now + 1200);
        assert!(!journal.exists());
        assert_eq!(c.ok(10, "agent-a", c.now).0, 0);
        assert!(c.end_grant("agent-a", None).unwrap());
        assert_eq!(c.ru(), c.now + 1200);
    }

    #[test]
    fn retry_waiting_without_journal_releases_fence() {
        let (_td, root) = setup();
        let cfg = QuietConfig::default();
        let c = cx(&root, &cfg, 1_796_460_000);
        let st = c.state_dir().unwrap();
        assert_eq!(c.busy(10, "agent-a", c.now).0, 1);
        fs::remove_file(st.join("grants").join(read_act(&root).id)).unwrap();
        assert_eq!(c.ok(10, "agent-a", c.now).0, 0);
        assert!(c.end_grant("agent-a", None).unwrap());
        assert_eq!(c.ru(), 0);
    }

    #[test]
    fn missing_waiting_journal_does_not_extend_next_grant() {
        let (cfg, t) = (QuietConfig::default(), 1_796_460_000);
        let results = [false, true].map(|direct| {
            let (_td, root) = setup();
            let at = |now| cx(&root, &cfg, now);
            let c = at(t);
            put(&root, &[row(t, 10, "agent-a")]);
            c.tick(|| Ok(Some("busy".into()))).unwrap();
            let waiting = read_act(&root);
            assert_eq!((waiting.phase.as_str(), c.ru()), ("waiting", t + 600));
            fs::remove_file(c.state_dir().unwrap().join("grants").join(waiting.id)).unwrap();
            let (agent, deadline) = if direct {
                let grant = c.execute_grant(5, "agent-b", "p2", "tier2-gate", None, || Ok(None));
                assert_eq!(grant.unwrap().0, 0);
                ("agent-b", c.ru())
            } else {
                c.tk();
                assert_eq!(rows_of(&root)[0].state, "queued");
                let released = c.ru();
                at(t + 60).tk();
                assert_eq!(c.ru(), t + 660);
                ("agent-a", released)
            };
            assert!(at(t + 120).end_grant(agent, None).unwrap());
            assert_eq!(rows_of(&root).len(), 1);
            (deadline, c.ru())
        });
        assert_eq!(results, [(0, 0), (t + 300, 0)]);
    }

    #[test]
    fn interrupted_end_tick_notifies_and_wakes_once() {
        let (td, root) = setup();
        let marker = root.join("wakes");
        let mut wake = ws("sh -c");
        wake.extend(["echo {pane} >> \"$0\"".into(), marker.display().to_string()]);
        let cfg = QuietConfig {
            wake_command: Some(wake),
            ..Default::default()
        };
        let c = cx(&root, &cfg, 1_796_460_000);
        assert_eq!(c.ok(10, "agent-a", c.now).0, 0);
        let end = || c.end_grant("agent-a", Some("p2")).unwrap();
        stop_after(&root, "fence", end);
        c.tk();
        assert!(!end());
        assert_eq!(inb(&td).matches("[quiet-ended:").count(), 1);
        assert_eq!(fs::read(marker).unwrap(), b"p1\n");
        assert_eq!(c.ru(), 0);
    }

    #[test]
    fn interrupted_end_retry_notifies_and_wakes_once() {
        let (td, root) = setup();
        let marker = root.join("wakes");
        let mut wake = ws("sh -c");
        wake.extend(["echo {pane} >> \"$0\"".into(), marker.display().to_string()]);
        let cfg = QuietConfig {
            wake_command: Some(wake),
            ..Default::default()
        };
        let c = cx(&root, &cfg, 1_796_460_000);
        assert_eq!(c.ok(10, "agent-a", c.now).0, 0);
        let end = || c.end_grant("agent-a", Some("p2")).unwrap();
        stop_after(&c.state_dir().unwrap(), "hold", end);
        let results = (end(), end());
        assert_eq!(inb(&td).matches("[quiet-ended:").count(), 1);
        assert_eq!(fs::read(marker).unwrap(), b"p2\n");
        assert_eq!(results, (true, false));
        assert_eq!(c.ru(), 0);
    }

    #[test]
    fn interrupted_direct_undo() {
        let (_td, root) = setup();
        let cfg = QuietConfig::default();
        let open = || cx(&root, &cfg, 1_796_460_000);
        stop_after_fence(&root, || drop(open().ok(10, "agent-a", open().now)));
        stop_after_fence(&root, || open().tk());
        open().tk();
        assert_eq!(open().ru(), 0);
        let hp = open().state_dir().unwrap().join("hold.json");
        let h: HoldRecord = read_json(&hp).unwrap().unwrap();
        assert_eq!(h.owner, "released");
    }

    #[test]
    fn interrupted_replacement_keeps_booking() {
        check_interrupted_replacement(false);
    }

    #[test]
    fn manual_hold_after_interrupted_replacement_keeps_booking() {
        check_interrupted_replacement(true);
    }

    fn check_interrupted_replacement(manual: bool) {
        let (td, root) = setup();
        let (cfg, t) = (QuietConfig::default(), 1_796_460_000);
        let c = cx(&root, &cfg, t);
        put(&root, &[row(t, 20, "agent-a")]);
        c.tick(|| Ok(Some("busy".into()))).unwrap();
        stop_after_fence(&root, || {
            c.ok(10, "agent-b", t);
        });
        let st = c.state_dir().unwrap();
        let (_, a) = c.find_grant(&st, &rows_of(&root)[0]).unwrap().unwrap();
        assert_eq!((a.phase.as_str(), c.ru()), ("waiting", 0));
        let deadline = if manual {
            let mut sc = SlotConfig::default();
            sc.quiet.fleet_state_dir = Some(root.clone());
            let slots = crate::slots::tests::test_slots(&sc, &root.join("boat-state/slots/queue"));
            let args = ws(&format!("hold {} manual --now {t}", t + 300));
            assert_eq!(run(Some(&slots), &args), Ok(0));
            t + 300
        } else {
            0
        };
        c.tk();
        assert_eq!(
            (rows_of(&root)[0].state.as_str(), c.ru()),
            ("queued", deadline)
        );
        assert!(inb(&td).is_empty());
        assert_eq!(
            fs::read(td.path().join("agent-b-work/INBOX.md"))
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn interrupted_booking_transitions() {
        let (cfg, t) = (QuietConfig::default(), 1_796_460_000);
        let mut failed: Vec<&str> = Vec::new();
        let mut check = |name, ok: bool| failed.extend((!ok).then_some(name));
        let (_td, root) = setup();
        let c = cx(&root, &cfg, t);
        put(&root, &[row(t, 1, "agent-a")]);
        c.tick(|| Ok(Some("busy".into()))).unwrap();
        let st = c.state_dir().unwrap();
        let dir = st.join("grants");
        fs::rename(dir.join(read_act(&root).id), dir.join(".temp")).unwrap();
        fs::remove_file(st.join("active.json")).unwrap();
        check("F6 span", c.spans_and_active(None).unwrap().0.is_empty());
        let pending = &rows_of(&root)[0];
        check("F6 find", c.find_grant(&st, pending).unwrap().is_none());
        fs::remove_file(dir.join(".temp")).unwrap();
        cx(&root, &cfg, t + 70).tk();
        check("F2", c.ru() == 0 && rows_of(&root)[0].state == "queued");
        cx(&root, &cfg, t + 120).tk();
        check("F2 length", c.ru() == t + 180);

        for case in ["F3 tick", "F3 drain", "F5 tick", "F5 drain", "covered"] {
            let (_td, root) = setup();
            let c = cx(&root, &cfg, t);
            put(&root, &[row(t, 20, "agent-a"), row(t, 10, "agent-b")]);
            if case == "covered" {
                c.extend_hold(t + 3000, "other").unwrap();
            }
            let interrupt = || {
                if case.starts_with("F3") {
                    assert_eq!(c.ok(10, "agent-b", t).0, 0);
                } else {
                    let until = if case == "covered" {
                        t + 2000
                    } else {
                        add_land(&root, "race", t);
                        qspan(&root, "race", t, t + 1);
                        0
                    };
                    fs::write(root.join("quiet-until"), until.to_string()).unwrap();
                }
                Ok(None)
            };
            if case.ends_with("tick") {
                c.tick(|| Ok(Some("busy".into()))).unwrap();
                interrupt().unwrap();
                c.tk();
            } else {
                c.tick(interrupt).unwrap();
            }
            let state = &rows_of(&root)[0].state;
            if case.starts_with("F5") {
                check(case, state == "expired" && c.ru() == 0);
                fs::remove_file(root.join("landing-timing.tsv")).unwrap();
                cx(&root, &cfg, t + 60).tk();
                check("next", rows_of(&root)[1].state == "granted");
            } else {
                let expected = if case == "covered" {
                    "granted"
                } else {
                    "queued"
                };
                check(case, state == expected);
            }
        }
        for case in ["direct", "reconcile"] {
            let (_td, root) = setup();
            let c = cx(&root, &cfg, t);
            put(&root, &[row(t, 20, "agent-a")]);
            c.tick(|| Ok(Some("busy".into()))).unwrap();
            fs::write(root.join("quiet-until"), "0").unwrap();
            if case == "direct" {
                assert_eq!(c.ok(10, "agent-b", t).0, 0);
            } else {
                let st = c.state_dir().unwrap();
                let b = mk_grant("other", "issued", "agent-b", t, t + 600);
                save_json(&st.join("grants/other"), &b).unwrap();
                save_json(&st.join("active.json"), &b).unwrap();
            }
            c.tk();
            check(case, rows_of(&root)[0].state == "expired");
        }
        let (td, root) = setup();
        let st = cx(&root, &cfg, t).state_dir().unwrap();
        let marker = root.join("wakes");
        let path = marker.display().to_string();
        let mut sc = SlotConfig::default();
        sc.quiet.fleet_state_dir = Some(root.clone());
        let mut wake = ws("sh -c");
        wake.extend(["echo x >> \"$0\"".into(), path]);
        sc.quiet.wake_command = Some(wake);
        let slots = super::super::tests::test_slots(&sc, &root.join("boat-state/slots/queue"));
        let args = ws("grant 10 agent-a p1 --kind tier2-gate --now 1796470000");
        let fail = st.join("fail-issued");
        fs::write(&fail, "").unwrap();
        let issued = run(Some(&slots), &args);
        fs::remove_file(fail).unwrap();
        check("F7 mirror", issued == Ok(0));
        run(Some(&slots), &args).unwrap();
        check("F7 wake", fs::read(&marker).unwrap_or_default() == b"x\n");
        let a = read_act(&root);
        set_phase(&root, &a.id, "publishing");
        let inbox = td.path().join("agent-a-work/INBOX.md");
        fs::rename(&inbox, &marker).unwrap();
        let c = cx(&root, &cfg, a.start);
        let end = ws("end agent-a --now 1796470000");
        check("F1", matches!(run(Some(&slots), &end), Err((2, _))));
        let (code, j) = c.ok(10, "agent-a", a.start);
        check("F4", code == 1 && j["reason"] == "publishing");
        let mut pending = row(a.start, 10, "agent-a");
        pending.state = "pending".into();
        put(&root, std::slice::from_ref(&pending));
        set_phase(&root, &a.id, "waiting");
        // A direct retry starts publishing between the tick's two admission locks.
        qev(&root, "start", "old", (1, None, t));
        let publish = |_, _| {
            let lock = File::open(root.join("boat-state/slots/queue/.lock")).unwrap();
            if lock.try_lock().is_ok() {
                set_phase(&root, &a.id, "publishing");
            }
            false
        };
        let mut race = c;
        race.alive = &publish;
        race.tk();
        fs::remove_file(root.join("quarry-quiet-pass.jsonl")).unwrap();
        check("pending", rows_of(&root) == [pending]);
        fs::rename(&marker, &inbox).unwrap();
        c.tk();
        check("granted", rows_of(&root)[0].state == "granted");
        check("F4 once", c.ok(10, "agent-a", a.start).1["new"] == false);
        check("notice", inb(&td).matches("[quiet-grant:").count() == 1);
        fs::write(st.join("fail-ended"), "").unwrap();
        check("F1 end", run(Some(&slots), &end) == Ok(0) && c.ru() == 0);
        check("end wake", marker.exists());
        check("end notice", inb(&td).contains("[quiet-ended:"));
        assert!(failed.is_empty(), "{failed:?}");
    }

    #[test]
    fn hanging_wake_allows_a_booking_and_stops_with_its_child() {
        let (_td, root) = setup();
        let (ready, gate) = (root.join("ready"), root.join("gate"));
        let mut fifo = Command::new("mkfifo");
        assert!(fifo.args([&ready, &gate]).status().unwrap().success());
        let mut rw = OpenOptions::new();
        let release = rw.read(true).write(true).open(&gate).unwrap();
        let cfg = QuietConfig {
            wake_command: Some(vec![
                "sh".into(),
                "-c".into(),
                r#"exec 4<"$2"; (printf x; cat <&4) >"$1" & wait"#.into(),
                "wake".into(),
                ready.display().to_string(),
                gate.display().to_string(),
            ]),
            ..Default::default()
        };
        let t = 1_796_460_000;
        put(&root, &[row(t, 20, "agent-a")]);
        std::thread::scope(|s| {
            use std::time::Instant;
            rw.write(false).custom_flags(libc::O_NONBLOCK);
            let f = rw.open(ready).unwrap();
            let signal = |expected, seconds| {
                let start = Instant::now();
                while start.elapsed() < Duration::from_secs(seconds) {
                    match (&f).read(&mut [0]) {
                        Ok(n) if n == expected => return true,
                        Ok(0) => (),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                        _ => return false,
                    }
                    std::thread::park_timeout(Duration::from_millis(10));
                }
                false
            };
            // The child clock is private. Allow more than the full readiness guard.
            s.spawn(|| {
                let mut c = cx(&root, &cfg, t);
                c.wake_limit = Duration::from_secs(15);
                c.tk();
            });
            let started = signal(1, 10);
            let lock = File::open(root.join("quiet-slots.lock")).unwrap();
            if !started || lock.try_lock().is_err() {
                drop(release);
                panic!("no wake signal or booking lock held");
            }
            let read = (&f).read(&mut [0]);
            let live = read.is_err_and(|e| e.kind() == io::ErrorKind::WouldBlock);
            let mut rows = rows_of(&root);
            rows.push(row(t, 10, "agent-b"));
            put(&root, &rows);
            drop(lock);
            let eof = signal(0, 25);
            drop(release);
            assert!(live && eof);
        });
        let rows = rows_of(&root);
        assert_eq!((rows.len(), rows[0].state.as_str()), (2, "granted"));
        assert_eq!(rows[1].agent, "agent-b");
    }

    #[test]
    fn landing_during_drain_requeues_for_a_full_window() {
        let (cfg, t) = (QuietConfig::default(), 1_796_460_000);
        for prior in [false, true] {
            let (td, root) = setup();
            let c = |now| cx(&root, &cfg, now);
            let mut first = row(t, 30, "agent-a");
            first.priority = "P0".into();
            let second = row(t, 10, "agent-b");
            put(&root, &[first.clone(), second.clone()]);
            if prior {
                c(t).tick(|| Ok(Some("busy".into()))).unwrap();
                add_land(&root, "later", t + 60);
                c(t + 60).tk();
            } else {
                c(t).tick(|| {
                    add_land(&root, "during", t);
                    Ok(None)
                })
                .unwrap();
            }
            first.start += if prior { 61 } else { 1 };
            assert_eq!(rows_of(&root), [first, second]);
            assert_eq!(c(t).ru(), 0);
            assert_eq!(read_act(&root).phase, "abandoned");
            let mut pending = rows_of(&root);
            pending[0].start = t;
            pending[0].state = "pending".into();
            put(&root, &pending);
            c(t + 1200).tk();
            assert_eq!(rows_of(&root)[0].state, "queued");
            fs::remove_file(root.join("landing-timing.tsv")).unwrap();
            let start = t + if prior { 1860 } else { 1260 };
            c(start).tk();
            assert_eq!(rows_of(&root)[0].state, "granted");
            assert_eq!(c(t).ru(), start + 1800);
            assert_eq!(inb(&td).matches("[quiet-grant:").count(), 1);
        }
    }

    #[test]
    fn waiting_journal_precedes_active_write() {
        let (_td, root) = setup();
        let (cfg, t) = (QuietConfig::default(), 1_796_460_000);
        let c = cx(&root, &cfg, t);
        put(&root, &[row(t, 30, "agent-a")]);
        c.tick(|| Ok(Some("busy".into()))).unwrap();
        let st = c.state_dir().unwrap();
        let old = mk_grant("old", "issued", "agent-b", t - 3600, t - 3000);
        save_json(&st.join("grants/old"), &old).unwrap();
        save_json(&st.join("active.json"), &old).unwrap();
        c.tk();
        assert_eq!(rows_of(&root)[0].state, "granted");
        assert_eq!(read_act(&root).agent, "agent-a");
        assert_eq!(c.ru(), t + 1800);
    }

    #[test]
    fn overdue_orphans_do_not_charge_the_downtime() {
        let (_td, root) = setup();
        let (cfg, t) = (QuietConfig::default(), 1_796_460_000);
        let c = cx(&root, &cfg, t + 28800);
        let dir = c.state_dir().unwrap().join("grants");
        for id in ["one", "two"] {
            let mut g = mk_grant(id, "waiting", "agent-a", t, t + 1200);
            g.hold_start = Some(t);
            save_json(&dir.join(id), &g).unwrap();
        }
        c.tk();
        for id in ["one", "two"] {
            let g: GrantRecord = read_json(&dir.join(id)).unwrap().unwrap();
            assert_eq!((g.phase.as_str(), g.hold_end), ("expired", Some(g.end)));
        }
        assert_eq!(c.duty_state().unwrap()["open_gap_until"], t + 3000);
    }

    #[test]
    fn terminal_journal_wins_over_stale_active() {
        let (cfg, t) = (QuietConfig::default(), 1_796_460_000);
        for phase in ["issued", "publishing"] {
            let (td, root) = setup();
            let c = |now| cx(&root, &cfg, now);
            assert_eq!(c(t).ok(30, "agent-a", t).0, 0);
            let mut stale = read_act(&root);
            stale.phase = phase.into();
            assert!(c(t + 60).end_grant("agent-a", None).unwrap());
            let st = c(t).state_dir().unwrap();
            save_json(&st.join("active.json"), &stale).unwrap();
            c(t + 90).tk();
            let a = read_act(&root);
            assert_eq!((a.phase.as_str(), a.end), ("ended", t + 60));
            assert!(!c(t + 90).end_grant("agent-a", None).unwrap());
            assert_eq!(inb(&td).matches("[quiet-ended:").count(), 1);
        }
    }

    fn booked_pair(root: &Path, t: u64) {
        let mut a = row(t - 60, 30, "agent-a");
        a.state = "booked".into();
        let mut b = row(t, 30, "agent-b");
        b.priority = "P0".into();
        put(root, &[a, b]);
    }

    #[test]
    fn booked_read_retry() {
        for returns in [true, false] {
            let (td, root) = setup();
            let (cfg, t) = (QuietConfig::default(), 1_796_460_000);
            let c = |now| cx(&root, &cfg, now);
            booked_pair(&root, t);
            let inbox = td.path().join("agent-a-work/INBOX.md");
            fs::remove_file(&inbox).unwrap();
            c(t).tk();
            assert_eq!(rows_of(&root)[0].state, "pending");
            assert_eq!(read_act(&root).phase, "waiting");
            if returns {
                fs::write(inbox, "").unwrap();
                c(t + 1).tk();
                assert_eq!(rows_of(&root)[0].state, "granted");
                assert_eq!(rows_of(&root)[1].state, "queued");
                assert_eq!(inb(&td).matches("[quiet-grant:").count(), 1);
            } else {
                c(t + DRAIN_S - 1).tk();
                assert_eq!(read_act(&root).phase, "waiting");
                c(t + DRAIN_S).tk();
                assert_eq!(rows_of(&root)[0].state, "expired");
                assert!(read_act(&root).notice.unwrap().contains("inbox-open"));
                assert_eq!(c(t + DRAIN_S).ru(), 0);
                c(t + DRAIN_S + OPEN_GAP_S).tk();
                assert_eq!(rows_of(&root)[1].state, "granted");
            }
        }
    }

    #[test]
    fn restored_booking_ignores_finished_attempt() {
        let counts = ["expired", "ended", "issued"].map(|phase| {
            let (td, root) = setup();
            let (cfg, t) = (QuietConfig::default(), 1_796_460_000);
            let c = |now| cx(&root, &cfg, now);
            booked_pair(&root, t);
            let original = rows_of(&root);
            if phase == "issued" {
                c(t).tk();
            } else {
                c(t).tick(|| Ok(Some("busy".into()))).unwrap();
                if phase == "ended" {
                    c(t + 1).end_grant("agent-a", None).unwrap();
                }
                c(t + DRAIN_S).tk();
            }
            assert_eq!(read_act(&root).phase, phase);
            put(&root, &original);
            c(t + 10800).tk();
            let rows = rows_of(&root);
            (
                rows[0].state == "granted" && rows[1].state == "queued",
                inb(&td).matches("[quiet-grant:").count(),
            )
        });
        assert_eq!(counts, [(true, 1), (true, 1), (true, 2)]);
    }

    #[test]
    fn direct_inbox_refusal_preserves_booked_wait() {
        check_inbox_refusal("booked");
    }

    #[test]
    fn direct_inbox_refusal_preserves_only_matching_queue_wait() {
        check_inbox_refusal("unrelated");
        check_inbox_refusal("unreadable");
        check_inbox_refusal("queued");
    }

    fn check_inbox_refusal(case: &str) {
        let (td, root) = setup();
        let (cfg, t) = (QuietConfig::default(), 1_796_460_000);
        let c = cx(&root, &cfg, t);
        if case == "booked" {
            booked_pair(&root, t);
        } else if case == "queued" {
            put(&root, &[row(t, 30, "agent-a"), row(t, 30, "agent-b")]);
        } else {
            let mut other = row(t, 20, "agent-a");
            other.state = "pending".into();
            put(&root, &[other]);
        }
        let unrelated = matches!(case, "unrelated" | "unreadable");
        if !unrelated {
            c.tick(|| Ok(Some("busy".into()))).unwrap();
        }
        let inbox = td.path().join("agent-a-work/INBOX.md");
        fs::remove_file(&inbox).unwrap();
        let (code, result) = c
            .execute_grant(30, "agent-a", "p1", "tier2-gate", None, || {
                if case == "unreadable" {
                    let book = root.join("quiet-slots.txt");
                    fs::remove_file(&book).unwrap();
                    fs::create_dir(book).unwrap();
                }
                Ok(None)
            })
            .unwrap();
        assert_eq!(code, 4);
        assert_eq!(result["status"], "refused");
        if unrelated {
            assert_eq!(read_act(&root).phase, "refused");
            assert_eq!(c.ru(), 0);
            return;
        }
        fs::write(inbox, "").unwrap();
        cx(&root, &cfg, t + 1).tk();
        assert_eq!(rows_of(&root)[0].state, "granted");
        assert_eq!(rows_of(&root)[1].state, "queued");
        assert_eq!(inb(&td).matches("[quiet-grant:").count(), 1);
    }

    #[test]
    fn direct_retry_during_booked_drain() {
        booked_publication_race(false);
    }

    #[test]
    fn booked_row_joins_direct_wait() {
        booked_publication_race(true);
    }

    fn booked_publication_race(direct_first: bool) {
        let (td, root) = setup();
        let (cfg, t) = (QuietConfig::default(), 1_796_460_000);
        let c = cx(&root, &cfg, t);
        booked_pair(&root, t);
        let before = rows_of(&root);
        let fail = c.state_dir().unwrap().join("fail-publishing");
        fs::write(&fail, "").unwrap();
        let publish = |g: &Ctx<'_>| {
            let result = g.execute_grant(30, "agent-a", "p1", "tier2-gate", Some(t), || Ok(None));
            assert!(result.unwrap_err().contains("injected mirror error"));
            fs::remove_file(&fail).unwrap();
        };
        if direct_first {
            // The direct wait wins admission after selection but before the scheduled grant.
            c.busy(30, "agent-a", t);
            let mut rows = before.clone();
            (rows[0].start, rows[0].state) = (t, "pending".into());
            let book = root.join("quiet-slots.txt");
            let mut grant = c;
            grant.pending = Some((&book, &rows, 0, &before[0]));
            publish(&grant);
            cx(&root, &cfg, t + 1).tk();
        } else {
            c.tick(|| {
                publish(&c);
                Ok(None)
            })
            .unwrap();
        }
        assert_eq!(rows_of(&root), before);
        cx(&root, &cfg, t + OPEN_GAP_S + 60).tk();
        assert_eq!(rows_of(&root)[0].state, "granted");
        assert_eq!(rows_of(&root)[1].state, "queued");
        assert_eq!(inb(&td).matches("[quiet-grant:").count(), 1);
    }

    #[test]
    fn failed_join_mirror_then_expiry() {
        failed_join_mirror(false);
    }

    #[test]
    fn failed_join_mirror_then_manual_end() {
        failed_join_mirror(true);
    }

    fn failed_join_mirror(manual: bool) {
        let (td, root) = setup();
        let (cfg, t) = (QuietConfig::default(), 1_796_460_000);
        let c = |now| cx(&root, &cfg, now);
        booked_pair(&root, t);
        let mut rows = rows_of(&root);
        let original = rows[0].clone();
        (rows[0].start, rows[0].state) = (t, "pending".into());
        let book = root.join("quiet-slots.txt");
        let mut grant = c(t);
        grant.busy(30, "agent-a", t);
        let fail = grant.state_dir().unwrap().join("fail-waiting");
        fs::write(&fail, "").unwrap();
        grant.pending = Some((&book, &rows, 0, &original));
        let result = grant.execute_grant(30, "agent-a", "p1", "tier2-gate", Some(t), || Ok(None));
        assert!(result.unwrap_err().contains("injected mirror error"));
        fs::remove_file(fail).unwrap();
        if manual {
            assert!(!c(t + 1).end_grant("agent-a", None).unwrap());
            let grants = grant.state_dir().unwrap().join("grants");
            let fail = grants.join(".fail-sync");
            fs::write(&fail, "").unwrap();
            assert!(c(t + 2).tick(|| Ok(None)).is_err());
            fs::remove_file(fail).unwrap();
            assert_eq!(rows_of(&root), rows);
            let path = grants.join(grant_key(t, 30, "agent-a"));
            let rec: GrantRecord = read_json(&path).unwrap().unwrap();
            assert_eq!(rec.phase, "ended");
            assert_eq!(rec.booked_start, None);
        }
        c(t + DRAIN_S).tk();
        c(t + DRAIN_S + OPEN_GAP_S).tk();
        assert_eq!(read_act(&root).agent, "agent-b");
        let after = rows_of(&root);
        assert!(matches!(after[0].state.as_str(), "expired" | "granted"));
        assert_eq!(after[1].state, "granted");
        assert!(inb(&td).is_empty());
    }

    #[test]
    fn booked_publish_recovery() {
        for delay in [1, 0] {
            let (td, root) = setup();
            let (cfg, t) = (QuietConfig::default(), 1_796_460_000);
            let c = |now| cx(&root, &cfg, now);
            booked_pair(&root, t);
            let before = rows_of(&root);
            let fail = c(t).state_dir().unwrap().join("fail-publishing");
            fs::write(&fail, "").unwrap();
            assert!(c(t).tick(|| Ok(None)).is_err());
            fs::remove_file(fail).unwrap();
            c(t + delay).tk();
            assert_eq!(rows_of(&root), before);
            c(t + delay + OPEN_GAP_S).tk();
            assert_eq!(rows_of(&root)[0].state, "granted");
            assert_eq!(rows_of(&root)[1].state, "queued");
            assert_eq!(inb(&td).matches("[quiet-grant:").count(), 1);
        }
    }

    #[test]
    fn missing_notice_respects_booking_end() {
        use crate::slots::legacy;
        let start = 1_796_460_000;
        let end = start + 1800;
        for (now, phase, state) in [
            (end - 1, "abandoned", "queued"),
            (end + 1, "expired", "expired"),
            (end, "expired", "expired"),
        ] {
            let (td, root) = setup();
            let mut cfg = SlotConfig::default();
            cfg.quiet.fleet_state_dir = Some(root.clone());
            let c = |t| cx(&root, &cfg.quiet, t);
            put(&root, &[row(start, 30, "agent-a")]);
            c(start).tick(|| Ok(Some("busy".into()))).unwrap();
            let id = read_act(&root).id;
            set_phase(&root, &id, "publishing");
            c(now).tk();
            let r = &rows_of(&root)[0];
            let path = c(now).state_dir().unwrap().join("grants").join(id);
            let g: GrantRecord = read_json(&path).unwrap().unwrap();
            assert_eq!(
                (g.phase.as_str(), r.state.as_str(), c(now).ru()),
                (phase, state, 0)
            );
            if now < end {
                assert_eq!(r.start, end);
            } else {
                c(now + 3600).tk();
                assert!(inb(&td).is_empty());
            }
            let policy = legacy::policy_with(&cfg, || unreachable!()).unwrap();
            assert!(policy.admits(&mk_ticket(1, "run", "/", "build"), now));
        }
    }

    #[test]
    fn missing_inbox_ends_only_unconfirmed_publication() {
        let (cfg, t) = (QuietConfig::default(), 1_796_460_000);
        for mode in ["missing", "symlink", "issued", "waiting"] {
            let (td, root) = setup();
            let c = |now| cx(&root, &cfg, now);
            assert_eq!(c(t).ok(30, "agent-a", t).0, 0);
            let mut a = read_act(&root);
            let st = c(t).state_dir().unwrap();
            let path = td.path().join("agent-a-work/INBOX.md");
            fs::remove_file(&path).unwrap();
            let stale = if mode == "waiting" {
                mode
            } else {
                "publishing"
            };
            a.phase = stale.into();
            save_json(&st.join("active.json"), &a).unwrap();
            if matches!(mode, "issued" | "waiting") {
                assert_ne!(c(t).ok(10, "agent-b", t).0, 0);
                assert_eq!(read_act(&root).phase, "issued");
                continue;
            }
            set_phase(&root, &a.id, "publishing");
            if mode == "symlink" {
                std::os::unix::fs::symlink(&path, &path).unwrap();
            }
            c(t + 1).tk();
            assert_eq!(c(t).ru(), a.end);
            assert_eq!(read_act(&root).phase, "publishing");
            c(t + DRAIN_S).tk();
            let g: GrantRecord = read_json(&st.join("grants").join(a.id)).unwrap().unwrap();
            assert_eq!((g.phase.as_str(), c(t).ru()), ("expired", 0));
            assert!(g.notice.unwrap().contains("inbox-open"));
        }
    }

    #[test]
    fn bad_history_does_not_block_overlap_end() {
        let (_td, root) = setup();
        let t = 1_796_460_000;
        let marker = root.join("woken");
        let mut cfg = QuietConfig::default();
        cx(&root, &cfg, t).ok(20, "agent-b", t);
        cfg.wake_command = Some(vec!["touch".into(), marker.display().to_string()]);
        let c = cx(&root, &cfg, t + 701);
        let mut a = row(t + 86400, 30, "agent-a");
        a.state = "booked".into();
        put(&root, &[a]);
        qspan(&root, "q", t + 100, t + 701);
        fs::write(c.state_dir().unwrap().join("grants/old"), "{").unwrap();
        assert!(c.tick(|| Ok(None)).unwrap_err().contains("grants/old"));
        assert_eq!(read_act(&root).phase, "ended");
        assert_eq!(c.ru(), 0);
        assert!(marker.exists());
    }

    #[test]
    fn rebook_wake_survives_later_error() {
        let (_td, root) = setup();
        let t = 1_796_460_000;
        let marker = root.join("woken");
        let mut cfg = QuietConfig::default();
        cx(&root, &cfg, t).ok(20, "agent-a", t);
        cfg.wake_command = Some(vec!["touch".into(), marker.display().to_string()]);
        let c = cx(&root, &cfg, t + 60);
        let mut a = read_act(&root);
        a.rebook_start = Some(t + 60);
        save_json(&c.state_dir().unwrap().join("grants").join(&a.id), &a).unwrap();
        fs::create_dir(root.join("quarry-quiet-pass.jsonl")).unwrap();
        assert!(c.tick(|| Ok(None)).is_err());
        assert!(marker.exists());
    }

    #[test]
    fn ended_rebook_wakes_once() {
        check_rebook_end(false, 0, true);
    }

    #[test]
    fn visible_end_wakes_despite_directory_sync_failure() {
        check_rebook_end(true, 0, true);
    }

    #[test]
    fn failed_rebook_sync_retries_and_wakes_once() {
        check_rebook_end(false, 1, false);
        check_rebook_end(false, 2, false);
        check_rebook_end(false, 2, true);
    }

    fn check_rebook_end(fail_sync: bool, failures: u64, manual: bool) {
        let (td, root) = setup();
        let (mut cfg, t) = (QuietConfig::default(), 1_796_460_000);
        put(&root, &[row(t, 20, "agent-a")]);
        cx(&root, &cfg, t).tk();
        qspan(&root, "qb", t + 100, t + 701);
        let marker = root.join("wakes");
        let mut wake = ws("sh -c");
        wake.extend(["echo x >> \"$0\"".into(), marker.display().to_string()]);
        cfg.wake_command = Some(wake);
        let c = cx(&root, &cfg, t + 701);
        let (st, bad) = (c.state_dir().unwrap(), root.join("quiet-slots.txt/x"));
        let act = read_act(&root);
        let result = c.rebook_busy((&st, &bad), Some(&act), &mut rows_of(&root));
        assert!(result.is_err());
        let fail = st.join("grants/.fail-sync");
        for i in 0..failures {
            let c = cx(&root, &cfg, t + 701 + i * 10);
            fs::write(&fail, "").unwrap();
            assert!(c.tick(|| Ok(None)).unwrap_err().contains("directory sync"));
            fs::remove_file(&fail).unwrap();
            let g: GrantRecord = read_json(&fail.with_file_name(&act.id)).unwrap().unwrap();
            assert_eq!(g.rebook_start, Some(t + 701));
            assert!(!marker.exists());
        }
        let c = cx(&root, &cfg, t + 701 + failures * 10);
        if fail_sync {
            fs::write(&fail, "").unwrap();
            let err = c.end_grant("agent-a", None).unwrap_err();
            assert!(err.contains("directory sync"));
            fs::remove_file(fail).unwrap();
            assert_eq!(fs::read(&marker).unwrap_or_default(), b"x\n");
        } else if manual {
            assert!(c.end_grant("agent-a", None).unwrap());
        }
        let retry = cx(&root, &cfg, t + 731);
        retry.tk();
        let duty = retry.duty_state().unwrap();
        assert_eq!(duty["rolling_2h_quiet_s"], 701);
        assert_eq!(duty["open_gap_until"], t + 2501);
        let ended = read_act(&root);
        assert_eq!(ended.hold_end, Some(t + 701));
        assert_eq!(ended.ended_at, Some(t + 701));
        assert_eq!(fs::read(&marker).unwrap(), b"x\n");
        cx(&root, &cfg, t + 761).tk();
        let rows = rows_of(&root);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1], row(t + 701, 20, "agent-a"));
        assert_eq!(inb(&td).matches("[quiet-ended:").count(), 1);
        assert_eq!(fs::read(marker).unwrap(), b"x\n");
        cx(&root, &cfg, t + 2500).tk();
        assert_eq!(rows_of(&root)[1].state, "queued");
        cx(&root, &cfg, t + 2501).tk();
        assert_eq!(rows_of(&root)[1].state, "granted");
    }

    #[test]
    fn ended_marker_after_non_utf8_byte() {
        let (td, root) = setup();
        let path = td.path().join("agent-a-work/INBOX.md");
        let bytes = b"\xff\n[quiet-ended:id]\n";
        fs::write(&path, bytes).unwrap();
        cx(&root, &QuietConfig::default(), 0).notify_ended("agent-a", "id", "ended");
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn grant_preserves_non_utf8_inbox_and_appends_once() {
        let (td, root) = setup();
        let (cfg, t) = (QuietConfig::default(), 1_796_460_000);
        let c = cx(&root, &cfg, t);
        let path = td.path().join("agent-a-work/INBOX.md");
        fs::write(&path, b"\xff\n").unwrap();
        assert_eq!(c.ok(30, "agent-a", t).1["new"], true);
        let expected = format!("{}\n", read_act(&root).notice.unwrap());
        assert_eq!(c.ok(30, "agent-a", t).1["new"], false);
        let bytes = [b"\xff\n", expected.as_bytes()].concat();
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn publishing_recovers_marker_after_non_utf8_byte() {
        let (td, root) = setup();
        let (cfg, t) = (QuietConfig::default(), 1_796_460_000);
        let c = cx(&root, &cfg, t);
        c.busy(30, "agent-a", t);
        let id = read_act(&root).id;
        let path = td.path().join("agent-a-work/INBOX.md");
        let tag = format!("[quiet-grant:{id}]\n");
        let bytes = [b"\xff\n", tag.as_bytes()].concat();
        fs::write(&path, &bytes).unwrap();
        assert_eq!(c.ok(30, "agent-a", t).1["new"], false);
        set_phase(&root, &id, "publishing");
        c.tk();
        assert_eq!(c.ok(30, "agent-a", t).1["new"], false);
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn rule_7_phase3_revalidates_quarry_closed_during_drain() {
        let (td, root) = setup();
        let (cfg, t0) = (QuietConfig::default(), 1_796_463_000u64);
        let (c, clk) = (|t| cx(&root, &cfg, t), std::cell::Cell::new(t0));
        let now_f = || clk.get();
        put(&root, &[row(t0, 20, "agent-a")]);
        let mut ctx = c(t0);
        ctx.clock = Some(&now_f);
        ctx.tick(|| {
            qspan(&root, "qdr", t0 + 2, t0 + 8);
            clk.set(t0 + 10);
            Ok(None)
        })
        .unwrap();
        let (r0, g) = (&rows_of(&root)[0], inb(&td).contains("granted"));
        assert!(r0.state == "queued" && r0.start == t0 + 11 && c(t0 + 10).ru() == 0 && !g);
        c(t0 + 1860).tk();
        let a = read_act(&root);
        let q = c(t0 + 1860).quarry(a.start, a.end).unwrap().1;
        assert!(a.phase == "issued" && a.start == t0 + 1860 && q == 0);
    }
}
