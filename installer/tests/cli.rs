use std::{env, fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

const RETAINED_PROGRAMS: [&str; 4] = [
    "bin/eon-venus",
    "bin/.eon-venus-wrapped",
    "bin/eon-orbit",
    "libexec/eon-orbit/eon-orbit-worker",
];

/// Writes an executable through a child, so no fork of this process holds it open for writing.
fn script(path: &Path, body: &str) {
    let write = r#"printf '#!%s\n%s' "$(command -v sh)" "$1" > "$0" && chmod 700 "$0""#;
    let mut command = Command::new("sh");
    command.args(["-c", write]).arg(path).arg(body);
    assert!(command.status().unwrap().success());
}

#[test]
fn empty_and_relative_xdg_use_the_same_fallback_as_unset() {
    let home = tempfile::tempdir().unwrap();
    let run = |data: Option<&str>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_eon-install"));
        command
            .args(["remove", "--dry-run"])
            .env("HOME", home.path());
        if let Some(data) = data {
            command.env("XDG_DATA_HOME", data);
        } else {
            command.env_remove("XDG_DATA_HOME");
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{:?}", output);
        output.stdout
    };
    let baseline = run(None);
    assert_eq!(run(Some("")), baseline);
    assert_eq!(run(Some("relative/path")), baseline);
    assert!(home.path().read_dir().unwrap().next().is_none());
}

#[test]
fn missing_and_old_ssh_keygen_report_the_host_requirement_before_download() {
    let temp = tempfile::tempdir().unwrap();
    let signers = temp.path().join("allowed_signers");
    fs::write(&signers, "").unwrap();
    fs::set_permissions(&signers, fs::Permissions::from_mode(0o600)).unwrap();
    let prefix = temp.path().join("prefix");
    let run = || {
        let output = Command::new(env!("CARGO_BIN_EXE_eon-install"))
            .args([
                "install",
                "https://proof.invalid/eon-0.1.21-x86_64-linux.tar.zst",
                "--signers",
            ])
            .arg(&signers)
            .arg("--prefix")
            .arg(&prefix)
            .env("PATH", temp.path())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(!prefix.exists());
        String::from_utf8(output.stderr).unwrap()
    };
    assert!(run().contains("ssh-keygen missing"));
    script(
        &temp.path().join("ssh-keygen"),
        "printf '%s\\n' 'Unsupported operation for -Y: \"match-principals\"' >&2\nexit 1\n",
    );
    assert!(run().contains("this ssh-keygen is too old (needs OpenSSH 8.9+)"));
    script(&temp.path().join("ssh-keygen"), "exit 0");
    assert!(run().contains("curl"));
}

#[test]
fn a_signer_record_swapped_during_the_download_authorizes_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let archive = "eon-0.1.21-x86_64-linux.tar.zst";
    let signers = root.join("allowed_signers");
    // The fake curl swaps the record, between the installer's check and its use.
    script(
        &root.join("curl"),
        r#"[ "$2" = --version ] && exit 0
for arg; do
  [ "$last" = --output ] && out=$arg
  last=$arg
done
cat "$SERVED/${last##*/}" > "$out"
cat "$SERVED/swap" > "$SERVED/allowed_signers"
stat -c %a "${out%/*}" > "$SERVED/downloads-mode"
"#,
    );
    let shell = |line: &str| {
        let mut command = Command::new("sh");
        command.current_dir(root).args(["-ec", line]);
        command.env_remove("SSH_AUTH_SOCK");
        assert!(command.status().unwrap().success(), "{line}");
    };
    shell(&format!(
        r#"for key in trusted attacker; do
  ssh-keygen -q -t ed25519 -N '' -f $key
  echo "eon-release namespaces=\"eon-bundle\" $(cat $key.pub)" > $key.record
done
cp attacker.record swap
echo archive > {archive}
sha256sum {archive} > SHA256SUMS"#
    ));
    let mut path = vec![root.to_path_buf()];
    path.extend(env::split_paths(&env::var_os("PATH").unwrap()));
    let mut wrong = Vec::new();
    // The key that signed the release, the record's mode, the exit status, the stderr text.
    for (key, mode, status, text) in [
        ("trusted", 0o600, 0, ""),
        ("trusted", 0o664, 0, "chmod go-w"),
        ("attacker", 0o600, 10, "signature verification failed"),
        ("trusted", 0o666, 14, "every user can write it"),
    ] {
        shell(&format!(
            "rm -f SHA256SUMS.sig; cat trusted.record > allowed_signers
ssh-keygen -q -Y sign -f {key} -n eon-bundle SHA256SUMS"
        ));
        fs::set_permissions(&signers, fs::Permissions::from_mode(mode)).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_eon-install"))
            .args(["install", &format!("https://proof.invalid/{archive}")])
            .args(["--dry-run", "--prefix", "/nonexistent", "--signers"])
            .arg(&signers)
            .env("PATH", env::join_paths(&path).unwrap())
            .env("SERVED", root)
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        // Exit 14 comes before any download, so only the other cases ran the swap.
        let last = ["trusted.record", "swap"][usize::from(status != 14)];
        if output.status.code() != Some(status)
            || !stderr.contains(text)
            || fs::read(&signers).unwrap() != fs::read(root.join(last)).unwrap()
        {
            wrong.push(format!("{key} {mode:o}: {}\n{stderr}", output.status));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let downloads = fs::read_to_string(root.join("downloads-mode")).unwrap();
    // A setgid TMPDIR adds a leading 2.
    assert!(
        downloads.trim().ends_with("700"),
        "the copy must stay private: {downloads}"
    );
}

#[test]
fn update_preserves_remove_and_rollback_before_prefix_lock() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let payload = root.join("payload");
    fs::create_dir(&payload).unwrap();
    std::os::unix::fs::symlink("launcher", payload.join("eon")).unwrap();
    fs::write(payload.join("closure-paths.txt"), "/nix/store/fixture\n").unwrap();
    let package = payload.join("nix/store/fixture");
    fs::create_dir_all(package.join("bin")).unwrap();
    fs::create_dir_all(package.join("libexec/eon-orbit")).unwrap();
    for name in RETAINED_PROGRAMS {
        script(&package.join(name), ":");
    }
    for version in ["0.1.0", "0.2.0", "0.3.0"] {
        let name = format!("eon-{version}-x86_64-linux");
        script(&payload.join("launcher"), &format!("echo eon {version}"));
        let mut tar = tar::Builder::new(Vec::new());
        tar.follow_symlinks(false);
        tar.append_dir_all(&name, &payload).unwrap();
        let bytes = zstd::stream::encode_all(&tar.into_inner().unwrap()[..], 1).unwrap();
        fs::write(root.join(format!("{name}.tar.zst")), bytes).unwrap();
    }
    let curl = r#"
        if [ "$2" = --version ]; then
            [ -f armed ] || exit 0
            rm armed || exit 1
            case "$action" in
                interrupted) rm "$prefix/bin/eon" ;;
                *) "$installer" $action --prefix "$prefix" ;;
            esac && touch completed
            exit $?
        fi
        for arg; do [ "$last" = --output ] && out=$arg; last=$arg; done
        touch fetched
        if [ "$action" = busy ] && [ "${last##*/}" = "$b" ]; then
            "$installer" remove --prefix "$prefix" || echo $? > busy-status
        fi
        cat "${last##*/}" > "$out"
    "#;
    script(&root.join("curl"), curl);
    let test = r#"
        export PATH="$PWD:$PATH" prefix action b=eon-0.3.0-x86_64-linux.tar.zst wrong=
        ssh-keygen -q -t ed25519 -N '' -f key
        echo "eon-release $(cat key.pub)" > signers
        sha256sum *.tar.zst > SHA256SUMS
        ssh-keygen -q -Y sign -f key -n eon-bundle SHA256SUMS
        install() { "$installer" install "https://proof.invalid/$1" --prefix "$prefix" --signers "$PWD/signers"; }
        set -- $(cut -d' ' -f1 SHA256SUMS) # C (rollback), A (current), B (update)
        for action in remove "rollback $1" interrupted busy; do
            prefix="$PWD/${action%% *}"
            install eon-0.1.0-x86_64-linux.tar.zst
            install eon-0.2.0-x86_64-linux.tar.zst
            rm -f fetched completed
            [ "$action" = busy ] || touch armed
            status=0
            EON_INSTALLER_EXPECTED_SHA256=$2 install "$b" || status=$?
            current=$(readlink "$prefix/current" || :)
            echo "$action status=$status current=$current candidate=versions/$3"
            case "$action" in
                busy) [ "$(cat busy-status)" = 12 ] && [ "$status" = 0 ] && [ "$current" = "versions/$3" ] || exit 1; continue ;;
                remove) [ ! -L "$prefix/current" ] && [ ! -L "$prefix/bin/eon" ] || wrong="$wrong remove" ;;
                rollback*) [ "$current" = "versions/$1" ] && [ "$(readlink "$prefix/bin/eon")" = ../current/eon ] || wrong="$wrong rollback" ;;
                interrupted)
                    [ "$current" = "versions/$2" ] && [ ! -L "$prefix/bin/eon" ] || wrong="$wrong interrupted"
                    ;;
            esac
            [ -f completed ] && [ "$status" = 15 ] && [ ! -f fetched ] || wrong="$wrong $action"
            if [ "$action" = interrupted ]; then
                unset EON_INSTALLER_EXPECTED_SHA256
                install eon-0.2.0-x86_64-linux.tar.zst
                [ "$(readlink "$prefix/bin/eon")" = ../current/eon ]
            fi
        done
        [ -z "$wrong" ]
    "#;
    let mut command = Command::new("sh");
    command.current_dir(root).args(["-ec", test]);
    command.env("installer", env!("CARGO_BIN_EXE_eon-install"));
    assert!(command.status().unwrap().success());
}

#[test]
fn install_checks_the_host_before_fetching_and_reuses_a_signed_version() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let archive = "eon-0.2.1-x86_64-linux.tar.zst";
    let url = format!("https://proof.invalid/{archive}");
    let damaged = zstd::stream::encode_all(&b"broken tar"[..], 1).unwrap();
    fs::write(root.join(archive), damaged).unwrap();
    let prefix = root.join("Eon's prefix");
    let requests = root.join("requests");
    let setup = format!(
        r#"
        for tool in ssh-keygen cat ln; do ln -s "$(command -v "$tool")" "$tool"; done
        ssh-keygen -q -t ed25519 -N '' -f key
        echo "eon-release $(cat key.pub)" > signers
        chmod 600 signers
        sha256sum {archive} > SHA256SUMS
        ssh-keygen -q -Y sign -f key -n eon-bundle SHA256SUMS
        mkdir -m700 "Eon's prefix"
    "#
    );
    assert!(
        Command::new("sh")
            .current_dir(root)
            .args(["-ec", &setup])
            .status()
            .unwrap()
            .success()
    );
    script(
        &root.join("curl"),
        r#"
        [ -f switch ] && ln -sfn bad:name active
        [ "$2" = --version ] && { echo probe > probe; exit 0; }
        for arg; do [ "$last" = --output ] && out=$arg; [ "$arg" = --progress-bar ] && printf '###\n' >&2; last=$arg; done
        echo "${last##*/}" >> requests
        echo "${last##*/}|$*" >> curl-args
        [ -f full ] && exit 23
        [ -f stall ] && [ "${last##*/}" = "eon-0.2.1-x86_64-linux.tar.zst" ] && { echo "curl: (28) Operation too slow" >&2; exit 28; }
        cat "${last##*/}" > "$out"
    "#,
    );
    let bad = root.join("bad:name");
    let installer = |action: &str, path: Option<&Path>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_eon-install"));
        cmd.current_dir(root).env("PATH", root).env("TMPDIR", root);
        if let Some(path) = path {
            cmd.arg("--prefix").arg(path);
        } else {
            cmd.env("XDG_DATA_HOME", &bad);
        }
        cmd.arg(action);
        if action == "install" {
            cmd.arg(&url).arg("--signers").arg(root.join("signers"));
        }
        cmd
    };
    let mut wrong = Vec::new();
    let mut check = |code, text: &str, expected: &str| {
        fs::write(&requests, "").unwrap();
        fs::write(root.join("curl-args"), "").unwrap();
        let output = installer("install", Some(&prefix)).output().unwrap();
        let got = fs::read_to_string(&requests).unwrap();
        let err = String::from_utf8(output.stderr).unwrap();
        if output.status.code() != Some(code)
            || !err.contains(text)
            || err.contains("###")
            || got != expected
            || (code == 11 && !err.contains("rollback"))
        {
            wrong.push(format!(
                "{text} got {:?}, {err}, requests {got:?}",
                output.status
            ));
        }
    };
    check(1, "timeout", "");
    script(&root.join("timeout"), "exit 125");
    check(1, "timeout", "");
    script(&root.join("timeout"), r#"shift 2; "$@""#);
    check(1, "not owned", "");
    let marker = prefix.join(".eon-install");
    fs::write(&marker, "eon-install-v1\n").unwrap();
    let lock = fs::File::open(marker).unwrap();
    lock.try_lock().unwrap();
    check(12, "busy", "");
    drop(lock);
    let bin = prefix.join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(bin.join("eon"), "").unwrap();
    check(1, "unrelated", "");
    fs::remove_file(bin.join("eon")).unwrap();
    fs::write(root.join("full"), "").unwrap();
    check(13, "TMPDIR", "SHA256SUMS\n");
    fs::remove_file(root.join("full")).unwrap();
    let hash = &fs::read_to_string(root.join("SHA256SUMS")).unwrap()[..64];
    let old = "b".repeat(64);
    let versions = prefix.join("versions");
    for digest in [hash, &old] {
        let version = versions.join(digest);
        let package = version.join("nix/store/fixture");
        fs::create_dir_all(package.join("bin")).unwrap();
        fs::create_dir_all(package.join("libexec/eon-orbit")).unwrap();
        fs::set_permissions(&version, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(version.join("closure-paths.txt"), "/nix/store/fixture\n").unwrap();
        let source = format!("https://github.com/eonterm/eon/releases/download/v0.2.1/{archive}");
        let receipt = format!("eon-install-v1\n{digest}\n{source}\n");
        fs::write(version.join(".eon-source"), receipt).unwrap();
        script(
            &version.join("launcher"),
            "[ -f switch ] && ln -sfn bad:name active; echo checked > smoke; echo eon 0.2.1 fixture",
        );
        std::os::unix::fs::symlink("launcher", version.join("eon")).unwrap();
        for name in RETAINED_PROGRAMS {
            fs::copy(version.join("launcher"), package.join(name)).unwrap();
        }
    }
    let current = prefix.join("current");
    let selected = Path::new("versions").join(&old);
    let rollback = || {
        let mut cmd = installer("rollback", Some(&prefix));
        let status = cmd.arg(&old).status().unwrap();
        assert!(status.success());
        assert_eq!(fs::read_link(&current).unwrap(), selected);
        fs::remove_file(root.join("smoke")).unwrap();
    };
    rollback();
    let target = versions.join(hash);
    let receipt = target.join(".eon-source");
    let sums = "SHA256SUMS\nSHA256SUMS.sig\n";
    let retained = root.join("retained");
    fs::rename(&target, &retained).unwrap();
    fs::write(root.join("stall"), "").unwrap();
    check(13, "Operation too slow", &format!("{sums}{archive}\n"));
    for line in fs::read_to_string(root.join("curl-args")).unwrap().lines() {
        let is_archive = line.starts_with(archive);
        assert_eq!(line.contains("--max-time 900"), !is_archive, "{line}");
        assert_eq!(
            line.contains("--speed-limit 1024 --speed-time 60"),
            is_archive,
            "{line}"
        );
        assert!(line.contains("--silent --show-error"), "{line}");
    }
    fs::remove_file(root.join("stall")).unwrap();
    check(10, "", &format!("{sums}{archive}\n"));
    assert_eq!(fs::read_link(&current).unwrap(), selected);
    fs::rename(retained, &target).unwrap();
    let before = fs::read(&receipt).unwrap();
    let mut changed = Vec::new();
    let mut refuse = |code, name: &str| {
        let previous = fs::read(&receipt).unwrap();
        check(code, name, sums);
        if fs::read(&receipt).unwrap() != previous
            || fs::read_link(&current).unwrap() != selected
            || root.join("smoke").exists()
        {
            changed.push(name.to_owned());
        }
        rollback();
    };
    let extra = format!("{url}\nextra\n");
    for suffix in ["", "old\n", &extra] {
        let bad = format!("eon-install-v1\n{hash}\n{suffix}");
        fs::write(&receipt, &bad).unwrap();
        refuse(1, "receipt");
    }
    fs::write(&receipt, &before).unwrap();
    let package = target.join("nix/store/fixture");
    let venus = package.join("bin/eon-venus");
    fs::set_permissions(&venus, fs::Permissions::from_mode(0o455)).unwrap();
    refuse(11, "eon-venus");
    fs::set_permissions(venus, fs::Permissions::from_mode(0o700)).unwrap();
    for name in RETAINED_PROGRAMS {
        let path = package.join(name);
        fs::remove_file(&path).unwrap();
        refuse(11, name.rsplit('/').next().unwrap());
        fs::copy(target.join("launcher"), path).unwrap();
    }
    let refreshed = format!("eon-install-v1\n{hash}\n{url}\n");
    for path in ["eon/", "eon/.", "eon/v0.2.0"] {
        let source = format!("https://mirror.invalid/{path}/{archive}");
        fs::write(&receipt, format!("eon-install-v1\n{hash}\n{source}\n")).unwrap();
        check(0, "", sums);
        if fs::read_to_string(&receipt).unwrap() != refreshed
            || fs::read_link(&current).unwrap() != Path::new("versions").join(hash)
            || !root.join("smoke").exists()
        {
            changed.push(source);
        }
        rollback();
    }
    fs::write(&receipt, before).unwrap();
    check(0, "", sums);
    assert_eq!(
        fs::read_link(&current).unwrap(),
        Path::new("versions").join(hash)
    );
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(changed.is_empty(), "unexpected changes for {changed:?}");
    assert!(root.join("smoke").exists());
    assert!(
        fs::read_to_string(receipt)
            .unwrap()
            .ends_with(&format!("{url}\n"))
    );
    rollback();
    // A parent link that moves to a colon directory during the run changes nothing.
    let active = root.join("active");
    let hidden = bad.join("Eon's prefix");
    fs::create_dir_all(&hidden).unwrap();
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o700)).unwrap();
    fs::copy(prefix.join(".eon-install"), hidden.join(".eon-install")).unwrap();
    fs::write(root.join("switch"), "").unwrap();
    let switched = [
        ("install", "Eon's prefix"),
        ("rollback", "Eon's prefix"),
        ("install", "new"),
    ]
    .map(|(action, name)| {
        let _ = fs::remove_file(&active);
        std::os::unix::fs::symlink(root, &active).unwrap();
        let mut cmd = installer(action, Some(&active.join(name)));
        if action == "rollback" {
            cmd.arg(&old);
        }
        let status = cmd.status().unwrap();
        assert_eq!(fs::read_link(&active).unwrap(), Path::new("bad:name"));
        (status.code(), fs::read_link(&current).unwrap())
    });
    let installed = Path::new("versions").join(hash);
    // The archive is damaged, so only a retained version can be selected.
    assert_eq!(
        switched,
        [
            (Some(0), installed),
            (Some(0), selected.clone()),
            (Some(10), selected.clone())
        ]
    );
    assert!(root.join("new/.eon-install").exists() && !bad.join("new").exists());
    assert_eq!(fs::read_dir(&hidden).unwrap().count(), 1);
    fs::remove_dir_all(&bad).unwrap();
    fs::remove_file(root.join("switch")).unwrap();
    fs::remove_file(root.join("smoke")).unwrap();
    let alias = root.join("alias");
    std::os::unix::fs::symlink(&prefix, &alias).unwrap();
    let linked = ["alias", "alias/", "alias/."].map(|name| {
        let path = root.join(name);
        let run = |action| installer(action, Some(&path));
        let install = run("install").status().unwrap();
        let changed = fs::read_link(&current).unwrap() == Path::new("versions").join(hash);
        let rollback = run("rollback").arg(&old).status().unwrap();
        assert_eq!(fs::read_link(&current).unwrap(), selected);
        (install.success(), changed, rollback.success())
    });
    fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink("missing", &alias).unwrap();
    let dry = ["install", "rollback"].map(|action| {
        let mut cmd = installer(action, Some(&alias));
        if action == "rollback" {
            cmd.arg(hash);
        }
        cmd.arg("--dry-run").status().unwrap().success()
    });
    assert_eq!(fs::read_link(&alias).unwrap(), Path::new("missing"));
    assert!(!root.join("missing").exists());
    fs::remove_file(&alias).unwrap();
    let ok = (true, true, true);
    assert_eq!((linked, dry), ([(false, false, false), ok, ok], [true; 2]));
    fs::remove_file(root.join("smoke")).unwrap();
    fs::remove_file(root.join("probe")).unwrap();
    fs::write(&requests, "").unwrap();
    let reject = |path: Option<&Path>, offending: &Path| {
        let bytes = offending.as_os_str().as_encoded_bytes();
        let mut rollback = installer("rollback", path);
        for cmd in [&mut installer("install", path), rollback.arg(hash)] {
            for flag in [None, Some("--dry-run")] {
                let output = cmd.args(flag).output().unwrap();
                let err = String::from_utf8(output.stderr).unwrap();
                assert_eq!(output.status.code(), Some(1), "{cmd:?} {err}");
                assert!(err.as_bytes().windows(bytes.len()).any(|w| w == bytes));
                assert!(err.contains("colons separate search paths"), "{err}");
                assert!(!root.join("probe").exists() && !root.join("smoke").exists());
                assert!(fs::read(&requests).unwrap().is_empty());
                if bad.exists() {
                    assert_eq!(fs::read_link(bad.join("current")).unwrap(), selected);
                }
            }
        }
    };
    reject(Some(&bad), &bad);
    reject(None, &bad.join("eon/install"));
    assert!(!bad.exists());
    fs::rename(&prefix, &bad).unwrap();
    std::os::unix::fs::symlink(&bad, &alias).unwrap();
    let real = bad.canonicalize().unwrap();
    reject(Some(&alias.join("missing/install")), &real);
    assert!(!bad.join("missing").exists());
    reject(Some(&alias), &real);
    reject(Some(&bad), &bad);
    assert_eq!(fs::read_link(bad.join("current")).unwrap(), selected);
    let status = installer("remove", Some(&bad)).status().unwrap();
    assert!(status.success());
    assert!(!bad.join("current").is_symlink() && !bad.join("bin/eon").is_symlink());
    assert!(bad.join(selected).is_dir() && bad.join("versions").join(hash).is_dir());
}
