//! Keep every process a queued job starts below the drain, so the whole job
//! can be suspended or killed. DMTCP daemonizes its coordinator, which would
//! otherwise be adopted by init and escape a walk of the process tree. On a
//! CRIU worker, compute-keeper is the drain's child and CRIU jobs are its
//! wardens' children, so they stay below the drain too.
use std::collections::HashMap;
use std::ffi::{c_int, c_ulong};
use std::fs;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, ExitStatus};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

unsafe extern "C" {
    fn prctl(option: c_int, ...) -> c_int;
    fn kill(pid: c_int, signal: c_int) -> c_int;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
}

const PR_SET_CHILD_SUBREAPER: c_int = 36;
const WNOHANG: c_int = 1;
pub const SIGKILL: c_int = 9;
pub const SIGCONT: c_int = 18;
pub const SIGSTOP: c_int = 19;

static SPARED: AtomicI32 = AtomicI32::new(0);

/// Leave PID, the drain's compute-keeper, out of everything this process
/// signals or waits for below it. The CRIU jobs it starts still count.
pub fn spare(pid: u32) {
    SPARED.store(pid as c_int, Ordering::Relaxed);
}

pub fn adopt_orphans() -> io::Result<()> {
    // SAFETY: PR_SET_CHILD_SUBREAPER takes one integer argument.
    if unsafe { prctl(PR_SET_CHILD_SUBREAPER, 1 as c_ulong) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

// The state and parent of PID, unless it has vanished. One whose main thread
// has ended looks like a zombie, but lives on in its other threads.
fn stat(pid: c_int) -> Option<(u8, c_int)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name is parenthesized and may contain spaces or parentheses.
    let (_, rest) = stat.rsplit_once(')')?;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.as_bytes()[0];
    let parent = fields.next()?.parse().ok()?;
    let threads: u32 = fields.nth(15)?.parse().ok()?;
    let state = if state == b'Z' && threads > 1 {
        b'S'
    } else {
        state
    };
    Some((state, parent))
}

/// Whether PID is a child of this process. Its PID cannot be reused until
/// this process collects it.
pub fn is_child(pid: u32) -> bool {
    stat(pid as c_int).is_some_and(|(_, parent)| parent as u32 == std::process::id())
}

// Process IDs and states below ROOT. Entries can vanish while we scan.
fn descendants_of(root: c_int) -> io::Result<Vec<(c_int, u8)>> {
    let mut children: HashMap<c_int, Vec<(c_int, u8)>> = HashMap::new();
    for entry in fs::read_dir("/proc")? {
        let Ok(pid) = entry?.file_name().to_string_lossy().parse::<c_int>() else {
            continue;
        };
        if let Some((state, parent)) = stat(pid) {
            children.entry(parent).or_default().push((pid, state));
        }
    }
    let spared = SPARED.load(Ordering::Relaxed);
    let mut found = Vec::new();
    let mut parents = vec![root];
    while let Some(parent) = parents.pop() {
        for &(pid, state) in children.get(&parent).into_iter().flatten() {
            if pid != spared {
                found.push((pid, state));
            }
            parents.push(pid);
        }
    }
    Ok(found)
}

fn descendants() -> io::Result<Vec<(c_int, u8)>> {
    descendants_of(std::process::id() as c_int)
}

/// ROOT and every live process below it.
pub fn tree(root: u32) -> io::Result<Vec<u32>> {
    let mut pids = vec![root];
    for (pid, state) in descendants_of(root as c_int)? {
        if state != b'Z' {
            pids.push(pid as u32);
        }
    }
    Ok(pids)
}

/// Used by compute-keeper, which signals a CRIU job for its supervisor.
#[allow(dead_code)]
pub fn signal(pids: &[u32], signal: c_int) {
    for &pid in pids {
        // SAFETY: kill has no memory effects. A vanished process returns ESRCH.
        unsafe { kill(pid as c_int, signal) };
    }
}

/// Collect exited children without blocking, and return the status of PID if
/// it was among them. A subreaper also collects orphans this way. Used by
/// compute-keeper.
#[allow(dead_code)]
pub fn reap_until(pid: u32) -> Option<ExitStatus> {
    let mut found = None;
    loop {
        let mut status = 0;
        // SAFETY: status points to a live integer.
        let reaped = unsafe { waitpid(-1, &mut status, WNOHANG) };
        if reaped <= 0 {
            return found;
        }
        if reaped as u32 == pid {
            found = Some(ExitStatus::from_raw(status));
        }
    }
}

pub fn signal_all(signal: c_int) -> io::Result<()> {
    for (pid, state) in descendants()? {
        if state != b'Z' {
            // SAFETY: kill has no memory effects. A vanished process returns ESRCH.
            unsafe { kill(pid, signal) };
        }
    }
    Ok(())
}

/// Collect adopted orphans that have exited while the job runs, but never
/// SPARED, such as the job's own process, whose status Child::wait needs.
/// DMTCP leaves its image compressor here after every checkpoint, and each
/// uncollected one holds a PID and counts against the unit's task limit.
pub fn reap_orphans(spared: &[u32]) -> io::Result<()> {
    for task in fs::read_dir("/proc/self/task")? {
        let Ok(children) = fs::read_to_string(task?.path().join("children")) else {
            continue;
        };
        for pid in children
            .split_whitespace()
            .filter_map(|p| p.parse::<c_int>().ok())
        {
            if !spared.contains(&(pid as u32)) && stat(pid).is_some_and(|(state, _)| state == b'Z')
            {
                // SAFETY: a null status pointer is allowed.
                unsafe { waitpid(pid, std::ptr::null_mut(), WNOHANG) };
            }
        }
    }
    Ok(())
}

/// Collect adopted orphans. Call only after waiting for the job's own child.
pub fn reap() {
    // SAFETY: a null status pointer is allowed.
    while unsafe { waitpid(-1, std::ptr::null_mut(), WNOHANG) } > 0 {}
}

pub fn kill_all(child: &mut Child) -> io::Result<ExitStatus> {
    signal_all(SIGKILL)?;
    let status = child.wait()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        reap();
        let alive = descendants()?;
        if alive.is_empty() {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other("job processes survived SIGKILL"));
        }
        signal_all(SIGKILL)?;
        std::thread::sleep(Duration::from_millis(20));
    }
}
