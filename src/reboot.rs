//! Reboot a worker for an update once its jobs allow it.
//!
//! The worker drains meanwhile, but only waits for the jobs that a reboot
//! would lose. Those with checkpoints are saved by the shutdown itself and
//! go on after the boot. The drain is a lease in the queue, which names the
//! boot it is for and which this process keeps renewing. So it ends by
//! itself once the machine has rebooted or this process is gone, and it
//! leaves someone's own pause or drain alone.
use std::collections::HashMap;
use std::error::Error;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::hours::Hours;
use crate::queue;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// The lease, in the queue's root: a boot ID, when it ends on CLOCK_MONOTONIC,
/// in microseconds, and the phase.
pub const REBOOTING: &str = "rebooting";
/// In the directory of a job that the reboot ends for good: the boot ID
/// before it and when it began, in seconds since the epoch.
pub const LOST: &str = "lost_at_reboot";
/// How long the drain outlasts this process.
const LEASE: Duration = Duration::from_secs(120);
/// How long the shutdown itself may take, as with CRIU jobs to save.
const LEAVING: Duration = Duration::from_secs(1200);
/// How long after the reboot began the machine may come back from it.
const BACK: u64 = 3600;
/// How long a job may take to save its first checkpoint before it is asked
/// for one again.
const AGAIN: Duration = Duration::from_secs(600);
const UPGRADING: &str = "Waiting for an upgrade to finish";
const BOOTED: &str = "/run/booted-system";
/// The parts of a NixOS system that only a reboot replaces.
const PARTS: [&str; 3] = ["initrd", "kernel", "kernel-modules"];

pub fn boot_id() -> Option<String> {
    let id = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    Some(id.trim().to_owned())
}

/// What a worker that reboots for an update does now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Phase {
    /// It waits for the jobs that the reboot would lose.
    Waiting,
    /// It goes down.
    Leaving,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Leaving => "leaving",
        }
    }
}

/// The phase of LEASE, if it holds during the boot BOOT at NOW.
fn holds(lease: &str, boot: &str, now: u64) -> Option<Phase> {
    let mut fields = lease.split_whitespace();
    let same = fields.next()? == boot;
    let until: u64 = fields.next()?.parse().ok()?;
    let name = fields.next()?;
    [Phase::Waiting, Phase::Leaving]
        .into_iter()
        .find(|phase| same && now < until && phase.name() == name)
}

/// Whether only a reboot would replace the system BOOTED with INSTALLED. As
/// nixos-upgrade does, compare where the parts link to.
fn differs(installed: &Path, booted: &Path) -> bool {
    let parts = |system: &Path| PARTS.map(|part| fs::read_link(system.join(part)).ok());
    let installed = parts(installed);
    installed.iter().any(Option::is_some) && installed != parts(booted)
}

/// Whether the worker in ROOT is about to reboot, and starts nothing that a
/// reboot would lose.
pub fn phase(root: &Path) -> Option<Phase> {
    let lease = fs::read_to_string(root.join(REBOOTING)).ok()?;
    holds(&lease, &boot_id()?, crate::clock::monotonic_us().ok()?)
}

pub fn pending(root: &Path) -> bool {
    phase(root).is_some()
}

fn renew(root: &Path, phase: Phase, lease: Duration) -> Result<()> {
    let boot = boot_id().ok_or("cannot read the boot ID")?;
    let until = crate::clock::monotonic_us()? + lease.as_micros() as u64;
    let lease = format!("{boot} {until} {}\n", phase.name());
    queue::publish(root, REBOOTING, lease.as_bytes())?;
    Ok(())
}

/// End the drain, if there is one, under the pending lock, unless the worker
/// already goes down. Returns the phase that it found.
pub fn call_off(root: &Path) -> io::Result<Option<Phase>> {
    let was = phase(root);
    if was == Some(Phase::Leaving) {
        return Ok(was);
    }
    match fs::remove_file(root.join(REBOOTING)) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        other => other.map(|()| was),
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Whether the MARK of a lost job shows that the boot BOOT, which began at
/// BOOTED, is the one that followed. A reboot that never came can leave the
/// mark behind, and a much later crash would not be its fault. So a job that
/// is still paused when the machine reboots once more loses its explanation.
fn followed(mark: &str, boot: &str, booted: u64) -> bool {
    mark.split_once(' ').is_some_and(|(id, left)| {
        id != boot
            && left
                .trim()
                .parse::<u64>()
                .is_ok_and(|left| booted <= left + BACK)
    })
}

/// Whether the job in DIR was lost because the worker rebooted for an update.
pub fn lost(dir: &Path) -> bool {
    let mark = crate::jobs::read(dir, LOST);
    !mark.is_empty()
        && boot_id()
            .zip(crate::power::booted())
            .is_some_and(|(boot, booted)| followed(&mark, &boot, booted))
}

/// What `queue-reboot` was asked to do.
#[derive(Default)]
struct Plan {
    /// How long to wait for jobs that the reboot would lose.
    deadline: Option<Duration>,
    /// When the worker may drain and reboot.
    window: Option<Hours>,
    /// The installed system, if only one that needs a reboot is a reason.
    system: Option<PathBuf>,
    /// The unit that installs the system. A reboot must not interrupt it.
    after: Option<String>,
}

/// What the unit that installs the system does now.
#[derive(Debug, PartialEq)]
enum Upgrade {
    Idle,
    Running,
    /// The bootloader may still have the old system.
    Failed,
}

/// How switch-to-configuration exits once the bootloader has the new system:
/// if it could not activate that, if a unit then failed, and if only a reboot
/// can activate it.
const INSTALLED: [&str; 3] = ["2", "4", "100"];

impl Upgrade {
    /// Read what `systemctl show` says of the unit, given when the system's
    /// profile was last SET, in seconds since the epoch. A build that fails
    /// can exit alike, but only after that does the bootloader's turn come.
    fn read(properties: &str, set: Option<u64>) -> Self {
        let property = |name: &str| {
            properties
                .lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
        };
        let installed = || {
            let started = property("ExecMainStartTimestamp")?.strip_prefix('@')?;
            let exited = property("ExecMainCode")? == "1";
            let code = property("ExecMainStatus")?;
            Some(exited && INSTALLED.contains(&code) && set? >= started.parse().ok()?)
        };
        match property("ActiveState") {
            Some("active" | "inactive") => Self::Idle,
            Some("failed") if installed() == Some(true) => Self::Idle,
            Some("failed") => Self::Failed,
            // A oneshot unit is activating for as long as it runs. Ask again
            // if systemd did not answer.
            _ => Self::Running,
        }
    }
}

impl Plan {
    fn parse(args: &[String]) -> Result<Self> {
        let mut plan = Self::default();
        for option in args.chunks(2) {
            match option {
                [name, value] if name == "--deadline" => {
                    plan.deadline = Some(Duration::from_secs(crate::jobs::seconds(value)?));
                }
                [name, value] if name == "--window" => {
                    plan.window = Some(Hours::window(value).ok_or("invalid window")?);
                }
                [name, value] if name == "--system" => plan.system = Some(value.into()),
                [name, value] if name == "--after" => plan.after = Some(value.clone()),
                _ => {
                    return Err("usage: compute queue-reboot [--deadline DURATION] \
                         [--window HH:MM-HH:MM] [--system PATH] [--after UNIT]"
                        .into());
                }
            }
        }
        Ok(plan)
    }

    /// Whether there still is a reason to reboot. Someone can go back to the
    /// running system at any time.
    fn needed(&self) -> bool {
        self.system
            .as_ref()
            .is_none_or(|system| differs(system, Path::new(BOOTED)))
    }

    fn upgrade(&self) -> Upgrade {
        let Some(unit) = &self.after else {
            return Upgrade::Idle;
        };
        let output = Command::new("systemctl")
            .args(["show", "--timestamp=unix", unit])
            .arg("--property=ActiveState,ExecMainCode,ExecMainStatus,ExecMainStartTimestamp")
            .stderr(Stdio::inherit())
            .output()
            .map_or_else(|_| Vec::new(), |output| output.stdout);
        let set = || {
            let link = self.system.as_ref()?.symlink_metadata().ok()?;
            let since = link.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
            Some(since.as_secs())
        };
        Upgrade::read(&String::from_utf8_lossy(&output), set())
    }
}

/// `queue-reboot`: drain the worker until no job would be lost. Returns
/// whether it may reboot now, or false if someone resumed it instead or it
/// needs no reboot.
pub fn prepare(args: &[String]) -> Result<bool> {
    let plan = Plan::parse(args)?;
    let root = queue::root();
    let poll = Duration::from_secs(
        std::env::var("COMPUTE_REBOOT_POLL")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(5),
    );
    let mut outside = false;
    let mut busy = false;
    loop {
        // An upgrade that runs now may change whether it is needed.
        match plan.upgrade() {
            Upgrade::Idle => busy = false,
            Upgrade::Running => {
                if !busy {
                    println!("{UPGRADING}");
                    busy = true;
                }
                std::thread::sleep(poll);
                continue;
            }
            Upgrade::Failed => {
                println!("The last upgrade failed, so this worker does not reboot before the next");
                return Ok(false);
            }
        }
        if !plan.needed() {
            println!("The installed system needs no reboot");
            return Ok(false);
        }
        if plan.window.as_ref().is_some_and(|window| !window.open()) {
            if !outside {
                println!("Waiting for the time of day at which this worker may reboot");
                outside = true;
            }
            std::thread::sleep(poll);
            continue;
        }
        outside = false;
        match drain(&root, &plan, poll)? {
            Drained::Ready => return Ok(true),
            Drained::Resumed => {
                println!("Someone resumed this worker, so it does not reboot now");
                return Ok(false);
            }
            Drained::Ended => {}
        }
    }
}

/// `queue-reboot --refused`: go on with the jobs after a reboot that did not
/// come.
pub fn refused() -> Result<()> {
    let root = queue::root();
    let pending_jobs = File::open(root.join("pending"))?;
    pending_jobs.lock()?;
    match fs::remove_file(root.join(REBOOTING)) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        other => other?,
    }
    let boot = boot_id().ok_or("cannot read the boot ID")?;
    for entry in fs::read_dir(root.join("pending"))? {
        let dir = root.join(entry?.file_name());
        // Those of an earlier boot explain a job that is still to end.
        let mark = crate::jobs::read(&dir, LOST);
        if mark.split_once(' ').is_some_and(|(id, _)| id == boot) {
            fs::remove_file(dir.join(LOST))?;
            queue::note(&dir, "the worker did not reboot, so this job goes on");
        }
    }
    Ok(())
}

enum Drained {
    Ready,
    Resumed,
    /// The window closed first, or the reason went away.
    Ended,
}

fn drain(root: &Path, plan: &Plan, poll: Duration) -> Result<Drained> {
    let pending_jobs = File::open(root.join("pending"))?;
    // Claims hold this lock, so none slips in between.
    pending_jobs.lock()?;
    renew(root, Phase::Waiting, LEASE)?;
    pending_jobs.unlock()?;
    println!("Starting no more jobs, since this worker reboots for an update");
    let started = Instant::now();
    let mut renewed = Instant::now();
    let mut busy = false;
    let mut waiting: HashMap<String, Instant> = HashMap::new();
    loop {
        // systemd may take a while to answer, so do not hold the lock for it.
        let upgrade = plan.upgrade();
        pending_jobs.lock()?;
        if !pending(root) {
            // Renewed late, as after a long stop of this process, or resumed.
            if root.join(REBOOTING).exists() {
                renew(root, Phase::Waiting, LEASE)?;
            } else {
                return Ok(Drained::Resumed);
            }
        }
        if plan.window.as_ref().is_some_and(|window| !window.open()) {
            call_off(root)?;
            println!("The time of day for a reboot is over, so this worker goes on with its jobs");
            return Ok(Drained::Ended);
        }
        if upgrade == Upgrade::Failed || !plan.needed() {
            call_off(root)?;
            return Ok(Drained::Ended);
        }
        let exposed = queue::exposed(root)?;
        for job in &exposed {
            // Another try of a job starts without a checkpoint again.
            let tries = crate::jobs::read(&root.join(&job.id), "retries");
            let this = format!("{} {tries}", job.id);
            let asked = waiting.get(&this).copied();
            if asked.is_none() {
                tell(root, job, plan);
            }
            // One without a checkpoint yet might take its first one now.
            if job.checkpointed && asked.is_none_or(|asked| asked.elapsed() >= AGAIN) {
                queue::publish(&root.join(&job.id), "checkpoint", b"")?;
                waiting.insert(this, Instant::now());
            } else {
                waiting.entry(this).or_insert_with(Instant::now);
            }
        }
        let over = plan
            .deadline
            .is_some_and(|deadline| started.elapsed() >= deadline);
        let ready = exposed.is_empty() || over;
        if ready && upgrade == Upgrade::Running && !busy {
            println!("{UPGRADING}");
            busy = true;
        }
        if ready && upgrade == Upgrade::Idle {
            let mark = format!("{} {}\n", boot_id().unwrap_or_default(), now());
            for job in &exposed {
                queue::publish(&root.join(&job.id), LOST, mark.as_bytes())?;
                // The shutdown might still save one that takes checkpoints.
                let (ends, lost) = if job.checkpointed {
                    ("may end", "may be lost")
                } else {
                    ("ends", "is lost")
                };
                queue::note(
                    &root.join(&job.id),
                    &format!("the worker is about to reboot for an update, which {ends} this job"),
                );
                println!("{} {lost}, since it {}", job.id, unsaved(job));
            }
            renew(root, Phase::Leaving, LEAVING)?;
            println!("Ready to reboot");
            return Ok(Drained::Ready);
        }
        if renewed.elapsed() >= LEASE / 4 {
            renew(root, Phase::Waiting, LEASE)?;
            renewed = Instant::now();
        }
        pending_jobs.unlock()?;
        std::thread::sleep(poll);
    }
}

/// LENGTH in words, in the largest unit that leaves no rest.
fn span(length: Duration) -> String {
    let seconds = length.as_secs();
    let (n, unit) = [(86400, "day"), (3600, "hour"), (60, "minute")]
        .into_iter()
        .find(|(size, _)| seconds > 0 && seconds.is_multiple_of(*size))
        .map_or((seconds, "second"), |(size, unit)| (seconds / size, unit));
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// Why JOB would not survive a reboot, as in "it has no checkpoints".
fn unsaved(job: &queue::Exposed) -> &'static str {
    if job.checkpointed {
        "has saved no checkpoint yet"
    } else {
        "has no checkpoints"
    }
}

/// Say in the journal and in the job's log that the reboot waits for JOB.
fn tell(root: &Path, job: &queue::Exposed, plan: &Plan) {
    let why = unsaved(job);
    let limit = match plan.deadline {
        Some(limit) => format!("for at most {}", span(limit)),
        None if plan.window.is_some() => "until its time for reboots is over".into(),
        None => "however long that takes".into(),
    };
    println!("Waiting for {}, which {why}, {limit}", job.id);
    queue::note(
        &root.join(&job.id),
        &format!(
            "this job {why}, so it would not survive the reboot that the worker needs for an \
             update. The worker waits for it, {limit}"
        ),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lease_ends_with_its_time_or_its_boot() {
        let lease = "boot-a 500 waiting\n";
        assert_eq!(holds(lease, "boot-a", 499), Some(Phase::Waiting));
        assert_eq!(holds(lease, "boot-a", 500), None);
        assert_eq!(holds(lease, "boot-b", 10), None);
        let leaving = holds("boot-a 500 leaving\n", "boot-a", 499);
        assert_eq!(leaving, Some(Phase::Leaving));
        for nonsense in ["", "boot-a", "boot-a soon waiting", " 500", "boot-a 500 x"] {
            assert_eq!(holds(nonsense, "boot-a", 10), None, "{nonsense}");
        }
    }

    #[test]
    fn an_upgrade_that_installed_the_system_allows_a_reboot() {
        let read = |state: &str, code: u8, status: u8, set: u64| {
            let properties = format!(
                "ExecMainStartTimestamp=@500\nExecMainCode={code}\nExecMainStatus={status}\n\
                 ActiveState={state}\n"
            );
            Upgrade::read(&properties, Some(set))
        };
        assert_eq!(read("inactive", 1, 0, 0), Upgrade::Idle);
        assert_eq!(read("activating", 0, 0, 0), Upgrade::Running);
        assert_eq!(read("failed", 1, 1, 510), Upgrade::Failed);
        // Such as when a unit cannot start before the reboot.
        assert_eq!(read("failed", 1, 4, 510), Upgrade::Idle);
        assert_eq!(read("failed", 1, 100, 500), Upgrade::Idle);
        // One that got no further than the build, or that was killed.
        assert_eq!(read("failed", 1, 100, 490), Upgrade::Failed);
        assert_eq!(read("failed", 2, 4, 510), Upgrade::Failed);
        assert_eq!(Upgrade::read("ActiveState=failed", None), Upgrade::Failed);
        assert_eq!(Upgrade::read("", None), Upgrade::Running);
    }

    #[test]
    fn only_a_new_kernel_initrd_or_modules_need_a_reboot() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("compute-parts-{}", std::process::id()));
        let system = |name: &str, kernel: &str| {
            let system = root.join(name);
            fs::create_dir_all(&system).unwrap();
            for part in PARTS {
                symlink(kernel, system.join(part)).unwrap();
            }
            symlink(name, system.join("sw")).unwrap();
            system
        };
        let booted = system("booted", "6.18");
        assert!(!differs(&system("same", "6.18"), &booted));
        assert!(differs(&system("newer", "6.19"), &booted));
        // Such as a container, which has no kernel of its own.
        assert!(!differs(&root.join("none"), &booted));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_renewed_lease_holds_until_it_is_called_off() {
        let root = std::env::temp_dir().join(format!("compute-reboot-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        assert_eq!((phase(&root), call_off(&root).unwrap()), (None, None));
        renew(&root, Phase::Waiting, LEASE).unwrap();
        assert_eq!(phase(&root), Some(Phase::Waiting));
        assert_eq!(call_off(&root).unwrap(), Some(Phase::Waiting));
        assert_eq!(phase(&root), None);
        // One that has run out is removed too, but no longer counts.
        renew(&root, Phase::Waiting, Duration::ZERO).unwrap();
        assert_eq!((phase(&root), call_off(&root).unwrap()), (None, None));
        assert!(!root.join(REBOOTING).exists());
        // It is too late once the machine goes down.
        renew(&root, Phase::Leaving, LEASE).unwrap();
        assert_eq!(call_off(&root).unwrap(), Some(Phase::Leaving));
        assert!(pending(&root));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_the_boot_that_followed_explains_a_lost_job() {
        assert!(followed("boot-a 1000\n", "boot-b", 1060));
        // The clock can be a little behind at the boot.
        assert!(followed("boot-a 1000\n", "boot-b", 990));
        assert!(!followed("boot-a 1000\n", "boot-a", 1060));
        assert!(!followed("boot-a 1000\n", "boot-b", 1000 + BACK + 1));
        assert!(!followed("", "boot-b", 1060));
    }

    #[test]
    fn spans_read_well() {
        for (seconds, text) in [
            (90, "90 seconds"),
            (60, "1 minute"),
            (14400, "4 hours"),
            (86400, "1 day"),
        ] {
            assert_eq!(span(Duration::from_secs(seconds)), text);
        }
    }

    #[test]
    fn a_plan_has_an_optional_deadline_and_window() {
        let plan =
            |args: &[&str]| Plan::parse(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>());
        let none = plan(&[]).unwrap();
        assert!(none.deadline.is_none() && none.window.is_none());
        let both = plan(&["--deadline", "4h", "--window", "01:00-05:00"]).unwrap();
        assert_eq!(both.deadline, Some(Duration::from_secs(4 * 3600)));
        assert!(both.window.is_some());
        for wrong in [
            &["--deadline"][..],
            &["--window", "1-5"],
            &["--until", "4h"],
        ] {
            assert!(plan(wrong).is_err(), "{wrong:?}");
        }
    }
}
