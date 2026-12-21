//! A separate, unprivileged monitor owns a volatile pause request. Manual
//! pauses live in the queue and survive both monitor restarts and reboots.
mod gpu;
use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::queue;

pub const DIRECTORY: &str = "/run/compute-pressure";

fn avg10(input: &str) -> Option<f64> {
    input
        .lines()
        .find(|line| line.starts_with("some "))?
        .split_whitespace()
        .find_map(|field| field.strip_prefix("avg10=")?.parse().ok())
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
                .is_ok_and(|cgroup| cgroup.contains(":/user.slice/"))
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
            _ => return Err(crate::HELP.into()),
        }
    }
    println!("Requested mode: {}", profile());
    println!("{}", summary());
    Ok(())
}

pub fn summary() -> String {
    let path = Path::new(DIRECTORY).join("state");
    if path
        .metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|m| m.elapsed().ok())
        .is_some_and(|age| age.as_secs() < 20)
        && let Ok(state) = fs::read_to_string(path)
    {
        return state;
    }
    "action=hold reason=monitor-unavailable".into()
}

pub fn pause() -> Option<Vec<u8>> {
    if !enabled() {
        return None;
    }
    if profile() == "disabled" {
        return Some(b"disabled".to_vec());
    }
    let state = summary();
    match state.split_whitespace().next() {
        Some("action=run" | "action=throttle") => None,
        Some("action=park") => Some(b"--gpu".to_vec()),
        _ => Some(b"pressure".to_vec()),
    }
}

pub fn quota() -> u64 {
    if !enabled() {
        return 100;
    }
    summary()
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

#[derive(Default)]
struct Activity(Option<(Instant, u64)>);
impl Activity {
    fn sample(&mut self) -> f64 {
        let Ok(stat) = fs::read_to_string("/sys/fs/cgroup/user.slice/cpu.stat") else {
            self.0 = None;
            return 0.;
        };
        let Some(us) = stat
            .lines()
            .find_map(|line| line.strip_prefix("usage_usec ")?.parse::<u64>().ok())
        else {
            return 0.;
        };
        let now = Instant::now();
        let Some((before, previous)) = self.0.replace((now, us)) else {
            return 0.;
        };
        let elapsed = now.duration_since(before).as_secs_f64();
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        (us.saturating_sub(previous) as f64 / (elapsed * 10000. * cores as f64)).min(100.)
    }
}

#[derive(Default)]
struct Sample {
    load: f64,
    psi: [Option<f64>; 3],
    temp: Option<f64>,
    available: Option<f64>,
    idle: bool,
    game: bool,
}

fn sample(activity: &mut Activity, mode: &str, names: &[String]) -> Sample {
    Sample {
        load: activity.sample(),
        psi: [
            "/sys/fs/cgroup/user.slice/cpu.pressure",
            "/sys/fs/cgroup/user.slice/io.pressure",
            "/proc/pressure/memory",
        ]
        .map(|p| fs::read_to_string(p).ok().and_then(|s| avg10(&s))),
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
    }
}

struct Limits {
    psi: [Option<f64>; 3],
    busy: f64,
    temperature: Option<f64>,
    reserve: Option<f64>,
}

fn decide(s: &Sample, l: &Limits, mode: &str) -> Response {
    use Level::*;
    let high = |i: usize, fraction: f64| {
        s.psi[i]
            .zip(l.psi[i])
            .is_some_and(|(v, t)| v >= t * fraction)
    };
    if mode == "disabled" {
        return Response(Hold, "disabled");
    }
    if l.temperature
        .is_some_and(|max| s.temp.is_none_or(|t| t >= max))
    {
        return Response(Hold, "cpu-temperature");
    }
    if l.reserve
        .is_some_and(|min| s.available.is_none_or(|n| n < min))
    {
        return Response(Hold, "memory-reserve");
    }
    if high(2, 1.) {
        return Response(Hold, "memory-pressure");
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

fn pct(mode: &str, level: Level) -> u64 {
    match (mode, level) {
        ("quiet", Level::Throttle | Level::Park) => 10,
        ("quiet", _) => 25,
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
        reserve: limit("RESERVE_MIB"),
    };
    let dir = Path::new(DIRECTORY);
    let mut policy = Policy::default();
    let mut activity = Activity::default();
    let mut gpu = gpu::Monitor::default();
    let mut previous = String::new();
    let mut last_action = None;
    loop {
        let mode = profile();
        if mode != previous {
            policy = Policy::default();
            previous = mode.clone();
        }
        let s = sample(&mut activity, &mode, &names);
        let reading = gpu.poll(&mode);
        let mut decision = decide(&s, &limits, &mode);
        if reading.response.0 > decision.0 {
            decision = reading.response;
        }
        let response = policy.update(Instant::now(), decision, cooldown);
        let Response(level, reason) = response;
        let action = match level {
            Level::Hold => "hold",
            Level::Park => "park",
            Level::Throttle => "throttle",
            Level::Run => "run",
        };
        let quota = pct(&mode, level);
        let reason = if reason.is_empty() { "clear" } else { reason };
        let summary = format!(
            "action={action} mode={mode} reason={reason} cpu_pct={quota} user_cpu_pct={:.1} cpu_psi={} io_psi={} memory_psi={} cpu_c={} available_mib={}",
            s.load,
            metric(s.psi[0]),
            metric(s.psi[1]),
            metric(s.psi[2]),
            metric(s.temp),
            metric(s.available)
        );
        let summary = summary + &reading.summary;
        queue::publish(dir, "state", summary.as_bytes())?;
        if last_action != Some((level, reason, quota)) {
            eprintln!("compute: {summary}");
            match level {
                Level::Hold => queue::publish(dir, "paused", b"pressure")?,
                Level::Park => queue::publish(dir, "paused", b"--gpu")?,
                _ => {
                    if dir.join("paused").exists() {
                        fs::remove_file(dir.join("paused"))?;
                    }
                }
            }
            last_action = Some((level, reason, quota));
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Level::*;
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
        assert_eq!(decide(&s, &l, "background").0, Run);
        assert_eq!(decide(&s, &l, "idle-only").0, Hold);
        s.load = 75.;
        assert_eq!(decide(&s, &l, "background").0, Throttle);
        s.game = true;
        assert_eq!(decide(&s, &l, "background").0, Park);
        s.psi[0] = Some(40.);
        assert_eq!(decide(&s, &l, "background").0, Hold);
        assert_eq!(decide(&s, &l, "unlimited").0, Run);
        s.temp = Some(90.);
        assert_eq!(decide(&s, &l, "unlimited").0, Hold);
        s.temp = Some(40.);
        s.available = Some(500.);
        assert_eq!(decide(&s, &l, "unlimited").0, Hold);
        assert_eq!(pct("quiet", Run), 25);
        assert_eq!(pct("quiet", Throttle), 10);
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
}
