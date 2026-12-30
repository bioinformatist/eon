//! Discovery and installer invocation for owned payloads. Metadata never authorizes bytes.
use super::*;
use std::os::unix::fs::MetadataExt;

type Signer = ((u64, u64), u64, (i64, i64), (i64, i64));

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Snapshot {
    prefix: PathBuf,
    root: PathBuf,
    helper: Option<PathBuf>,
    identity: Vec<(u64, u64)>,
    signer: Option<Signer>,
    source: Source,
    build: Build,
}

#[derive(Debug, PartialEq)]
pub(super) struct Release {
    pub(super) version: String,
    pub(super) archive_url: String,
    sha256: String,
}

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn version(value: &str) -> Option<[u64; 3]> {
    let parts: Vec<_> = value.split('.').collect();
    if parts.len() != 3
        || parts.iter().any(|part| {
            part.is_empty()
                || (part.len() > 1 && part.starts_with('0'))
                || !part.bytes().all(|byte| byte.is_ascii_digit())
        })
    {
        return None;
    }
    Some([
        parts[0].parse().ok()?,
        parts[1].parse().ok()?,
        parts[2].parse().ok()?,
    ])
}

fn archive_version(path: &str) -> Option<(&str, &str)> {
    let path = path.strip_prefix("/releases/download/v")?;
    let (tag, file) = path.split_once('/')?;
    let number = if let Some((number, suffix)) = tag.split_once('-') {
        let publishable = |b: u8| b.is_ascii_alphanumeric() || b == b'.';
        if suffix.is_empty() || !suffix.bytes().all(publishable) {
            return None;
        }
        number
    } else {
        tag
    };
    version(number)?;
    (file == format!("eon-{number}-x86_64-linux.tar.zst")).then_some((number, tag))
}

fn private_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| {
        meta.is_dir()
            && meta.uid() == rustix::process::geteuid().as_raw()
            && meta.mode() & 0o077 == 0
    })
}

fn write_problem(prefix: &Path) -> Option<String> {
    let paths = [prefix, &prefix.join("bin"), &prefix.join("versions")];
    paths
        .into_iter()
        .find(|path| rustix::fs::access(*path, rustix::fs::Access::WRITE_OK).is_err())
        .map(|path| format!("Restore write access to {}.", path.display()))
}

/// Takes the update lock at `path`, beside the `what` it serializes; reports why not.
pub(super) fn update_lock(report: &mut Report, path: &Path, what: &str) -> Option<fs::File> {
    let failed = |report: &mut Report, message| report.fail("selection-failed", "resolve", message);
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|error| failed(report, format!("Cannot open {what} update lock: {error}")))
        .ok()?;
    match lock.try_lock() {
        Ok(()) => return Some(lock),
        Err(fs::TryLockError::WouldBlock) => {
            let busy = format!("Another Eon update owns this {what}");
            report.refuse("operation-busy", "resolve", busy);
        }
        Err(fs::TryLockError::Error(error)) => {
            failed(report, format!("Cannot lock {what}: {error}"))
        }
    }
    None
}

fn text(path: &Path) -> Option<String> {
    String::from_utf8(bounded_file(path)?).ok()
}

fn unavailable(report: &mut Report, reason: &'static str, message: impl Into<String>) {
    report.availability = unknown(Some(reason));
    if report.capability.reason == Some("target-unwritable") {
        return;
    }
    report.capability = Capability {
        install: false,
        reason: Some(reason),
        next_step: Some(message.into()),
    };
}

pub(super) fn inspect(
    prefix: Option<&Path>,
    invoked: Build,
    places: &Places,
    now: SystemTime,
) -> Option<Report> {
    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    if let Some(probe) = tests::ON_INSPECT.take() {
        probe();
    }
    let explicit = prefix.is_some();
    let prefix = prefix.map(Path::to_path_buf).or_else(|| {
        places
            .invoked
            .as_ref()?
            .ancestors()
            .find(|path| fs::symlink_metadata(path.join(".eon-install")).is_ok())
            .map(Path::to_path_buf)
    })?;
    let mut report = Report::checking(invoked.clone(), now);
    report.prefix = Some(prefix.clone());
    report.owner = Some(format!("managed prefix {}", prefix.display()));
    if explicit && !prefix.exists() {
        report.fail(
            "unknown-target",
            "resolve",
            format!("{} is not an existing installation", prefix.display()),
        );
        return Some(report);
    }
    unavailable(
        &mut report,
        "provenance-invalid",
        "This prefix lacks a valid installer-owned selector and receipt chain; inspect it manually.",
    );
    if !private_directory(&prefix)
        || !private_directory(&prefix.join("versions"))
        || !private_directory(&prefix.join("bin"))
        || text(&prefix.join(".eon-install")).as_deref() != Some("eon-install-v1\n")
        || fs::read_link(prefix.join("bin/eon")).ok().as_deref()
            != Some(Path::new("../current/eon"))
    {
        return Some(report);
    }
    let selected = fs::read_link(prefix.join("current")).ok();
    let Some(hash) = selected
        .as_deref()
        .and_then(|path| path.to_str())
        .and_then(|path| path.strip_prefix("versions/"))
        .filter(|hash| digest(hash))
    else {
        return Some(report);
    };
    let root = prefix.join("versions").join(hash);
    if !private_directory(&root) {
        return Some(report);
    }
    let Ok(root) = fs::canonicalize(root) else {
        return Some(report);
    };
    let Some(source) = text(&root.join(".eon-source")) else {
        return Some(report);
    };
    let lines: Vec<_> = source.lines().collect();
    let ["eon-install-v1", recorded_hash, url] = lines.as_slice() else {
        return Some(report);
    };
    if *recorded_hash != hash {
        return Some(report);
    }
    let Some((number, tag)) = url.strip_prefix(REPOSITORY).and_then(archive_version) else {
        if url
            .strip_prefix("https://github.com/Yazelix/eon")
            .and_then(archive_version)
            .is_some()
        {
            let message = "Eon moved from Yazelix/eon to eonterm/eon. Reinstall a verified stable release into the same prefix.";
            unavailable(&mut report, "provenance-invalid", message);
        }
        return Some(report);
    };
    if tag != number {
        let message = "This is a prerelease install; eon update covers stable releases only. Reinstall from a stable release or inspect and update manually.";
        unavailable(&mut report, "provenance-invalid", message);
        return Some(report);
    }
    let entry = root.join("eon");
    if !fs::symlink_metadata(&entry).is_ok_and(|meta| meta.is_symlink()) {
        return Some(report);
    }
    let executable = fs::canonicalize(&entry).ok();
    let Some(executable) = executable.filter(|path| {
        path.starts_with(&root)
            && fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.mode() & 0o111 != 0)
    }) else {
        return Some(report);
    };
    let Some(package) = executable
        .parent()
        .and_then(Path::parent)
        .filter(|path| path.starts_with(&root))
    else {
        return Some(report);
    };
    let Some(share) = fs::canonicalize(package.join("share"))
        .ok()
        .filter(|path| path.starts_with(&root))
    else {
        return Some(report);
    };
    let Some(receipt) = bounded_file(&share.join("eon-source-receipt.json"))
        .and_then(|bytes| parse_receipt(&bytes))
        .filter(|receipt| receipt.attribute.is_none())
    else {
        return Some(report);
    };
    let invoked_here = places.invoked.as_deref() == executable.parent();
    if !explicit && !invoked_here {
        unavailable(
            &mut report,
            "install-ambiguous",
            "The running eon is a retained payload, not this prefix's current selection; name --prefix explicitly.",
        );
        return Some(report);
    }
    if invoked_here
        && (invoked.build.as_deref() != Some(&receipt.build)
            || invoked.version.as_deref() != Some(number)
            || invoked.platform.as_deref() != Some(&receipt.platform))
    {
        return Some(report);
    }
    if !explicit
        && !places.launcher.as_deref().is_some_and(|launcher| {
            let bin = prefix.join("bin");
            any_launcher_hop(launcher, |hop| {
                hop.file_name() == Some(OsStr::new("eon"))
                    && hop
                        .parent()
                        .is_some_and(|dir| fs::canonicalize(dir).is_ok_and(|path| path == bin))
            })
        })
    {
        report.owner = Some(format!(
            "cannot confirm launch through {}",
            prefix.join("bin/eon").display()
        ));
        unavailable(
            &mut report,
            "install-ambiguous",
            "Run this prefix's bin/eon or name --prefix explicitly.",
        );
        return Some(report);
    }
    report.install_kind = "eon-install";
    report.launcher = Some(prefix.join("bin/eon"));
    report.proved = true;
    report.installed = Some(Build {
        version: Some(number.into()),
        build: Some(receipt.build),
        revision: receipt.revision.clone(),
        platform: Some(receipt.platform.clone()),
    });
    report.source = Some(Source {
        repository: Some(REPOSITORY.into()),
        policy: "release",
        original_ref: None,
        locked_ref: None,
        attribute: None,
        revision: receipt.revision,
        archive_url: Some((*url).into()),
        archive_sha256: Some(hash.into()),
    });
    if receipt.platform != "x86_64-linux" || !cfg!(all(target_os = "linux", target_arch = "x86_64"))
    {
        unavailable(
            &mut report,
            "unsupported-platform",
            "Direct release discovery supports only x86_64 Linux; use your platform's Nix installation route.",
        );
        return Some(report);
    }
    let helper = places
        .installer
        .as_ref()
        .and_then(|path| fs::canonicalize(path).ok())
        .filter(|path| {
            invoked_here
                && path.starts_with(&root)
                && fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.mode() & 0o111 != 0)
        });
    let Ok(prefix) = fs::canonicalize(&prefix) else {
        return Some(report);
    };
    let mut identities = vec![
        prefix.clone(),
        prefix.join("versions"),
        prefix.join("bin"),
        prefix.join(".eon-install"),
        root.clone(),
    ];
    if let Some(helper) = &helper {
        identities.push(helper.clone());
    }
    let Ok(identity) = identities
        .iter()
        .map(|path| fs::metadata(path).map(|meta| (meta.dev(), meta.ino())))
        .collect::<Result<_, _>>()
    else {
        return Some(report);
    };
    let mut snapshot = Snapshot {
        prefix,
        root,
        helper: helper.clone(),
        identity,
        signer: None,
        source: report.source.clone().unwrap(),
        build: report.installed.clone().unwrap(),
    };
    let prefix = &snapshot.prefix;
    snapshot.signer = places.signers.as_ref().and_then(|path| {
        let outside =
            |path: &Path| fs::canonicalize(path).is_ok_and(|path| !path.starts_with(prefix));
        if !path.ancestors().all(outside) {
            return None;
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
            .ok()?;
        let meta = file.metadata().ok()?;
        let id = (meta.dev(), meta.ino());
        let current = fs::metadata(path).ok()?;
        if !meta.is_file() || meta.len() == 0 || id != (current.dev(), current.ino()) {
            return None;
        }
        let modified = (meta.mtime(), meta.mtime_nsec());
        let changed = (meta.ctime(), meta.ctime_nsec());
        Some((id, meta.len(), modified, changed))
    });
    let signer_ready = snapshot.signer.is_some();
    report.direct = Some(snapshot);
    if helper.is_some() && signer_ready {
        let step = if places.cli_prefix {
            let launcher = if path_launcher() == report.launcher {
                Some("eon")
            } else {
                report.launcher.as_deref().and_then(Path::to_str)
            };
            match (launcher, report.prefix.as_deref().and_then(Path::to_str)) {
                (Some(program), Some(path)) if !path.contains(char::is_control) => format!(
                    "The installed helper verifies signed checksums with your independently trusted signer.\n{} update --install --prefix {}",
                    shell_word(program),
                    shell_word(path)
                ),
                _ => "To install, reuse the original --prefix argument with --install.".into(),
            }
        } else {
            "Run eon update --install for this prefix; the installed helper verifies signed checksums with your independently trusted signer.".into()
        };
        report.availability = unknown(None);
        report.capability = Capability {
            install: true,
            reason: None,
            next_step: Some(step),
        };
    } else if helper.is_some() {
        unavailable(
            &mut report,
            "trust-unconfigured",
            "Provision an independently trusted allowed_signers file outside the managed prefix as docs/INSTALLER.md describes and set updates.allowed_signers to its absolute path. Eon never supplies or fetches a signer.",
        );
    } else {
        unavailable(
            &mut report,
            "installer-unavailable",
            "No bundled installer belongs to this running eon's selected payload; verify and install an official release manually with your independently trusted signer.",
        );
    }
    if report.capability.install
        && let Some(message) = write_problem(&report.direct.as_ref().unwrap().prefix)
    {
        unavailable(&mut report, "target-unwritable", message);
    }
    Some(report)
}

pub(super) fn install(
    request: &Request,
    mut report: Report,
    invoked: Build,
    places: &Places,
    system: &dyn Host,
) -> Report {
    report.operation = Some("install");
    let before = report.direct.clone();
    let lock = lock_for_install(request, &mut report);
    if let (Some(_), Some(before)) = (&lock, &before) {
        transact(request, &mut report, before, &invoked, places, system);
    }
    let interrupted = INTERRUPTED.swap(false, Ordering::Relaxed);
    if let Some(prefix) = report.prefix.clone() {
        let after = inspect(Some(&prefix), invoked, places, SystemTime::now()).unwrap();
        let state = match (&before, &after.direct) {
            (Some(before), Some(after))
                if before.prefix == after.prefix
                    && before.identity.first() == after.identity.first() =>
            {
                if before.root == after.root
                    && before.source == after.source
                    && before.build == after.build
                {
                    "unchanged"
                } else {
                    "changed"
                }
            }
            _ => "unknown",
        };
        report.launcher = after.launcher;
        report.selection = Some(Selection {
            state,
            selected: after.installed,
            source: after.source,
        });
    }
    if report.selection.is_none() {
        report.selection = Some(Selection {
            state: "unknown",
            selected: None,
            source: None,
        });
    }
    if report.error.is_none() && report.outcome != "cancelled" {
        let selected = report.selection.as_ref().unwrap();
        if selected.state == "unknown" || selected.selected.is_none() {
            report.fail(
                "selection-failed",
                "inspect-result",
                "Cannot verify the selected payload after Install".into(),
            );
        } else if report.candidate_release.as_ref().is_none_or(|candidate| {
            selected.source.as_ref().is_none_or(|source| {
                source.archive_url.as_deref() != Some(&candidate.archive_url)
                    || source.archive_sha256.as_deref() != Some(&candidate.sha256)
            })
        }) {
            report.fail("selection-failed", "inspect-result", "The observed selection differs from the requested release; reporting its actual digest".into());
        } else {
            report.outcome = if selected.state == "changed" {
                "installed"
            } else {
                "unchanged"
            };
        }
    }
    if interrupted {
        let stage = report
            .error
            .as_ref()
            .map_or("fetch-build", |error| error.stage);
        report.fail(
            "interrupted",
            stage,
            "Install interrupted; reporting the actual selection, cancellation does not roll back"
                .into(),
        );
    }
    report
}

fn lock_for_install(request: &Request, report: &mut Report) -> Option<fs::File> {
    if report.error.is_some() {
        return None;
    }
    if request.prefix.is_none() && (request.json || request.yes || !std::io::stdin().is_terminal())
    {
        report.refuse(
            "install-ambiguous",
            "confirm",
            "--yes and noninteractive Install require an explicit or configured prefix".into(),
        );
        return None;
    }
    if let Some(reason) = report.capability.reason {
        report.refuse(
            reason,
            "resolve",
            report
                .capability
                .next_step
                .clone()
                .unwrap_or_else(|| reason.into()),
        );
        return None;
    }
    let prefix = &report.direct.as_ref().unwrap().prefix;
    if let Some(message) = write_problem(prefix) {
        report.refuse("target-unwritable", "resolve", message);
        return None;
    }
    let path = prefix.join(".eon-update.lock");
    update_lock(report, &path, "prefix")
}

fn transact(
    request: &Request,
    report: &mut Report,
    before: &Snapshot,
    invoked: &Build,
    places: &Places,
    system: &dyn Host,
) {
    // Metadata discovers the pinned URL; only the installed helper verifies its bytes.
    refresh(report, system);
    if report.error.is_some() {
        return;
    }
    if let Some(reason) = report.capability.reason {
        report.refuse(
            reason,
            "check",
            report
                .capability
                .next_step
                .clone()
                .unwrap_or_else(|| reason.into()),
        );
        return;
    }
    let candidate = report.candidate_release.as_ref().unwrap();
    let displayed = show_consent(format_args!(
        "eon update: install under {} from {} using signer {}\n",
        before.prefix.display(),
        candidate.archive_url,
        places.signers.as_ref().unwrap().display()
    ));
    let already_current = report.availability.state == "current";
    let needs_consent = !already_current || request.json || !std::io::stdin().is_terminal();
    if needs_consent && !consent(request, report, displayed) {
        return;
    }
    let after = inspect(
        report.prefix.as_deref(),
        invoked.clone(),
        places,
        SystemTime::now(),
    )
    .filter(|after| after.capability.install)
    .and_then(|after| after.direct);
    if needs_consent && INTERRUPTED.load(Ordering::Relaxed) {
        report.fail("interrupted", "confirm", "Install interrupted".into());
        return;
    }
    let target_changed = |report: &mut Report| {
        report.capability.next_step =
            Some("Inspect the installation and signer file before retrying.".into());
        report.refuse(
            "target-changed",
            "select",
            "The installation or signer file changed, or installation is no longer allowed.".into(),
        );
    };
    if after.as_ref() != Some(before) {
        target_changed(report);
        return;
    }
    if already_current {
        return;
    }
    let _ = writeln!(
        stderr(),
        "eon update: downloading, verifying and selecting with the installed helper; Ctrl+C cancels"
    );
    let mut command = Command::new(before.helper.as_ref().unwrap());
    command
        .env("EON_INSTALLER_FOREGROUND_CHECK", "1")
        .env(
            "EON_INSTALLER_EXPECTED_SHA256",
            before.source.archive_sha256.as_ref().unwrap(),
        )
        .arg("install")
        .arg(&report.candidate_release.as_ref().unwrap().archive_url)
        .arg("--signers")
        .arg(places.signers.as_ref().unwrap())
        .arg("--prefix")
        .arg(&before.prefix)
        .stdin(Stdio::null())
        .stdout(Stdio::from(std::io::stderr()))
        .stderr(Stdio::inherit());
    let result = spawn(&mut command).and_then(|child| Ok(collect(child, None, 0)?.status));
    match result {
        Ok(status) if status.success() => (),
        Ok(status) => match status.code() {
            Some(10) => report.fail(
                "verification-failed",
                "verify",
                "Installer signature, archive or URL/version verification failed; see diagnostics"
                    .into(),
            ),
            Some(11) => report.fail(
                "preflight-failed",
                "verify",
                "Packaged eon preflight failed; see diagnostics".into(),
            ),
            Some(12) => report.refuse(
                "operation-busy",
                "select",
                "The installer prefix is busy; retry after its owner exits".into(),
            ),
            Some(13) => report.fail(
                "remote-unavailable",
                "fetch-build",
                "Installer download failed; see diagnostics".into(),
            ),
            Some(14) => report.refuse(
                "trust-unconfigured",
                "verify",
                "The allowed_signers file is missing, unreadable, invalid, writable by every user or owned by another user. Write the record from docs/INSTALLER.md to a new file, set updates.allowed_signers to its absolute path, and see installer diagnostics".into(),
            ),
            Some(15) => target_changed(report),
            _ => report.fail(
                "selection-failed",
                "select",
                format!("Installer exited {status}; see diagnostics"),
            ),
        },
        Err(error) => {
            let (code, message) = error.trouble(["selection-failed"; 3], "eon-install");
            report.fail(code, "fetch-build", message);
        }
    }
}

fn metadata(message: &str) -> Trouble {
    ("metadata-invalid", message.into())
}

fn releases(
    host: &dyn Host,
    started: Instant,
    budget: Duration,
) -> Result<Option<Release>, Trouble> {
    let deadline = started + budget;
    let timeout = || {
        (
            "offline",
            format!(
                "Release discovery exceeded its total {}-second deadline",
                budget.as_secs_f64()
            ),
        )
    };
    let mut latest = None;
    let mut seen = std::collections::HashSet::new();
    // Fixed network safety budget; reaching it cannot establish currentness.
    for page in 1..=10 {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|limit| !limit.is_zero())
            .ok_or_else(timeout)?;
        let body = response(host.get(
            &format!("{API}/releases?per_page=100&page={page}"),
            "application/vnd.github+json",
            remaining,
        )?)?
        .ok_or_else(|| metadata("GitHub returned no release listing"))?;
        if Instant::now() >= deadline {
            return Err(timeout());
        }
        let value: Value = serde_json::from_slice(&body)
            .map_err(|_| metadata("GitHub returned malformed release JSON"))?;
        let entries = value
            .as_array()
            .ok_or_else(|| metadata("GitHub returned no release list"))?;
        if entries.len() > 100 {
            return Err(metadata("GitHub exceeded the release page size"));
        }
        for entry in entries {
            let draft = entry["draft"]
                .as_bool()
                .ok_or_else(|| metadata("Release lacks draft status"))?;
            let prerelease = entry["prerelease"]
                .as_bool()
                .ok_or_else(|| metadata("Release lacks prerelease status"))?;
            if draft || prerelease {
                continue;
            }
            let tag = entry["tag_name"]
                .as_str()
                .ok_or_else(|| metadata("Release lacks a tag"))?;
            let Some(number) = tag.strip_prefix('v') else {
                continue;
            };
            let Some(rank) = version(number) else {
                continue;
            };
            if entry["published_at"].as_str().is_none_or(str::is_empty) {
                return Err(metadata("Release lacks publication status"));
            }
            if !seen.insert(rank) {
                return Err(metadata("Duplicate numbered release"));
            }
            if matches!(&latest, Some((previous, _)) if previous > &rank) {
                continue;
            }
            let result = match linux_assets(number, &entry["assets"]) {
                Ok(LinuxAssets::MissingArchive) => continue,
                Ok(LinuxAssets::Incomplete) => Ok(None),
                Ok(LinuxAssets::Ready(release)) => Ok(Some(release)),
                Err(error) => Err(error),
            };
            latest = Some((rank, result));
        }
        if entries.len() < 100 {
            break;
        }
        if page == 10 {
            return Err(metadata("Release discovery exceeded its page budget"));
        }
    }
    if Instant::now() >= deadline {
        return Err(timeout());
    }
    latest.map_or(Ok(None), |(_, result)| result)
}

enum LinuxAssets {
    MissingArchive,
    Incomplete,
    Ready(Release),
}

fn linux_assets(number: &str, assets: &Value) -> Result<LinuxAssets, Trouble> {
    let assets = assets
        .as_array()
        .ok_or_else(|| metadata("Release lacks assets"))?;
    let archive = format!("eon-{number}-x86_64-linux.tar.zst");
    let required = [archive.as_str(), "SHA256SUMS", "SHA256SUMS.sig"];
    let mut seen = std::collections::HashSet::new();
    let mut hash = None;
    for asset in assets {
        let name = asset["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| metadata("Release asset lacks a name"))?;
        if !required.contains(&name) {
            continue;
        }
        if !seen.insert(name) {
            return Err(metadata("Release has duplicate assets"));
        }
        let url = format!("{REPOSITORY}/releases/download/v{number}/{name}");
        if asset["browser_download_url"].as_str() != Some(&url) {
            return Err(metadata(
                "Release asset URL does not match its official numbered release",
            ));
        }
        if asset["state"] != "uploaded" || asset["size"].as_u64().is_none_or(|size| size == 0) {
            return Ok(LinuxAssets::Incomplete);
        }
        if name == archive {
            hash = Some(
                asset["digest"]
                    .as_str()
                    .and_then(|digest| digest.strip_prefix("sha256:"))
                    .filter(|value| digest(value))
                    .ok_or_else(|| metadata("Release archive lacks SHA-256 metadata"))?
                    .to_owned(),
            );
        }
    }
    match hash {
        None => Ok(LinuxAssets::MissingArchive),
        Some(_) if seen.len() != required.len() => Ok(LinuxAssets::Incomplete),
        Some(sha256) => Ok(LinuxAssets::Ready(Release {
            archive_url: format!("{REPOSITORY}/releases/download/v{number}/{archive}"),
            version: number.into(),
            sha256,
        })),
    }
}

pub(super) fn check_remote(mut report: Report, host: &dyn Host) -> Report {
    refresh(&mut report, host);
    report
}

fn refresh(report: &mut Report, host: &dyn Host) {
    if !report.proved || report.capability.reason == Some("unsupported-platform") {
        return;
    }
    match releases(host, Instant::now(), NETWORK_DEADLINE) {
        Err((reason, message)) => {
            report.availability = unknown(Some(reason));
            if report.capability.install {
                report.capability = undecided(Some("Check again once GitHub answers.".into()));
            }
            report.fail("remote-unavailable", "check", message);
        }
        Ok(None) => unavailable(
            report,
            "release-unavailable",
            "No published numbered Linux release with its archive, signed-checksum companions and digest metadata is available; check again later.",
        ),
        Ok(Some(candidate)) => {
            let installed = report
                .installed
                .as_ref()
                .unwrap()
                .version
                .as_deref()
                .unwrap();
            let source = report.source.as_ref().unwrap();
            let ordering = version(&candidate.version)
                .unwrap()
                .cmp(&version(installed).unwrap());
            match ordering {
                std::cmp::Ordering::Greater => {
                    report.availability = Availability {
                        state: "available",
                        candidate: None,
                        reason: None,
                    }
                }
                std::cmp::Ordering::Less => unavailable(
                    report,
                    "no-newer-release",
                    "The official release is older than this installation; no downgrade is offered.",
                ),
                std::cmp::Ordering::Equal
                    if source.archive_url.as_deref() == Some(&candidate.archive_url)
                        && source.archive_sha256.as_deref() == Some(&candidate.sha256) =>
                {
                    report.outcome = "unchanged";
                    report.availability = Availability {
                        state: "current",
                        candidate: None,
                        reason: None,
                    };
                }
                _ => unavailable(
                    report,
                    "source-unverified",
                    "The same release version names different archive bytes; verify the source manually.",
                ),
            }
            report.candidate_release = Some(candidate);
        }
    }
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
pub(super) mod tests {
    use super::super::tests::{BUILD, Fake, Tree, at, invoked};
    use super::*;
    use std::{
        os::unix::fs::{PermissionsExt, symlink},
        thread,
    };

    const HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    thread_local! {
        pub(super) static ON_INSPECT: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
    }

    fn install_fixture(tree: &Tree) -> (PathBuf, Places) {
        let (prefix, mut places) = payload(tree);
        let helper = prefix.join("current/nix/store/product/bin/eon-install");
        fs::write(&helper, "#!/bin/sh\n: > \"$0.called\"\nexit 99\n").unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
        places.installer = Some(helper);
        let signer = tree.0.join("signers");
        fs::write(&signer, "fixture signer").unwrap();
        places.signers = Some(signer);
        (prefix, places)
    }

    fn run_install(
        prefix: &Path,
        places: &Places,
        curl: Option<PathBuf>,
        probe: impl FnOnce() + 'static,
    ) -> Report {
        struct Clear;
        impl Drop for Clear {
            fn drop(&mut self) {
                ON_INSPECT.set(None);
            }
        }
        let request = Request {
            prefix: Some(prefix.to_owned()),
            json: true,
            yes: true,
            operation: Some("install"),
            selection: Ok(None),
        };
        let system = System {
            version: "fixture",
            curl,
        };
        let local = inspect(Some(prefix), invoked(), places, at(0)).unwrap();
        assert!(local.capability.install);
        let _clear = Clear;
        ON_INSPECT.set(Some(Box::new(probe)));
        install(&request, local, invoked(), places, &system)
    }

    #[test]
    fn interrupt_after_direct_consent_still_names_confirm() {
        let tree = Tree::new();
        let (prefix, places) = install_fixture(&tree);
        let curl = tree.0.join("curl");
        let body = json!([release("0.1.22", &"b".repeat(64))]);
        fs::write(&curl, format!("#!/bin/sh\nprintf '%s\\n200' '{body}'\n")).unwrap();
        fs::set_permissions(&curl, fs::Permissions::from_mode(0o755)).unwrap();
        let report = {
            let _signals = super::super::tests::SIGNAL_TEST.lock().unwrap();
            run_install(&prefix, &places, Some(curl), || {
                INTERRUPTED.store(true, Ordering::Relaxed);
            })
        };
        assert_eq!(report.status(), 130, "{report:?}");
        assert_eq!(report.json()["error"]["stage"], "confirm");
        let signer = places.signers.clone().unwrap();
        let _signals = super::super::tests::SIGNAL_TEST.lock().unwrap();
        let stopped = run_install(&prefix, &places, Some(tree.0.join("curl")), move || {
            fs::write(signer, "replacement").unwrap();
            INTERRUPTED.store(true, Ordering::Relaxed);
        });
        assert_eq!(stopped.status(), 130);
        assert_eq!(stopped.json()["error"]["stage"], "confirm");
        assert!(!places.installer.unwrap().with_extension("called").exists());
    }

    #[test]
    fn direct_update_stays_busy_through_failed_install_readback() {
        let signals = super::super::tests::SIGNAL_TEST.lock().unwrap();
        let tree = Tree::new();
        let (prefix, places) = install_fixture(&tree);
        let (ready, reading) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        let timeout = Duration::from_secs(10);
        let update = || run_install(&prefix, &places, None, || {});
        let (first, second) = thread::scope(|scope| {
            let first = scope.spawn(|| {
                run_install(&prefix, &places, None, move || {
                    ready.send(()).unwrap();
                    resumed.recv_timeout(timeout).unwrap();
                })
            });
            reading.recv_timeout(timeout).unwrap();
            let second = update();
            resume.send(()).unwrap();
            (first.join().unwrap(), second)
        });
        drop(signals);
        assert_eq!(first.json()["error"]["code"], "remote-unavailable");
        assert_eq!(first.json()["selection"]["state"], "unchanged");
        assert_eq!(second.status(), 4, "{second:?}");
        assert_eq!(second.json()["error"]["code"], "operation-busy");
        assert_eq!(update().json()["error"]["code"], "remote-unavailable");
    }

    #[test]
    fn human_install_reports_the_actual_archive_after_interruption() {
        let tree = Tree::new();
        let (prefix, places) = payload(&tree);
        let mut report = inspect(Some(&prefix), invoked(), &places, at(0)).unwrap();
        report.operation = Some("install");
        report.fail(
            "interrupted",
            "select",
            "interrupted after selection".into(),
        );
        let mut source = report.source.clone().unwrap();
        source.archive_url = Some(format!(
            "{REPOSITORY}/releases/download/v0.1.22/eon-0.1.22-x86_64-linux.tar.zst"
        ));
        source.archive_sha256 = Some("b".repeat(64));
        let mut selected = report.installed.clone().unwrap();
        selected.version = Some("0.1.22".into());
        selected.build = Some("g1-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into());
        report.selection = Some(Selection {
            state: "changed",
            selected: Some(selected),
            source: Some(source.clone()),
        });
        let human = report.human();
        assert!(
            human.contains(&format!("Selected source: {}", source.archive_url.unwrap())),
            "{human}"
        );
        assert!(
            human.contains(&format!("Selected archive SHA-256: {}", "b".repeat(64))),
            "{human}"
        );
    }

    fn payload(tree: &Tree) -> (PathBuf, Places) {
        let prefix = tree.0.join("install with ' spaces");
        let root = prefix.join("versions").join(HASH);
        let package = root.join("nix/store/product");
        fs::create_dir_all(package.join("bin")).unwrap();
        fs::create_dir_all(package.join("share")).unwrap();
        fs::create_dir(prefix.join("bin")).unwrap();
        for dir in [
            &prefix,
            &prefix.join("versions"),
            &prefix.join("bin"),
            &root,
        ] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(prefix.join(".eon-install"), "eon-install-v1\n").unwrap();
        fs::write(package.join("bin/eon"), "").unwrap();
        fs::set_permissions(package.join("bin/eon"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            package.join(RECEIPT),
            json!({"schema_version":1,"repository":REPOSITORY,
            "revision":"1".repeat(40),"build":BUILD,"platform":"x86_64-linux","attribute":null})
            .to_string(),
        )
        .unwrap();
        symlink("nix/store/product/bin/eon", root.join("eon")).unwrap();
        symlink(format!("versions/{HASH}"), prefix.join("current")).unwrap();
        symlink("../current/eon", prefix.join("bin/eon")).unwrap();
        fs::write(root.join(".eon-source"), format!("eon-install-v1\n{HASH}\n{REPOSITORY}/releases/download/v0.1.21/eon-0.1.21-x86_64-linux.tar.zst\n")).unwrap();
        let places = tree.places(&prefix.join("bin/eon"));
        (prefix, places)
    }

    fn release(version: &str, hash: &str) -> Value {
        let mut assets: Vec<_> = [
            format!("eon-{version}-x86_64-linux.tar.zst"),
            "SHA256SUMS".into(),
            "SHA256SUMS.sig".into(),
        ]
        .iter()
        .map(|name| {
            json!({"name":name,"state":"uploaded","size":123,
                "browser_download_url":format!("{REPOSITORY}/releases/download/v{version}/{name}")})
        })
        .collect();
        assets[0]["digest"] = format!("sha256:{hash}").into();
        json!({"tag_name":format!("v{version}"),"draft":false,"prerelease":false,
            "published_at":"2026-11-08T12:00:00Z","assets":assets})
    }

    fn remote_report(prefix: &Path, places: &Places, body: Value) -> Report {
        let fake = Fake {
            responses: vec![("releases?", Ok((200, body.to_string().into_bytes())))],
            ..Fake::default()
        };
        check_remote(
            inspect(Some(prefix), invoked(), places, UNIX_EPOCH).unwrap(),
            &fake,
        )
    }

    #[test]
    fn direct_remote_failure_withdraws_the_install_offer() {
        let tree = Tree::new();
        let (prefix, mut places) = payload(&tree);
        let helper = prefix.join("current/nix/store/product/bin/eon-install");
        fs::write(&helper, "").unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
        places.installer = Some(helper);
        let signer = tree.0.join("signers");
        fs::write(&signer, "fixture signer").unwrap();
        places.signers = Some(signer);
        for (response, reason) in [
            (Err(("offline", "Could not resolve host".into())), "offline"),
            (Ok((403, vec![])), "rate-limited"),
            (Ok((429, vec![])), "rate-limited"),
        ] {
            let fake = Fake {
                responses: vec![("releases?", response)],
                ..Fake::default()
            };
            let local = inspect(Some(&prefix), invoked(), &places, at(0)).unwrap();
            assert!(local.capability.install);
            let report = check_remote(local, &fake);
            let json = report.json();
            assert_eq!(report.status(), 1);
            assert_eq!(json["error"]["code"], "remote-unavailable");
            assert_eq!(json["error"]["stage"], "check");
            assert_eq!(
                json["availability"],
                json!({"state":"unknown","candidate":null,"reason":reason})
            );
            assert_eq!(json["capability"]["install"], false);
            assert!(json["capability"]["reason"].is_null());
            assert!(!json.to_string().contains("update --install"));
            assert!(!report.human().contains("Eon may update"));
        }
    }

    #[test]
    fn check_names_each_unwritable_directory() {
        if rustix::process::geteuid().as_raw() == 0 {
            eprintln!("Skipping write permission checks because root can bypass mode 0500");
            return;
        }
        let tree = Tree::new();
        let (prefix, mut places) = payload(&tree);
        let helper = prefix.join("current/nix/store/product/bin/eon-install");
        fs::write(&helper, "").unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
        places.installer = Some(helper);
        let signer = tree.0.join("signers");
        fs::write(&signer, "fixture signer").unwrap();
        places.signers = Some(signer);
        for path in [&prefix, &prefix.join("bin"), &prefix.join("versions")] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o500)).unwrap();
            let report = remote_report(&prefix, &places, json!([]));
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(report.availability.reason, Some("release-unavailable"));
            let capability = report.capability;
            assert!(!capability.install, "{path:?}");
            assert_eq!(capability.reason, Some("target-unwritable"));
            let step = capability.next_step.unwrap();
            assert!(step.contains(path.to_str().unwrap()));
        }
    }

    #[test]
    fn only_an_absent_linux_archive_allows_an_earlier_release() {
        let tree = Tree::new();
        let (prefix, places) = payload(&tree);
        let check = |latest: &Value, earlier| {
            remote_report(&prefix, &places, json!([latest, release(earlier, HASH)]))
        };
        let mut latest = release("0.1.23", HASH);
        latest["assets"].as_array_mut().unwrap().remove(0);
        let report = check(&latest, "0.1.22");
        assert_eq!(report.availability.state, "available");
        assert_eq!(report.candidate_release.unwrap().version, "0.1.22");
        let older = check(&latest, "0.1.20");
        assert_eq!(older.availability.reason, Some("no-newer-release"));
        assert!(!older.capability.install);
        for fault in ["duplicate", "url", "pending", "size"] {
            let mut broken = latest.clone();
            let assets = broken["assets"].as_array_mut().unwrap();
            match fault {
                "duplicate" => assets.push(assets[0].clone()),
                "url" => assets[1]["browser_download_url"] = Value::Null,
                "pending" => assets[0]["state"] = "new".into(),
                _ => assets[1]["size"] = 0.into(),
            }
            let report = check(&broken, "0.1.22");
            assert!(report.candidate_release.is_none(), "{fault}");
            let reason = match fault {
                "duplicate" | "url" => "metadata-invalid",
                _ => "release-unavailable",
            };
            assert_eq!(report.availability.reason, Some(reason), "{fault}");
        }
        latest["assets"][0]["name"] = Value::Null;
        assert_eq!(check(&latest, "0.1.22").status(), 1);
        let mut unsigned = release("0.1.23", HASH);
        unsigned["assets"].as_array_mut().unwrap().pop();
        assert!(check(&unsigned, "0.1.22").candidate_release.is_none());
        assert_eq!(check(&release("0.1.23", "bad"), "0.1.22").status(), 1);
    }

    #[test]
    fn validates_one_owned_chain_and_keeps_trust_separate_from_discovery() {
        let tree = Tree::new();
        let (prefix, places) = payload(&tree);
        let before = fs::read_link(prefix.join("current")).unwrap();
        let report = remote_report(&prefix, &places, json!([release("0.1.22", HASH)]));
        assert_eq!(report.status(), 0);
        assert_eq!(report.json()["target"], json!({"prefix":prefix}));
        assert_eq!(report.json()["source"]["archive_sha256"], HASH);
        assert_eq!(
            report.json()["availability"]["candidate"]["version"],
            "0.1.22"
        );
        assert_eq!(report.availability.state, "available");
        assert_eq!(report.capability.reason, Some("installer-unavailable"));
        assert_eq!(before, fs::read_link(prefix.join("current")).unwrap());
        assert!(inspect(None, invoked(), &places, at(0)).is_some());
        let report = remote_report(&prefix, &places, json!([release("0.1.21", HASH)]));
        assert_eq!(
            (report.outcome, report.availability.state),
            ("unchanged", "current")
        );
        let report = remote_report(
            &prefix,
            &places,
            json!([release("0.1.21", &"b".repeat(64))]),
        );
        assert_eq!(report.availability.reason, Some("source-unverified"));
        let report = remote_report(&prefix, &places, json!([release("0.1.20", HASH)]));
        assert_eq!(report.availability.reason, Some("no-newer-release"));
    }

    #[test]
    fn inherited_installers_and_retained_payloads_do_not_own_the_selection() {
        let tree = Tree::new();
        let (prefix, mut places) = payload(&tree);
        let helper = prefix.join("current/nix/store/product/bin/eon-install");
        fs::write(&helper, "").unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
        places.installer = Some(helper);
        assert_eq!(
            inspect(None, invoked(), &places, at(0))
                .unwrap()
                .capability
                .reason,
            Some("trust-unconfigured")
        );
        let foreign = tree.0.join("foreign/eon");
        fs::create_dir_all(foreign.parent().unwrap()).unwrap();
        fs::write(&foreign, "").unwrap();
        places.invoked = Some(foreign.parent().unwrap().to_path_buf());
        assert!(inspect(None, invoked(), &places, at(0)).is_none());
        assert_eq!(
            inspect(Some(&prefix), invoked(), &places, at(0))
                .unwrap()
                .capability
                .reason,
            Some("installer-unavailable")
        );
        places.invoked = Some(prefix.join("versions/retained/bin"));
        let report = inspect(None, invoked(), &places, at(0)).unwrap();
        assert_eq!(report.capability.reason, Some("install-ambiguous"));
        assert!(report.source.is_none());
    }

    #[test]
    fn signers_must_be_nonempty_files_outside_the_managed_prefix() {
        let tree = Tree::new();
        let (prefix, mut places) = payload(&tree);
        let helper = prefix.join("current/nix/store/product/bin/eon-install");
        fs::write(&helper, "").unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
        places.installer = Some(helper);
        let empty = tree.0.join("empty-signers");
        fs::write(&empty, "").unwrap();
        let inside = prefix.join("signers");
        fs::write(&inside, "fixture independently provisioned signer").unwrap();
        let outside = tree.0.join("signers");
        fs::write(&outside, "fixture independently provisioned signer").unwrap();
        let outside_link = tree.0.join("link-into-prefix");
        symlink(&inside, &outside_link).unwrap();
        let inside_link = prefix.join("link-outside");
        symlink(&outside, &inside_link).unwrap();
        let through_prefix = prefix.join("directory-outside");
        symlink(&tree.0, &through_prefix).unwrap();
        for path in [
            tree.0.join("missing-signers"),
            empty,
            inside,
            outside_link,
            inside_link,
            through_prefix.join("signers"),
        ] {
            places.signers = Some(path.clone());
            let report = inspect(Some(&prefix), invoked(), &places, at(0)).unwrap();
            assert_eq!(
                report.capability.reason,
                Some("trust-unconfigured"),
                "{}",
                path.display()
            );
            assert!(!report.capability.install);
        }
        places.signers = Some(outside);
        assert!(
            inspect(Some(&prefix), invoked(), &places, at(0))
                .unwrap()
                .capability
                .install
        );
    }

    #[test]
    fn pagination_must_finish_and_versions_have_numeric_order() {
        assert!(version("0.01.1").is_none());
        assert!(version("0.1.2-rc.1").is_none());
        assert!(version("0.1.18446744073709551616").is_none());
        assert!(version("0.1.9") < version("0.1.22"));
        let mut draft = release("1.0.0", HASH);
        draft["draft"] = true.into();
        let page = serde_json::to_vec(&vec![draft; 100]).unwrap();
        let fake = Fake {
            responses: vec![
                ("releases?per_page=100&page=1", Ok((200, page.clone()))),
                (
                    "releases?per_page=100&page=2",
                    Ok((
                        200,
                        serde_json::to_vec(&json!([release("0.1.22", HASH)])).unwrap(),
                    )),
                ),
            ],
            ..Fake::default()
        };
        assert_eq!(
            releases(&fake, Instant::now(), NETWORK_DEADLINE)
                .unwrap()
                .unwrap()
                .version,
            "0.1.22"
        );
        assert_eq!(fake.requests.borrow().len(), 2);
        assert!(fake.limits.borrow()[1] < fake.limits.borrow()[0]);
        let mut first_page: Value = serde_json::from_slice(&page).unwrap();
        first_page[99] = release("0.1.22", HASH);
        let broken = Fake {
            responses: vec![
                (
                    "releases?per_page=100&page=1",
                    Ok((200, serde_json::to_vec(&first_page).unwrap())),
                ),
                ("releases?per_page=100&page=2", Ok((404, vec![]))),
            ],
            ..Fake::default()
        };
        let tree = Tree::new();
        let (prefix, places) = payload(&tree);
        let report = check_remote(
            inspect(Some(&prefix), invoked(), &places, at(0)).unwrap(),
            &broken,
        );
        assert_eq!(report.status(), 1);
        assert_eq!(report.availability.state, "unknown");
        assert_eq!(report.error.unwrap().code, "remote-unavailable");
        let expired = Fake::default();
        let (reason, message) = releases(
            &expired,
            Instant::now() - Duration::from_millis(500),
            Duration::from_millis(500),
        )
        .unwrap_err();
        assert_eq!(reason, "offline");
        assert!(message.contains("total 0.5-second deadline"), "{message}");
        assert!(expired.requests.borrow().is_empty());
        let fake = Fake {
            responses: vec![("releases?", Ok((200, page)))],
            ..Fake::default()
        };
        assert_eq!(
            releases(&fake, Instant::now(), NETWORK_DEADLINE)
                .unwrap_err()
                .0,
            "metadata-invalid"
        );
        assert_eq!(fake.requests.borrow().len(), 10);
    }

    #[test]
    fn receipt_reads_refuse_links_and_fifos_without_waiting() {
        let tree = Tree::new();
        let (prefix, places) = payload(&tree);
        let file = prefix.join("current/nix/store/product").join(RECEIPT);
        let foreign = tree.0.join("foreign-receipt");
        fs::rename(&file, &foreign).unwrap();
        symlink(&foreign, &file).unwrap();
        assert_eq!(
            inspect(Some(&prefix), invoked(), &places, at(0))
                .unwrap()
                .capability
                .reason,
            Some("provenance-invalid")
        );
        fs::remove_file(&file).unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &file,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
            0,
        )
        .unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        thread::spawn(move || sender.send(bounded_file(&file)).unwrap());
        assert_eq!(
            receiver
                .recv_timeout(Duration::from_secs(1))
                .expect("receipt read blocked on FIFO"),
            None
        );
    }

    #[test]
    fn every_required_asset_and_publication_state_is_needed() {
        let tree = Tree::new();
        let (prefix, places) = payload(&tree);
        for missing in 0..3 {
            let mut value = release("0.1.22", HASH);
            value["assets"].as_array_mut().unwrap().remove(missing);
            let report = remote_report(&prefix, &places, json!([value]));
            assert_eq!(report.status(), 0);
            assert_eq!(report.availability.state, "unknown");
            assert_eq!(report.availability.reason, Some("release-unavailable"));
            assert!(report.candidate_release.is_none());
        }
        let mut value = release("0.1.22", HASH);
        value["assets"][0]["state"] = "new".into();
        let report = remote_report(&prefix, &places, json!([value]));
        assert_eq!(report.availability.state, "unknown");
        assert_eq!(report.availability.reason, Some("release-unavailable"));
        assert!(report.candidate_release.is_none());
        let mut value = release("0.1.22", HASH);
        value.as_object_mut().unwrap().remove("published_at");
        let report = remote_report(&prefix, &places, json!([value]));
        assert_eq!(report.status(), 1);
        assert_eq!(report.availability.reason, Some("metadata-invalid"));
        assert_eq!(report.error.unwrap().code, "remote-unavailable");
        let report = remote_report(
            &prefix,
            &places,
            json!([
                release("0.1.22", HASH),
                release("0.1.20", HASH),
                release("0.1.20", HASH)
            ]),
        );
        assert_eq!(report.status(), 1);
        assert_eq!(report.availability.reason, Some("metadata-invalid"));
    }

    #[test]
    fn altered_prefix_and_receipts_cannot_become_current() {
        for fault in [
            "marker", "bin", "current", "private", "receipt", "source", "build", "platform",
        ] {
            let tree = Tree::new();
            let (prefix, places) = payload(&tree);
            let root = prefix.join("versions").join(HASH);
            match fault {
                "marker" => fs::write(prefix.join(".eon-install"), "foreign\n").unwrap(),
                "bin" => {
                    fs::remove_file(prefix.join("bin/eon")).unwrap();
                    symlink(root.join("eon"), prefix.join("bin/eon")).unwrap();
                }
                "current" => {
                    fs::remove_file(prefix.join("current")).unwrap();
                    symlink(&root, prefix.join("current")).unwrap();
                }
                "private" => {
                    fs::set_permissions(prefix.join("versions"), fs::Permissions::from_mode(0o755))
                        .unwrap()
                }
                "source" => fs::write(
                    root.join(".eon-source"),
                    format!("eon-install-v1\n{HASH}\nhttps://evil.test/eon.tar.zst\n"),
                )
                .unwrap(),
                _ => {
                    let file = root.join("nix/store/product").join(RECEIPT);
                    let mut value: Value =
                        serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
                    match fault {
                        "build" => value["build"] = "g1-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
                        "platform" => value["platform"] = "aarch64-darwin".into(),
                        _ => value["schema_version"] = 2.into(),
                    }
                    fs::write(file, value.to_string()).unwrap();
                }
            }
            let report = remote_report(&prefix, &places, json!([release("0.1.21", HASH)]));
            assert_ne!(report.availability.state, "current", "{fault}");
            assert!(!report.capability.install, "{fault}");
        }
    }

    pub(crate) fn check_receipts(check: fn(LocalInstallation, &str)) {
        let tree = Tree::new();
        let (prefix, places) = payload(&tree);
        let source = prefix.join("versions").join(HASH).join(".eon-source");
        let receipt = text(&source).unwrap().replace("v0.1.21/", "v0.1.21-rc.1/");
        let manual = "This prefix lacks a valid installer-owned selector and receipt chain; inspect it manually.";
        let prerelease = "This is a prerelease install; eon update covers stable releases only. Reinstall from a stable release or inspect and update manually.";
        let moved = "Eon moved from Yazelix/eon to eonterm/eon. Reinstall a verified stable release into the same prefix.";
        let old_prerelease = receipt.replace("eonterm", "Yazelix");
        for (receipt, expected) in [
            (receipt.replace("rc.1", "rc.01"), prerelease),
            (text(&source).unwrap().replace("eonterm", "Yazelix"), moved),
            (old_prerelease.replace("rc.1", "rc+1"), manual),
            (old_prerelease, moved),
            (receipt.replace("eonterm", "fork"), manual),
            (receipt.replace("eon-0.1.21", "eon-0.1.22"), manual),
            (receipt.replace("-rc.1/", "-/"), manual),
            (receipt.replace("rc.1", "rc-1"), manual),
            (receipt.replace("rc.1", "rc+1"), manual),
            (receipt, prerelease),
        ] {
            fs::write(&source, &receipt).unwrap();
            let report = inspect(Some(&prefix), invoked(), &places, at(0)).unwrap();
            assert_eq!((report.proved, report.capability.install), (false, false));
            assert_eq!(report.availability.reason, Some("provenance-invalid"));
            assert_eq!(report.capability.reason, Some("provenance-invalid"));
            assert_eq!(report.capability.next_step.as_deref(), Some(expected));
            check(report.into(), expected);
        }
    }

    #[test]
    fn stable_numbered_assets_and_remote_failures_have_honest_results() {
        let tree = Tree::new();
        let (prefix, places) = payload(&tree);
        let mut draft = release("1.0.0", HASH);
        draft["draft"] = true.into();
        let mut pre = release("2.0.0", HASH);
        pre["prerelease"] = true.into();
        let report = remote_report(
            &prefix,
            &places,
            json!([draft, release("0.1.9", HASH), pre, release("0.1.22", HASH)]),
        );
        assert_eq!(report.candidate_release.unwrap().version, "0.1.22");
        let report = remote_report(&prefix, &places, json!([]));
        assert_eq!(report.availability.reason, Some("release-unavailable"));
        for fault in ["foreign", "duplicate", "missing", "digest", "metadata"] {
            let mut value = release("0.1.22", HASH);
            match fault {
                "foreign" => {
                    value["assets"][0]["browser_download_url"] =
                        "https://evil.test/eon.tar.zst".into()
                }
                "duplicate" => {
                    let asset = value["assets"][0].clone();
                    value["assets"].as_array_mut().unwrap().push(asset);
                }
                "missing" => value["assets"] = json!([]),
                "digest" => value["assets"][0]["digest"] = "sha256:invalid".into(),
                _ => value["draft"] = Value::Null,
            }
            let report = remote_report(&prefix, &places, json!([value]));
            assert_ne!(report.availability.state, "current", "{fault}");
            assert!(!report.capability.install, "{fault}");
            if fault != "missing" {
                assert_eq!(report.status(), 1, "{fault}");
            } else {
                assert_eq!(report.availability.state, "unknown");
                assert_eq!(report.availability.reason, Some("release-unavailable"));
                assert!(report.candidate_release.is_none());
            }
        }
        for response in [
            Ok((404, vec![])),
            Ok((422, vec![])),
            Ok((429, vec![])),
            Ok((503, vec![])),
            Ok((200, b"broken".to_vec())),
            Err(("offline", "offline".into())),
        ] {
            let fake = Fake {
                responses: vec![("releases?", response)],
                ..Fake::default()
            };
            let report = check_remote(
                inspect(Some(&prefix), invoked(), &places, at(0)).unwrap(),
                &fake,
            );
            assert_eq!(report.status(), 1);
            assert_eq!(report.availability.state, "unknown");
            assert_eq!(report.error.unwrap().code, "remote-unavailable");
        }
    }
}
