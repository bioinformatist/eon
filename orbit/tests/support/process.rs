//! Native process and FIFO operations shared by the integration-test targets.
use std::{cell::RefCell, fs, io, os::unix::fs::MetadataExt, path::PathBuf, time::SystemTime};

type Stamp = (u64, u64, u64, SystemTime);
fn stamp(m: fs::Metadata) -> Stamp {
    (m.dev(), m.ino(), m.len(), m.modified().unwrap())
}

thread_local! {
    static HOST: RefCell<Option<(PathBuf, Stamp, fs::File)>> = const { RefCell::new(None) };
}

pub fn observe(pid: u32, _under_valgrind: bool) {
    #[cfg(target_os = "linux")]
    let image = if _under_valgrind {
        // Under Valgrind /proc/PID/exe names the tool.
        let maps = fs::read_to_string(format!("/proc/{pid}/maps")).unwrap();
        let executable = |l: &&str| l.contains(" r-x") && l.ends_with("/eon-orbit");
        let line = maps.lines().find(executable).expect("Orbit mapping");
        PathBuf::from(&line[line.find('/').unwrap()..])
    } else {
        PathBuf::from(format!("/proc/{pid}/exe"))
    };
    #[cfg(target_os = "macos")]
    let image = {
        use std::os::unix::ffi::OsStringExt;
        let mut buf = vec![0; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: buf is writable for its full reported capacity.
        let n =
            unsafe { libc::proc_pidpath(pid as i32, buf.as_mut_ptr().cast(), buf.len() as u32) };
        assert!(n > 0, "proc_pidpath: {}", io::Error::last_os_error());
        buf.truncate(n as usize);
        PathBuf::from(std::ffi::OsString::from_vec(buf))
    };
    let file = fs::File::open(&image).expect("open live Orbit host");
    let path = image.canonicalize().unwrap();
    let id = stamp(file.metadata().unwrap());
    HOST.with_borrow_mut(|host| match host {
        Some((first, old, _)) => assert_eq!((&*first, *old), (&path, id), "Orbit host changed"),
        None => *host = Some((path, id, file)),
    });
}

pub fn finish(start: impl AsRef<std::path::Path>) {
    let (path, id, file) = HOST.take().expect("no live Orbit host observed");
    let mut hash = std::process::Command::new("sha256sum");
    let sum = hash.stdin(file).output().unwrap();
    assert!(sum.status.success());
    let sha = std::str::from_utf8(&sum.stdout[..64]).unwrap();
    let now = fs::metadata(&path).ok().map(stamp);
    assert_eq!(now, Some(id), "Orbit host changed");
    let (path, start) = (path.display(), start.as_ref().display());
    println!("orbit host seen running: sha256={sha} path={path}; started as: {start}");
}

#[cfg(target_os = "macos")]
pub fn bsd_info(pid: i32, include_zombies: bool) -> io::Result<libc::proc_bsdinfo> {
    let mut info = libc::proc_bsdinfo {
        pbi_flags: 0,
        pbi_status: 0,
        pbi_xstatus: 0,
        pbi_pid: 0,
        pbi_ppid: 0,
        pbi_uid: 0,
        pbi_gid: 0,
        pbi_ruid: 0,
        pbi_rgid: 0,
        pbi_svuid: 0,
        pbi_svgid: 0,
        rfu_1: 0,
        pbi_comm: [0; libc::MAXCOMLEN],
        pbi_name: [0; 32],
        pbi_nfiles: 0,
        pbi_pgid: 0,
        pbi_pjobc: 0,
        e_tdev: 0,
        e_tpgid: 0,
        pbi_nice: 0,
        pbi_start_tvsec: 0,
        pbi_start_tvusec: 0,
    };
    let size = std::mem::size_of_val(&info) as libc::c_int;
    // SAFETY: info provides size writable bytes for the whole call; consumers
    // receive it only if libproc returns the complete record.
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            u64::from(include_zombies),
            (&raw mut info).cast(),
            size,
        )
    };
    if read == size {
        Ok(info)
    } else if read < 0 {
        Err(io::Error::last_os_error())
    } else {
        Err(io::Error::other("incomplete proc_pidinfo record"))
    }
}

#[allow(dead_code, reason = "used only by the lifecycle target")]
/// CPU seconds of the children this process has reaped. Under nextest, which
/// runs one test per process, those are the test's own Orbit with its worker
/// and shell.
pub fn reaped_children_cpu() -> f64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: usage is a valid rusage for getrusage to fill, and stays zeroed
    // if it fails.
    let usage = unsafe {
        libc::getrusage(libc::RUSAGE_CHILDREN, usage.as_mut_ptr());
        usage.assume_init()
    };
    let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
    seconds(usage.ru_utime) + seconds(usage.ru_stime)
}

#[allow(dead_code, reason = "used only by the real_pty target")]
/// Gives `command` a new PTY as its stdin and controlling terminal, in its own
/// session. Returns the master: closing it hangs that terminal up.
pub fn controlling_pty(command: &mut std::process::Command) -> io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags};
    use rustix::pty::{self, OpenptFlags};
    use std::os::unix::process::CommandExt;
    let master = pty::openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)?;
    rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC)?;
    pty::grantpt(&master)?;
    pty::unlockpt(&master)?;
    let slave = pty::ptsname(&master, Vec::new())?;
    let flags = OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC;
    command.stdin(rustix::fs::open(&slave, flags, Mode::empty())?);
    let stdin = io::stdin();
    // SAFETY: only async-signal-safe signal/setsid/ioctl calls run in the child;
    // the stdin handle is initialized before fork, and by then descriptor 0 is
    // the slave. The valid SIGHUP disposition is reset only there. sigemptyset
    // initializes the set before sigaddset and sigprocmask read it.
    unsafe {
        command.pre_exec(move || {
            // An inherited ignore or block would survive exec and hide the hangup.
            if libc::signal(libc::SIGHUP, libc::SIG_DFL) == libc::SIG_ERR {
                return Err(io::Error::last_os_error());
            }
            let mut hangup: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut hangup);
            libc::sigaddset(&mut hangup, libc::SIGHUP);
            if libc::sigprocmask(libc::SIG_UNBLOCK, &hangup, std::ptr::null_mut()) == -1 {
                return Err(io::Error::last_os_error());
            }
            rustix::process::setsid()?;
            rustix::process::ioctl_tiocsctty(&stdin)?;
            Ok(())
        });
    }
    Ok(master)
}

#[cfg(target_os = "linux")]
#[allow(dead_code, reason = "used only by the real_pty target")]
pub fn seize(child: i32) -> io::Result<()> {
    // SAFETY: PTRACE_SEIZE targets only the test-owned child; address/data
    // are pointer-typed nulls, no Rust memory is accessed or pointer retained.
    let result = unsafe {
        libc::ptrace(
            libc::PTRACE_SEIZE,
            child,
            std::ptr::null_mut::<libc::c_void>(),
            std::ptr::null_mut::<libc::c_void>(),
        )
    };
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(target_os = "macos")]
#[allow(dead_code, reason = "used only by the real_pty target")]
pub fn make_fifo(path: &std::path::Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: path is live and NUL-terminated; mkfifo retains no pointer.
    // Pinned rustix 1.1.4 has no mknodat/mkfifoat on Darwin; revisit on upgrade.
    if unsafe { libc::mkfifo(path.as_ptr(), 0o600) } == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
