//! How often to checkpoint a job whose owner did not say.
//!
//! A job stands still while it is saved, and its image wears the disk. The
//! less often that happens, the more work a crash or a power cut costs. What
//! both cost together is least at the square root of twice the time that a
//! checkpoint takes times the time between two such losses. (J. W. Young, A
//! first order approximation to the optimum checkpoint interval, 1974.)
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::{jobs, queue, rollback};

/// How often to checkpoint a job before its first checkpoint tells more, in
/// seconds, and how soon to try again after one that failed.
pub const DEFAULT: u32 = 3600;
const HOUR: Duration = Duration::from_secs(DEFAULT as u64);
/// How often a worker is assumed to lose what its jobs have not saved.
const LOSS: Duration = Duration::from_secs(14 * 24 * 3600);
/// The bounds of the interval. A guess at how often work is lost should
/// neither keep the disk busy nor cost most of a day.
const LEAST: Duration = Duration::from_secs(15 * 60);
const MOST: Duration = Duration::from_secs(4 * 3600);
/// Count writing an image as if it held up a job at this many bytes per
/// second. CRIU writes much faster, but the disk still wears.
const WRITING: u64 = 100_000_000;

/// In a checkpoint's directory, for how many milliseconds the job stood
/// still for it.
pub const RECORD: &str = "froze";

/// Record in the directory CHECKPOINT how long the job stood still for it.
/// Nothing but the pace depends on this, so carry on without.
pub fn record(checkpoint: &Path, froze: Duration) {
    let text = froze.as_millis().to_string();
    if let Err(err) = queue::publish(checkpoint, RECORD, text.as_bytes()) {
        eprintln!("compute: cannot record how long the checkpoint took: {err}");
    }
}

/// The best interval for a job that stands still for FROZE while it writes an
/// image of BYTES.
fn best(froze: Duration, bytes: u64) -> Duration {
    let cost = froze.max(Duration::from_secs_f64(bytes as f64 / WRITING as f64));
    let best = (2. * cost.as_secs_f64() * LOSS.as_secs_f64()).sqrt();
    Duration::from_secs_f64(best.clamp(LEAST.as_secs_f64(), MOST.as_secs_f64()))
}

/// The interval that suits the job whose engine keeps its state in TASK, and
/// when its last checkpoint was taken. The job can write there, but this
/// affects only itself.
fn suited(task: &Path) -> (Duration, Option<SystemTime>) {
    let last = rollback::kept(task).into_iter().rfind(|c| !c.aside);
    let Some(last) = last else {
        return (HOUR, None);
    };
    let froze = jobs::read(last.path(), RECORD).trim().parse().ok();
    let interval = froze.map_or(HOUR, |ms| best(Duration::from_millis(ms), last.bytes));
    (interval, last.taken)
}

/// How often a job is checkpointed that asks for INTERVAL seconds, or, if
/// that is not FIXED, whatever suits the state in TASK.
pub fn interval(task: &Path, interval: u32, fixed: bool) -> Duration {
    if fixed {
        Duration::from_secs(interval.into())
    } else {
        suited(task).0
    }
}

/// Says when a running job's next periodic checkpoint is due.
pub struct Pace {
    task: PathBuf,
    fixed: Option<Duration>,
    /// When the job started here, or its last periodic checkpoint did.
    since: Instant,
    /// When to look again whether one is due.
    next: Instant,
    /// If that one is not known to have worked, when the job's last checkpoint
    /// was taken then.
    before: Option<Option<SystemTime>>,
}

impl Pace {
    pub fn new(task: &Path, interval: u32, fixed: bool) -> Self {
        let mut pace = Self {
            task: task.to_owned(),
            fixed: fixed.then(|| Duration::from_secs(interval.into())),
            since: Instant::now(),
            next: Instant::now(),
            before: None,
        };
        pace.done(true);
        pace
    }

    /// Whether to take a checkpoint now.
    pub fn due(&mut self) -> bool {
        if Instant::now() < self.next {
            return false;
        }
        if self.fixed.is_some() {
            return true;
        }
        let (mut interval, taken) = suited(&self.task);
        let mut passed = self.since.elapsed();
        if self.before == Some(taken) {
            // Nothing came of the last one, whatever its cost was to be.
            interval = HOUR;
        } else if let Some(age) = taken.and_then(|taken| taken.elapsed().ok()) {
            // One that someone asked for, or that tested a restore, counts too.
            passed = passed.min(age);
        }
        self.next = Instant::now() + interval.saturating_sub(passed);
        passed >= interval
    }

    /// Count from now, as a checkpoint has been tried. WORKED tells whether it
    /// is known to be complete. Any other has failed if no new one is there
    /// by the time the next is due.
    pub fn done(&mut self, worked: bool) {
        self.since = Instant::now();
        self.before = (!worked).then(|| suited(&self.task).1);
        self.next = self.since + self.fixed.unwrap_or(LEAST);
    }

    /// Leave out TIME for which the job was suspended.
    pub fn waited(&mut self, time: Duration) {
        self.since += time;
        self.next += time;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn cheap_checkpoints_are_frequent_and_costly_ones_rare() {
        let minutes = |froze, bytes| best(Duration::from_millis(froze), bytes).as_secs() / 60;
        assert_eq!(minutes(100, 1_000_000), 15);
        assert_eq!(minutes(1000, 30_000_000), 25);
        assert_eq!(minutes(5000, 150_000_000), 57);
        assert_eq!(minutes(60_000, 1_500_000_000), 200);
        assert_eq!(minutes(3_600_000, 0), 240);
        // CRIU can write a gigabyte in a second.
        assert_eq!(minutes(1000, 1_000_000_000), 81);
    }

    #[test]
    fn only_an_unspecified_interval_follows_the_last_checkpoint() {
        let task = std::env::temp_dir().join(format!("compute-pace-{}", std::process::id()));
        let _ = fs::remove_dir_all(&task);
        let generation = task.join("generation-1");
        fs::create_dir_all(&generation).unwrap();
        let ago = |pace: &mut Pace, minutes: u64| {
            let time = Duration::from_secs(minutes * 60);
            pace.since -= time;
            pace.next -= time;
            pace.due()
        };
        let mut pace = Pace::new(&task, DEFAULT, false);
        assert!(!ago(&mut pace, 59));
        assert!(ago(&mut pace, 1));
        // A checkpoint from an older compute says nothing about its cost.
        let image = generation.join("ckpt_a.dmtcp");
        fs::write(&image, "").unwrap();
        assert_eq!(interval(&task, DEFAULT, false).as_secs(), 3600);
        record(&generation, Duration::from_millis(100));
        assert_eq!(interval(&task, DEFAULT, false), LEAST);
        assert_eq!(interval(&task, DEFAULT, true).as_secs(), 3600);
        // The job started long ago, but was saved just now.
        assert!(!ago(&mut pace, 0));
        let old = SystemTime::now() - LEAST;
        fs::File::open(&image).unwrap().set_modified(old).unwrap();
        pace.next = Instant::now();
        assert!(pace.due());
        pace.done(true);
        assert!(!ago(&mut pace, 14));
        assert!(ago(&mut pace, 1));
        // The next attempt after a failure comes after an hour, and so does
        // one after a dump that began, but left no checkpoint.
        for froze in [MOST, LEAST / 1000] {
            record(&generation, froze);
            pace.done(false);
            assert!(!ago(&mut pace, 59));
            assert!(ago(&mut pace, 1));
        }
        // One that did, even after more than an hour, counts from its time.
        let saved = |minutes: u64| {
            let time = SystemTime::now() - Duration::from_secs(minutes * 60);
            let image = fs::File::open(&image).unwrap();
            image.set_modified(time).unwrap();
        };
        saved(20);
        assert!(!ago(&mut pace, 1));
        assert!(pace.next < Instant::now() + LEAST);
        record(&generation, MOST);
        pace.done(false);
        saved(10);
        assert!(!ago(&mut pace, 65));
        assert!(pace.next > Instant::now() + MOST - LEAST);
        // Even if the clock has jumped since.
        saved(9999);
        assert!(!ago(&mut pace, 120));
        let mut fixed = Pace::new(&task, 60, true);
        assert!(!fixed.due());
        fixed.waited(Duration::from_secs(60));
        assert!(!ago(&mut fixed, 1));
        assert!(ago(&mut fixed, 1));
        fs::remove_dir_all(task).unwrap();
    }
}
