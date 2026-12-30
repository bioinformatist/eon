use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    env, fs,
    fs::{File, OpenOptions},
    io::{self, IsTerminal, Read, Write},
    os::{
        fd::OwnedFd,
        unix::{
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink},
            net::UnixStream,
        },
    },
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const MARKER: &str = "eon-install-v1\n";
const SMOKE_LIMIT: Duration = Duration::from_secs(30);
const SIGNERS_REQUIRED: &str = "provide --signers /ABS/ALLOWED_SIGNERS from an independently trusted release key; a key downloaded with the archive does not establish trust";
const HELP: &str =
    "Usage: eon-install install HTTPS_ARCHIVE --signers ALLOWED_SIGNERS [--prefix DIR] [--dry-run]
       eon-install rollback SHA256 [--prefix DIR] [--dry-run]
       eon-install remove [--prefix DIR] [--dry-run]

Linux x86_64 only. Install/rollback require host GNU coreutils timeout.
Installation also requires curl and OpenSSH ssh-keygen.
The independently trusted signer authorizes eon-release in namespace eon-bundle.
Default prefix: $XDG_DATA_HOME/eon/install or $HOME/.local/share/eon/install.
Add PREFIX/bin to PATH yourself; no shell or desktop configuration is changed.
All version payloads remain in place, including after remove, to preserve live work.";

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

#[derive(Debug)]
struct Failure {
    status: i32,
    error: io::Error,
}
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}
impl std::error::Error for Failure {}

fn failure(status: i32, error: io::Error) -> io::Error {
    if error.get_ref().is_some_and(|error| error.is::<Failure>()) {
        error
    } else {
        io::Error::other(Failure { status, error })
    }
}

fn digest_valid(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn normal(path: &Path) -> bool {
    !path.as_os_str().is_empty() && path.components().all(|c| matches!(c, Component::Normal(_)))
}

fn extract(reader: impl Read, destination: &Path, root: &str) -> io::Result<()> {
    unpack(reader, destination, root).map_err(|error| {
        let reason = match error.kind() {
            io::ErrorKind::StorageFull => "disk full",
            io::ErrorKind::QuotaExceeded => "quota exceeded",
            _ => return error,
        };
        let message = format!("{reason} while unpacking in {}", destination.display());
        failure(1, invalid(message))
    })
}

fn unpack(reader: impl Read, destination: &Path, root: &str) -> io::Result<()> {
    let mut archive = tar::Archive::new(reader);
    let mut paths = HashSet::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let kind = entry.header().entry_type();
        if !normal(&path)
            || !path.starts_with(root)
            || (path == Path::new(root) && !kind.is_dir())
            || path == Path::new(root).join(".eon-source")
            || !paths.insert(path.clone())
            || !(kind.is_file() || kind.is_dir() || kind.is_symlink() || kind.is_hard_link())
        {
            return Err(invalid(format!("unsafe archive entry: {}", path.display())));
        }
        if (kind.is_symlink() || kind.is_hard_link())
            && let Some(link) = entry.link_name()?
        {
            if kind.is_hard_link() {
                if !normal(&link) || !link.starts_with(root) {
                    return Err(invalid("hard link escapes archive root"));
                }
            } else {
                let mut depth = path.components().count() - 2;
                for component in link.components() {
                    match component {
                        Component::Normal(_) => depth += 1,
                        Component::CurDir => (),
                        Component::ParentDir if depth > 0 => depth -= 1,
                        _ => return Err(invalid("symlink escapes archive root")),
                    }
                }
            }
        }
        if !entry.unpack_in(destination)? {
            return Err(invalid("archive entry was not extracted"));
        }
        if kind.is_dir() {
            fs::set_permissions(destination.join(path), fs::Permissions::from_mode(0o700))?;
        }
    }
    // Consume the decoder through EOF so a truncated/compressed trailer cannot be ignored.
    io::copy(&mut archive.into_inner(), &mut io::sink())?;
    if !fs::symlink_metadata(destination.join(root))?.is_dir() {
        return Err(invalid(format!("unsafe archive entry: {root}")));
    }
    let mut links = HashMap::new();
    let mut dirs = vec![PathBuf::from(root)];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(destination.join(&dir))? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                dirs.push(dir.join(entry.file_name()));
            } else if kind.is_symlink() {
                links.insert(dir.join(entry.file_name()), fs::read_link(entry.path())?);
            }
        }
    }
    links
        .keys()
        .try_for_each(|path| resolve(path, root, &links))
}

fn resolve(path: &Path, root: &str, links: &HashMap<PathBuf, PathBuf>) -> io::Result<()> {
    let mut resolved = PathBuf::new();
    let mut pending: Vec<_> = path.components().rev().collect();
    let mut hops = 0;
    while let Some(part) = pending.pop() {
        match part {
            Component::Normal(name) => resolved.push(name),
            Component::CurDir => continue,
            Component::ParentDir if resolved != Path::new(root) => {
                resolved.pop();
                continue;
            }
            _ => return Err(invalid("symlink escapes archive root")),
        }
        if let Some(target) = links.get(&resolved) {
            // Linux follows at most 40 symlinks in one pathname.
            hops += 1;
            if hops > 40 {
                return Err(invalid("too many symlinks in archive link chain"));
            }
            resolved.pop();
            pending.extend(target.components().rev());
        }
    }
    Ok(())
}

fn private_directory(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir()
        || metadata.uid() != fs::metadata("/proc/self")?.uid()
        || metadata.mode() & 0o077 != 0
    {
        return Err(invalid(format!(
            "expected user-owned private directory: {}",
            path.display()
        )));
    }
    Ok(())
}

fn prefix_lock(prefix: &Path, create: bool) -> io::Result<File> {
    let created = match fs::symlink_metadata(prefix) {
        Ok(_) => false,
        Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(prefix)?;
            true
        }
        Err(error) => return Err(error),
    };
    private_directory(prefix)?;
    let marker = prefix.join(".eon-install");
    if created {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&marker)?;
        file.write_all(MARKER.as_bytes())?;
    }
    let owned = match fs::symlink_metadata(&marker) {
        Ok(metadata) => metadata.is_file() && fs::read_to_string(&marker)? == MARKER,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    if !owned {
        return Err(invalid("prefix is not owned by eon-install"));
    }
    let lock = OpenOptions::new().read(true).write(true).open(marker)?;
    lock.try_lock()
        .map_err(|error| failure(12, invalid(format!("prefix is busy: {error}"))))?;
    for name in ["versions", "bin"] {
        let path = prefix.join(name);
        match fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error),
        }
        private_directory(&path)?;
    }
    Ok(lock)
}

fn selected(prefix: &Path) -> io::Result<Option<String>> {
    match fs::read_link(prefix.join("current")) {
        Ok(target) => {
            let parts: Vec<_> = target.components().collect();
            if let [Component::Normal(first), Component::Normal(hash)] = parts.as_slice()
                && *first == "versions"
                && let Some(hash) = hash.to_str()
                && digest_valid(hash)
            {
                return Ok(Some(hash.to_owned()));
            }
            Err(invalid("current is not an installer-owned selector"))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn bin_owned(prefix: &Path) -> io::Result<bool> {
    match fs::read_link(prefix.join("bin/eon")) {
        Ok(target) if target == Path::new("../current/eon") => Ok(true),
        Ok(_) => Err(invalid("preserving unrelated bin/eon symlink")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(invalid("preserving unrelated bin/eon file")),
    }
}

/// The payload's eon links to the launcher in its relinked tree, which finds the tree from
/// its own path.
fn entrypoint(root: &Path) -> io::Result<()> {
    let path = root.join("eon");
    if !fs::symlink_metadata(&path)?.is_symlink()
        || !fs::metadata(&path)
            .is_ok_and(|target| target.is_file() && target.permissions().mode() & 0o111 != 0)
    {
        return Err(invalid(format!(
            "expected packaged entrypoint link: {}",
            path.display()
        )));
    }
    Ok(())
}

fn version(prefix: &Path, hash: &str, reinstall: bool) -> io::Result<PathBuf> {
    if !digest_valid(hash) {
        return Err(invalid("version must be a lowercase SHA-256 digest"));
    }
    let path = prefix.join("versions").join(hash);
    private_directory(&path)?;
    let receipt = path.join(".eon-source");
    if !fs::symlink_metadata(&receipt)?.is_file()
        || !fs::read_to_string(receipt)?
            .strip_prefix(&format!("{MARKER}{hash}\n"))
            .is_some_and(|source| {
                !reinstall
                    || source
                        .strip_suffix('\n')
                        .is_some_and(|url| url.starts_with("https://") && !url.contains('\n'))
            })
    {
        return Err(invalid("version lacks its installer receipt"));
    }
    entrypoint(&path)?;
    Ok(path)
}

fn timeout() -> Command {
    // timeout owns a separate group so a hung wrapper cannot leave its child running.
    let mut command = Command::new("timeout");
    // The update helper owns cancellation of this entire group, including preflight.
    if env::var_os("EON_INSTALLER_FOREGROUND_CHECK").as_deref() == Some(std::ffi::OsStr::new("1")) {
        command.arg("--foreground");
    }
    command
        .arg("--signal=KILL")
        .arg(format!("{}s", SMOKE_LIMIT.as_secs()));
    command
}

fn smoke(root: &Path, expected: Option<&str>) -> io::Result<()> {
    let mut command = timeout();
    let (mut output, writer) = UnixStream::pair().map_err(|error| failure(11, error))?;
    let deadline = Instant::now() + SMOKE_LIMIT;
    let mut child = command
        .arg(root.join("eon"))
        .arg("versions")
        .stdin(Stdio::null())
        .stdout(Stdio::from(OwnedFd::from(writer)))
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| failure(11, error))?;
    // Close the parent's copy of stdout so the reader can see EOF.
    drop(command);
    // A descendant may retain stdout after the checked process exits.
    let line = (|| -> io::Result<Vec<u8>> {
        let mut line = Vec::new();
        while line.len() < 1024 && !line.contains(&b'\n') {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .filter(|remaining| !remaining.is_zero())
                .ok_or_else(|| invalid("packaged eon versions output timed out"))?;
            output.set_read_timeout(Some(remaining))?;
            let mut buffer = [0; 128];
            let limit = buffer.len().min(1024 - line.len());
            let count = output.read(&mut buffer[..limit])?;
            if count == 0 {
                break;
            }
            line.extend_from_slice(&buffer[..count]);
        }
        Ok(line)
    })();
    let status = child.wait().map_err(|error| failure(11, error))?;
    if !status.success() {
        return Err(failure(
            11,
            invalid("packaged eon versions failed or timed out; current unchanged"),
        ));
    }
    let line = line.map_err(|error| failure(11, error))?;
    if !line.contains(&b'\n') {
        return Err(failure(
            11,
            invalid("missing newline in packaged eon versions output (current unchanged)"),
        ));
    }
    if let Some(expected) = expected {
        let text = String::from_utf8_lossy(&line);
        let mut words = text.lines().next().unwrap_or_default().split_whitespace();
        if words.next() != Some("eon") || words.next() != Some(expected) {
            return Err(failure(
                10,
                invalid("packaged eon version differs from the archive URL; current unchanged"),
            ));
        }
    }
    Ok(())
}

// The launcher can print versions even if the programs it would launch are gone.
fn retained_programs(root: &Path) -> io::Result<()> {
    let list = root.join("closure-paths.txt");
    if !fs::symlink_metadata(&list).is_ok_and(|file| file.is_file()) {
        return Err(invalid("expected a regular closure-paths.txt"));
    }
    let paths = fs::read_to_string(list)?;
    let packages = paths.lines().filter_map(|path| {
        let relative = Path::new(path).strip_prefix("/").ok()?;
        normal(relative).then(|| root.join(relative))
    });
    let owner = fs::metadata(root)?.uid();
    let executable = |path: PathBuf| {
        fs::symlink_metadata(path)
            .is_ok_and(|file| file.is_file() && file.uid() == owner && file.mode() & 0o100 != 0)
    };
    let missing = |name: &str| {
        invalid(format!(
            "retained version lacks executable {name}. Use eon-install rollback with the digest of an intact version and the same --prefix"
        ))
    };
    for (program, companion) in [
        ("bin/eon-orbit", "libexec/eon-orbit/eon-orbit-worker"),
        ("bin/eon-venus", "bin/.eon-venus-wrapped"),
    ] {
        let package = packages
            .clone()
            .find(|dir| executable(dir.join(program)))
            .ok_or_else(|| missing(program))?;
        if !executable(package.join(companion)) {
            return Err(missing(companion));
        }
    }
    Ok(())
}

fn select(prefix: &Path, hash: &str, expected: Option<&str>, url: Option<&str>) -> io::Result<()> {
    selected(prefix)?;
    let has_bin = bin_owned(prefix)?;
    let target = version(prefix, hash, url.is_some())?;
    if url.is_some() {
        retained_programs(&target).map_err(|error| failure(11, error))?;
    }
    smoke(&target, expected)?;
    if let Some(url) = url {
        let mut receipt = tempfile::Builder::new()
            .prefix(".eon-source-")
            .tempfile_in(&target)?;
        writeln!(receipt, "{MARKER}{hash}\n{url}")?;
        receipt
            .persist(target.join(".eon-source"))
            .map_err(|e| e.error)?;
    }
    let temporary = tempfile::Builder::new()
        .prefix(".eon-select-")
        .tempdir_in(prefix)?;
    symlink(
        Path::new("versions").join(hash),
        temporary.path().join("current"),
    )?;
    if !has_bin {
        symlink("../current/eon", prefix.join("bin/eon"))?;
    }
    fs::rename(temporary.path().join("current"), prefix.join("current"))
}

fn remove(prefix: &Path) -> io::Result<()> {
    selected(prefix)?;
    match bin_owned(prefix) {
        Ok(true) => fs::remove_file(prefix.join("bin/eon"))?,
        Ok(false) => (),
        Err(error) => eprintln!("eon-install: {error}"),
    }
    if selected(prefix)?.is_some() {
        fs::remove_file(prefix.join("current"))?;
    }
    Ok(())
}

fn download_command(url: &str, destination: &Path, archive: bool, terminal: bool) -> Command {
    // Shared curl HTTPS policy: docs/INSTALLER.md.
    let mut command = Command::new("curl");
    command.args([
        "--disable",
        "--fail",
        "--location",
        if archive && terminal {
            "--progress-bar"
        } else {
            "--silent"
        },
        "--show-error",
        "--globoff",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--tlsv1.2",
        "--connect-timeout",
        "15",
        "--max-redirs",
        "5",
    ]);
    if archive {
        command.args(["--speed-limit", "1024", "--speed-time", "60"]);
    } else {
        command.args(["--max-time", "900"]);
    }
    command
        .arg("--output")
        .arg(destination)
        .arg("--url")
        .arg(url)
        .stdin(Stdio::null());
    command
}

fn download(url: &str, destination: &Path, archive: bool) -> io::Result<()> {
    let status =
        download_command(url, destination, archive, io::stderr().is_terminal()).status()?;
    if status.success() {
        Ok(())
    } else if status.code() == Some(23) {
        let message = format!(
            "curl could not write {}. Check free space and permissions in TMPDIR",
            destination.display()
        );
        Err(failure(13, invalid(message)))
    } else {
        Err(failure(13, invalid(format!("download failed: {url}"))))
    }
}

fn release(url: &str) -> io::Result<(&str, &str, &str, &str)> {
    let (base, filename) = url
        .rsplit_once('/')
        .ok_or_else(|| invalid("expected exact HTTPS archive URL"))?;
    let name = filename.strip_prefix("eon-").unwrap_or("");
    let version = name.strip_suffix("-x86_64-linux.tar.zst").unwrap_or("");
    let address = base.strip_prefix("https://").unwrap_or("");
    if address.is_empty()
        || address.split('/').skip(1).any(|segment| {
            matches!(
                segment.to_ascii_lowercase().as_str(),
                "" | "." | ".." | "%2e" | ".%2e" | "%2e." | "%2e%2e"
            )
        })
        || url.chars().any(|c| c.is_control() || c == '?' || c == '#')
        || !filename
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        || version.is_empty()
    {
        return Err(invalid(
            "expected pinned HTTPS eon-<version>-x86_64-linux.tar.zst URL",
        ));
    } else if let Some((_, tag)) = address.rsplit_once('/')
        && let Some(tag) = tag.strip_prefix('v')
        && let Some(number) = tag.split('-').next()
        && number.split('.').count() == 3
        && number
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        && filename != format!("eon-{number}-x86_64-linux.tar.zst")
    {
        return Err(failure(
            10,
            invalid(format!(
                "release tag v{tag} and archive filename {filename} specify different versions; current unchanged"
            )),
        ));
    }
    let root = filename.strip_suffix(".tar.zst").unwrap();
    Ok((base, filename, root, version))
}

fn checksum(text: &str, filename: &str) -> io::Result<String> {
    let matches: Vec<_> = text
        .lines()
        .filter_map(|line| {
            let (hash, name) = line.split_once("  ")?;
            (name == filename).then_some(hash)
        })
        .collect();
    match matches.as_slice() {
        [hash] if digest_valid(hash) => Ok((*hash).to_owned()),
        _ => Err(invalid(
            "signed checksums must bind exactly one matching archive",
        )),
    }
}

/// Whether an account other than `user` and root controls a file with this owner and mode.
fn exposed(owner: u32, mode: u32, user: u32) -> bool {
    (owner != user && owner != 0) || mode & 0o002 != 0
}

fn open_record(path: &Path) -> Option<(File, fs::Metadata)> {
    // O_NONBLOCK on x86_64 Linux: a FIFO put at the path must be refused, not waited on.
    const NONBLOCK: i32 = 0o4000;
    let mut options = OpenOptions::new();
    let file = options.read(true).custom_flags(NONBLOCK).open(path).ok()?;
    let metadata = file.metadata().ok()?;
    metadata.is_file().then_some((file, metadata))
}

fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Only dry runs can treat a dangling link as a missing path.
fn real(path: &Path, dry_run: bool) -> io::Result<PathBuf> {
    let present = if dry_run { Path::try_exists } else { exists };
    match (present(path)?, path.parent(), path.file_name()) {
        (false, Some(parent), Some(name)) => Ok(real(parent, dry_run)?.join(name)),
        _ => fs::canonicalize(path),
    }
}

/// Resolve parent links up front. Leave a bare final link for the lock to reject.
fn searchable(prefix: &Path, dry_run: bool) -> io::Result<PathBuf> {
    let check = |path: PathBuf| match env::join_paths([&path]) {
        Ok(_) => Ok(path),
        Err(_) => Err(invalid(format!(
            "cannot use {} for installation because colons separate search paths",
            path.display()
        ))),
    };
    let supplied = check(prefix.to_path_buf())?;
    let path = match (prefix.parent(), prefix.file_name()) {
        (Some(parent), Some(name)) => check(real(parent, dry_run)?.join(name))?,
        _ => return Ok(supplied),
    };
    let resolved = check(real(&path, dry_run)?)?;
    let bytes = prefix.as_os_str().as_encoded_bytes();
    if bytes.ends_with(b"/") || bytes.ends_with(b"/.") {
        return Ok(resolved);
    }
    Ok(path)
}

fn install(prefix: &Path, url: &str, signers: &Path, dry_run: bool) -> io::Result<()> {
    let (base, filename, root, expected) = release(url)?;
    let invalid_signers = || {
        failure(
            14,
            invalid(format!(
                "signer record is missing, unreadable or invalid for eon-release ({}); {SIGNERS_REQUIRED}",
                signers.display()
            )),
        )
    };
    if !fs::metadata(signers).is_ok_and(|metadata| metadata.is_file()) {
        return Err(invalid_signers());
    }
    let (mut record, metadata) = open_record(signers).ok_or_else(invalid_signers)?;
    // tempfile applies only the umask to directories, which can leave them open to the group.
    let downloads = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    private_directory(downloads.path()).map_err(|error| {
        let advice = "TMPDIR must be on a disk with owners and permissions, for example /tmp";
        invalid(format!("{error}. {advice}"))
    })?;
    let user = fs::metadata("/proc/self")?.uid();
    if exposed(metadata.uid(), metadata.mode(), user) {
        let message = format!(
            "the signer record {} belongs to another user, or every user can write it. As the user who runs eon-install, delete the file or choose a new path for --signers, write the record from the release key at https://github.com/eonterm/eon#linux-without-nix and run chmod 600 on it",
            signers.display()
        );
        return Err(failure(14, invalid(message)));
    }
    if metadata.mode() & 0o020 != 0 {
        eprintln!(
            "eon-install: warning: the file's group can change {}. Run chmod go-w on it",
            signers.display()
        );
    }
    // ssh-keygen reads only this private copy, so later changes to `signers` have no effect.
    let trusted = downloads.path().join("allowed_signers");
    io::copy(&mut record, &mut File::create(&trusted)?)?;
    let parsed = Command::new("ssh-keygen")
        .args(["-Y", "match-principals", "-I", "eon-release", "-f"])
        .arg(&trusted)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output()
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => invalid("ssh-keygen missing; install OpenSSH 8.9+"),
            _ => invalid(format!("cannot run ssh-keygen: {error}")),
        })?;
    if parsed.stderr.starts_with(b"Unsupported operation for -Y:") {
        return Err(invalid("this ssh-keygen is too old (needs OpenSSH 8.9+)"));
    }
    io::stderr().write_all(&parsed.stderr)?;
    if !parsed.status.success() {
        return Err(invalid_signers());
    }
    let probe = |cmd: &mut Command| {
        cmd.args(["--disable", "--version"])
            .output()
            .is_ok_and(|o| o.status.success())
    };
    if !probe(&mut Command::new("curl")) {
        return Err(invalid("cannot run curl --version"));
    }
    if !dry_run && !probe(timeout().arg("curl")) {
        return Err(invalid("cannot run GNU coreutils timeout"));
    }
    let original = env::var_os("EON_INSTALLER_EXPECTED_SHA256");
    let changed = || failure(15, invalid("target-changed"));
    let lock_prefix = |create| -> io::Result<File> {
        let lock = prefix_lock(prefix, create)?;
        let current = selected(prefix)?;
        if let Some(expected) = original.as_deref()
            && current.as_deref().map(std::ffi::OsStr::new) != Some(expected)
        {
            return Err(changed());
        }
        if !bin_owned(prefix)? && original.is_some() {
            return Err(changed());
        }
        Ok(lock)
    };
    let lock = (!dry_run && exists(prefix)?)
        .then(|| lock_prefix(false))
        .transpose()?;
    if !dry_run && lock.is_none() && original.is_some() {
        return Err(changed());
    }
    for name in ["SHA256SUMS", "SHA256SUMS.sig"] {
        download(
            &format!("{base}/{name}"),
            &downloads.path().join(name),
            false,
        )?;
    }
    let hash = (|| {
        let sums = downloads.path().join("SHA256SUMS");
        let status = Command::new("ssh-keygen")
            .args(["-Y", "verify", "-f"])
            .arg(&trusted)
            .args(["-I", "eon-release", "-n", "eon-bundle", "-s"])
            .arg(downloads.path().join("SHA256SUMS.sig"))
            .stdin(File::open(&sums)?)
            .status()?;
        if !status.success() {
            return Err(invalid("release signature verification failed"));
        }
        checksum(&fs::read_to_string(sums)?, filename)
    })()
    .map_err(|error| failure(10, error))?;
    let target = prefix.join("versions").join(&hash);
    if lock.is_none() || !exists(&target)? {
        let archive = downloads.path().join(filename);
        download(url, &archive, true)?;
        let mut digest = Sha256::new();
        let mut input = File::open(&archive)?;
        let mut buffer = [0; 65536];
        loop {
            let count = input.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            digest.update(&buffer[..count]);
        }
        if digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
            != hash
        {
            return Err(failure(10, invalid("archive SHA-256 mismatch")));
        }
    }
    if dry_run {
        println!(
            "Verified {hash}; would install and select under {}",
            prefix.display()
        );
        return Ok(());
    }
    let _lock = match lock {
        Some(lock) => lock,
        None => lock_prefix(true)?,
    };
    let present = exists(&target)?;
    if !present {
        let staging = tempfile::Builder::new()
            .prefix(".eon-stage-")
            .tempdir_in(prefix)?;
        extract(
            zstd::stream::read::Decoder::new(File::open(downloads.path().join(filename))?)?,
            staging.path(),
            root,
        )
        .map_err(|error| failure(10, error))?;
        let payload = staging.path().join(root);
        entrypoint(&payload)?;
        smoke(&payload, Some(expected))?;
        let mut receipt = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(payload.join(".eon-source"))?;
        writeln!(receipt, "{MARKER}{hash}\n{url}")?;
        fs::rename(payload, &target)?;
    }
    select(prefix, &hash, Some(expected), present.then_some(url))?;
    println!(
        "Selected {hash}\nRun {}/bin/eon; previous payloads are retained.",
        prefix.display()
    );
    Ok(())
}

struct Options {
    command: String,
    value: Option<String>,
    prefix: PathBuf,
    signers: Option<PathBuf>,
    dry_run: bool,
}

fn options(args: impl IntoIterator<Item = std::ffi::OsString>) -> io::Result<Options> {
    let mut prefix = None;
    let mut signers = None;
    let mut dry_run = false;
    let mut positions = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--prefix") if prefix.is_none() => {
                prefix = Some(PathBuf::from(
                    args.next().ok_or_else(|| invalid("missing prefix"))?,
                ))
            }
            Some("--signers") if signers.is_none() => {
                signers = Some(PathBuf::from(
                    args.next().ok_or_else(|| invalid(SIGNERS_REQUIRED))?,
                ))
            }
            Some("--dry-run") if !dry_run => dry_run = true,
            Some(value) if !value.starts_with('-') => positions.push(value.to_owned()),
            _ => return Err(invalid("invalid argument; use --help")),
        }
    }
    if positions
        .first()
        .is_some_and(|command| command == "install")
        && signers.is_none()
    {
        return Err(invalid(SIGNERS_REQUIRED));
    }
    let valid = matches!(positions.as_slice(), [command, _] if command == "install" && signers.is_some())
        || matches!(positions.as_slice(), [command, _] if command == "rollback" && signers.is_none())
        || matches!(positions.as_slice(), [command] if command == "remove" && signers.is_none());
    if !valid {
        return Err(invalid("invalid command; use --help"));
    }
    if signers.as_ref().is_some_and(|path| !path.is_absolute()) {
        return Err(invalid(SIGNERS_REQUIRED));
    }
    if positions[0] == "install" {
        release(&positions[1])?;
    } else if positions[0] == "rollback" && !digest_valid(&positions[1]) {
        return Err(invalid("version must be a lowercase SHA-256 digest"));
    }
    let mut prefix = prefix
        .or_else(|| {
            env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|p| p.join("eon/install"))
        })
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .map(|p| p.join(".local/share/eon/install"))
        })
        .ok_or_else(|| invalid("provide --prefix or an absolute HOME/XDG_DATA_HOME"))?;
    if !prefix.is_absolute()
        || prefix
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(invalid("prefix must be absolute without parent traversal"));
    }
    if positions[0] != "remove" {
        prefix = searchable(&prefix, dry_run)?;
    }
    Ok(Options {
        command: positions.remove(0),
        value: positions.pop(),
        prefix,
        signers,
        dry_run,
    })
}

fn run() -> io::Result<()> {
    let arguments: Vec<_> = env::args_os().skip(1).collect();
    if arguments.is_empty() || arguments == ["--help"] || arguments == ["-h"] {
        println!("{HELP}");
        return Ok(());
    }
    if arguments == ["--version"] {
        println!("eon-install {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Err(invalid("only x86_64 Linux is supported"));
    }
    let options = options(arguments)?;
    if options.command == "install" {
        return install(
            &options.prefix,
            options.value.as_deref().unwrap(),
            options.signers.as_deref().unwrap(),
            options.dry_run,
        );
    }
    if options.dry_run {
        println!(
            "Would {} under {}; all payloads retained",
            options.command,
            options.prefix.display()
        );
        return Ok(());
    }
    let _lock = prefix_lock(&options.prefix, false)?;
    if options.command == "rollback" {
        let hash = options.value.as_deref().unwrap();
        select(&options.prefix, hash, None, None)?;
        println!("Selected {hash}");
    } else {
        remove(&options.prefix)?;
        println!(
            "Removed owned entrypoints; payloads retained under {}",
            options.prefix.join("versions").display()
        );
    }
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("eon-install: {error}");
        std::process::exit(
            error
                .get_ref()
                .and_then(|error| error.downcast_ref::<Failure>())
                .map_or(1, |failure| failure.status),
        );
    }
}

#[cfg(test)]
mod tests;
