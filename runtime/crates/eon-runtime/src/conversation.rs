//! Agent popup conversation (EON-C10): what each tab's Agent popup reopens, the
//! launcher that claims it, and the helper that Claude's hooks report through.
use crate::{
    private_file::{self, Access, PrivateLock},
    sessions::{TAB_VARIABLE, TERMINAL_VARIABLE, session_number, terminal_session},
    supervisor::{base_runtime_directory, prepare_runtime},
};
use rustix::termios::{self, LocalModes, OptionalActions, SpecialCodeIndex};
use serde::{Deserialize, Serialize};
use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, Write},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{self, Command},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const VERSION: u32 = 1;
const MAX_BYTES: usize = 1024 * 1024;
const MAX_REMEMBERED: usize = 64;
/// How long a launch or a report waits for the lock, and how long the helper runs.
const PATIENCE: Duration = Duration::from_secs(1);
const CLAUDE: &str = "claude";
const LAUNCH_MODE: &str = "--eon-agent-conversation";
const REPORT_MODE: &str = "agent-report";
/// Silent with status 0 whatever becomes of the helper, whose input it drops unseen.
const HOOK_SCRIPT: &str = r#"{ unset -f test read; test -O "$1" && "$2" "$3" "$4" "$5" || while read -r x; do :; done; exit 0; } >/dev/null 2>&1"#;

const UNKNOWN: &str = "Claude: Eon cannot tell whether this tab's conversation is still open. Enter: start a new one. Esc: close.";
const OPEN: &str = "Claude: this tab's conversation is still open in another pane of this window. Enter: start a new one. Esc: close.";
const UNREPORTED: &str = "Claude: this tab's conversation did not open last time. Enter: try again. n: start a new one. Esc: close.";
const CHANGED: &str = "Claude did not start: this tab's Agent popup or its conversation changed after this one opened.";
const UNRECORDED: &str =
    "Claude did not start: Eon could not record that it reopens this tab's conversation.";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Conversation {
    provider: String,
    store: PathBuf,
    id: String,
    /// Whether its latest resume has not been reported.
    unreported: bool,
}

/// What one tab reopens in one launch folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    tab: String,
    directory: PathBuf,
    /// The terminal and run of the latest launch that claimed this entry.
    owner: String,
    conversation: Option<Conversation>,
}

/// An agent that a claim started, listed until its process has ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    terminal: String,
    pid: u32,
    start: u64,
    provider: String,
    store: PathBuf,
    /// The conversation this run holds.
    id: Option<String>,
}

/// One window lifetime's record, its entries in the order of their latest claims.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Window {
    version: u32,
    remembered: Vec<Entry>,
    runs: Vec<Run>,
}

struct Launch {
    tab: String,
    directory: PathBuf,
    run: Run,
}

/// Whether `run`'s process still runs, or None when that cannot be told.
fn alive(run: &Run) -> Option<bool> {
    let info = eon_process::process_info(run.pid).ok()?;
    Some(info.is_some_and(|info| info.start == run.start && !info.ended))
}

fn launch_number(terminal: &str) -> Option<usize> {
    terminal_session(terminal).and_then(session_number)
}

fn same_store(one: &Path, other: &Path) -> bool {
    let folder = |path| fs::canonicalize(path).ok();
    one == other || folder(one).is_some_and(|found| folder(other) == Some(found))
}

// A symlink can move between reports. The JSON record requires a UTF-8 path.
fn launch_store(store: PathBuf) -> PathBuf {
    fs::canonicalize(&store)
        .ok()
        .filter(|path| path.to_str().is_some())
        .unwrap_or(store)
}

impl Window {
    const EMPTY: Self = Self {
        version: VERSION,
        remembered: Vec::new(),
        runs: Vec::new(),
    };

    fn valid(&self) -> bool {
        let remembered = self.remembered.iter().flat_map(|e| &e.conversation);
        let mut ids = remembered
            .map(|conversation| &conversation.id)
            .chain(self.runs.iter().flat_map(|run| &run.id));
        self.version == VERSION && ids.all(|id| crate::platform::valid_boot_id(id))
    }

    fn position(&self, launch: &Launch) -> Option<usize> {
        self.remembered
            .iter()
            .position(|entry| entry.tab == launch.tab && entry.directory == launch.directory)
    }

    /// The runs that hold `conversation`, whatever store they name.
    fn holders(&self, conversation: &Conversation) -> impl Iterator<Item = &Run> {
        self.runs.iter().filter(|run| {
            run.provider == conversation.provider && run.id.as_ref() == Some(&conversation.id)
        })
    }

    /// The question that `launch` asks first and the conversation it reopens.
    fn look(
        &self,
        launch: &Launch,
        alive: impl Fn(&Run) -> Option<bool>,
    ) -> (Option<&'static str>, Option<Conversation>) {
        let entry = self.position(launch).map(|index| &self.remembered[index]);
        let Some(conversation) = entry.and_then(|entry| entry.conversation.clone()) else {
            return (None, None);
        };
        if conversation.provider != launch.run.provider
            || !same_store(&conversation.store, &launch.run.store)
        {
            return (None, None);
        }
        let holders: Vec<_> = self.holders(&conversation).map(alive).collect();
        if holders.contains(&Some(true)) {
            (Some(OPEN), None)
        } else if holders.contains(&None) {
            (Some(UNKNOWN), None)
        } else {
            let question = conversation.unreported.then_some(UNREPORTED);
            (question, Some(conversation))
        }
    }

    /// Lists `launch`'s run as the owner of its entry, to reopen `target` as the
    /// look showed it or to start a new conversation. False without room for a
    /// new entry, whose agent then starts as with `"new"`.
    fn claim(
        &mut self,
        launch: &Launch,
        target: Option<&Conversation>,
        alive: impl Fn(&Run) -> Option<bool>,
    ) -> Result<bool, &'static str> {
        let index = self.position(launch);
        let entry = index.map(|index| &self.remembered[index]);
        let number = launch_number(&launch.run.terminal);
        if entry.is_some_and(|entry| number <= launch_number(&entry.owner))
            || target.is_some_and(|target| {
                entry.and_then(|entry| entry.conversation.as_ref()) != Some(target)
                    || self.holders(target).any(|run| alive(run) != Some(false))
            })
        {
            return Err(CHANGED);
        }
        self.runs.retain(|run| alive(run) != Some(false));
        let mut entry = match index {
            Some(index) => self.remembered.remove(index),
            None if !self.make_room() => return Ok(false),
            None => Entry {
                tab: launch.tab.clone(),
                directory: launch.directory.clone(),
                owner: String::new(),
                conversation: None,
            },
        };
        entry.owner.clone_from(&launch.run.terminal);
        if let (Some(_), Some(conversation)) = (target, &mut entry.conversation) {
            conversation.unreported = true;
        }
        self.remembered.push(entry);
        self.runs.push(Run {
            id: target.map(|target| target.id.clone()),
            ..launch.run.clone()
        });
        Ok(true)
    }

    /// At the limit, drops the oldest entry that no listed run owns or holds.
    fn make_room(&mut self) -> bool {
        let idle = |entry: &Entry| {
            let held = entry
                .conversation
                .iter()
                .flat_map(|held| self.holders(held));
            let owners = self.runs.iter().filter(|run| run.terminal == entry.owner);
            held.chain(owners).next().is_none()
        };
        if self.remembered.len() < MAX_REMEMBERED {
            return true;
        }
        let oldest = self.remembered.iter().position(idle);
        oldest.map(|index| self.remembered.remove(index)).is_some()
    }

    /// Accepts that `terminal`'s run, as process `pid`, shows conversation `id`.
    fn report(&mut self, terminal: &str, pid: u32, id: &str, alive: impl Fn(&Run) -> Option<bool>) {
        let reported = |run: &&mut Run| run.terminal == terminal && run.pid == pid;
        let run = self.runs.iter_mut().find(reported);
        let Some(run) = run.filter(|run| alive(run) == Some(true)) else {
            return;
        };
        run.id = Some(id.into());
        let mut entries = self.remembered.iter_mut();
        if let Some(entry) = entries.find(|entry| entry.owner == terminal) {
            entry.conversation = Some(Conversation {
                provider: run.provider.clone(),
                store: run.store.clone(),
                id: id.into(),
                unreported: false,
            });
        }
    }
}

/// The record, below Eon's `base`, of the window lifetime with the folder `runtime`.
pub(crate) fn record(base: &Path, runtime: &Path) -> PathBuf {
    let mut name = runtime.file_name().unwrap_or_default().to_owned();
    name.push(".json");
    base.join("agent-conversations").join(name)
}

/// Runs `step` on the record in one hold of the lock of every window, waiting
/// `patience` for it, and publishes the change. A record this build cannot read
/// is an error and stays as it is, and one that lists nothing more is removed.
fn update<T>(
    file: &Path,
    access: Access,
    patience: Duration,
    step: impl FnOnce(&mut Window) -> T,
) -> io::Result<T> {
    let directory = file.parent().unwrap_or(file);
    if matches!(access, Access::Create) {
        prepare_runtime(directory).map_err(io::Error::other)?;
    }
    let deadline = Instant::now() + patience;
    let _lock = PrivateLock::acquire(&directory.join("lock"), access, false, deadline)?;
    let before = match private_file::read(file, MAX_BYTES).map_err(io::Error::other)? {
        Some((bytes, _)) => serde_json::from_slice(&bytes)
            .ok()
            .filter(Window::valid)
            .ok_or_else(|| io::Error::other("the record is damaged or of another version"))?,
        None => Window::EMPTY,
    };
    let mut window = before.clone();
    let result = step(&mut window);
    if window == before {
        return Ok(result);
    }
    if window == Window::EMPTY {
        fs::remove_file(file)?;
        return Ok(result);
    }
    let bytes = serde_json::to_vec(&window)?;
    if bytes.len() > MAX_BYTES {
        return Err(io::Error::other("the record is full"));
    }
    // Once renamed, the change counts even if its folder did not sync.
    let _ = private_file::publish_outcome(file, &bytes).map_err(io::Error::other)?;
    Ok(result)
}

/// Forgets in the record `file` every tab but `tabs`, and each run that has ended.
pub(crate) fn keep_tabs(file: &Path, tabs: &[String], patience: Duration) -> io::Result<()> {
    let kept = update(file, Access::Write, patience, |window| {
        window.remembered.retain(|entry| tabs.contains(&entry.tab));
        window.runs.retain(|run| alive(run) != Some(false));
    });
    match kept {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        kept => kept,
    }
}

/// The launcher's argv for a popup of the window lifetime at `runtime`, or None
/// without the `eon` link that its hooks report through.
pub(crate) fn launcher(runtime: &Path) -> Option<Vec<OsString>> {
    let linked = runtime.is_absolute() && runtime.join("eon").is_symlink();
    let program = env::current_exe().ok().filter(|_| linked)?;
    Some(vec![
        program.into(),
        LAUNCH_MODE.into(),
        record(&base_runtime_directory("eon"), runtime).into(),
        runtime.into(),
    ])
}

/// Claude's `--settings`, which reports each prompt and each resumed conversation.
fn hooks(file: &Path, runtime: &Path, terminal: &str) -> Option<String> {
    let hook = serde_json::json!({
        "type": "command",
        "command": "/usr/bin/env",
        "args": [
            "-u", "SHELLOPTS", "-u", "BASHOPTS", "-u", "BASH_XTRACEFD", "-u", "BASH_ENV",
            "/bin/sh", "-c", HOOK_SCRIPT, "eon-hook",
            runtime.to_str()?, runtime.join("eon").to_str()?, REPORT_MODE, file.to_str()?, terminal,
        ],
        "timeout": 2,
    });
    let settings = serde_json::json!({"hooks": {
        "UserPromptSubmit": [{"hooks": [hook]}],
        "SessionStart": [{"matcher": "resume", "hooks": [hook]}],
    }});
    Some(settings.to_string())
}

impl Launch {
    /// This process as its popup's launch, or None when Eon cannot place it.
    fn current() -> Option<Self> {
        let variable = |name| env::var_os(name).filter(|value| !value.is_empty());
        let store = match variable("CLAUDE_CONFIG_DIR") {
            Some(store) => store.into(),
            None => Path::new(&variable("HOME")?).join(".claude"),
        };
        let terminal = env::var(TERMINAL_VARIABLE).ok()?;
        launch_number(&terminal).filter(|_| store.is_absolute())?;
        let pid = process::id();
        Some(Self {
            tab: env::var(TAB_VARIABLE).ok()?,
            directory: env::current_dir().ok()?,
            run: Run {
                terminal,
                pid,
                start: eon_process::process_info(pid).ok()??.start,
                provider: CLAUDE.into(),
                store: launch_store(store),
                id: None,
            },
        })
    }
}

/// Asks in the popup's terminal and returns the first of `keys` pressed, or None to close.
fn ask(question: &str, keys: &[u8]) -> Option<u8> {
    let input = io::stdin();
    let saved = termios::tcgetattr(&input).ok();
    if let Some(mut raw) = saved.clone() {
        raw.local_modes
            .remove(LocalModes::ICANON | LocalModes::ECHO);
        raw.special_codes[SpecialCodeIndex::VMIN] = 1;
        raw.special_codes[SpecialCodeIndex::VTIME] = 0;
        let _ = termios::tcsetattr(&input, OptionalActions::Flush, &raw);
    }
    print!("{question}");
    let _ = io::stdout().flush();
    let mut bytes = [0; 64];
    let answer = loop {
        // More than one byte is pasted text or another key's escape sequence.
        match rustix::io::read(&input, &mut bytes).map(|length| &bytes[..length]) {
            Ok([key]) if keys.contains(key) => break Some(*key),
            Ok([] | [b'\x1b' | b'\x04']) => break None,
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(_) => break None,
        }
    };
    if let Some(saved) = saved {
        let _ = termios::tcsetattr(&input, OptionalActions::Now, &saved);
    }
    println!();
    answer
}

/// Looks, asks if needed, claims, and becomes `claude`. The returned status is
/// of a launch that started nothing.
fn launch(file: &Path, runtime: &Path) -> u8 {
    let mut claude = Command::new(CLAUDE);
    if let Some(launch) = Launch::current()
        && let Some(hooks) = hooks(file, runtime, &launch.run.terminal)
    {
        let look = |window: &mut Window| window.look(&launch, alive);
        let (question, mut target) =
            update(file, Access::Create, PATIENCE, look).unwrap_or((Some(UNKNOWN), None));
        if let Some(question) = question {
            let keys: &[u8] = if target.is_some() { b"\r\nn" } else { b"\r\n" };
            match ask(question, keys) {
                None => return 0,
                Some(b'n') => target = None,
                Some(_) => {}
            }
        }
        let claim = |window: &mut Window| window.claim(&launch, target.as_ref(), alive);
        match update(file, Access::Create, PATIENCE, claim) {
            Ok(Ok(true)) => {
                claude.arg("--settings").arg(hooks);
                if let Some(target) = target {
                    claude.arg("--resume").arg(target.id);
                }
            }
            Ok(Err(reason)) => return close(reason),
            Err(_) if target.is_some() => return close(UNRECORDED),
            Ok(Ok(false)) | Err(_) => {}
        }
    }
    close(&format!("Claude did not start: {}", claude.exec()))
}

/// Keeps `reason` in the popup until Enter or the end of its input.
fn close(reason: &str) -> u8 {
    println!("{reason}");
    crate::cli::wait_for_enter();
    1
}

/// Runs `work` for at most the helper's time. A panic in it prints nothing.
fn quietly(work: impl FnOnce() + Send + 'static) {
    std::panic::set_hook(Box::new(|_| {}));
    let (done, waiting) = mpsc::channel::<()>();
    let work = move || {
        let _done = done;
        work();
    };
    if thread::Builder::new().spawn(work).is_ok() {
        let _ = waiting.recv_timeout(PATIENCE);
    }
}

/// Takes one report from Claude's hook, whose input it drops unread. It leaves
/// the hook no failure to show.
fn report(arguments: &[OsString]) {
    let arguments = arguments.to_vec();
    quietly(move || {
        let variable = |name| env::var(name).ok();
        let pid = variable("CLAUDE_PID").and_then(|pid| pid.parse().ok());
        let id = variable("CLAUDE_CODE_SESSION_ID").filter(|id| crate::platform::valid_boot_id(id));
        if let ([file, terminal], Some(pid), Some(id)) = (&arguments[..], pid, id)
            && let Some(terminal) = terminal.to_str()
        {
            let step = |window: &mut Window| window.report(terminal, pid, &id, alive);
            let _ = update(Path::new(file), Access::Write, PATIENCE, step);
        }
        let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
    });
}

/// Runs the Agent popup's launcher or its report helper, or None for any other command line.
pub fn agent_conversation(arguments: &[OsString]) -> Option<u8> {
    let [program, mode, rest @ ..] = arguments else {
        return None;
    };
    let program = Path::new(program).file_name()?;
    if program != "eon" && program != ".eon-wrapped" {
        return None;
    }
    match (mode.to_str()?, rest) {
        (LAUNCH_MODE, [file, runtime]) => Some(launch(Path::new(file), Path::new(runtime))),
        (REPORT_MODE, rest) => {
            report(rest);
            Some(0)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests;
