//! Choose a worker for a submission from the scheduler inventory.
use crate::{
    hours::Closed,
    queue::{Capacity, End, Submission},
    resources,
};
use std::collections::{HashMap, HashSet};
use std::env;
use std::error::Error;
use std::fs;

use std::process::Stdio;
use std::thread;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Why a worker cannot start a job, and whether waiting could change that.
#[derive(Debug, PartialEq)]
pub struct Reason {
    pub text: String,
    pub lasting: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Load {
    queued: usize,
    paused: bool,
    /// Why, from workers that report it, as from queue::pause_cause.
    pause: Option<String>,
    draining: bool,
    /// Whether it drains to reboot for an update.
    reboot: bool,
    /// When its hours keep it from running jobs, as from Hours::closed.
    closed: Vec<Closed>,
    cpus: usize,
    load: f64,
    memory: u64,
    disk: Option<u64>,
    vram: Option<u64>,
    criu: bool,
    arch: String,
    accel: String,
    kernel: String,
    /// Whether it knows what jobs without requests are expected to use, and
    /// that a job can ask to run alone. Older workers refuse a job that says
    /// either, but run one without requests alone.
    expects: bool,
    /// Whether it also knows the VRAM that a job is expected to use. Others
    /// refuse a job that says it.
    expects_vram: bool,
    /// The same for disk space.
    expects_disk: bool,
    /// Whether it knows of jobs that need a checkpoint. Others refuse them.
    examines: bool,
    /// The same for jobs whose command runs again after an interruption.
    reruns: bool,
    /// What running jobs leave free, from workers that report it.
    free: Option<Capacity>,
}

/// The value of a field, by how load reports write it.
enum Value<'a> {
    Count(&'a mut usize),
    /// At least one.
    Cpus(&'a mut usize),
    Bytes(&'a mut u64),
    /// A dash if none is on offer.
    Offer(&'a mut Option<u64>),
    Number(&'a mut f64),
    Flag(&'a mut bool),
    Text(&'a mut String),
    Closed(&'a mut Vec<Closed>),
    Ends(&'a mut Vec<End>),
    /// The same from every worker. No scheduler has read it so far.
    Constant(&'static str),
}

impl Value<'_> {
    fn show(&self) -> String {
        match self {
            Self::Count(n) | Self::Cpus(n) => n.to_string(),
            Self::Bytes(n) => n.to_string(),
            Self::Offer(n) => n.map_or_else(|| "-".to_owned(), |n| n.to_string()),
            Self::Number(n) => n.to_string(),
            Self::Flag(on) => u8::from(**on).to_string(),
            Self::Text(text) => text.to_string(),
            Self::Closed(closed) => crate::hours::render(closed),
            Self::Ends(ends) => {
                let ends: Vec<_> = ends.iter().map(ToString::to_string).collect();
                ends.join(",")
            }
            Self::Constant(text) => text.to_string(),
        }
    }

    /// Take the value from TEXT, or return None if it makes no sense.
    fn read(self, text: &str) -> Option<()> {
        match self {
            Self::Count(n) => *n = text.parse().ok()?,
            Self::Cpus(n) => *n = text.parse().ok().filter(|&n| n > 0)?,
            Self::Bytes(n) => *n = text.parse().ok()?,
            Self::Offer(n) if text == "-" => *n = None,
            Self::Offer(n) => *n = Some(text.parse().ok()?),
            Self::Number(n) => *n = text.parse().ok().filter(|n: &f64| n.is_finite())?,
            Self::Flag(on) => {
                *on = match text {
                    "0" => false,
                    "1" => true,
                    _ => return None,
                }
            }
            Self::Text(own) => *own = text.into(),
            Self::Closed(closed) => *closed = crate::hours::stretches(text)?,
            Self::Ends(ends) => {
                *ends = text
                    .split(',')
                    .map(|end| end.parse().ok())
                    .collect::<Option<_>>()?;
            }
            Self::Constant(_) => {}
        }
        Some(())
    }
}

/// The name of a field in load reports, and where a Load keeps its value.
type Field = (&'static str, fn(&mut Load) -> Value<'_>);

/// What a worker reports. Schedulers and workers of different versions talk to
/// each other, so never change a name or what its value means.
const FIELDS: &[Field] = &[
    ("queued", |l| Value::Count(&mut l.queued)),
    ("paused", |l| Value::Flag(&mut l.paused)),
    ("draining", |l| Value::Flag(&mut l.draining)),
    ("cpus", |l| Value::Cpus(&mut l.cpus)),
    ("load", |l| Value::Number(&mut l.load)),
    ("memory", |l| Value::Bytes(&mut l.memory)),
    ("disk", |l| Value::Bytes(l.disk.get_or_insert_default())),
    ("vram", |l| Value::Offer(&mut l.vram)),
    ("criu", |l| Value::Flag(&mut l.criu)),
    ("arch", |l| Value::Text(&mut l.arch)),
    ("accelerator", |l| Value::Text(&mut l.accel)),
    ("kernel", |l| Value::Text(&mut l.kernel)),
    ("dmtcp", |_| Value::Constant("1")),
    ("running", |l| Value::Count(&mut l.free().running)),
    ("free_cpus", |l| Value::Count(&mut l.free().cpus)),
    ("free_memory", |l| Value::Bytes(&mut l.free().memory)),
    ("gpu_running", |l| Value::Flag(&mut l.free().gpu)),
    ("withheld_cpus", |l| Value::Count(&mut l.free().withheld)),
    ("cpu_limited", |l| Value::Flag(&mut l.free().limited)),
    ("expects", |l| Value::Flag(&mut l.expects)),
    ("expects_vram", |l| Value::Flag(&mut l.expects_vram)),
    ("expects_disk", |l| Value::Flag(&mut l.expects_disk)),
    ("examines", |l| Value::Flag(&mut l.examines)),
    ("reruns", |l| Value::Flag(&mut l.reruns)),
];

/// The same, but a worker leaves these out where they say no more than a
/// missing field does.
const OPTIONAL_FIELDS: &[Field] = &[
    ("free_slots", |l| Value::Count(&mut l.free().slots)),
    ("slowed_memory", |l| Value::Bytes(&mut l.free().slowed)),
    ("pause", |l| Value::Text(l.pause.get_or_insert_default())),
    ("reboot", |l| Value::Flag(&mut l.reboot)),
    ("closed", |l| Value::Closed(&mut l.closed)),
    ("ends", |l| Value::Ends(&mut l.free().ends)),
];

impl Load {
    /// Where the fields on what running jobs leave free go.
    fn free(&mut self) -> &mut Capacity {
        self.free.get_or_insert_default()
    }

    /// This worker's report, as parse reads it.
    fn render(mut self) -> String {
        if !self.paused {
            self.pause = None;
        }
        // Older schedulers skip a draining worker as paused.
        self.paused |= self.draining;
        let mut missing = Self::default();
        let always = FIELDS
            .iter()
            .map(|(name, value)| (name, value(&mut self).show()));
        let mut fields: Vec<_> = always.collect();
        for (name, value) in OPTIONAL_FIELDS {
            let shown = value(&mut self).show();
            if shown != value(&mut missing).show() {
                fields.push((name, shown));
            }
        }
        let fields: Vec<_> = fields
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        fields.join(" ")
    }

    /// Read a worker's report, or say what is wrong with it. One that makes no
    /// sense anywhere counts for nothing, since the rest may be wrong too.
    fn parse(line: &str) -> std::result::Result<Self, String> {
        let unknown = || "-".to_owned();
        let mut load = Self {
            arch: unknown(),
            accel: unknown(),
            kernel: unknown(),
            ..Self::default()
        };
        let mut seen = HashSet::new();
        for field in line.split_whitespace() {
            let malformed = || format!("malformed {field:?}");
            let (name, text) = field.split_once('=').ok_or_else(malformed)?;
            let mut known = FIELDS.iter().chain(OPTIONAL_FIELDS);
            // Newer workers may report more.
            if let Some((_, value)) = known.find(|(known, _)| *known == name) {
                value(&mut load).read(text).ok_or_else(malformed)?;
                seen.insert(name);
            }
        }
        let needed = ["queued", "paused", "cpus", "load"];
        if let Some(name) = needed.iter().find(|name| !seen.contains(*name)) {
            return Err(format!("no {name}"));
        }
        // Older workers report no capacity.
        let capacity = ["running", "free_cpus", "free_memory", "disk"];
        load.free = load
            .free
            .filter(|_| capacity.iter().all(|name| seen.contains(name)))
            .map(|free| Capacity {
                disk: load.disk.unwrap_or_default(),
                ..free
            });
        Ok(load)
    }

    /// What the worker counts for the job.
    fn request(&self, job: &Submission) -> resources::Request {
        let mut request = job.request;
        if !self.expects_vram {
            request.expected_vram = 0;
        }
        if !self.expects_disk {
            request.expected_disk = 0;
        }
        if self.expects {
            request
        } else {
            request.known_before()
        }
    }

    fn fits(&self, job: &Submission) -> Result<()> {
        match self.unfit(job) {
            Some(reason) => Err(reason.text.into()),
            None => Ok(()),
        }
    }

    /// Why the job exceeds this worker even when it is idle. Only CPU count,
    /// GPU policy and CRIU support last. Disk, RAM and VRAM free up.
    fn unfit(&self, job: &Submission) -> Option<Reason> {
        use resources::gib;
        let r = &job.request;
        let budget = crate::storage::budget(job).firm;
        let (text, lasting) = match self.disk {
            Some(n) if n <= budget => (
                format!("{} of disk space available, needs {}", gib(n), gib(budget)),
                false,
            ),
            None if r.disk > 0 => ("reports no disk space".into(), false),
            // An older worker runs only a job without requests alone.
            _ if r.exclusive && !self.expects && r.cpus > 0 && r.memory > 0 => {
                ("its compute is too old for --alone".into(), true)
            }
            _ if r.cpus > self.cpus => (format!("only {} CPUs", self.cpus), true),
            _ if r.memory > self.memory => (
                format!(
                    "{} RAM available, needs {}",
                    gib(self.memory),
                    gib(r.memory)
                ),
                false,
            ),
            _ if r.gpu && self.vram.is_none() && self.accel != "nvidia" => {
                ("no GPU for compute".into(), true)
            }
            _ if r.gpu && self.vram.is_none() => ("GPU paused or unavailable".into(), false),
            _ if r.gpu && self.vram.is_some_and(|n| n < r.vram) => (
                format!(
                    "{} VRAM free, needs {}",
                    gib(self.vram.unwrap_or(0)),
                    gib(r.vram)
                ),
                false,
            ),
            _ if job.criu && !self.criu => ("no CRIU".into(), true),
            _ if job.meta.needs_checkpoint && !self.examines => (
                "its compute is too old for --require-checkpoint".into(),
                true,
            ),
            _ if job.meta.rerun && !self.reruns => {
                ("its compute is too old for --rerun".into(), true)
            }
            _ => return None,
        };
        Some(Reason { text, lasting })
    }

    fn state(&self) -> (&'static str, Option<String>) {
        let pause = self.pause.as_deref();
        state(self.queued, self.paused, pause, self.draining, self.reboot)
    }

    fn label(&self) -> String {
        label(
            self.queued,
            self.paused,
            self.pause.as_deref(),
            self.draining,
            self.reboot,
        )
    }

    fn per_cpu(&self) -> f64 {
        self.load / self.cpus as f64
    }

    /// Whether the worker offers a GPU to compute jobs.
    fn offers_gpu(&self) -> bool {
        self.accel == "nvidia" || self.vram.is_some()
    }

    /// Whether the worker could start the job now, with INPUT bytes staged.
    fn startable(&self, job: &Submission, input: u64) -> bool {
        self.blocker(job, input).is_none()
    }

    /// Why the worker cannot start the job now, if it cannot. An older
    /// worker that reports no capacity must be idle.
    fn blocker(&self, job: &Submission, input: u64) -> Option<Reason> {
        let needed = crate::storage::budget(job).plus(input);
        let wait = |text: &str| {
            Some(Reason {
                text: text.into(),
                lasting: false,
            })
        };
        if let Some(reason) = self.unfit(job) {
            return Some(reason);
        }
        if self.draining || self.paused {
            return wait(&self.label());
        }
        match &self.free {
            Some(free) => free
                .shortfall(&self.request(job), needed)
                .and_then(|t| wait(&t)),
            None if self.queued > 0 => wait("busy"),
            None if self.disk.is_some_and(|n| n <= needed.firm) => {
                wait("too little disk for the input")
            }
            None => None,
        }
    }

    /// Count a job assigned to this worker until the next probe.
    fn commit(&mut self, job: &Submission, input: u64) {
        self.queued += 1;
        let request = self.request(job);
        if let Some(free) = &mut self.free {
            let needed = crate::storage::budget(job).plus(input);
            free.commit(&request, needed);
            if job.meta.limit > 0 {
                free.expect(&request, job.meta.limit);
            }
        }
    }

    /// In how many seconds the time limits of its jobs let this worker start
    /// a job that it cannot start now. None if none of them is sure to, as
    /// when the job waits for something outside compute.
    fn opens(&self, job: &Submission, input: u64) -> Option<u64> {
        let free = self.free.as_ref()?;
        // A running GPU job may hold the VRAM that is missing.
        if job.request.gpu && !free.gpu && self.vram.is_none_or(|n| n < job.request.vram) {
            return None;
        }
        let needed = crate::storage::budget(job).plus(input);
        free.opens(&self.request(job), needed)
    }
}

/// The state of a worker with QUEUED jobs, and why it is paused. A drain that
/// has no jobs left is a manual pause, although older workers still report it.
fn state(
    queued: usize,
    paused: bool,
    pause: Option<&str>,
    draining: bool,
    reboot: bool,
) -> (&'static str, Option<String>) {
    if draining {
        if reboot {
            ("draining", Some("for a reboot".into()))
        } else if queued == 0 {
            ("paused", Some(crate::queue::describe_pause("manual")))
        } else {
            ("draining", None)
        }
    } else if paused {
        ("paused", pause.map(crate::queue::describe_pause))
    } else {
        ("online", None)
    }
}

/// The same in words, such as "paused (manual)".
pub fn label(
    queued: usize,
    paused: bool,
    pause: Option<&str>,
    draining: bool,
    reboot: bool,
) -> String {
    match state(queued, paused, pause, draining, reboot) {
        (state, Some(reason)) => format!("{state} ({reason})"),
        (state, None) => state.into(),
    }
}

fn local(probe_gpu: bool) -> Result<Load> {
    let (queued, paused, draining) = crate::queue::backlog()?;
    let root = crate::queue::root();
    let free = crate::queue::capacity(&root)?;
    let cpus = thread::available_parallelism().map_or(1, |n| n.get());
    let load = fs::read_to_string("/proc/loadavg")?
        .split_whitespace()
        .next()
        .unwrap_or("")
        .parse()?;
    Ok(Load {
        queued,
        paused,
        pause: crate::queue::pause_cause(&root),
        draining,
        reboot: crate::reboot::pending(&root),
        closed: crate::pressure::hours().map_or_else(Vec::new, |hours| hours.closed()),
        cpus,
        load,
        arch: env::consts::ARCH.into(),
        kernel: fs::read_to_string("/proc/sys/kernel/osrelease")
            .unwrap_or_default()
            .trim()
            .into(),
        accel: if resources::policy("gpu").as_deref() == Some("1") {
            "nvidia"
        } else {
            "disabled"
        }
        .into(),
        memory: resources::memory(),
        disk: Some(free.disk),
        vram: if probe_gpu {
            resources::gpu().and_then(|gpu| gpu.free)
        } else {
            None
        },
        criu: resources::policy("criu").as_deref() == Some("1"),
        expects: true,
        expects_vram: true,
        expects_disk: true,
        examines: true,
        reruns: true,
        free: Some(free),
    })
}

pub fn admit(job: &Submission, delivered: bool) -> Result<()> {
    let mut worker = local(job.request.gpu)?;
    // Standalone CRIU experiments run without the NixOS module.
    if resources::policy("criu").is_none() {
        worker.criu = true;
    }
    // A scheduler has durably assigned this job. A transient dip after
    // staging should wait in the queue rather than lose its receipt.
    if delivered {
        worker.disk = Some(u64::MAX);
    }
    worker.fits(job)
}

pub fn report() -> Result<()> {
    let mut load = local(true)?;
    if crate::pressure::pause().as_deref() == Some(b"--gpu") {
        load.vram = None;
    }
    println!("{}", load.render());
    Ok(())
}

fn probe(host: &str) -> Option<Load> {
    let output = crate::scheduler::ssh(host)
        .args(["worker", "load"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    // It then passes for unreachable, so say that the network is not at fault.
    Load::parse(&String::from_utf8_lossy(&output.stdout))
        .inspect_err(|error| eprintln!("{host}: cannot use its load report: {error}"))
        .ok()
}

/// How the scheduler ranks the workers that can start a job.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Placement {
    /// Over as many workers as it can.
    #[default]
    Spread,
    /// Onto as few as it can, so that others stay free for large jobs.
    Pack,
}

impl std::str::FromStr for Placement {
    type Err = Box<dyn Error>;
    fn from_str(text: &str) -> Result<Self> {
        match text {
            "spread" => Ok(Self::Spread),
            "pack" => Ok(Self::Pack),
            _ => Err(format!("placement is spread or pack, not {text:?}").into()),
        }
    }
}

impl Placement {
    /// What this comes to for one job. Packing leaves out a job that runs
    /// alone, as nothing can share its worker. It also leaves out one that
    /// asked for no checkpoints and has no limit on its memory. If it and
    /// others like it outgrow their sizes, they cannot give memory back, and
    /// one can fail.
    fn applied(self, job: &Submission) -> Self {
        if job.request.alone() || (job.interval == 0 && job.request.may_outgrow()) {
            Self::Spread
        } else {
            self
        }
    }
}

/// Among workers that can start the job now, spreading prefers the shortest
/// queue, then for a CPU job a worker without a GPU, which keeps the scarce
/// GPU workers' CPUs and memory for GPU jobs. Packing prefers a worker
/// without a GPU first, then one that has jobs, then the fewest free CPUs and,
/// among those with jobs, the least free memory. Both then take the idlest
/// machine per CPU, then list order.
fn choose<'a>(
    candidates: impl IntoIterator<Item = (&'a str, &'a Load)>,
    job: &Submission,
    input: u64,
    placement: Placement,
) -> Option<&'a str> {
    let spare = |load: &Load| !job.request.gpu && load.offers_gpu();
    // What jobs leave of a worker. The free memory of one without any says
    // only what other programs use, and the load tells that better. An older
    // worker that reports nothing comes last.
    let left = |load: &Load| match &load.free {
        Some(free) if load.queued == 0 => (free.cpus, 0),
        Some(free) => (free.cpus, free.memory),
        None => (usize::MAX, 0),
    };
    let placement = placement.applied(job);
    candidates
        .into_iter()
        .filter(|(_, load)| load.startable(job, input))
        .min_by(|(_, a), (_, b)| {
            match placement {
                Placement::Spread => a.queued.cmp(&b.queued).then(spare(a).cmp(&spare(b))),
                Placement::Pack => {
                    (spare(a), a.queued == 0, left(a)).cmp(&(spare(b), b.queued == 0, left(b)))
                }
            }
            .then(a.per_cpu().total_cmp(&b.per_cpu()))
        })
        .map(|(host, _)| host)
}

/// Worker probes shared by one dispatch pass. Each assignment counts
/// against its worker until the next pass probes again, as does each
/// reservation.
pub struct Fleet {
    /// What each worker probed so far reports, or None if it did not answer.
    loads: HashMap<String, Option<Load>>,
    reservations: HashMap<String, Reservation>,
    placement: Placement,
}

/// A worker kept for a job that has waited long.
struct Reservation {
    /// The job that holds it.
    holder: String,
    /// In how many seconds the holder could start, going by the time limits
    /// of the jobs before it, if that is known.
    opens: Option<u64>,
    /// The worker's load without the holder's request.
    open: Load,
}

impl Reservation {
    /// Whether the job ends before the holder could start, so that it may
    /// use what the holder waits for.
    fn spares(&self, job: &Submission) -> bool {
        job.meta.limit > 0 && self.opens.is_some_and(|opens| job.meta.limit <= opens)
    }
}

impl Fleet {
    pub fn new(placement: Placement) -> Self {
        Self {
            loads: HashMap::new(),
            reservations: HashMap::new(),
            placement,
        }
    }

    // The load that decides whether HOST can start the job now. Beside a
    // reservation, a job must fit both now and once the holder has started,
    // unless it ends before that. Its files stay longer, so it needs disk
    // space beside the reservation in any case.
    fn load(&self, host: &str, job: &Submission, input: u64) -> Option<&Load> {
        let load = self.loads.get(host)?.as_ref()?;
        let needed = crate::storage::budget(job).plus(input);
        let room = load
            .free
            .as_ref()
            .is_some_and(|free| free.disk > needed.likely);
        match self.reservations.get(host) {
            Some(kept) if (kept.spares(job) && room) || !kept.open.startable(job, input) => {
                Some(&kept.open)
            }
            _ => Some(load),
        }
    }

    fn probe(&mut self, hosts: &[String]) {
        let missing: Vec<String> = hosts
            .iter()
            .filter(|h| !self.loads.contains_key(*h))
            .cloned()
            .collect();
        self.loads.extend(candidates(&missing));
    }

    /// The worker among HOSTS that should start the job now, if any.
    pub fn place(&mut self, job: &Submission, hosts: &[String], input: u64) -> Option<String> {
        self.probe(hosts);
        let loads = hosts
            .iter()
            .filter_map(|h| Some((h.as_str(), self.load(h, job, input)?)));
        choose(loads, job, input, self.placement).map(str::to_owned)
    }

    /// JOB's request in the terms that HOST knows.
    pub fn request(&self, host: &str, job: &Submission) -> resources::Request {
        match self.loads.get(host) {
            Some(Some(load)) => load.request(job),
            _ => job.request.known_before(),
        }
    }

    /// Count a job assigned to HOST until the next pass.
    pub fn commit(&mut self, host: &str, job: &Submission, input: u64) {
        if let Some(kept) = self.reservations.get_mut(host) {
            kept.open.commit(job, input);
            if kept.spares(job) {
                if let Some(Some(Load {
                    free: Some(free), ..
                })) = self.loads.get_mut(host)
                {
                    let needed = crate::storage::budget(job).plus(input);
                    free.disk = free.disk.saturating_sub(needed.likely);
                }
                return;
            }
        }
        if let Some(Some(load)) = self.loads.get_mut(host) {
            load.commit(job, input);
        }
    }

    /// Why each of HOSTS cannot start the job now.
    pub fn explain(
        &mut self,
        job: &Submission,
        hosts: &[String],
        input: u64,
    ) -> Vec<(String, Reason)> {
        self.probe(hosts);
        hosts
            .iter()
            .filter_map(|h| {
                let reason = match self.load(h, job, input) {
                    Some(load) => {
                        let reason = load.blocker(job, input)?;
                        match self.reservations.get(h) {
                            Some(kept) if !reason.lasting && !kept.spares(job) => Reason {
                                text: format!("kept free for {}", kept.holder),
                                lasting: false,
                            },
                            _ => reason,
                        }
                    }
                    _ => Reason {
                        text: "unreachable".into(),
                        lasting: false,
                    },
                };
                Some((h.clone(), reason))
            })
            .collect()
    }

    /// Reserve for job ID the worker among HOSTS closest to fitting it, if
    /// one could start it once running work ends. Its request counts
    /// against that worker for the rest of the pass, so later jobs cannot
    /// take what it waits for, while jobs that fit beside it or end before
    /// it could start still do.
    pub fn reserve(
        &mut self,
        id: &str,
        job: &Submission,
        hosts: &[String],
        input: u64,
    ) -> Option<String> {
        self.probe(hosts);
        let host = hosts
            .iter()
            .filter(|h| !self.reservations.contains_key(*h))
            .filter_map(|h| Some((h, self.loads.get(h)?.as_ref()?)))
            .filter(|(_, l)| !l.draining && !l.paused && l.unfit(job).is_none_or(|r| !r.lasting))
            .min_by_key(|(_, l)| {
                let free = l.free.as_ref();
                std::cmp::Reverse(free.map_or((0, 0), |f| (f.room(job.request.gpu), f.memory)))
            })?
            .0
            .clone();
        let open = self.loads.get(&host)?.clone()?;
        self.commit(&host, job, input);
        let kept = Reservation {
            holder: id.into(),
            opens: open.opens(job, input),
            open,
        };
        self.reservations.insert(host.clone(), kept);
        Some(host)
    }

    /// When the hours of each worker that answered a probe keep it from
    /// running jobs.
    pub fn hours(&self) -> impl Iterator<Item = (&str, &[Closed])> {
        self.loads
            .iter()
            .filter_map(|(host, load)| Some((host.as_str(), load.as_ref()?.closed.as_slice())))
    }

    /// The HOSTS that did not answer a probe.
    pub fn unreachable(&mut self, hosts: &[String]) -> Vec<String> {
        self.probe(hosts);
        hosts
            .iter()
            .filter(|h| matches!(self.loads.get(*h), Some(None)))
            .cloned()
            .collect()
    }
}

fn candidates(hosts: &[String]) -> Vec<(String, Option<Load>)> {
    let loads: Vec<_> = thread::scope(|scope| {
        let probes: Vec<_> = hosts
            .iter()
            .map(|host| scope.spawn(|| probe(host)))
            .collect();
        probes
            .into_iter()
            .map(|probe| probe.join().unwrap_or(None))
            .collect()
    });
    hosts.iter().cloned().zip(loads).collect()
}

pub fn nodes(hosts: &[String], json: bool) -> Result<()> {
    use crate::jobs::quote;
    let mut rows = vec![
        [
            "HOST",
            "STATE",
            "CPUS",
            "FREE-CPUS",
            "LOAD",
            "RAM-GiB",
            "FREE-RAM-GiB",
            "VRAM-GiB",
            "CRIU",
            "RUNNING",
            "QUEUED",
            "ARCH",
            "ACCELERATOR",
            "KERNEL",
            "DISK-GiB",
        ]
        .map(String::from)
        .to_vec(),
    ];
    for (host, load) in candidates(hosts) {
        let Some(l) = load else {
            if json {
                println!(r#"{{"host":{},"state":"unreachable"}}"#, quote(&host));
            } else {
                rows.push(vec![host, "unreachable".into()]);
            }
            continue;
        };
        let free = l.free.as_ref();
        let running = free.map(|f| f.running);
        // The worker counts running jobs among its queued ones.
        let queued = l.queued.saturating_sub(running.unwrap_or(0));
        if json {
            let (state, reason) = l.state();
            let number = |n: Option<u64>| n.map_or_else(|| "null".to_owned(), |n| n.to_string());
            println!(
                r#"{{"host":{},"state":"{state}","reason":{},"cpus":{},"free_cpus":{},"load":{},"memory_bytes":{},"free_memory_bytes":{},"vram_bytes":{},"gpu_running":{},"criu":{},"running":{},"queued":{queued},"arch":{},"accelerator":{},"kernel":{},"disk_bytes":{}}}"#,
                quote(&host),
                reason.as_deref().map_or_else(|| "null".to_owned(), quote),
                l.cpus,
                number(free.map(|f| f.room(false) as u64)),
                l.load,
                l.memory,
                number(free.map(|f| f.memory)),
                number(l.vram),
                free.is_some_and(|f| f.gpu),
                l.criu,
                number(running.map(|n| n as u64)),
                quote(&l.arch),
                quote(&l.accel),
                quote(&l.kernel),
                number(l.disk),
            );
            continue;
        }
        let gib = |n: u64| format!("{:.2}", n as f64 / 1073741824.);
        let dash = || "-".to_string();
        rows.push(vec![
            host,
            l.label(),
            l.cpus.to_string(),
            free.map_or_else(dash, |f| f.room(false).to_string()),
            format!("{:.2}", l.load),
            gib(l.memory),
            free.map_or_else(dash, |f| gib(f.memory)),
            l.vram.map_or_else(dash, gib),
            l.criu.to_string(),
            running.map_or_else(dash, |n| n.to_string()),
            queued.to_string(),
            l.arch.clone(),
            l.accel.clone(),
            l.kernel.clone(),
            l.disk.map_or_else(dash, gib),
        ]);
    }
    if !json {
        // Text columns read from the left, and numbers line up on the right.
        let text = [0, 1, 8, 11, 12, 13];
        print!("{}", table(&rows, |column| !text.contains(&column)));
    }
    Ok(())
}

/// ROWS in columns two spaces apart, aligned to the right where RIGHT says.
/// A short row leaves its remaining columns empty.
fn table(rows: &[Vec<String>], right: impl Fn(usize) -> bool) -> String {
    let mut widths = Vec::new();
    for row in rows {
        widths.resize(widths.len().max(row.len()), 0);
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut out = String::new();
    for row in rows {
        let mut line = String::new();
        for (column, (cell, width)) in row.iter().zip(&widths).enumerate() {
            if column > 0 {
                line.push_str("  ");
            }
            if right(column) {
                line += &format!("{cell:>width$}");
            } else {
                line += &format!("{cell:<width$}");
            }
        }
        out += line.trim_end();
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(queued: usize, paused: bool, cpus: usize, load: f64) -> Option<Load> {
        Some(Load {
            queued,
            paused,
            cpus,
            load,
            arch: "-".into(),
            accel: "-".into(),
            kernel: "-".into(),
            ..Load::default()
        })
    }

    #[test]
    fn labels_say_why_a_worker_is_paused() {
        let label = |report: &str| Load::parse(report).unwrap().label();
        assert_eq!(label("queued=0 paused=0 cpus=1 load=0"), "online");
        assert_eq!(
            label("queued=0 paused=1 cpus=1 load=0 pause=manual"),
            "paused (manual)"
        );
        assert_eq!(
            label("queued=0 paused=1 cpus=1 load=0 pause=manual-gpu"),
            "paused (manual, GPU jobs only)"
        );
        assert_eq!(
            label("queued=0 paused=1 cpus=1 load=0 pause=monitor:io-pressure"),
            "paused (monitor: io pressure)"
        );
        assert_eq!(label("queued=0 paused=1 cpus=1 load=0"), "paused");
        assert_eq!(
            label("queued=2 paused=1 draining=1 cpus=1 load=0"),
            "draining"
        );
        // One that waits to reboot may have no jobs left, and starts again.
        for queued in [0, 2] {
            assert_eq!(
                label(&format!(
                    "queued={queued} paused=1 draining=1 cpus=1 load=0 reboot=1"
                )),
                "draining (for a reboot)"
            );
        }
        // Older workers report a drain that has finished.
        assert_eq!(
            label("queued=0 paused=1 draining=1 cpus=1 load=0"),
            "paused (manual)"
        );
    }

    #[test]
    fn tables_align_text_left_and_numbers_right() {
        let rows = [
            vec!["HOST", "STATE", "CPUS"],
            vec!["server", "online", "24"],
            vec!["vps", "paused (manual)", "1"],
            vec!["far", "unreachable"],
        ]
        .map(|row| row.into_iter().map(String::from).collect::<Vec<_>>());
        assert_eq!(
            table(&rows, |column| column == 2),
            "HOST    STATE            CPUS\n\
             server  online             24\n\
             vps     paused (manual)     1\n\
             far     unreachable\n"
        );
    }

    #[test]
    fn parses_reports_and_ignores_unknown_fields() {
        assert_eq!(
            Load::parse("queued=2 paused=0 cpus=16 load=3.5 future=x").ok(),
            load(2, false, 16, 3.5)
        );
        assert!(
            Load::parse("queued=0 paused=1 draining=1 cpus=1 load=0").is_ok_and(|l| l.draining)
        );
        let report = "queued=3 paused=0 cpus=8 load=1 disk=900 running=2 free_cpus=5 free_memory=4096 slowed_memory=512 gpu_running=1 withheld_cpus=2 cpu_limited=1 expects=1 expects_vram=1 expects_disk=1 free_slots=3 ends=60:1:512:0,90:2:1024:1";
        let free = Capacity {
            cpus: 5,
            withheld: 2,
            slots: 3,
            memory: 4096,
            slowed: 512,
            disk: 900,
            running: 2,
            gpu: true,
            limited: true,
            ends: ["60:1:512:0", "90:2:1024:1"]
                .map(|end| end.parse().unwrap())
                .into(),
        };
        let parsed = Load::parse(report).unwrap();
        assert_eq!((parsed.free, parsed.expects), (Some(free), true));
        assert!(parsed.expects_vram && parsed.expects_disk);
    }

    #[test]
    fn a_scheduler_reads_what_a_worker_reports() {
        // Naming every field here shows when one is missing from the report.
        let busy = Load {
            queued: 3,
            paused: true,
            pause: Some("monitor:io-pressure".into()),
            draining: true,
            reboot: true,
            closed: vec![(60, 120), (180, 240)],
            cpus: 8,
            load: 1.25,
            memory: 7,
            disk: Some(900),
            vram: Some(6),
            criu: true,
            arch: "x86_64".into(),
            accel: "nvidia".into(),
            kernel: "6.18.1".into(),
            expects: true,
            expects_vram: true,
            expects_disk: true,
            examines: true,
            reruns: true,
            free: Some(Capacity {
                cpus: 5,
                withheld: 2,
                memory: 4096,
                slowed: 512,
                disk: 900,
                running: 2,
                gpu: true,
                slots: 3,
                limited: true,
                ends: ["60:1:512:0", "90:2:1024:1"]
                    .map(|end| end.parse().unwrap())
                    .into(),
            }),
        };
        let report = busy.clone().render();
        // Workers and schedulers of other versions know it in these words.
        assert_eq!(
            report,
            "queued=3 paused=1 draining=1 cpus=8 load=1.25 memory=7 disk=900 vram=6 criu=1 \
             arch=x86_64 accelerator=nvidia kernel=6.18.1 dmtcp=1 running=2 free_cpus=5 \
             free_memory=4096 gpu_running=1 withheld_cpus=2 cpu_limited=1 expects=1 expects_vram=1 \
             expects_disk=1 examines=1 reruns=1 free_slots=3 slowed_memory=512 \
             pause=monitor:io-pressure reboot=1 closed=60-120,180-240 ends=60:1:512:0,90:2:1024:1"
        );
        assert_eq!(Load::parse(&report).unwrap(), busy);
        // It says no more than it has to.
        let mut idle = load(0, false, 4, 0.).unwrap();
        idle.disk = Some(0);
        idle.free = Some(Capacity::default());
        let report = idle.clone().render();
        assert!(report.ends_with(" reruns=0"), "{report}");
        assert_eq!(Load::parse(&report).unwrap(), idle);
        // Older schedulers know only that a paused worker starts nothing.
        idle.draining = true;
        idle.pause = Some("manual".into());
        let report = idle.render();
        assert!(report.starts_with("queued=0 paused=1 draining=1 ") && !report.contains("pause="));
    }

    #[test]
    fn a_report_that_makes_no_sense_counts_for_nothing() {
        let sound = "queued=2 paused=0 cpus=16 load=3.5";
        let parsed = Load::parse(&format!("{sound} vram=-")).unwrap();
        assert_eq!(parsed.vram, None);
        assert_eq!(
            Load::parse("queued=2 paused=0 cpus=16").unwrap_err(),
            "no load"
        );
        assert!(Load::parse("").is_err());
        for field in [
            "queued=-1",
            "paused=",
            "cpus=0",
            "load=nan",
            "load=inf",
            "memory=1.5",
            "disk=-",
            "vram=none",
            "closed=soon",
            "running=two",
            "free_cpus=?",
            "free_memory=4GiB",
            "withheld_cpus=-1",
            "free_slots=",
            "slowed_memory=x",
            "ends=60:1:512",
            "ends=60:1:512:2",
            "gpu_running=yes",
            "expects=2",
            "queued",
        ] {
            assert_eq!(
                Load::parse(&format!("{sound} {field}")).unwrap_err(),
                format!("malformed {field:?}")
            );
        }
    }

    fn submit(args: &[&str]) -> Submission {
        let args: Vec<_> = args.iter().map(std::ffi::OsString::from).collect();
        crate::queue::submit("submit", &args).unwrap().job
    }

    // An older worker with QUEUED jobs, which reports no free capacity.
    fn legacy(queued: usize) -> Load {
        let mut worker = load(queued, false, 8, 0.0).unwrap();
        worker.memory = 8 << 30;
        worker
    }

    // A worker with QUEUED jobs, RUNNING of them started, and FREE cores.
    fn worker(queued: usize, running: usize, free: usize, per_cpu: f64) -> Load {
        let mut worker = legacy(queued);
        worker.load = per_cpu * 8.;
        worker.free = Some(Capacity {
            cpus: free,
            memory: 2 << 30,
            disk: u64::MAX,
            running,
            ..Capacity::default()
        });
        worker
    }

    #[test]
    fn holds_a_job_until_a_worker_can_start_it() {
        let job = submit(&["--cpus", "2", "--memory", "1G", "--", "true"]);
        let full = worker(1, 1, 1, 0.0);
        let (idle, busy) = (legacy(0), legacy(1));
        let spare = worker(2, 2, 4, 0.0);
        // Busy cores outweigh a shorter queue.
        let pick = |workers: &[(&'static str, &Load)]| {
            choose(workers.iter().copied(), &job, 0, Placement::Spread).map(str::to_owned)
        };
        let full_or_spare = pick(&[("full", &full), ("spare", &spare)]);
        assert_eq!(full_or_spare.as_deref(), Some("spare"));
        assert_eq!(pick(&[("full", &full)]), None);
        // An older worker reports no capacity, so it must be idle.
        let full_or_legacy = pick(&[("full", &full), ("legacy", &idle)]);
        assert_eq!(full_or_legacy.as_deref(), Some("legacy"));
        assert_eq!(pick(&[("legacy", &busy)]), None);
        // A job without requests waits for an idle worker.
        let alone = submit(&["--", "true"]);
        assert!(!worker(0, 1, 4, 0.0).startable(&alone, 0));
        assert!(worker(0, 0, 8, 0.0).startable(&alone, 0));
    }

    #[test]
    fn only_workers_that_expect_a_size_share_themselves() {
        let mut job = submit(&["--", "true"]);
        job.request.expected_cpus = 2;
        job.request.expected_memory = 1 << 30;
        let mut older = worker(1, 1, 4, 0.0);
        let mut newer = older.clone();
        newer.expects = true;
        assert!(!older.startable(&job, 0));
        assert!(newer.startable(&job, 0));
        newer.commit(&job, 0);
        assert_eq!(newer.free.as_ref().map(|free| free.cpus), Some(2));
        // One that knows the size but not the VRAM learns that as it runs.
        let mut gpu = submit(&["--gpu", "--", "true"]);
        gpu.request.expected_vram = 1 << 30;
        assert!(!newer.request(&gpu).header().contains("expected-vram"));
        newer.expects_vram = true;
        assert!(newer.request(&gpu).header().contains("expected-vram"));
        // The same goes for disk space, whatever the job requests.
        let mut sized = submit(&["--cpus", "1", "--memory", "1G", "--", "true"]);
        sized.request.expected_disk = 5 << 30;
        assert!(!newer.request(&sized).header().contains("expected-disk"));
        newer.expects_disk = true;
        assert!(newer.request(&sized).header().contains("expected-disk"));
        // An older worker runs it alone.
        older.free = worker(0, 0, 8, 0.0).free;
        assert!(older.startable(&job, 0));
        let idle = older.clone();
        older.commit(&job, 0);
        assert_eq!(older.free.map(|free| free.cpus), Some(0));
        // It cannot keep others away from a job with requests.
        let alone = submit(&["--alone", "--", "true"]);
        assert!(idle.startable(&alone, 0));
        assert!(!idle.request(&alone).header().contains("alone"));
        let sized = submit(&["--alone", "--cpus", "1", "--memory", "1G", "--", "true"]);
        let unfit = idle.unfit(&sized).unwrap();
        assert_eq!(
            (unfit.text.as_str(), unfit.lasting),
            ("its compute is too old for --alone", true)
        );
        let needed = submit(&["--require-checkpoint", "--", "true"]);
        let unfit = idle.unfit(&needed).unwrap();
        assert_eq!(
            (unfit.text.as_str(), unfit.lasting),
            ("its compute is too old for --require-checkpoint", true)
        );
        let mut newer = idle;
        newer.examines = true;
        assert!(newer.startable(&needed, 0));
        let again = submit(&["--rerun", "--", "true"]);
        let unfit = newer.unfit(&again).unwrap();
        assert_eq!(
            (unfit.text.as_str(), unfit.lasting),
            ("its compute is too old for --rerun", true)
        );
        newer.reruns = true;
        assert!(newer.startable(&again, 0));
        newer.expects = true;
        assert!(newer.startable(&sized, 0));
        assert!(newer.request(&sized).header().contains(" alone"));
    }

    #[test]
    fn expected_images_need_disk_space_only_beside_other_jobs() {
        let mut job = submit(&["--", "true"]);
        (job.request.expected_cpus, job.request.expected_memory) = (1, 1 << 30);
        let small = |queued, running| {
            let mut small = worker(queued, running, 4, 0.0);
            (small.disk, small.expects) = (Some(2 << 30), true);
            small.free.as_mut().unwrap().disk = 2 << 30;
            small
        };
        let mut idle = small(0, 0);
        assert!(idle.unfit(&job).is_none() && idle.startable(&job, 0));
        let busy = small(1, 1).blocker(&job, 0).unwrap();
        assert_eq!(
            (busy.text.as_str(), busy.lasting),
            ("2.0 GiB of disk space free, needs 3.0 GiB", false)
        );
        // Once it runs there, its images may need the rest.
        idle.commit(&job, 0);
        assert_eq!(idle.free.map(|free| free.disk), Some(0));
        // An older worker without a report runs it alone.
        let mut older = legacy(0);
        older.disk = Some(2 << 30);
        assert!(older.startable(&job, 0) && !older.startable(&job, 2 << 30));
    }

    #[test]
    fn a_dispatch_pass_counts_each_assignment() {
        let job = submit(&["--cpus", "2", "--memory", "512M", "--", "true"]);
        let hosts = ["a".to_owned(), "b".to_owned()];
        let mut fleet = Fleet {
            loads: HashMap::from([
                ("a".to_owned(), Some(worker(0, 0, 3, 0.0))),
                ("b".to_owned(), None),
            ]),
            ..Fleet::new(Placement::Spread)
        };
        assert_eq!(fleet.place(&job, &hosts, 0).as_deref(), Some("a"));
        fleet.commit("a", &job, 0);
        assert_eq!(fleet.place(&job, &hosts, 0), None);
        assert_eq!(fleet.unreachable(&hosts), ["b"]);
        let small = submit(&["--cpus", "1", "--memory", "512M", "--", "true"]);
        assert_eq!(fleet.place(&small, &hosts, 0).as_deref(), Some("a"));
        // maxJobs leaves no slot for another CPU job.
        if let Some(Some(a)) = fleet.loads.get_mut("a") {
            a.free.as_mut().unwrap().slots = 0;
        }
        assert_eq!(fleet.place(&small, &hosts, 0), None);
    }

    #[test]
    fn prefers_short_queues_then_idle_cpus_then_list_order() {
        let job = submit(&["--cpus", "1", "--memory", "1M", "--", "true"]);
        let pick = |workers: Vec<(&'static str, Option<Load>)>| {
            let workers: Vec<_> = workers
                .into_iter()
                .filter_map(|(host, load)| Some((host, load?)))
                .collect();
            choose(
                workers.iter().map(|(h, l)| (*h, l)),
                &job,
                0,
                Placement::Spread,
            )
            .map(str::to_owned)
        };
        let open = |queued, cpus, load: f64| {
            let mut worker = worker(queued, 0, cpus, 0.0);
            (worker.cpus, worker.load) = (cpus, load);
            Some(worker)
        };
        let busy = pick(vec![("a", open(1, 4, 0.0)), ("b", open(0, 4, 3.0))]);
        assert_eq!(busy.as_deref(), Some("b"));
        let idle = pick(vec![("a", open(0, 4, 2.0)), ("b", open(0, 16, 2.0))]);
        assert_eq!(idle.as_deref(), Some("b"));
        let tie = pick(vec![("a", open(0, 4, 0.0)), ("b", open(0, 4, 0.0))]);
        assert_eq!(tie.as_deref(), Some("a"));
        let mut paused = open(3, 4, 0.0);
        paused.as_mut().unwrap().paused = true;
        let skip = pick(vec![("a", None), ("b", paused), ("c", open(9, 1, 5.0))]);
        assert_eq!(skip.as_deref(), Some("c"));
        let mut draining = open(0, 4, 0.0);
        draining.as_mut().unwrap().draining = true;
        let drained = pick(vec![("a", draining), ("b", open(2, 4, 1.0))]);
        assert_eq!(drained.as_deref(), Some("b"));
        assert_eq!(pick(vec![("a", None)]), None);
    }

    #[test]
    fn packing_fills_workers_and_leaves_others_free() {
        let pick = |job: &Submission, workers: &[(&'static str, &Load)], placement| {
            choose(workers.iter().copied(), job, 0, placement).map(str::to_owned)
        };
        let pack = |job: &Submission, workers: &[(&'static str, &Load)]| {
            pick(job, workers, Placement::Pack).unwrap()
        };
        let small = submit(&["--cpus", "1", "--memory", "1M", "--", "true"]);
        let idle = worker(0, 0, 2, 0.0);
        let (roomy, tight) = (worker(1, 1, 6, 0.1), worker(3, 3, 3, 0.5));
        let mut tighter = tight.clone();
        tighter.free.as_mut().unwrap().memory = 1 << 30;
        // One with jobs, although less is free on the idle one.
        let fleet = [("idle", &idle), ("roomy", &roomy)];
        assert_eq!(pack(&small, &fleet), "roomy");
        assert_eq!(
            pick(&small, &fleet, Placement::Spread).as_deref(),
            Some("idle")
        );
        let fleet = [("roomy", &roomy), ("tight", &tight), ("tighter", &tighter)];
        assert_eq!(pack(&small, &fleet[..2]), "tight");
        assert_eq!(pack(&small, &fleet), "tighter");
        // The cores that other programs use do not make a worker look full.
        let mut used = roomy.clone();
        used.free.as_mut().unwrap().withheld = 4;
        assert_eq!(pack(&small, &[("used", &used), ("tight", &tight)]), "tight");
        // It must still fit.
        let large = submit(&["--cpus", "4", "--memory", "1M", "--", "true"]);
        assert_eq!(pack(&large, &fleet), "roomy");
        // Of idle ones, the smallest that does, and an older one last.
        let (huge, old) = (worker(0, 0, 32, 0.0), legacy(0));
        let fleet = [("old", &old), ("huge", &huge), ("idle", &idle)];
        assert_eq!(pack(&small, &fleet), "idle");
        assert_eq!(pack(&large, &fleet), "huge");
        // Of two alike, not the one that someone uses, although less is free.
        let mut used = worker(0, 0, 2, 0.5);
        used.free.as_mut().unwrap().memory = 1 << 30;
        assert_eq!(pack(&small, &[("used", &used), ("idle", &idle)]), "idle");
        // A busy GPU worker keeps its room for GPU jobs all the same.
        let mut card = tight.clone();
        (card.accel, card.vram, card.criu) = ("nvidia".into(), Some(8 << 30), true);
        assert_eq!(pack(&small, &[("card", &card), ("idle", &idle)]), "idle");
    }

    #[test]
    fn packing_leaves_out_jobs_that_it_would_not_suit() {
        let mut busy = worker(1, 1, 2, 0.0);
        busy.expects = true;
        let mut idle = worker(0, 0, 8, 0.0);
        idle.expects = true;
        let sized = |args: &[&str]| {
            let mut job = submit(args);
            (job.request.expected_cpus, job.request.expected_memory) = (1, 1 << 20);
            job
        };
        let pack = |job: &Submission| {
            choose([("busy", &busy), ("idle", &idle)], job, 0, Placement::Pack).unwrap()
        };
        // It can give its memory back when it outgrows its size.
        assert_eq!(pack(&sized(&["--", "true"])), "busy");
        // It cannot, unless it has a limit.
        assert_eq!(pack(&sized(&["--no-checkpoint", "--", "true"])), "idle");
        let limited = submit(&[
            "--no-checkpoint",
            "--cpus",
            "1",
            "--memory",
            "1M",
            "--",
            "true",
        ]);
        assert_eq!(pack(&limited), "busy");
        // Nothing shares a worker with it, so the idlest takes it.
        let (mut small, mut large) = (worker(0, 0, 2, 0.5), worker(0, 0, 8, 0.0));
        (small.expects, large.expects) = (true, true);
        for job in [
            submit(&["--", "true"]),
            submit(&["--alone", "--cpus", "1", "--memory", "1M", "--", "true"]),
        ] {
            let fleet = [("small", &small), ("large", &large)];
            assert_eq!(choose(fleet, &job, 0, Placement::Pack), Some("large"));
        }
    }

    #[test]
    fn a_packing_pass_keeps_a_worker_free_for_a_large_job() {
        let small = submit(&["--cpus", "2", "--memory", "1M", "--", "true"]);
        let large = submit(&["--cpus", "8", "--memory", "1M", "--", "true"]);
        let hosts = ["a".to_owned(), "b".to_owned()];
        let pass = |placement| {
            let loads = hosts
                .iter()
                .map(|h| (h.clone(), Some(worker(0, 0, 8, 0.0))));
            let mut fleet = Fleet {
                loads: loads.collect(),
                ..Fleet::new(placement)
            };
            [&small, &small, &small, &large].map(|job| {
                let host = fleet.place(job, &hosts, 0)?;
                fleet.commit(&host, job, 0);
                Some(host)
            })
        };
        let picks = |hosts: [&str; 4]| hosts.map(|h| (!h.is_empty()).then(|| h.to_owned()));
        assert_eq!(pass(Placement::Spread), picks(["a", "b", "a", ""]));
        assert_eq!(pass(Placement::Pack), picks(["a", "a", "a", "b"]));
    }

    #[test]
    fn placement_is_spread_or_pack() {
        assert_eq!("pack".parse::<Placement>().unwrap(), Placement::Pack);
        assert_eq!("spread".parse::<Placement>().unwrap(), Placement::default());
        for bad in ["", "Pack", "pack\n"] {
            assert!(bad.parse::<Placement>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn cpu_jobs_leave_gpu_workers_for_gpu_jobs() {
        let cpu = submit(&["--cpus", "1", "--memory", "1M", "--", "true"]);
        let gpu = submit(&["--gpu", "--cpus", "1", "--memory", "1M", "--", "true"]);
        let mut card = worker(0, 0, 8, 0.0);
        (card.accel, card.vram, card.criu) = ("nvidia".into(), Some(8 << 30), true);
        // The worker without a GPU is busier, but the GPU is scarcer.
        let plain = worker(0, 0, 8, 0.5);
        let pick = |job, workers: &[(&'static str, &Load)]| {
            choose(workers.iter().copied(), job, 0, Placement::Spread).map(str::to_owned)
        };
        assert_eq!(
            pick(&cpu, &[("card", &card), ("plain", &plain)]),
            Some("plain".to_owned())
        );
        assert_eq!(
            pick(&gpu, &[("card", &card), ("plain", &plain)]),
            Some("card".to_owned())
        );
        // A shorter queue still comes first.
        let queued = worker(1, 1, 7, 0.0);
        assert_eq!(
            pick(&cpu, &[("card", &card), ("plain", &queued)]),
            Some("card".to_owned())
        );
    }

    #[test]
    fn a_reservation_keeps_what_a_waiting_job_needs() {
        let big = submit(&["--cpus", "8", "--memory", "1G", "--", "true"]);
        let small = submit(&["--cpus", "1", "--memory", "512M", "--", "true"]);
        let hosts: Vec<String> = ["full", "near"].map(String::from).into();
        let mut fleet = Fleet {
            loads: HashMap::from([
                ("full".to_owned(), Some(worker(0, 1, 0, 0.0))),
                ("near".to_owned(), Some(worker(0, 1, 6, 0.0))),
            ]),
            ..Fleet::new(Placement::Spread)
        };
        assert_eq!(fleet.place(&big, &hosts, 0), None);
        assert_eq!(fleet.place(&small, &hosts, 0).as_deref(), Some("near"));
        // The worker closest to fitting the large job keeps its CPUs.
        assert_eq!(
            fleet.reserve("q-big", &big, &hosts, 0).as_deref(),
            Some("near")
        );
        assert_eq!(fleet.place(&small, &hosts, 0), None);
        let reasons: Vec<_> = fleet
            .explain(&small, &hosts, 0)
            .into_iter()
            .map(|(h, r)| (h, r.text))
            .collect();
        assert_eq!(
            reasons,
            [
                ("full".to_owned(), "0 CPUs free, needs 1".to_owned()),
                ("near".to_owned(), "kept free for q-big".to_owned()),
            ]
        );
        // Each worker serves one reservation per pass.
        assert_eq!(
            fleet.reserve("q-next", &big, &hosts, 0).as_deref(),
            Some("full")
        );
        assert_eq!(fleet.reserve("q-last", &big, &hosts, 0), None);
        // A job waiting for the GPU leaves the worker's spare CPUs to others.
        let gpu = submit(&["--gpu", "--cpus", "1", "--memory", "512M", "--", "true"]);
        let mut card = worker(0, 1, 6, 0.0);
        (card.accel, card.vram, card.criu) = ("nvidia".into(), Some(8 << 30), true);
        card.free.as_mut().unwrap().gpu = true;
        let hosts = ["card".to_owned()];
        let mut fleet = Fleet {
            loads: HashMap::from([("card".to_owned(), Some(card))]),
            ..Fleet::new(Placement::Spread)
        };
        assert_eq!(fleet.place(&gpu, &hosts, 0), None);
        assert_eq!(
            fleet.reserve("q-gpu", &gpu, &hosts, 0).as_deref(),
            Some("card")
        );
        assert_eq!(fleet.place(&small, &hosts, 0).as_deref(), Some("card"));
        let reasons = fleet.explain(&gpu, &hosts, 0);
        assert_eq!(reasons[0].1.text, "kept free for q-gpu");
    }

    #[test]
    fn short_jobs_use_what_a_waiting_job_cannot_take_yet() {
        let job = |args: &[&str]| {
            submit(&[args, &["--memory", "256M", "--no-checkpoint", "--", "true"]].concat())
        };
        let big = job(&["--cpus", "8"]);
        let brief = |cpus, limit| job(&["--cpus", cpus, "--time-limit", limit]);
        let hosts = ["a".to_owned()];
        let fleet = |ends: &[&str]| {
            let mut busy = worker(1, 1, 4, 0.0);
            let free = busy.free.as_mut().unwrap();
            free.ends = ends.iter().map(|end| end.parse().unwrap()).collect();
            let loads = HashMap::from([("a".to_owned(), Some(busy))]);
            let mut fleet = Fleet {
                loads,
                ..Fleet::new(Placement::Spread)
            };
            assert!(fleet.reserve("q-big", &big, &hosts, 0).is_some());
            fleet
        };
        // The running job holds 4 CPUs for another hour at most.
        let mut kept = fleet(&["3600:4:268435456:0"]);
        assert_eq!(kept.place(&brief("1", "2h"), &hosts, 0), None);
        assert_eq!(kept.place(&job(&["--cpus", "1"]), &hosts, 0), None);
        let short = brief("3", "1h");
        assert_eq!(kept.place(&short, &hosts, 0).as_deref(), Some("a"));
        kept.commit("a", &short, 0);
        // What it took is gone, for short jobs too.
        assert_eq!(kept.place(&short, &hosts, 0), None);
        let reasons = kept.explain(&short, &hosts, 0);
        assert_eq!(reasons[0].1.text, "1 CPUs free, needs 3");
        let place = kept.place(&brief("1", "1m"), &hosts, 0);
        assert_eq!(place.as_deref(), Some("a"));
        // Its files stay, so they must not take the waiting job's disk space.
        let mut kept = fleet(&["3600:4:268435456:0"]);
        kept.loads
            .get_mut("a")
            .unwrap()
            .as_mut()
            .unwrap()
            .free
            .as_mut()
            .unwrap()
            .disk = 100;
        assert_eq!(kept.place(&short, &hosts, 100), None);
        assert_eq!(kept.place(&short, &hosts, 60).as_deref(), Some("a"));
        kept.commit("a", &short, 60);
        assert_eq!(kept.place(&brief("1", "1m"), &hosts, 60), None);
        // Without a limit, or if that job frees too little, nobody knows
        // when the waiting job can start.
        for ends in [&[][..], &["3600:3:268435456:0"]] {
            assert_eq!(fleet(ends).place(&brief("1", "1m"), &hosts, 0), None);
        }
    }

    #[test]
    fn explains_why_each_worker_cannot_start_a_job() {
        let job = submit(&["--cpus", "4", "--memory", "1G", "--", "true"]);
        let hosts: Vec<String> = ["small", "busy", "paused", "gone", "free"]
            .map(String::from)
            .into();
        let mut small = worker(0, 0, 2, 0.0);
        small.cpus = 2;
        let mut paused = worker(0, 0, 8, 0.0);
        paused.paused = true;
        let mut fleet = Fleet {
            loads: HashMap::from([
                ("small".to_owned(), Some(small)),
                ("busy".to_owned(), Some(worker(1, 1, 3, 0.0))),
                ("paused".to_owned(), Some(paused)),
                ("gone".to_owned(), None),
                ("free".to_owned(), Some(worker(0, 0, 8, 0.0))),
            ]),
            ..Fleet::new(Placement::Spread)
        };
        let reasons: Vec<_> = fleet
            .explain(&job, &hosts, 0)
            .into_iter()
            .map(|(h, r)| (h, r.lasting, r.text))
            .collect();
        let reason = |h: &str, lasting, text: &str| (h.to_owned(), lasting, text.to_owned());
        assert_eq!(
            reasons,
            [
                reason("small", true, "only 2 CPUs"),
                reason("busy", false, "3 CPUs free, needs 4"),
                reason("paused", false, "paused"),
                reason("gone", false, "unreachable"),
            ]
        );
        // A job without requests waits for the worker to empty.
        let alone = submit(&["--", "true"]);
        let busy = worker(1, 1, 3, 0.0).blocker(&alone, 0).unwrap();
        assert!(busy.text.starts_with("busy") && !busy.lasting);
        // RAM, disk and VRAM free up later, unlike a missing GPU or CRIU.
        let large = submit(&["--cpus", "1", "--memory", "12G", "--", "true"]);
        let unfit = worker(0, 0, 8, 0.0).unfit(&large).unwrap();
        assert_eq!(
            (unfit.text.as_str(), unfit.lasting),
            ("8.0 GiB RAM available, needs 12.0 GiB", false)
        );
        let gpu = submit(&["--gpu", "--", "true"]);
        assert!(worker(0, 0, 8, 0.0).unfit(&gpu).unwrap().lasting);
        let mut parked = worker(0, 0, 8, 0.0);
        parked.accel = "nvidia".into();
        assert!(!parked.unfit(&gpu).unwrap().lasting);
        // A card with too little free VRAM may have more later.
        let large = submit(&[
            "--vram", "12G", "--cpus", "1", "--memory", "1G", "--", "true",
        ]);
        let mut card = worker(0, 0, 8, 0.0);
        (card.accel, card.vram, card.criu) = ("nvidia".into(), Some(8 << 30), true);
        let unfit = card.unfit(&large).unwrap();
        assert_eq!(
            (unfit.text.as_str(), unfit.lasting),
            ("8.0 GiB VRAM free, needs 12.0 GiB", false)
        );
        card.vram = Some(16 << 30);
        assert!(card.unfit(&large).is_none());
    }
}
