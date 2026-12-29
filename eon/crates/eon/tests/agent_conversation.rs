//! The Agent popup's launcher and its hooks' report helper (EON-C10) through
//! the built `eon`, with a stand-in `claude` that takes its steps from its input.
use eon_test_support::{poll_until, require_test_sandbox};
use std::{
    fs::{self, File, Permissions},
    io::Write,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const X: &str = "00000000-0000-4000-8000-000000000001";
const Y: &str = "00000000-0000-4000-8000-000000000002";
const PROMPT: &str = "UserPromptSubmit";
const RESUME: &str = "SessionStart";
const MARKER: &str = "prompt-marker";
const CLAUDE: &str = r#"#!/bin/sh
[ -e "$0.fails" ] && exit 1
printf '%s\n' "$@" started
while IFS= read -r step; do eval "$step"; done
"#;
const TRY_AGAIN: &str = "did not open last time. Enter: try again. n: start a new one. Esc: close.";

/// One window lifetime `w1`, in a folder whose name a shell must not read.
struct Window(tempfile::TempDir);

impl Window {
    fn new() -> Self {
        require_test_sandbox();
        let window = Self(tempfile::tempdir().unwrap());
        for folder in ["bin", "work", "runtime/w1"] {
            fs::create_dir_all(window.path(folder)).unwrap();
        }
        window.link(Path::new(env!("CARGO_BIN_EXE_eon")));
        window.program("bin/claude", CLAUDE);
        window
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join("it's a \"$(exit 9)\" root").join(name)
    }

    fn program(&self, name: &str, source: &str) -> PathBuf {
        fs::write(self.path(name), source).unwrap();
        fs::set_permissions(self.path(name), Permissions::from_mode(0o700)).unwrap();
        self.path(name)
    }

    fn link(&self, eon: &Path) {
        let _ = fs::remove_file(self.path("runtime/w1/eon"));
        symlink(eon, self.path("runtime/w1/eon")).unwrap();
    }

    fn record(&self) -> PathBuf {
        self.path("runtime/agent-conversations/w1.json")
    }

    fn text(&self) -> String {
        fs::read_to_string(self.record()).unwrap()
    }

    fn open(&self, tab: &str, number: usize) -> Popup {
        let screen = self.path(&format!("{number}.screen"));
        let output = File::create(&screen).unwrap();
        let path = format!("{}:/usr/bin:/bin", self.path("bin").display());
        let child = Command::new(self.path("runtime/w1/eon"))
            .arg("--eon-agent-conversation")
            .args([self.record(), self.path("runtime/w1")])
            .env_clear()
            .env("PATH", path)
            .env("HOME", self.path("work"))
            .env("EON_RUNTIME_DIR", self.path("runtime"))
            .env("EON_TERMINAL", format!("terminal-{number}.run"))
            .env("EON_TAB", tab)
            .current_dir(self.path("work"))
            .stdin(Stdio::piped())
            .stdout(output.try_clone().unwrap())
            .stderr(output)
            .spawn()
            .unwrap();
        Popup { child, screen }
    }

    /// A window whose tab t1 remembers X from an ended popup.
    fn remembers_x() -> Self {
        let window = Self::new();
        let mut first = window.open("t1", 1);
        assert_eq!(first.started(), None);
        first.report(PROMPT, X, &window);
        assert_eq!(first.end().0, 0);
        window
    }

    /// Runs the helper alone, its input open until it ends.
    fn helper(&self, terminal: &str) -> Duration {
        let mut helper = Command::new(self.path("runtime/w1/eon"));
        helper.arg("agent-report").arg(self.record()).arg(terminal);
        helper.envs([("CLAUDE_PID", "1"), ("CLAUDE_CODE_SESSION_ID", Y)]);
        run(&mut helper, &[], true)
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // No prompt text in any file or on any screen.
        let mut search = Command::new("grep");
        let found = search.args(["-rqF", MARKER]).arg(self.path("")).status();
        assert!(std::thread::panicking() || found.unwrap().code() == Some(1));
    }
}

struct Popup {
    child: Child,
    screen: PathBuf,
}

impl Popup {
    fn send(&mut self, text: &str) {
        let input = self.child.stdin.as_mut().unwrap();
        input.write_all(text.as_bytes()).unwrap();
    }

    fn sees(&self, text: &str) -> String {
        poll_until(text, Duration::from_secs(10), |_| {
            let screen = fs::read_to_string(&self.screen).unwrap();
            screen.contains(text).then(|| screen.clone()).ok_or(screen)
        })
        .unwrap()
    }

    /// The conversation that this popup's Claude was told to reopen.
    fn started(&self) -> Option<String> {
        let screen = self.sees("started\n");
        let mut lines = screen.lines().skip_while(|line| *line != "--resume");
        lines.nth(1).map(str::to_owned)
    }

    /// The command line that Claude runs for `event`, with the test's own `env`.
    fn hook(&self, event: &str) -> Vec<String> {
        let screen = self.sees("started\n");
        let mut lines = screen.lines().skip_while(|line| *line != "--settings");
        let settings: serde_json::Value = serde_json::from_str(lines.nth(1).unwrap()).unwrap();
        let hook = &settings["hooks"][event][0]["hooks"][0];
        assert!(hook["type"] == "command" && hook["timeout"] == 2);
        assert_eq!(hook["command"], "/usr/bin/env");
        let mut words = vec![on_path("env")];
        let arguments = hook["args"].as_array().unwrap().iter();
        words.extend(arguments.map(|word| word.as_str().unwrap().to_owned()));
        words
    }

    /// Claude runs its hook for `event`, naming the shell expression `pid`.
    fn step(&mut self, event: &str, id: &str, pid: &str) {
        let quoted = |word: String| format!("'{}'", word.replace('\'', r"'\''"));
        let hook: Vec<_> = self.hook(event).into_iter().map(quoted).collect();
        let done = self.screen.with_extension("done");
        let _ = fs::remove_file(&done);
        let (hook, folder) = (hook.join(" "), quoted(done.display().to_string()));
        self.send(&format!(
            "{} 9 & printf {MARKER} | CLAUDE_CODE_SESSION_ID={id} CLAUDE_PID={pid} {hook} && : > {folder}; kill $!\n",
            on_path("sleep")
        ));
        poll_until("the hook", Duration::from_secs(5), |_| done.metadata()).unwrap();
    }

    fn report(&mut self, event: &str, id: &str, window: &Window) {
        self.step(event, id, "$$");
        assert!(window.text().contains(id));
    }

    /// Ends the popup's input and returns its status and screen.
    fn end(mut self) -> (i32, String) {
        drop(self.child.stdin.take());
        let status = self.child.wait().unwrap().code().unwrap();
        (status, fs::read_to_string(&self.screen).unwrap())
    }
}

impl Drop for Popup {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `program` on the test's PATH: a Nix builder has no /usr/bin.
fn on_path(program: &str) -> String {
    let path = std::env::var_os("PATH").unwrap();
    let mut found = std::env::split_paths(&path).map(|at| format!("{}/{program}", at.display()));
    found.find(|file| Path::new(file).exists()).unwrap()
}

/// Runs `command` on `input`, which stays open if `endless`. It must take all
/// of it, print nothing and end with 0.
fn run(command: &mut Command, input: &[u8], endless: bool) -> Duration {
    let started = Instant::now();
    let piped = command.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = piped.stderr(Stdio::piped()).spawn().unwrap();
    let mut pipe = child.stdin.take().unwrap();
    pipe.write_all(input).unwrap();
    let open = endless.then_some(pipe);
    let output = child.wait_with_output().unwrap();
    let elapsed = started.elapsed();
    drop(open);
    assert_eq!(output.status.code(), Some(0), "{command:?}");
    let silent = output.stdout.is_empty() && output.stderr.is_empty();
    assert!(silent, "{command:?}: {output:?}");
    elapsed
}

fn hook_command(hook: &[String], id: &str, pid: u32) -> Command {
    let mut command = Command::new(&hook[0]);
    command.args(&hook[1..]).env("CLAUDE_CODE_SESSION_ID", id);
    command.env("CLAUDE_PID", pid.to_string());
    command
}

#[test]
fn a_tab_reopens_the_conversation_that_claude_reported_last() {
    let window = Window::new();
    let old = window.path("old-eon");
    fs::copy(env!("CARGO_BIN_EXE_eon"), &old).unwrap();
    window.link(&old);
    let mut first = window.open("t1", 1);
    assert_eq!(first.started(), None, "nothing remembered, nothing asked");
    // Two blocked prompts in a row, an Update that removes the old package, /clear and /resume.
    first.report(PROMPT, X, &window);
    first.report(PROMPT, X, &window);
    window.link(Path::new(env!("CARGO_BIN_EXE_eon")));
    fs::remove_file(old).unwrap();
    first.report(PROMPT, Y, &window);
    first.report(RESUME, X, &window);
    first.end();

    // Hooks off: this resume is never reported, so the next popup asks.
    let second = window.open("t1", 2);
    assert_eq!(second.started().as_deref(), Some(X));
    second.end();
    let mut third = window.open("t1", 3);
    third.sees(TRY_AGAIN);
    third.send("\n");
    assert_eq!(third.started().as_deref(), Some(X));
    third.report(RESUME, X, &window);
    // A /resume to Y whose report is lost, then quit: X opens again without a question.
    third.end();
    window.program("bin/claude.fails", "");
    assert_eq!(window.open("t1", 4).end(), (1, String::new()));
    fs::remove_file(window.path("bin/claude.fails")).unwrap();
    let mut fifth = window.open("t1", 5);
    fifth.sees(TRY_AGAIN);
    fifth.send("n");
    assert_eq!(fifth.started(), None);
}

#[test]
fn moving_the_claude_store_link_starts_a_new_conversation() {
    let window = Window::new();
    let link = window.path("work/.claude");
    let a = window.path("a");
    let b = window.path("b");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    symlink(&a, &link).unwrap();
    let mut first = window.open("t1", 1);
    assert_eq!(first.started(), None);
    first.report(PROMPT, X, &window);
    assert_eq!(first.end().0, 0);
    let second = window.open("t1", 2);
    assert_eq!(second.started().as_deref(), Some(X));
    assert_eq!(second.end().0, 0);

    fs::remove_file(&link).unwrap();
    symlink(&b, &link).unwrap();
    let third = window.open("t1", 3);
    assert_eq!(third.started(), None);
    assert_eq!(third.end().0, 0);
}

#[test]
fn a_waiting_popup_never_overrides_a_newer_one() {
    for answer in ["\n", "n"] {
        let window = Window::remembers_x();
        window.open("t1", 2).started();
        let mut waiting = window.open("t1", 3);
        waiting.sees(TRY_AGAIN);
        let mut newer = window.open("t1", 4);
        newer.sees(TRY_AGAIN);
        newer.send("n");
        assert_eq!(newer.started(), None);
        newer.report(PROMPT, Y, &window);
        let before = window.text();
        waiting.send(answer);
        waiting.sees("its conversation changed after this one opened.");
        waiting.sees("Press Enter to close");
        assert!(waiting.child.try_wait().unwrap().is_none());
        waiting.send("\n");
        let (status, screen) = waiting.end();
        assert_eq!((status, screen.contains("started\n")), (1, false));
        assert_eq!(window.text(), before);
    }

    // Newer popups that close or time out at their question leave the tab to the waiting one.
    let window = Window::remembers_x();
    window.open("t1", 2).started();
    let mut waiting = window.open("t1", 3);
    waiting.sees(TRY_AGAIN);
    let closed = window.open("t1", 4);
    closed.sees(TRY_AGAIN);
    assert_eq!(closed.end().0, 0);
    let timed_out = window.open("t1", 5);
    timed_out.sees(TRY_AGAIN);
    drop(timed_out);
    waiting.send("\n");
    assert_eq!(waiting.started().as_deref(), Some(X));
}

#[test]
fn two_launches_at_once_open_a_conversation_only_once() {
    let window = Window::remembers_x();
    let mut other = window.open("t2", 2);
    other.report(RESUME, X, &window);
    other.end();
    for round in 0..10 {
        let popups = [("t1", 10), ("t2", 11)].map(|(tab, at)| window.open(tab, at + 2 * round));
        let shows = |popup: &Popup, text| fs::read_to_string(&popup.screen).unwrap().contains(text);
        let settled = |popup| shows(popup, "started\n") || shows(popup, "Enter");
        poll_until("both launches", Duration::from_secs(10), |_| {
            popups.iter().all(settled).then_some(()).ok_or("waiting")
        })
        .unwrap();
        let mut opened = 0;
        for mut popup in popups {
            if shows(&popup, "started\n") {
                assert_eq!(popup.started().as_deref(), Some(X));
                popup.report(RESUME, X, &window);
                opened += 1;
            }
            popup.end();
        }
        assert_eq!(opened, 1, "round {round}");
    }
}

#[test]
fn a_report_that_names_another_process_changes_nothing() {
    let window = Window::remembers_x();
    let mut popup = window.open("t1", 2);
    popup.report(RESUME, X, &window);
    let before = window.text();
    let names = |popup: &Popup, event, pid| {
        let mut line = hook_command(&popup.hook(event), Y, pid);
        run(&mut line, MARKER.as_bytes(), false);
    };
    for event in [PROMPT, RESUME] {
        names(&popup, event, std::process::id());
        assert_eq!(window.text(), before, "another live process");
        popup.step(event, Y, "$!");
        assert_eq!(window.text(), before, "a child of the popup's own Claude");
    }
    popup.end();
    let popup = window.open("t1", 3);
    assert_eq!(popup.started().as_deref(), Some(X));
    // The limit: Eon does not check who sends a report that names the popup's process.
    names(&popup, PROMPT, popup.child.id());
    assert!(window.text().contains(Y));
}

#[test]
fn the_hook_line_is_silent_and_takes_its_input_whatever_the_helper_does() {
    let window = Window::new();
    let popup = window.open("t1", 1);
    let hook = popup.hook(PROMPT);
    assert_eq!(popup.hook(RESUME), hook);
    let folder = hook.iter().position(|word| word == "eon-hook").unwrap() + 1;
    let shell = hook.iter().position(|word| word == "/bin/sh").unwrap();
    let input = MARKER.repeat(20_000);
    let mark = window.path("mark");
    let failing = window.program("failing", "#!/bin/sh\nexit 1\n");
    let marking = window.program("cat", "#!/bin/sh\n: > \"$MARK\"\nexit 1\n");
    let plain = window.program("plain", "");
    fs::set_permissions(&plain, Permissions::from_mode(0o600)).unwrap();
    symlink(on_path("bash"), window.path("sh")).unwrap();
    let trap = format!("{}:/usr/bin:/bin", window.path("").display());
    let environments = [
        ("PLAIN", "1"),
        ("SHELLOPTS", "errexit:verbose:xtrace"),
        ("BASHOPTS", "extdebug"),
        ("BASH_XTRACEFD", "9"),
        // macOS: Bash 3.2 as `sh` cannot unset a function named `[`.
        ("BASH_FUNC_[%%", "() { echo x; }"),
        ("BASH_FUNC_test%%", "() { echo x; }"),
        ("BASH_FUNC_read%%", "() { echo x; }"),
        ("PATH", trap.as_str()),
    ];
    let eon = Path::new(env!("CARGO_BIN_EXE_eon"));
    let absent = window.path("absent");
    let mut turn = 0;
    for shell_program in [PathBuf::from("/bin/sh"), window.path("sh")] {
        for (name, value) in environments {
            let mut check = |helper: &Path, own: Option<&str>| {
                window.link(helper);
                let mut hook = hook.clone();
                hook[shell] = shell_program.to_str().unwrap().into();
                hook[folder] = own.unwrap_or(&hook[folder]).into();
                turn += 1;
                let id = format!("00000000-0000-4000-8000-{turn:012}");
                let mut command = hook_command(&hook, &id, popup.child.id());
                command.env(name, value).env("MARK", &mark);
                run(&mut command, input.as_bytes(), false);
                assert_eq!(window.text().contains(&id), helper == eon && own.is_none());
            };
            for helper in [eon, &absent, &plain, &failing] {
                check(helper, None);
            }
            // The window's folder is gone, or belongs to another user.
            check(&marking, absent.to_str());
            check(&marking, Some("/"));
            assert!(!mark.exists(), "{name}");
        }
    }
    window.link(eon);
    let elapsed = run(&mut hook_command(&hook, Y, popup.child.id()), &[], true);
    assert!((900..5000).contains(&elapsed.as_millis()), "{elapsed:?}");
}

#[test]
fn the_helper_ends_within_its_second_and_creates_nothing() {
    let window = Window::remembers_x();
    let lock = File::open(window.path("runtime/agent-conversations/lock")).unwrap();
    lock.lock().unwrap();
    for _ in 0..2 {
        let elapsed = window.helper("terminal-1.run");
        assert!((900..5000).contains(&elapsed.as_millis()), "{elapsed:?}");
        lock.unlock().unwrap();
    }
    for gone in ["w1.json", "lock"] {
        let gone = window.path("runtime/agent-conversations").join(gone);
        fs::remove_file(&gone).unwrap();
        window.helper("terminal-1.run");
        assert!(!gone.exists());
    }
}

#[test]
#[ignore = "measures time, so the Nix checks run it alone, on Linux in the dev profile too"]
fn the_median_launcher_and_hook_line_take_at_most_20_ms_on_linux() {
    let window = Window::new();
    let popup = window.open("t0", 1);
    let hook = popup.hook(PROMPT);
    window.program("bin/claude.fails", "");
    let mut times = [Vec::new(), Vec::new()];
    for round in 0..200 {
        let started = Instant::now();
        let ended = window.open(&format!("t{round}"), 2 + round).end();
        times[0].push(started.elapsed());
        assert_eq!(ended, (1, String::new()));
        let id = [X, Y][round % 2];
        let mut line = hook_command(&hook, id, popup.child.id());
        times[1].push(run(&mut line, b"{}", false));
        assert!(window.text().contains(id));
    }
    for (what, times) in ["launcher", "hook line"].iter().zip(&mut times) {
        times.sort();
        println!("{what}: median {:?}, 95th {:?}", times[99], times[189]);
        let slow = cfg!(target_os = "linux") && times[99] > Duration::from_millis(20);
        assert!(!slow, "{what}: {times:?}");
    }
}

#[test]
fn a_record_that_cannot_be_written_or_read_never_costs_the_conversation() {
    let window = Window::remembers_x();
    window.open("t1", 2).started();
    let mut other = window.open("t2", 3);
    other.started();
    let [mut resumed, mut new] = [4, 5].map(|number| window.open("t1", number));
    resumed.sees(TRY_AGAIN);
    new.sees(TRY_AGAIN);
    // The folder loses its rights while both questions wait.
    let folder = window.path("runtime/agent-conversations");
    let before = window.text();
    fs::set_permissions(&folder, Permissions::from_mode(0o500)).unwrap();
    resumed.send("\n");
    resumed
        .sees("could not record that it reopens this tab's conversation.\n\nPress Enter to close");
    assert_eq!(resumed.end().0, 1);
    new.send("n");
    assert_eq!(new.started(), None);
    assert!(!new.end().1.contains("--settings"));
    other.step(PROMPT, Y, "$$");
    assert_eq!(window.text(), before);
    fs::set_permissions(&folder, Permissions::from_mode(0o700)).unwrap();

    fs::write(window.record(), "{").unwrap();
    let mut damaged = window.open("t1", 6);
    damaged
        .sees("cannot tell whether this tab's conversation is still open. Enter: start a new one.");
    damaged.send("\n");
    assert_eq!(damaged.started(), None);
    assert!(!damaged.end().1.contains("--settings"));
    assert_eq!(window.text(), "{");
}
