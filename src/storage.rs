//! Probe the destination, not the process's current directory. Available blocks
//! already exclude filesystem reservations inaccessible to the queue user.
use crate::{queue::Submission, resources::Request};
use std::{io, path::Path, process::Command};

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
    // Symlinks must not lead past a margin.
    let actual = path.canonicalize()?;
    Ok(quota.min(headroom(
        &String::from_utf8_lossy(&result.stdout),
        margin(&actual, &crate::resources::policies(MARGIN))
            .or(crate::resources::policy("diskReserve"))
            .as_deref()
            .unwrap_or("0"),
    )?))
}

/// The setting for a directory with a margin of its own: that margin, then
/// the directory. It can occur more than once.
const MARGIN: &str = "diskReserveAt";

/// The margin of the innermost directory in MARGINS that holds PATH, which
/// has no symlinks, if any.
fn margin(path: &Path, margins: &[String]) -> Option<String> {
    margins
        .iter()
        .filter_map(|line| {
            let (margin, dir) = line.split_once(' ')?;
            Some((margin, Path::new(dir).canonicalize().unwrap_or(dir.into())))
        })
        .filter(|(_, dir)| path.starts_with(dir))
        .max_by_key(|(_, dir)| dir.components().count())
        .map(|(margin, _)| margin.to_owned())
}

/// The disk space a job needs, in bytes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Space {
    /// What it cannot start without, as far as its submitter told.
    pub firm: u64,
    /// What to keep for it beside other jobs. This counts images as large as
    /// its earlier runs suggest.
    pub likely: u64,
}

impl Space {
    /// The same with BYTES more, such as for inputs.
    pub fn plus(self, bytes: u64) -> Self {
        Self {
            firm: self.firm.saturating_add(bytes),
            likely: self.likely.saturating_add(bytes),
        }
    }
}

impl From<u64> for Space {
    fn from(bytes: u64) -> Self {
        Self {
            firm: bytes,
            likely: bytes,
        }
    }
}

/// The largest image of the job if it holds no more than REQUEST keeps for
/// it, or 0 if that is unknown or the job has no checkpoints.
fn image(job: &Submission, request: &Request) -> u64 {
    if job.interval == 0 {
        0
    } else {
        request.host_memory()
    }
}

/// The space a job may need: its request, the image it is writing and the
/// two complete ones kept to restore from.
pub fn budget(job: &Submission) -> Space {
    space(job, &job.request, 0)
}

/// The same for a job for which its worker keeps what KEPT says. If its last
/// good image takes PREVIOUS bytes, that already occupies blocks, so only its
/// replacement counts.
pub fn space(job: &Submission, kept: &Request, previous: u64) -> Space {
    let needed = |request: &Request| {
        let image = image(job, request);
        let images = if previous > 0 && job.interval != 0 {
            previous.max(image)
        } else {
            image.saturating_mul(3)
        };
        job.request.disk.saturating_add(images)
    };
    Space {
        firm: needed(&job.request.requested()),
        likely: needed(kept),
    }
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
    ask(host, worker, &[target])
}

/// How much space the result of job ID on worker HOST needs, without the
/// inputs it left alone if those will be LINKED. A worker from before this
/// ignores the second argument and counts everything.
pub fn result(host: &str, id: &str, linked: bool) -> Result<u64, Box<dyn std::error::Error>> {
    ask(host, true, &[id, CHANGED][..1 + usize::from(linked)])
}

/// Asks a worker's disk probe to leave out unchanged inputs.
pub const CHANGED: &str = "changed";

fn ask(host: &str, worker: bool, target: &[&str]) -> Result<u64, Box<dyn std::error::Error>> {
    let mut cmd = if worker {
        crate::scheduler::ssh(host)
    } else {
        let mut cmd = Command::new("ssh");
        cmd.args(["-T", "--", host, "compute"]);
        cmd
    };
    let out = cmd
        .arg(if worker {
            "queue-space"
        } else {
            "scheduler-space"
        })
        .args(target)
        .output()?;
    if !out.status.success() {
        return Err("remote disk probe failed".into());
    }
    Ok(std::str::from_utf8(&out.stdout)?.trim().parse()?)
}

/// Answer a peer about TARGET. CHANGED leaves out the inputs that a result
/// still holds as they came.
pub fn probe(target: &str, changed: bool) -> io::Result<u64> {
    let root = crate::queue::root();
    match target {
        // The same commitments as a claim. A running job may still write
        // its entire scratch and checkpoint budget.
        "queue" if !crate::queue::scheduling() => crate::queue::capacity(&root)
            .map(|capacity| capacity.disk)
            .map_err(|err| io::Error::other(err.to_string())),
        "queue" => available(&root),
        "store" => available(Path::new("/nix/store")),
        id if crate::queue::is_id(id) => {
            let dir = root.join(id);
            if !dir.join("result").exists() {
                return Err(io::Error::other("result unavailable"));
            }
            let work = if changed {
                crate::jobs::changed(&dir)
            } else {
                crate::jobs::size(&dir.join("work"))
            };
            if crate::queue::scheduling() {
                Ok(work)
            } else {
                Ok(work.saturating_add(crate::jobs::size(&dir.join("log")).saturating_mul(2)))
            }
        }
        _ => Err(io::Error::other("invalid disk probe")),
    }
}
/// The space that must be free to save JOB, whose last image takes PREVIOUS
/// bytes. What earlier runs suggest is no reason to go without a checkpoint.
pub fn to_save(job: &Submission, previous: u64) -> u64 {
    image(job, &job.request.requested()).max(previous)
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
    check(&actual, to_save(&job_data, previous))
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

    #[test]
    fn the_innermost_directory_sets_the_margin() {
        let margins = ["512 /srv", "auto /srv/media files/", "0 /nix"].map(String::from);
        let at = |path: &str| margin(Path::new(path), &margins);
        assert_eq!(at("/srv/queue").as_deref(), Some("512"));
        assert_eq!(at("/srv/media files/out").as_deref(), Some("auto"));
        assert_eq!(at("/nix/store").as_deref(), Some("0"));
        assert_eq!(at("/nixos"), None);
        assert_eq!(at("/var/lib/compute-queue"), None);
    }

    #[test]
    fn only_a_request_can_stop_a_checkpoint() {
        let job = std::env::temp_dir().join(format!("compute-room-{}", std::process::id()));
        let task = job.join("compute/jobs/task");
        let _ = std::fs::remove_dir_all(&job);
        std::fs::create_dir_all(&task).unwrap();
        let dump = |request: &str| {
            std::fs::write(job.join("command"), format!("3600 {request}\0true\0")).unwrap();
            checkpoint(&task)
        };
        let guess = dump("expected-cpus=1 expected-memory=8191T");
        let asked = dump("memory=8191T");
        std::fs::remove_dir_all(&job).unwrap();
        guess.unwrap();
        assert!(asked.is_err());
    }
}
