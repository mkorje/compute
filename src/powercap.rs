//! Limit the power that a CPU draws while jobs run, through the kernel's
//! powercap zones, which only root may change.
//!
//! The limit slows everything on the CPU, so it holds only while compute's
//! jobs are what uses it. Once the monitor makes way for other work, or no
//! job runs, the machine gets its own limits back. The originals are kept on
//! disk before the first change, so that a second command can put them back
//! after a crash.
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::pressure;
use crate::queue;
use crate::sys::{O_NOFOLLOW, O_NONBLOCK};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const ZONES: &str = "/sys/class/powercap";
/// What was changed, in the unit's runtime directory.
const CHANGED: &str = "changed";
/// The kernel may load the driver only after the service starts.
const PATIENCE: Duration = Duration::from_secs(30);
/// Jobs count as running for this long after they last used the CPU, and other
/// work as needing it for as long, so that the limit does not come and go.
const GRACE: Duration = Duration::from_secs(10);
/// How long to look after a value that was put back. The kernel saves the
/// limits when a sleep begins and writes them again once programs run after
/// it, so compute's can return after they were lifted.
const RETURNS: Duration = Duration::from_secs(30);
/// The share of one CPU below which jobs only wait, as paused ones do.
const IDLE: f64 = 0.1;

/// The files with each CPU package's long and short-term limits below ZONES, in
/// microwatts. The peak limit is for microseconds, and a sustained one there
/// would cripple the CPU. intel-rapl-mmio names the same packages again, and
/// the hardware keeps to the lower of the two. Leave alone a package whose
/// limits are off, since the kernel turns more than these two on and off
/// together and cannot tell which were on.
fn limits(zones: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for zone in fs::read_dir(zones).into_iter().flatten().flatten() {
        let name = zone.file_name();
        let zone = zone.path();
        let read = |name: &str| fs::read_to_string(zone.join(name)).unwrap_or_default();
        if name.to_string_lossy().starts_with("intel-rapl-mmio")
            || !read("name").starts_with("package")
            || read("enabled").trim() == "0"
        {
            continue;
        }
        found.extend(
            (0..4)
                .filter(|n| {
                    let name = read(&format!("constraint_{n}_name"));
                    matches!(name.trim(), "long_term" | "short_term")
                })
                .map(|n| zone.join(format!("constraint_{n}_power_limit_uw")))
                .filter(|path| number(path).is_some()),
        );
    }
    found
}

fn number(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// A value that compute changed.
#[derive(Clone, Debug, PartialEq)]
struct Change {
    path: PathBuf,
    original: u64,
    /// What the file says since, once it is known. The kernel rounds to the
    /// hardware's units.
    ours: Option<u64>,
    /// When the original was put back.
    lifted: Option<Instant>,
}

/// The changes in place and those lifted a moment ago, as DIR records them.
struct Changes {
    dir: PathBuf,
    list: Vec<Change>,
}

impl Changes {
    fn load(dir: &Path) -> Self {
        let text = fs::read_to_string(dir.join(CHANGED)).unwrap_or_default();
        let change = |line: &str| {
            let mut fields = line.splitn(3, ' ');
            Some(Change {
                original: fields.next()?.parse().ok()?,
                ours: fields.next()?.parse().ok(),
                path: fields.next()?.into(),
                lifted: None,
            })
        };
        Self {
            dir: dir.into(),
            list: text.lines().filter_map(change).collect(),
        }
    }

    fn save(&self) -> io::Result<()> {
        let mut text = String::new();
        for change in &self.list {
            text += &format!(
                "{} {} {}\n",
                change.original,
                change
                    .ours
                    .map_or_else(|| "-".into(), |ours| ours.to_string()),
                change.path.display()
            );
        }
        queue::publish(&self.dir, CHANGED, text.as_bytes())
    }

    /// Keep each of FILES to LIMIT microwatts, or to less. A value that is no longer ours
    /// comes from the firmware after a sleep, or from another program, and
    /// takes the place of the original.
    fn apply(&mut self, files: &[PathBuf], limit: u64) -> Result<()> {
        for file in files {
            let place = self.list.iter().position(|c| c.path == *file);
            let Some(current) = number(file) else {
                continue;
            };
            if let Some(place) = place
                && self.list[place].ours == Some(current)
            {
                // Also one that has come back.
                self.list[place].lifted = None;
                continue;
            }
            if let Some(place) = place {
                self.list.remove(place);
            }
            // Firmware without a limit can report zero.
            if current != 0 && current <= limit {
                if place.is_some() {
                    self.save()?;
                }
                continue;
            }
            let path = file.display();
            self.list.push(Change {
                path: file.clone(),
                original: current,
                ours: None,
                lifted: None,
            });
            self.save()?;
            let set = || -> Result<u64> {
                fs::write(file, limit.to_string())
                    .map_err(|e| format!("cannot change {path}: {e}"))?;
                Ok(number(file).ok_or_else(|| format!("cannot read {path}"))?)
            };
            let mut ours = set()?;
            if !taken(limit, ours) {
                // Another program may have written it just then.
                ours = set()?;
            }
            if !taken(limit, ours) {
                return Err(format!(
                    "{path} still says {ours}, so the firmware may have locked it"
                )
                .into());
            }
            self.list.last_mut().expect("the change just made").ours = Some(ours);
            self.save()?;
        }
        Ok(())
    }

    /// Lift what an earlier process left behind, and keep only what could not
    /// be put back on record. Later, the same value is someone else's choice.
    fn restore(&mut self) -> Result<()> {
        if self.list.is_empty() {
            return Ok(());
        }
        let lifted = self.lift(Instant::now());
        self.list.retain(|change| change.lifted.is_none());
        self.save()?;
        lifted
    }

    /// Put back every value that is still ours, the last one first, by NOW.
    /// One that was cut short right after its write counts as ours. Look again
    /// for a while in case ours returns, and keep what could not be put back.
    fn lift(&mut self, now: Instant) -> Result<()> {
        let mut failed = None;
        let mut settled = false;
        for change in self.list.iter_mut().rev() {
            let current = number(&change.path);
            let ours = change.ours.is_none() && change.lifted.is_none()
                || change.ours.is_some() && change.ours == current;
            if ours
                && current != Some(change.original)
                && let Err(e) = fs::write(&change.path, change.original.to_string())
            {
                failed = Some(format!("cannot restore {}: {e}", change.path.display()));
                continue;
            }
            let lifted = *change.lifted.get_or_insert(now);
            settled |= now.duration_since(lifted) >= RETURNS;
        }
        if settled {
            self.list.retain(|change| {
                change
                    .lifted
                    .is_none_or(|lifted| now.duration_since(lifted) < RETURNS)
            });
            self.save()?;
        }
        failed.map_or(Ok(()), |e| Err(e.into()))
    }
}

/// Whether a file that says NOW took the value WANTED, give or take the watt
/// to which hardware may round.
fn taken(wanted: u64, now: u64) -> bool {
    now.abs_diff(wanted) <= 1_000_000
}

/// Whether the monitor's STATE leaves the CPU to compute's jobs. Beside other
/// work, a limit would slow that work too. While memory is short or GPU jobs
/// are parked, the reason hides any load, but not what the other jobs get.
fn undisturbed(state: &str) -> bool {
    let field = |name: &str| {
        state
            .split_whitespace()
            .find_map(|field| field.strip_prefix(name)?.strip_prefix('='))
    };
    let run_on = match (field("action"), field("reason")) {
        (Some("run" | "park"), _) => true,
        (Some("hold"), Some(reason)) => pressure::memory_only(reason),
        _ => false,
    };
    let share = field("cpu_pct").and_then(|pct| pct.parse().ok());
    run_on && share == field("mode").map(pressure::full_share)
}

/// The monitor's last report, or nothing if it is out of date. The queue's
/// unprivileged account owns the directory, so follow no link there and wait
/// for no pipe.
fn state(dir: &Path) -> String {
    let read = || -> io::Result<String> {
        let file = File::options()
            .read(true)
            .custom_flags(O_NOFOLLOW | O_NONBLOCK)
            .open(dir.join("state"))?;
        let meta = file.metadata()?;
        let mut text = String::new();
        if meta.is_file()
            && meta
                .modified()?
                .elapsed()
                .is_ok_and(|age| age < Duration::from_secs(20))
        {
            file.take(4096).read_to_string(&mut text)?;
        }
        Ok(text)
    };
    read().unwrap_or_default()
}

/// Whether other work has left the CPU to the jobs for a while by NOW, given
/// when it last DISTURBED them and whether it does not now. Load near the
/// monitor's threshold would otherwise move the limit every second.
fn calm(disturbed: &mut Option<Instant>, undisturbed: bool, now: Instant) -> bool {
    if !undisturbed {
        *disturbed = Some(now);
    }
    disturbed.is_none_or(|at| now.duration_since(at) >= GRACE)
}

/// Notices when compute's jobs use the CPU.
#[derive(Default)]
struct Jobs {
    last: Option<(Instant, u64)>,
    active: Option<Instant>,
}

impl Jobs {
    /// Whether they did lately, given the CPU time in microseconds that their
    /// slice has USED by NOW.
    fn run(&mut self, now: Instant, used: Option<u64>) -> bool {
        // systemd removes an idle slice and recreates it from zero later.
        let used = used.unwrap_or(0);
        if let Some((before, previous)) = self.last.replace((now, used)) {
            let spent = used.checked_sub(previous).unwrap_or(used);
            let elapsed = now.duration_since(before).as_micros() as f64;
            if spent as f64 >= elapsed * IDLE && spent > 0 {
                self.active = Some(now);
            }
        }
        self.active
            .is_some_and(|active| now.duration_since(active) < GRACE)
    }
}

/// `limit-power WATTS`, as root: keep each CPU package to WATTS while jobs
/// run and nothing else needs the CPU. `limit-power restore` undoes what is
/// left of that.
pub fn command(choice: &str) -> Result<()> {
    let dir = std::env::var_os("RUNTIME_DIRECTORY").ok_or("no runtime directory")?;
    let mut changes = Changes::load(Path::new(&dir));
    changes.restore()?;
    if choice == "restore" {
        return Ok(());
    }
    let watts: u64 = choice.parse()?;
    let limit = watts.checked_mul(1_000_000).ok_or("too many watts")?;
    let zones =
        std::env::var_os("COMPUTE_POWERCAP").map_or_else(|| PathBuf::from(ZONES), PathBuf::from);
    let started = Instant::now();
    let mut files = loop {
        let files = limits(&zones);
        if !files.is_empty() {
            break files;
        }
        if started.elapsed() >= PATIENCE {
            return Err(format!(
                "{} has no CPU package whose power Linux can limit, so jobs run without a limit. \
                 Intel CPUs need the intel_rapl_msr module and limits that are on, which the \
                 firmware can prevent by turning them off or locking them. AMD's only report their \
                 energy",
                zones.display()
            )
            .into());
        }
        std::thread::sleep(Duration::from_secs(1));
    };
    println!("Each CPU package may draw {watts} W while only jobs use it");
    let mut jobs = Jobs::default();
    let mut disturbed = None;
    let mut limited = false;
    loop {
        let now = Instant::now();
        let run = jobs.run(now, pressure::usage(Path::new(crate::resources::SLICE)));
        let undisturbed = undisturbed(&state(Path::new(pressure::DIRECTORY)));
        let wanted = calm(&mut disturbed, undisturbed, now) && run;
        if wanted {
            if !limited {
                // The driver may have added a package since.
                files = limits(&zones);
            }
            changes.apply(&files, limit)?;
        } else {
            changes.lift(now)?;
        }
        if wanted != limited {
            println!(
                "{}",
                if wanted {
                    "Jobs run, so the limit holds"
                } else if run {
                    "Lifted the limit, since the monitor holds jobs back"
                } else {
                    "Lifted the limit, since no job runs"
                }
            );
            limited = wanted;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tree(PathBuf);

    impl Tree {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir()
                .join(format!("compute-powercap-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let tree = Self(root);
            fs::create_dir_all(tree.0.join("run")).unwrap();
            tree.zone("intel-rapl", "", &[]);
            tree.zone(
                "intel-rapl:0",
                "package-0",
                &[("long_term", 65), ("short_term", 100), ("peak_power", 200)],
            );
            tree.zone("intel-rapl:0:0", "core", &[("long_term", 0)]);
            tree.zone("intel-rapl:1", "psys", &[("long_term", 90)]);
            tree.zone("intel-rapl-mmio:0", "package-0", &[("long_term", 65)]);
            tree
        }

        fn zone(&self, zone: &str, name: &str, limits: &[(&str, u64)]) {
            let dir = self.0.join("zones").join(zone);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("enabled"), "1\n").unwrap();
            fs::write(dir.join("name"), format!("{name}\n")).unwrap();
            for (n, (name, watts)) in limits.iter().enumerate() {
                fs::write(dir.join(format!("constraint_{n}_name")), name).unwrap();
                let limit = format!("{}\n", watts * 1_000_000);
                fs::write(dir.join(format!("constraint_{n}_power_limit_uw")), limit).unwrap();
            }
        }

        fn files(&self) -> Vec<PathBuf> {
            super::limits(&self.0.join("zones"))
        }

        fn changes(&self) -> Changes {
            Changes::load(&self.0.join("run"))
        }

        fn package(&self, file: &str) -> PathBuf {
            self.0.join("zones/intel-rapl:0").join(file)
        }

        /// The package's long and short-term limits in watts.
        fn limits(&self) -> [u64; 2] {
            [0, 1].map(|n| {
                let file = format!("constraint_{n}_power_limit_uw");
                number(&self.package(&file)).unwrap() / 1_000_000
            })
        }

        fn set(&self, constraint: u32, watts: u64) {
            let file = format!("constraint_{constraint}_power_limit_uw");
            fs::write(self.package(&file), (watts * 1_000_000).to_string()).unwrap();
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const W: u64 = 1_000_000;

    #[test]
    fn only_a_packages_own_limits_change() {
        let tree = Tree::new("zones");
        assert_eq!(
            tree.files(),
            [
                tree.package("constraint_0_power_limit_uw"),
                tree.package("constraint_1_power_limit_uw"),
            ]
        );
        assert!(limits(&tree.0.join("nowhere")).is_empty());
        // Turning limits on and off again could lose some that were on.
        fs::write(tree.package("enabled"), "0\n").unwrap();
        assert!(tree.files().is_empty());
    }

    #[test]
    fn a_limit_lowers_and_its_end_restores() {
        let tree = Tree::new("limit");
        let files = tree.files();
        let mut changes = tree.changes();
        changes.apply(&files, 45 * W).unwrap();
        assert_eq!(tree.limits(), [45, 45]);
        // Nothing changes while ours are in place.
        let before = changes.list.clone();
        changes.apply(&files, 45 * W).unwrap();
        assert_eq!(changes.list, before);
        changes.lift(Instant::now()).unwrap();
        assert_eq!(tree.limits(), [65, 100]);
        // Firmware without a short-term limit can report zero.
        tree.set(1, 0);
        changes.apply(&files, 45 * W).unwrap();
        assert_eq!(tree.limits(), [45, 45]);
        changes.lift(Instant::now()).unwrap();
        assert_eq!(tree.limits(), [65, 0]);
        tree.set(1, 100);
        // It never raises one.
        changes.apply(&files, 80 * W).unwrap();
        assert_eq!(tree.limits(), [65, 80]);
        // The record goes once the values have stayed for a while.
        let now = Instant::now();
        changes.lift(now).unwrap();
        assert_eq!(tree.limits(), [65, 100]);
        assert!(!tree.changes().list.is_empty());
        changes.lift(now + RETURNS).unwrap();
        assert!(changes.list.is_empty() && tree.changes().list.is_empty());
    }

    #[test]
    fn a_crash_leaves_enough_on_record_to_restore_once() {
        let tree = Tree::new("crash");
        tree.changes().apply(&tree.files(), 45 * W).unwrap();
        tree.changes().restore().unwrap();
        assert_eq!(tree.limits(), [65, 100]);
        // Later, the same value is someone else's choice.
        tree.set(0, 45);
        tree.changes().restore().unwrap();
        assert_eq!(tree.limits(), [45, 100]);
        // Also after one that ended before it knew how the kernel rounds.
        let path = tree.package("constraint_0_power_limit_uw");
        let record = format!("{} - {}\n", 65 * W, path.display());
        fs::write(tree.0.join("run").join(CHANGED), record).unwrap();
        tree.set(0, 44);
        tree.changes().restore().unwrap();
        assert_eq!(tree.limits(), [65, 100]);
        tree.set(0, 30);
        tree.changes().restore().unwrap();
        assert_eq!(tree.limits(), [30, 100]);
    }

    #[test]
    fn values_that_others_set_take_the_place_of_the_originals() {
        let tree = Tree::new("others");
        let files = tree.files();
        let mut changes = tree.changes();
        changes.apply(&files, 45 * W).unwrap();
        // The firmware sets its own again at a resume.
        tree.set(0, 70);
        changes.apply(&files, 45 * W).unwrap();
        assert_eq!(tree.limits(), [45, 45]);
        // A lower one from another program stays, also at the end.
        tree.set(1, 30);
        changes.apply(&files, 45 * W).unwrap();
        assert_eq!(tree.limits(), [45, 30]);
        changes.lift(Instant::now()).unwrap();
        assert_eq!(tree.limits(), [70, 30]);
        // Between two looks, only what is still ours goes back.
        changes.apply(&files, 45 * W).unwrap();
        tree.set(0, 50);
        changes.lift(Instant::now()).unwrap();
        assert_eq!(tree.limits(), [50, 30]);
    }

    #[test]
    fn a_limit_that_the_kernel_brings_back_after_a_sleep_never_stays() {
        let tree = Tree::new("sleep");
        let files = tree.files();
        let mut changes = tree.changes();
        let start = Instant::now();
        // The kernel saves the limits as a sleep begins, and writes them again
        // only after the service has lifted them.
        let sleep = |changes: &mut Changes| {
            changes.apply(&files, 45 * W).unwrap();
            changes.lift(start).unwrap();
            assert_eq!(tree.limits(), [65, 100]);
            tree.set(0, 45);
            tree.set(1, 45);
        };
        sleep(&mut changes);
        changes.lift(start + Duration::from_secs(1)).unwrap();
        assert_eq!(tree.limits(), [65, 100]);
        // A job may go on at once.
        sleep(&mut changes);
        changes.apply(&files, 45 * W).unwrap();
        assert_eq!(tree.limits(), [45, 45]);
        changes.lift(start).unwrap();
        assert_eq!(tree.limits(), [65, 100]);
        // Long after, the same value is someone else's choice.
        changes.lift(start + RETURNS).unwrap();
        tree.set(0, 45);
        changes.lift(start + RETURNS).unwrap();
        assert_eq!(tree.limits(), [45, 100]);
    }

    #[test]
    fn an_original_that_cannot_be_put_back_stays_on_record() {
        let tree = Tree::new("failure");
        let mut changes = tree.changes();
        changes.apply(&tree.files(), 45 * W).unwrap();
        let file = tree.package("constraint_0_power_limit_uw");
        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        changes.list[0].ours = None;
        assert!(changes.lift(Instant::now()).is_err());
        changes.lift(Instant::now() + RETURNS).unwrap_err();
        assert_eq!(changes.list[0].original, 65 * W);
    }

    #[test]
    fn hardware_may_round_but_not_ignore_a_limit() {
        assert!(taken(45 * W, 45 * W - 125_000));
        assert!(taken(45 * W, 45 * W + 125_000));
        assert!(!taken(45 * W, 65 * W) && !taken(45 * W, 0));
    }

    #[test]
    fn a_limit_does_not_come_and_go_with_load_near_the_threshold() {
        let start = Instant::now();
        let mut disturbed = None;
        let mut calm = |undisturbed, seconds| {
            calm(
                &mut disturbed,
                undisturbed,
                start + Duration::from_secs(seconds),
            )
        };
        assert!(calm(true, 0));
        assert!(!calm(false, 1));
        assert!(!calm(true, 2));
        assert!(!calm(false, 5));
        assert!(!calm(true, 14));
        assert!(calm(true, 15));
    }

    #[test]
    fn a_limit_makes_way_for_other_work() {
        for (state, limits) in [
            ("action=run mode=background reason=clear cpu_pct=100", true),
            ("action=run mode=quiet reason=clear cpu_pct=25", true),
            (
                "action=throttle mode=background reason=foreground-load cpu_pct=50",
                false,
            ),
            (
                "action=throttle mode=quiet reason=foreground-load cpu_pct=10",
                false,
            ),
            (
                "action=hold mode=background reason=outside-hours cpu_pct=100",
                false,
            ),
            // Jobs that are not chosen go on while memory is short.
            (
                "action=hold mode=background reason=memory-reserve cpu_pct=100",
                true,
            ),
            (
                "action=hold mode=background reason=memory-reserve cpu_pct=50",
                false,
            ),
            (
                "action=hold mode=unlimited reason=memory-reserve cpu_pct=100",
                true,
            ),
            // So do those beside a program that only holds VRAM.
            (
                "action=park mode=background reason=vram-reserve cpu_pct=100",
                true,
            ),
            (
                "action=park mode=quiet reason=vram-reserve cpu_pct=25",
                true,
            ),
            // Someone may use the machine too, or have done so just now.
            (
                "action=park mode=background reason=vram-reserve cpu_pct=50",
                false,
            ),
            (
                "action=park mode=background reason=external-gpu cpu_pct=25",
                false,
            ),
            (
                "action=park mode=quiet reason=external-gpu cpu_pct=10",
                false,
            ),
            (
                "action=park mode=unlimited reason=gpu-power cpu_pct=100",
                true,
            ),
            ("action=run mode=background reason=clear", false),
            ("", false),
        ] {
            assert_eq!(undisturbed(state), limits, "{state}");
        }
    }

    #[test]
    fn only_a_fresh_report_in_a_plain_file_counts() {
        let tree = Tree::new("state");
        let file = tree.0.join("state");
        assert_eq!(state(&tree.0), "");
        fs::write(&file, "action=run").unwrap();
        assert_eq!(state(&tree.0), "action=run");
        let old = std::time::SystemTime::now() - Duration::from_secs(30);
        File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_eq!(state(&tree.0), "");
        let other = tree.0.join("other");
        fs::write(&other, "action=run").unwrap();
        fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(&other, &file).unwrap();
        assert_eq!(state(&tree.0), "");
    }

    #[test]
    fn jobs_that_wait_for_a_moment_still_run() {
        let start = Instant::now();
        let mut jobs = Jobs::default();
        let mut run = |second, used| jobs.run(start + Duration::from_secs(second), used);
        assert!(!run(0, Some(5_000_000)));
        // Paused jobs leave only their drains, which use next to nothing.
        assert!(!run(1, Some(5_020_000)));
        assert!(run(2, Some(6_000_000)));
        assert!(run(11, Some(6_010_000)));
        assert!(!run(12, Some(6_020_000)));
        // The slice goes once nothing runs, and starts from zero later.
        assert!(!run(13, None));
        assert!(run(14, Some(900_000)));
    }
}
