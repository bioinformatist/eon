use super::*;
use crate::test_support::TempDir;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::time::Duration;

thread_local! {
    pub(super) static REPLACE_AFTER_READ: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

#[test]
fn saved_and_window_readers_require_their_own_envelope() {
    let (checkpoint, _) = sample();
    let bytes = fixture("same");
    assert!(Checkpoint::decode(&bytes, &checkpoint.header, &["update"]).is_err());
    assert!(Checkpoint::decode_saved(&checkpoint.encode().unwrap(), ID).is_err());
    assert!(Checkpoint::decode_saved(&bytes, &"b".repeat(48)).is_err());
    let mut raw = Checkpoint::decode(&bytes, &checkpoint.header, &["saved"]).unwrap();
    let rejects = |record: &Checkpoint| {
        assert!(Checkpoint::decode_saved(&record.encode().unwrap(), ID).is_err());
    };
    raw.sections[0].required = false;
    rejects(&raw);
    raw.sections[0].required = true;
    for (offset, value) in [(7, 2), (22, 32), (23, 2), (24, 2)] {
        let mut bad = raw.clone();
        bad.sections[0].payload[offset] = value;
        rejects(&bad);
    }
    raw.sections[0].payload.push(1);
    rejects(&raw);
}

#[test]
fn saved_metadata_rejects_whitespace_and_controls() {
    let (checkpoint, saved) = sample();
    for (group, boot) in [("bad group", "boot"), ("group", "bad\x01")] {
        let bad = Saved {
            group: group.into(),
            boot: boot.into(),
            ..saved.clone()
        };
        assert!(checkpoint.clone().encode_saved(ID, &bad).is_err());
    }
}

#[test]
fn saved_sessions_require_a_complete_pane_selection_and_confirmed_unique_runs() {
    use crate::checkpoint::{Popup, RunKind};
    let (checkpoint, saved) = sample();
    let reject = |edit: fn(&mut Checkpoint)| {
        let mut bad = checkpoint.clone();
        edit(&mut bad);
        let mut raw = Checkpoint::decode(&fixture("same"), &checkpoint.header, &["saved"]).unwrap();
        raw.core = bad.core.clone();
        assert!(Checkpoint::decode_saved(&raw.encode().unwrap(), ID).is_err());
        assert!(bad.encode_saved(ID, &saved).is_err());
    };
    reject(|c| c.core.shown_session = Some("s1".into()));
    reject(|c| c.core.sessions[0].active_tab = None);
    reject(|c| {
        c.core.sessions[0].tabs.clear();
        c.core.sessions[0].active_tab = None;
    });
    reject(|c| c.core.sessions[0].tabs[0].selected_pane = None);
    reject(|c| {
        let tab = &mut c.core.sessions[0].tabs[0];
        tab.columns.clear();
        tab.selected_pane = None;
    });
    reject(|c| c.core.sessions[0].tabs[0].columns[0].panes[0].run.kind = RunKind::StartIntent);
    reject(|c| {
        c.core.terminal_id_high_water = 2;
        let panes = &mut c.core.sessions[0].tabs[0].columns[0].panes;
        let mut pane = panes[0].clone();
        pane.id = "p2".into();
        pane.run.terminal_id = "terminal-2".into();
        panes.push(pane);
    });
    reject(|c| {
        c.core.terminal_id_high_water = 2;
        let tab = &mut c.core.sessions[0].tabs[0];
        let mut run = tab.columns[0].panes[0].run.clone();
        run.terminal_id = "terminal-2".into();
        run.run_id = "other".into();
        tab.popups.push(Popup {
            id: "u1".into(),
            entry: "files".into(),
            label: "Files".into(),
            launch_directory: b"/".to_vec(),
            run,
        });
    });
}

const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

pub(crate) fn fixture(name: &str) -> Vec<u8> {
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/state-corpus/layouts");
    let hex = fs::read_to_string(corpus.join(format!("{name}.hex"))).unwrap();
    hex.lines()
        .flat_map(|line| {
            (0..line.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&line[i..i + 2], 16).unwrap())
        })
        .collect()
}

pub(crate) fn sample() -> (Checkpoint, Saved) {
    Checkpoint::decode_saved(&fixture("same"), ID).unwrap()
}

#[test]
fn three_tabs_six_panes_file_size() {
    let root = TempDir::private();
    let (mut checkpoint, saved) = sample();
    let core = &mut checkpoint.core;
    core.terminal_id_high_water = 6;
    let tabs = &mut core.sessions[0].tabs;
    tabs.resize(3, tabs[0].clone());
    for (index, tab) in tabs.iter_mut().enumerate() {
        tab.id = format!("t{}", index + 1);
        let column = &mut tab.columns[0];
        column.panes.push(column.panes[0].clone());
        for (offset, pane) in column.panes.iter_mut().enumerate() {
            let n = index * 2 + offset + 1;
            pane.id = format!("p{n}");
            pane.run.terminal_id = format!("terminal-{n}");
            pane.run.run_id = format!("run-{n}");
        }
        column.expanded = column.panes[0].id.clone();
        tab.selected_pane = Some(column.expanded.clone());
    }
    save(&root, ID, checkpoint, saved, deadline())
        .unwrap()
        .unwrap();
    let size = fs::metadata(root.join(format!("{ID}{SUFFIX}")))
        .unwrap()
        .len();
    println!("EONR 3 tabs and 6 panes: {size} bytes");
    assert_eq!(size, 476);
}

#[test]
fn saved_versions_block_publication() {
    let root = TempDir::private();
    let path = root.join(format!("{ID}{SUFFIX}"));
    let (checkpoint, saved) = sample();
    assert_eq!(
        checkpoint.clone().encode_saved(ID, &saved).unwrap(),
        fixture("same")
    );
    let mut zero = fixture("same");
    zero[4] = 0;
    let mut oversized = fixture("newer");
    oversized.resize(MAX_BYTES + 1, 0);
    for (bytes, issue) in [
        (fixture("newer"), Issue::Newer),
        (fixture("required"), Issue::Newer),
        (fixture("corrupt"), Issue::Damaged),
        (zero, Issue::Damaged),
        (oversized, Issue::Damaged),
    ] {
        private_file::publish(&path, &bytes).unwrap();
        let expected = format!("ps-{ID}: {issue:?}");
        assert_eq!(list(&root, |_, r| r.unwrap_err()).unwrap(), [issue]);
        let error = save(&root, ID, checkpoint.clone(), saved.clone(), deadline()).unwrap_err();
        assert_eq!(error.to_string(), expected);
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}

#[test]
fn saved_rewrite_keeps_optional_bytes() {
    let root = TempDir::private();
    let path = root.join(format!("{ID}{SUFFIX}"));
    let (checkpoint, mut saved) = sample();
    private_file::publish(&path, &fixture("optional")).unwrap();
    let held = File::open(&path).unwrap();
    let identity = socket_identity_from(&held.metadata().unwrap());
    saved.time += 1;
    let mut diagnostic = checkpoint.clone();
    diagnostic.header.namespace = "/other".into();
    save(&root, ID, diagnostic, saved.clone(), deadline())
        .unwrap()
        .unwrap();
    private_file::revalidate(&path, Some(identity)).unwrap();
    saved.shown = !saved.shown;
    save(&root, ID, checkpoint, saved.clone(), deadline())
        .unwrap()
        .unwrap();
    let rewritten = fs::read(&path).unwrap();
    let (changed, actual) = Checkpoint::decode_saved(&rewritten, ID).unwrap();
    assert_eq!(actual, saved);
    assert_eq!(changed.sections.len(), 1);
    let optional = &fixture("optional")[fixture("same").len()..];
    assert!(
        rewritten
            .windows(optional.len())
            .any(|bytes| bytes == optional)
    );
}

#[test]
fn bad_entries_do_not_hide_a_readable_peer() {
    let root = TempDir::private();
    let file = |s: &str| root.join(format!("{}{SUFFIX}", s.repeat(48)));
    private_file::publish(&file("a"), &fixture("same")).unwrap();
    symlink(file("a"), file("b")).unwrap();
    crate::fixtures::make_fifo(&file("c"));
    let (mut checkpoint, saved) = sample();
    let id = "d".repeat(48);
    checkpoint.core.sessions[0].persistent_id = Some(id.clone());
    save(&root, &id, checkpoint, saved, deadline())
        .unwrap()
        .unwrap();
    for permissions in [0, 0o644] {
        mode(&file("d"), permissions);
        let rows = list(&root, |_, entry| entry.map(|_| ())).unwrap();
        assert_eq!(rows[0], Ok(()));
        assert_eq!(rows.len(), 4);
        assert!(rows[1..].iter().all(|r| *r == Err(Issue::Damaged)));
    }
}

#[test]
fn writers_serialize_and_a_failed_write_keeps_the_previous_file() {
    let root = TempDir::private();
    let write = |id: &str, position| {
        let (mut checkpoint, mut saved) = sample();
        checkpoint.core.sessions[0].persistent_id = Some(id.into());
        saved.position = position;
        save(&root, id, checkpoint, saved, deadline())
    };
    let other = "b".repeat(48);
    let start = std::sync::Barrier::new(2);
    for id in [other.as_str(), ID] {
        std::thread::scope(|scope| {
            for (id, position) in [(ID, 2), (id, 3)] {
                let start = &start;
                let write = &write;
                scope.spawn(move || {
                    start.wait();
                    write(id, position).unwrap().unwrap();
                });
            }
        });
    }
    let rows = list(&root, |id, record| {
        record.unwrap();
        id
    })
    .unwrap();
    assert_eq!(rows, [ID, &other]);
    assert_eq!(fs::read_dir(&root).unwrap().count(), 3);
    let path = root.join(format!("{ID}{SUFFIX}"));
    let old = fs::read(&path).unwrap();
    let temp = root.join(format!(".{ID}{SUFFIX}.tmp"));
    fs::create_dir(&temp).unwrap();
    let (checkpoint, mut saved) = sample();
    saved.position = 1;
    let change = || save(&root, ID, checkpoint.clone(), saved.clone(), deadline());
    assert!(change().is_err());
    assert_eq!(fs::read(&path).unwrap(), old);
    fs::remove_dir(&temp).unwrap();
    private_file::create(&temp).unwrap();
    change().unwrap().unwrap();
    assert!(!temp.exists());
    assert_ne!(fs::read(&path).unwrap(), old);
}

#[test]
fn open_record_survives_replacement_and_removal() {
    let root = TempDir::private();
    let path = root.join(format!("{ID}{SUFFIX}"));
    private_file::publish(&path, &fixture("same")).unwrap();
    let first = File::open(&path).unwrap();
    private_file::publish(&path, &fixture("optional")).unwrap();
    let before_rename = Folder::read_open(ID, first).unwrap();
    assert!(before_rename.checkpoint.sections.is_empty());
    let second = File::open(&path).unwrap();
    fs::remove_file(&path).unwrap();
    let before_removal = Folder::read_open(ID, second).unwrap();
    assert_eq!(before_removal.checkpoint.sections.len(), 1);
}

#[test]
fn publication_checks_the_read_identity_and_reports_uncertain_sync() {
    let root = TempDir::private();
    let folder = Folder::create(&root).unwrap();
    let path = root.join(format!("{ID}{SUFFIX}"));
    let publish = |entry, bytes: &[u8]| {
        private_file::publish_checked(&path, bytes, false, Some((folder.identity, entry)), |_| {
            Err(io::Error::other("directory sync"))
        })
    };
    assert!(publish(None, &fixture("same")).unwrap().is_err());
    assert!(publish(None, b"stale").is_err());
    assert_eq!(fs::read(&path).unwrap(), fixture("same"));
    let (checkpoint, mut saved) = sample();
    saved.shown = false;
    REPLACE_AFTER_READ.set(true);
    assert!(save(&root, ID, checkpoint, saved, deadline()).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"replacement");
}

fn mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn missing_and_unsafe_folders_are_distinct() {
    let root = TempDir::private();
    let path = root.join("layouts");
    let id = "a".repeat(48);
    assert!(list(&path, |_, _| ()).unwrap().is_empty());
    for target in [None, Some(id.as_str())] {
        assert!(discard(&path, target, deadline()).unwrap().is_empty());
    }
    assert!(!path.exists());
    fs::create_dir(&path).unwrap();
    mode(&path, 0o755);
    for link in [false, true] {
        if link {
            fs::remove_dir(&path).unwrap();
            symlink(&root, &path).unwrap();
        }
        assert!(list(&path, |_, _| ()).is_err());
        assert!(discard(&path, None, deadline()).is_err());
        let (checkpoint, saved) = sample();
        assert!(save(&path, ID, checkpoint, saved, deadline()).is_err());
    }
}

#[test]
fn discard_preflights_all_ids_and_unlinks_only_owned_regular_files() {
    let root = TempDir::private();
    let path = root.join("layouts");
    Folder::create(&path).unwrap();
    let [a, b, c] = ["a", "b", "c"].map(|s| s.repeat(48));
    let file = |id: &str| path.join(format!("{id}{SUFFIX}"));
    let other = path.join(format!("{a}.v2.eonr"));
    fs::write(&other, b"keep").unwrap();
    fs::write(file("not-an-id"), b"keep").unwrap();
    for id in [&a, &b] {
        fs::write(file(id), b"broken").unwrap();
        mode(&file(id), 0);
    }
    symlink(&other, file(&c)).unwrap();
    for target in [Some(c.as_str()), None] {
        let error = discard(&path, target, deadline()).unwrap_err();
        assert!(error.to_string().contains(&c));
        assert!(file(&a).exists() && file(&b).exists() && file(&c).is_symlink());
    }
    fs::remove_file(file(&c)).unwrap();
    fs::write(file(&c), b"bad").unwrap();
    assert_eq!(discard(&path, Some(&b), deadline()).unwrap(), [b.as_str()]);
    assert!(discard(&path, Some(&b), deadline()).unwrap().is_empty());
    assert_eq!(discard(&path, None, deadline()).unwrap(), [a, c]);
    assert_eq!(fs::read(other).unwrap(), b"keep");
    assert_eq!(fs::read(file("not-an-id")).unwrap(), b"keep");
    assert!(path.join(".lock").is_file());
    assert_eq!(fs::read_dir(path).unwrap().count(), 3);
}

#[test]
fn lock_has_a_deadline_and_rechecks_the_folder() {
    let root = TempDir::private();
    let path = root.join("layouts");
    let folder = Folder::create(&path).unwrap();
    let held = folder.lock(deadline()).unwrap();
    let error = folder.lock(Instant::now()).err().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    drop(held);
    fs::rename(&path, root.join("old")).unwrap();
    Folder::create(&path).unwrap();
    assert!(folder.lock(deadline()).is_err());
}
