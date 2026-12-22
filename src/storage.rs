//! Probe the destination, not the process's current directory. Available blocks
//! already exclude filesystem reservations inaccessible to the queue user.
use std::{io, os::unix::process::CommandExt, path::Path, process::Command};

fn headroom(stats: &str, policy: &str) -> io::Result<u64> {
    let mut fields = stats.split_whitespace().map(str::parse::<u64>);
    let mut next = || {
        fields
            .next()
            .and_then(Result::ok)
            .ok_or_else(|| io::Error::other("invalid filesystem statistics"))
    };
    let unit = next()?;
    let total = unit.saturating_mul(next()?);
    let free = unit.saturating_mul(next()?);
    let reserve = match policy {
        "auto" => (total / 20).clamp(64 << 20, 8 << 30),
        s => s
            .parse::<u64>()
            .map_err(io::Error::other)?
            .saturating_mul(1 << 20),
    };
    Ok(free.saturating_sub(reserve))
}

pub fn available(path: &Path) -> io::Result<u64> {
    let on_queue = path.starts_with(crate::queue::DEFAULT_ROOT);
    let quota = if on_queue && crate::resources::policy("qgroup").is_some_and(|s| !s.is_empty()) {
        let counter = |name: &str| -> io::Result<u64> {
            std::fs::read_to_string(Path::new("/run/compute-quota/group").join(name))?
                .trim()
                .parse()
                .map_err(io::Error::other)
        };
        // Leave room inside the quota for metadata and durable receipts.
        let limit = counter("max_referenced")?;
        limit
            .saturating_sub(counter("referenced")?)
            .saturating_sub((limit / 20).min(64 << 20))
    } else {
        u64::MAX
    };
    let mut cmd = Command::new("stat");
    // SAFETY: only syscalls before exec, including on CRIU workers.
    unsafe {
        cmd.pre_exec(crate::caps::drop_all);
    }
    let result = cmd
        .args(["-f", "-c", "%S %b %a", "--"])
        .arg(path)
        .output()?;
    if !result.status.success() {
        return Err(io::Error::other(format!(
            "cannot measure {}",
            path.display()
        )));
    }
    Ok(quota.min(headroom(
        &String::from_utf8_lossy(&result.stdout),
        crate::resources::policy("diskReserve")
            .as_deref()
            .unwrap_or("0"),
    )?))
}

// Disk is additional output/scratch space. For checkpointable jobs keep room
// for a published generation and its replacement. Unspecified sizes are unknown.
pub fn image(job: &crate::queue::Submission) -> u64 {
    if job.interval == 0 {
        0
    } else {
        job.request.memory.saturating_add(job.request.vram)
    }
}
pub fn budget(job: &crate::queue::Submission) -> u64 {
    job.request
        .disk
        .saturating_add(image(job).saturating_mul(2))
}
// Advertise the same conservative commitments as the launch lock. A
// running job may still write its entire scratch and checkpoint budget.
pub fn uncommitted(root: &Path) -> io::Result<u64> {
    let mut left = available(root)?;
    let pending = root.join("pending");
    let guard = std::fs::File::open(&pending)?;
    guard.lock_shared()?;
    for id in crate::queue::ids(&pending)? {
        let dir = root.join(id);
        let lock = std::fs::File::open(&dir)?;
        if let Err(std::fs::TryLockError::WouldBlock) = lock.try_lock()
            && dir.join("cores").exists()
        {
            let command = crate::queue::read_job_file(&dir.join("command"))?;
            let job =
                crate::queue::decode(&command).map_err(|e| io::Error::other(e.to_string()))?;
            left = left.saturating_sub(budget(&job));
        }
    }
    Ok(left)
}

pub fn check(path: &Path, bytes: u64) -> io::Result<()> {
    if available(path)? <= bytes {
        return Err(io::Error::other(format!(
            "insufficient disk space at {} (need {bytes} bytes plus reserve)",
            path.display()
        )));
    }
    Ok(())
}

// Called by the client and dispatcher. Only the peer knows its configured
// reserve and which filesystem backs the destination.
pub fn remote(host: &str, worker: bool, target: &str) -> Result<u64, Box<dyn std::error::Error>> {
    let mut cmd = if worker {
        crate::scheduler::ssh(host)
    } else {
        let mut cmd = Command::new("ssh");
        cmd.args(["-T", "--", host, "compute"]);
        cmd
    };
    let out = cmd
        .args([
            if worker {
                "queue-space"
            } else {
                "scheduler-space"
            },
            target,
        ])
        .output()?;
    if !out.status.success() {
        return Err("remote disk probe failed".into());
    }
    Ok(std::str::from_utf8(&out.stdout)?.trim().parse()?)
}

pub fn probe(target: &str) -> io::Result<u64> {
    let root = crate::queue::root();
    match target {
        "queue" if !crate::queue::scheduling() => uncommitted(&root),
        "queue" => available(&root),
        "store" => available(Path::new("/nix/store")),
        id if crate::queue::is_id(id) => {
            let dir = root.join(id);
            if !dir.join("result").exists() {
                return Err(io::Error::other("result unavailable"));
            }
            let work = crate::jobs::size(&dir.join("work"));
            if crate::queue::scheduling() {
                Ok(work)
            } else {
                Ok(work.saturating_add(crate::jobs::size(&dir.join("log")).saturating_mul(2)))
            }
        }
        _ => Err(io::Error::other("invalid disk probe")),
    }
}
pub fn checkpoint(images: &Path) -> io::Result<()> {
    let actual = images.canonicalize()?;
    let job = actual
        .ancestors()
        .nth(3)
        .ok_or_else(|| io::Error::other("invalid checkpoint directory"))?;
    let command = crate::queue::read_job_file(&job.join("command"))?;
    let job_data = crate::queue::decode(&command).map_err(|e| io::Error::other(e.to_string()))?;
    let (previous, _) = crate::jobs::checkpoint(job);
    check(&actual, image(&job_data).max(previous))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn budget_is_in_bytes_and_saturates() {
        assert_eq!(
            headroom("4096 1000000 500000", "auto").unwrap(),
            450000 * 4096
        );
        assert_eq!(headroom("4096 1000 1", "auto").unwrap(), 0);
        assert_eq!(headroom("4096 1000 300", "1").unwrap(), 44 * 4096);
        assert!(headroom("0 x", "0").is_err());
        available(Path::new(".")).unwrap();
    }
}
