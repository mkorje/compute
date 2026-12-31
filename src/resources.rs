//! Admission uses a snapshot. CPU affinity and thread hints also apply at launch.
use std::{fs, io, os::unix::process::CommandExt, process::Command};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Request {
    pub cpus: usize,
    pub memory: u64,
    pub disk: u64,
    pub gpu: bool,
    pub vram: u64,
    pub threads: usize,
    /// Nothing else may run beside the job, whatever its size.
    pub exclusive: bool,
    /// The CPUs and RAM that the scheduler expects a job without --cpus or
    /// --memory to use, or zero. They decide what runs beside it, and never
    /// limit it as a request does.
    pub expected_cpus: usize,
    pub expected_memory: u64,
    /// The VRAM that such a job is expected to use if it is a GPU job
    /// without --vram.
    pub expected_vram: u64,
    /// The disk space that a job without --disk is expected to take beside
    /// its inputs and images.
    pub expected_disk: u64,
}

pub fn size(value: &str) -> Result<u64> {
    let (n, unit) = value.split_at(
        value
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(value.len()),
    );
    let shift = match unit.to_ascii_uppercase().as_str() {
        "" | "B" => 0,
        "K" | "KIB" => 10,
        "M" | "MIB" => 20,
        "G" | "GIB" => 30,
        "T" | "TIB" => 40,
        _ => return Err("expected bytes or K, M, G, T (binary units)".into()),
    };
    n.parse::<std::num::NonZeroU64>()?
        .get()
        .checked_mul(1 << shift)
        .ok_or_else(|| "size overflow".into())
}

/// BYTES in GiB with one decimal, for explanations.
pub fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

/// A worker owns one delegated service subtree. Move the child before exec
/// so allocations from the workload, its helpers and restored tasks count.
pub struct Budget {
    pub path: std::path::PathBuf,
    cpus: u64,
    limit: u64,
    applied: std::cell::Cell<u64>,
    /// The memory limit including room for parked GPU state.
    covered: std::cell::Cell<u64>,
    /// Where the kernel slows the job's growth, if anywhere.
    brake: std::cell::Cell<Option<u64>>,
}

/// Slack above a GPU job's measured footprint for parking it in host memory.
const PARK_MARGIN: u64 = 64 << 20;

/// Kill what remains in a cgroup and remove it once empty. Killed processes
/// can take a moment to exit, for example while freeing memory after an
/// out-of-memory kill.
fn remove_group(dir: &std::path::Path) -> io::Result<()> {
    let _ = fs::write(dir.join("cgroup.kill"), "1");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match fs::remove_dir(dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e)
                if e.kind() == io::ErrorKind::ResourceBusy
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            other => return other,
        }
    }
}

/// Which memory ran out when the kernel killed a job.
#[derive(Debug, PartialEq)]
pub enum Oom {
    /// The job's own `--memory` limit, in bytes.
    Limit(u64),
    /// Memory outside the job's limit, such as the whole host's.
    Host,
}

impl Oom {
    /// The form kept in a job's `oom` file.
    pub fn record(&self) -> String {
        match self {
            Oom::Limit(bytes) => format!("limit {bytes}"),
            Oom::Host => "host".into(),
        }
    }
}

impl std::fmt::Display for Oom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let &Oom::Limit(limit) = self else {
            return write!(f, "out of memory on the host");
        };
        if limit.is_multiple_of(1 << 30) {
            write!(f, "out of memory at the {} GiB limit", limit >> 30)
        } else if limit < 1 << 30 {
            write!(f, "out of memory at the {} MiB limit", limit >> 20)
        } else {
            let gib = limit as f64 / (1u64 << 30) as f64;
            write!(f, "out of memory at the {gib:.1} GiB limit")
        }
    }
}

/// Describe an out-of-memory kill from a cgroup's memory.events.
fn oom_cause(events: &str, limit: u64) -> Option<Oom> {
    let count = |key: &str| {
        events
            .lines()
            .find_map(|line| {
                line.strip_prefix(key)?
                    .strip_prefix(' ')?
                    .parse::<u64>()
                    .ok()
            })
            .unwrap_or(0)
    };
    if count("oom_kill") == 0 {
        return None;
    }
    if count("oom") == 0 || limit == 0 {
        return Some(Oom::Host);
    }
    Some(Oom::Limit(limit))
}

impl Budget {
    /// Memory that the job itself holds, without the page cache of the files
    /// it reads and writes.
    pub fn held(&self) -> u64 {
        held_in(&self.path)
    }

    /// Have the kernel freeze or thaw every process of the job. One that is
    /// waiting for the disk, for example, only freezes after that.
    pub fn hold(&self, frozen: bool) -> io::Result<()> {
        let control = self.path.join("cgroup.freeze");
        fs::write(control, if frozen { "1" } else { "0" })
    }

    /// The same, but freezing returns once the kernel reports the whole group
    /// frozen.
    pub fn freeze(&self, frozen: bool) -> io::Result<()> {
        self.hold(frozen)?;
        if !frozen {
            return Ok(());
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let events = fs::read_to_string(self.path.join("cgroup.events"))?;
            if events.lines().any(|line| line == "frozen 1") {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                let _ = self.hold(false);
                return Err(io::Error::other("the job's processes did not freeze"));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    /// Whether the monitor holds back the job's CPU use.
    pub fn throttled(&self) -> bool {
        self.applied.get() < 100
    }

    /// For how many microseconds so far some process of the job was ready to
    /// run and had to wait for a CPU, if the kernel tells.
    pub fn queued_for_cpu(&self) -> u64 {
        fs::read_to_string(self.path.join("cpu.pressure"))
            .ok()
            .and_then(|pressure| {
                let (_, total) = pressure.lines().next()?.split_once("total=")?;
                total.parse().ok()
            })
            .unwrap_or(0)
    }

    pub fn refresh(&self) -> io::Result<()> {
        let percent = crate::pressure::quota().clamp(1, 100);
        if self.applied.get() == percent {
            return Ok(());
        }
        let quota = if percent == 100 {
            "max 100000".into()
        } else {
            format!("{} 100000", self.cpus * percent * 1000)
        };
        fs::write(self.path.join("cpu.max"), quota)?;
        self.applied.set(percent);
        Ok(())
    }
    pub fn attach(cmd: &mut Command, limit: u64, cpus: usize) -> Result<Option<Self>> {
        use std::io::Write;
        if std::env::var_os("COMPUTE_DELEGATED").is_none() {
            return Ok(None);
        }
        let info = fs::read_to_string("/proc/self/cgroup")?;
        let group = info
            .lines()
            .find_map(|s| s.strip_prefix("0::/"))
            .and_then(|s| s.strip_suffix("/supervisor"))
            .ok_or("missing delegated cgroup")?;
        let base = std::path::Path::new("/sys/fs/cgroup").join(group);
        fs::write(base.join("cgroup.subtree_control"), "+memory +cpu")?;
        let dir = base.join("workload");
        if dir.exists() {
            remove_group(&dir)?;
        }
        fs::create_dir(&dir)?;
        let count = if cpus == 0 {
            std::thread::available_parallelism()?.get()
        } else {
            cpus
        };
        let budget = Self {
            path: dir,
            cpus: count as u64,
            limit,
            applied: std::cell::Cell::new(100),
            covered: std::cell::Cell::new(limit),
            brake: std::cell::Cell::new(None),
        };
        budget.refresh()?;
        if limit != 0 {
            fs::write(budget.path.join("memory.max"), limit.to_string())?;
            fs::write(budget.path.join("memory.oom.group"), "1")?;
        }
        let mut procs = fs::OpenOptions::new()
            .write(true)
            .open(budget.path.join("cgroup.procs"))?;
        // SAFETY: a single write of 0 moves the calling process into this group.
        unsafe {
            cmd.pre_exec(move || procs.write_all(b"0"));
        }
        Ok(Some(budget))
    }
}
impl Budget {
    /// Raise the memory limit so that the job can also hold BYTES of GPU
    /// state in host memory. Parking and dumps move that state into the
    /// job's own memory. The limit never drops below its usage.
    pub fn cover(&self, bytes: u64) -> io::Result<()> {
        if self.limit == 0 || bytes == 0 {
            return Ok(());
        }
        let target = self.limit.saturating_add(bytes).saturating_add(PARK_MARGIN);
        if target > self.covered.get() {
            fs::write(self.path.join("memory.max"), target.to_string())?;
            self.covered.set(target);
        }
        Ok(())
    }

    /// Have the kernel slow the job down once it holds BYTES, or nowhere.
    /// Unlike the limit, this never kills it.
    pub fn brake(&self, bytes: Option<u64>) -> io::Result<()> {
        // Free memory never stands still, so ignore small changes.
        let bytes = bytes.map(|bytes| bytes.next_multiple_of(16 << 20));
        if bytes != self.brake.get() {
            let high = bytes.map_or_else(|| "max".into(), |bytes| bytes.to_string());
            fs::write(self.path.join("memory.high"), high)?;
            self.brake.set(bytes);
        }
        Ok(())
    }

    /// Why the kernel killed the job's processes, if it ran out of memory.
    pub fn out_of_memory(&self) -> Option<Oom> {
        oom_cause(
            &fs::read_to_string(self.path.join("memory.events")).ok()?,
            self.limit,
        )
    }
}

impl Drop for Budget {
    fn drop(&mut self) {
        let _ = remove_group(&self.path);
    }
}

impl Request {
    /// The CPUs to keep for the job beside others: those it requested, or
    /// else those it is expected to use.
    pub fn cores(&self) -> usize {
        if self.cpus > 0 {
            self.cpus
        } else {
            self.expected_cpus
        }
    }

    /// The RAM to keep for the job, in the same way.
    pub fn ram(&self) -> u64 {
        if self.memory > 0 {
            self.memory
        } else {
            self.expected_memory
        }
    }

    /// The disk space to keep for the job beside its inputs and images, in
    /// the same way.
    pub fn scratch(&self) -> u64 {
        if self.disk > 0 {
            self.disk
        } else {
            self.expected_disk
        }
    }

    /// Whether the job must run alone, since it asked to or nobody knows what
    /// it needs.
    pub fn alone(&self) -> bool {
        self.exclusive || self.cores() == 0 || self.ram() == 0
    }

    /// Whether the job could outgrow the RAM kept for it.
    pub fn may_outgrow(&self) -> bool {
        self.memory == 0 && !self.alone()
    }

    /// What the submitter requested, without what the job is expected to use.
    pub fn requested(&self) -> Self {
        Self {
            expected_cpus: 0,
            expected_memory: 0,
            expected_vram: 0,
            expected_disk: 0,
            ..*self
        }
    }

    /// The request as workers from before expected sizes know it. They run it
    /// alone if it lacks CPUs or memory.
    pub fn known_before(&self) -> Self {
        Self {
            exclusive: false,
            ..self.requested()
        }
    }

    /// The CPUs and bytes of RAM that the job is expected to use, as the
    /// scheduler records them, or nothing if it requested both or nobody can
    /// tell. The bytes of VRAM follow if earlier runs told them.
    pub fn expectation(&self) -> String {
        if self.alone() || (self.cpus > 0 && self.memory > 0) {
            return String::new();
        }
        let mut size = format!("{} {}", self.cores(), self.ram());
        if self.expected_vram > 0 {
            size.push_str(&format!(" {}", self.expected_vram));
        }
        size
    }

    /// The host memory to keep free for parking the job's VRAM: as much as
    /// it requested or was seen to use, or as earlier runs did.
    pub fn parking(&self) -> u64 {
        if self.gpu {
            self.vram.max(self.expected_vram)
        } else {
            0
        }
    }

    /// The host memory the job may need: its RAM, and for a GPU job room to
    /// park its VRAM.
    pub fn host_memory(&self) -> u64 {
        self.ram().saturating_add(self.parking())
    }

    pub fn set(&mut self, key: &str, value: &str) -> Result<()> {
        match key {
            "cpus" => self.cpus = value.parse::<std::num::NonZeroUsize>()?.get(),
            "threads" => self.threads = value.parse::<std::num::NonZeroUsize>()?.get(),
            "disk" => self.disk = size(value)?,
            "memory" => self.memory = size(value)?,
            "expected-cpus" => self.expected_cpus = value.parse()?,
            "expected-memory" => self.expected_memory = size(value)?,
            "expected-vram" => self.expected_vram = size(value)?,
            "expected-disk" => self.expected_disk = size(value)?,
            "vram" => {
                self.vram = size(value)?;
                self.gpu = true;
            }
            _ => return Err("unknown resource".into()),
        }
        Ok(())
    }

    pub fn header(&self) -> String {
        let mut header = String::new();
        if self.gpu {
            header.push_str(" gpu");
        }
        // Older workers reject this one too.
        if self.exclusive {
            header.push_str(" alone");
        }
        for (key, n) in [
            ("cpus", self.cpus as u64),
            ("memory", self.memory),
            ("disk", self.disk),
            ("vram", self.vram),
            ("threads", self.threads as u64),
            // Workers from before these reject them, so the scheduler sends
            // them only to those that know them.
            ("expected-cpus", self.expected_cpus as u64),
            ("expected-memory", self.expected_memory),
            ("expected-vram", self.expected_vram),
            ("expected-disk", self.expected_disk),
        ] {
            if n > 0 {
                header.push_str(&format!(" {key}={n}"));
            }
        }
        header
    }

    pub fn apply(&self, cmd: &mut Command, cores: &[usize]) -> Result<()> {
        if self.threads > 0 {
            for var in [
                "OMP_NUM_THREADS",
                "MKL_NUM_THREADS",
                "OPENBLAS_NUM_THREADS",
                "RAYON_NUM_THREADS",
            ] {
                cmd.env(var, self.threads.to_string());
            }
        }
        if self.gpu {
            let gpu = gpu().ok_or("GPU unavailable")?;
            if gpu.free.is_none_or(|free| free < self.vram) {
                return Err("insufficient free VRAM at launch".into());
            }
            cmd.env("CUDA_VISIBLE_DEVICES", gpu.id);
        }
        if self.cpus > 0 {
            let mut mask = [0usize; 128];
            let len = size_of_val(&mask);
            // SAFETY: the kernel fills our writable CPU bitset for the calling thread.
            if unsafe { sched_getaffinity(0, len, mask.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error().into());
            }
            let allowed = mask;
            mask.fill(0);
            for &cpu in cores {
                let word = cpu / usize::BITS as usize;
                let bit = 1usize << (cpu % usize::BITS as usize);
                if allowed.get(word).is_none_or(|bits| bits & bit == 0) {
                    return Err("requested CPU unavailable".into());
                }
                mask[word] |= bit;
            }
            // SAFETY: the child makes only a syscall with the captured bitset.
            unsafe {
                cmd.pre_exec(move || {
                    if sched_setaffinity(0, len, mask.as_ptr()) == 0 {
                        Ok(())
                    } else {
                        Err(io::Error::last_os_error())
                    }
                });
            }
        }
        Ok(())
    }
}

unsafe extern "C" {
    fn sched_getaffinity(pid: i32, len: usize, mask: *mut usize) -> i32;
    fn sched_setaffinity(pid: i32, len: usize, mask: *const usize) -> i32;
}

pub fn cores() -> Result<Vec<usize>> {
    let mut mask = [0usize; 128];
    // SAFETY: the kernel fills a writable bitset for the calling thread.
    if unsafe { sched_getaffinity(0, size_of_val(&mask), mask.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let width = usize::BITS as usize;
    Ok((0..mask.len() * width)
        .filter(|n| mask[n / width] & (1 << (n % width)) != 0)
        .take(std::thread::available_parallelism()?.get())
        .collect())
}

/// Every compute service runs in this slice. Everything outside it has priority.
pub const SLICE: &str = "/sys/fs/cgroup/compute.slice";

/// A setting from the NixOS worker policy. Like COMPUTE_WORKERS, COMPUTE_CAPACITY
/// replaces the file's contents, so tests on a deployed worker ignore its monitor.
pub fn policy(key: &str) -> Option<String> {
    policies(key).into_iter().next()
}

/// Every value of a setting that can occur more than once.
pub fn policies(key: &str) -> Vec<String> {
    std::env::var("COMPUTE_CAPACITY")
        .or_else(|_| fs::read_to_string("/etc/compute/capacity"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(k, _)| key == *k)
        .map(|(_, v)| v.to_owned())
        .collect()
}

const MIB: u64 = 1 << 20;

/// CPUs a further job may claim: unclaimed cores, less what other work uses
/// and a reserve of RESERVE percent of all cores, to the nearest core.
pub fn spare(free: usize, total: usize, other: f64, reserve: f64) -> usize {
    let spare = free as f64 - other - total as f64 * reserve / 100.;
    (spare.max(0.).round() as usize).min(free)
}

/// The most CPU jobs that run at once, or no limit without a policy.
pub fn max_jobs() -> usize {
    policy("maxJobs")
        .and_then(|v| v.parse().ok())
        .unwrap_or(usize::MAX)
}

/// The percentage of cores that further jobs leave for other work.
pub fn cpu_reserve() -> f64 {
    policy("cpuReserve")
        .and_then(|v| v.parse().ok())
        .unwrap_or(10.)
}

// A configured number of MiB, or by default a tenth of the total within
// the given bounds.
fn reserve(value: Option<&str>, total: Option<u64>, (min, max): (u64, u64)) -> u64 {
    match value {
        Some("auto") => total.map_or(min, |total| (total / 10).clamp(min, max)),
        value => value
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0)
            .saturating_mul(MIB),
    }
}

/// RAM in bytes that compute leaves to everything else, by default a tenth
/// of the total between 512 MiB and 8 GiB.
pub fn ram_reserve() -> u64 {
    let total = meminfo(
        &fs::read_to_string("/proc/meminfo").unwrap_or_default(),
        "MemTotal:",
    );
    reserve(
        policy("ramReserve").as_deref(),
        Some(total),
        (512 * MIB, 8 << 30),
    )
}

/// VRAM in bytes that GPU jobs leave free, by default a tenth of the
/// device's total between 512 MiB and 2 GiB.
pub fn vram_reserve(total: Option<u64>) -> u64 {
    reserve(
        policy("vramReserve").as_deref(),
        total,
        (512 * MIB, 2 << 30),
    )
}

fn meminfo(info: &str, name: &str) -> u64 {
    info.lines()
        .find_map(|line| {
            line.strip_prefix(name)?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        })
        .unwrap_or(0)
        * 1024
}

/// RAM that compute may still use, up to its shared limit.
pub fn memory() -> u64 {
    memory_below("memory.max", "memoryMax")
}

/// The same, up to where the kernel starts to slow all jobs down together.
pub fn unslowed_memory() -> u64 {
    memory_below("memory.high", "memoryHigh").min(memory())
}

// RAM that compute may still use before it reaches the line that the shared
// slice keeps in FILE, or the policy under KEY while there is no slice.
fn memory_below(file: &str, key: &str) -> u64 {
    let info = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let bytes = |name: &str| meminfo(&info, name);
    let available = bytes("MemAvailable:").saturating_sub(ram_reserve());
    // The kernel takes page cache back before it enforces the limit, so a
    // job's large files keep no other job waiting.
    let used = held_in(std::path::Path::new(SLICE));
    available.min(line(file, key, bytes("MemTotal:")).saturating_sub(used))
}

// That line, on a host with TOTAL bytes of RAM.
fn line(file: &str, key: &str, total: u64) -> u64 {
    fs::read_to_string(std::path::Path::new(SLICE).join(file))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .or_else(|| {
            let max = policy(key)?;
            if let Some(percent) = max.strip_suffix('%') {
                Some((total as f64 * percent.parse::<f64>().ok()? / 100.) as u64)
            } else if max == "infinity" {
                None
            } else {
                Some(size(&max).unwrap_or(0))
            }
        })
        .unwrap_or(u64::MAX)
}

/// RAM that a job can count on once nothing else runs. The system itself
/// takes some, which nobody knows while other programs run, so this leaves
/// the reserve twice.
pub fn idle_memory() -> u64 {
    let info = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let total = meminfo(&info, "MemTotal:");
    total
        .saturating_sub(ram_reserve().saturating_mul(2))
        .min(line("memory.high", "memoryHigh", total))
        .min(line("memory.max", "memoryMax", total))
}

/// Memory that running queued jobs already hold. Free memory excludes it,
/// so only the rest of their requests still needs reserving. Page cache is
/// left out because free memory counts it as reclaimable.
pub fn held() -> u64 {
    let Ok(services) = fs::read_dir(SLICE) else {
        return 0;
    };
    services
        .flatten()
        .map(|service| held_in(&service.path().join("workload")))
        .sum()
}

// The memory that the processes of the cgroup GROUP hold, without page cache.
fn held_in(group: &std::path::Path) -> u64 {
    fs::read_to_string(group.join("memory.stat")).map_or(0, |stat| unreclaimable(&stat))
}

// What the kernel cannot take back: the processes' own memory, and what it
// keeps for them, such as page tables, but not page cache or cached names.
fn unreclaimable(stat: &str) -> u64 {
    let bytes = |name: &str| {
        stat.lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(' ')?.parse().ok())
            .unwrap_or(0u64)
    };
    let kernel = bytes("kernel").saturating_sub(bytes("slab_reclaimable"));
    bytes("anon") + bytes("shmem") + kernel
}

/// The RAM to keep for a job that has held BYTES: a quarter more, and 128 MiB
/// for what varies in small jobs.
pub fn with_headroom(bytes: u64) -> u64 {
    bytes.saturating_add(bytes / 4).saturating_add(128 * MIB)
}

/// What a new job may request, given the memory compute may use now, the
/// requests of running jobs and what those jobs already hold.
pub fn unreserved(available: u64, requested: u64, held: u64) -> u64 {
    available.saturating_sub(requested.saturating_sub(held))
}

/// The VRAM that the processes OURS occupy, separated by white space, if the
/// driver answers.
pub fn gpu_footprint(ours: &str) -> Option<u64> {
    Some(gpu_processes(ours)?.iter().map(|(_, bytes)| bytes).sum())
}

/// The same for each of them that occupies some.
pub fn gpu_processes(ours: &str) -> Option<Vec<(u32, u64)>> {
    let mut cmd = Command::new("nvidia-smi");
    let output = cmd
        .args([
            "--query-compute-apps=pid,used_memory",
            "--format=csv,noheader,nounits",
        ])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| occupied(&String::from_utf8_lossy(&output.stdout), ours))
}

fn occupied(apps: &str, ours: &str) -> Vec<(u32, u64)> {
    apps.lines()
        .filter_map(|line| {
            let (pid, mib) = line.split_once(',')?;
            let pid = ours.split_whitespace().find(|&p| p == pid.trim())?;
            let mib = mib.trim().parse::<u64>().ok()?;
            Some((pid.parse().ok()?, mib.saturating_mul(MIB)))
        })
        .collect()
}

/// Whether host memory can take BYTES of GPU state now, after the RAM
/// reserve and within compute's share.
pub fn parking_room(bytes: u64) -> std::result::Result<(), String> {
    let free = memory();
    if bytes <= free {
        return Ok(());
    }
    Err(format!(
        "needs {} of host RAM, {} available",
        gib(bytes),
        gib(free)
    ))
}

/// What the device tells about itself, unless it has none for compute or does
/// not answer.
pub struct Gpu {
    pub id: String,
    /// The VRAM free beyond the reserve, unless there is less than that.
    pub free: Option<u64>,
}

pub fn gpu() -> Option<Gpu> {
    if policy("gpu").as_deref() != Some("1") {
        return None;
    }
    let mut cmd = Command::new("nvidia-smi");
    let output = cmd
        .args([
            "--id=0",
            "--query-gpu=uuid,memory.free,memory.total",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let (free, id, total) = best_gpu(std::str::from_utf8(&output.stdout).ok()?)?;
    let free = free.checked_sub(vram_reserve(total));
    Some(Gpu { id, free })
}

fn best_gpu(csv: &str) -> Option<(u64, String, Option<u64>)> {
    csv.lines()
        .filter_map(|line| {
            let mut fields = line.split(',').map(str::trim);
            let id = fields.next()?;
            let free = fields.next()?.parse::<u64>().ok()?.checked_mul(MIB)?;
            let total = fields
                .next()
                .and_then(|v| v.parse::<u64>().ok()?.checked_mul(MIB));
            Some((free, id.to_owned(), total))
        })
        .max()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_only_our_processes_in_the_gpu_footprint() {
        let apps = "11, 4096\n22, 300\n33, [N/A]\nnonsense\n";
        assert_eq!(occupied(apps, "11\n33\n"), [(11, 4096 * MIB)]);
        assert_eq!(occupied(apps, "44\n"), []);
        assert_eq!(occupied("", "11\n"), []);
    }
    #[test]
    fn further_jobs_leave_other_work_and_a_reserve() {
        // 24 cores, one claimed: 2.4 reserved and 3.5 in use elsewhere.
        assert_eq!(spare(23, 24, 3.5, 10.), 17);
        assert_eq!(spare(23, 24, 0., 0.), 23);
        assert_eq!(spare(2, 24, 5., 10.), 0);
        assert_eq!(spare(4, 4, 0., 100.), 0);
        // A fraction of a core cannot be kept free.
        assert_eq!(spare(1, 2, 0.1, 10.), 1);
        assert_eq!(spare(1, 2, 0.4, 10.), 0);
    }

    #[test]
    fn out_of_memory_kills_name_their_limit() {
        let events = |oom, kill| {
            format!("low 0\nhigh 0\nmax 9\noom {oom}\noom_kill {kill}\noom_group_kill {kill}\n")
        };
        let text = |oom: Option<Oom>| oom.map(|o| (o.to_string(), o.record()));
        assert_eq!(text(oom_cause(&events(0, 0), 16 << 30)), None);
        assert_eq!(
            text(oom_cause(&events(1, 1), 16 << 30)).unwrap(),
            (
                "out of memory at the 16 GiB limit".into(),
                "limit 17179869184".into()
            )
        );
        assert_eq!(
            text(oom_cause(&events(1, 2), 64 << 20)).unwrap().0,
            "out of memory at the 64 MiB limit"
        );
        assert_eq!(
            text(oom_cause(&events(1, 1), 3 << 29)).unwrap().0,
            "out of memory at the 1.5 GiB limit"
        );
        assert_eq!(
            text(oom_cause(&events(0, 1), 16 << 30)).unwrap(),
            ("out of memory on the host".into(), "host".into())
        );
    }

    #[test]
    fn running_jobs_reserve_only_what_they_have_not_used() {
        const G: u64 = 1 << 30;
        assert_eq!(unreclaimable("anon 5\nfile 100\nshmem 2\nanon_thp 4\n"), 7);
        // Dentries and inodes are only cached, unlike page tables.
        let stat = "anon 5\nfile 100\nkernel 40\nkernel_stack 8\nshmem 2\nslab_reclaimable 30\n";
        assert_eq!(unreclaimable(stat), 17);
        // 40 GiB available minus a 6 GiB reserve, with one 20 GiB job.
        assert_eq!(unreserved(14 * G, 20 * G, 20 * G), 14 * G);
        assert_eq!(unreserved(29 * G, 20 * G, 5 * G), 14 * G);
        assert_eq!(unreserved(4 * G, 20 * G, 5 * G), 0);
    }
    #[test]
    fn capacity_units() {
        assert_eq!(size("6GiB").unwrap(), 6 << 30);
        for bad in ["0", "-1", "1.2G", "18446744073709551615T", "2GB"] {
            assert!(size(bad).is_err());
        }
        assert_eq!(
            best_gpu("GPU-a, 4096, 8192\nGPU-b, 8192, 12288\nGPU-c, N/A, 8192"),
            Some((8 << 30, "GPU-b".into(), Some(12 << 30)))
        );
        assert_eq!(
            best_gpu("GPU-a, 4096"),
            Some((4 << 30, "GPU-a".into(), None))
        );
    }
    #[test]
    fn reserves_default_to_a_tenth_within_bounds() {
        const G: u64 = 1 << 30;
        let ram = (512 * MIB, 8 * G);
        assert_eq!(reserve(Some("auto"), Some(62 * G), ram), 62 * G / 10);
        assert_eq!(reserve(Some("auto"), Some(2 * G), ram), 512 * MIB);
        assert_eq!(reserve(Some("auto"), Some(256 * G), ram), 8 * G);
        assert_eq!(reserve(Some("auto"), None, ram), 512 * MIB);
        assert_eq!(reserve(Some("2048"), Some(62 * G), ram), 2 * G);
        // Explicit zero, older empty values and missing keys reserve nothing.
        for value in [Some("0"), Some(""), None] {
            assert_eq!(reserve(value, Some(62 * G), ram), 0);
        }
    }
}
