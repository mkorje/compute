//! How much energy a job used.
//!
//! The monitor reads what the processors and the GPU draw. Only root may read
//! the processors' counters, since quick readings of them can reveal what
//! other programs compute, so the monitor's own group may read them and
//! publishes only the average over a second or so. Each drain adds up its
//! job's share.
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::jobs::read;

/// The energy in joules that a job has used on the processors and on the GPU.
/// Neither file exists if nothing was measured.
pub const CPU: &str = "cpu_energy_j";
pub const GPU: &str = "gpu_energy_j";

/// The processors' energy counters, which Linux offers for Intel's and AMD's.
#[derive(Default)]
pub struct Counters {
    last: Option<(Instant, Vec<u64>)>,
}

/// The directories of the counters below ROOT that cover a whole processor.
/// Those with a second colon in their names are parts of one.
fn packages(root: &Path) -> Vec<PathBuf> {
    let package = |path: &PathBuf| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        name.strip_prefix("intel-rapl:")
            .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
            && fs::read_to_string(path.join("name")).is_ok_and(|name| name.starts_with("package"))
    };
    let entries = fs::read_dir(root).into_iter().flatten().flatten();
    let mut packages: Vec<_> = entries.map(|entry| entry.path()).filter(package).collect();
    packages.sort();
    packages
}

impl Counters {
    /// The watts that the processors have drawn since the last call, if their
    /// counters can be read.
    pub fn watts(&mut self) -> Option<f64> {
        let root = std::env::var_os("COMPUTE_POWERCAP")
            .map_or_else(|| PathBuf::from("/sys/class/powercap"), PathBuf::from);
        self.sample(&root, Instant::now())
    }

    fn sample(&mut self, root: &Path, time: Instant) -> Option<f64> {
        let packages = packages(root);
        let microjoules = |dir: &PathBuf| -> Option<u64> {
            let text = fs::read_to_string(dir.join("energy_uj")).ok()?;
            text.trim().parse().ok()
        };
        let now: Option<Vec<_>> = packages.iter().map(microjoules).collect();
        let Some(now) = now.filter(|now| !now.is_empty()) else {
            self.last = None;
            return None;
        };
        let (before, was) = self.last.replace((time, now.clone()))?;
        let seconds = time.duration_since(before).as_secs_f64();
        if was.len() != now.len() || seconds <= 0. {
            return None;
        }
        // A counter starts over when it is full, but also when the machine has
        // slept, and nothing tells which. Leave that one sample out.
        let rises = now.iter().zip(&was).map(|(now, was)| now.checked_sub(*was));
        let rise: u64 = rises.sum::<Option<u64>>()?;
        // Some virtual machines have a counter that never moves.
        (rise > 0).then(|| rise as f64 / 1e6 / seconds)
    }
}

/// The CPU time in microseconds that everything on the host has used.
fn host_cpu() -> Option<u64> {
    crate::pressure::usage(Path::new("/sys/fs/cgroup"))
}

/// The longest time in milliseconds that one reading stands for. After a
/// longer gap, the job was paused or at least hardly ran for most of it.
const LONGEST: u64 = 5_000;

/// The energy of one attempt of a job, added to what earlier ones used.
pub struct Meter {
    cpu: Option<f64>,
    gpu: Option<f64>,
    uses_gpu: bool,
    /// When it last looked, in milliseconds, with the CPU time used by then in
    /// microseconds, by the job and by the whole host.
    last: (u64, u64, Option<u64>),
}

/// The value of the monitor's FIELD, such as `gpu_w=`.
fn drawn(state: &str, field: &str) -> Option<f64> {
    let mut fields = state.split_whitespace();
    fields.find_map(|text| text.strip_prefix(field)?.parse().ok())
}

impl Meter {
    /// Go on from what the job in DIR has used so far.
    pub fn new(dir: &Path, uses_gpu: bool) -> Self {
        let used = |name| read(dir, name).parse().ok();
        Self {
            cpu: used(CPU),
            gpu: used(GPU),
            uses_gpu,
            last: (0, 0, host_cpu()),
        }
    }

    /// Count what the job used until MS, by when it had used CPU microseconds
    /// of CPU time. PARKED means that it left the GPU meanwhile.
    pub fn tick(&mut self, ms: u64, cpu: u64, parked: bool) {
        self.count(ms, cpu, host_cpu(), &crate::pressure::summary(), parked);
    }

    fn count(&mut self, ms: u64, cpu: u64, host: Option<u64>, state: &str, parked: bool) {
        let (before, own, all) = std::mem::replace(&mut self.last, (ms, cpu, host));
        let seconds = ms.saturating_sub(before).min(LONGEST) as f64 / 1000.;
        // The processors' energy is shared by CPU time.
        if let (Some(watts), Some(was), Some(now)) = (drawn(state, "cpu_w="), all, host) {
            let own = cpu.saturating_sub(own) as f64;
            let share = own / (now.saturating_sub(was) as f64).max(own).max(1.);
            *self.cpu.get_or_insert(0.) += watts * seconds * share;
        }
        // No other job uses the GPU meanwhile.
        if self.uses_gpu
            && !parked
            && let Some(watts) = drawn(state, "gpu_w=")
        {
            *self.gpu.get_or_insert(0.) += watts * seconds;
        }
    }

    /// The names and values to record in the job's directory.
    pub fn used(&self) -> impl Iterator<Item = (&'static str, u64)> {
        let used = [(CPU, self.cpu), (GPU, self.gpu)].into_iter();
        used.filter_map(|(name, joules)| Some((name, joules?.round() as u64)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn whole_processors_count_unless_a_counter_starts_over() {
        let root = std::env::temp_dir().join(format!("compute-rapl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let put = |zone: &str, name: &str, joules: u64| {
            let dir = root.join(zone);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("name"), name).unwrap();
            fs::write(dir.join("energy_uj"), format!("{}\n", joules * 1_000_000)).unwrap();
        };
        let start = Instant::now();
        let mut counters = Counters::default();
        let mut watts = |seconds| counters.sample(&root, start + Duration::from_secs(seconds));
        assert_eq!(watts(0), None);
        put("intel-rapl:0", "package-0\n", 100);
        put("intel-rapl:1", "package-1\n", 990);
        // Part of the first, the same one again, and the whole machine.
        put("intel-rapl:0:0", "core\n", 50);
        put("intel-rapl-mmio:0", "package-0\n", 100);
        put("intel-rapl:2", "psys\n", 5);
        assert_eq!(watts(1), None);
        put("intel-rapl:0", "package-0\n", 160);
        put("intel-rapl:1", "package-1\n", 1030);
        put("intel-rapl:2", "psys\n", 900);
        assert_eq!(watts(3), Some(50.));
        // A counter that stands still measures nothing.
        assert_eq!(watts(4), None);
        put("intel-rapl:0", "package-0\n", 260);
        put("intel-rapl:1", "package-1\n", 3);
        assert_eq!(watts(5), None);
        put("intel-rapl:1", "package-1\n", 23);
        assert_eq!(watts(6), Some(20.));
        fs::remove_file(root.join("intel-rapl:1/energy_uj")).unwrap();
        assert_eq!(watts(7), None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_job_uses_its_share_of_the_processors_and_the_whole_gpu() {
        let meter = |uses_gpu| Meter {
            cpu: None,
            gpu: None,
            uses_gpu,
            last: (0, 0, Some(1_000)),
        };
        let used = |meter: &Meter| meter.used().collect::<Vec<_>>();
        let state = "action=run cpu_w=80.0 gpu_w=200.0";
        let mut job = meter(true);
        // A quarter of the CPU time, for two seconds.
        job.count(2_000, 1_000_000, Some(4_001_000), state, false);
        assert_eq!(used(&job), [(CPU, 40), (GPU, 400)]);
        // Its state left the GPU, and it slept.
        job.count(4_000, 1_000_000, Some(8_001_000), state, true);
        assert_eq!(used(&job), [(CPU, 40), (GPU, 400)]);
        // It was suspended for an hour, which nothing measured.
        job.count(3_604_000, 1_000_000, Some(9_001_000), state, false);
        assert_eq!(used(&job), [(CPU, 40), (GPU, 1_400)]);
        let mut job = meter(false);
        job.count(1_000, 500_000, Some(501_000), "cpu_w=- gpu_w=200", false);
        assert_eq!(used(&job), []);
        // The host's time is read after the job's, but could lag.
        job.count(2_000, 1_500_000, Some(900_000), "cpu_w=30", false);
        assert_eq!(used(&job), [(CPU, 30)]);
    }
}
