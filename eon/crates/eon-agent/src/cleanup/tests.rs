use super::*;
use std::fs as disk;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::ExitStatusExt;

fn status(uid: u32, state: &str) -> String {
    format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}\nState:\t{state}\n")
}

struct Fixture {
    temp: tempfile::TempDir,
    config: Config,
    options: Options,
    proc: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        disk::create_dir(base.join("agents")).unwrap();
        disk::create_dir(base.join("proc")).unwrap();
        let config = Self::config(base);
        let proc = base.join("proc");
        Self {
            temp,
            config,
            options: Options {
                name: "a".into(),
                bead: Some("task-1".into()),
                ..Options::default()
            },
            proc,
        }
    }
    fn config(base: &Path) -> Config {
        let mut config = Config::parse(include_str!("../../config.example.toml"), "rota").unwrap();
        config.state_file = base.join("state/last");
        config.log_file = base.join("state/log");
        config.projects.clear();
        config.projects.insert(
            "alpha".into(),
            Project {
                repo: base.into(),
                agents_root: base.join("agents"),
                done: Some(Done {
                    command: vec![
                        "printf".into(),
                        "{\"status\":\"closed\",\"bead\":\"{bead}\"}".into(),
                    ],
                    pointers: vec!["/status".into()],
                    equals: "closed".into(),
                }),
                max: None,
                roles: Default::default(),
                backends: Default::default(),
            },
        );
        config.cleanup.store_prefixes = vec!["/fictional/store".into()];
        config
    }
    fn root(&self) -> PathBuf {
        self.temp.path().join("agents")
    }
    fn target(&self, relative: &str) -> PathBuf {
        let path = self.root().join(relative);
        disk::create_dir_all(path.join("debug/deps")).unwrap();
        disk::write(path.join(TAG), SIGNATURE).unwrap();
        disk::write(path.join("debug/deps/output"), b"build output").unwrap();
        path
    }
    fn process(&self, pid: u32, cwd: &Path, exe: &Path, env: &[u8]) {
        let path = self.proc.join(pid.to_string());
        disk::create_dir(&path).unwrap();
        disk::write(
            path.join("status"),
            status(rustix::process::geteuid().as_raw(), "S"),
        )
        .unwrap();
        symlink(cwd, path.join("cwd")).unwrap();
        symlink(exe, path.join("exe")).unwrap();
        disk::write(path.join("environ"), env).unwrap();
        disk::create_dir(path.join("fd")).unwrap();
        disk::write(path.join("maps"), b"").unwrap();
    }
    fn during_done(&mut self, action: &str) {
        let project = self.config.projects.get_mut("alpha").unwrap();
        project.done.as_mut().unwrap().command = vec![
            "sh".into(),
            "-ec".into(),
            format!(r#"cd agents && {action} && echo '{{"status":"closed"}}'"#),
        ];
    }
    fn run(&self) -> (io::Result<u8>, Report) {
        let name = self.options.project.as_deref().unwrap_or("alpha");
        let project = &self.config.projects[name];
        let mut report = Report {
            name: self.options.name.clone(),
            project: name.into(),
            bead: self.options.bead.clone(),
            dry_run: self.options.dry_run,
            target_only: self.options.target_only,
            done: "not checked".into(),
            error: None,
            freed_bytes: 0,
            paths: Vec::new(),
        };
        let result = execute(
            &self.config,
            project,
            &self.options,
            &self.proc,
            &mut report,
        );
        (result, report)
    }
}

fn hook(f: impl FnMut(&str) -> io::Result<()> + 'static) {
    fs::HOOK.with_borrow_mut(|h| *h = Some(Box::new(f)));
}
fn clear_hook() {
    fs::HOOK.with_borrow_mut(|h| *h = None);
}

fn age(path: &Path, seconds: i64) {
    if path.is_dir() && !path.is_symlink() {
        for entry in disk::read_dir(path).unwrap() {
            age(&entry.unwrap().path(), seconds);
        }
    }
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds as u64);
    disk::File::open(path)
        .unwrap()
        .set_times(disk::FileTimes::new().set_modified(time))
        .unwrap();
}

#[test]
fn evidence_and_tagged_targets() {
    let f = Fixture::new();
    let target = f.target("a-target");
    f.target("a-work/target");
    let work = f.root().join("a-work");
    disk::create_dir(work.join("nested")).unwrap();
    let large = vec![42; 2_000_000];
    disk::write(work.join("large"), &large).unwrap();
    disk::write(work.join("nested/evidence"), b"proof").unwrap();
    disk::set_permissions(
        work.join("nested/evidence"),
        disk::Permissions::from_mode(0o444),
    )
    .unwrap();
    disk::hard_link(work.join("nested/evidence"), work.join("hardlink")).unwrap();
    symlink("/fictional/store/build", work.join("store")).unwrap();
    symlink("/fictional/store2/build", work.join("other")).unwrap();
    symlink("/fictional/store/../evidence", work.join("traversal")).unwrap();
    disk::create_dir(f.root().join("a")).unwrap();
    disk::write(f.root().join("a/untouched"), b"source").unwrap();
    for name in [
        "a-prompt.md",
        "a-launch.sh",
        "a-prompt-notes.md",
        "a-launchpad-launch.sh",
    ] {
        disk::write(f.root().join(name), b"keep exact names").unwrap();
    }
    disk::set_permissions(
        target.join("debug/deps"),
        disk::Permissions::from_mode(0o555),
    )
    .unwrap();
    let (result, report) = f.run();
    assert_eq!(result.unwrap(), 0);
    assert!(!target.exists());
    assert!(!work.join("target").exists());
    assert_eq!(disk::read(work.join("large")).unwrap(), large);
    assert_eq!(disk::read(work.join("nested/evidence")).unwrap(), b"proof");
    assert_eq!(disk::read(work.join("hardlink")).unwrap(), b"proof");
    assert_eq!(disk::read(f.root().join("a/untouched")).unwrap(), b"source");
    assert!(!work.join("store").is_symlink());
    assert!(work.join("other").is_symlink());
    assert!(work.join("traversal").is_symlink());
    assert!(!f.root().join("a-prompt.md").exists());
    assert!(!f.root().join("a-launch.sh").exists());
    assert!(f.root().join("a-prompt-notes.md").exists());
    assert!(f.root().join("a-launchpad-launch.sh").exists());
    assert_eq!(
        report.freed_bytes,
        report
            .paths
            .iter()
            .filter(|p| p.outcome == "removed")
            .map(|p| p.bytes)
            .sum::<u64>()
    );
    assert!(report.freed_bytes > 0);
}

#[test]
fn unsafe_targets_and_symlinked_tags_are_kept() {
    let mut kept = Vec::new();
    for kind in [
        "missing",
        "wrong",
        "symlink",
        "directory",
        "target_link",
        "target_file",
        "work_link",
    ] {
        let f = Fixture::new();
        let target = f.target("a-target");
        let outside = f.temp.path().join("outside");
        disk::create_dir(&outside).unwrap();
        disk::write(outside.join(TAG), SIGNATURE).unwrap();
        disk::write(outside.join("evidence"), b"keep").unwrap();
        match kind {
            "missing" => disk::remove_file(target.join(TAG)).unwrap(),
            "wrong" => disk::write(target.join(TAG), b"wrong").unwrap(),
            "symlink" => {
                disk::remove_file(target.join(TAG)).unwrap();
                symlink(outside.join(TAG), target.join(TAG)).unwrap();
            }
            "directory" => {
                disk::remove_file(target.join(TAG)).unwrap();
                disk::create_dir(target.join(TAG)).unwrap();
            }
            "target_link" => {
                disk::remove_dir_all(&target).unwrap();
                symlink(&outside, &target).unwrap();
                f.target("a-work/target");
            }
            "target_file" => {
                disk::remove_dir_all(&target).unwrap();
                disk::write(&target, b"evidence").unwrap();
            }
            "work_link" => {
                symlink(&outside, f.root().join("a-work")).unwrap();
            }
            _ => unreachable!(),
        }
        assert_eq!(f.run().0.unwrap(), 3, "{kind}");
        assert_eq!(disk::read(outside.join("evidence")).unwrap(), b"keep");
        let (link, tagged) = match kind {
            "target_link" => ("a-target", "a-work/target"),
            "work_link" => ("a-work", "a-target"),
            _ => continue,
        };
        assert_eq!(disk::read_link(f.root().join(link)).unwrap(), outside);
        if f.root().join(tagged).try_exists().unwrap() {
            kept.push(tagged);
        }
    }
    assert!(kept.is_empty(), "kept tagged targets: {kept:?}");
    let f = Fixture::new();
    f.target("a-target");
    let alias = f.temp.path().join("alias");
    symlink(f.root(), &alias).unwrap();
    assert!(Dir::absolute(&alias).is_err());
}

#[test]
fn live_session_in_both_modes_and_all_locations() {
    for target_only in [false, true] {
        for location in [
            "worktree",
            "work",
            "target",
            "exe",
            "absolute",
            "relative",
            "alias",
            "alias_missing",
            "cwd_alias",
        ] {
            let mut f = Fixture::new();
            f.options.target_only = target_only;
            let target = f.target("a-target");
            let work = f.root().join("a-work");
            disk::create_dir(&work).unwrap();
            let wt = f.root().join("a");
            disk::create_dir(&wt).unwrap();
            let mut cwd = f.temp.path().to_path_buf();
            let mut exe = PathBuf::from("/fictional/bin/agent");
            let mut env = Vec::new();
            match location {
                "worktree" => cwd = wt,
                "work" => cwd = work,
                "target" => cwd = target.clone(),
                "exe" => exe = target.join("binary"),
                "absolute" => env = format!("CARGO_TARGET_DIR={}\0", target.display()).into_bytes(),
                "relative" => {
                    cwd = f.root();
                    env = b"CARGO_TARGET_DIR=a-target\0".to_vec();
                }
                "alias" | "alias_missing" => {
                    let alias = f.temp.path().join("alias");
                    symlink(&target, &alias).unwrap();
                    let path = if location == "alias_missing" {
                        alias.join("not-created-yet")
                    } else {
                        alias
                    };
                    env = format!("CARGO_TARGET_DIR={}\0", path.display()).into_bytes();
                }
                "cwd_alias" => {
                    let alias = f.temp.path().join("alias");
                    symlink(&target, &alias).unwrap();
                    cwd = alias.join("debug/deps");
                }
                _ => unreachable!(),
            }
            f.process(4242, &cwd, &exe, &env);
            assert_eq!(f.run().0.unwrap(), 3, "{target_only} {location}");
            assert!(target.join(TAG).exists());
            assert!(target.join("debug/deps/output").exists());
        }
    }
}

#[test]
fn own_traversal_descriptors_do_not_block_cleanup_or_dry_run() {
    use std::os::fd::AsRawFd;
    for target_only in [false, true] {
        for dry_run in [false, true] {
            let mut f = Fixture::new();
            f.options.target_only = target_only;
            f.options.dry_run = dry_run;
            let target = f.target("a-work/target");
            let work = f.root().join("a-work");
            symlink("/fictional/store/output", work.join("result")).unwrap();
            let held = disk::File::open(&work).unwrap();
            assert_eq!(
                disk::read_link(format!("/proc/self/fd/{}", held.as_raw_fd())).unwrap(),
                work
            );
            symlink(
                format!("/proc/{}", std::process::id()),
                f.proc.join(std::process::id().to_string()),
            )
            .unwrap();
            let (result, report) = f.run();
            assert_eq!(
                result.unwrap(),
                0,
                "target_only={target_only} dry_run={dry_run}"
            );
            assert_eq!(target.exists(), dry_run);
            assert!(report.paths.iter().any(|p| p.kind == "target"
                && p.outcome == if dry_run { "would_remove" } else { "removed" }));
            assert!(held.metadata().unwrap().is_dir());
        }
    }
}

#[test]
fn empty_targets_finish_but_nonempty_untagged_and_live_targets_stay() {
    for target_only in [false, true] {
        for relative in ["a-target", "a-work/target"] {
            let mut f = Fixture::new();
            f.options.target_only = target_only;
            if target_only {
                f.options.bead = None;
            }
            let target = f.root().join(relative);
            disk::create_dir_all(&target).unwrap();
            assert_eq!(f.run().0.unwrap(), 0);
            assert!(!target.exists());
            disk::create_dir_all(&target).unwrap();
            disk::write(target.join("evidence"), b"keep").unwrap();
            assert_eq!(f.run().0.unwrap(), 3);
            assert_eq!(disk::read(target.join("evidence")).unwrap(), b"keep");
            disk::remove_file(target.join("evidence")).unwrap();
            f.process(4242, &target, Path::new("/fictional/bin/agent"), b"");
            assert_eq!(f.run().0.unwrap(), 3);
            assert!(target.exists());
        }
    }
}

#[test]
fn empty_target_completion_cannot_remove_a_late_file() {
    let f = Fixture::new();
    let target = f.root().join("a-target");
    disk::create_dir(&target).unwrap();
    let late = target.join("evidence");
    let write = late.clone();
    hook(move |at| {
        if at == "rmdir" {
            disk::write(&write, b"late evidence")?;
        }
        Ok(())
    });
    let result = f.run().0;
    clear_hook();
    assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::ENOTEMPTY));
    assert_eq!(disk::read(late).unwrap(), b"late evidence");
    assert_eq!(f.run().0.unwrap(), 3);
}

/// A build puts its own tag into the target at the event. The tag must survive `retire`.
fn new_tag_is_kept(f: &Fixture, event: &'static str, new: &[u8], seconds: i64) -> io::Error {
    let tag = f.root().join("a-target").join(TAG);
    let (path, bytes) = (tag.clone(), new.to_vec());
    hook(move |at| {
        if at == event {
            disk::write(&path, &bytes)?;
            age(&path, seconds);
        }
        Ok(())
    });
    let result = f.run().0;
    clear_hook();
    assert_eq!(disk::read(tag).ok().as_deref(), Some(new));
    result.unwrap_err()
}

#[test]
fn a_tag_written_into_an_empty_target_is_kept() {
    let f = Fixture::new();
    disk::create_dir(f.root().join("a-target")).unwrap();
    let error = new_tag_is_kept(&f, "after_last_scan", SIGNATURE, 60);
    assert_eq!(error.kind(), io::ErrorKind::DirectoryNotEmpty);
}

#[test]
fn a_tag_rewritten_by_a_new_build_is_kept() {
    // The same file: only its time or only its length shows the change.
    let longer = [SIGNATURE, b"\n# new build"].concat();
    for (new, seconds) in [(SIGNATURE, 120), (longer.as_slice(), 60)] {
        let f = Fixture::new();
        age(&f.target("a-target").join(TAG), 60);
        new_tag_is_kept(&f, "before_tag_unlink", new, seconds);
        // Blocks that a file system settles later are no change.
        let target = Dir::absolute(&f.root().join("a-target")).unwrap();
        let stat = target.stat(TAG.as_ref()).unwrap();
        let blocks = stat.blocks + 8;
        assert!(stat.unchanged(&Stat { blocks, ..stat }));
    }
}

#[test]
fn thousands_of_store_links_need_few_open_files() {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    let f = Fixture::new();
    let links = f.root().join("a-work/links");
    disk::create_dir_all(&links).unwrap();
    for n in 0..2000 {
        symlink("/fictional/store/output", links.join(n.to_string())).unwrap();
    }
    let limit = getrlimit(Resource::Nofile);
    let low = Rlimit {
        current: Some(256),
        maximum: limit.maximum,
    };
    setrlimit(Resource::Nofile, low).unwrap();
    let (result, report) = f.run();
    setrlimit(Resource::Nofile, limit).unwrap();
    assert_eq!(result.unwrap(), 0);
    assert_eq!(
        report
            .paths
            .iter()
            .filter(|p| p.outcome == "removed")
            .count(),
        2000
    );
    assert!(disk::read_dir(links).unwrap().next().is_none());
}

#[test]
fn target_pin_must_match_the_worktree_seen_before_open() {
    let f = Fixture::new();
    let worktree = f.target("a-target");
    disk::write(worktree.join(".git"), "gitdir: elsewhere").unwrap();
    let plain = f.target("plain");
    let saved = f.root().join("saved");
    let target = worktree.clone();
    hook(move |at| {
        // Show the plain directory at open and both guards, the worktree at both scans and deletion.
        if matches!(
            at,
            "before_target_open"
                | "after_target_open"
                | "before_live"
                | "before_remove"
                | "before_delete"
        ) {
            disk::rename(&target, &saved)?;
            disk::rename(&plain, &target)?;
            disk::rename(&saved, &plain)?;
        }
        Ok(())
    });
    let (result, report) = f.run();
    clear_hook();
    assert!(worktree.join(".git").is_file(), "lost worktree: {result:?}");
    assert!(worktree.join("debug/deps/output").is_file());
    assert!(f.root().join("plain/debug/deps/output").is_file());
    assert_eq!(report.freed_bytes, 0);
    assert!(report.paths.is_empty());
    assert!(result.is_err());
}

#[test]
fn moved_worktree_survives_done_check() {
    let mut f = Fixture::new();
    f.target("a-work/target");
    disk::write(f.root().join("a-work/.git"), "gitdir: elsewhere").unwrap();
    symlink("/fictional/store/build", f.root().join("a-work/link")).unwrap();
    f.during_done("mv a-work saved");
    let (result, report) = f.run();
    assert_eq!(result.unwrap(), 3);
    assert_eq!(report.freed_bytes, 0);
    assert!(f.root().join("saved/target/debug/deps/output").is_file());
    assert!(f.root().join("saved/link").is_symlink());
}

#[test]
fn unreadable_sibling_is_an_inspection_error() {
    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }
    let mut f = Fixture::new();
    let target = f.target("a-target");
    disk::create_dir(f.root().join("a-work")).unwrap();
    f.during_done("chmod 000 a-work");
    let (result, report) = f.run();
    disk::set_permissions(f.root().join("a-work"), disk::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(report.done, "passed");
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert!(target.join("debug/deps/output").is_file());
}

#[test]
fn retire_keeps_colliding_sessions_and_worktrees() {
    let mut failures = Vec::new();
    for (name, suffix, evidence) in [
        ("a", "work", "unfinished"),
        ("a", "target", "unfinished"),
        ("a", "target", "evidence_only"),
        ("a.b", "work", "gitfile"),
        ("a.b", "target", "gitdir"),
        ("a", "target", "finished"),
    ] {
        for target_only in [false, true] {
            let mut f = Fixture::new();
            f.options.name = name.into();
            f.options.target_only = target_only;
            let sibling = format!("{name}-{suffix}");
            let root = f.root().join(&sibling);
            let link = root.join("store");
            let target = if evidence == "evidence_only" {
                if target_only {
                    continue;
                }
                f.target("a-work/evidence")
            } else if suffix == "work" {
                let target = f.target(&format!("{sibling}/target"));
                symlink("/fictional/store/build", &link).unwrap();
                target
            } else {
                f.target(&sibling)
            };
            match evidence {
                "gitfile" => disk::write(root.join(".git"), "gitdir: elsewhere").unwrap(),
                "gitdir" => disk::create_dir(root.join(".git")).unwrap(),
                _ => {
                    let records = f.temp.path().join("state/sessions");
                    disk::create_dir_all(&records).unwrap();
                    let record = serde_json::json!({"schema":1,"id":"a-1","name":sibling,
                        "kind":"run","backend":"fake","role":"review","cwd":"/fictional",
                        "brief":"/fictional/brief","pid":4242,"rota_pid":1,"started":1,
                        "finished":(evidence == "finished").then_some(2)});
                    disk::write(records.join("a-1.json"), record.to_string()).unwrap();
                }
            }
            let (result, report) = f.run();
            let code = result.unwrap();
            let entry = &report.paths[0];
            if evidence == "finished" {
                assert!(code == 0 && !target.exists());
            } else if code != 3
                || report.freed_bytes != 0
                || entry.outcome != "kept"
                || !target.join("debug/deps/output").is_file()
                || (suffix == "work" && !link.is_symlink())
                || !entry
                    .reason
                    .as_ref()
                    .is_some_and(|r| r.contains(&sibling) && r.contains("nothing was deleted"))
            {
                failures.push((sibling, evidence, target_only, code, entry.outcome.clone()));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[test]
fn retire_reports_target_removed_before_sibling_refusal() {
    let f = Fixture::new();
    let target = f.target("a-work/target");
    let work = f.root().join("a-work");
    let prompt = f.root().join("a-prompt.md");
    disk::write(&prompt, b"task").unwrap();
    let root = f.root();
    hook(move |at| {
        if at == "before_live"
            && !root.join("a-work/target").try_exists()?
            && root.join("a-prompt.md").is_file()
        {
            disk::create_dir(root.join("a-work/.git"))?;
        }
        Ok(())
    });
    let (result, report) = f.run();
    clear_hook();

    assert_eq!(result.unwrap(), 3);
    assert!(work.join(".git").is_dir());
    assert!(!target.try_exists().unwrap());
    assert_eq!(disk::read(&prompt).unwrap(), b"task");
    let entry = |path: &Path| report.paths.iter().find(|p| p.path == path).unwrap();
    assert_eq!(entry(&target).outcome, "removed");
    assert_eq!(entry(&prompt).outcome, "kept");
    assert_eq!(entry(&work).outcome, "kept");
    let reason = entry(&work).reason.as_deref().unwrap();
    assert!(reason.contains("a-work contains .git"), "{reason}");
    assert!(!reason.contains("nothing was deleted"), "{reason}");
    assert!(
        reason.contains("1 path") && reason.contains("marked 'removed'"),
        "{reason}"
    );
}

#[test]
fn sibling_refusal_report_stays_small_with_many_removed_paths() {
    let (result, mut report) = Fixture::new().run();
    assert_eq!(result.unwrap(), 0);
    for i in 0..3000 {
        let path = PathBuf::from(format!("a-work/link-{i}"));
        let index = report.add(path, "store_link", 0, None);
        if i < 1500 {
            report.paths[index].outcome = "removed".into();
        }
    }
    report.keep_live(("a-work contains .git".into(), true));
    for path in &report.paths[1500..] {
        let reason = path.reason.as_deref().unwrap();
        assert!(reason.len() < 128, "reason grew to {} bytes", reason.len());
        assert!(reason.contains("1500 paths") && reason.contains("marked 'removed'"));
    }
    let json = serde_json::to_vec(&report).unwrap();
    assert!(json.len() < 256 * report.paths.len());
}

#[test]
fn registry_live_outside_folders_and_errors_keep_all() {
    let f = Fixture::new();
    let target = f.target("a-target");
    f.process(4242, f.temp.path(), Path::new("/fictional/bin/agent"), b"");
    let records = f.temp.path().join("state/sessions");
    disk::create_dir_all(&records).unwrap();
    let record = serde_json::json!({"schema":1,"id":"a-1","name":"a","kind":"run","backend":"fake",
        "role":"review","cwd":"/fictional/elsewhere","brief":"/fictional/brief","pid":4242,"rota_pid":1,"started":1});
    disk::write(records.join("a-1.json"), record.to_string()).unwrap();
    assert_eq!(f.run().0.unwrap(), 3);
    disk::write(
        f.proc.join("4242/status"),
        status(rustix::process::geteuid().as_raw().wrapping_add(1), "S"),
    )
    .unwrap();
    assert_eq!(f.run().0.unwrap(), 3);
    disk::write(records.join("a-1.json"), b"broken").unwrap();
    assert!(f.run().0.is_err());
    assert!(target.join("debug/deps/output").exists());
}

#[test]
fn process_inspection_failures_keep_everything() {
    for field in ["status", "cwd", "exe", "environ", "fd", "maps"] {
        let f = Fixture::new();
        let target = f.target("a-target");
        f.process(4242, f.temp.path(), Path::new("/fictional/bin/agent"), b"");
        let detail = f.proc.join("4242").join(field);
        if field == "fd" {
            disk::remove_dir(detail).unwrap();
        } else {
            disk::remove_file(detail).unwrap();
        }
        let error = f.run().0.unwrap_err();
        assert!(
            error.to_string().contains("cannot inspect process 4242"),
            "{field}: {error}"
        );
        assert!(target.join("debug/deps/output").exists());
    }
    let mut f = Fixture::new();
    let target = f.target("a-target");
    f.proc = f.temp.path().join("absent-proc");
    assert!(f.run().0.is_err());
    assert!(target.join(TAG).exists());
}

#[test]
fn unreadable_process_details_and_vanishing_processes() {
    if rustix::process::geteuid().as_raw() != 0 {
        for field in ["status", "environ", "fd", "maps"] {
            let f = Fixture::new();
            let target = f.target("a-target");
            f.process(4242, f.temp.path(), Path::new("/fictional/bin/agent"), b"");
            let path = f.proc.join("4242").join(field);
            disk::set_permissions(&path, disk::Permissions::from_mode(0o0)).unwrap();
            assert!(
                f.run()
                    .0
                    .unwrap_err()
                    .to_string()
                    .contains("cannot inspect process 4242")
            );
            assert!(target.join(TAG).exists());
            disk::set_permissions(
                path,
                disk::Permissions::from_mode(if field == "fd" { 0o700 } else { 0o600 }),
            )
            .unwrap();
        }
        let f = Fixture::new();
        f.target("a-target");
        disk::set_permissions(&f.proc, disk::Permissions::from_mode(0o0)).unwrap();
        assert!(f.run().0.is_err());
        disk::set_permissions(&f.proc, disk::Permissions::from_mode(0o700)).unwrap();
    }
    let f = Fixture::new();
    f.target("a-target");
    f.process(4242, f.temp.path(), Path::new("/fictional/bin/agent"), b"");
    let path = f.proc.join("4242");
    hook(move |at| {
        if at == "process_owned" {
            disk::remove_dir_all(&path)?;
        }
        Ok(())
    });
    let result = f.run().0;
    clear_hook();
    assert_eq!(result.unwrap(), 0);
}

#[test]
fn open_descriptor_under_target_keeps_both_modes() {
    use std::os::fd::AsRawFd;
    for target_only in [false, true] {
        let mut f = Fixture::new();
        f.options.target_only = target_only;
        let target = f.target("a-target");
        let file = disk::File::open(target.join("debug/deps/output")).unwrap();
        let reference = disk::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap();
        f.process(4242, f.temp.path(), Path::new("/fictional/bin/agent"), b"");
        symlink(reference, f.proc.join("4242/fd/7")).unwrap();
        let (result, report) = f.run();
        assert_eq!(result.unwrap(), 3);
        assert_eq!(report.freed_bytes, 0);
        assert_eq!(
            disk::read(target.join("debug/deps/output")).unwrap(),
            b"build output"
        );
    }
}

#[test]
fn mapped_file_under_target_keeps_both_modes() {
    for target_only in [false, true] {
        for name in ["a-target", "a-work/target"] {
            let mut f = Fixture::new();
            f.options.target_only = target_only;
            let target = f.target(name);
            let file = target.join("debug/deps/mapped file.so");
            disk::write(&file, b"mapped evidence").unwrap();
            f.process(4242, f.temp.path(), Path::new("/fictional/bin/agent"), b"");
            let maps = format!(
                "1000-2000 r--p 00000000 08:02 42     {} (deleted)\n",
                file.display()
            );
            disk::write(f.proc.join("4242/maps"), maps).unwrap();
            let (result, report) = f.run();
            assert_eq!(result.unwrap(), 3, "{target_only} {name}");
            assert_eq!(report.freed_bytes, 0);
            assert_eq!(disk::read(file).unwrap(), b"mapped evidence");
        }
    }
}

#[test]
fn maps_parser_preserves_spaces_and_both_newline_interpretations() {
    let paths = mapped_paths(
        b"1000-2000 r-xp 0 00:01 42 /fixture/mapped file.so (deleted)\n\
        2000-3000 rw-p 0 00:00 0 [heap]\n\
        3000-4000 rw-p 0 00:00 0\n\
        4000-5000 r--p 0 00:01 99 /fixture/line\\012break.so\n",
    )
    .unwrap();
    assert_eq!(
        paths,
        vec![
            PathBuf::from("/fixture/mapped file.so (deleted)"),
            PathBuf::from(r"/fixture/line\012break.so"),
            PathBuf::from("/fixture/line\nbreak.so")
        ]
    );
    assert!(mapped_paths(b"incomplete entry\n").is_err());
}

#[test]
fn unreadable_fd_links_and_malformed_maps_keep_everything() {
    for detail in ["fd", "maps"] {
        let f = Fixture::new();
        let target = f.target("a-target");
        f.process(4242, f.temp.path(), Path::new("/fictional/bin/agent"), b"");
        if detail == "fd" {
            disk::write(f.proc.join("4242/fd/7"), b"not a descriptor link").unwrap();
        } else {
            disk::write(f.proc.join("4242/maps"), b"incomplete entry").unwrap();
        }
        assert!(
            f.run()
                .0
                .unwrap_err()
                .to_string()
                .contains("cannot inspect process 4242")
        );
        assert_eq!(
            disk::read(target.join("debug/deps/output")).unwrap(),
            b"build output"
        );
    }
}

#[test]
fn unrelated_and_kernel_only_references_allow_cleanup() {
    let f = Fixture::new();
    let target = f.target("a-target");
    let outside = f.temp.path().join("unrelated");
    disk::write(&outside, b"outside").unwrap();
    f.process(4242, f.temp.path(), Path::new("/fictional/bin/agent"), b"");
    for (number, reference) in [
        (1, "socket:[123]"),
        (2, "pipe:[456]"),
        (3, "anon_inode:[eventpoll]"),
    ] {
        symlink(reference, f.proc.join(format!("4242/fd/{number}"))).unwrap();
    }
    symlink(&outside, f.proc.join("4242/fd/4")).unwrap();
    disk::write(
        f.proc.join("4242/maps"),
        format!(
            "1000-2000 r--p 0 00:01 42 {}\n2000-3000 rw-p 0 00:00 0 [heap]\n",
            outside.display()
        ),
    )
    .unwrap();
    assert_eq!(f.run().0.unwrap(), 0);
    assert!(!target.exists());
    assert_eq!(disk::read(outside).unwrap(), b"outside");
}

/// Process 4242 ends: at once, or when the scan has read its status.
fn end_process(f: &Fixture, state: &'static str, threads: u32, during_scan: bool) {
    f.process(4242, f.temp.path(), Path::new("/fictional/bin/agent"), b"");
    let path = f.proc.join("4242");
    let end = move |at: &str| {
        if at == "process_owned" {
            let uid = rustix::process::geteuid().as_raw();
            let zeros = " 0".repeat(16);
            let stat = format!("4242 (a) S) {state}{zeros} {threads} 0 7");
            disk::write(path.join("status"), status(uid, state))?;
            disk::write(path.join("stat"), stat)?;
            // The kernel has no working directory for a main thread that ended.
            let _ = disk::remove_file(path.join("cwd"));
        }
        Ok(())
    };
    if during_scan {
        hook(end);
    } else {
        end("process_owned").unwrap();
    }
}

#[test]
fn dead_and_other_owner_processes_are_skipped() {
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
    for (state, threads) in [("Z", 1), ("X", 1)] {
        for during_scan in [false, true] {
            let f = Fixture::new();
            let target = f.target("a-target");
            end_process(&f, state, threads, during_scan);
            let result = f.run().0;
            clear_hook();
            assert_eq!(result.unwrap(), 0, "{state} during_scan={during_scan}");
            assert!(!target.exists());
        }
    }
    let f = Fixture::new();
    f.target("a-target");
    let mut child = Command::new("true").spawn().unwrap();
    let exited = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
    waitid(WaitId::Pid(Pid::from_child(&child)), exited).unwrap();
    let real = f.proc.join(child.id().to_string());
    symlink(format!("/proc/{}", child.id()), &real).unwrap();
    let result = f.run().0;
    child.wait().unwrap();
    assert_eq!(result.unwrap(), 0);
    disk::remove_file(real).unwrap();
    f.target("a-target");
    disk::create_dir(f.proc.join("4242")).unwrap();
    let uid = rustix::process::geteuid().as_raw();
    // The directory is ours, but status reports a different effective owner.
    disk::write(f.proc.join("4242/status"), status(uid.wrapping_add(1), "S")).unwrap();
    assert_eq!(f.run().0.unwrap(), 0);
}

#[test]
fn a_process_whose_main_thread_ended_before_the_others_is_not_skipped() {
    // During exec by another thread the kernel can count 0 threads.
    for (state, threads) in [("Z", 2), ("S", 1), ("Z", 0), ("X", 0)] {
        for during_scan in [false, true] {
            let f = Fixture::new();
            let target = f.target("a-target");
            end_process(&f, state, threads, during_scan);
            let result = f.run().0;
            clear_hook();
            assert!(result.is_err(), "{state} during_scan={during_scan}");
            assert!(target.join("debug/deps/output").exists());
        }
    }
}

#[test]
fn an_ending_process_is_looked_at_again() {
    // Or it runs another program: elsewhere, or in the target.
    for (end, code) in [("gone", 0), ("dead", 0), ("elsewhere", 0), ("target", 3)] {
        let f = Fixture::new();
        let target = f.target("a-target");
        end_process(&f, "Z", 2, false);
        let (path, cwd, mut looks) = (f.proc.join("4242"), target.clone(), 0);
        let dead = format!("4242 (a) Z{} 1 0 7", " 0".repeat(16));
        hook(move |at| {
            looks += usize::from(at == "process_owned");
            match end {
                _ if at != "process_owned" || looks != 3 => Ok(()),
                "gone" => disk::remove_dir_all(&path),
                "dead" => disk::write(path.join("stat"), &dead),
                "elsewhere" => symlink("/", path.join("cwd")),
                _ => symlink(&cwd, path.join("cwd")),
            }
        });
        let result = f.run().0;
        clear_hook();
        assert_eq!(result.unwrap(), code, "{end}");
        assert_eq!(target.exists(), code == 3, "{end}");
    }
}

#[test]
fn a_process_name_that_is_not_utf8_allows_cleanup() {
    let f = Fixture::new();
    let target = f.target("a-target");
    f.process(4242, f.temp.path(), Path::new("/fictional/bin/agent"), b"");
    let rest = status(rustix::process::geteuid().as_raw(), "S");
    // The kernel cuts a name at 15 bytes, also inside a character.
    let text = [&b"Name:\tfourteen-bytes\xc3\n"[..], rest.as_bytes()].concat();
    disk::write(f.proc.join("4242/status"), text).unwrap();
    assert_eq!(f.run().0.unwrap(), 0);
    assert!(!target.exists());
}

#[test]
fn only_a_process_the_kernel_calls_its_thread_may_lack_an_executable() {
    for line in ["Kthread:\t1\n", "Kthread:\t0\n", ""] {
        let passed = line == "Kthread:\t1\n";
        let f = Fixture::new();
        let target = f.target("a-target");
        f.process(4242, Path::new("/"), Path::new("/absent"), b"");
        disk::remove_file(f.proc.join("4242/exe")).unwrap();
        let uid = rustix::process::geteuid().as_raw();
        let text = status(uid, "S") + line;
        disk::write(f.proc.join("4242/status"), text).unwrap();
        assert_eq!(f.run().0.is_ok(), passed, "{line:?}");
        assert_eq!(target.exists(), !passed, "{line:?}");
    }
}

#[test]
fn an_io_uring_mapping_allows_cleanup() {
    let f = Fixture::new();
    let target = f.target("a-target");
    f.process(4242, f.temp.path(), Path::new("/fictional/bin/agent"), b"");
    // Copied from /proc/PID/maps of a process with a mapped ring.
    let ring = "7b77d1d66000-7b77d1d67000 rw-s 00000000 00:11 480003543                  anon_inode:[io_uring]\n";
    disk::write(f.proc.join("4242/maps"), ring).unwrap();
    assert_eq!(f.run().0.unwrap(), 0);
    assert!(!target.exists());
    for name in ["target/output", "anon_inode", "x anon_inode:[io_uring]"] {
        let line = format!("1000-2000 rw-s 0 00:11 42 {name}\n");
        assert!(mapped_paths(line.as_bytes()).is_err(), "{name}");
    }
}

#[test]
fn idle_future_and_deep_modification_guards() {
    for case in ["fresh", "old", "deep", "future", "future_child", "tag"] {
        let mut f = Fixture::new();
        f.options.target_only = true;
        f.options.bead = None;
        let target = f.target("a-target");
        let now = crate::run::now() as i64;
        if case != "fresh" {
            age(&target, now - 10_800);
        }
        match case {
            "deep" => age(&target.join("debug/deps/output"), now),
            "future" => {
                let time =
                    std::time::UNIX_EPOCH + std::time::Duration::from_secs((now + 3600) as u64);
                disk::File::open(&target)
                    .unwrap()
                    .set_times(disk::FileTimes::new().set_modified(time))
                    .unwrap();
            }
            "future_child" => age(&target.join("debug/deps/output"), now + 3600),
            "tag" => age(&target.join(TAG), now),
            _ => (),
        }
        assert_eq!(
            f.run().0.unwrap(),
            if case == "old" { 0 } else { 3 },
            "{case}"
        );
        if case != "old" {
            f.options.bead = Some("task-1".into());
            assert_eq!(f.run().0.unwrap(), 0);
        }
    }
}

#[test]
fn done_check_failures_and_pointer_precedence() {
    for target_only in [false, true] {
        for argv in [
            vec!["false", "{bead}"],
            vec!["missing-test-command", "{bead}"],
            vec!["printf", "not JSON {bead}"],
            vec!["printf", "{}", "{bead}"],
            vec!["sh", "-c", "head -c 1048577 /dev/zero", "{bead}"],
        ] {
            let mut f = Fixture::new();
            f.options.target_only = target_only;
            let target = f.target("a-target");
            f.config
                .projects
                .get_mut("alpha")
                .unwrap()
                .done
                .as_mut()
                .unwrap()
                .command = argv.into_iter().map(String::from).collect();
            assert!(f.run().0.is_err());
            assert!(target.join("debug/deps/output").exists());
        }
    }
    let mut f = Fixture::new();
    let target = f.target("a-target");
    f.config.projects.get_mut("alpha").unwrap().done = None;
    assert_eq!(f.run().0.unwrap(), 3);
    assert!(target.exists());
    let mut check = Done {
        command: vec![
            "printf".into(),
            "{\"status\":\"closed\",\"other\":\"open\"}".into(),
            "{bead}".into(),
        ],
        pointers: vec!["/other".into(), "/status".into()],
        equals: "closed".into(),
    };
    f.config.projects.get_mut("alpha").unwrap().done = Some(check);
    assert_eq!(f.run().0.unwrap(), 3);
    check = f
        .config
        .projects
        .get_mut("alpha")
        .unwrap()
        .done
        .take()
        .unwrap();
    check.pointers.reverse();
    f.config.projects.get_mut("alpha").unwrap().done = Some(check);
    assert_eq!(f.run().0.unwrap(), 0);
}

#[test]
fn dry_run_json_preserves_paths_bytes_links_and_modes() {
    let mut f = Fixture::new();
    f.target("a-target");
    f.target("a-work/target");
    disk::write(f.root().join("a-prompt.md"), b"prompt").unwrap();
    disk::write(f.root().join("a-launch.sh"), b"launcher").unwrap();
    symlink("/fictional/store/build", f.root().join("a-work/link")).unwrap();
    let dir = Dir::absolute(&f.root()).unwrap();
    let before: Vec<_> = dir
        .names()
        .unwrap()
        .iter()
        .map(|n| scan(&dir, n).unwrap())
        .collect();
    f.options.dry_run = true;
    let (result, report) = f.run();
    assert_eq!(result.unwrap(), 0);
    let after: Vec<_> = dir
        .names()
        .unwrap()
        .iter()
        .map(|n| scan(&dir, n).unwrap())
        .collect();
    assert_eq!(before, after);
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["freed_bytes"], 0);
    assert_eq!(json["dry_run"], true);
    for kind in ["target", "store_link", "prompt", "launcher", "work"] {
        assert!(report.paths.iter().any(|p| p.kind == kind));
    }
    assert!(
        report
            .paths
            .iter()
            .filter(|p| p.kind != "work")
            .all(|p| p.outcome == "would_remove")
    );
    f.options.target_only = true;
    f.options.dry_run = false;
    assert_eq!(f.run().0.unwrap(), 0);
    assert!(f.root().join("a-prompt.md").exists());
    assert!(f.root().join("a-work/link").is_symlink());
}

#[test]
fn symlink_replaced_by_evidence_is_kept() {
    let f = Fixture::new();
    disk::create_dir(f.root().join("a-work")).unwrap();
    let link = f.root().join("a-work/link");
    symlink("/fictional/store/build", &link).unwrap();
    let replaced = link.clone();
    hook(move |at| {
        if at == "before_remove" {
            disk::remove_file(&replaced)?;
            disk::write(&replaced, b"replacement evidence")?;
        }
        Ok(())
    });
    let result = f.run().0;
    clear_hook();
    assert!(result.is_err());
    assert_eq!(disk::read(link).unwrap(), b"replacement evidence");
}

#[test]
fn target_work_parent_and_tag_races_do_not_escape() {
    for case in ["target", "parent", "late", "tag", "child", "link_text"] {
        let f = Fixture::new();
        let target = if matches!(case, "parent" | "late") {
            f.target("a-work/target")
        } else {
            f.target("a-target")
        };
        let outside = f.temp.path().join("outside");
        disk::create_dir(&outside).unwrap();
        disk::write(outside.join(TAG), SIGNATURE).unwrap();
        disk::write(outside.join("evidence"), b"outside proof").unwrap();
        disk::set_permissions(&outside, disk::Permissions::from_mode(0o555)).unwrap();
        let path = target.clone();
        let dest = outside.clone();
        let root = f.root();
        let mut once = false;
        if case == "link_text" {
            disk::remove_dir_all(&target).unwrap();
            disk::create_dir(f.root().join("a-work")).unwrap();
            symlink("/fictional/store/build", f.root().join("a-work/link")).unwrap();
        }
        let swap_at = if case == "late" {
            "before_delete"
        } else {
            "before_remove"
        };
        hook(move |at| {
            if at == swap_at && !once {
                once = true;
                match case {
                    "target" => {
                        disk::rename(&path, root.join("saved"))?;
                        symlink(&dest, &path)?;
                    }
                    "parent" | "late" => {
                        disk::rename(root.join("a-work"), root.join("saved"))?;
                        symlink(&dest, root.join("a-work"))?;
                    }
                    "tag" => {
                        disk::remove_file(path.join(TAG))?;
                        symlink(dest.join(TAG), path.join(TAG))?;
                    }
                    "child" => {
                        disk::remove_file(path.join("debug/deps/output"))?;
                        symlink(dest.join("evidence"), path.join("debug/deps/output"))?;
                    }
                    "link_text" => {
                        disk::remove_file(root.join("a-work/link"))?;
                        symlink("/fictional/other", root.join("a-work/link"))?;
                    }
                    _ => unreachable!(),
                }
            }
            Ok(())
        });
        let (result, report) = f.run();
        clear_hook();
        if case == "parent" {
            assert_eq!(result.unwrap(), 3);
            assert!(f.root().join("saved/target/debug/deps/output").is_file());
        } else if case == "late" {
            assert_eq!(result.unwrap(), 0);
            assert_eq!(disk::read_link(f.root().join("a-work")).unwrap(), outside);
            assert!(!f.root().join("saved/target").try_exists().unwrap());
        } else {
            assert!(result.is_err(), "{case}");
            if case == "target" {
                assert_eq!(report.paths[0].outcome, "failed");
                assert!(f.root().join("saved/debug/deps/output").is_file());
                assert_eq!(disk::read_link(&target).unwrap(), outside);
            }
        }
        assert_eq!(
            disk::read(outside.join("evidence")).unwrap(),
            b"outside proof"
        );
        assert_eq!(
            disk::metadata(&outside).unwrap().permissions().mode() & 0o777,
            0o555
        );
        disk::set_permissions(&outside, disk::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn removal_errors_retain_tag_stop_later_entries_and_allow_retry() {
    for fail in ["unlink", "before_tag_unlink"] {
        let f = Fixture::new();
        let target = f.target("a-target");
        disk::write(f.root().join("a-prompt.md"), b"prompt").unwrap();
        let mut once = false;
        hook(move |at| {
            if at == fail && !once {
                once = true;
                Err(invalid("injected removal failure"))
            } else {
                Ok(())
            }
        });
        let (result, report) = f.run();
        clear_hook();
        assert!(result.is_err(), "{fail}");
        assert!(disk::read(target.join(TAG)).unwrap().starts_with(SIGNATURE));
        assert!(f.root().join("a-prompt.md").exists());
        assert_eq!(report.freed_bytes, 0);
        assert!(report.paths.iter().any(|p| p.outcome == "failed"));
        assert_eq!(f.run().0.unwrap(), 0);
    }
}

#[test]
fn read_only_top_targets_are_removed_in_place() {
    for name in ["a-target", "a-work/target"] {
        let f = Fixture::new();
        let target = f.target(name);
        disk::set_permissions(&target, disk::Permissions::from_mode(0o555)).unwrap();
        disk::set_permissions(
            target.join("debug/deps"),
            disk::Permissions::from_mode(0o555),
        )
        .unwrap();
        assert_eq!(f.run().0.unwrap(), 0);
        assert!(!target.exists());
    }
}

#[test]
fn final_directory_failure_keeps_the_original_error_and_retry_finishes() {
    let f = Fixture::new();
    let target = f.target("a-target");
    hook(|at| {
        if at == "final_rmdir" {
            Err(io::Error::from_raw_os_error(libc::EIO))
        } else {
            Ok(())
        }
    });
    let (result, report) = f.run();
    clear_hook();
    assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EIO));
    assert!(target.is_dir());
    assert!(disk::read_dir(&target).unwrap().next().is_none());
    assert_eq!(report.freed_bytes, 0);
    assert!(report.paths.iter().any(|p| p.outcome == "failed"));
    assert_eq!(f.run().0.unwrap(), 0);
    assert!(!target.exists());
}

#[test]
fn effective_uid_is_read_from_status() {
    assert_eq!(
        process_uid("Name:\tfake\nUid:\t10\t20\t30\t40\n").unwrap(),
        20
    );
    assert!(process_uid("State:\tS\n").is_err());
    assert!(process_uid("Uid:\t10\tunreadable\t30\t40\n").is_err());
}

#[test]
#[ignore = "subprocess helper for non-dumpable process coverage"]
fn nondumpable_child() {
    use rustix::process::{DumpableBehavior, dumpable_behavior, set_dumpable_behavior};
    use std::io::{Read, Write};
    set_dumpable_behavior(DumpableBehavior::NotDumpable).unwrap();
    assert_eq!(dumpable_behavior().unwrap(), DumpableBehavior::NotDumpable);
    println!("NON-DUMPABLE READY");
    io::stdout().flush().unwrap();
    let mut stop = [0];
    let _ = io::stdin().read(&mut stop).unwrap();
}

#[test]
fn nondumpable_owned_process_cannot_be_skipped() {
    use std::io::BufRead;
    use std::process::Stdio;
    let uid = rustix::process::geteuid().as_raw();
    if uid == 0 {
        eprintln!("non-dumpable ownership test requires a non-root user");
        return;
    }
    let f = Fixture::new();
    let target = f.target("a-target");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "cleanup::tests::nondumpable_child",
            "--ignored",
            "--nocapture",
        ])
        .current_dir(&target)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut ready = false;
    let mut line = String::new();
    while output.read_line(&mut line).unwrap() > 0 {
        if line.contains("NON-DUMPABLE READY") {
            ready = true;
            break;
        }
        line.clear();
    }
    let actual = PathBuf::from(format!("/proc/{}", child.id()));
    symlink(&actual, f.proc.join(child.id().to_string())).unwrap();
    let owner = disk::metadata(&actual).unwrap().uid();
    let status_uid = process_uid(&disk::read_to_string(actual.join("status")).unwrap()).unwrap();
    let result = f.run().0;
    drop(child.stdin.take());
    let exit = child.wait().unwrap();
    assert!(ready && exit.success());
    assert_eq!(status_uid, uid);
    match result {
        Ok(code) => assert_eq!(code, 3),
        Err(e) => assert!(e.to_string().contains(&format!("process {}", child.id()))),
    }
    assert_eq!(
        disk::read(target.join("debug/deps/output")).unwrap(),
        b"build output"
    );
    eprintln!(
        "non-dumpable guard exercised: proc directory owner {owner}, status effective UID {status_uid}"
    );
}

#[test]
#[ignore = "subprocess helper for in-place interruption coverage"]
fn interrupted_removal_child() {
    let base = PathBuf::from(std::env::var_os("ROTA_TEST_INTERRUPT_ROOT").unwrap());
    let config = Fixture::config(&base);
    let options = Options {
        name: std::env::var("ROTA_TEST_INTERRUPT_NAME").unwrap(),
        bead: Some("task-1".into()),
        ..Options::default()
    };
    let mut report = Report {
        name: options.name.clone(),
        project: "alpha".into(),
        bead: options.bead.clone(),
        dry_run: false,
        target_only: false,
        done: "not checked".into(),
        error: None,
        freed_bytes: 0,
        paths: Vec::new(),
    };
    let phase = std::env::var("ROTA_TEST_INTERRUPT_PHASE").unwrap();
    hook(move |at| {
        if at == phase {
            rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::KILL)
                .unwrap();
        }
        Ok(())
    });
    execute(
        &config,
        &config.projects["alpha"],
        &options,
        &base.join("proc"),
        &mut report,
    )
    .unwrap();
    panic!("interruption point not reached");
}

#[test]
fn interrupted_removal_retries_before_and_after_tag_unlink() {
    for (name, relative, phase) in [
        ("a", "a-target", "before_tag_unlink"),
        ("build-", "build--target", "after_tag_unlink"),
        ("a", "a-work/target", "after_tag_unlink"),
    ] {
        let mut f = Fixture::new();
        f.options.name = name.into();
        let target = f.target(relative);
        let exit = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cleanup::tests::interrupted_removal_child",
                "--ignored",
                "--nocapture",
            ])
            .env("ROTA_TEST_INTERRUPT_ROOT", f.temp.path())
            .env("ROTA_TEST_INTERRUPT_NAME", name)
            .env("ROTA_TEST_INTERRUPT_PHASE", phase)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert_eq!(exit.signal(), Some(libc::SIGKILL));
        assert_eq!(target.join(TAG).exists(), phase == "before_tag_unlink");
        assert_eq!(f.run().0.unwrap(), 0);
        assert!(!target.exists());
    }
}

#[test]
fn unreadable_directory_and_unwritable_parent_fail_without_content_loss() {
    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }
    let f = Fixture::new();
    let target = f.target("a-target");
    disk::set_permissions(target.join("debug"), disk::Permissions::from_mode(0o0)).unwrap();
    assert!(f.run().0.is_err());
    assert!(target.join(TAG).exists());
    disk::set_permissions(target.join("debug"), disk::Permissions::from_mode(0o755)).unwrap();
    f.target("a-work/target");
    disk::set_permissions(f.root().join("a-work"), disk::Permissions::from_mode(0o555)).unwrap();
    // Refuse the unwritable parent before changing the nested target.
    assert!(f.run().0.is_err());
    assert!(f.root().join("a-work/target/debug/deps/output").exists());
    assert!(f.root().join("a-work/target/CACHEDIR.TAG").exists());
    disk::set_permissions(f.root().join("a-work"), disk::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(f.run().0.unwrap(), 0);
}

#[test]
fn hardlink_disk_blocks_are_counted_once() {
    let f = Fixture::new();
    let target = f.target("a-target");
    let dir = Dir::absolute(&f.root()).unwrap();
    let first = scan(&dir, OsStr::new("a-target")).unwrap();
    disk::hard_link(target.join("debug/deps/output"), target.join("copy")).unwrap();
    let second = scan(&dir, OsStr::new("a-target")).unwrap();
    assert_eq!(
        size(&first, &mut BTreeSet::new()),
        size(&second, &mut BTreeSet::new())
    );
}

#[test]
fn unreportable_link_names_fail_before_any_deletion() {
    use std::os::unix::ffi::OsStringExt;
    let f = Fixture::new();
    let target = f.target("a-target");
    disk::create_dir(f.root().join("a-work")).unwrap();
    let link = f.root().join("a-work").join(OsString::from_vec(vec![0xff]));
    symlink("/fictional/store/build", &link).unwrap();
    let (result, report) = f.run();
    assert!(result.unwrap_err().to_string().contains("non-UTF-8"));
    assert!(target.join("debug/deps/output").exists());
    assert!(link.is_symlink());
    serde_json::to_string(&report).unwrap();
}

#[test]
#[ignore = "subprocess helper for the mount-boundary test"]
fn mount_boundary_child() {
    use std::ffi::CString;
    let base = PathBuf::from(std::env::var_os("ROTA_TEST_MOUNT_ROOT").unwrap());
    let live_alias = std::env::var_os("ROTA_TEST_MOUNT_LIVE").is_some();
    let source = CString::new(
        base.join(if live_alias {
            "agents/a-target"
        } else {
            "outside"
        })
        .as_os_str()
        .as_bytes(),
    )
    .unwrap();
    let dest = CString::new(
        base.join(if live_alias {
            "alias"
        } else {
            "agents/a-target/debug/deps"
        })
        .as_os_str()
        .as_bytes(),
    )
    .unwrap();
    rustix::mount::mount_bind(&source, &dest).unwrap();
    println!("MOUNT FIXTURE ACTIVE");
    use std::io::Write;
    io::stdout().flush().unwrap();
    let config = Fixture::config(&base);
    let mut options = Options {
        name: "a".into(),
        bead: Some("task-1".into()),
        ..Options::default()
    };
    let mut report = Report {
        name: "a".into(),
        project: "alpha".into(),
        bead: options.bead.clone(),
        dry_run: false,
        target_only: false,
        done: "not checked".into(),
        error: None,
        freed_bytes: 0,
        paths: Vec::new(),
    };
    if live_alias {
        disk::write(
            base.join("proc/4242/status"),
            status(rustix::process::geteuid().as_raw(), "S"),
        )
        .unwrap();
        for target_only in [false, true] {
            options.target_only = target_only;
            assert_eq!(
                execute(
                    &config,
                    &config.projects["alpha"],
                    &options,
                    &base.join("proc"),
                    &mut report
                )
                .unwrap(),
                3
            );
            assert_eq!(report.freed_bytes, 0);
            assert_eq!(
                disk::read(base.join("agents/a-target/debug/deps/output")).unwrap(),
                b"build output"
            );
        }
    } else {
        assert_eq!(
            execute(
                &config,
                &config.projects["alpha"],
                &options,
                &base.join("proc"),
                &mut report
            )
            .unwrap_err()
            .raw_os_error(),
            Some(libc::EXDEV)
        );
        assert_eq!(
            disk::read(base.join("outside/evidence")).unwrap(),
            b"outside proof"
        );
    }
    assert!(base.join("agents/a-target/CACHEDIR.TAG").exists());
}

#[test]
fn directory_identity_matches_ancestors() {
    let f = Fixture::new();
    let target = f.target("a-target");
    let stat = disk::metadata(&target).unwrap();
    let protected = BTreeSet::from([(stat.dev(), stat.ino())]);
    assert!(fs::ancestors_match(&target.join("debug/deps"), &protected).unwrap());
    assert!(!fs::ancestors_match(f.temp.path(), &protected).unwrap());
    assert!(
        !fs::ancestors_match(&target, &BTreeSet::from([(stat.dev() ^ 1, stat.ino())])).unwrap()
    );
    assert!(!fs::ancestors_match(&target, &BTreeSet::from([(stat.dev(), u64::MAX)])).unwrap());
}

#[test]
fn bind_mount_aliases_keep_live_sessions() {
    let f = Fixture::new();
    let target = f.target("a-target");
    disk::create_dir(f.temp.path().join("alias")).unwrap();
    f.process(
        4242,
        &f.temp.path().join("alias/debug/deps"),
        Path::new("/fictional/bin/agent"),
        b"",
    );
    let result = Command::new("unshare")
        .args(["--user", "--map-root-user", "--mount", "--"])
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "cleanup::tests::mount_boundary_child",
            "--ignored",
            "--nocapture",
        ])
        .env("ROTA_TEST_MOUNT_ROOT", f.temp.path())
        .env("ROTA_TEST_MOUNT_LIVE", "1")
        .output();
    match result {
        Ok(output) if String::from_utf8_lossy(&output.stdout).contains("MOUNT FIXTURE ACTIVE") => {
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            eprintln!("bind-mount cwd alias refusal exercised in both modes");
        }
        result => {
            eprintln!("bind-mount alias test skipped: private namespaces unavailable: {result:?}")
        }
    }
    assert_eq!(
        disk::read(target.join("debug/deps/output")).unwrap(),
        b"build output"
    );
}

#[test]
fn mounted_descendants_are_not_traversed() {
    let f = Fixture::new();
    f.target("a-target");
    disk::create_dir(f.temp.path().join("outside")).unwrap();
    disk::write(f.temp.path().join("outside/evidence"), b"outside proof").unwrap();
    let result = Command::new("unshare")
        .args(["--user", "--map-root-user", "--mount", "--"])
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "cleanup::tests::mount_boundary_child",
            "--ignored",
            "--nocapture",
        ])
        .env("ROTA_TEST_MOUNT_ROOT", f.temp.path())
        .output();
    match result {
        Ok(output) if String::from_utf8_lossy(&output.stdout).contains("MOUNT FIXTURE ACTIVE") => {
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        result => eprintln!(
            "mount-boundary test skipped: private user/mount namespace unavailable: {result:?}"
        ),
    }
    assert_eq!(
        disk::read(f.temp.path().join("outside/evidence")).unwrap(),
        b"outside proof"
    );
}

#[test]
fn parsing_and_config_validation() {
    for name in ["", ".", "..", "../x", "a/b", ".hidden"] {
        assert_eq!(parse(&[name.into()]).unwrap_err().0, 2);
    }
    let mut f = Fixture::new();
    // The names of `launch --name`, and the longer ones without a dot.
    for name in ["v1.2_a-b".to_string(), "a.".repeat(32), "_".repeat(128)] {
        f.options.name = parse(std::slice::from_ref(&name)).unwrap().name;
        let target = f.target(&format!("{name}-target"));
        assert_eq!(f.run().0.unwrap(), 0, "{name}");
        assert!(!target.exists(), "{name}");
    }
    assert_eq!(parse(&["a.".repeat(33)]).unwrap_err().0, 2);
    let project = f.config.projects.remove("alpha").unwrap();
    f.config.projects.insert("-beta".into(), project);
    validate(&f.config).unwrap();
    let args = ["a", "--project", "-beta", "--bead", "task-1"].map(String::from);
    f.options = parse(&args).unwrap();
    let target = f.target("a-target");
    assert_eq!(f.run().0.unwrap(), 0);
    assert!(!target.exists());
    assert!(parse(&["a", "--project", ""].map(String::from)).is_err());
    assert!(parse(&["a", "--project", "--dry-run"].map(String::from)).is_err());
    assert!(parse(&["a", "--bead", "-beta"].map(String::from)).is_err());
    let project = f.config.projects.remove("-beta").unwrap();
    f.config.projects.insert("alpha".into(), project);
    for idle in ["0", "bad", "999999999999999999999h"] {
        f.config.cleanup.min_idle = idle.into();
        assert!(validate(&f.config).is_err());
    }
    f.config.cleanup.min_idle = "2h".into();
    for prefix in ["/", "relative", "/fictional/../other"] {
        f.config.cleanup.store_prefixes = vec![prefix.into()];
        assert!(validate(&f.config).is_err());
    }
    f.config.cleanup.store_prefixes.clear();
    for pointer in ["relative", "/status~", "/status~2"] {
        f.config
            .projects
            .get_mut("alpha")
            .unwrap()
            .done
            .as_mut()
            .unwrap()
            .pointers = vec![pointer.into()];
        assert!(validate(&f.config).is_err());
    }
}
