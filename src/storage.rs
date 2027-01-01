//! Probe the destination, not the process's current directory. Available blocks
//! already exclude filesystem reservations inaccessible to the queue user.
use crate::room::{self, Claim, Remote};
use crate::{queue::Submission, resources::Request};
use std::{
    collections::HashMap,
    io::{self, BufRead, Write},
    path::Path,
    process::{Command, Stdio},
};

/// What STATS leave free beyond the reserve in POLICY, or beyond its given PART.
fn headroom(stats: &str, policy: &str, part: u64) -> io::Result<u64> {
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
    Ok(free.saturating_sub(reserve / part))
}

pub fn available(path: &Path) -> io::Result<u64> {
    let (quota, disk) = limits(path, 1)?;
    Ok(quota.min(disk))
}

/// Whether half of the reserve at PATH is gone too. An image may take some of
/// the reserve rather than stay unfinished, since that would take it for good.
pub fn exhausted(path: &Path) -> bool {
    limits(path, 2).is_ok_and(|(quota, disk)| quota.min(disk) == 0)
}

// What the queue's quota leaves at PATH, if that lies in the queue, and what
// its filesystem does, beyond the given PART of the reserve.
fn limits(path: &Path, part: u64) -> io::Result<(u64, u64)> {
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
            .saturating_sub((limit / 20).min(64 << 20) / part)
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
    let disk = headroom(
        &String::from_utf8_lossy(&result.stdout),
        margin(&actual, &crate::resources::policies(MARGIN))
            .or(crate::resources::policy("diskReserve"))
            .as_deref()
            .unwrap_or("0"),
        part,
    )?;
    Ok((quota, disk))
}

/// The mount table's line for the mount that holds PATH.
pub fn mount(path: &Path) -> io::Result<String> {
    use std::os::fd::AsRawFd;
    let dir = std::fs::File::open(path)?;
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", dir.as_raw_fd()))?;
    let unknown = || io::Error::other("unknown mount");
    let id = info
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .ok_or_else(unknown)?
        .trim();
    std::fs::read_to_string("/proc/self/mountinfo")?
        .lines()
        .find(|line| line.split_whitespace().next() == Some(id))
        .map(str::to_owned)
        .ok_or_else(unknown)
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
    /// What to keep for it beside other jobs. This counts files and images as
    /// large as its earlier runs suggest.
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
    space(job, &job.request, 0, 0)
}

/// The same for a job for which its worker keeps what KEPT says. If its
/// last good image takes PREVIOUS bytes, then that and any other of the SAVED
/// ones already occupy blocks, so only later ones count. The job can go on
/// with room for one more. Older hooks save only one, in place, which keeps
/// too much for their jobs.
pub fn space(job: &Submission, kept: &Request, previous: u64, saved: usize) -> Space {
    let needed = |request: &Request, more: u64| {
        let image = image(job, request);
        let images = if previous > 0 && job.interval != 0 {
            previous.max(image).saturating_mul(more)
        } else {
            image.saturating_mul(3)
        };
        request.scratch().saturating_add(images)
    };
    Space {
        firm: needed(&job.request.requested(), 1),
        likely: needed(kept, if saved < 2 { 2 } else { 1 }),
    }
}

/// Fail unless PATH has more than BYTES free now. What goes on writing there
/// asks this with 0, whatever transfers have claimed: they were let in beside
/// it, and it must not make way for them.
pub fn check(path: &Path, bytes: u64) -> io::Result<()> {
    enough(path, available(path)?, bytes)
}

/// Fail unless the filesystem of PATH has room for BYTES beside the transfers
/// under way.
pub fn check_beside(path: &Path, bytes: u64) -> io::Result<()> {
    enough(path, vacant(path)?, bytes)
}

fn enough(path: &Path, free: u64, bytes: u64) -> io::Result<()> {
    if free <= bytes {
        return Err(io::Error::other(format!(
            "insufficient disk space at {} (need {bytes} bytes plus reserve)",
            path.display()
        )));
    }
    Ok(())
}

/// The space at PATH that no transfer under way still needs.
pub fn vacant(path: &Path) -> io::Result<u64> {
    let (quota, disk) = limits(path, 1)?;
    let rest = disk.saturating_sub(room::claimed(path, false));
    Ok(match quota {
        u64::MAX => rest,
        quota => rest.min(quota.saturating_sub(room::claimed(path, true))),
    })
}

/// Claim BYTES at PATH for the transfer KEY to this host, or fail.
pub fn admit(path: &Path, key: &str, bytes: u64) -> io::Result<Option<Claim>> {
    let (free, claim) = claim(path, key, bytes, || vacant(path))?;
    enough(path, free, bytes)?;
    Ok(claim)
}

// The space at PATH that FREE finds, and a claim to BYTES of it for the
// transfer KEY if it has as much.
fn claim(
    path: &Path,
    key: &str,
    bytes: u64,
    free: impl FnOnce() -> io::Result<u64>,
) -> io::Result<(u64, Option<Claim>)> {
    let key = crate::scheduler::token(key).map_err(|err| io::Error::other(err.to_string()))?;
    let others = room::claimed(path, false);
    let free = free()?;
    if bytes == 0 || free <= bytes {
        return Ok((free, None));
    }
    let Some(claim) = Claim::new(path, key, bytes) else {
        return Ok((free, None));
    };
    // Another transfer can have claimed space since. Of two at the same
    // moment at least one sees the other, and in the worst case both do.
    let since = room::claimed(path, false)
        .saturating_sub(bytes)
        .saturating_sub(others);
    let free = free.saturating_sub(since);
    Ok((free, (free > bytes).then_some(claim)))
}

/// Asks for space for a transfer and to keep it free meanwhile. The
/// transfer's key and size in bytes follow.
pub const HOLD: &str = "hold";

/// Claim BYTES in the queue of HOST for the upload KEY, or fail. Only the
/// peer knows its configured reserve and which filesystem backs the
/// destination. A host from before claims only says how much it has.
///
/// If the upload may resemble inputs that HOST finds by the name HELD, also
/// have it set those aside, and return whether it did. An older host only says
/// how much space it has then.
pub fn hold(
    host: &str,
    worker: bool,
    key: &str,
    bytes: u64,
    held: Option<&str>,
) -> Result<(Remote, bool), Box<dyn std::error::Error>> {
    let mut cmd = prober(host, worker);
    cmd.args(["queue", HOLD, key, &bytes.to_string()])
        .args(held);
    let (answer, remote) = Remote::ask(&mut cmd, "")?;
    let mut words = answer.split_whitespace();
    let free: u64 = words
        .next()
        .and_then(|word| word.parse().ok())
        .ok_or("remote disk probe failed")?;
    if free <= bytes {
        return Err("insufficient disk space for input".into());
    }
    Ok((remote, words.next() == Some(BASIS)))
}

/// Follows the free space in the answer of a host that has set inputs aside
/// for an upload to go by.
const BASIS: &str = "basis";

/// How much space the result of job ID on worker HOST needs, without the
/// inputs it left alone if those will be LINKED. A worker from before this
/// ignores the second argument and counts everything.
pub fn result(host: &str, id: &str, linked: bool) -> Result<u64, Box<dyn std::error::Error>> {
    ask(host, true, &[id, CHANGED][..1 + usize::from(linked)])
}

/// How much space the collected result of job ID on the scheduler HOST needs.
pub fn collected(host: &str, id: &str) -> Result<u64, Box<dyn std::error::Error>> {
    ask(host, false, &[id])
}

/// Asks a worker's disk probe to leave out unchanged inputs.
pub const CHANGED: &str = "changed";

/// Asks for the space in the store and how much of it a closure needs, and
/// to keep that free for the transfer whose key follows. The closure's paths
/// come on standard input, one to a line after its size in bytes, up to an
/// empty line.
pub const CLOSURE: &str = "closure";

/// The free space in HOST's Nix store, and the bytes of CLOSURE, store paths
/// with their sizes, that it lacks and now keeps free. A host from before
/// this leaves out the second number, and then needs everything.
pub fn store(
    host: &str,
    worker: bool,
    closure: &[(u64, String)],
) -> Result<(u64, u64, Remote), Box<dyn std::error::Error>> {
    let mut list: String = closure
        .iter()
        .map(|(size, path)| format!("{size} {path}\n"))
        .collect();
    list.push('\n');
    let mut cmd = prober(host, worker);
    cmd.args(["store", CLOSURE, &crate::transfer::upload_token()?]);
    let (answer, remote) = Remote::ask(&mut cmd, &list)?;
    let mut numbers = answer.split_whitespace().map(str::parse);
    let free = numbers.next().ok_or("remote disk probe failed")??;
    let missing = match numbers.next() {
        Some(missing) => missing?,
        None => closure.iter().map(|(size, _)| size).sum(),
    };
    Ok((free, missing, remote))
}

/// Answer a peer's disk probe for TARGET with the OPTIONS it gave.
pub fn answer(target: &str, options: &[&str]) -> io::Result<()> {
    match (target, options) {
        ("queue", [HOLD, key, bytes, held @ ..]) => {
            let bytes = bytes.parse().map_err(io::Error::other)?;
            let root = crate::queue::root();
            let (free, claim) = claim(&root, key, bytes, || probe(target, false))?;
            // Without these, the sender sends everything.
            let found = free > bytes
                && held.first().is_some_and(|name| {
                    crate::offer::set_aside(&root, name, key, bytes, free).unwrap_or_else(|err| {
                        // cp names each file that it misses.
                        let err = err.to_string();
                        let why = err.lines().next().unwrap_or_default();
                        eprintln!("compute: cannot compare the input with an earlier one: {why}");
                        false
                    })
                });
            let basis = if found { BASIS } else { "" };
            // The sender may have left while this copied.
            let answered = writeln!(io::stdout(), "{free} {basis}");
            if answered.is_ok()
                && let Some(claim) = &claim
            {
                // The process that receives the upload notes what arrives.
                room::hold(claim, || None);
            }
            // The upload has ended, perhaps too early for anyone else to
            // remove what was copied for it. On the scheduler those are links,
            // which it syncs first.
            let ended = claim.is_some() || answered.is_err();
            if found && ended && !crate::queue::scheduling() {
                crate::offer::discard(key).map_err(|err| io::Error::other(err.to_string()))?;
            }
            answered?;
        }
        ("store", [CLOSURE, key @ ..]) => {
            let closure = read_closure(io::stdin().lock())?;
            let bytes = missing(&closure)?;
            let store = Path::new(STORE);
            let (free, claim) = match key {
                [key] => claim(store, key, bytes, || vacant(store))?,
                _ => (vacant(store)?, None),
            };
            println!("{free} {bytes}");
            if let Some(claim) = claim {
                room::hold(&claim, || {
                    Some(bytes.saturating_sub(missing(&closure).ok()?))
                });
            }
        }
        _ => println!("{}", probe(target, options == [CHANGED])?),
    }
    Ok(())
}

const STORE: &str = "/nix/store";

// The size of the paths of CLOSURE that this host's store lacks.
fn missing(closure: &HashMap<String, u64>) -> io::Result<u64> {
    let paths: Vec<_> = closure.keys().collect();
    let mut missing = 0u64;
    for some in paths.chunks(1000) {
        let out = Command::new("nix-store")
            .args(["--check-validity", "--print-invalid"])
            .args(some)
            .stdin(Stdio::null())
            .stderr(Stdio::inherit())
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other("cannot tell which store paths exist"));
        }
        missing = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|path| closure.get(path))
            .fold(missing, |sum, size| sum.saturating_add(*size));
    }
    Ok(missing)
}

fn read_closure(list: impl BufRead) -> io::Result<HashMap<String, u64>> {
    let mut closure = HashMap::new();
    for line in list.lines() {
        let line = line?;
        if line.is_empty() {
            break;
        }
        let (size, path) = line
            .split_once(' ')
            .filter(|(_, path)| is_store_path(path))
            .and_then(|(size, path)| Some((size.parse().ok()?, path)))
            .ok_or_else(|| io::Error::other("invalid closure"))?;
        closure.insert(path.to_owned(), size);
    }
    Ok(closure)
}

fn is_store_path(path: &str) -> bool {
    path.strip_prefix("/nix/store/").is_some_and(|name| {
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-._?=".contains(&b))
    })
}

// The start of a disk probe on a worker or scheduler.
fn prober(host: &str, worker: bool) -> Command {
    if worker {
        let mut cmd = crate::scheduler::ssh(host);
        cmd.arg("queue-space");
        return cmd;
    }
    let mut cmd = Command::new("ssh");
    cmd.args(["-T", "--", host, "compute", "scheduler-space"]);
    cmd
}

fn ask(host: &str, worker: bool, target: &[&str]) -> Result<u64, Box<dyn std::error::Error>> {
    let out = prober(host, worker).args(target).output()?;
    if !out.status.success() {
        return Err("remote disk probe failed".into());
    }
    Ok(std::str::from_utf8(&out.stdout)?.trim().parse()?)
}

// The answer to a probe for TARGET. CHANGED leaves out the inputs that a
// result still holds as they came.
fn probe(target: &str, changed: bool) -> io::Result<u64> {
    let root = crate::queue::root();
    match target {
        // The same commitments as a claim. A running job may still write
        // its entire scratch and checkpoint budget.
        "queue" if !crate::queue::scheduling() => crate::queue::capacity(&root)
            .map(|capacity| capacity.disk)
            .map_err(|err| io::Error::other(err.to_string())),
        "queue" => vacant(&root),
        "store" => vacant(Path::new(STORE)),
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
            headroom("4096 1000000 500000", "auto", 1).unwrap(),
            450000 * 4096
        );
        assert_eq!(
            headroom("4096 1000000 500000", "auto", 2).unwrap(),
            475000 * 4096
        );
        assert_eq!(headroom("4096 1000 1", "auto", 1).unwrap(), 0);
        assert_eq!(headroom("4096 1000 300", "1", 1).unwrap(), 44 * 4096);
        assert!(headroom("0 x", "0", 1).is_err());
        available(Path::new(".")).unwrap();
    }

    #[test]
    fn a_closure_names_only_store_paths() {
        let read = |list: &str| read_closure(list.as_bytes());
        let closure = read("5 /nix/store/a-b+c_1.2?=\n7 /nix/store/d\n\nignored").unwrap();
        assert_eq!(closure.len(), 2);
        assert_eq!(closure["/nix/store/d"], 7);
        assert!(read("").unwrap().is_empty());
        for bad in [
            "5 --option",
            "5 /etc/passwd",
            "5 /nix/store/",
            "5 /nix/store/a/b",
            "x /nix/store/a",
            "/nix/store/a",
        ] {
            assert!(read(bad).is_err(), "{bad}");
        }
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
