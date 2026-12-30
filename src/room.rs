//! Transfers under way on this host, and the disk space they still need.
//!
//! A transfer checks for space before it starts, but uses it up only as it
//! goes on. Each one therefore claims what it will need, and others leave
//! that alone. The scheduler and the worker on a host can share a
//! filesystem under different accounts, so both keep their claims below
//! `/run/compute-transfers`, each in a directory of its own.
//!
//! A claim is an empty file whose length says how much is still to come. It
//! counts only while the process that made it holds a write lock on it, so
//! a crash leaves nothing behind. Any user may read the files. That lets
//! nobody else make a claim or keep a dead one alive, since a write lock
//! takes a file open for writing, and testing for one takes no lock.
//!
//! For a transfer from another host, the sender keeps the connection that
//! asked for space open meanwhile, and the process at this end of it holds
//! the claim. That works for the Nix daemon too, which knows nothing of it.
use std::{
    ffi::c_int,
    fs::{self, File, Permissions},
    io::{self, BufRead, BufReader, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use crate::queue::open_job_file;

unsafe extern "C" {
    fn fcntl(fd: c_int, command: c_int, ...) -> c_int;
}

const F_OFD_GETLK: c_int = 36;
const F_OFD_SETLK: c_int = 37;
const F_RDLCK: i16 = 0;
const F_WRLCK: i16 = 1;
const F_UNLCK: i16 = 2;

#[repr(C)]
struct Flock {
    kind: i16,
    whence: i16,
    start: i64,
    len: i64,
    pid: i32,
}

// Ask for, or about, a lock of KIND on all of FILE. Unlike flock, these
// locks tell apart who may only read a file.
fn lock(file: &File, command: c_int, kind: i16) -> io::Result<i16> {
    let mut lock = Flock {
        kind,
        whence: 0,
        start: 0,
        len: 0,
        pid: 0,
    };
    // SAFETY: FILE is open and the kernel fills a struct of this layout.
    if unsafe { fcntl(file.as_raw_fd(), command, &raw mut lock) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(lock.kind)
}

/// Whether the process that claimed FILE still holds it.
fn held(file: &File) -> bool {
    lock(file, F_OFD_GETLK, F_RDLCK).is_ok_and(|kind| kind != F_UNLCK)
}

// Where this host's claims are, unless this process uses a queue of its own,
// as in tests on a host that may be a worker.
fn ledger() -> Option<PathBuf> {
    let set = std::env::var_os("COMPUTE_TRANSFERS").map(PathBuf::from);
    set.or_else(|| {
        std::env::var_os("COMPUTE_QUEUE_DIR")
            .is_none()
            .then(|| "/run/compute-transfers".into())
    })
}

// This role's own claims.
fn own(ledger: &Path) -> PathBuf {
    ledger.join(if crate::queue::scheduling() {
        "scheduler"
    } else {
        "worker"
    })
}

// The filesystem that holds PATH. Btrfs numbers each subvolume like a device
// of its own, but the mount table names the filesystem that they share.
fn filesystem(path: &Path) -> io::Result<String> {
    crate::storage::mount(path)?
        .split_whitespace()
        .nth(2)
        .map(str::to_owned)
        .ok_or_else(|| io::Error::other("unknown filesystem"))
}

// What the names of claims on the filesystem of PATH begin with, or of those
// that count towards the quota of the worker's queue.
fn prefix(path: &Path, quota: bool) -> io::Result<String> {
    let kind = if quota { "queue-" } else { "" };
    Ok(format!("{}-{kind}", filesystem(path)?))
}

/// The space that transfers under way to the filesystem of PATH still need,
/// or those alone that count towards the QUOTA of the worker's queue.
pub fn claimed(path: &Path, quota: bool) -> u64 {
    ledger().map_or(0, |ledger| claimed_in(&ledger, path, quota))
}

fn claimed_in(ledger: &Path, path: &Path, quota: bool) -> u64 {
    let Ok(roles) = fs::read_dir(ledger) else {
        return 0;
    };
    let Ok(prefix) = prefix(path, quota) else {
        return 0;
    };
    roles
        .flatten()
        .filter_map(|role| fs::read_dir(role.path()).ok())
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        // The other role could have put anything here.
        .filter_map(|entry| open_job_file(&entry.path(), File::options().read(true)).ok())
        .filter(held)
        .filter_map(|file| Some(file.metadata().ok()?.len()))
        .fold(0, u64::saturating_add)
}

fn name(dest: &Path, key: &str) -> io::Result<String> {
    Ok(prefix(dest, dest.starts_with(crate::queue::DEFAULT_ROOT))? + key)
}

/// Space that a transfer to this host still needs.
pub struct Claim {
    file: File,
    size: u64,
    /// The claim's name, for the process that made it, which removes it.
    path: Option<PathBuf>,
}

impl Claim {
    /// Claim SIZE bytes on the filesystem of DEST for the transfer KEY until
    /// this is dropped. Returns None on a host without a place for claims.
    pub fn new(dest: &Path, key: &str, size: u64) -> Option<Self> {
        let dir = own(&ledger()?);
        if !dir.is_dir() {
            return None;
        }
        // The transfer can go on without a claim, as it did before there
        // were any.
        Self::new_in(&dir, dest, key, size)
            .inspect_err(|err| eprintln!("compute: cannot claim space for a transfer: {err}"))
            .ok()
    }

    fn new_in(dir: &Path, dest: &Path, key: &str, size: u64) -> io::Result<Self> {
        tidy(dir)?;
        let path = dir.join(name(dest, key)?);
        // Lock it before anyone can see it, or it would pass for a dead one.
        let new = dir.join(format!(".{key}"));
        let file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&new)?;
        lock(&file, F_OFD_SETLK, F_WRLCK)
            .and_then(|_| file.set_len(size))
            .and_then(|()| file.set_permissions(Permissions::from_mode(0o644)))
            .and_then(|()| fs::rename(&new, &path))
            .inspect_err(|_| {
                let _ = fs::remove_file(&new);
            })?;
        Ok(Self {
            file,
            size,
            path: Some(path),
        })
    }

    /// The claim that another process of this account holds for the transfer
    /// KEY to DEST, to note there what has arrived.
    pub fn of(dest: &Path, key: &str) -> Option<Self> {
        let path = own(&ledger()?).join(name(dest, key).ok()?);
        let file = File::options().write(true).open(path).ok()?;
        let size = file.metadata().ok()?.len();
        Some(Self {
            file,
            size,
            path: None,
        })
    }

    /// Note that BYTES have arrived.
    pub fn received(&self, bytes: u64) {
        // The length changes at once, so nobody reads half a number.
        let _ = self.file.set_len(self.size.saturating_sub(bytes));
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = fs::remove_file(path);
        }
    }
}

// Remove what crashed processes of this role left behind.
fn tidy(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let Ok(file) = open_job_file(&path, File::options().read(true)) else {
            continue;
        };
        let settled = file
            .metadata()?
            .modified()?
            .elapsed()
            .is_ok_and(|age| age > Duration::from_secs(60));
        if settled && !held(&file) {
            let _ = fs::remove_file(path);
        }
    }
    Ok(())
}

/// How often a sender says that it is still there.
const BEAT: Duration = Duration::from_secs(20);
/// How long it may stay silent before its claim lapses. A laptop that is
/// closed during an upload can leave its connection open for hours.
const SILENCE: Duration = Duration::from_secs(120);

/// Hold CLAIM for the sender on standard input until it closes that or falls
/// silent. ARRIVED tells how much of the transfer this host has by now, if
/// nobody else notes that.
pub fn hold(claim: &Claim, arrived: impl Fn() -> Option<u64>) {
    let (sender, beats) = mpsc::channel();
    thread::spawn(move || {
        let mut beat = [0; 64];
        while io::stdin().read(&mut beat).is_ok_and(|n| n > 0) && sender.send(()).is_ok() {}
    });
    while beats.recv_timeout(SILENCE).is_ok() {
        if let Some(bytes) = arrived() {
            claim.received(bytes);
        }
    }
}

/// A claim on another host, held until this is dropped.
pub struct Remote {
    child: Child,
    /// Ends the thread that says this process is still there.
    done: Option<mpsc::Sender<()>>,
    beats: Option<thread::JoinHandle<()>>,
}

impl Remote {
    /// Run CMD, which asks another host for space, with REQUEST on its
    /// standard input. Returns the host's answer, one line, too. A host from
    /// before claims answers alike, but holds nothing.
    pub fn ask(cmd: &mut Command, request: &str) -> io::Result<(String, Self)> {
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
        let input = child.stdin.take();
        let output = child.stdout.take();
        let (Some(mut input), Some(output)) = (input, output) else {
            return Err(io::Error::other("missing pipes"));
        };
        // A host from before claims may not read this.
        let _ = input.write_all(request.as_bytes());
        let (done, stop) = mpsc::channel();
        let beats = thread::spawn(move || {
            while stop.recv_timeout(BEAT) == Err(mpsc::RecvTimeoutError::Timeout)
                && input.write_all(b"\n").is_ok()
            {}
        });
        let remote = Self {
            child,
            done: Some(done),
            beats: Some(beats),
        };
        let mut answer = String::new();
        BufReader::new(output).read_line(&mut answer)?;
        Ok((answer, remote))
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        // This closes the connection's input, which ends the other side.
        drop(self.done.take());
        if let Some(beats) = self.beats.take() {
            let _ = beats.join();
        }
        // Usually the claim is gone a moment later. If other commands share
        // this SSH connection, it goes on without us until they are done.
        let deadline = Instant::now() + Duration::from_secs(2);
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "0123456789abcdef0123456789abcdef";

    fn scratch(name: &str) -> (PathBuf, PathBuf) {
        let ledger = std::env::temp_dir().join(format!("compute-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&ledger);
        let own = ledger.join("worker");
        fs::create_dir_all(&own).unwrap();
        fs::create_dir(ledger.join("scheduler")).unwrap();
        (ledger, own)
    }

    #[test]
    fn a_claim_counts_what_has_yet_to_arrive_while_it_is_held() {
        let (ledger, own) = scratch("claims");
        let other = KEY.replace('0', "f");
        let claimed = || claimed_in(&ledger, &ledger, false);
        assert_eq!(claimed(), 0);
        let first = Claim::new_in(&own, &ledger, KEY, 100).unwrap();
        // The other role's claims on the same filesystem count too.
        let second = Claim::new_in(&ledger.join("scheduler"), &ledger, &other, 30).unwrap();
        assert_eq!(claimed(), 130);
        first.received(60);
        assert_eq!(claimed(), 70);
        first.received(500);
        assert_eq!(claimed(), 30);
        // The quota covers only transfers to the worker's queue.
        assert_eq!(claimed_in(&ledger, &ledger, true), 0);
        // Those on another do not.
        assert_eq!(claimed_in(&ledger, Path::new("/proc"), false), 0);
        assert!(Claim::new_in(&own, &ledger, &other, u64::MAX).is_err());
        drop(first);
        drop(second);
        assert_eq!(fs::read_dir(&own).unwrap().count(), 0);
        fs::remove_dir_all(ledger).unwrap();
    }

    #[test]
    fn what_a_crash_leaves_behind_counts_for_nothing() {
        let (ledger, own) = scratch("dead-claims");
        let dead = own.join(name(&ledger, KEY).unwrap());
        let file = File::create(&dead).unwrap();
        file.set_len(1 << 40).unwrap();
        // Anyone who may read it can lock it against writers.
        let reader = File::open(&dead).unwrap();
        lock(&reader, F_OFD_SETLK, F_RDLCK).unwrap();
        assert_eq!(claimed_in(&ledger, &ledger, false), 0);
        tidy(&own).unwrap();
        assert!(dead.exists());
        let past = std::time::SystemTime::now() - Duration::from_secs(61);
        file.set_modified(past).unwrap();
        tidy(&own).unwrap();
        assert!(!dead.exists());
        fs::remove_dir_all(ledger).unwrap();
    }

    #[test]
    fn a_remote_claim_ends_with_its_sender() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "read -r first; echo \"$first\"; cat > /dev/null"]);
        let (answer, remote) = Remote::ask(&mut cmd, "5 6\n").unwrap();
        assert_eq!(answer, "5 6\n");
        let pid = remote.child.id();
        let there = || Path::new(&format!("/proc/{pid}")).exists();
        assert!(there());
        drop(remote);
        assert!(!there());
        // A host from before claims ends at once, and one that fails says
        // nothing.
        let (answer, _) = Remote::ask(&mut Command::new("true"), "x").unwrap();
        assert_eq!(answer, "");
    }
}
