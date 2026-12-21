//! A separate, unprivileged monitor owns a volatile pause request. Manual
//! pauses live in the queue and survive both monitor restarts and reboots.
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pause {
    Checkpoint,
    Gpu,
}

#[derive(Default)]
struct Policy {
    active: Option<Pause>,
    last_busy: Option<Instant>,
}

impl Policy {
    fn update(&mut self, now: Instant, busy: Option<Pause>, cooldown: Duration) {
        if let Some(mode) = busy {
            self.last_busy = Some(now);
            // Never trade an existing disk-backed pause for a weaker pause.
            if self.active != Some(Pause::Checkpoint) {
                self.active = Some(mode);
            }
        } else if self
            .last_busy
            .is_some_and(|last| now.duration_since(last) >= cooldown)
        {
            self.active = None;
        }
    }
}

pub fn monitor() -> io::Result<()> {
    let names = std::env::args().skip(2).collect::<Vec<_>>();
    let seconds = std::env::var("COMPUTE_COOLDOWN")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(30);
    let mut limits = Vec::new();
    for (key, path) in [
        ("CPU", "/sys/fs/cgroup/user.slice/cpu.pressure"),
        ("IO", "/sys/fs/cgroup/user.slice/io.pressure"),
        ("MEMORY", "/proc/pressure/memory"),
    ] {
        if let Ok(value) = std::env::var(format!("COMPUTE_{key}_PRESSURE")) {
            let limit: f64 = value.parse().map_err(io::Error::other)?;
            limits.push((path, limit));
        }
    }
    let dir = Path::new(DIRECTORY);
    let mut policy = Policy::default();
    loop {
        let busy = if limits.iter().any(|(path, limit)| {
            fs::read_to_string(path)
                .ok()
                .and_then(|text| avg10(&text))
                .is_some_and(|value| value >= *limit)
        }) {
            Some(Pause::Checkpoint)
        } else if foreground(&names) {
            Some(Pause::Gpu)
        } else {
            None
        };
        let previous = policy.active;
        policy.update(Instant::now(), busy, Duration::from_secs(seconds));
        if previous != policy.active {
            match policy.active {
                Some(Pause::Checkpoint) => queue::publish(dir, "paused", b"pressure")?,
                Some(Pause::Gpu) => queue::publish(dir, "paused", b"--gpu")?,
                None => fs::remove_file(dir.join("paused"))?,
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_escalates_a_gpu_pause_and_requires_continuous_quiet() {
        assert_eq!(
            avg10("some avg10=2.34 avg60=1.0\nfull avg10=0.50"),
            Some(2.34)
        );
        assert_eq!(avg10("full avg10=0.50"), None);
        let mut policy = Policy::default();
        let start = Instant::now();
        let mut poll = |seconds, busy| {
            policy.update(
                start + Duration::from_secs(seconds),
                busy,
                Duration::from_secs(10),
            );
            policy.active
        };
        assert!(poll(0, Some(Pause::Gpu)) == Some(Pause::Gpu));
        assert!(poll(1, Some(Pause::Checkpoint)) == Some(Pause::Checkpoint));
        assert!(poll(4, Some(Pause::Gpu)) == Some(Pause::Checkpoint));
        assert!(poll(13, None) == Some(Pause::Checkpoint));
        assert!(poll(14, None).is_none());
    }
}
