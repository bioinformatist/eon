use std::{env, fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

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
        r#"for arg; do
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
