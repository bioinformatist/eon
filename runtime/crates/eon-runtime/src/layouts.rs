//! One private EONR file per registered session.
use crate::{
    checkpoint::{Checkpoint, Error, MAX_BYTES, Saved, VERSION},
    control::{SocketIdentity, socket_identity_from},
    private_file::{self, Access, PrivateLock},
    session_registry::validate_id,
    supervisor::effective_uid,
};
use rustix::fs::{AtFlags, Dir, FileType, statat, unlinkat};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
    time::Instant,
};

const SUFFIX: &str = ".v1.eonr";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Issue {
    Damaged,
    Newer,
}

struct Record {
    checkpoint: Checkpoint,
    saved: Saved,
    identity: SocketIdentity,
}

struct Folder<'a> {
    path: &'a Path,
    file: File,
    identity: SocketIdentity,
}

impl<'a> Folder<'a> {
    fn open(path: &'a Path) -> io::Result<Option<Self>> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
        {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        let identity = socket_identity_from(&file.metadata()?);
        let folder = Self {
            path,
            file,
            identity,
        };
        folder.check()?;
        Ok(Some(folder))
    }

    fn create(path: &'a Path) -> io::Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        Self::open(path)?.ok_or_else(|| io::Error::other("layouts folder disappeared"))
    }

    fn check(&self) -> io::Result<()> {
        private_file::revalidate_directory(self.path, Some(self.identity)).map_err(io::Error::other)
    }

    fn lock(&self, deadline: Instant) -> io::Result<PrivateLock> {
        let path = self.path.join(".lock");
        let lock = PrivateLock::acquire(&path, Access::Create, false, deadline)?;
        private_file::validate(&lock, &path, effective_uid()).map_err(io::Error::other)?;
        self.check()?;
        Ok(lock)
    }

    fn ids(&self, target: Option<&str>) -> io::Result<Vec<String>> {
        let mut ids = Vec::new();
        for entry in Dir::read_from(&self.file)? {
            if let Ok(name) = entry?.file_name().to_str()
                && let Some(id) = name.strip_suffix(SUFFIX)
                && target.is_none_or(|t| t == id)
                && validate_id(id).is_ok()
            {
                ids.push(id.to_owned());
            }
        }
        ids.sort_unstable();
        Ok(ids)
    }

    fn read(&self, id: &str) -> Result<Option<Record>, Issue> {
        use rustix::fs::{Mode, OFlags, openat};
        let name = format!("{id}{SUFFIX}");
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        match openat(&self.file, &name, flags, Mode::empty()) {
            Ok(fd) => Self::read_open(id, File::from(fd)).map(Some),
            Err(rustix::io::Errno::NOENT) => Ok(None),
            Err(_) => Err(Issue::Damaged),
        }
    }

    fn read_open(id: &str, file: File) -> Result<Record, Issue> {
        let metadata = file.metadata().map_err(|_| Issue::Damaged)?;
        if !private_file::owned(&metadata, private_file::Kind::File) {
            return Err(Issue::Damaged);
        }
        let mut bytes = Vec::new();
        file.take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Issue::Damaged)?;
        let (checkpoint, saved) =
            Checkpoint::decode_saved(&bytes, id).map_err(|error| match error {
                Error::UnsupportedVersion(v) if v > VERSION => Issue::Newer,
                Error::UnknownRequiredSection(_) => Issue::Newer,
                _ => Issue::Damaged,
            })?;
        Ok(Record {
            checkpoint,
            saved,
            identity: socket_identity_from(&metadata),
        })
    }
}

pub(super) fn list<T>(
    path: &Path,
    mut row: impl FnMut(String, Result<(Checkpoint, Saved), Issue>) -> T,
) -> io::Result<Vec<T>> {
    let Some(folder) = Folder::open(path)? else {
        return Ok(Vec::new());
    };
    let mut rows = Vec::new();
    for id in folder.ids(None)? {
        if let Some(entry) = folder.read(&id).transpose() {
            rows.push(row(id, entry.map(|r| (r.checkpoint, r.saved))));
        }
    }
    folder.check()?;
    Ok(rows)
}

pub(super) fn save(
    path: &Path,
    id: &str,
    mut checkpoint: Checkpoint,
    saved: Saved,
    deadline: Instant,
) -> io::Result<Result<(), String>> {
    validate_id(id).map_err(|e| io::Error::other(e.to_string()))?;
    let folder = Folder::create(path)?;
    let _lock = folder.lock(deadline)?;
    let current = folder.read(id);
    #[cfg(test)]
    if tests::REPLACE_AFTER_READ.replace(false) {
        private_file::publish(&path.join(format!("{id}{SUFFIX}")), b"replacement").unwrap();
    }
    folder.check()?;
    let mut seen = None;
    if let Some(mut old) =
        current.map_err(|issue| io::Error::other(format!("ps-{id}: {issue:?}")))?
    {
        old.saved.time = saved.time;
        if old.checkpoint.core == checkpoint.core && old.saved == saved {
            return Ok(Ok(()));
        }
        checkpoint.sections = old.checkpoint.sections;
        seen = Some(old.identity);
    }
    let bytes = checkpoint
        .encode_saved(id, &saved)
        .map_err(io::Error::other)?;
    private_file::publish_checked(
        &path.join(format!("{id}{SUFFIX}")),
        &bytes,
        false,
        Some((folder.identity, seen)),
        File::sync_all,
    )
    .map_err(io::Error::other)
}

pub(super) fn discard(
    path: &Path,
    target: Option<&str>,
    deadline: Instant,
) -> io::Result<Vec<String>> {
    let Some(folder) = Folder::open(path)? else {
        return Ok(Vec::new());
    };
    let _lock = folder.lock(deadline)?;
    let ids = folder.ids(target)?;
    for id in &ids {
        let stat = statat(
            &folder.file,
            format!("{id}{SUFFIX}"),
            AtFlags::SYMLINK_NOFOLLOW,
        )?;
        if stat.st_uid != effective_uid()
            || FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        {
            return Err(io::Error::other(format!(
                "ps-{id} is not an owned regular file"
            )));
        }
    }
    for id in &ids {
        unlinkat(&folder.file, format!("{id}{SUFFIX}"), AtFlags::empty())?;
    }
    if !ids.is_empty() {
        folder.file.sync_all()?;
    }
    Ok(ids)
}

#[cfg(test)]
pub(crate) mod tests;
