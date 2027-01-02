//! A separate, unprivileged monitor owns a volatile pause request. Manual
//! pauses live in the queue and survive both monitor restarts and reboots.
//! Everything outside compute's slice has priority: desktops, services,
//! builds and machines alike. Compute's own stalls never count.
mod gpu;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::battery;
use crate::hours::Hours;
use crate::queue;
use crate::resources::SLICE;

pub const DIRECTORY: &str = "/run/compute-pressure";
const CGROUPS: &str = "/sys/fs/cgroup";

fn avg10(input: &str) -> Option<f64> {
    input
        .lines()
        .find(|line| line.starts_with("some "))?
        .split_whitespace()
        .find_map(|field| field.strip_prefix("avg10=")?.parse().ok())
}

// Top-level cgroups other than compute's, including any created later.
fn others(root: &Path) -> Vec<PathBuf> {
    let ours = Path::new(SLICE).file_name();
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| Some(entry.file_name().as_os_str()) != ours)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect()
}

// The most stalled of those groups, or none without PSI.
fn pressure(groups: &[PathBuf], resource: &str) -> Option<f64> {
    groups
        .iter()
        .filter_map(|group| fs::read_to_string(group.join(format!("{resource}.pressure"))).ok())
        .filter_map(|text| avg10(&text))
        .reduce(f64::max)
}

fn foreground(names: &[String]) -> bool {
    if names.is_empty() {
        return false;
    }
    let Ok(tasks) = fs::read_dir("/proc") else {
        return false;
    };
    tasks.flatten().any(|entry| {
        let path = entry.path();
        entry.file_name().to_string_lossy().parse::<u32>().is_ok()
            && fs::read_to_string(path.join("comm"))
                .is_ok_and(|name| names.iter().any(|wanted| wanted == name.trim_end()))
            && fs::read_to_string(path.join("cgroup"))
                .is_ok_and(|cgroup| !cgroup.contains(":/compute.slice/"))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
enum Level {
    #[default]
    Run,
    Throttle,
    Park,
    Hold,
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Response(Level, &'static str);

#[derive(Default)]
struct Policy {
    // Each threshold clears independently. Moderate CPU use after a game
    // must not keep a GPU parked forever.
    last: [Option<(Instant, Response)>; 3],
    // When memory was last short, and why. Kept apart from those, or a shortage
    // would end whatever else holds or slows down the jobs.
    memory: Option<(Instant, &'static str)>,
    // When someone last wanted the GPU, whatever the response was then.
    gpu: Option<Instant>,
}

impl Policy {
    fn update(&mut self, now: Instant, busy: Response, cooldown: Duration) -> Response {
        for (index, last) in self.last.iter_mut().enumerate() {
            if busy.0 as usize > index {
                *last = Some((now, busy));
            } else if last.is_some_and(|(at, _)| now.duration_since(at) >= cooldown) {
                *last = None;
            }
        }
        self.last
            .iter()
            .rev()
            .flatten()
            .next()
            .map(|(_, value)| *value)
            .unwrap_or_default()
    }

    /// Why memory is SHORT, or was within the same COOLDOWN.
    fn memory(
        &mut self,
        now: Instant,
        short: Option<&'static str>,
        cooldown: Duration,
    ) -> Option<&'static str> {
        if let Some(reason) = short {
            self.memory = Some((now, reason));
        } else if self
            .memory
            .is_some_and(|(at, _)| now.duration_since(at) >= cooldown)
        {
            self.memory = None;
        }
        self.memory.map(|(_, reason)| reason)
    }

    /// Whether the GPU is WANTED, or was within the same COOLDOWN.
    fn gpu_wanted(&mut self, now: Instant, wanted: bool, cooldown: Duration) -> bool {
        if wanted {
            self.gpu = Some(now);
        } else if self
            .gpu
            .is_some_and(|at| now.duration_since(at) >= cooldown)
        {
            self.gpu = None;
        }
        self.gpu.is_some()
    }
}

pub fn enabled() -> bool {
    crate::resources::policy("automatic").as_deref() == Some("1")
}

fn profile() -> String {
    fs::read_to_string(queue::root().join("mode"))
        .ok()
        .or_else(|| crate::resources::policy("mode"))
        .unwrap_or_else(|| "background".into())
}

pub fn command(choice: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    if !enabled() {
        return Err("enable services.compute.worker.automatic on this worker".into());
    }
    if let Some(choice) = choice {
        match choice {
            "unlimited" | "background" | "quiet" | "idle-only" | "disabled" => {
                queue::publish(&queue::root(), "mode", choice.as_bytes())?
            }
            "default" => {
                let file = queue::root().join("mode");
                if file.exists() {
                    fs::remove_file(file)?;
                    fs::File::open(queue::root())?.sync_all()?;
                }
            }
            _ => return Err(crate::help::usage("mode").into()),
        }
    }
    println!("Requested mode: {}", profile());
    println!("{}", summary());
    Ok(())
}

/// What stands in for the state of a monitor that is gone.
const GONE: &str = "action=hold reason=monitor-unavailable";
/// How long a job runs on without the monitor. After a sleep or a jump of the
/// clock, the last state looks old until the monitor writes the next one.
const PATIENCE: Duration = Duration::from_secs(10);

/// What the monitor last said, if anything, and whether that is recent.
fn state() -> Option<(String, bool)> {
    // Tests drain a queue with a simulated monitor.
    let dir = std::env::var_os("COMPUTE_PRESSURE_DIR").unwrap_or_else(|| DIRECTORY.into());
    let path = Path::new(&dir).join("state");
    let recent = path
        .metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|m| m.elapsed().ok())
        .is_some_and(|age| age.as_secs() < 20);
    Some((fs::read_to_string(path).ok()?, recent))
}

pub fn summary() -> String {
    match state() {
        Some((state, true)) => state,
        _ => GONE.into(),
    }
}

/// The same for a job that already runs. What the monitor last said holds for
/// it until this process has seen for a while that the monitor is gone. Only a
/// process that keeps looking can tell.
fn patient_summary() -> String {
    static GONE_SINCE: Mutex<Option<Instant>> = Mutex::new(None);
    let state = state();
    let mut since = GONE_SINCE.lock().unwrap();
    match state {
        Some((state, true)) => {
            *since = None;
            state
        }
        Some((state, false)) if since.get_or_insert_with(Instant::now).elapsed() < PATIENCE => {
            state
        }
        _ => GONE.into(),
    }
}

pub fn pause() -> Option<Vec<u8>> {
    pause_in(&summary())
}

/// The pause that the monitor's STATE asks for. Take every part of an answer
/// from one reading, since the monitor can write another between two.
fn pause_in(state: &str) -> Option<Vec<u8>> {
    if !enabled() {
        return None;
    }
    if profile() == "disabled" {
        return Some(b"disabled".to_vec());
    }
    let mut fields = state.split_whitespace();
    match fields.next() {
        Some("action=run" | "action=throttle") => None,
        Some("action=park") => Some(b"--gpu".to_vec()),
        Some("action=hold")
            if fields.any(|f| f.strip_prefix("reason=").is_some_and(memory_only)) =>
        {
            Some(MEMORY.to_vec())
        }
        _ => Some(b"pressure".to_vec()),
    }
}

/// The pause for a job that already runs, as its own processes follow it.
pub fn running_pause() -> Option<Vec<u8>> {
    pause_in(&patient_summary())
}

/// The VRAM that the parked GPU job took and what would fit, in bytes, if only
/// its own size keeps it from returning.
pub fn too_much_vram() -> Option<(u64, u64)> {
    vram_of(&summary())
}

fn vram_of(state: &str) -> Option<(u64, u64)> {
    let bytes = |name| {
        let mut fields = state.split_whitespace();
        let mib = fields.find_map(|field| field.strip_prefix(name)?.strip_prefix('='))?;
        Some(mib.parse::<u64>().ok()? << 20)
    };
    Some((bytes(gpu::JOB_VRAM)?, bytes(gpu::ROOM)?))
}

/// Why the monitor pauses jobs, such as io-pressure, or None while it lets
/// them run.
pub fn reason() -> Option<String> {
    let state = summary();
    if pause_in(&state)? == b"disabled" {
        return Some("mode-disabled".into());
    }
    let reason = state
        .split_whitespace()
        .find_map(|field| field.strip_prefix("reason="))
        .unwrap_or("unknown");
    Some(reason.into())
}

/// The hours in which this worker runs jobs, if anything limits them now.
/// Unlimited mode overrides them.
pub fn hours() -> Option<Hours> {
    (enabled() && profile() != "unlimited")
        .then(Hours::configured)
        .flatten()
}

pub const OUTSIDE_HOURS: &str = "outside-hours";
pub const UNAVAILABLE: &str = "monitor-unavailable";

/// Whether jobs wait for the worker's hours or for mains power, which can take
/// far longer than other work does.
pub fn off_duty() -> bool {
    reason().is_some_and(|reason| {
        [OUTSIDE_HOURS, battery::ON_BATTERY, battery::LOW].contains(&&*reason)
    })
}

/// Memory is short, and someone else wants the GPU too.
const MEMORY_AND_GPU: &str = "memory-and-gpu";

/// What the state says while someone else wants the GPU, whatever else the
/// monitor decides.
const GPU_WANTED: &str = "gpu_wanted=yes";

/// Whether the monitor wants a running job off the GPU, even if it holds all
/// jobs for another reason.
pub fn wants_gpu() -> bool {
    enabled()
        && patient_summary()
            .split_whitespace()
            .any(|field| matches!(field, "action=park" | GPU_WANTED))
}

/// Whether a pause for REASON frees memory and leaves other jobs running.
pub fn memory_only(reason: &str) -> bool {
    matches!(reason, "memory-reserve" | "memory-pressure")
}

/// The automatic pause while memory alone is short. It stops admissions,
/// and pauses only the running jobs chosen to free memory.
pub const MEMORY: &[u8] = b"memory";

/// The memory the monitor asks compute to free, in bytes, during a pause
/// for memory alone. A state without an estimate asks for everything.
pub fn shortfall() -> Option<u64> {
    let state = summary();
    if pause_in(&state).as_deref() != Some(MEMORY) {
        return None;
    }
    Some(
        state
            .split_whitespace()
            .find_map(|v| v.strip_prefix("shortfall_mib=")?.parse::<f64>().ok())
            .map_or(u64::MAX, |mib| (mib * (1 << 20) as f64) as u64),
    )
}

pub fn quota() -> u64 {
    if !enabled() {
        return 100;
    }
    patient_summary()
        .split_whitespace()
        .find_map(|v| v.strip_prefix("cpu_pct=")?.parse().ok())
        .unwrap_or(100)
}

fn limit(name: &str) -> Option<f64> {
    std::env::var(format!("COMPUTE_{name}")).ok()?.parse().ok()
}

fn seat_idle() -> bool {
    std::process::Command::new("loginctl")
        .args(["show-seat", "seat0", "--property=IdleHint", "--value"])
        .output()
        .is_ok_and(|out| out.status.success() && out.stdout == b"yes\n")
}

fn cpu_temperature() -> Option<f64> {
    fs::read_dir("/sys/class/hwmon")
        .ok()?
        .flatten()
        .map(|d| d.path())
        .filter(|path| {
            fs::read_to_string(path.join("name")).is_ok_and(|s| {
                matches!(
                    s.trim(),
                    "coretemp" | "k10temp" | "zenpower" | "cpu_thermal"
                )
            })
        })
        .flat_map(|p| fs::read_dir(p).into_iter().flatten().flatten())
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            if !name.starts_with("temp") || !name.ends_with("_input") {
                return None;
            }
            fs::read_to_string(entry.path())
                .ok()?
                .trim()
                .parse::<i64>()
                .ok()
        })
        .max()
        .map(|t| t as f64 / 1000.)
}

/// The CPU time in microseconds that the cgroup GROUP has used.
pub fn usage(group: &Path) -> Option<u64> {
    fs::read_to_string(group.join("cpu.stat"))
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("usage_usec ")?.parse().ok())
}

// CPU time used outside compute's slice, from the whole machine's total.
#[derive(Default)]
struct Activity(Option<(Instant, u64, Option<u64>)>);
impl Activity {
    fn sample(&mut self) -> f64 {
        let Some(total) = usage(Path::new(CGROUPS)) else {
            self.0 = None;
            return 0.;
        };
        let ours = usage(Path::new(SLICE));
        let now = Instant::now();
        let Some((before, previous, was)) = self.0.replace((now, total, ours)) else {
            return 0.;
        };
        let elapsed = now.duration_since(before).as_secs_f64();
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        let others = other_usage(total.saturating_sub(previous), was, ours);
        (others as f64 / (elapsed * 10000. * cores as f64)).min(100.)
    }
}

// CPUs other work uses, for starting further jobs. A rise counts at once,
// and a fall over about half a minute, so brief lulls start nothing. Samples
// take longer with a GPU, so go by the time ELAPSED since the previous one.
fn smooth(previous: Option<f64>, now: f64, elapsed: Duration) -> f64 {
    match previous {
        Some(previous) if now < previous => {
            now + (previous - now) * (-elapsed.as_secs_f64() / 30.).exp()
        }
        _ => now,
    }
}

/// The CPUs that work outside compute has recently used, if the monitor
/// reports them.
pub fn other_cpus() -> Option<f64> {
    summary()
        .split_whitespace()
        .find_map(|v| v.strip_prefix("other_cpus=")?.parse().ok())
}

// systemd removes an idle slice and recreates it from zero later.
fn other_usage(total: u64, was: Option<u64>, ours: Option<u64>) -> u64 {
    let ours = match (was, ours) {
        (Some(was), Some(now)) if now >= was => now - was,
        (_, Some(now)) => now,
        (_, None) => 0,
    };
    total.saturating_sub(ours)
}

#[derive(Default)]
struct Sample {
    load: f64,
    psi: [Option<f64>; 3],
    temp: Option<f64>,
    available: Option<f64>,
    idle: bool,
    game: bool,
    closed: bool,
    /// Why the worker's battery holds jobs, if it does.
    battery: Option<&'static str>,
}

fn sample(activity: &mut Activity, mode: &str, names: &[String]) -> Sample {
    let others = others(Path::new(CGROUPS));
    Sample {
        load: activity.sample(),
        psi: ["cpu", "io", "memory"].map(|resource| pressure(&others, resource)),
        temp: cpu_temperature(),
        available: fs::read_to_string("/proc/meminfo").ok().and_then(|s| {
            s.lines().find_map(|line| {
                Some(
                    line.strip_prefix("MemAvailable:")?
                        .split_whitespace()
                        .next()?
                        .parse::<f64>()
                        .ok()?
                        / 1024.,
                )
            })
        }),
        idle: mode != "idle-only" || seat_idle(),
        game: foreground(names),
        closed: hours().is_some_and(|hours| !hours.open()),
        battery: None,
    }
}

struct Limits {
    psi: [Option<f64>; 3],
    busy: f64,
    temperature: Option<f64>,
    reserve: Option<f64>,
}

fn high(s: &Sample, l: &Limits, i: usize, fraction: f64) -> bool {
    s.psi[i]
        .zip(l.psi[i])
        .is_some_and(|(v, t)| v >= t * fraction)
}

// Why memory is short, if it is.
fn memory(s: &Sample, l: &Limits) -> Option<&'static str> {
    if l.reserve
        .is_some_and(|min| s.available.is_none_or(|n| n < min))
    {
        Some("memory-reserve")
    } else if high(s, l, 2, 1.) {
        Some("memory-pressure")
    } else {
        None
    }
}

/// How much memory compute should free, in MiB: what restores the reserve,
/// or the whole reserve while the rest of the machine stalls on memory.
fn shortfall_mib(s: &Sample, l: &Limits) -> f64 {
    let reserve = l.reserve.unwrap_or(1024.);
    match memory(s, l) {
        Some("memory-reserve") => reserve - s.available.unwrap_or(0.),
        Some(_) => reserve,
        None => 0.,
    }
}

// A pause for memory alone stops only the jobs chosen to free it. Any
// other reason to hold or park pauses everything, as before.
fn combine(memory: Option<&'static str>, other: Response) -> Response {
    match memory {
        Some(reason) if other.0 <= Level::Throttle => Response(Level::Hold, reason),
        Some(_) if other.0 == Level::Park => Response(Level::Hold, MEMORY_AND_GPU),
        _ => other,
    }
}

// Every response except a pause for memory. The GPU monitor's joins the others.
fn decide(s: &Sample, l: &Limits, mode: &str, gpu: Response) -> Response {
    let other = besides_gpu(s, l, mode);
    if gpu.0 > other.0 { gpu } else { other }
}

// Whether someone else wants the GPU, which its own monitor may have found, even
// if all jobs are on hold.
fn wants(s: &Sample, mode: &str, found: bool) -> bool {
    found || (s.game && mode != "unlimited")
}

// The same without the GPU monitor's response.
fn besides_gpu(s: &Sample, l: &Limits, mode: &str) -> Response {
    use Level::*;
    let high = |i: usize, fraction: f64| high(s, l, i, fraction);
    if mode == "disabled" {
        return Response(Hold, "disabled");
    }
    // First, since the time limit of a job leaves out only these waits.
    if s.closed && mode != "unlimited" {
        return Response(Hold, OUTSIDE_HOURS);
    }
    if let Some(reason) = s.battery {
        return Response(Hold, reason);
    }
    if l.temperature
        .is_some_and(|max| s.temp.is_none_or(|t| t >= max))
    {
        return Response(Hold, "cpu-temperature");
    }
    if mode == "unlimited" {
        return Response::default();
    }
    if mode == "idle-only" && !s.idle {
        return Response(Hold, "seat-active");
    }
    if high(0, 1.) {
        return Response(Hold, "cpu-pressure");
    }
    if high(1, 1.) {
        return Response(Hold, "io-pressure");
    }
    if s.game {
        return Response(Park, "foreground-application");
    }
    if high(0, 0.5) || high(1, 0.5) || s.load >= l.busy {
        return Response(Throttle, "foreground-load");
    }
    Response::default()
}

// What slows jobs on the CPU. GPU jobs also make way for a program that only
// holds VRAM, such as a model server, or for a limit on the GPU's power, but
// neither needs the CPU. So count the GPU only while it is IN_USE.
fn slows(s: &Sample, l: &Limits, mode: &str, in_use: bool) -> Response {
    let gpu = if in_use {
        Response(Level::Park, "external-gpu")
    } else {
        Response::default()
    };
    decide(s, l, mode, gpu)
}

// The percentage of their CPU time that jobs get. Those that run on while
// memory is short or the GPU is wanted keep to what else SLOWS them.
fn share(mode: &str, response: Response, slows: Response) -> u64 {
    let Response(level, reason) = response;
    let all = level == Level::Hold && !memory_only(reason);
    pct(mode, if all { level } else { slows.0 })
}

/// The percentage that jobs get in MODE while nothing slows them.
pub fn full_share(mode: &str) -> u64 {
    pct(mode, Level::Run)
}

fn pct(mode: &str, level: Level) -> u64 {
    match (mode, level) {
        ("quiet", Level::Throttle | Level::Park) => 10,
        ("quiet", _) => 25,
        // This mode takes all spare CPU, also while others use the GPU.
        ("unlimited", _) => 100,
        (_, Level::Park) => 25,
        (_, Level::Throttle) => 50,
        _ => 100,
    }
}

pub fn metric(value: Option<f64>) -> String {
    value.map_or_else(|| "-".into(), |v| format!("{v:.1}"))
}

pub fn monitor() -> io::Result<()> {
    let names = std::env::args().skip(2).collect::<Vec<_>>();
    let cooldown = Duration::from_secs(limit("COOLDOWN").unwrap_or(30.) as u64);
    let limits = Limits {
        psi: ["CPU_PRESSURE", "IO_PRESSURE", "MEMORY_PRESSURE"].map(limit),
        busy: limit("BUSY").unwrap_or(50.),
        temperature: limit("CPU_TEMP"),
        // Admission keeps the same amount free.
        reserve: match crate::resources::ram_reserve() {
            0 => None,
            bytes => Some(bytes as f64 / (1 << 20) as f64),
        },
    };
    let dir = Path::new(DIRECTORY);
    let mut policy = Policy::default();
    // The same for what slows jobs on the CPU.
    let mut cpus = Policy::default();
    let mut activity = Activity::default();
    let mut gpu = gpu::Monitor::default();
    let mut energy = crate::energy::Counters::default();
    let last = fs::read_to_string(dir.join("state")).unwrap_or_default();
    let mut battery = battery::Monitor::new(limit("MIN_BATTERY"), &last);
    let mut previous = String::new();
    let mut last_action = None;
    let mut other_cpus = None;
    let mut sampled = Instant::now();
    loop {
        let mode = profile();
        if mode != previous {
            (policy, cpus) = Default::default();
            previous = mode.clone();
        }
        let power = battery.poll();
        let s = Sample {
            battery: power.hold,
            ..sample(&mut activity, &mode, &names)
        };
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        let elapsed = sampled.elapsed();
        sampled = Instant::now();
        other_cpus = Some(smooth(other_cpus, s.load * cores as f64 / 100., elapsed));
        let reading = gpu.poll(&mode);
        let decision = decide(&s, &limits, &mode, reading.response);
        let now = Instant::now();
        let other = policy.update(now, decision, cooldown);
        let slows = slows(&s, &limits, &mode, reading.in_use());
        let slows = cpus.update(now, slows, cooldown);
        let short = policy.memory(now, memory(&s, &limits), cooldown);
        let response = combine(short, other);
        let wanted = policy.gpu_wanted(now, wants(&s, &mode, reading.wanted), cooldown);
        let Response(level, reason) = response;
        let action = match level {
            Level::Hold => "hold",
            Level::Park => "park",
            Level::Throttle => "throttle",
            Level::Run => "run",
        };
        let quota = share(&mode, response, slows);
        let reason = if reason.is_empty() { "clear" } else { reason };
        let summary = format!(
            "action={action} mode={mode} reason={reason} cpu_pct={quota} other_cpu_pct={:.1} other_cpus={:.2} cpu_psi={} io_psi={} memory_psi={} cpu_c={} cpu_w={} available_mib={} shortfall_mib={:.0}",
            s.load,
            other_cpus.unwrap_or(0.),
            metric(s.psi[0]),
            metric(s.psi[1]),
            metric(s.psi[2]),
            metric(s.temp),
            metric(energy.watts()),
            metric(s.available),
            shortfall_mib(&s, &limits).max(0.)
        );
        let mut summary = summary + &power.summary + &reading.summary;
        if wanted {
            summary.push_str(&format!(" {GPU_WANTED}"));
        }
        queue::publish(dir, "state", summary.as_bytes())?;
        if last_action != Some((level, reason, quota, wanted)) {
            eprintln!("compute: {summary}");
            last_action = Some((level, reason, quota, wanted));
        }
        gpu.wait(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Level::*;

    // What one sample alone leads to.
    fn decide(s: &Sample, l: &Limits, mode: &str, gpu: Response) -> Response {
        combine(memory(s, l), super::decide(s, l, mode, gpu))
    }

    #[test]
    fn outside_use_rises_at_once_and_falls_slowly() {
        let second = Duration::from_secs(1);
        assert_eq!(smooth(None, 3., second), 3.);
        assert_eq!(smooth(Some(1.), 6., second), 6.);
        // Half a minute has the same effect in any number of samples.
        for samples in [30, 15, 3] {
            let mut value = Some(6.);
            for _ in 0..samples {
                value = Some(smooth(value, 0., second * 30 / samples));
            }
            let value = value.unwrap();
            assert!(value > 2.1 && value < 2.3, "{samples}: {value}");
        }
    }
    #[test]
    fn graduated_policy() {
        assert_eq!(
            avg10("some avg10=2.34 avg60=1.0\nfull avg10=0.50"),
            Some(2.34)
        );
        let l = Limits {
            psi: [Some(40.), Some(10.), Some(5.)],
            busy: 50.,
            temperature: Some(85.),
            reserve: Some(1024.),
        };
        let mut s = Sample {
            temp: Some(40.),
            available: Some(2048.),
            ..Default::default()
        };
        assert_eq!(decide(&s, &l, "background", Response::default()).0, Run);
        assert_eq!(decide(&s, &l, "idle-only", Response::default()).0, Hold);
        s.load = 75.;
        assert_eq!(
            decide(&s, &l, "background", Response::default()).0,
            Throttle
        );
        s.game = true;
        assert_eq!(decide(&s, &l, "background", Response::default()).0, Park);
        s.psi[0] = Some(40.);
        assert_eq!(decide(&s, &l, "background", Response::default()).0, Hold);
        assert_eq!(decide(&s, &l, "unlimited", Response::default()).0, Run);
        s.temp = Some(90.);
        assert_eq!(decide(&s, &l, "unlimited", Response::default()).0, Hold);
        s.temp = Some(40.);
        s.available = Some(500.);
        assert_eq!(decide(&s, &l, "unlimited", Response::default()).0, Hold);
        // The worker's hours stop everything but unlimited mode.
        s.available = Some(2048.);
        s.closed = true;
        let none = Response::default();
        assert_eq!(
            decide(&s, &l, "background", none),
            Response(Hold, "outside-hours")
        );
        assert_eq!(decide(&s, &l, "unlimited", none).0, Run);
        s.temp = Some(90.);
        assert_eq!(decide(&s, &l, "background", none).1, "outside-hours");
        assert_eq!(decide(&s, &l, "unlimited", none).1, "cpu-temperature");
        // A battery is a limit in every mode.
        s.battery = Some("battery-low");
        assert_eq!(
            decide(&s, &l, "unlimited", none),
            Response(Hold, "battery-low")
        );
        assert_eq!(pct("quiet", Run), 25);
        assert_eq!(pct("quiet", Throttle), 10);
        assert_eq!((pct("background", Park), pct("unlimited", Park)), (25, 100));
    }
    #[test]
    fn a_state_can_tell_that_a_job_took_too_much_vram() {
        let state = "action=park mode=background reason=vram-reserve gpu_free_mib=200";
        assert_eq!(vram_of(state), None);
        let state = format!("{state} gpu_job_mib=7900 gpu_room_mib=7168\n");
        assert_eq!(vram_of(&state), Some((7900 << 20, 7168 << 20)));
    }
    #[test]
    fn memory_alone_asks_for_its_shortfall() {
        let l = Limits {
            psi: [Some(40.), Some(10.), Some(5.)],
            busy: 50.,
            temperature: Some(85.),
            reserve: Some(1024.),
        };
        let mut s = Sample {
            temp: Some(40.),
            available: Some(700.),
            ..Default::default()
        };
        let none = Response::default();
        assert_eq!(
            decide(&s, &l, "background", none),
            Response(Hold, "memory-reserve")
        );
        assert_eq!(shortfall_mib(&s, &l), 324.);
        // Foreground load still only throttles the jobs that keep running.
        s.load = 75.;
        assert_eq!(decide(&s, &l, "background", none).1, "memory-reserve");
        // Any other reason to pause stops every job.
        let park = Response(Park, "gpu-encoder");
        assert_eq!(
            decide(&s, &l, "background", park),
            Response(Hold, "memory-and-gpu")
        );
        s.psi[0] = Some(40.);
        assert_eq!(decide(&s, &l, "background", none).1, "cpu-pressure");
        s.psi[0] = None;
        s.temp = Some(90.);
        assert_eq!(decide(&s, &l, "unlimited", none).1, "cpu-temperature");
        s.temp = Some(40.);
        // A machine stalled on memory frees the whole reserve.
        s.available = Some(4096.);
        s.psi[2] = Some(6.);
        assert_eq!(decide(&s, &l, "unlimited", none).1, "memory-pressure");
        assert_eq!(shortfall_mib(&s, &l), 1024.);
        s.psi[2] = None;
        assert_eq!(shortfall_mib(&s, &l), 0.);
        assert!(memory_only("memory-pressure") && !memory_only("memory-and-gpu"));
    }
    #[test]
    fn only_groups_outside_compute_count() {
        let root = std::env::temp_dir().join(format!("compute-cgroups-{}", std::process::id()));
        for (group, cpu) in [
            ("compute.slice", 90.),
            ("system.slice", 12.),
            ("user.slice", 3.),
        ] {
            fs::create_dir_all(root.join(group)).unwrap();
            fs::write(
                root.join(group).join("cpu.pressure"),
                format!("some avg10={cpu} avg60=0.00 avg300=0.00 total=1\n"),
            )
            .unwrap();
        }
        fs::create_dir(root.join("init.scope")).unwrap();
        fs::write(root.join("cpu.pressure"), "some avg10=95.00\n").unwrap();
        let groups = others(&root);
        let found = (
            pressure(&groups, "cpu"),
            pressure(&groups, "io"),
            groups.len(),
        );
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(found, (Some(12.), None, 3));
        // A busy compute slice leaves the rest of the machine idle.
        assert_eq!(other_usage(4_000, Some(1_000), Some(4_500)), 500);
        // A recreated slice starts from zero.
        assert_eq!(other_usage(4_000, Some(9_000), Some(1_000)), 3_000);
        assert_eq!(other_usage(4_000, Some(9_000), None), 4_000);
    }
    #[test]
    fn lower_level_can_resume_without_full_idle() {
        let mut policy = Policy::default();
        let start = Instant::now();
        let mut poll = |t, level| {
            policy
                .update(
                    start + Duration::from_secs(t),
                    Response(level, "test"),
                    Duration::from_secs(10),
                )
                .0
        };
        assert_eq!(poll(0, Park), Park);
        assert_eq!(poll(1, Hold), Hold);
        assert_eq!(poll(10, Park), Hold);
        assert_eq!(poll(11, Park), Park);
        assert_eq!(poll(21, Throttle), Throttle);
        assert_eq!(poll(30, Run), Throttle);
        assert_eq!(poll(31, Run), Run);
    }
    #[test]
    fn a_shortage_of_memory_ends_no_other_limit() {
        let mut policy = Policy::default();
        let start = Instant::now();
        let mut poll = |t, short, other| {
            let now = start + Duration::from_secs(t);
            let cooldown = Duration::from_secs(10);
            let other = policy.update(now, Response(other, "other"), cooldown);
            let response = combine(policy.memory(now, short, cooldown), other);
            (response, share("background", response, other))
        };
        let short = Some("memory-reserve");
        let memory = Response(Hold, "memory-reserve");
        // Jobs that waited for something else go on no sooner than without it.
        assert_eq!(poll(0, None, Hold), (Response(Hold, "other"), 100));
        assert_eq!(poll(1, short, Run), (Response(Hold, "other"), 100));
        assert_eq!(poll(10, short, Run), (memory, 100));
        // Nor does a GPU job whose device someone has just stopped using.
        let both = Response(Hold, MEMORY_AND_GPU);
        assert_eq!(poll(11, short, Park).0, both);
        assert_eq!(poll(12, short, Run).0, both);
        // Those that run on leave other work its CPU time.
        assert_eq!(poll(21, short, Throttle), (memory, 50));
        assert_eq!(poll(30, short, Run), (memory, 50));
        // The shortage itself has to be over for as long too.
        assert_eq!(poll(31, None, Run), (memory, 100));
        assert_eq!(poll(39, None, Run), (memory, 100));
        assert_eq!(poll(40, None, Run), (Response::default(), 100));
    }
    #[test]
    fn jobs_keep_the_cpu_unless_someone_uses_the_machine() {
        let l = Limits {
            psi: [None; 3],
            busy: 50.,
            temperature: None,
            reserve: None,
        };
        let pct = |s: &Sample, mode, gpu, in_use| {
            let slows = slows(s, &l, mode, in_use);
            let response = decide(s, &l, mode, gpu);
            assert!(response.0 >= slows.0);
            share(mode, response, slows)
        };
        let mut s = Sample::default();
        // A model server that stays loaded only takes VRAM.
        let short = Response(Park, "vram-reserve");
        assert_eq!(pct(&s, "background", short, false), 100);
        assert_eq!(pct(&s, "quiet", short, false), 25);
        // The same can be true of a game that nobody named.
        assert_eq!(pct(&s, "background", short, true), 25);
        assert_eq!(pct(&s, "quiet", short, true), 10);
        assert_eq!(pct(&s, "unlimited", short, true), 100);
        // The pause of GPU jobs hides no other load.
        s.load = 60.;
        assert_eq!(pct(&s, "background", short, false), 50);
        s.game = true;
        assert_eq!(pct(&s, "background", short, false), 25);
        // One that holds every job is no reason to slow them.
        let hot = Response(Hold, "gpu-temperature");
        assert_eq!(pct(&s, "background", hot, true), 100);
    }
    #[test]
    fn a_hold_does_not_hide_that_the_gpu_is_wanted() {
        let l = Limits {
            psi: [Some(40.), None, None],
            busy: 50.,
            temperature: None,
            reserve: None,
        };
        let mut s = Sample {
            psi: [Some(90.), None, None],
            game: true,
            ..Default::default()
        };
        let decision = decide(&s, &l, "background", Response::default());
        assert_eq!(decision, Response(Hold, "cpu-pressure"));
        assert!(wants(&s, "background", false) && !wants(&s, "unlimited", false));
        s.game = false;
        assert!(!wants(&s, "background", false) && wants(&s, "unlimited", true));
        // It lasts as long as a pause of the GPU would.
        let mut policy = Policy::default();
        let start = Instant::now();
        let mut poll = |t, wanted| {
            let now = start + Duration::from_secs(t);
            policy.gpu_wanted(now, wanted, Duration::from_secs(10))
        };
        assert!(!poll(0, false) && poll(1, true) && poll(10, false));
        assert!(poll(10, true) && poll(19, false) && !poll(20, false));
    }
}
