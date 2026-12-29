use super::*;

fn archive(entries: &[(&str, tar::EntryType, &str)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (path, kind, link) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(*kind);
        header.set_mode(0o755);
        header.set_size(0);
        // Deliberately bypass the writer's path validation to exercise the reader.
        header.as_mut_bytes()[..path.len()].copy_from_slice(path.as_bytes());
        if !link.is_empty() {
            header.set_link_name(link).unwrap();
        }
        header.set_cksum();
        builder.append(&header, io::empty()).unwrap();
    }
    builder.into_inner().unwrap()
}

#[test]
fn extraction_names_storage_failures() {
    struct Failed(io::ErrorKind);
    impl Read for Failed {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(self.0.into())
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let prefix = temp.path();
    let current = prefix.join("current");
    let old = Path::new("versions/old");
    symlink(old, &current).unwrap();
    let mut header = tar::Header::new_gnu();
    header.set_path("bundle/file").unwrap();
    header.set_mode(0o600);
    header.set_size(1);
    header.set_cksum();
    for (kind, reason) in [
        (io::ErrorKind::StorageFull, "disk full"),
        (io::ErrorKind::QuotaExceeded, "quota exceeded"),
    ] {
        let stage = tempfile::tempdir_in(prefix).unwrap();
        let input = header.as_bytes().as_slice().chain(Failed(kind));
        let error = extract(input, stage.path(), "bundle").unwrap_err();
        let result = error.get_ref().unwrap().downcast_ref::<Failure>().unwrap();
        assert_eq!(result.status, 1, "{result}");
        assert!(result.to_string().contains(reason), "{result}");
        assert!(result.to_string().contains(prefix.to_str().unwrap()));
        assert_eq!(fs::read_link(&current).unwrap(), old);
    }
}

#[test]
fn archive_requires_version() {
    let temp = tempfile::tempdir().unwrap();
    let prefix = temp.path().join("prefix");
    let statuses = ["eon", "eon-"].map(|stem| {
        let url = format!("https://host/{stem}-x86_64-linux.tar.zst");
        let error = install(&prefix, &url, &temp.path().join("missing"), false).unwrap_err();
        error
            .get_ref()
            .and_then(|error| error.downcast_ref::<Failure>())
            .map_or(1, |failure| failure.status)
    });
    assert_eq!(statuses, [1, 1]);
    assert!(!prefix.exists());
}

#[test]
fn regular_file_replaces_link_through_directory_alias() {
    use tar::EntryType as T;
    let entries = [
        ("root/alias", T::Symlink, "."),
        ("root/item", T::Symlink, "later"),
        ("root/alias/item", T::Regular, ""),
        ("root/later", T::Symlink, "item"),
    ];
    let stage = tempfile::tempdir().unwrap();
    extract(archive(&entries).as_slice(), stage.path(), "root").unwrap();
    assert!(!stage.path().join("root/item").is_symlink());
    assert!(stage.path().join("root/later").is_file());

    for (source, valid) in [("root/item", true), ("root/root/item", false)] {
        let mut entries = entries[..3].to_vec();
        entries.push(("root/root/item", T::Symlink, ".."));
        entries.push(("root/later", T::Link, source));
        let stage = tempfile::tempdir().unwrap();
        let result = extract(archive(&entries).as_slice(), stage.path(), "root");
        let later = stage.path().join("root/later");
        if valid {
            assert!(later.symlink_metadata().unwrap().is_file());
        } else {
            assert_eq!(fs::read_link(later).unwrap(), Path::new(".."));
        }
        assert_eq!(result.is_ok(), valid, "{source}: {result:?}");
    }
}

#[test]
fn extraction_checks_link_chains() {
    use tar::EntryType as T;
    for (target, valid) in [
        ("d/up/d/up/file", true),
        ("d/up/../outside", false),
        ("d/up/link", false),
    ] {
        let entries = [
            ("root/link", T::Symlink, target),
            ("root/d/up", T::Symlink, ".."),
            ("root/file", T::Regular, ""),
        ];
        let stage = tempfile::tempdir().unwrap();
        let outside = stage.path().join("outside");
        fs::write(&outside, "keep").unwrap();
        let result = extract(archive(&entries).as_slice(), stage.path(), "root");
        assert_eq!(result.is_ok(), valid, "{target}: {result:?}");
        if valid {
            assert!(stage.path().join("root/link").is_file());
        }
        assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");
    }
    let alias = ("root/alias", T::Symlink, ".");
    for link in [
        ("root/alias/link", T::Symlink, "../outside"),
        ("root/link", T::Link, "root/d/up"),
    ] {
        let entries = [alias, ("root/d/up", T::Symlink, ".."), link];
        let stage = tempfile::tempdir().unwrap();
        assert!(extract(archive(&entries).as_slice(), stage.path(), "root").is_err());
    }
}

#[test]
fn extraction_rejects_escapes_and_special_files() {
    use tar::EntryType as T;
    let temp = tempfile::tempdir().unwrap();
    let outside = temp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("keep"), "user data").unwrap();
    let cases = [
        vec![("../outside/keep", T::Regular, "")],
        vec![("/absolute", T::Regular, "")],
        vec![("other/entry", T::Regular, "")],
        vec![("root/device", T::Char, "")],
        vec![("root/pipe", T::Fifo, "")],
        vec![("root/link", T::Link, "../outside/keep")],
        vec![("root/link", T::Symlink, "../../outside")],
        vec![("root/nix/store/a/link", T::Symlink, "/nix/store/b/file")],
        vec![("root", T::Symlink, "file")],
        vec![
            ("root/duplicate", T::Regular, ""),
            ("root/duplicate", T::Regular, ""),
        ],
    ];
    for entries in cases {
        let destination = tempfile::tempdir_in(temp.path()).unwrap();
        assert!(
            extract(archive(&entries).as_slice(), destination.path(), "root").is_err(),
            "accepted {entries:?}"
        );
        assert_eq!(
            fs::read_to_string(outside.join("keep")).unwrap(),
            "user data"
        );
    }
    let destination = tempfile::tempdir_in(temp.path()).unwrap();
    fs::create_dir(destination.path().join("root")).unwrap();
    symlink(&outside, destination.path().join("root/link")).unwrap();
    assert!(
        extract(
            archive(&[("root/link/keep", T::Regular, "")]).as_slice(),
            destination.path(),
            "root"
        )
        .is_err()
    );
    assert_eq!(
        fs::read_to_string(outside.join("keep")).unwrap(),
        "user data"
    );
}

/// Runs `command` to write a file that a test then executes. Had this process
/// opened the file for writing, a child forked meanwhile by a parallel test
/// would inherit that descriptor, and exec would fail with ETXTBSY.
fn child_writes(command: &mut Command) {
    let status = command.stdin(Stdio::null()).status().unwrap();
    assert!(status.success(), "{status}");
}

fn fixture_script(path: &Path, body: &str) {
    let shell = Command::new("sh")
        .args(["-c", "command -v sh"])
        .output()
        .unwrap();
    assert!(shell.status.success());
    let shell = String::from_utf8(shell.stdout).unwrap();
    child_writes(
        Command::new("sh")
            .args(["-c", "printf '%s' \"$1\" > \"$0\""])
            .arg(path)
            .arg(format!("#!{}\n{body}", shell.trim())),
    );
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn fixture_version(prefix: &Path, hash: &str) -> PathBuf {
    let root = prefix.join("versions").join(hash);
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir(root.join("nix")).unwrap();
    child_writes(
        Command::new("cp")
            .arg(env::current_exe().unwrap())
            .arg(root.join("nix/eon")),
    );
    symlink("nix/eon", root.join("eon")).unwrap();
    fs::write(root.join("closure-paths.txt"), "/nix/fixture\n").unwrap();
    let bin = root.join("nix/fixture/bin");
    fs::create_dir_all(&bin).unwrap();
    for name in ["eon-orbit", "eon-venus", ".eon-venus-wrapped"] {
        fs::hard_link(root.join("nix/eon"), bin.join(name)).unwrap();
    }
    let worker = root.join("nix/fixture/libexec/eon-orbit/eon-orbit-worker");
    fs::create_dir_all(worker.parent().unwrap()).unwrap();
    fs::hard_link(root.join("nix/eon"), worker).unwrap();
    fs::write(
        root.join(".eon-source"),
        format!("{MARKER}{hash}\nhttps://proof.invalid/rc/eon-0.1.21-x86_64-linux.tar.zst\n"),
    )
    .unwrap();
    root
}

#[test]
fn selection_and_removal_preserve_payloads_and_unrelated_files() {
    let temp = tempfile::tempdir().unwrap();
    let prefix = temp.path().join("space and apostrophe's prefix");
    let _lock = prefix_lock(&prefix, true).unwrap();
    let a = "a".repeat(64);
    let b = "b".repeat(64);
    let old = fixture_version(&prefix, &a);
    fixture_version(&prefix, &b);
    let inode = fs::metadata(&old).unwrap().ino();
    fs::write(temp.path().join("user-config"), "keep").unwrap();
    select(&prefix, &a, None, None).unwrap();
    select(&prefix, &b, None, None).unwrap();
    assert_eq!(selected(&prefix).unwrap().as_deref(), Some(b.as_str()));
    select(&prefix, &a, None, None).unwrap();
    assert_eq!(fs::metadata(&old).unwrap().ino(), inode);
    fs::remove_file(prefix.join("bin/eon")).unwrap();
    symlink("/unrelated/eon", prefix.join("bin/eon")).unwrap();
    remove(&prefix).unwrap();
    assert_eq!(
        fs::read_link(prefix.join("bin/eon")).unwrap(),
        Path::new("/unrelated/eon")
    );
    assert!(selected(&prefix).unwrap().is_none());
    assert!(version(&prefix, &a, false).is_ok() && version(&prefix, &b, false).is_ok());
    assert_eq!(
        fs::read_to_string(temp.path().join("user-config")).unwrap(),
        "keep"
    );
}

#[test]
fn failed_selection_and_locking_leave_current_usable() {
    let temp = tempfile::tempdir().unwrap();
    let prefix = temp.path().join("owned");
    assert!(prefix_lock(&prefix, false).is_err());
    assert!(!prefix.exists());
    let _lock = prefix_lock(&prefix, true).unwrap();
    assert!(prefix_lock(&prefix, false).is_err());
    let a = "a".repeat(64);
    let b = "b".repeat(64);
    fixture_version(&prefix, &a);
    let bad = fixture_version(&prefix, &b);
    let receipt = fs::read(bad.join(".eon-source")).unwrap();
    select(&prefix, &a, None, None).unwrap();
    fs::write(bad.join("eon"), "invalid executable").unwrap();
    assert!(select(&prefix, &b, None, Some("https://proof.invalid/stable")).is_err());
    // A working executable is not an entrypoint unless it is the link into the tree.
    fs::remove_file(bad.join("eon")).unwrap();
    fs::copy(env::current_exe().unwrap(), bad.join("eon")).unwrap();
    assert!(select(&prefix, &b, None, Some("https://proof.invalid/stable")).is_err());
    assert_eq!(fs::read(bad.join(".eon-source")).unwrap(), receipt);
    assert_eq!(selected(&prefix).unwrap().as_deref(), Some(a.as_str()));
    fs::remove_file(prefix.join("bin/eon")).unwrap();
    fs::write(prefix.join("bin/eon"), "user command").unwrap();
    assert!(select(&prefix, &a, None, None).is_err());
    assert_eq!(selected(&prefix).unwrap().as_deref(), Some(a.as_str()));
    assert_eq!(
        fs::read_to_string(prefix.join("bin/eon")).unwrap(),
        "user command"
    );
    let unrelated = temp.path().join("unrelated");
    fs::create_dir(&unrelated).unwrap();
    fs::set_permissions(&unrelated, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        prefix_lock(&unrelated, true).unwrap_err().to_string(),
        "prefix is not owned by eon-install"
    );
    assert!(unrelated.read_dir().unwrap().next().is_none());
}

#[test]
fn checksums_reject_ambiguous_bindings_and_arguments_reject_invalid_requests() {
    let a = "a".repeat(64);
    assert_eq!(checksum(&format!("{a}  exact\n"), "exact").unwrap(), a);
    for text in [
        format!("{a}  other\n"),
        format!("{a}  exact\n{a}  exact\n"),
        format!("wrong  exact\n{a}  exact\n"),
    ] {
        assert!(checksum(&text, "exact").is_err());
    }
    for args in [
        vec!["remove", "unexpected"],
        vec!["rollback", "invalid", "--dry-run"],
        vec!["remove", "--prefix", "relative"],
        vec!["install", "http://host/a.tar.zst", "--signers", "keys"],
        vec![
            "install",
            "https://host/eon-0.1.21-x86_64-linux.tar.zst",
            "--signers",
            "relative",
        ],
    ] {
        assert!(options(args.into_iter().map(Into::into)).is_err());
    }
}

#[test]
fn release_refuses_ambiguous_path_segments_before_download() {
    let temp = tempfile::tempdir().unwrap();
    let missing = temp.path().join("missing");
    let paths = [
        ".", "x/..", "%2e", "%2E", ".%2E", "%2e.", "%2E%2e", "", "x//y", "mirror.1",
    ];
    let statuses = paths.map(|path| {
        let url = format!("https://host/v0.2.1/{path}/eon-0.2.0-x86_64-linux.tar.zst");
        let error = install(temp.path(), &url, &missing, false).unwrap_err();
        error
            .get_ref()
            .and_then(|error| error.downcast_ref::<Failure>())
            .map_or(1, |failure| failure.status)
    });
    assert_eq!(statuses, [1, 1, 1, 1, 1, 1, 1, 1, 1, 14]);
}

#[test]
fn numbered_release_matches_archive() {
    let temp = tempfile::tempdir().unwrap();
    let prefix = temp.path();
    let hash = "a".repeat(64);
    symlink(format!("versions/{hash}"), prefix.join("current")).unwrap();
    let before = selected(prefix).unwrap();
    for (parent, status) in [
        ("v0.2.0", 14),
        ("v0.2.0-rc.1", 14),
        ("latest", 14),
        ("v0.2.1-rc.1", 10),
        ("v0.2.1", 10),
    ] {
        let url = format!("https://host/releases/download/{parent}/eon-0.2.0-x86_64-linux.tar.zst");
        let error = install(prefix, &url, &prefix.join("missing"), false).unwrap_err();
        let failure = error.get_ref().unwrap().downcast_ref::<Failure>().unwrap();
        assert_eq!(selected(prefix).unwrap(), before);
        assert_eq!(failure.status, status, "{parent}");
        if status == 10 {
            let message = error.to_string();
            assert!(message.contains(parent), "{message}");
            assert!(message.contains("eon-0.2.0-x86_64-linux.tar.zst"));
        }
    }
}

#[test]
fn missing_signer_refuses_before_download_or_prefix_creation() {
    let temp = tempfile::tempdir().unwrap();
    let prefix = temp.path().join("prefix");
    let mut invalid = vec![temp.path().join("missing"), temp.path().to_path_buf()];
    for (name, text) in [
        ("empty", ""),
        ("garbage", "garbage\n"),
        ("invalid-key", "eon-release ssh-ed25519 garbage\n"),
    ] {
        let signers = temp.path().join(name);
        fs::write(&signers, text).unwrap();
        fs::set_permissions(&signers, fs::Permissions::from_mode(0o600)).unwrap();
        invalid.push(signers);
    }
    if fs::metadata("/proc/self").unwrap().uid() != 0 {
        let signers = temp.path().join("unreadable");
        fs::write(&signers, "eon-release ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBMTxGb8xY/l3DZByI/WsCKqDrCqpmbdbA+WnNoPkbdW test\n").unwrap();
        assert!(
            Command::new("ssh-keygen")
                .args(["-Y", "match-principals", "-I", "eon-release", "-f"])
                .arg(&signers)
                .status()
                .unwrap()
                .success()
        );
        fs::set_permissions(&signers, fs::Permissions::from_mode(0o000)).unwrap();
        invalid.push(signers);
    }
    for signers in invalid {
        let error = install(
            &prefix,
            "https://proof.invalid/eon-0.1.21-x86_64-linux.tar.zst",
            &signers,
            false,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("independently trusted"),
            "{error}"
        );
        assert!(!prefix.exists());
    }
    // What another program can put at the path after `install` looked at it. A FIFO must not block.
    let fifo = temp.path().join("fifo");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    assert!(open_record(&fifo).is_none());
    assert!(open_record(temp.path()).is_none());
    let error = options(
        [
            "install",
            "https://proof.invalid/eon-0.1.21-x86_64-linux.tar.zst",
        ]
        .into_iter()
        .map(Into::into),
    )
    .err()
    .unwrap();
    assert!(error.to_string().contains("--signers"), "{error}");
}

#[test]
fn only_the_user_and_root_may_own_the_signer_record() {
    for (owner, mode, refused) in [
        (1000, 0o100600, false),
        (0, 0o100644, false),
        (1001, 0o100600, true),
        (0, 0o100666, true),
    ] {
        assert_eq!(exposed(owner, mode, 1000), refused, "{owner} {mode:o}");
    }
}

#[test]
fn curl_argv_enforces_the_shared_https_policy() {
    let url = "https://proof.invalid/eon-0.1.21-x86_64-linux.tar.zst";
    for (archive, terminal) in [(false, false), (false, true), (true, false), (true, true)] {
        let command = download_command(url, Path::new("/tmp/out"), archive, terminal);
        let args: Vec<_> = command.get_args().map(|a| a.to_str().unwrap()).collect();
        let pairs: Vec<_> = args.windows(2).map(|w| (w[0], w[1])).collect();
        assert_eq!(args.first().copied(), Some("--disable"));
        for flag in [
            "--fail",
            "--location",
            "--show-error",
            "--globoff",
            "--tlsv1.2",
        ] {
            assert!(args.contains(&flag), "{args:?}");
        }
        for pair in [
            ("--proto", "=https"),
            ("--proto-redir", "=https"),
            ("--connect-timeout", "15"),
            ("--max-redirs", "5"),
        ] {
            assert!(pairs.contains(&pair), "{args:?}");
        }
        assert_eq!(args.contains(&"--progress-bar"), archive && terminal);
        assert_eq!(args.contains(&"--silent"), !(archive && terminal));
        assert_eq!(args.contains(&"--max-time"), !archive);
        assert_eq!(pairs.contains(&("--max-time", "900")), !archive);
        assert_eq!(pairs.contains(&("--speed-limit", "1024")), archive);
        assert_eq!(pairs.contains(&("--speed-time", "60")), archive);
    }
}

#[test]
fn extraction_preserves_relative_links_and_hardlinks() {
    use tar::EntryType as T;
    let temp = tempfile::tempdir().unwrap();
    let entries = [
        ("root", T::Directory, "ignored-link-name"),
        ("root/file", T::Regular, "../../ignored-link-name"),
        ("root/hard", T::Link, "root/file"),
        ("root/eon", T::Symlink, "nix/store/component/bin/eon"),
        ("root/nix/store/component/link", T::Symlink, "../other/file"),
    ];
    extract(archive(&entries).as_slice(), temp.path(), "root").unwrap();
    assert!(temp.path().join("root/file").is_file());
    assert!(temp.path().join("root/hard").is_file());
    assert_eq!(
        fs::read_link(temp.path().join("root/eon")).unwrap(),
        Path::new("nix/store/component/bin/eon")
    );
    assert_eq!(
        fs::read_link(temp.path().join("root/nix/store/component/link")).unwrap(),
        Path::new("../other/file")
    );
}

#[test]
fn smoke_timeout_stops_wrapper_and_child() {
    let root = tempfile::tempdir().unwrap();
    fixture_script(
        &root.path().join("eon"),
        "sleep 300 &\necho $! > \"$0.pid\"\nwait\n",
    );
    std::thread::scope(|scope| {
        let check = scope.spawn(|| smoke(root.path(), None));
        let receipt = root.path().join("eon.pid");
        let deadline = Instant::now() + Duration::from_secs(5);
        while fs::read_to_string(&receipt)
            .unwrap_or_default()
            .trim()
            .is_empty()
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        let pid = fs::read_to_string(receipt).unwrap();
        let process = PathBuf::from("/proc").join(pid.trim());
        let start = fs::read_to_string(process.join("stat")).unwrap();
        let start = start
            .rsplit_once(')')
            .unwrap()
            .1
            .split_whitespace()
            .nth(19)
            .unwrap();
        assert!(check.join().unwrap().is_err());
        let same_child = || {
            fs::read_to_string(process.join("stat")).is_ok_and(|stat| {
                stat.rsplit_once(')').unwrap().1.split_whitespace().nth(19) == Some(start)
            }) && fs::read_link(process.join("exe")).is_ok()
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        while same_child() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let leaked = same_child();
        if leaked {
            Command::new("sh")
                .args(["-c", "kill -KILL \"$1\"", "--", pid.trim()])
                .status()
                .unwrap();
        }
        assert!(!leaked, "timed-out preflight left its child running");
    });
}

#[test]
fn smoke_reads_the_version_without_waiting_for_inherited_stdout_to_close() {
    let root = tempfile::tempdir().unwrap();
    fixture_script(
        &root.path().join("eon"),
        "sleep 60 &\necho $! > \"$0.pid\"\nprintf 'eon 0.1.21 g1-test\\n'\n",
    );
    std::thread::scope(|scope| {
        let (sender, receiver) = std::sync::mpsc::channel();
        let root_path = root.path();
        scope.spawn(move || sender.send(smoke(root_path, Some("0.1.21"))).unwrap());
        let result = receiver.recv_timeout(Duration::from_secs(5));
        let pid_file = root.path().join("eon.pid");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !pid_file.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let pid = fs::read_to_string(pid_file).unwrap();
        Command::new("sh")
            .args(["-c", "kill -KILL \"$1\"", "--", pid.trim()])
            .status()
            .unwrap();
        assert!(result.expect("inherited stdout kept smoke waiting").is_ok());
    });
}

#[test]
fn preflight_refusals_preserve_current() {
    let temp = tempfile::tempdir().unwrap();
    let prefix = temp.path().join("prefix");
    let _lock = prefix_lock(&prefix, true).unwrap();
    let a = "a".repeat(64);
    let b = "b".repeat(64);
    let current = fixture_version(&prefix, &a).join("nix/eon");
    fixture_script(&current, "printf 'eon 0.1.21 g1-test\\n'\n");
    select(&prefix, &a, Some("0.1.21"), None).unwrap();
    let target = fixture_version(&prefix, &b);
    let candidate = target.join("nix/eon");
    let receipt = fs::read(target.join(".eon-source")).unwrap();
    let cases = [
        ("printf 'eon 0.1.21 g1-test'\n", Some("0.1.21"), 11, true),
        ("printf 'eon'\n", Some("0.1.21"), 11, true),
        ("printf 'eon 0.1.21 g1-test'\n", None, 11, true),
        (
            "printf '%-1024s' 'eon 0.1.21 g1-test'\n",
            Some("0.1.21"),
            11,
            false,
        ),
        (
            "printf 'eon 0.1.21 g1-test\\n'\n",
            Some("0.1.22"),
            10,
            false,
        ),
    ];
    for (body, expected, expected_status, prompt) in cases {
        fixture_script(&candidate, body);
        let url = expected.map(|_| "https://proof.invalid/stable");
        let started = Instant::now();
        let result = select(&prefix, &b, expected, url);
        let elapsed = started.elapsed();
        if prompt {
            assert!(
                elapsed < Duration::from_secs(20),
                "{body:?} took {elapsed:?}"
            );
        }
        assert_eq!(
            selected(&prefix).unwrap().as_deref(),
            Some(a.as_str()),
            "{body:?}"
        );
        let error = result.unwrap_err();
        let status = error
            .get_ref()
            .unwrap()
            .downcast_ref::<Failure>()
            .unwrap()
            .status;
        assert_eq!(status, expected_status, "{body:?}: {error}");
        assert_eq!(fs::read(target.join(".eon-source")).unwrap(), receipt);
    }
}

#[test]
fn reinstall_refreshes_receipt() {
    let temp = tempfile::tempdir().unwrap();
    let prefix = temp.path().join("prefix");
    let _lock = prefix_lock(&prefix, true).unwrap();
    let hash = "a".repeat(64);
    let root = fixture_version(&prefix, &hash);
    let eon = root.join("nix/eon");
    fixture_script(&eon, "printf 'eon 0.1.21 g1-test\\n'\n");
    let before = fs::read(&eon).unwrap();
    let receipt = root.join(".eon-source");
    let prerelease = fs::read_to_string(&receipt).unwrap();
    let old = File::open(&receipt).unwrap();
    let url = "https://proof.invalid/v0.1.21/eon-0.1.21-x86_64-linux.tar.zst";
    select(&prefix, &hash, Some("0.1.21"), Some(url)).unwrap();
    let stable = format!("{MARKER}{hash}\n{url}\n");
    assert_eq!(fs::read_to_string(&receipt).unwrap(), stable);
    assert_eq!(io::read_to_string(old).unwrap(), prerelease);
    assert_eq!(fs::metadata(receipt).unwrap().mode() & 0o777, 0o600);
    assert_eq!(fs::read(eon).unwrap(), before);
}
