use super::{LESSONS, Operation};
use rustix::fs::{AtFlags, Mode, OFlags};
use serde_json::{Value, json};
use std::{
    env,
    ffi::CStr,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_BYTES: u64 = 16 * 1024;

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Progress {
    pub current: usize,
    pub read: [bool; 10],
    pub verified: [bool; 10],
}

impl Progress {
    fn decode(bytes: &[u8]) -> Result<Self, String> {
        let invalid = || "Malformed or unsupported tutor progress; file left unchanged".to_owned();
        let value: Value = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        let object = value.as_object().ok_or_else(invalid)?;
        if object.len() != 5 || value["version"] != 1 || value["catalog_version"] != 1 {
            return Err(invalid());
        }
        let current = value["current_lesson"]
            .as_u64()
            .filter(|n| (1..=10).contains(n))
            .ok_or_else(invalid)? as usize
            - 1;
        let marks = |key: &str| -> Result<[bool; 10], String> {
            let mut result = [false; 10];
            for id in value[key].as_array().ok_or_else(invalid)? {
                let index = LESSONS
                    .iter()
                    .position(|lesson| Some(lesson.id) == id.as_str())
                    .ok_or_else(invalid)?;
                if result[index] {
                    return Err(invalid());
                }
                result[index] = true;
            }
            Ok(result)
        };
        let progress = Self {
            current,
            read: marks("read")?,
            verified: marks("verified")?,
        };
        if progress.verified[9] || (0..10).any(|i| progress.verified[i] && !progress.read[i]) {
            return Err(invalid());
        }
        Ok(progress)
    }

    fn encode(&self) -> Vec<u8> {
        let ids = |marks: &[bool; 10]| {
            LESSONS
                .iter()
                .enumerate()
                .filter_map(|(i, lesson)| marks[i].then_some(lesson.id))
                .collect::<Vec<_>>()
        };
        serde_json::to_vec(&json!({
            "version": 1, "catalog_version": 1, "current_lesson": self.current + 1,
            "read": ids(&self.read), "verified": ids(&self.verified),
        }))
        .expect("progress consists only of JSON scalars")
    }

    fn apply(&mut self, operation: Operation) {
        match operation {
            Operation::Reset => *self = Self::default(),
            Operation::Lesson(index) => self.current = index,
            Operation::Next if self.current + 1 < LESSONS.len() => {
                self.read[self.current] = true;
                self.current += 1;
            }
            Operation::Current | Operation::List | Operation::Next => {}
        }
    }
}

fn private(file: &File, directory: Option<&Path>) -> Result<(), String> {
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    check_private(&metadata, directory)
}

fn check_private(metadata: &fs::Metadata, directory: Option<&Path>) -> Result<(), String> {
    let valid = if directory.is_some() {
        metadata.is_dir() && metadata.mode() & 0o022 == 0
    } else {
        metadata.is_file() && metadata.mode() & 0o7777 == 0o600 && metadata.nlink() == 1
    };
    if metadata.uid() == rustix::process::geteuid().as_raw() && valid {
        return Ok(());
    }
    Err(match directory {
        Some(path) => format!(
            "Tutor directory {path:?} must be owned by you and not writable by group or others; check ownership and chmod go-w on this directory"
        ),
        None => "Tutor state requires owned mode-0600 regular files with one link".into(),
    })
}

fn open_at(root: &File, name: &CStr, flags: OFlags) -> std::io::Result<File> {
    Ok(File::from(rustix::fs::openat(
        root,
        name,
        flags | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::RUSR | Mode::WUSR,
    )?))
}

fn identity(root: &File) -> Result<Option<(u64, u64)>, String> {
    match open_at(root, c"tutor-v1.json", OFlags::RDONLY) {
        Ok(file) => {
            private(&file, None)?;
            let metadata = file.metadata().map_err(|e| e.to_string())?;
            Ok(Some((metadata.dev(), metadata.ino())))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("Cannot inspect tutor progress: {error}")),
    }
}

fn open_state(at: Option<&Path>, create: bool) -> Result<Option<(PathBuf, File)>, String> {
    let absolute = |key| {
        env::var_os(key)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let path = match at {
        Some(path) => path.to_path_buf(),
        None => absolute("XDG_STATE_HOME")
            .or_else(|| absolute("HOME").map(|p| p.join(".local/state")))
            .ok_or("Tutor needs an absolute XDG_STATE_HOME or HOME")?
            .join("eon"),
    };
    if create {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)
            .map_err(|e| format!("Cannot create tutor state directory: {e}"))?;
    }
    let root = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
    {
        Ok(root) => root,
        Err(error) if !create && error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Cannot open tutor state directory: {error}")),
    };
    private(&root, Some(&path))?;
    Ok(Some((path, root)))
}

pub(super) fn claim_discovery() -> bool {
    let Ok(Some((_, root))) = open_state(None, true) else {
        return false;
    };
    // Exclusive creation of the empty versioned marker is the whole claim.
    open_at(
        &root,
        c"tutor-discovery-v1.seen",
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
    )
    .is_ok()
}

fn lock_error(error: std::fs::TryLockError) -> String {
    match error {
        std::fs::TryLockError::WouldBlock => "Tutor progress is busy; try again".into(),
        std::fs::TryLockError::Error(e) => format!("Cannot lock tutor progress: {e}"),
    }
}

fn progress_file(
    list: bool,
    mut open: impl FnMut() -> std::io::Result<File>,
) -> Result<Option<File>, String> {
    for _ in 0..3 {
        let file = match open() {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("Cannot read tutor progress: {e}")),
        };
        let metadata = file.metadata().map_err(|e| e.to_string())?;
        // An unlocked list can open the old inode just before a writer replaces it.
        if list && metadata.nlink() == 0 {
            continue;
        }
        check_private(&metadata, None)?;
        return Ok(Some(file));
    }
    Err("Tutor progress kept changing. Try again.".into())
}

/// Serializes load, pre-staging, delivery, and atomic publish under one lock (`bool` = pre-stdout).
pub(super) fn run(
    at: Option<&Path>,
    operation: Operation,
    deliver: impl FnOnce(&Progress) -> std::io::Result<()>,
) -> Result<std::io::Result<()>, (bool, String)> {
    let mutate = operation != Operation::List;
    let Some((path, root)) = open_state(at, mutate).map_err(|e| (true, e))? else {
        return Ok(deliver(&Progress::default()));
    };
    let _lock = if mutate {
        let lock = open_at(&root, c"tutor-v1.lock", OFlags::RDWR | OFlags::CREATE)
            .map_err(|e| (true, format!("Cannot lock tutor progress: {e}")))?;
        private(&lock, None).map_err(|e| (true, e))?;
        // Refuse contention rather than hang a shell.
        lock.try_lock().map_err(|error| (true, lock_error(error)))?;
        Some(lock)
    } else {
        None
    };
    let file = progress_file(!mutate, || open_at(&root, c"tutor-v1.json", OFlags::RDONLY))
        .map_err(|e| (true, e))?;
    let (mut progress, previous) = match file {
        Some(file) => {
            let metadata = file.metadata().map_err(|e| (true, e.to_string()))?;
            let identity = (metadata.dev(), metadata.ino());
            let mut bytes = Vec::new();
            file.take(MAX_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| (true, e.to_string()))?;
            if bytes.len() as u64 > MAX_BYTES {
                return Err((true, "Tutor progress exceeds its size bound".into()));
            }
            (
                Progress::decode(&bytes).map_err(|e| (true, e))?,
                Some(identity),
            )
        }
        None => (Progress::default(), None),
    };
    if !mutate {
        return Ok(deliver(&progress));
    }
    progress.apply(operation);
    let mut delivered = progress.clone();
    delivered.read[delivered.current] = true;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| (true, e.to_string()))?
        .as_nanos();
    let name =
        std::ffi::CString::new(format!(".tutor-{}-{nonce}.tmp", std::process::id())).unwrap();
    let mut tmp = open_at(&root, &name, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL)
        .map_err(|e| (true, format!("Cannot prepare tutor progress: {e}")))?;
    let verify = || {
        private(&root, Some(&path))?;
        let expected = root.metadata().map_err(|e| e.to_string())?;
        let actual = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if (expected.dev(), expected.ino()) != (actual.dev(), actual.ino())
            || previous != identity(&root)?
        {
            return Err("Tutor state changed before publication".into());
        }
        Ok(())
    };
    let mut write_tmp = |state: &Progress| {
        tmp.set_len(0)
            .and_then(|()| tmp.rewind())
            .and_then(|()| tmp.write_all(&state.encode()))
            .and_then(|()| tmp.sync_all())
            .map_err(|e| e.to_string())
    };
    if let Err(error) = write_tmp(&delivered).and_then(|()| verify()) {
        let _ = rustix::fs::unlinkat(&root, &name, AtFlags::empty());
        return Err((true, error));
    }
    let output = deliver(&delivered);
    let publish = (|| {
        if output.is_err() && progress != delivered {
            write_tmp(&progress)?;
        }
        verify()?;
        rustix::fs::renameat(&root, &name, &root, c"tutor-v1.json")
            .map_err(|error| std::io::Error::from(error).to_string())?;
        root.sync_all()
            .map_err(|e| format!("Tutor progress published but directory sync failed: {e}"))
    })();
    if publish.is_err() {
        let _ = rustix::fs::unlinkat(&root, &name, AtFlags::empty());
    }
    publish.map_err(|e| (false, e))?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::TryLockError;

    #[test]
    fn list_reopens_replaced_progress_at_most_twice() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("progress");
        let publish = |bytes: &[u8]| {
            let mut next = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
            next.write_all(bytes).unwrap();
            next.persist(&path).unwrap();
        };
        publish(b"old");
        let stale = File::open(&path).unwrap();
        publish(b"new");
        let mut first = Some(stale.try_clone().unwrap());
        let mut file = progress_file(true, || first.take().map_or_else(|| File::open(&path), Ok))
            .unwrap()
            .unwrap();
        let mut bytes = String::new();
        file.read_to_string(&mut bytes).unwrap();
        assert_eq!(bytes, "new");

        let mut opens = 0;
        let error = progress_file(true, || {
            opens += 1;
            assert!(opens <= 3);
            stale.try_clone()
        })
        .unwrap_err();
        assert_eq!(opens, 3);
        assert!(!error.contains("owned"));
    }

    #[test]
    fn only_contention_is_busy() {
        assert!(lock_error(TryLockError::WouldBlock).contains("busy"));
        let cause = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let reason = cause.to_string();
        let message = lock_error(TryLockError::Error(cause));
        assert!(message.contains(&reason) && !message.contains("busy"));
    }
}
