//! Durable job metadata and management commands for the local worker.
use crate::energy;
use crate::queue::{self, publish};
use crate::sys;
use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime},
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Default)]
pub struct Metadata {
    pub name: String,
    pub after: Vec<(bool, String)>,
    pub dependencies: Vec<String>,
    pub array: Option<(u32, u32)>,
    /// The parameters of a sweep that the scheduler has yet to expand.
    pub params: Vec<String>,
    pub index: Option<u32>,
    pub group: String,
    pub count: u32,
    pub description: String,
    pub limit: u64,
    pub retries: u32,
    pub priority: String,
    /// Seconds before a test of the job's restore, zero for none, or the
    /// default if unset.
    pub preflight: Option<u64>,
    /// Whether the job must not run where nothing can save it.
    pub needs_checkpoint: bool,
    /// Whether the command goes on from its own files if it runs again after
    /// an interruption.
    pub rerun: bool,
    /// Whether the submitter wants to be told when the job ends. Only the
    /// scheduler knows.
    pub notify: bool,
}

pub fn seconds(s: &str) -> Result<u64> {
    let (n, scale) = match s.as_bytes().last() {
        Some(b'd') => (&s[..s.len() - 1], 86400),
        Some(b'h') => (&s[..s.len() - 1], 3600),
        Some(b'm') => (&s[..s.len() - 1], 60),
        Some(b's') => (&s[..s.len() - 1], 1),
        _ => (s, 1),
    };
    n.parse::<std::num::NonZeroU64>()?
        .get()
        .checked_mul(scale)
        .ok_or_else(|| "duration overflow".into())
}

fn hex(s: &str) -> String {
    s.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}
fn unhex(s: &str) -> Result<String> {
    if !s.is_ascii() || !s.len().is_multiple_of(2) {
        return Err("invalid metadata".into());
    }
    Ok(String::from_utf8(
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16))
            .collect::<std::result::Result<_, _>>()?,
    )?)
}

impl Metadata {
    pub fn set(&mut self, key: &str, val: &str) -> Result<()> {
        match key {
            "after" | "after-all" if !val.is_empty() => {
                self.after.push((key == "after-all", val.into()))
            }
            "array" if self.array.is_none() => self.array = Some(crate::batch::range(val)?),
            "param" => self.params.push(val.into()),
            "name" => self.name = val.into(),
            "description" => self.description = val.into(),
            "time-limit" => self.limit = seconds(val)?,
            "retries" => self.retries = val.parse()?,
            "preflight" if val == "0" => self.preflight = Some(0),
            "preflight" => self.preflight = Some(seconds(val)?),
            "priority" if matches!(val, "high" | "normal" | "low") => self.priority = val.into(),
            "priority" => return Err("expected high, normal or low".into()),
            _ => return Err("invalid job option".into()),
        }
        Ok(())
    }
    pub fn header(&self) -> String {
        let mut out = String::new();
        for (key, s) in [
            ("name", &self.name),
            ("description", &self.description),
            ("priority", &self.priority),
        ] {
            if !s.is_empty() {
                out.push_str(&format!(" {key}={}", hex(s)));
            }
        }
        for (all, name) in &self.after {
            let key = if *all { "after-all" } else { "after" };
            out.push_str(&format!(" {key}={}", hex(name)));
        }
        for param in &self.params {
            out.push_str(&format!(" param={}", hex(param)));
        }
        if !self.dependencies.is_empty() {
            out.push_str(&format!(" depends={}", self.dependencies.join(",")));
        }
        if let Some((lo, hi)) = self.array {
            out.push_str(&format!(" array={lo}-{hi}"));
        }
        if let Some(i) = self.index {
            out.push_str(&format!(" index={i}"));
        }
        if !self.group.is_empty() {
            out.push_str(&format!(" group={} count={}", self.group, self.count));
        }
        if self.limit > 0 {
            out.push_str(&format!(" time-limit={}", self.limit));
        }
        if self.retries > 0 {
            out.push_str(&format!(" retries={}", self.retries));
        }
        // Workers from before preflights reject the field, so send it only
        // when set.
        if let Some(seconds) = self.preflight {
            out.push_str(&format!(" preflight={seconds}"));
        }
        // Only for workers whose probe says that they know these.
        if self.needs_checkpoint {
            out.push_str(" require-checkpoint=1");
        }
        if self.rerun {
            out.push_str(" rerun=1");
        }
        if self.notify {
            out.push_str(" notify=1");
        }
        out
    }
    pub fn decode(&mut self, key: &str, val: &str) -> Result<()> {
        match key {
            "depends" if val.split(',').all(queue::is_id) => {
                self.dependencies = val.split(',').map(str::to_owned).collect();
                return Ok(());
            }
            "index" => {
                self.index = Some(val.parse()?);
                return Ok(());
            }
            "group" if queue::is_id(val) => {
                self.group = val.into();
                return Ok(());
            }
            "count" => {
                self.count = val.parse()?;
                return Ok(());
            }
            "require-checkpoint" if val == "1" => {
                self.needs_checkpoint = true;
                return Ok(());
            }
            "rerun" if val == "1" => {
                self.rerun = true;
                return Ok(());
            }
            "notify" if val == "1" => {
                self.notify = true;
                return Ok(());
            }
            _ => {}
        }
        if matches!(
            key,
            "after" | "after-all" | "param" | "name" | "description" | "priority"
        ) {
            self.set(key, &unhex(val)?)
        } else {
            self.set(key, val)
        }
    }
}

pub fn read(dir: &Path, name: &str) -> String {
    queue::read_job_file(&dir.join(name))
        .ok()
        .and_then(|data| String::from_utf8(data).ok())
        .unwrap_or_default()
}
fn number(dir: &Path, name: &str) -> u64 {
    read(dir, name).trim().parse().unwrap_or(0)
}
fn put(dir: &Path, key: &str, val: u64) {
    let val = val.to_string();
    // Publishing syncs the disk, and peaks seldom change.
    if read(dir, key) != val {
        let _ = publish(dir, key, val.as_bytes());
    }
}

pub fn size(path: &Path) -> u64 {
    size_where(path, &|_| true)
}

// The size of the files at or below PATH that COUNTED accepts. The job decides
// how deep its directories go, so keep only one of them open at a time.
fn size_where(path: &Path, counted: &impl Fn(&fs::Metadata) -> bool) -> u64 {
    let Ok(m) = path.symlink_metadata() else {
        return 0;
    };
    let size = |m: &fs::Metadata| if counted(m) { m.len() } else { 0 };
    if m.is_file() {
        return size(&m);
    }
    let mut dirs = Vec::new();
    if m.is_dir() {
        dirs.push(path.to_owned());
    }
    let mut total = 0u64;
    let mut unread = None;
    while let Some(dir) = dirs.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            // A running job can remove its files meanwhile.
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                unread.get_or_insert(err);
                continue;
            }
        };
        for entry in entries.flatten() {
            // This does not follow links.
            let Ok(m) = entry.metadata() else {
                continue;
            };
            if m.is_file() {
                total = total.saturating_add(size(&m));
            } else if m.is_dir() {
                dirs.push(entry.path());
            }
        }
    }
    if let Some(err) = unread {
        eprintln!(
            "compute: {} takes more space than counted, since part of it cannot be read: {err}",
            path.display()
        );
    }
    total
}

/// The size of the files in the working tree of the job in DIR that may
/// differ from its inputs. The queue writes the job's command once its
/// inputs are in place, and a job that writes, renames or links a file
/// cannot keep its change time. Files below a renamed directory escape this.
pub fn changed(dir: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let work = dir.join("work");
    match dir.join("command").symlink_metadata() {
        Ok(command) => size_where(&work, &|file| {
            (file.ctime(), file.ctime_nsec()) >= (command.mtime(), command.mtime_nsec())
        }),
        Err(_) => size(&work),
    }
}

/// The memory a running job holds, without page cache. The kernel lets that
/// cache grow up to the job's limit and takes it back when others need it.
pub const HELD: &str = "held_bytes";
/// The most memory it held, in the same terms, but without GPU state that was
/// in host memory at the time.
pub const PEAK_HELD: &str = "peak_held_bytes";

/// What the job in DIR with cgroup GROUP holds for itself, or None while its
/// GPU state is in host memory too. The next reading shows what the job added
/// meanwhile, since its other threads can run on for part of that time.
pub fn own(dir: &Path, group: &crate::resources::Budget) -> Option<u64> {
    let parked = || dir.join(queue::GPU_PARKED).exists();
    if parked() {
        return None;
    }
    let held = group.held();
    // It could have begun to move meanwhile.
    (!parked()).then_some(held)
}
/// What the job in DIR had to save when its last image was complete, in bytes,
/// after the image's time.
const SAVED: &str = "saved_bytes";

/// What a dump of the job in DIR has to save now if the job HOLDS this much
/// memory. GPU state on the device comes on top.
fn to_dump(dir: &Path, holds: u64) -> u64 {
    if dir.join(queue::GPU_PARKED).exists() {
        holds
    } else {
        holds.saturating_add(number(dir, queue::VRAM_BYTES))
    }
}

/// How large the next image of the job in DIR may get if the job HOLDS this
/// much memory. The LAST one, as checkpoint gives it, shows how well it
/// compresses, but can be from long before the job grew.
pub fn next_image(dir: &Path, last: (u64, Option<SystemTime>), holds: u64) -> u64 {
    let now = to_dump(dir, holds);
    let (size, Some(written)) = last else {
        return now;
    };
    let record = read(dir, SAVED);
    let then = record
        .split_once(' ')
        .filter(|(image, _)| *image == queue::nanos(written).to_string())
        .and_then(|(_, bytes)| bytes.parse::<u64>().ok())
        .filter(|&then| then > 0);
    match then {
        Some(then) => ((size as f64 / then as f64 * now as f64) as u64).min(now.max(size)),
        None => now,
    }
}

/// The most VRAM that a GPU job occupied.
pub const PEAK_VRAM: &str = "peak_vram_bytes";
/// The CPU time a job used in its busiest stretch, as a percentage of one
/// CPU. An average over its whole run would hide a busy phase.
pub const PEAK_CPU: &str = "peak_cpu_percent";
/// The length of a stretch in milliseconds. A job that ends sooner counts
/// as one.
const STRETCH: u64 = 10_000;

/// The CPU use since the stretch that began at SINCE, if it ends now, at NOW
/// or with the job. Both are times in milliseconds with the CPU time used by
/// then in microseconds.
fn stretch(since: (u64, u64), now: (u64, u64), ends: bool) -> Option<u64> {
    let ms = now.0.saturating_sub(since.0);
    let first = since.0 == 0 && ends && ms > 0;
    (ms >= STRETCH || first).then(|| now.1.saturating_sub(since.1) / (ms * 10))
}

/// How long a job got less CPU time than it wanted, in milliseconds, counted
/// in stretches. Its CPU use then says little about what it needs.
pub const STARVED: &str = "cpu_starved_ms";

/// Whether a job on a machine with CORES was kept from the CPU for a stretch
/// of MS milliseconds, in which it kept BUSY percent of a CPU busy and some
/// process waited its turn for WAITED microseconds. Brief waits are normal,
/// and one that has the whole machine waits for itself.
fn starved(ms: u64, busy: u64, waited: u64, cores: usize) -> bool {
    // Half of the time that one busy process ran, however many there are.
    let long = busy.min(100) * ms * 5;
    waited > long.max(ms * 200) && busy < cores as u64 * 90
}

/// What the scheduler told the worker that a job would use.
pub const EXPECTED: &str = "expected";
/// The same for disk space. A worker keeps this beside the job's command.
pub const EXPECTED_DISK: &str = "expected_disk_bytes";
/// The disk space that a completed job's files took beyond its inputs.
pub const TOOK: &str = "disk_bytes";

/// Record the disk space that the completed job in DIR took. This only tells
/// what to expect of later runs, so make do with less if it takes long.
pub fn record_disk(dir: &Path) {
    if let Some(bytes) = crate::footprint::measure(dir, Duration::from_secs(10)) {
        put(dir, TOOK, bytes);
    }
}

/// What the files that a running job has written or changed take by now, with
/// those that its checkpoints keep.
pub const TAKEN: &str = "taken_bytes";

/// Notes from time to time what a running job has written, so that what it was
/// expected to take does not count again.
pub struct Meter(#[allow(dead_code)] mpsc::Sender<()>);

impl Meter {
    /// Watch the job in DIR, which has these INPUTS, until this is dropped, for
    /// the first time after REST. A large tree takes long to walk, so leave the
    /// drain out of it and rest much longer in between.
    pub fn new(dir: &Path, inputs: crate::footprint::Inputs, mut rest: Duration) -> Self {
        let (ended, end) = mpsc::channel();
        let dir = dir.to_owned();
        let started = thread::Builder::new().spawn(move || {
            while end.recv_timeout(rest) == Err(mpsc::RecvTimeoutError::Timeout) {
                let start = Instant::now();
                let ended = || end.try_recv() == Err(mpsc::TryRecvError::Disconnected);
                let Some(taken) = crate::footprint::taken(&dir, inputs, &ended) else {
                    break;
                };
                // Publishing syncs the disk, so leave out small changes.
                if taken.abs_diff(number(&dir, TAKEN)) > (1 << 20).max(taken / 50) {
                    put(&dir, TAKEN, taken);
                }
                rest = (start.elapsed() * 50).max(Duration::from_secs(60));
            }
        });
        if let Err(err) = started {
            eprintln!("compute: cannot follow what the job writes: {err}");
        }
        Self(ended)
    }
}

pub struct Usage<'a> {
    dir: &'a Path,
    group: Option<&'a crate::resources::Budget>,
    start: Instant,
    previous: u64,
    cpu: u64,
    last: u64,
    /// When the current stretch began, and the CPU time used by then.
    stretch: (u64, u64),
    /// How long processes had waited for a CPU by then.
    queued: u64,
    pub limit: u64,
    /// Whether to keep the job from outgrowing its expected size.
    pub contained: bool,
    /// Whether the log says that the job took too much VRAM to return.
    pub explained: bool,
    /// The time the job spent held for others, which its limit leaves out.
    waited: Duration,
    /// When to measure a GPU job's VRAM next, in milliseconds.
    gpu: Option<u64>,
    energy: energy::Meter,
    /// When to record its energy next, in milliseconds.
    record_energy: u64,
    /// When the last image was written of which the job's records tell what
    /// went into it.
    image: Option<SystemTime>,
}
impl<'a> Usage<'a> {
    pub fn new(
        dir: &'a Path,
        group: Option<&'a crate::resources::Budget>,
        limit: u64,
        resume: bool,
        gpu: bool,
    ) -> Self {
        if resume {
            put(dir, "restores", number(dir, "restores") + 1);
        }
        Self {
            dir,
            group,
            start: Instant::now(),
            previous: number(dir, "runtime_ms"),
            cpu: number(dir, "cpu_us"),
            last: 0,
            stretch: (0, 0),
            queued: 0,
            limit,
            contained: false,
            explained: false,
            waited: Duration::ZERO,
            gpu: gpu.then_some(0),
            energy: energy::Meter::new(dir, gpu),
            record_energy: 0,
            image: None,
        }
    }
    /// Leave TIME out of the job's running time.
    pub fn waited(&mut self, time: Duration) {
        self.waited += time;
    }
    /// The job's cgroup, where the worker delegates one.
    pub fn group(&self) -> Option<&'a crate::resources::Budget> {
        self.group
    }
    pub fn tick(&mut self, force: bool) -> bool {
        let ms = self.start.elapsed().as_millis() as u64;
        let runtime = (ms + self.previous).saturating_sub(self.waited.as_millis() as u64);
        if ms - self.last >= 1000 || force {
            self.last = ms;
            put(self.dir, "runtime_ms", runtime);
            if let Some(g) = self.group {
                if !force && let Err(error) = g.refresh() {
                    eprintln!("compute: cannot update CPU quota: {error}");
                }
                let cpu = read(&g.path, "cpu.stat")
                    .lines()
                    .find_map(|l| l.strip_prefix("usage_usec ")?.parse::<u64>().ok())
                    .unwrap_or(0);
                put(self.dir, "cpu_us", self.cpu + cpu);
                let parked = self.dir.join(queue::GPU_PARKED).exists();
                self.energy.tick(ms, cpu, parked);
                if force || ms >= self.record_energy {
                    self.record_energy = ms + 10_000;
                    for (name, joules) in self.energy.used() {
                        put(self.dir, name, joules);
                    }
                }
                if let Some(busy) = stretch(self.stretch, (ms, cpu), force) {
                    let time = ms - self.stretch.0;
                    self.stretch = (ms, cpu);
                    put(self.dir, PEAK_CPU, busy.max(number(self.dir, PEAK_CPU)));
                    let queued = g.queued_for_cpu();
                    let waited = queued.saturating_sub(self.queued);
                    self.queued = queued;
                    let cores = thread::available_parallelism().map_or(1, |n| n.get());
                    if g.throttled() || starved(time, busy, waited, cores) {
                        put(self.dir, STARVED, number(self.dir, STARVED) + time);
                    }
                }
                put(self.dir, "memory_bytes", number(&g.path, "memory.current"));
                put(
                    self.dir,
                    "peak_bytes",
                    number(&g.path, "memory.peak").max(number(self.dir, "peak_bytes")),
                );
                let held = g.held();
                put(self.dir, HELD, held);
                self.follow_images(held);
                // The kernel keeps no peak of this, so a sample can miss one.
                if let Some(own) = own(self.dir, g) {
                    put(self.dir, PEAK_HELD, own.max(number(self.dir, PEAK_HELD)));
                }
                if self.gpu.is_some_and(|next| !force && ms >= next) {
                    self.gpu = Some(ms + 2000);
                    self.sample_gpu();
                }
            }
        }
        self.limit > 0 && runtime / 1000 >= self.limit
    }

    /// Once the job has a new image, record what the job had to save, given
    /// what it HOLDS. A job that is still being restored holds less.
    fn follow_images(&mut self, holds: u64) {
        let written = checkpoint_time(self.dir);
        if written == self.image || crate::snapshot::restoring(&self.dir.join("compute/jobs/task"))
        {
            return;
        }
        self.image = written;
        if let Some(written) = written {
            let record = format!("{} {}", queue::nanos(written), to_dump(self.dir, holds));
            let _ = queue::publish(self.dir, SAVED, record.as_bytes());
        }
    }

    /// Measure a GPU job's VRAM now and return it. Keep room for that much
    /// in the worker's admission and the job's limit, since parking and
    /// dumps move it into host memory. A parked job occupies none, so keep
    /// the last reading that found some.
    pub fn sample_gpu(&self) -> u64 {
        let seen = number(self.dir, queue::VRAM_BYTES);
        let Some(g) = self.group else {
            return seen;
        };
        let ours = fs::read_to_string(g.path.join("cgroup.procs")).unwrap_or_default();
        let Some(found) = crate::resources::gpu_processes(&ours) else {
            return seen;
        };
        let parked = self.dir.join(queue::GPU_PARKED).exists();
        let total = found.iter().map(|(_, bytes)| bytes).sum();
        let Some(bytes) = remembered(seen, total, parked) else {
            return seen;
        };
        let by_pid: String = found
            .iter()
            .map(|(pid, bytes)| format!("{pid} {bytes}\n"))
            .collect();
        if by_pid != read(self.dir, queue::VRAM_BY_PID) {
            let _ = publish(self.dir, queue::VRAM_BY_PID, by_pid.as_bytes());
        }
        if bytes != seen {
            put(self.dir, queue::VRAM_BYTES, bytes);
            put(self.dir, PEAK_VRAM, bytes.max(number(self.dir, PEAK_VRAM)));
        }
        if let Err(error) = g.cover(bytes) {
            eprintln!("compute: cannot raise the memory limit for GPU state: {error}");
        }
        bytes
    }
}

/// The VRAM that a job needs on the device after it was SEEN to hold some and
/// FOUND to hold this much now, if that says anything new. A PARKED job can
/// have left a part there, but needs room for all of it to return.
fn remembered(seen: u64, found: u64, parked: bool) -> Option<u64> {
    (found > if parked { seen } else { 0 }).then_some(found)
}

impl Drop for Usage<'_> {
    fn drop(&mut self) {
        self.tick(true);
        put(self.dir, "memory_bytes", 0);
        put(self.dir, HELD, 0);
    }
}

pub fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\0'..='\x1f' => out.push_str(&format!("\\u{:04x}", c as u32)),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A stable name for a job's state, for scripts. A scheduler's record is
/// "waiting" for a worker or "assigned" while that worker cannot be asked.
pub fn phase(dir: &Path, gpu: bool) -> &'static str {
    if dir.join("result").exists() {
        return match read(dir, "result").as_str() {
            "completed" => "completed",
            result if result.starts_with("dependency failed") => "dependency_failed",
            "cancelled" => "cancelled",
            "timed out" => "timed_out",
            queue::WITHDRAWN => "withdrawn",
            result if result.starts_with("interrupted") => "interrupted",
            result if result.starts_with("failed to start") => "failed_to_start",
            _ => "failed",
        };
    }
    if dir.join("cancel").exists() {
        return "cancelling";
    }
    if !queue::scheduling()
        && crate::storage::available(&queue::root()).is_ok_and(|space| space == 0)
    {
        return "waiting_for_disk";
    }
    if queue::pause_holds(&queue::root(), dir)
        || (gpu
            && !dir.join("route").exists()
            && crate::pressure::pause().as_deref() == Some(b"--gpu"))
    {
        return "paused";
    }
    if dir.join("route").exists() {
        return if read(dir, "assigned").contains(' ') {
            "assigned"
        } else {
            "waiting"
        };
    }
    if dir.join("started").exists() {
        "running"
    } else if dir.join("retries").exists() {
        // Between attempts, in the working tree of the last one.
        "retrying"
    } else {
        "queued"
    }
}

/// The last line a job wrote to $COMPUTE_PROGRESS, printable and at most 80
/// characters long. Only its final 4 KiB are read.
pub fn progress(dir: &Path) -> String {
    let Ok(mut file) = queue::open_job_file(
        &dir.join(queue::PROGRESS),
        fs::OpenOptions::new().read(true),
    ) else {
        return String::new();
    };
    let mut data = Vec::new();
    let end = file.seek(SeekFrom::End(0)).unwrap_or(0);
    if file
        .seek(SeekFrom::Start(end.saturating_sub(4096)))
        .is_err()
        || file.take(4096).read_to_end(&mut data).is_err()
    {
        return String::new();
    }
    let text = String::from_utf8_lossy(&data);
    let line = text.lines().rev().find(|line| !line.trim().is_empty());
    let line: String = line
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    line.trim().chars().take(80).collect()
}

/// Why each worker could not start a held job: host, whether the reason
/// lasts, and the reason.
pub fn waiting(dir: &Path) -> Vec<(String, bool, String)> {
    read(dir, crate::scheduler::WAITING)
        .lines()
        .filter_map(|line| {
            let (host, rest) = line.split_once(' ')?;
            let (lasting, reason) = rest.split_once(' ')?;
            Some((host.into(), lasting == "1", reason.into()))
        })
        .collect()
}

fn held(dir: &Path) -> String {
    let needs = read(dir, crate::batch::NEEDS);
    if !needs.is_empty() {
        let mut ids = needs
            .lines()
            .filter(|id| !queue::root().join(id).join("result").exists());
        if let Some(first) = ids.next() {
            let n = ids.count();
            return if n == 0 {
                format!("waiting for {first}")
            } else {
                format!("waiting for {first} and {n} more")
            };
        }
        return "checking dependencies".into();
    }
    let target = read(dir, "route");
    let target = target.split_whitespace().next().unwrap_or("worker");
    let reasons = waiting(dir);
    if reasons.is_empty() {
        return format!("waiting for {target}");
    }
    let list = reasons
        .iter()
        .map(|(host, _, reason)| format!("{host}: {reason}"))
        .collect::<Vec<_>>()
        .join("; ");
    if reasons.iter().all(|(_, lasting, _)| *lasting) {
        format!("waiting for {target}: no worker can run it ({list})")
    } else {
        format!("waiting for {target} ({list})")
    }
}

/// Why the job in DIR is paused: by someone, or by the worker's monitor.
fn pause_cause(dir: &Path, gpu: bool) -> Option<String> {
    if dir.join("paused").exists() {
        return Some("manual".into());
    }
    queue::pause_cause(&queue::root())
        .or_else(|| queue::outgrown(dir).then(|| "waiting-to-run-alone".into()))
        // The monitor parks GPU jobs alone without pausing the queue.
        .or_else(|| {
            (gpu && !queue::scheduling())
                .then(queue::monitor_cause)
                .flatten()
        })
}

pub fn state(dir: &Path, gpu: bool) -> String {
    let report = progress(dir);
    let phase = phase(dir, gpu);
    // Only someone can end a manual pause. The monitor's lifts itself.
    let shown = match phase {
        "paused" => pause_cause(dir, gpu).map_or_else(
            || phase.to_owned(),
            |cause| format!("paused ({})", queue::describe_pause(&cause)),
        ),
        _ => phase.to_owned(),
    };
    let state = match phase {
        "assigned" => format!("assigned to {} ({})", host(dir), read(dir, "progress")),
        "waiting" => held(dir),
        // The scheduler counts it by the first word.
        "running" | "retrying" if dir.join(crate::rerun::LINGERS).exists() => {
            format!("{shown} (waiting for its last attempt to end)")
        }
        "running" | "paused" if !read(dir, queue::GPU_WAIT).is_empty() => {
            format!(
                "{shown}, GPU state in host memory ({})",
                read(dir, queue::GPU_WAIT)
            )
        }
        "paused" if !read(dir, queue::GPU_HELD).is_empty() => {
            format!(
                "{shown}, GPU state on the device ({})",
                read(dir, queue::GPU_HELD)
            )
        }
        "running" | "paused" if !report.is_empty() => format!("{shown}: {report}"),
        "paused" => shown,
        "running" => "running / recovering".into(),
        // A job that has run cannot move, so its scheduler must not read
        // this as a job still waiting to start.
        "waiting_for_disk" if queue::begun(dir) => "waiting for disk space to continue".into(),
        "waiting_for_disk" => "waiting for disk space".into(),
        phase if !dir.join("result").exists() => phase.into(),
        _ => return read(dir, "result"),
    };
    // A job compute could not start yet says why, as does one that it could
    // not restore.
    let error = read(dir, "start_error");
    if error.is_empty() || (dir.join("started").exists() && !queue::deferred(dir)) {
        state
    } else {
        format!("{state} (could not start: {error})")
    }
}

/// The worker a scheduler assigned the job to, or a worker's own name for
/// itself as its scheduler delivered it.
pub fn host(dir: &Path) -> String {
    match read(dir, "assigned").split_once(' ') {
        Some((host, _)) => host.to_owned(),
        None => read(dir, "host"),
    }
}

fn json_number(dir: &Path, name: &str) -> String {
    read(dir, name)
        .trim()
        .parse::<i64>()
        .map_or("null".into(), |n| n.to_string())
}

fn json_text(value: String) -> String {
    if value.is_empty() {
        "null".into()
    } else {
        quote(&value)
    }
}

// The memory that ran out, as recorded in the job's oom file.
fn json_oom(dir: &Path) -> String {
    let oom = read(dir, "oom");
    match oom.split_once(' ') {
        Some(("limit", bytes)) if bytes.parse::<u64>().is_ok() => {
            format!(r#"{{"scope":"limit","limit_bytes":{bytes}}}"#)
        }
        _ if oom == "host" => r#"{"scope":"host"}"#.into(),
        _ => "null".into(),
    }
}

/// The images of a job's last complete checkpoint, and their directory.
fn last_images(dir: &Path) -> (PathBuf, Vec<PathBuf>) {
    let task = dir.join("compute/jobs/task");
    let current = task.join("current");
    let saved = if current.exists() { current } else { task };
    let images = if crate::snapshot::generational(&saved).unwrap_or(false) {
        crate::snapshot::newest(&saved).unwrap_or_default()
    } else {
        fs::read_dir(&saved)
            .into_iter()
            .flatten()
            .flatten()
            .map(|file| file.path())
            .filter(|path| path.extension().is_some_and(|e| e == "dmtcp" || e == "img"))
            .collect()
    };
    (saved, images)
}

fn written(images: &[PathBuf]) -> Option<SystemTime> {
    let modified = |path: &PathBuf| path.symlink_metadata().and_then(|m| m.modified()).ok();
    images.iter().filter_map(modified).max()
}

/// When a job's last complete checkpoint was written.
pub fn checkpoint_time(dir: &Path) -> Option<SystemTime> {
    written(&last_images(dir).1)
}

/// The size of a job's last complete checkpoint and when it was written. The
/// size includes the files that DMTCP saved with the images.
pub fn checkpoint(dir: &Path) -> (u64, Option<SystemTime>) {
    let (saved, images) = last_images(dir);
    (crate::snapshot::bytes(&saved, &images), written(&images))
}

/// Whether a restore could use the job's last checkpoint. An image without the
/// copy of the working tree that belongs to it cannot be used.
pub fn restorable(dir: &Path) -> bool {
    let task = dir.join("compute/jobs/task");
    (!task.join("paired").exists() || task.join("current").exists())
        && checkpoint_time(dir).is_some()
}

pub fn inspect(id: &str, json: bool) -> Result<()> {
    let dir = queue::root().join(id);
    if json {
        println!("{}", record(&dir, id)?);
    } else {
        for (k, v) in details(&dir, id)? {
            println!("{k:20} {v}");
        }
    }
    Ok(())
}

/// What inspect knows about job ID in DIR, as one JSON object.
pub fn record(dir: &Path, id: &str) -> Result<String> {
    let fields: Vec<_> = details(dir, id)?
        .iter()
        .map(|(k, v)| format!("\"{k}\":{v}"))
        .collect();
    Ok(format!("{{{}}}", fields.join(",")))
}

fn details(d: &Path, id: &str) -> Result<Vec<(&'static str, String)>> {
    let job = queue::load(d)?;
    let engine = job.engine();
    let meta = job.meta;
    let (bytes, written) = checkpoint(d);
    let age = written.and_then(|t| t.elapsed().ok()).map(|t| t.as_secs());
    // Job IDs record their submission time in nanoseconds.
    let submitted = id[2..].parse::<u128>().map_or(0, |n| n / 1_000_000_000);
    let mut fields = vec![
        ("id", quote(id)),
        ("name", quote(&meta.name)),
        (
            "array_index",
            meta.index.map_or_else(|| "null".into(), |i| i.to_string()),
        ),
        ("array_id", json_text(meta.group.clone())),
        (
            "dependencies",
            format!(
                "[{}]",
                meta.dependencies
                    .iter()
                    .map(|id| quote(id))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        ),
        ("description", quote(&meta.description)),
        ("state", quote(phase(d, job.request.gpu))),
        ("status", quote(&state(d, job.request.gpu))),
        ("result", json_text(read(d, "result"))),
        ("exit_code", json_number(d, "exit")),
        ("signal", json_number(d, "signal")),
        ("oom", json_oom(d)),
        (
            "started",
            (d.join("started_at").exists() || d.join("started").exists()).to_string(),
        ),
        ("start_error", json_text(read(d, "start_error"))),
        ("host", json_text(host(d))),
        ("progress", json_text(progress(d))),
        ("submitted_at", submitted.to_string()),
        ("started_at", json_number(d, "started_at")),
        ("finished_at", json_number(d, "finished_at")),
        ("priority", quote(&read(d, "priority"))),
        ("checkpoint", quote(engine)),
        (
            "checkpoint_reason",
            json_text(queue::engine_reason(d).unwrap_or_default()),
        ),
        (
            "checkpoint_age_s",
            age.map_or("null".into(), |v| v.to_string()),
        ),
        ("checkpoint_bytes", bytes.to_string()),
        (
            "checkpoint_interval_s",
            if job.interval == 0 {
                "null".into()
            } else {
                let task = d.join("compute/jobs/task");
                let interval = crate::pace::interval(&task, job.interval, job.fixed);
                interval.as_secs().to_string()
            },
        ),
        (
            "checkpoints",
            format!(
                "[{}]",
                crate::rollback::kept(&d.join("compute/jobs/task"))
                    .iter()
                    .map(|checkpoint| checkpoint.json())
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        ),
        ("output_bytes", size(&d.join("work")).to_string()),
        (
            "preflight",
            quote(&match (job.interval, meta.preflight) {
                (0, _) => "none".into(),
                (_, Some(0)) => "off".into(),
                _ => Some(read(d, queue::PREFLIGHT))
                    .filter(|state| !state.is_empty())
                    .unwrap_or_else(|| "pending".into()),
            }),
        ),
        ("time_limit_s", meta.limit.to_string()),
        ("retry_limit", meta.retries.to_string()),
        (
            "reruns",
            if meta.rerun {
                crate::rerun::Record::read(d).reruns.to_string()
            } else {
                "null".into()
            },
        ),
    ];
    for key in [
        "runtime_ms",
        "cpu_us",
        "memory_bytes",
        "peak_bytes",
        "restores",
        "input_bytes",
        "retries",
    ] {
        fields.push((key, number(d, key).to_string()));
    }
    // Workers measure these only for jobs in a cgroup of their own.
    for key in [
        HELD,
        PEAK_HELD,
        PEAK_VRAM,
        PEAK_CPU,
        STARVED,
        energy::CPU,
        energy::GPU,
        TOOK,
    ] {
        fields.push((key, json_number(d, key)));
    }
    // A scheduler's copy of the submission leaves this out.
    let expected = if queue::scheduling() {
        read(d, EXPECTED)
    } else {
        job.request.expectation()
    };
    let mut expected = expected.split(' ').filter(|size| !size.is_empty());
    for key in ["expected_cpus", "expected_bytes", "expected_vram_bytes"] {
        fields.push((key, expected.next().unwrap_or("null").into()));
    }
    fields.push((EXPECTED_DISK, json_number(d, EXPECTED_DISK)));
    let waiting: Vec<_> = waiting(d)
        .iter()
        .map(|(host, lasting, reason)| {
            format!(
                r#"{{"host":{},"reason":{},"lasting":{lasting}}}"#,
                quote(host),
                quote(reason)
            )
        })
        .collect();
    fields.push(("waiting", format!("[{}]", waiting.join(","))));
    Ok(fields)
}

pub fn clean(age: &str) -> Result<()> {
    let age = Duration::from_secs(seconds(age)?);
    let _guard = queue::scheduling()
        .then(|| crate::batch::lock(&queue::root()))
        .transpose()?;
    let pinned = if queue::scheduling() {
        crate::batch::pinned(&queue::root())?
    } else {
        Default::default()
    };
    let root = queue::root();
    let mut failed = false;
    for id in queue::ids(&root)? {
        let d = root.join(&id);
        if !pinned.contains(&id)
            && let Ok(result) = d.join("result").metadata()
            && result.modified()?.elapsed().is_ok_and(|t| t >= age)
            && !root.join("pending").join(&id).exists()
            && !d.join("route").exists()
            && (!d.join("delivery").exists() || d.join("collected").exists())
            && !d.is_symlink()
        {
            let lock = match queue::open_job(&d) {
                Ok(lock) => lock,
                Err(err) => {
                    eprintln!("compute: cannot open {id}: {err}");
                    failed = true;
                    continue;
                }
            };
            if lock.try_lock().is_err() {
                continue;
            }
            match crate::reclaim::remove_job(&d) {
                Ok(()) => println!("{id}"),
                Err(err) => {
                    eprintln!("compute: {err}");
                    failed = true;
                }
            }
        }
    }
    if failed {
        return Err("some files could not be removed".into());
    }
    Ok(())
}

/// Lock a finished job's directory. Collection and the drain release it
/// shortly after publishing the result.
pub fn finished(d: &Path) -> Result<File> {
    if !d.symlink_metadata().is_ok_and(|m| m.is_dir()) || !d.join("command").is_file() {
        return Err("unknown job".into());
    }
    if !d.join("result").is_file() {
        return Err("job has not finished".into());
    }
    let lock = queue::open_job(d)?;
    lock.lock()?;
    Ok(lock)
}

/// Remove one finished job and its record. A worker keeps a delivered job
/// until its scheduler acknowledges collection.
pub fn remove(id: &str) -> Result<()> {
    let root = queue::root();
    let d = root.join(id);
    let _lock = finished(&d)?;
    if root.join("pending").join(id).exists() {
        return Err("job is still queued".into());
    }
    if d.join("delivery").exists() && !d.join("collected").exists() {
        return Err("the scheduler has not collected this job".into());
    }
    crate::reclaim::remove_job(&d)
}

// The exit status that waiting on a finished job reports.
fn exit_code(dir: &Path) -> i32 {
    match read(dir, "result").as_str() {
        "completed" => 0,
        "cancelled" => 130,
        "timed out" => 124,
        result if result.starts_with("failed to start") => 125,
        _ => read(dir, "exit")
            .parse::<i32>()
            .ok()
            .filter(|n| *n != 0)
            .unwrap_or(1),
    }
}

/// The exit status of a command whose reader went away, as after SIGPIPE.
pub const READER_GONE: i32 = 141;

/// Whether nobody can read standard output any more. sshd closes its end
/// of a command's pipes when the client's channel closes, so a remote
/// command that writes nothing for a while can still notice and exit.
pub fn reader_gone() -> bool {
    const POLLERR: i16 = 0x8;
    const POLLHUP: i16 = 0x10;
    let mut out = sys::PollFd {
        fd: 1,
        events: 0,
        revents: 0,
    };
    // SAFETY: one valid pollfd and a zero timeout.
    unsafe { sys::poll(&mut out, 1, 0) == 1 && out.revents & (POLLERR | POLLHUP) != 0 }
}

/// Wait until every job, or with ANY the first of them, has finished. With
/// several jobs or ANY, report each finished job on its own line, as a JSON
/// record with JSON. A single job prints only its JSON record, if asked.
/// Returns the first nonzero exit status of the reported jobs, in the order
/// given, or zero.
pub fn wait(ids: &[&str], any: bool, json: bool) -> Result<i32> {
    let root = queue::root();
    for id in ids {
        if !root.join(id).join("command").is_file() {
            return Err(format!("unknown job: {id}").into());
        }
    }
    let mut waiting = ids.to_vec();
    let mut reported = Vec::new();
    loop {
        for id in waiting.clone() {
            let dir = root.join(id);
            if dir.join("result").exists() {
                if json {
                    inspect(id, true)?;
                } else if ids.len() > 1 || any {
                    println!("{id} {}", read(&dir, "result"));
                }
                waiting.retain(|other| *other != id);
                reported.push(id);
            } else if !dir.exists() {
                return Err(format!("job removed: {id}").into());
            }
        }
        if waiting.is_empty() || (any && !reported.is_empty()) {
            break;
        }
        if reader_gone() {
            return Ok(READER_GONE);
        }
        thread::sleep(Duration::from_millis(250));
    }
    Ok(ids
        .iter()
        .filter(|id| reported.contains(id))
        .map(|id| exit_code(&root.join(id)))
        .find(|code| *code != 0)
        .unwrap_or(0))
}

pub fn action(action: &str, id: &str, extra: Option<&str>) -> Result<()> {
    let d = queue::root().join(id);
    if !d.join("command").is_file() {
        return Err("unknown job".into());
    }
    match action {
        "inspect" => return inspect(id, extra == Some("--json")),
        "snapshot" if queue::scheduling() && extra.is_none() => {
            println!("{}", crate::scheduler::snapshot(id)?);
            return Ok(());
        }
        "snapshot" if !queue::scheduling() => {
            return crate::transfer::freeze(id, extra == Some("--remove"));
        }
        "grant" => {
            let grant = match extra {
                Some(host) if queue::scheduling() => crate::scheduler::grant(id, host)?,
                None if !queue::scheduling() => crate::offer::grant(&queue::root(), id)?,
                _ => return Err("expected the worker that ran the job".into()),
            };
            println!("{grant}");
            return Ok(());
        }
        "follow" => {
            let mut file = None;
            loop {
                let done = d.join("result").exists();
                if file.is_none() {
                    file = queue::open_job_file(&d.join("log"), fs::OpenOptions::new().read(true))
                        .ok();
                }
                if let Some(f) = &mut file {
                    io::copy(f, &mut io::stdout())?;
                    io::stdout().flush()?;
                }
                if done {
                    return Ok(());
                }
                if !d.exists() {
                    return Err("job removed".into());
                }
                if reader_gone() {
                    std::process::exit(READER_GONE);
                }
                thread::sleep(Duration::from_millis(200));
            }
        }
        "retry" => {
            if !d.join("result").exists() {
                return Err("job has not finished".into());
            }
            if d.join(crate::batch::NEEDS).exists() {
                return Err(
                    "unsatisfied dependencies, resubmit with successful prerequisites".into(),
                );
            }
            // Its scheduler places it again. A redelivery replaces this copy.
            if read(&d, "result") == queue::WITHDRAWN {
                return Err("this job was handed back to its scheduler".into());
            }
            // Collection may still hold the lock briefly after publishing the result.
            let lock = File::open(&d)?;
            lock.lock()?;
            let target = read(&d, "target");
            let token = if queue::scheduling() {
                // The inputs may cross the network, so find a target that is
                // gone first.
                let (host, _) = target.split_once(' ').ok_or("missing original target")?;
                crate::scheduler::eligible(host)?;
                crate::scheduler::clone_input(&d)?
            } else {
                crate::transfer::stage(queue::DEFAULT_ROOT, None, &d.join("work"))?
            };
            let mut original = queue::decode(&queue::read_job_file(&d.join("command"))?)?;
            original.meta.rerun |= d.join(crate::rerun::RERUN).exists();
            // A command which ran already passed its dependency barrier.
            original.meta.dependencies.clear();
            let command = original.encode();
            let id = if queue::scheduling() {
                let (host, wake) = target.split_once(' ').ok_or("missing original target")?;
                let release = d.join(crate::scheduler::RELEASE).exists();
                let lineage = crate::scheduler::Lineage::of(&d);
                let input = Some(lineage.input(&token));
                crate::scheduler::hold(&command, input, host, wake == "1", release)?
            } else {
                queue::enqueue(&command, Some(&token))?
            };
            println!("{id}");
            return Ok(());
        }
        _ => {}
    }
    if d.join("result").exists() {
        return Err("job already finished".into());
    }
    let _route_lock = if d.join("route").exists() {
        let lock = File::open(&d)?;
        lock.try_lock()
            .map_err(|_| "dispatch in progress, check the assignment first")?;
        Some(lock)
    } else {
        None
    };
    if d.join("assigned").exists() {
        return Err("assignment changed, retry the command".into());
    }
    match action {
        "pause" => publish(&d, "paused", b"")?,
        "resume" => {
            if d.join("paused").exists() {
                fs::remove_file(d.join("paused"))?;
                File::open(&d)?.sync_all()?;
            }
        }
        "restore" => {
            let job = queue::load(&d)?;
            let wanted = extra.map(str::parse).transpose()?;
            crate::rollback::command(&d, &job, wanted)?;
        }
        "priority" => publish(&d, "priority", extra.ok_or("missing priority")?.as_bytes())?,
        "checkpoint" => {
            let job = queue::load(&d)?;
            if job.interval == 0
                || !d.join("started").exists()
                || phase(&d, job.request.gpu) == "paused"
            {
                return Err("expected a running checkpointable job".into());
            }
            publish(&d, "checkpoint", b"")?;
            println!("checkpoint requested");
        }
        _ => return Err(crate::help::usage(action).into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_partly_parked_job_still_needs_all_its_vram() {
        assert_eq!(remembered(100, 60, false), Some(60));
        assert_eq!(remembered(100, 60, true), None);
        assert_eq!(remembered(100, 120, true), Some(120));
        // Parked state holds none.
        assert_eq!(remembered(100, 0, false), None);
        assert_eq!(remembered(0, 0, true), None);
    }

    #[test]
    fn a_running_jobs_files_are_measured_apart_from_its_inputs() {
        let dir = std::env::temp_dir().join(format!("compute-meter-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("work")).unwrap();
        // Some filesystems compress what they can.
        let write = |name: &str, mib: u64| {
            let mut data = Vec::new();
            let random = File::open("/dev/urandom").unwrap();
            random.take(mib << 20).read_to_end(&mut data).unwrap();
            fs::write(dir.join(name), data).unwrap();
        };
        write("work/input", 5);
        std::thread::sleep(Duration::from_millis(20));
        publish(&dir, "command", b"0\0true\0").unwrap();
        write("work/output", 3);
        // Others, such as ZFS, tell what a file takes only later.
        if !crate::footprint::exact(&dir.join("work/output")) {
            fs::remove_dir_all(&dir).unwrap();
            return;
        }
        let inputs = crate::footprint::Inputs::of(&dir, false);
        let meter = Meter::new(&dir, inputs, Duration::from_millis(10));
        let deadline = Instant::now() + Duration::from_secs(10);
        while number(&dir, TAKEN) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(meter);
        let taken = number(&dir, TAKEN);
        record_disk(&dir);
        let took = number(&dir, TOOK);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(taken, 3 << 20);
        assert!((3 << 20..(3 << 20) + 65536).contains(&took), "{took}");
    }

    #[test]
    fn a_checkpoint_counts_the_deleted_files_that_it_saved() {
        let dir = std::env::temp_dir().join(format!("compute-size-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let task = dir.join("compute/jobs/task");
        let write = |name: &str, bytes: usize| {
            let path = task.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, vec![0; bytes]).unwrap();
        };
        write("generation-1/ckpt_x.dmtcp", 1);
        write("generation-1/ckpt_x_files/open_1", 2);
        write("generation-1/ckpt_y.dmtcp", 4);
        let all = || {
            let listed = crate::rollback::kept(&task);
            (checkpoint(&dir).0, listed.last().unwrap().bytes)
        };
        let alone = all();
        // A pair has links to all of them.
        write("a/ckpt_x.dmtcp", 1);
        write("a/ckpt_y.dmtcp", 4);
        write("a/deleted/generation-1/ckpt_x_files/open_1", 2);
        std::os::unix::fs::symlink("a", task.join("current")).unwrap();
        let paired = all();
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!((alone, paired), ((7, 7), (7, 7)));
    }

    #[test]
    fn a_busy_phase_shows_in_the_cpu_use() {
        // Nothing to report until a stretch is over.
        assert_eq!(stretch((0, 0), (9_999, 500_000), false), None);
        assert_eq!(stretch((0, 0), (10_000, 25_000_000), false), Some(250));
        assert_eq!(stretch((10_000, 0), (20_000, 100_000), false), Some(1));
        // A short job counts as a whole, but not a longer one's last moments.
        assert_eq!(stretch((0, 0), (2_000, 3_000_000), true), Some(150));
        assert_eq!(stretch((10_000, 0), (10_100, 400_000), true), None);
        assert_eq!(stretch((0, 0), (0, 5), true), None);
    }

    #[test]
    fn a_job_that_others_keep_from_the_cpu_is_starved() {
        // Two of eight CPUs, while something waited most of the time.
        assert!(starved(10_000, 200, 6_000_000, 8));
        assert!(!starved(10_000, 200, 4_000_000, 8));
        // A process that got a tenth of a CPU, and one that seldom ran.
        assert!(starved(10_000, 10, 4_000_000, 8));
        assert!(!starved(10_000, 10, 1_000_000, 8));
        // With more threads than CPUs, it only competes with itself.
        assert!(!starved(10_000, 790, 9_900_000, 8));
    }

    #[test]
    fn only_files_changed_since_the_job_arrived_count() {
        use std::time::Duration;
        let dir = std::env::temp_dir().join(format!("compute-changed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let work = dir.join("work");
        fs::create_dir_all(work.join("sub")).unwrap();
        for (name, bytes) in [("kept", 1), ("sub/kept", 2), ("edited", 4), ("moved", 8)] {
            fs::write(work.join(name), vec![0; bytes]).unwrap();
        }
        assert_eq!(changed(&dir), 15);
        // Longer than the clock of file times takes to tick.
        let tick = || std::thread::sleep(Duration::from_millis(50));
        tick();
        fs::write(dir.join("command"), "").unwrap();
        assert_eq!(changed(&dir), 0);
        tick();
        // A job can put a file's size and modification time back.
        let edited = fs::File::options().write(true).open(work.join("edited"));
        let edited = edited.unwrap();
        let time = edited.metadata().unwrap().modified().unwrap();
        std::io::Write::write_all(&mut &edited, b"fake").unwrap();
        edited.set_modified(time).unwrap();
        fs::rename(work.join("moved"), work.join("sub/moved")).unwrap();
        fs::write(work.join("sub/new"), [0; 16]).unwrap();
        assert_eq!((changed(&dir), size(&work)), (28, 31));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn progress_is_one_short_line_from_a_regular_file() {
        let dir = std::env::temp_dir().join(format!("compute-progress-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let report = dir.join(queue::PROGRESS);
        fs::write(
            &report,
            format!("{}\n{}\n\n", "x".repeat(5000), "é".repeat(100)),
        )
        .unwrap();
        assert_eq!(progress(&dir), "é".repeat(80));
        fs::write(&report, "first\nsecond\tline\r\n").unwrap();
        assert_eq!(progress(&dir), "second line");
        // Readers neither follow a planted symlink nor wait on a FIFO.
        fs::remove_file(&report).unwrap();
        std::os::unix::fs::symlink(dir.join("elsewhere"), &report).unwrap();
        fs::write(dir.join("elsewhere"), "followed").unwrap();
        assert_eq!(progress(&dir), "");
        fs::remove_file(&report).unwrap();
        let fifo = std::process::Command::new("mkfifo").arg(&report).status();
        assert!(fifo.unwrap().success());
        assert_eq!(progress(&dir), "");
        assert!(queue::read_job_file(&report).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_held_job_says_why_each_worker_cannot_start_it() {
        let dir = std::env::temp_dir().join(format!("compute-held-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("route"), "auto 0").unwrap();
        assert_eq!(held(&dir), "waiting for auto");
        let waiting = dir.join(crate::scheduler::WAITING);
        fs::write(&waiting, "a 0 3 CPUs free, needs 4\nb 1 only 2 CPUs\n").unwrap();
        assert_eq!(
            held(&dir),
            "waiting for auto (a: 3 CPUs free, needs 4; b: only 2 CPUs)"
        );
        fs::write(&waiting, "b 1 only 2 CPUs\n").unwrap();
        assert_eq!(
            held(&dir),
            "waiting for auto: no worker can run it (b: only 2 CPUs)"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_next_image_grows_with_the_job() {
        let job = std::env::temp_dir().join(format!("compute-image-{}", std::process::id()));
        let _ = fs::remove_dir_all(&job);
        let task = job.join("compute/jobs/task");
        fs::create_dir_all(&task).unwrap();
        let next_image = |dir: &Path, holds| super::next_image(dir, checkpoint(dir), holds);
        // Without an image, what the job holds has to do.
        assert_eq!(next_image(&job, 1000), 1000);
        fs::write(task.join("ckpt_a.dmtcp"), [0; 100]).unwrap();
        let mut usage = Usage::new(&job, None, 0, false, false);
        assert_eq!(next_image(&job, 1000), 1000);
        // The job had 400 bytes to save, on the device or not.
        fs::write(job.join(queue::VRAM_BYTES), "300").unwrap();
        usage.follow_images(100);
        assert_eq!(next_image(&job, 100), 100);
        assert_eq!(next_image(&job, 500), 200);
        fs::write(job.join(queue::GPU_PARKED), "").unwrap();
        assert_eq!(next_image(&job, 800), 200);
        // A job that has only begun to come back is no measure.
        fs::write(task.join("restoring"), "").unwrap();
        usage.image = None;
        usage.follow_images(1);
        assert_eq!(next_image(&job, 800), 200);
        // One of an image that has been replaced says nothing about the new.
        fs::write(job.join(SAVED), "1 400").unwrap();
        assert_eq!(next_image(&job, 800), 800);
        drop(usage);
        fs::remove_dir_all(&job).unwrap();
    }
}
