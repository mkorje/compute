//! What the worker has free, and which jobs it may start with that.
use std::error::Error;
use std::fs::File;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::reboot::Phase;
use crate::storage::Space;

use super::drain::failed_dumps;
use super::evict::{KEPT, OUTGROWN, outgrown};
use super::{DRAINING, Result, Submission, begun, ids, load, parking, read_job_file};

/// Which jobs a worker still starts.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Starts {
    All,
    /// It drains: only those that have run here, such as retries.
    Begun,
    /// It waits to reboot: only those that have run here and outlast it.
    Saved,
    /// It goes down.
    Nothing,
}

impl Starts {
    pub(super) fn read(root: &Path) -> Self {
        match crate::reboot::phase(root) {
            Some(Phase::Waiting) => Self::Saved,
            Some(Phase::Leaving) => Self::Nothing,
            None if root.join(DRAINING).exists() => Self::Begun,
            None => Self::All,
        }
    }

    fn allow(self, dir: &Path, job: &Submission) -> bool {
        match self {
            Self::All => true,
            Self::Begun => begun(dir),
            Self::Saved => job.outlasts_stops() && begun(dir),
            Self::Nothing => false,
        }
    }
}

// Whether a job is waiting out the delay after a failed start.
fn deferred(dir: &Path) -> bool {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |t| t.as_secs());
    crate::jobs::read(dir, "not_before")
        .parse::<u64>()
        .is_ok_and(|after| after > now)
}

/// What running jobs leave free for the next job on this worker. Claims and
/// the scheduler's probes share this calculation, and a claim repeats it
/// under the pending lock because a probe can go stale.
#[derive(Clone, Debug, PartialEq)]
pub struct Capacity {
    /// Cores no running job holds.
    pub cpus: usize,
    /// Of those, the cores that further jobs leave for other work and the
    /// reserve.
    pub withheld: usize,
    pub memory: u64,
    /// Of that, what lies past the line where the kernel slows down all of
    /// compute. A job that could outgrow its size keeps below it.
    pub slowed: u64,
    pub disk: u64,
    pub running: usize,
    /// A running job holds the GPU.
    pub gpu: bool,
    /// Further CPU jobs that maxJobs allows.
    pub slots: usize,
    /// The worker's monitor holds back compute's CPU use, so only a first
    /// CPU job starts.
    pub limited: bool,
    /// When jobs with a time limit end at the latest. Running jobs that are
    /// missing here have none.
    pub ends: Vec<End>,
}

/// What a job with a time limit frees when it ends.
#[derive(Clone, Debug, PartialEq)]
pub struct End {
    /// The running time it has left.
    pub seconds: u64,
    pub cpus: usize,
    pub memory: u64,
    pub gpu: bool,
}

impl std::fmt::Display for End {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let gpu = u8::from(self.gpu);
        write!(f, "{}:{}:{}:{gpu}", self.seconds, self.cpus, self.memory)
    }
}

impl std::str::FromStr for End {
    type Err = Box<dyn Error>;
    fn from_str(text: &str) -> Result<Self> {
        let [seconds, cpus, memory, gpu] = text.split(':').collect::<Vec<_>>()[..] else {
            return Err("invalid end of a job".into());
        };
        Ok(Self {
            seconds: seconds.parse()?,
            cpus: cpus.parse()?,
            memory: memory.parse()?,
            gpu: match gpu {
                "0" => false,
                "1" => true,
                _ => return Err("invalid end of a job".into()),
            },
        })
    }
}

impl Default for Capacity {
    fn default() -> Self {
        Self {
            cpus: 0,
            withheld: 0,
            memory: 0,
            slowed: 0,
            disk: 0,
            running: 0,
            gpu: false,
            slots: usize::MAX,
            limited: false,
            ends: Vec::new(),
        }
    }
}

impl Capacity {
    /// The cores a CPU or GPU job could claim now. The first CPU job and
    /// the GPU job may always start. Further CPU jobs need room beside
    /// other work.
    pub fn room(&self, gpu: bool) -> usize {
        let first = if gpu {
            !self.gpu
        } else {
            self.running == usize::from(self.gpu)
        };
        if first {
            self.cpus
        } else {
            self.cpus.saturating_sub(self.withheld)
        }
    }

    /// Whether a job with this request, needing NEEDED disk space, can start
    /// now. A job of unknown size runs alone.
    pub fn admits(&self, r: &crate::resources::Request, needed: Space) -> bool {
        self.shortfall(r, needed).is_none()
    }

    /// Why a job with this request cannot start now, if it cannot.
    pub fn shortfall(&self, r: &crate::resources::Request, needed: Space) -> Option<String> {
        use crate::resources::gib;
        // What a job is expected to use only decides what may run beside it,
        // so an idle worker takes it in any case.
        let (r, needed) = if self.running == 0 {
            (&r.requested(), needed.firm)
        } else {
            (r, needed.likely)
        };
        let room = self.room(r.gpu);
        let memory = if r.may_outgrow() {
            self.memory.saturating_sub(self.slowed)
        } else {
            self.memory
        };
        Some(if needed >= self.disk {
            format!(
                "{} of disk space free, needs {}",
                gib(self.disk),
                gib(needed)
            )
        } else if self.running > 0 && r.exclusive {
            "busy, and the job asked to run alone".into()
        } else if self.running > 0 && r.alone() {
            "busy, and a job without --cpus and --memory runs alone until compute has measured one"
                .into()
        } else if r.gpu && self.gpu {
            "GPU in use".into()
        } else if !r.gpu && self.slots == 0 {
            "running maxJobs jobs".into()
        } else if r.host_memory() > memory {
            let park = if r.parking() > 0 {
                format!(", {} of it to park its VRAM", gib(r.parking()))
            } else {
                String::new()
            };
            format!(
                "{} RAM free, needs {}{park}",
                gib(memory),
                gib(r.host_memory())
            )
        } else if r.cores() > room && self.limited && r.cores() <= self.cpus {
            "its monitor is limiting CPU use".into()
        } else if r.cores() > room {
            format!("{room} CPUs free, needs {}", r.cores())
        } else {
            return None;
        })
    }

    /// Count an admitted job as started. Workers count the jobs waiting
    /// to start, and the scheduler each job it assigns before the next
    /// probe.
    pub fn commit(&mut self, r: &crate::resources::Request, needed: Space) {
        self.running += 1;
        self.disk = self.disk.saturating_sub(needed.likely);
        if r.gpu {
            self.gpu = true;
        } else {
            self.slots = self.slots.saturating_sub(1);
        }
        // A job of unknown size leaves nothing for others.
        if r.alone() {
            (self.cpus, self.memory) = (0, 0);
        }
        self.cpus = self.cpus.saturating_sub(r.cores());
        self.memory = self.memory.saturating_sub(r.host_memory());
    }

    /// Note that a job counted here ends within SECONDS. One of unknown size
    /// runs alone, so what it frees is unknown and beside the point.
    pub fn expect(&mut self, r: &crate::resources::Request, seconds: u64) {
        if !r.alone() {
            self.ends.push(End {
                seconds,
                cpus: r.cores(),
                memory: r.host_memory(),
                gpu: r.gpu,
            });
        }
    }

    /// In how many seconds jobs reach the time limits that free enough for a
    /// job with this request, or None if that alone is not sure to.
    pub fn opens(&self, r: &crate::resources::Request, needed: Space) -> Option<u64> {
        let mut later = self.clone();
        let mut ends = std::mem::take(&mut later.ends);
        ends.sort_by_key(|end| end.seconds);
        for end in ends {
            later.running = later.running.saturating_sub(1);
            later.cpus += end.cpus;
            later.memory = later.memory.saturating_add(end.memory);
            if end.gpu {
                later.gpu = false;
            } else {
                later.slots = later.slots.saturating_add(1);
            }
            if later.admits(r, needed) {
                return Some(end.seconds);
            }
        }
        None
    }
}

// The running time that the job in DIR has left, if it has a limit.
fn time_left(dir: &Path, job: &Submission) -> Option<u64> {
    let run = crate::jobs::read(dir, "runtime_ms").parse().unwrap_or(0) / 1000;
    (job.meta.limit > 0).then(|| job.meta.limit.saturating_sub(run))
}

/// The order in which queued jobs start: high, normal, then low priority.
pub fn rank(dir: &Path) -> u8 {
    match crate::jobs::read(dir, "priority").as_str() {
        "high" => 0,
        "low" => 2,
        _ => 1,
    }
}

// The disk budget of the job in DIR, whose images can hold all that the
// worker keeps for it in memory.
fn disk_needed(dir: &Path, job: &Submission) -> Space {
    // Those that it went back past stay on disk too, until its next one.
    let saved = crate::rollback::kept(&dir.join("compute/jobs/task")).len();
    disk_beside(dir, job, saved)
}

// The same if it has SAVED so many checkpoints.
fn disk_beside(dir: &Path, job: &Submission, saved: usize) -> Space {
    let previous = if begun(dir) {
        crate::jobs::checkpoint(dir).0
    } else {
        0
    };
    crate::storage::space(job, &expected(dir, &job.request), previous, saved)
}

// The disk space that must be free for the stopped job in DIR to start. One
// with a good image comes back with room for another as large, or later jobs
// could keep taking the place of a guess. A dump that has failed since shows
// that this is too little, but one image of the expected size will do.
fn disk_to_start(dir: &Path, job: &Submission) -> Space {
    match crate::jobs::checkpoint(dir).1 {
        Some(written) if begun(dir) => {
            let needed = disk_beside(dir, job, 2);
            if failed_dumps(dir, written) == 0 {
                needed.firm.into()
            } else {
                needed
            }
        }
        _ => disk_needed(dir, job),
    }
}

// A job in the queue. The survey holds the lock of one that no drain runs.
pub(super) struct Queued {
    pub(super) id: String,
    pub(super) job: Submission,
    pub(super) lock: Option<File>,
}

// The queue's jobs, under the pending lock.
pub(super) fn queued(root: &Path) -> Result<Vec<Queued>> {
    let mut jobs = Vec::new();
    for id in ids(&root.join("pending"))? {
        let dir = root.join(&id);
        let lock = File::open(&dir)?;
        let job = load(&dir)?;
        let lock = match lock.try_lock() {
            Ok(()) => Some(lock),
            // Not a drain, but someone who only looks at the job.
            Err(std::fs::TryLockError::WouldBlock) if !dir.join("cores").exists() => continue,
            Err(std::fs::TryLockError::WouldBlock) => None,
            Err(e) => return Err(e.into()),
        };
        jobs.push(Queued { id, job, lock });
    }
    Ok(jobs)
}

// What admission keeps for the job in DIR with REQUEST. A GPU job keeps host
// memory free to park what it holds on the device, and a job that grew past
// its expected size keeps what it grew into.
pub(super) fn expected(
    dir: &Path,
    request: &crate::resources::Request,
) -> crate::resources::Request {
    let mut request = *request;
    request.vram = parking(dir, &request);
    if request.may_outgrow() {
        let kept = crate::jobs::read(dir, KEPT).parse().unwrap_or(0);
        request.expected_memory = request.expected_memory.max(kept);
    }
    // What the job has written is no longer free, so only the rest counts.
    let number = |name| crate::jobs::read(dir, name).parse().unwrap_or(0u64);
    request.expected_disk =
        number(crate::jobs::EXPECTED_DISK).saturating_sub(number(crate::jobs::TAKEN));
    request
}

// A queued job that no drain is running, held locked during a claim.
pub(super) struct Idle {
    pub(super) id: String,
    pub(super) lock: File,
    pub(super) job: Submission,
    needed: Space,
    /// What must be free for it to start.
    pub(super) starts: Space,
    /// It ran and outgrew its expected size, so it is next and needs the
    /// worker to itself.
    pub(super) outgrown: bool,
}

// What a survey of the queue finds.
pub(super) struct Survey {
    pub(super) capacity: Capacity,
    /// The free cores.
    pub(super) cores: Vec<usize>,
    /// The jobs that no drain is running.
    pub(super) idle: Vec<Idle>,
    /// A job waits in memory to run alone. The capacity counts what is kept
    /// for it, which leaves room only for jobs that ran beside it.
    pub(super) waiting: bool,
}

impl Survey {
    /// Whether the worker can go on with a job that has stopped for a moment,
    /// such as one whose checkpoint is put to the test. Those that wait to run
    /// alone wait for it too, or it would lose its place to them.
    pub(super) fn returning(&self, root: &Path) -> bool {
        let starts = Starts::read(root);
        self.idle.iter().any(|j| {
            let dir = root.join(&j.id);
            !j.outgrown
                && begun(&dir)
                && ready(&dir, &j.job, None, starts)
                && self.capacity.admits(&j.job.request, j.starts)
        })
    }
}

// Survey the queue under the pending lock.
pub(super) fn survey(root: &Path) -> Result<Survey> {
    let mut cores = crate::resources::cores()?;
    let total = cores.len();
    let mut requested = 0;
    let mut disk = crate::storage::vacant(root)?;
    let mut running = 0;
    let mut gpu = false;
    let (mut exclusive, mut waiting, mut active) = (false, false, false);
    let mut slots = crate::resources::max_jobs();
    let mut timed = Capacity::default();
    let mut idle = Vec::new();
    for Queued { id, mut job, lock } in queued(root)? {
        let dir = root.join(&id);
        let needed = disk_needed(&dir, &job);
        let starts = lock.as_ref().map(|_| disk_to_start(&dir, &job));
        job.request = expected(&dir, &job.request);
        let suspended = lock.is_none() && outgrown(&dir);
        waiting |= suspended;
        active |= lock.is_none() && !suspended;
        let outgrown = dir.join(OUTGROWN).exists();
        if outgrown && !suspended {
            job.request = job.request.requested();
        }
        match lock {
            Some(lock) => idle.push(Idle {
                starts: starts.unwrap_or(needed),
                id,
                lock,
                job,
                needed,
                outgrown,
            }),
            None => {
                let r = &job.request;
                running += 1;
                exclusive |= r.alone();
                gpu |= r.gpu;
                if !r.gpu {
                    slots = slots.saturating_sub(1);
                }
                requested += r.host_memory();
                if let Some(seconds) = time_left(&dir, &job).filter(|_| !suspended) {
                    timed.expect(r, seconds);
                }
                disk = disk.saturating_sub(needed.likely);
                for cpu in
                    String::from_utf8_lossy(&read_job_file(&dir.join("cores"))?).split_whitespace()
                {
                    let cpu = cpu.parse::<usize>()?;
                    cores.retain(|n| *n != cpu);
                }
            }
        }
    }
    let held = crate::resources::held();
    let unreserved = |available| crate::resources::unreserved(available, requested, held);
    let memory = unreserved(crate::resources::memory());
    let slowed = memory.saturating_sub(unreserved(crate::resources::unslowed_memory()));
    // A job of unknown size leaves nothing for others.
    if exclusive {
        cores.clear();
    }
    let cpus = cores.len();
    // Further jobs need their CPUs beside what other work uses and a
    // reserve, and none start while the monitor holds back compute's CPU use.
    // Beside suspended jobs alone, the next is as good as the first.
    let first = waiting && !active;
    let (withheld, limited) = if crate::pressure::enabled() && !first {
        match crate::pressure::other_cpus() {
            Some(other) if crate::pressure::quota() >= 100 => (
                cpus - crate::resources::spare(cpus, total, other, crate::resources::cpu_reserve()),
                false,
            ),
            _ => (cpus, true),
        }
    } else {
        (0, false)
    };
    let capacity = Capacity {
        cpus,
        withheld,
        memory: if exclusive { 0 } else { memory },
        slowed: if exclusive { 0 } else { slowed },
        disk,
        running,
        gpu,
        slots,
        limited,
        ends: timed.ends,
    };
    Ok(Survey {
        capacity,
        cores,
        idle,
        waiting,
    })
}

// Whether a drain for SLOT, or any drain without one, would start the job.
pub(super) fn ready(dir: &Path, job: &Submission, slot: Option<&str>, starts: Starts) -> bool {
    slot.is_none_or(|s| (s == "gpu") == job.request.gpu)
        && ["result", "cancel", "paused", "unstartable"]
            .iter()
            .all(|name| !dir.join(name).exists())
        && starts.allow(dir, job)
        && !deferred(dir)
        && !(job.meta.rerun && crate::rerun::alive(dir))
}

/// What this worker has left for new jobs, after its running jobs and the
/// queued jobs that it would start next.
pub fn capacity(root: &Path) -> Result<Capacity> {
    let guard = File::open(root.join("pending"))?;
    guard.lock()?;
    let Survey {
        mut capacity,
        mut idle,
        waiting,
        ..
    } = survey(root)?;
    if waiting {
        (capacity.cpus, capacity.memory, capacity.slowed) = (0, 0, 0);
    }
    let starts = Starts::read(root);
    idle.retain(|j| ready(&root.join(&j.id), &j.job, None, starts));
    idle.sort_by_cached_key(|j| (!j.outgrown, rank(&root.join(&j.id))));
    for job in idle {
        // Nothing starts ahead of a job that waits to run alone.
        if job.outgrown || capacity.admits(&job.job.request, job.starts) {
            capacity.commit(&job.job.request, job.needed);
            if let Some(seconds) = time_left(&root.join(&job.id), &job.job) {
                capacity.expect(&job.job.request, seconds);
            }
        }
    }
    Ok(capacity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{
        VRAM_BYTES, decode,
        drain::{DUMP_FAILURES, failed_dump},
        publish,
        tests::submission,
    };
    use std::fs;
    use std::process::ExitStatus;

    #[test]
    fn images_of_expected_size_take_disk_space_from_other_jobs_only() {
        let sized = |args: &[&str]| {
            let mut job = submission(&[args, &["--disk", "1G", "--", "true"]].concat()).unwrap();
            (job.request.expected_cpus, job.request.expected_memory) = (1, 2 << 30);
            job
        };
        let space = |firm: u64, likely: u64| Space {
            firm: firm << 30,
            likely: likely << 30,
        };
        let job = sized(&[]);
        assert_eq!(crate::storage::budget(&job), space(1, 7));
        let plain = sized(&["--no-checkpoint"]);
        assert_eq!(crate::storage::budget(&plain), space(1, 1));
        let asked = sized(&["--memory", "1G"]);
        assert_eq!(crate::storage::budget(&asked), space(4, 4));
        // An image holds what the job had on the device too.
        let mut gpu = sized(&["--gpu"]);
        gpu.request.expected_vram = 1 << 30;
        let mut writer = submission(&["--no-checkpoint", "--", "true"]).unwrap();
        writer.request.expected_disk = 2 << 30;
        assert_eq!(crate::storage::budget(&writer), space(0, 2));
        assert_eq!(crate::storage::budget(&gpu), space(1, 10));
        // A guess never keeps a job off an idle worker, but its images may
        // then need all that is left.
        let mut worker = Capacity {
            cpus: 6,
            memory: 16 << 30,
            disk: 6 << 30,
            ..Capacity::default()
        };
        let needed = crate::storage::budget(&job);
        assert!(worker.admits(&job.request, needed));
        let mut busy = worker.clone();
        busy.commit(&plain.request, crate::storage::budget(&plain));
        assert_eq!(
            busy.shortfall(&job.request, needed).as_deref(),
            Some("5.0 GiB of disk space free, needs 7.0 GiB")
        );
        worker.commit(&job.request, needed);
        assert_eq!(worker.disk, 0);
        assert!(!worker.admits(&plain.request, 0.into()));
    }

    #[test]
    fn a_job_that_has_run_needs_disk_space_for_what_it_holds() {
        let dir = std::env::temp_dir().join(format!("compute-images-{}", std::process::id()));
        let task = dir.join("compute/jobs/task");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&task).unwrap();
        let mut job = submission(&["--gpu", "--", "true"]).unwrap();
        (job.request.expected_cpus, job.request.expected_memory) = (1, 100);
        let space = |firm, likely| Space { firm, likely };
        assert_eq!(disk_needed(&dir, &job), space(0, 300));
        // It grew, and its images hold what it keeps on the device too.
        publish(&dir, KEPT, b"200").unwrap();
        publish(&dir, VRAM_BYTES, b"50").unwrap();
        assert_eq!(disk_needed(&dir, &job), space(0, 750));
        // The last image already takes up space.
        publish(&dir, "started", b"").unwrap();
        let save = |n: u8| {
            let generation = task.join(format!("generation-{n}"));
            fs::create_dir(&generation).unwrap();
            fs::write(generation.join("ckpt_x.dmtcp"), [0; 30]).unwrap();
        };
        save(1);
        let image = crate::jobs::checkpoint(&dir).0;
        assert_eq!(image, 30);
        // The second is still to come, and a third before the first goes.
        assert_eq!(disk_needed(&dir, &job), space(image, 500));
        // Once stopped, it returns with room for one more, unless a dump has
        // failed since for lack of more.
        assert_eq!(disk_to_start(&dir, &job), space(image, image));
        publish(&dir, DUMP_FAILURES, b"2 1").unwrap();
        assert_eq!(disk_to_start(&dir, &job), space(image, image));
        failed_dump(&dir, ExitStatus::default());
        assert_eq!(disk_to_start(&dir, &job), space(image, 250));
        save(2);
        assert_eq!(disk_needed(&dir, &job), space(image, 250));
        // Going back frees nothing before the next one.
        assert!(crate::snapshot::go_back(&task, 1).unwrap());
        assert_eq!(disk_needed(&dir, &job), space(image, 250));
        // Paired with the working tree, they lie in slots.
        fs::remove_dir_all(&task).unwrap();
        fs::create_dir_all(task.join("a")).unwrap();
        publish(&task, "paired", b"").unwrap();
        fs::write(task.join("a/ckpt_x.dmtcp"), [0; 30]).unwrap();
        std::os::unix::fs::symlink("a", task.join("current")).unwrap();
        assert_eq!(disk_needed(&dir, &job), space(image, 500));
        fs::create_dir(task.join("previous")).unwrap();
        fs::write(task.join("previous/ckpt_x.dmtcp"), [0; 30]).unwrap();
        assert_eq!(disk_needed(&dir, &job), space(image, 250));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_a_job_has_written_counts_no_longer() {
        let dir = std::env::temp_dir().join(format!("compute-taken-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let job = submission(&["--no-checkpoint", "--", "true"]).unwrap();
        publish(&dir, crate::jobs::EXPECTED_DISK, b"100").unwrap();
        let before = disk_needed(&dir, &job).likely;
        publish(&dir, crate::jobs::TAKEN, b"60").unwrap();
        let halfway = disk_needed(&dir, &job).likely;
        publish(&dir, crate::jobs::TAKEN, b"600").unwrap();
        let beyond = disk_needed(&dir, &job).likely;
        fs::remove_dir_all(dir).unwrap();
        assert_eq!((before, halfway, beyond), (100, 40, 0));
    }

    #[test]
    fn a_stopped_job_keeps_the_disk_space_that_it_will_need() {
        let root = std::env::temp_dir().join(format!("compute-stopped-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("pending")).unwrap();
        let mut job = submission(&["--", "true"]).unwrap();
        // Larger than any disk, whose free space can change meanwhile.
        (job.request.expected_cpus, job.request.expected_memory) = (1, 1 << 60);
        let id = format!("q-{:020}", 1);
        let dir = root.join(&id);
        let task = dir.join("compute/jobs/task");
        fs::create_dir_all(&task).unwrap();
        fs::write(root.join("pending").join(&id), b"").unwrap();
        publish(&dir, "command", &job.encode()).unwrap();
        publish(&dir, "started", b"").unwrap();
        fs::write(task.join("pages-1.img"), [0; 30]).unwrap();
        // Its small image lets it start in little space, but other jobs are
        // offered only what its next ones leave.
        let idle = survey(&root).unwrap().idle;
        assert!(idle[0].starts.likely < 1 << 20);
        drop(idle);
        assert_eq!(capacity(&root).unwrap().disk, 0);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_further_jobs_of_a_kind_leave_room_for_other_work() {
        let cpu = submission(&["--cpus", "2", "--memory", "1G", "--", "true"]).unwrap();
        let gpu = submission(&["--gpu", "--cpus", "2", "--memory", "1G", "--", "true"]).unwrap();
        let busy = Capacity {
            cpus: 3,
            withheld: 2,
            memory: 4 << 30,
            slowed: 0,
            disk: u64::MAX,
            running: 1,
            gpu: true,
            slots: 1,
            limited: false,
            ends: Vec::new(),
        };
        // A running GPU job does not hold back the first CPU job.
        assert!(busy.admits(&cpu.request, 0.into()));
        assert!(!busy.admits(&gpu.request, 0.into()));
        let busy = Capacity { gpu: false, ..busy };
        assert!(!busy.admits(&cpu.request, 0.into()));
        assert!(busy.admits(&gpu.request, 0.into()));
        assert_eq!((busy.room(false), busy.room(true)), (1, 3));
        assert_eq!(
            busy.shortfall(&cpu.request, 0.into()).as_deref(),
            Some("1 CPUs free, needs 2")
        );
        // Its monitor withholds every core, so say why rather than "0 CPUs free".
        let limited = Capacity {
            withheld: 3,
            limited: true,
            ..busy.clone()
        };
        assert_eq!(
            limited.shortfall(&cpu.request, 0.into()).as_deref(),
            Some("its monitor is limiting CPU use")
        );
    }

    #[test]
    fn time_limits_show_when_a_job_could_start() {
        let end = |seconds, cpus, gpu| End {
            seconds,
            cpus,
            memory: 1 << 30,
            gpu,
        };
        let busy = Capacity {
            cpus: 1,
            memory: 1 << 30,
            disk: 100,
            running: 3,
            gpu: true,
            ends: vec![end(900, 2, true), end(60, 1, false)],
            ..Capacity::default()
        };
        let opens = |args: &[&str]| {
            let job = submission(&[args, &["--memory", "1G", "--", "true"]].concat()).unwrap();
            busy.opens(&job.request, 10.into())
        };
        assert_eq!(opens(&["--cpus", "2"]), Some(60));
        assert_eq!(opens(&["--cpus", "4"]), Some(900));
        assert_eq!(opens(&["--cpus", "1", "--gpu"]), Some(900));
        // The third job has no limit, so nobody knows when more is free.
        assert_eq!(opens(&["--cpus", "5"]), None);
        assert_eq!(opens(&[]), None);
        let text = busy.ends[0].to_string();
        assert_eq!(text, "900:2:1073741824:1");
        assert_eq!(text.parse::<End>().unwrap(), busy.ends[0]);
        assert!("900:2:1".parse::<End>().is_err());
    }

    #[test]
    fn a_committed_job_takes_its_share_and_a_slot() {
        let cpu = submission(&["--cpus", "2", "--memory", "1G", "--", "true"]).unwrap();
        let gpu = submission(&["--gpu", "--cpus", "1", "--memory", "1G", "--", "true"]).unwrap();
        let mut free = Capacity {
            cpus: 6,
            memory: 4 << 30,
            disk: 100,
            slots: 1,
            ..Capacity::default()
        };
        assert!(free.admits(&cpu.request, 10.into()));
        free.commit(&cpu.request, 10.into());
        assert_eq!(
            (free.cpus, free.memory, free.disk, free.running, free.slots),
            (4, 3 << 30, 90, 1, 0)
        );
        // maxJobs is reached for CPU jobs, but the GPU has its own service.
        let full = free.shortfall(&cpu.request, 10.into());
        assert_eq!(full.as_deref(), Some("running maxJobs jobs"));
        assert!(free.admits(&gpu.request, 10.into()));
        free.commit(&gpu.request, 10.into());
        let taken = free.shortfall(&gpu.request, 10.into());
        assert_eq!(taken.as_deref(), Some("GPU in use"));
        // A GPU job keeps host memory to park the VRAM it requested.
        let parked = submission(&["--vram", "2G", "--cpus", "1", "--memory", "1G", "--", "x"]);
        let idle = Capacity {
            cpus: 4,
            memory: 2 << 30,
            disk: 100,
            ..Capacity::default()
        };
        let short = idle.shortfall(&parked.unwrap().request, 10.into());
        assert_eq!(
            short.as_deref(),
            Some("2.0 GiB RAM free, needs 3.0 GiB, 2.0 GiB of it to park its VRAM")
        );
        free.slots = 1;
        let ram = free.shortfall(
            &submission(&["--cpus", "1", "--memory", "4G", "--", "true"])
                .unwrap()
                .request,
            10.into(),
        );
        assert_eq!(ram.as_deref(), Some("2.0 GiB RAM free, needs 4.0 GiB"));
        let cpus = free.shortfall(
            &submission(&["--cpus", "4", "--memory", "1G", "--", "true"])
                .unwrap()
                .request,
            10.into(),
        );
        assert_eq!(cpus.as_deref(), Some("3 CPUs free, needs 4"));
        let disk = free.shortfall(&cpu.request, 80.into());
        assert_eq!(
            disk.as_deref(),
            Some("0.0 GiB of disk space free, needs 0.0 GiB")
        );
        // A job without requests takes everything.
        let alone = submission(&["--", "true"]).unwrap();
        let mut idle = Capacity {
            cpus: 6,
            memory: 4 << 30,
            disk: 100,
            ..Capacity::default()
        };
        idle.commit(&alone.request, 0.into());
        assert_eq!((idle.cpus, idle.memory), (0, 0));
    }

    #[test]
    fn a_job_of_expected_size_runs_beside_others() {
        let expecting = |args: &[&str], cpus, memory| {
            let mut job = submission(&[args, &["--", "true"]].concat()).unwrap();
            job.request.expected_cpus = cpus;
            job.request.expected_memory = memory;
            decode(&job.encode()).unwrap().request
        };
        let small = expecting(&[], 2, 1 << 30);
        assert_eq!((small.expected_cpus, small.expected_memory), (2, 1 << 30));
        let idle = Capacity {
            cpus: 6,
            memory: 4 << 30,
            disk: 100,
            ..Capacity::default()
        };
        let mut free = idle.clone();
        free.commit(&small, 0.into());
        assert!(free.admits(&small, 0.into()));
        free.expect(&small, 60);
        assert_eq!(free.ends, ["60:2:1073741824:0".parse().unwrap()]);
        free.commit(&small, 0.into());
        assert_eq!((free.cpus, free.memory), (2, 2 << 30));
        // Whatever it is expected to use, it can have an idle worker.
        let large = expecting(&[], 64, 1 << 40);
        assert!(idle.admits(&large, 0.into()));
        let reason = free.shortfall(&large, 0.into());
        assert_eq!(
            reason.as_deref(),
            Some("2.0 GiB RAM free, needs 1024.0 GiB")
        );
        // A GPU job also needs room to park the VRAM it is expected to use.
        let mut gpu = expecting(&["--gpu"], 1, 1 << 30);
        assert!(free.admits(&gpu, 0.into()));
        gpu.expected_vram = 3 << 30;
        assert!(idle.admits(&gpu, 0.into()));
        let reason = free.shortfall(&gpu, 0.into());
        assert_eq!(
            reason.as_deref(),
            Some("2.0 GiB RAM free, needs 4.0 GiB, 3.0 GiB of it to park its VRAM")
        );
        // It keeps below where the kernel slows all jobs down, unlike a job
        // that asked for its memory.
        let tight = Capacity {
            slowed: 3 << 30,
            ..free.clone()
        };
        let asked = expecting(&["--cpus", "1", "--memory", "1G"], 0, 0);
        assert!(!tight.admits(&small, 0.into()) && tight.admits(&asked, 0.into()));
        let reason = tight.shortfall(&small, 0.into());
        assert_eq!(reason.as_deref(), Some("0.0 GiB RAM free, needs 1.0 GiB"));
        // Requests win over what earlier runs used, and one that nobody can
        // tell still leaves the job alone.
        let both = expecting(&["--cpus", "1", "--memory", "3G"], 2, 1 << 30);
        assert_eq!((both.cores(), both.ram()), (1, 3 << 30));
        assert!(!both.may_outgrow() && small.may_outgrow());
        assert!(expecting(&["--cpus", "1"], 0, 0).alone());
        assert!(!expecting(&["--cpus", "1"], 0, 1 << 30).alone());
        // One that asked to run alone does, whatever is known about it.
        for args in [
            &["--alone"][..],
            &["--alone", "--cpus", "1", "--memory", "1G"],
        ] {
            let alone = expecting(args, 1, 1 << 30);
            assert!(alone.exclusive && !alone.may_outgrow());
            let reason = free.shortfall(&alone, 0.into());
            assert_eq!(
                reason.as_deref(),
                Some("busy, and the job asked to run alone")
            );
            let mut idle = idle.clone();
            assert!(idle.admits(&alone, 0.into()));
            idle.commit(&alone, 0.into());
            assert!(!idle.admits(&small, 0.into()) && !idle.admits(&both, 0.into()));
        }
    }
}
