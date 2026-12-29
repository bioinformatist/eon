use super::{Path, PathBuf, Result, SAMPLES, WARMUPS, Write, workloads};
use crate::corpus;
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, Dir, FileType, Mode, OFlags},
    io::{self, Errno},
};
use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

const DIRECTORY: OFlags = OFlags::DIRECTORY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const CACHE: &str = "home/.cache/mesa_shader_cache";

pub(super) struct Output<'a> {
    out: &'a Path,
    targets: Vec<PathBuf>,
}

pub(super) fn with_output(
    out: &Path,
    stderr: &mut impl Write,
    run: impl FnOnce(&mut Output<'_>) -> Result,
) -> Result {
    std::fs::create_dir(out).map_err(|e| format!("{}: {e}", out.display()))?;
    let root =
        fs::open(out.components().as_path(), DIRECTORY, Mode::empty()).map_err(super::error)?;
    let _ = writeln!(
        stderr,
        "eon-bench gate: {}: generated corpora and shader caches stay until final cleanup. Failed or interrupted suites keep them.",
        out.display()
    );
    let mut output = Output {
        out,
        targets: Vec::new(),
    };
    let result = run(&mut output);
    for path in output.targets {
        if let Err(e) = remove(&root, &path)
            && e != Errno::NOENT
        {
            let path = out.join(path);
            let _ = writeln!(stderr, "eon-bench gate: left {}: {e}", path.display());
        }
    }
    result
}

impl Output<'_> {
    pub(super) fn launch<T>(&mut self, name: &str, run: impl FnOnce() -> Result<T>) -> Result<T> {
        let suite = Path::new(name);
        if suite.file_name() != Some(suite.as_os_str()) {
            self.targets.clear();
            return Err(format!("cannot register {name}, keeping gate output"));
        }
        // The other suites already require exclusive creation inside the child.
        if name.ends_with("-orbit") {
            std::fs::create_dir(self.out.join(suite)).map_err(super::error)?;
        }
        let result = run()?;
        if name == "preflight-adapter" {
            self.targets.push(suite.join(CACHE));
        } else if name.ends_with("-orbit") {
            for c in corpus::CORPORA {
                self.targets.push(suite.join("corpus").join(c.file_name()));
            }
        } else {
            self.targets.push(suite.join("corpus/cat64.vt"));
            self.targets.push(suite.join("adapter").join(CACHE));
            for workload in workloads() {
                for round in 0..WARMUPS + SAMPLES {
                    self.targets
                        .push(suite.join(format!("{round:02}-{workload}-eon/{CACHE}")));
                }
            }
        }
        Ok(result)
    }
}

fn remove(root: &OwnedFd, path: &Path) -> io::Result<()> {
    let mut dir = rustix::io::dup(root)?;
    for part in path.parent().unwrap() {
        dir = fs::openat(dir, part, DIRECTORY, Mode::empty())?;
    }
    let name = path.file_name().unwrap();
    if path.ends_with(CACHE) {
        remove_cache(&dir, name)
    } else {
        remove_entry(&dir, name, false)
    }
}

fn remove_entry(dir: &OwnedFd, name: &OsStr, recursive: bool) -> io::Result<()> {
    let stat = fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::RegularFile => fs::unlinkat(dir, name, AtFlags::empty()),
        FileType::Directory if recursive => remove_cache(dir, name),
        _ => Err(Errno::INVAL),
    }
}

fn remove_cache(parent: &OwnedFd, name: &OsStr) -> io::Result<()> {
    let dir = fs::openat(parent, name, DIRECTORY, Mode::empty())?;
    // Deleting during iteration can skip entries on APFS.
    let mut children = Vec::new();
    for entry in Dir::read_from(&dir)? {
        let entry = entry?;
        let bytes = entry.file_name().to_bytes();
        if matches!(bytes, b"." | b"..") {
            continue;
        }
        children.push(OsStr::from_bytes(bytes).to_owned());
    }
    for child in children {
        remove_entry(&dir, &child, true)?;
    }
    fs::unlinkat(parent, name, AtFlags::REMOVEDIR)
}
