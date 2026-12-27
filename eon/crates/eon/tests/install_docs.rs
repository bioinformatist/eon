use std::{fs, process::Command};

fn block<'a>(page: &'a str, section: &str) -> &'a str {
    let (_, rest) = page.split_once(section).unwrap();
    let (_, code) = rest.split_once("```sh\n").unwrap();
    code.split_once("\n```").unwrap().0
}

#[test]
fn pasted_install_commands_stop_on_failure() {
    let usage = include_str!("../../../../docs/USAGE.md");
    let switch = block(usage, "A tag install never updates").replace("ENTRY", "old");
    // Only Linux eon-test supplies both the manual bundle page and its signing tools.
    let manual = cfg!(target_os = "linux") && std::env::var_os("EON_TEST_SANDBOX").is_some();
    let mut failures = Vec::new();
    for (case, package, success, expected) in [
        ("good", "", true, "checksum versions launch"),
        ("bad-signature", "", false, ""),
        ("changed-archive", "", false, "checksum"),
        ("old-manifest", "", false, "checksum"),
        ("build", "no-helix", false, "build"),
        ("add", "default", false, "build remove add"),
        ("switch", "no-helix", true, "build remove add"),
    ] {
        let script = match package {
            "" if !manual => continue,
            "" => {
                let page = fs::read_to_string("../../../docs/MANUAL-BUNDLE.md").unwrap();
                block(&page, "## Verification before extraction").to_owned()
            }
            _ => switch.replace("PACKAGE", package),
        };
        let home = tempfile::tempdir().unwrap();
        let output = Command::new("sh")
            .current_dir(home.path())
            .env("HOME", home.path())
            .args(["-ec", FIXTURE, case, &script, package])
            .output()
            .unwrap();
        let dir = home.path().join("downloads");
        let calls = fs::read_to_string(dir.join("calls")).unwrap_or_else(|_| panic!("{output:?}"));
        let extracted = dir.join("eon-VERSION-x86_64-linux/extracted").exists();
        if output.status.success() != success
            || calls.trim().replace('\n', " ") != expected
            || extracted != (case == "good")
            || (case == "good" && !output.stderr.is_empty())
        {
            failures.push(format!("{case}: {calls} {output:?}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

const FIXTURE: &str = r#"
mkdir downloads
cd downloads
if [ -z "$2" ]; then
    d=eon-VERSION-x86_64-linux
    mkdir "$d" "$HOME/.config" "$HOME/.config/eon"
    printf '#!%s\necho "${1:-launch}" >> calls\n' "$(command -v sh)" > "$d/eon"
    chmod +x "$d/eon"
    touch "$d/extracted"
    tar --zstd -cf "$d.tar.zst" "$d"
    if [ "$0" = old-manifest ]; then
        old=eon-OLD-x86_64-linux
        cp -R "$d" "$old"
        tar --zstd -cf "$old.tar.zst" "$old"
        sha256sum "$old.tar.zst" > SHA256SUMS
    else
        sha256sum "$d.tar.zst" > SHA256SUMS
    fi
    ssh-keygen -q -t ed25519 -N '' -f key
    echo "eon-release namespaces=\"eon-bundle\" $(cat key.pub)" > "$HOME/.config/eon/allowed_signers"
    ssh-keygen -q -Y sign -f key -n eon-bundle SHA256SUMS
    if [ "$0" = bad-signature ]; then echo >> SHA256SUMS; fi
    if [ "$0" = changed-archive ]; then touch "$d/extra"; tar --zstd -cf "$d.tar.zst" "$d"; fi
    mv "$d" original
    if [ "$0" != good ]; then
        mkdir "$d"
        cp original/eon "$d/eon"
    fi
    sha256sum() { echo checksum >> calls; command sha256sum "$@"; }
else
    PATH=/nonexistent
    target=github:eonterm/eon/main#$2
    nix() {
        case "$*" in
            "build --no-link --refresh $target") op=build ;;
            "profile remove old") op=remove ;;
            "profile add --refresh $target") op=add ;;
            *) op=unexpected ;;
        esac
        echo "$op" >> calls
        [ "$op" != "$0" ]
    }
fi
> calls
set +e
eval "$1"
"#;
