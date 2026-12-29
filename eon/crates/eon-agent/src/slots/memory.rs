//! Shared heavy-run memory policy. It never opens slot state or contacts Boat.
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

pub(super) const GIB: u64 = 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Class {
    Default,
    Nix,
    Rune,
    Bench,
}

#[derive(Default)]
struct Inputs {
    target: Option<String>,
    cargo_target: Option<String>,
    cap: Option<String>,
    cwd_hint: Option<String>,
}

pub(super) struct Request {
    class: Class,
    forced: Option<u8>,
    pub target: String,
    policy: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Limit {
    pub class: Class,
    pub cap_gib: u8,
}

fn target_path(cwd: &Path, target: &str) -> PathBuf {
    if target.is_empty() {
        return PathBuf::new();
    }
    // Cargo may not have created the target yet, even behind a symlink.
    let mut path = cwd.join(target);
    // Bound cycles at the Linux pathname lookup limit.
    'resolve: for _ in 0..=40 {
        let mut resolved = PathBuf::new();
        let mut parts = path.components();
        while let Some(part) = parts.next() {
            if part == Component::ParentDir {
                resolved.pop();
                continue;
            }
            resolved.push(part);
            if let Ok(link) = resolved.read_link() {
                resolved.pop();
                path = resolved.join(link).join(parts.as_path());
                continue 'resolve;
            }
        }
        return resolved;
    }
    target.into()
}

impl Request {
    fn new(
        argv: &[String],
        memory_class: Class,
        cwd: &Path,
        quiet: bool,
        policy: Option<PathBuf>,
        inputs: Inputs,
    ) -> Result<Self, String> {
        let forced = match inputs.cap.as_deref().filter(|v| !v.is_empty()) {
            Some(value) => Some(
                gigabytes(value, 4)
                    .ok_or("heavy.sh: HEAVY_MEM must be whole gigabytes 1G..12G (12G ceiling)")?,
            ),
            None => None,
        };
        let mut target_arg = None;
        let mut cargo_arg = None;
        let mut previous = "";
        for word in argv {
            if let Some(value) = word.strip_prefix("--target-dir=").filter(|v| !v.is_empty()) {
                target_arg = Some(value);
            }
            if let Some(value) = word
                .strip_prefix("CARGO_TARGET_DIR=")
                .filter(|v| !v.is_empty())
            {
                cargo_arg = Some(value);
            }
            if previous == "--target-dir" {
                target_arg = Some(word);
            }
            previous = word;
        }
        let target = inputs
            .target
            .as_deref()
            .filter(|v| !v.is_empty())
            .or(target_arg.filter(|v| !v.is_empty()))
            .or(cargo_arg)
            .or(inputs.cargo_target.as_deref())
            .unwrap_or("");
        let resolved = target_path(cwd, target);
        let name = resolved.to_str();
        // A non-UTF-8 destination and its record alias can each identify Rune.
        let rune_target = resolved.to_string_lossy().contains("eon-rune")
            || (name.is_none() && target.contains("eon-rune"));
        let rune_alias = inputs.cwd_hint.is_some_and(|pwd| {
            let path = Path::new(&pwd);
            let id = |p: &Path| p.metadata().ok().map(|m| (m.dev(), m.ino()));
            pwd.contains("eon-rune")
                && path.is_absolute()
                && id(path).zip(id(cwd)).is_some_and(|(a, b)| a == b)
        });
        let class = if quiet {
            Class::Bench
        } else if rune_target || cwd.to_string_lossy().contains("eon-rune") || rune_alias {
            Class::Rune
        } else {
            memory_class
        };
        Ok(Self {
            class,
            forced,
            target: name.unwrap_or(target).to_owned(),
            policy,
        })
    }

    pub fn from_env(
        argv: &[String],
        memory_class: Class,
        cwd: &Path,
        quiet: bool,
        policy: Option<PathBuf>,
    ) -> Result<Self, String> {
        Self::new(
            argv,
            memory_class,
            cwd,
            quiet,
            policy,
            Inputs {
                target: std::env::var("HEAVY_TARGET").ok(),
                cargo_target: std::env::var("CARGO_TARGET_DIR").ok(),
                cap: std::env::var("HEAVY_MEM").map_or_else(
                    |error| match error {
                        std::env::VarError::NotPresent => Ok(None),
                        std::env::VarError::NotUnicode(_) => Err("heavy.sh: invalid HEAVY_MEM"),
                    },
                    |value| Ok(Some(value)),
                )?,
                cwd_hint: std::env::var("PWD").ok(),
            },
        )
    }

    pub fn limit(&self) -> Limit {
        let mut cap = match self.class {
            Class::Nix | Class::Rune => 8,
            Class::Bench => 4,
            Class::Default => 6,
        };
        if let Some(path) = &self.policy
            && let Ok(file) = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(path)
            && file
                .metadata()
                .is_ok_and(|m| m.is_file() && m.len() <= 65536)
        {
            let mut text = String::new();
            if file.take(65537).read_to_string(&mut text).is_ok() && text.len() <= 65536 {
                for line in text.lines() {
                    let mut words = line.split_whitespace();
                    if words.next() == Some(self.class.as_str())
                        && let Some(value) = words.next().and_then(|v| gigabytes(v, 2))
                    {
                        cap = value;
                    }
                }
            }
        }
        Limit {
            class: self.class,
            cap_gib: self.forced.unwrap_or(cap),
        }
    }
}

fn gigabytes(value: &str, digits: usize) -> Option<u8> {
    let number = value.strip_suffix('G')?;
    if number.is_empty()
        || number.len() > digits
        || number.starts_with('0')
        || !number.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    number.parse::<u8>().ok().filter(|v| (1..=12).contains(v))
}

impl Class {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Nix => "nix",
            Self::Rune => "rune",
            Self::Bench => "bench",
        }
    }
}

impl Limit {
    pub fn bytes(self) -> u64 {
        u64::from(self.cap_gib) * GIB
    }
    pub fn high(self) -> Option<u64> {
        (self.class == Class::Rune && self.cap_gib >= 2).then(|| u64::from(self.cap_gib - 1) * GIB)
    }
    pub fn oom_message(self) -> String {
        format!(
            "heavy.sh: OOM-KILLED at cap {}G (class {}); fix the growth or rerun with HEAVY_MEM=<higher>",
            self.cap_gib,
            self.class.as_str()
        )
    }
}

pub(crate) fn helper(args: &[String]) -> Result<u8, (u8, String)> {
    // Rust's standard streams treat EBADF as a successful write.
    let output = |fd: std::os::fd::BorrowedFd<'_>| {
        fd.try_clone_to_owned()
            .map(std::fs::File::from)
            .map_err(|e| (2, e.to_string()))
    };
    if let [message, class, cap] = args
        && message == "--oom-message"
    {
        let class: Class = serde_json::from_value(serde_json::Value::String(class.clone()))
            .map_err(|_| (2, "invalid memory class".into()))?;
        let cap_gib = gigabytes(cap, 4).ok_or_else(|| (2, "invalid memory cap".into()))?;
        let mut err = output(std::io::stderr().as_fd())?;
        writeln!(err, "{}", Limit { class, cap_gib }.oom_message())
            .and_then(|()| err.flush())
            .map_err(|e| (2, e.to_string()))?;
        return Ok(0);
    }
    let [policy, quiet, separator, argv @ ..] = args else {
        return Err((2, "invalid internal memory request".into()));
    };
    if separator != "--" || !matches!(quiet.as_str(), "0" | "1") || argv.is_empty() {
        return Err((2, "invalid internal memory request".into()));
    }
    let cwd = std::env::current_dir().map_err(|e| (2, e.to_string()))?;
    let (_, memory_class) = super::class_for(&[], None, argv)?;
    let request = Request::from_env(
        argv,
        memory_class,
        &cwd,
        quiet == "1",
        (!policy.is_empty()).then(|| PathBuf::from(policy)),
    )
    .map_err(|e| (2, e))?;
    let limit = request.limit();
    let mut out = output(std::io::stdout().as_fd())?;
    write!(
        out,
        "1\0{}\0{}\0{}\0{}\0",
        limit.class.as_str(),
        limit.cap_gib,
        limit.high().unwrap_or(0) / GIB,
        request.target
    )
    .and_then(|()| out.flush())
    .map_err(|e| (2, e.to_string()))?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(command: &[&str], cwd: &Path, quiet: bool, inputs: Inputs) -> Request {
        let argv: Vec<_> = command.iter().map(|s| s.to_string()).collect();
        let (_, class) = super::super::class_for(&[], None, &argv).unwrap();
        Request::new(&argv, class, cwd, quiet, None, inputs).unwrap()
    }

    fn resolved_target(cwd: &Path, target: &str) -> String {
        let args = ["cargo", "--target-dir", target];
        request(&args, cwd, false, Inputs::default()).target
    }

    #[test]
    fn non_utf8_destination_keeps_rune_alias_limit() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let raw = std::ffi::OsStr::from_bytes(b"out-\xff");
        std::os::unix::fs::symlink(raw, dir.path().join("eon-rune")).unwrap();
        let args = ["cargo", "--target-dir=eon-rune"];
        let job = request(&args, dir.path(), false, Inputs::default());
        assert_eq!(job.limit().high(), Some(7 * GIB));
    }

    #[test]
    fn target_links_may_be_relative_and_point_to_missing_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::os::unix::fs::symlink("eon-rune/out", root.join("link")).unwrap();
        assert_eq!(
            resolved_target(&root, "link/../target"),
            root.join("eon-rune/target").to_string_lossy()
        );
        std::os::unix::fs::symlink("cycle", root.join("cycle")).unwrap();
        assert_eq!(resolved_target(&root, "cycle"), "cycle");
    }

    #[test]
    fn non_utf8_target_preserves_the_original_alias() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("alias");
        let raw = std::ffi::OsStr::from_bytes(b"out-\xff");
        std::os::unix::fs::symlink(raw, link).unwrap();
        assert_eq!(resolved_target(dir.path(), "alias"), "alias");
    }

    #[test]
    fn rune_high_starts_at_two_gib() {
        let class = Class::Rune;
        assert_eq!(Limit { class, cap_gib: 1 }.high(), None);
        assert_eq!(Limit { class, cap_gib: 2 }.high(), Some(GIB));
    }

    #[test]
    fn memory_checks_pwd_identity_and_keeps_the_real_directory() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path();
        let rune = plain.join("eon-rune");
        std::fs::create_dir(&rune).unwrap();
        let alias = plain.join("eon-rune-link");
        std::os::unix::fs::symlink(plain, &alias).unwrap();
        let neutral = plain.join("link");
        std::os::unix::fs::symlink(&rune, &neutral).unwrap();
        let class = |cwd: &Path, pwd: &Path| {
            let inputs = Inputs {
                cwd_hint: Some(pwd.to_str().unwrap().into()),
                ..Inputs::default()
            };
            request(&["cargo"], cwd, false, inputs).limit().class
        };
        let observed = [
            class(&rune, plain),
            class(&rune, Path::new("")),
            class(plain, &alias),
            class(&rune, &neutral),
        ];
        assert_eq!(
            (class(plain, &rune), observed),
            (Class::Default, [Class::Rune; 4])
        );
    }

    #[test]
    fn memory_policy_preserves_class_precedence_and_exact_overrides() {
        let cwd = Path::new("/tmp/eon-memory-fixture");
        let plain = request(
            &["nix", "develop", "-c", "cargo", "test"],
            cwd,
            false,
            Inputs::default(),
        );
        assert_eq!(
            plain.limit(),
            Limit {
                class: Class::Default,
                cap_gib: 6
            }
        );
        let nix = request(
            &["timeout", "85m", "nix", "build", ".#default"],
            cwd,
            false,
            Inputs::default(),
        );
        assert_eq!(
            nix.limit(),
            Limit {
                class: Class::Nix,
                cap_gib: 8
            }
        );
        let rune = request(
            &["cargo", "build"],
            Path::new("/tmp/eon-rune/source"),
            false,
            Inputs::default(),
        );
        assert_eq!(
            rune.limit(),
            Limit {
                class: Class::Rune,
                cap_gib: 8
            }
        );
        let bench = request(
            &["nix", "build", ".#default"],
            cwd,
            true,
            Inputs {
                cap: Some("1G".into()),
                ..Inputs::default()
            },
        );
        assert_eq!(
            bench.limit(),
            Limit {
                class: Class::Bench,
                cap_gib: 1
            }
        );
        for value in ["", "0G", "01G", "13G", "8", "8GB", "-1G", "1.5G"] {
            if value.is_empty() {
                continue;
            } // An unset/empty override uses policy.
            assert!(
                Request::new(
                    &["true".into()],
                    Class::Default,
                    cwd,
                    false,
                    None,
                    Inputs {
                        cap: Some(value.into()),
                        ..Inputs::default()
                    }
                )
                .is_err(),
                "{value}"
            );
        }
        assert_eq!(
            request(
                &["true"],
                cwd,
                false,
                Inputs {
                    cap: Some("12G".into()),
                    ..Inputs::default()
                }
            )
            .limit()
            .cap_gib,
            12
        );
    }

    #[test]
    fn memory_policy_uses_cargo_target_precedence_and_refreshes_last_valid_policy() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path();
        let mut queued = request(
            &[
                "env",
                "CARGO_TARGET_DIR=/tmp/eon-rune-target",
                "cargo",
                "build",
                "--target-dir",
                "/tmp/plain",
            ],
            cwd,
            false,
            Inputs {
                cargo_target: Some("/tmp/eon-rune-env".into()),
                ..Inputs::default()
            },
        );
        assert_eq!(queued.limit().class, Class::Default);
        assert_eq!(queued.target, "/tmp/plain");
        let policy = cwd.join("mem-caps");
        std::fs::write(
            &policy,
            "default 9G\ndefault 13G\ndefault 3G trailing comment\ndefault nope\n",
        )
        .unwrap();
        queued.policy = Some(policy.clone());
        assert_eq!(queued.limit().cap_gib, 3);
        std::fs::write(policy, "default 5G\n").unwrap();
        assert_eq!(queued.limit().cap_gib, 5);
        let forced = request(
            &["cargo", "build", "--target-dir=/tmp/plain"],
            cwd,
            false,
            Inputs {
                target: Some("/tmp/eon-rune-override".into()),
                cap: Some("4G".into()),
                ..Inputs::default()
            },
        );
        assert_eq!(
            forced.limit(),
            Limit {
                class: Class::Rune,
                cap_gib: 4
            }
        );
    }
}
