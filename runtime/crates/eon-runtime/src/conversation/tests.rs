use super::*;
use std::collections::HashSet;

const X: usize = 1;
const Y: usize = 2;

fn id(number: usize) -> String {
    format!("00000000-0000-4000-8000-{number:012}")
}

fn conversation(number: usize, unreported: bool) -> Conversation {
    Conversation {
        provider: CLAUDE.into(),
        store: "/store".into(),
        id: id(number),
        unreported,
    }
}

fn launch(tab: usize, number: usize) -> Launch {
    Launch {
        tab: format!("t{tab}"),
        directory: "/work".into(),
        run: Run {
            terminal: format!("terminal-{number}.run"),
            pid: 100 + number as u32,
            start: 1,
            provider: CLAUDE.into(),
            store: "/store".into(),
            id: None,
        },
    }
}

/// A window whose tab 0 remembers X from an ended launch 1.
fn remembers_x() -> Window {
    let mut window = Window::EMPTY;
    let first = launch(0, 1);
    assert_eq!(window.claim(&first, None, |_| Some(true)), Ok(true));
    window.report(&first.run.terminal, first.run.pid, &id(X), |_| Some(true));
    window.runs.clear();
    window
}

/// A conversation by number, with its "not reported" mark.
type Known = Option<(usize, bool)>;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Stage {
    Waiting,
    Created,
    Looked { asked: bool, target: Known },
    Claimed,
    Running,
    Ended,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Seat {
    tab: usize,
    number: usize,
    stage: Stage,
    holds: Option<usize>,
}

/// The state under test beside the walk's own account of it: `created` counts
/// the popups in creation order, and `entries` lists each tab's owner and memory.
#[derive(Clone)]
struct World {
    window: Window,
    created: usize,
    seats: [Seat; 3],
    entries: [Option<(usize, Known)>; 2],
}

impl World {
    fn alive(&self) -> impl Fn(&Run) -> Option<bool> + Copy + use<> {
        let seats = self.seats;
        move |run| {
            Some(seats.iter().any(|seat| {
                run.pid == 100 + seat.number as u32
                    && matches!(seat.stage, Stage::Claimed | Stage::Running)
            }))
        }
    }

    fn held(&self, number: usize) -> bool {
        self.seats.iter().any(|seat| seat.holds == Some(number))
    }

    fn seated(&self, index: usize, stage: Stage) -> Self {
        let mut next = self.clone();
        next.seats[index].stage = stage;
        if stage == Stage::Ended {
            next.seats[index].holds = None;
        }
        next
    }

    /// The claim of `seat` for `target`, also as one whose publishing fails.
    fn claims(&self, index: usize, target: Known) -> [Self; 2] {
        let (seat, mut next) = (self.seats[index], self.seated(index, Stage::Claimed));
        let entry = self.entries[seat.tab];
        let allowed = entry.is_none_or(|(owner, _)| seat.number > owner)
            && target.is_none_or(|(number, _)| {
                entry.is_some_and(|(_, known)| known == target) && !self.held(number)
            });
        let wanted = target.map(|(number, mark)| conversation(number, mark));
        let launch = launch(seat.tab, seat.number);
        let alive = next.alive();
        let claim = next.window.claim(&launch, wanted.as_ref(), alive);
        assert_eq!(claim.is_ok(), allowed);
        let failed = self.seated(index, Stage::Ended);
        if !allowed {
            assert!(next.window == self.window, "a refused claim");
            next = failed.clone();
        } else {
            let known = target.map(|(number, _)| (number, true));
            next.seats[index].holds = target.map(|(number, _)| number);
            next.entries[seat.tab] =
                Some((seat.number, known.or(entry.and_then(|(_, known)| known))));
        }
        [next, failed]
    }

    fn reports(&self, index: usize, number: usize) -> Self {
        let (seat, mut next) = (self.seats[index], self.clone());
        let Run { terminal, pid, .. } = launch(seat.tab, seat.number).run;
        let window = &mut next.window;
        window.report(&terminal, 999, &id(number), |_| Some(true));
        assert!(*window == self.window, "a report by another process");
        window.report(&terminal, pid, &id(number), self.alive());
        if seat.stage == Stage::Running {
            next.seats[index].holds = Some(number);
            if let Some((owner, known)) = &mut next.entries[seat.tab]
                && *owner == seat.number
            {
                *known = Some((number, false));
            }
        }
        next
    }

    /// Every next step of one popup. Answering shares nothing, so it goes with
    /// its claim or its end, and a parked popup or a lost report is no step.
    fn steps(&self, index: usize) -> Vec<Self> {
        let seat = self.seats[index];
        match seat.stage {
            Stage::Waiting => {
                let mut next = self.seated(index, Stage::Created);
                next.created += 1;
                next.seats[index].number = next.created;
                vec![next]
            }
            Stage::Created => {
                let known = self.entries[seat.tab].and_then(|(_, known)| known);
                let expected = match known {
                    Some((number, _)) if self.held(number) => (Some(OPEN), None),
                    Some((_, true)) => (Some(UNREPORTED), known),
                    known => (None, known),
                };
                let launch = launch(seat.tab, seat.number);
                let (question, target) = self.window.look(&launch, self.alive());
                let wanted = expected.1.map(|(number, mark)| conversation(number, mark));
                assert_eq!((question, target), (expected.0, wanted));
                let (asked, target) = (question.is_some(), expected.1);
                vec![self.seated(index, Stage::Looked { asked, target })]
            }
            Stage::Looked { asked, target } => {
                let mut next = self.claims(index, target).to_vec();
                if asked && target.is_some() {
                    next.extend(self.claims(index, None));
                }
                next
            }
            Stage::Claimed => vec![
                self.seated(index, Stage::Running),
                self.seated(index, Stage::Ended),
            ],
            Stage::Running => vec![
                self.reports(index, X),
                self.reports(index, Y),
                self.seated(index, Stage::Ended),
            ],
            Stage::Ended => vec![self.reports(index, Y)],
        }
    }

    /// Closing a tab, or dropping its entry at the limit.
    fn forgets(&self, tab: usize) -> Self {
        let mut next = self.clone();
        let name = format!("t{tab}");
        next.window.remembered.retain(|entry| entry.tab != name);
        next.entries[tab] = None;
        next
    }

    fn check(&self) {
        for (tab, entry) in self.entries.iter().enumerate() {
            let index = self.window.position(&launch(tab, 0));
            let found = index.map(|index| &self.window.remembered[index]);
            let expected = entry.map(|(owner, known)| Entry {
                tab: format!("t{tab}"),
                directory: "/work".into(),
                owner: format!("terminal-{owner}.run"),
                conversation: known.map(|(number, mark)| conversation(number, mark)),
            });
            assert_eq!(found, expected.as_ref());
        }
        for number in [X, Y] {
            let known = conversation(number, false);
            let live = self.window.holders(&known).map(self.alive());
            let live = live.filter(|state| *state == Some(true)).count();
            let seats = self.seats.iter().map(|seat| seat.holds);
            assert_eq!(live, seats.filter(|held| *held == Some(number)).count());
        }
    }
}

/// The laws of EON-C10 over every order of the steps of three popups in two tabs.
#[test]
fn every_order_keeps_one_view_and_the_latest_launch() {
    let seat = |tab| Seat {
        tab,
        number: 0,
        stage: Stage::Waiting,
        holds: None,
    };
    let mut open = vec![World {
        window: remembers_x(),
        created: 1,
        seats: [seat(0), seat(0), seat(1)],
        entries: [Some((1, Some((X, false)))), None],
    }];
    let mut seen = HashSet::new();
    while let Some(world) = open.pop() {
        world.check();
        if seen.insert((world.seats, world.entries)) {
            open.extend((0..3).flat_map(|index| world.steps(index)));
            open.extend((0..2).map(|tab| world.forgets(tab)));
        }
    }
    assert!(seen.len() > 1000, "{}", seen.len());
}

#[test]
fn a_live_or_unknown_holder_asks_first_and_never_resumes() {
    let mut window = remembers_x();
    let mut elsewhere = launch(1, 2);
    elsewhere.run.store = "/another/store".into();
    assert_eq!(window.claim(&elsewhere, None, |_| Some(true)), Ok(true));
    let Run { terminal, pid, .. } = &elsewhere.run;
    window.report(terminal, *pid, &id(X), |_| Some(true));
    window.remembered[0].conversation = Some(conversation(X, true));

    let next = launch(0, 3);
    let marked = conversation(X, true);
    assert_eq!(window.look(&next, |_| Some(true)), (Some(OPEN), None));
    assert_eq!(window.look(&next, |_| None), (Some(UNKNOWN), None));
    let ended = window.look(&next, |_| Some(false));
    assert_eq!(ended, (Some(UNREPORTED), Some(marked.clone())));
    for (state, free) in [(Some(true), false), (None, false), (Some(false), true)] {
        let claim = window.clone().claim(&next, Some(&marked), |_| state);
        assert_eq!(claim, if free { Ok(true) } else { Err(CHANGED) });
    }

    // A process number in use again is another process.
    let mut own = launch(0, 4).run;
    own.pid = process::id();
    assert_eq!(alive(&own), Some(false));
    own.start = eon_process::process_info(own.pid).unwrap().unwrap().start;
    assert_eq!(alive(&own), Some(true));
}

#[test]
fn another_folder_or_store_starts_new() {
    let window = remembers_x();
    for (folder, store) in [("/elsewhere", "/store"), ("/work", "/elsewhere")] {
        let mut other = launch(0, 2);
        (other.directory, other.run.store) = (folder.into(), store.into());
        assert_eq!(window.look(&other, |_| Some(false)), (None, None));
    }
}

#[test]
fn resume_uses_the_store_at_launch_even_after_another_report() {
    use std::os::unix::fs::symlink;

    let root = crate::test_support::TempDir::new();
    let launch_in = |number, store: &Path| {
        let mut popup = launch(0, number);
        popup.run.store = launch_store(store.into());
        popup
    };
    let claim = |first: &Launch| {
        let mut window = Window::EMPTY;
        assert_eq!(window.claim(first, None, |_| Some(true)), Ok(true));
        window
    };
    let report = |window: &mut Window, first: &Launch| {
        window.report(&first.run.terminal, first.run.pid, &id(X), |_| Some(true));
    };
    let resumed = |window: &Window, store: &Path| {
        let (_, target) = window.look(&launch_in(2, store), |_| Some(false));
        target.map(|conversation| conversation.id)
    };
    let missing = root.join("missing");
    let first = launch_in(1, &missing);
    let mut window = claim(&first);
    report(&mut window, &first);
    assert_eq!(resumed(&window, &missing), Some(id(X)));
    assert_eq!(resumed(&window, &root.join("also-missing")), None);

    let a = root.join("a");
    let b = root.join("b");
    let link = root.join("store");
    let alias = root.join("alias");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    symlink(&a, &link).unwrap();
    symlink(&a, &alias).unwrap();

    let created = alias.join("claude");
    let first = launch_in(1, &created);
    let mut window = claim(&first);
    fs::create_dir(&created).unwrap();
    report(&mut window, &first);
    assert_eq!(resumed(&window, &created), Some(id(X)));

    let first = launch_in(1, &link);
    let mut window = claim(&first);
    report(&mut window, &first);
    let mut unchanged = window.clone();
    report(&mut unchanged, &first);
    assert_eq!(unchanged, window);
    assert_eq!(resumed(&window, &link), Some(id(X)));
    assert_eq!(resumed(&window, &alias), Some(id(X)));
    fs::remove_file(&link).unwrap();
    symlink(&b, &link).unwrap();
    report(&mut window, &first);
    assert_eq!(resumed(&window, &link), None);
}

#[test]
fn the_entry_limit_drops_only_what_no_live_agent_owns_or_holds() {
    let live = |_: &Run| Some(true);
    let mut window = Window::EMPTY;
    for number in 1..=MAX_REMEMBERED {
        assert_eq!(window.claim(&launch(number, number), None, live), Ok(true));
    }
    let full = window.clone();
    assert_eq!(window.claim(&launch(65, 65), None, live), Ok(false));
    assert_eq!(window, full, "a start without room is unrecorded");

    // The owners of tabs 1 and 2 have ended, and tab 3's pane shows tab 1's conversation.
    window.remembered[0].conversation = Some(conversation(X, false));
    window.runs[2].id = Some(id(X));
    window.runs.drain(..2);
    assert_eq!(window.claim(&launch(65, 65), None, live), Ok(true));
    assert_eq!(window.remembered.len(), MAX_REMEMBERED);
    assert_eq!(window.position(&launch(1, 0)), Some(0));
    assert_eq!(window.position(&launch(2, 0)), None);
}

#[test]
fn a_late_claim_or_report_never_takes_the_tab_back() {
    let live = |_: &Run| Some(true);
    let (older, waiting, newer) = (launch(0, 2), launch(0, 3), launch(0, 4));
    let reports_y =
        |window: &mut Window| window.report(&older.run.terminal, older.run.pid, &id(Y), live);

    // The older run reports between the look and the claim of a resume, asked or not.
    for unreported in [false, true] {
        let mut window = remembers_x();
        assert_eq!(window.claim(&older, None, live), Ok(true));
        window.remembered[0].conversation = Some(conversation(X, unreported));
        let (_, target) = window.look(&waiting, live);
        assert_eq!(target, Some(conversation(X, unreported)));
        reports_y(&mut window);
        assert_eq!(window.claim(&waiting, target.as_ref(), live), Err(CHANGED));
        let kept = &window.remembered[0].conversation;
        assert_eq!(kept, &Some(conversation(Y, false)));
    }

    // A newer popup ends without a prompt while the older pane reports.
    let mut window = remembers_x();
    assert_eq!(window.claim(&older, None, live), Ok(true));
    assert_eq!(window.claim(&newer, None, live), Ok(true));
    reports_y(&mut window);
    let next = window.look(&launch(0, 5), live);
    assert_eq!(next, (None, Some(conversation(X, false))));

    // The entry goes at the limit while a popup waits at its question.
    window.remembered.clear();
    let target = conversation(X, true);
    assert_eq!(window.claim(&waiting, Some(&target), live), Err(CHANGED));
    assert_eq!(window.claim(&waiting, None, live), Ok(true));
}

#[test]
fn a_panic_in_the_helper_prints_nothing() {
    const PROBE: &str = "EON_TEST_HELPER_PANIC";
    if env::var_os(PROBE).is_some() {
        return quietly(|| panic!("prompt-marker"));
    }
    let name = "conversation::tests::a_panic_in_the_helper_prints_nothing";
    let mut probe = Command::new(env::current_exe().unwrap());
    probe.args(["--exact", name, "--nocapture"]).env(PROBE, "1");
    let output = probe.output().unwrap();
    let text = String::from_utf8([output.stdout, output.stderr].concat()).unwrap();
    let ran = output.status.success() && text.contains("1 passed");
    let silent = !text.contains("marker") && !text.contains("panicked");
    assert!(ran && silent, "{text}");
}
