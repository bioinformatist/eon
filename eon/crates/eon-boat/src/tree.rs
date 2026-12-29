//! Capture through a temporary index, then export verified raw blobs without checkout filters.

use super::Client;
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Deserialize, Serialize)]
pub(crate) struct Identity {
    root: PathBuf,
    tree: String,
    cwd: String,
}

impl Identity {
    pub fn tree(&self) -> &str {
        &self.tree
    }
    pub fn verify(&self) -> Result<(), String> {
        let cwd = std::env::current_dir().map_err(|_| "source-cwd")?;
        let actual = Source::prepare(&cwd, None, false)?;
        if actual.root != self.root || actual.tree != self.tree || actual.cwd != self.cwd {
            return Err("local-source-mismatch".into());
        }
        Ok(())
    }
}

pub(super) struct Source {
    _temporary: tempfile::TempDir,
    pub directory: PathBuf,
    pub tree: String,
    pub base: String,
    pub cwd: String,
    root: PathBuf,
}

fn git_output(
    client: Option<&Client>,
    root: &Path,
    index: Option<&Path>,
    args: &[&OsStr],
    stdin: Stdio,
) -> Result<std::process::Output, String> {
    let mut command = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.as_bytes().starts_with(b"GIT_") {
            command.env_remove(key);
        }
    }
    command
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    let child = command.spawn().map_err(|_| "git-unavailable")?;
    // Git returns raw blobs, not control JSON.
    super::collect(child, client, usize::MAX)
}

fn git(
    client: Option<&Client>,
    root: &Path,
    index: Option<&Path>,
    args: &[&OsStr],
) -> Result<Vec<u8>, String> {
    let output = git_output(client, root, index, args, Stdio::null())?;
    if !output.status.success() {
        return Err("tree-not-exportable".into());
    }
    Ok(output.stdout)
}

fn verify_blob(
    client: Option<&Client>,
    root: &Path,
    data: &[u8],
    expected: &str,
) -> Result<(), String> {
    // Keep the collector polling cancellation even when Git stops reading.
    let (input, mut writer) = std::io::pipe().map_err(|_| "source-blob-verify")?;
    let output = std::thread::scope(|scope| {
        let feed = std::thread::Builder::new()
            .spawn_scoped(scope, move || writer.write_all(data))
            .map_err(|_| "source-blob-verify")?;
        let output = git_output(
            client,
            root,
            None,
            &[
                "hash-object".as_ref(),
                "--no-filters".as_ref(),
                "--stdin".as_ref(),
            ],
            input.into(),
        );
        let written = feed.join().map_err(|_| "source-blob-verify")?;
        let output = output?;
        written.map_err(|_| "source-blob-verify")?;
        Ok::<_, String>(output)
    })?;
    if !output.status.success() || text(output.stdout)? != expected {
        return Err("source-blob-verify".into());
    }
    Ok(())
}

fn text(bytes: Vec<u8>) -> Result<String, String> {
    String::from_utf8(bytes)
        .map(|s| s.trim_end_matches('\n').to_owned())
        .map_err(|_| "tree-not-exportable".into())
}

impl Source {
    pub(crate) fn identity(&self) -> Identity {
        Identity {
            root: self.root.clone(),
            tree: self.tree.clone(),
            cwd: self.cwd.clone(),
        }
    }

    pub fn capture(cwd: &Path, client: Option<&Client>) -> Result<Self, String> {
        Self::prepare(cwd, client, true)
    }

    fn prepare(cwd: &Path, client: Option<&Client>, export: bool) -> Result<Self, String> {
        let git =
            |root: &Path, index: Option<&Path>, args: &[&OsStr]| git(client, root, index, args);
        let root = PathBuf::from(text(git(
            cwd,
            None,
            &["rev-parse".as_ref(), "--show-toplevel".as_ref()],
        )?)?);
        if !git(
            &root,
            None,
            &[
                "ls-files".as_ref(),
                "--others".as_ref(),
                "--exclude-standard".as_ref(),
                "-z".as_ref(),
            ],
        )?
        .is_empty()
        {
            return Err("untracked-files-not-proven".into());
        }
        let temporary = tempfile::Builder::new()
            .prefix("eon-boat-")
            .tempdir()
            .map_err(|_| "source-tempdir")?;
        let index = temporary.path().join("index");
        let actual_index = text(git(
            &root,
            None,
            &[
                "rev-parse".as_ref(),
                "--git-path".as_ref(),
                "index".as_ref(),
            ],
        )?)?;
        // Git rechecks same-stat edits only when they may be as recent as the index.
        let copy_index = || -> std::io::Result<()> {
            let mut original = fs::File::open(root.join(actual_index))?;
            let modified = original.metadata()?.modified()?;
            let mut copy = fs::File::create_new(&index)?;
            std::io::copy(&mut original, &mut copy)?;
            copy.set_modified(modified)
        };
        copy_index().map_err(|_| "source-index")?;
        if !git(
            &root,
            Some(&index),
            &["ls-files".as_ref(), "--unmerged".as_ref(), "-z".as_ref()],
        )?
        .is_empty()
        {
            return Err("unmerged-source-index".into());
        }
        git(
            &root,
            Some(&index),
            &["add".as_ref(), "-u".as_ref(), "--".as_ref(), ".".as_ref()],
        )?;
        let tree = text(git(&root, Some(&index), &["write-tree".as_ref()])?)?;
        let entries = git(
            &root,
            Some(&index),
            &["ls-files".as_ref(), "--stage".as_ref(), "-z".as_ref()],
        )?;
        let directory = temporary.path().join("eon");
        fs::create_dir(&directory).map_err(|_| "source-directory")?;
        let canonical_root = directory.canonicalize().map_err(|_| "source-directory")?;
        let cwd = cwd.strip_prefix(&root).map_err(|_| "source-cwd")?;
        let mut has_cwd = cwd.as_os_str().is_empty();
        let mut links = Vec::new();
        let entries = entries
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty());
        let needs_paths = export || entries.clone().any(|entry| entry.starts_with(b"120000 "));
        for entry in entries {
            if entry.starts_with(b"160000 ") {
                return Err("gitlinks-not-exportable".into());
            }
            let tab = entry
                .iter()
                .position(|byte| *byte == b'\t')
                .ok_or("source-index")?;
            let fields = std::str::from_utf8(&entry[..tab])
                .map_err(|_| "source-index")?
                .split(' ')
                .collect::<Vec<_>>();
            let [mode, oid, "0"] = fields.as_slice() else {
                return Err("source-index".into());
            };
            if !matches!(*mode, "100644" | "100755" | "120000")
                || !matches!(oid.len(), 40 | 64)
                || !oid.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err("source-index".into());
            }
            let relative = Path::new(OsStr::from_bytes(&entry[tab + 1..]));
            has_cwd |= relative
                .parent()
                .is_some_and(|parent| parent.starts_with(cwd));
            if !relative
                .components()
                .all(|part| matches!(part, Component::Normal(name) if name != ".git"))
            {
                return Err("source-index-path".into());
            }
            let data = git(
                &root,
                None,
                &["cat-file".as_ref(), "blob".as_ref(), oid.as_ref()],
            )?;
            verify_blob(client, &root, &data, oid)?;
            if !needs_paths {
                continue;
            }
            let path = directory.join(relative);
            fs::create_dir_all(path.parent().ok_or("source-index-path")?)
                .map_err(|_| "source-directory")?;
            if *mode == "120000" {
                symlink(OsStr::from_bytes(&data), &path).map_err(|_| "source-symlink")?;
                if fs::read_link(&path)
                    .map_err(|_| "source-symlink")?
                    .as_os_str()
                    .as_bytes()
                    != data
                {
                    return Err("source-blob-verify".into());
                }
                links.push(path);
            } else if !export {
                // Only names are needed to resolve links in the verified tree.
                fs::File::create_new(path).map_err(|_| "source-blob-write")?;
            } else {
                let permissions = if *mode == "100755" { 0o755 } else { 0o644 };
                fs::write(&path, &data).map_err(|_| "source-blob-write")?;
                fs::set_permissions(&path, fs::Permissions::from_mode(permissions))
                    .map_err(|_| "source-blob-write")?;
                if fs::read(&path).map_err(|_| "source-blob-verify")? != data
                    || fs::metadata(&path)
                        .map_err(|_| "source-blob-verify")?
                        .permissions()
                        .mode()
                        & 0o777
                        != permissions
                {
                    return Err("source-blob-verify".into());
                }
            }
        }
        for path in links {
            let target = fs::canonicalize(path).map_err(|_| "source-symlink")?;
            if !target.starts_with(&canonical_root) {
                return Err("escaping-source-symlink".into());
            }
        }
        if !has_cwd {
            return Err("source-cwd".into());
        }
        let cwd = cwd.to_str().ok_or("source-cwd-not-utf8")?.to_owned();
        let base = text(git(&root, None, &["rev-parse".as_ref(), "HEAD".as_ref()])?)?;
        Ok(Self {
            root,
            _temporary: temporary,
            directory: if directory.to_str().is_some() {
                directory
            } else {
                canonical_root
            },
            tree,
            base,
            cwd,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soak_fallback_verifies_without_a_second_full_export() {
        if let Ok(json) = std::env::var("BOAT_TEST_IDENTITY") {
            let expected: Identity = serde_json::from_str(&json).unwrap();
            let result = expected.verify();
            if std::env::var("BOAT_TEST_CHANGE").unwrap() == "none" {
                result.unwrap();
            } else {
                assert_eq!(result.unwrap_err(), "local-source-mismatch");
            }
            return;
        }
        for change in ["none", "byte", "mode", "link", "extra"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let run = |args: &[&str]| {
                let args: Vec<_> = args.iter().map(OsStr::new).collect();
                git(None, &root, None, &args).unwrap()
            };
            run(&["init", "-q"]);
            run(&["config", "core.filemode", "true"]);
            let file = root.join("file");
            let link = root.join("link");
            fs::write(&file, "a").unwrap();
            fs::write(root.join("large"), vec![0; 1 << 20]).unwrap();
            symlink("file", &link).unwrap();
            run(&["add", "."]);
            run(&["config", "user.name", "Build"]);
            run(&["config", "user.email", "build@invalid"]);
            run(&["commit", "-qm", "source"]);
            let identity = Source::capture(&root, None).unwrap().identity();
            match change {
                "none" => {}
                "byte" => fs::write(&file, "b").unwrap(),
                "mode" => fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap(),
                "link" => {
                    fs::remove_file(&link).unwrap();
                    symlink("large", &link).unwrap();
                }
                "extra" => fs::write(root.join("extra"), "new").unwrap(),
                _ => unreachable!(),
            }
            run(&["add", "."]);
            // Bound only the verifier's files, never the test runner or the shared volume.
            let json = serde_json::to_string(&identity).unwrap();
            let out = Command::new("bash")
                .current_dir(&root)
                .env("BOAT_TEST_IDENTITY", json)
                .env("BOAT_TEST_CHANGE", change)
                .args(["-ec", "ulimit -f 512; trap '' XFSZ; exec \"$@\"", "verify"])
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tree::tests::soak_fallback_verifies_without_a_second_full_export",
                    "--nocapture",
                ])
                .output()
                .unwrap();
            assert!(out.status.success(), "{change}: {out:?}");
            assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
        }
    }

    #[test]
    fn review_export_never_runs_a_local_smudge_filter_or_uploads_its_plaintext() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = tempfile::tempdir().unwrap();
        let secret = tempfile::NamedTempFile::new().unwrap();
        fs::write(secret.path(), "PRIVATE-ABSENT-FROM-TREE").unwrap();
        let run = |args: &[&str]| {
            git(
                None,
                root.path(),
                None,
                &args.iter().map(OsStr::new).collect::<Vec<_>>(),
            )
            .unwrap()
        };
        run(&["init", "-q"]);
        fs::write(
            root.path().join(".gitattributes"),
            "encrypted filter=decrypt\n",
        )
        .unwrap();
        fs::write(root.path().join("encrypted"), "ciphertext").unwrap();
        fs::write(root.path().join("executable"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(
            root.path().join("executable"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        symlink("encrypted", root.path().join("link")).unwrap();
        run(&["add", "."]);
        run(&[
            "-c",
            "user.name=Build",
            "-c",
            "user.email=build@invalid",
            "commit",
            "-qm",
            "source",
        ]);
        let filter = format!(
            "cat '{}'",
            secret.path().display().to_string().replace('\'', "'\\''")
        );
        run(&["config", "filter.decrypt.smudge", &filter]);
        let source = Source::capture(root.path(), None).unwrap();
        assert_eq!(
            fs::read(source.directory.join("encrypted")).unwrap(),
            b"ciphertext"
        );
        assert_eq!(
            fs::read_link(source.directory.join("link")).unwrap(),
            Path::new("encrypted")
        );
        assert_eq!(
            fs::metadata(source.directory.join("executable"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert!(!source.directory.join(".git").exists());
    }

    #[test]
    fn export_proves_dirty_tracked_files_without_gitdir_or_untracked_secrets() {
        let root = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            git(
                None,
                root.path(),
                None,
                &args.iter().map(OsStr::new).collect::<Vec<_>>(),
            )
            .unwrap()
        };
        run(&["init", "-q"]);
        fs::write(root.path().join(".gitignore"), "secret\n").unwrap();
        fs::write(root.path().join("tracked"), "old").unwrap();
        fs::write(root.path().join("deleted"), "remove").unwrap();
        run(&["add", "."]);
        run(&[
            "-c",
            "user.name=Build",
            "-c",
            "user.email=build@invalid",
            "commit",
            "-qm",
            "source",
        ]);
        fs::write(root.path().join("tracked"), "dirty").unwrap();
        fs::remove_file(root.path().join("deleted")).unwrap();
        fs::write(root.path().join("added"), "new").unwrap();
        run(&["add", "added"]);
        fs::write(root.path().join("secret"), "DO-NOT-TRANSFER").unwrap();
        let before = fs::read(root.path().join(".git/index")).unwrap();
        let source = Source::capture(root.path(), None).unwrap();
        assert_eq!(
            fs::read(source.directory.join("tracked")).unwrap(),
            b"dirty"
        );
        assert_eq!(fs::read(source.directory.join("added")).unwrap(), b"new");
        assert!(!source.directory.join("deleted").exists());
        assert!(!source.directory.join(".git").exists());
        assert!(!source.directory.join("secret").exists());
        assert_eq!(fs::read(root.path().join(".git/index")).unwrap(), before);
        fs::write(root.path().join("unstaged"), "unproven").unwrap();
        assert!(Source::capture(root.path(), None).is_err());
    }
}
