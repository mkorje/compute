//! What goes wrong with a job's checkpoints, for its scheduler to announce.
//!
//! A job runs on when a checkpoint fails, so its state shows nothing. The
//! drain keeps the job's last fault in the job's directory, and the worker
//! adds it to its answer when the scheduler polls the job. A supervisor
//! cannot write there once it is confined, and systemd's stop command does
//! not know the job, so they leave a fault in the unit's runtime directory
//! for the drain to collect.
//!
//! What made one checkpoint fail, such as a full disk, usually fails the
//! next ones too. Faults that follow each other therefore form a run, which
//! the scheduler announces once. Checkpoints that fail now and then belong
//! to the same run, but not ones that fail for good after others worked. A
//! job that cannot start again has a run of its own each time.
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::{jobs, queue, rollback, shutdown};

/// In a job's directory, its last fault: three times in milliseconds since
/// the epoch, as in `Record`, and what went wrong. In the unit's runtime
/// directory, only that.
const FAULT: &str = "fault";
/// The same in the runtime directory while the drain records it.
const TAKEN: &str = "fault-taken";
/// A fault begins a new run if checkpoints have worked for this long.
pub const CALM: Duration = Duration::from_secs(6 * 3600);
/// So do checkpoints that worked once more and have then failed for this
/// long. A run must not hide that they no longer work at all.
pub const LASTING: Duration = Duration::from_secs(3 * 3600);
/// Begins a fault that keeps the job from running at all. That is not for the
/// run of its failed checkpoints to hide, or the other way round.
const STUCK: &str = "the job cannot start again yet: ";
/// The most characters of an error to pass on. The job's log has the rest.
const LONGEST: usize = 240;
/// Asks a worker to add a job's fault to its answer about the job. A worker
/// from before faults ignores it, and a scheduler from before does not ask.
pub const ASK: &str = "faults";
/// Asks it to say so if the job has saved no checkpoint since. A worker that
/// knows only of faults ignores this too.
pub const ASK_FAILING: &str = "failing";

#[derive(Clone, Debug, PartialEq)]
pub struct Fault {
    /// When its run began, which tells one run from the next.
    pub since: u64,
    pub why: String,
    /// If the worker says that no checkpoint has worked since: for how many
    /// milliseconds they had failed when the last one did. That grows with
    /// each further fault.
    pub failing: Option<u64>,
}

/// WHY on one line and not too long. Part of it can come from the job.
pub fn brief(why: &str) -> String {
    let line = why.split_whitespace().collect::<Vec<_>>().join(" ");
    let line: Vec<char> = line.chars().filter(|c| !c.is_control()).collect();
    if line.len() <= LONGEST {
        return line.into_iter().collect();
    }
    // It starts with what compute tried, and ends with what a program that
    // it ran had to say.
    let (start, end) = (&line[..LONGEST / 3], &line[line.len() - LONGEST / 2..]);
    format!("{}…{}", String::from_iter(start), String::from_iter(end))
}

/// The last fault of a job, as its drain keeps it.
struct Record {
    /// When the run began that the scheduler announces.
    since: u64,
    /// When the first fault happened after the last checkpoint that worked.
    failing: u64,
    last: u64,
    why: String,
}

impl Record {
    fn read(dir: &Path) -> Option<Self> {
        let text = jobs::read(dir, FAULT);
        let mut parts = text.splitn(4, ' ');
        let mut time = || parts.next()?.parse().ok();
        Some(Self {
            since: time()?,
            failing: time()?,
            last: time()?,
            why: parts.next()?.to_owned(),
        })
    }

    fn stuck(&self) -> bool {
        self.why.starts_with(STUCK)
    }
}

/// Whether the job in DIR has saved a checkpoint since THEN.
fn saved_since(dir: &Path, then: u64) -> bool {
    let then = UNIX_EPOCH + Duration::from_millis(then);
    rollback::kept(&dir.join("compute/jobs/task"))
        .iter()
        .any(|checkpoint| checkpoint.taken > Some(then))
}

/// Record WHY at NOW, as the first of a run if it is a NEW one.
fn note(dir: &Path, why: &str, now: u64, new: bool) -> io::Result<()> {
    let (since, failing) = match Record::read(dir).filter(|_| !new) {
        None => (now, now),
        Some(record) if record.stuck() != why.starts_with(STUCK) => (now, now),
        Some(record) => {
            let passed =
                |since: u64, time: Duration| now.saturating_sub(since) >= time.as_millis() as u64;
            let worked = saved_since(dir, record.last);
            let failing = if worked { now } else { record.failing };
            if (worked && passed(record.last, CALM)) || passed(failing, LASTING) {
                (failing, failing)
            } else {
                (record.since, failing)
            }
        }
    };
    let record = format!("{since} {failing} {now} {}", brief(why));
    queue::publish(dir, FAULT, record.as_bytes())
}

/// Note in the job's directory DIR what went wrong with a checkpoint. Only
/// the drain does so.
pub fn record(dir: &Path, why: &str) {
    // The log has it in any case, and the next fault tries again.
    if let Err(error) = record_at(dir, why, SystemTime::now(), false) {
        eprintln!("compute: cannot record a checkpoint error: {error}");
    }
}

/// The same once the job in DIR has kept failing to start again, with ERROR
/// AT a time. NEW says that it has run since the last one.
pub fn record_stuck(dir: &Path, error: &str, at: SystemTime, new: bool) -> io::Result<()> {
    record_at(dir, &format!("{STUCK}{error}"), at, new)
}

fn record_at(dir: &Path, why: &str, at: SystemTime, new: bool) -> io::Result<()> {
    let at = at.duration_since(UNIX_EPOCH);
    note(dir, why, at.map_or(0, |at| at.as_millis() as u64), new)
}

/// Leave a fault for the drain of this unit, from a process that cannot
/// record it.
pub fn leave(why: &str) {
    if let Some(runtime) = shutdown::runtime()
        && let Err(error) = queue::publish(&runtime, FAULT, brief(why).as_bytes())
    {
        eprintln!("compute: cannot report a checkpoint error: {error}");
    }
}

/// Leave a fault as the unit stops, and give its drain a moment to collect
/// it. The unit's runtime directory does not outlast it.
pub fn leave_at_stop(runtime: &Path, why: &str) {
    leave(why);
    let left = Instant::now();
    while uncollected(runtime) && left.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Whether the drain has yet to record what is left in RUNTIME.
fn uncollected(runtime: &Path) -> bool {
    // In the order in which it moves.
    [FAULT, TAKEN]
        .iter()
        .any(|name| runtime.join(name).symlink_metadata().is_ok())
}

/// Record what another process of this unit left about the job in DIR.
pub fn collect(dir: &Path) {
    if let Some(runtime) = shutdown::runtime() {
        collect_from(&runtime, dir);
    }
}

fn collect_from(runtime: &Path, dir: &Path) {
    // Take it away before reading it, or removing it could remove a newer one
    // that nobody has read.
    let path = runtime.join(TAKEN);
    if fs::rename(runtime.join(FAULT), &path).is_err() {
        return;
    }
    // The job can write here too, so bound what the drain reads.
    let mut why = Vec::new();
    let read = queue::open_job_file(&path, OpenOptions::new().read(true))
        .and_then(|file| file.take(4096).read_to_end(&mut why));
    if read.is_ok_and(|bytes| bytes > 0) {
        record(dir, &String::from_utf8_lossy(&why));
    }
    // Only now, since a stop may end this process once it is gone.
    let _ = fs::remove_file(&path);
}

/// The line that tells a scheduler of the last fault of the job in DIR, if
/// it ASKED for that.
pub fn report(dir: &Path, asked: &[String]) -> Option<String> {
    let asked = |what: &str| asked.iter().any(|word| word == what);
    if !asked(ASK) {
        return None;
    }
    let Record {
        since,
        failing,
        last,
        why,
    } = Record::read(dir)?;
    if asked(ASK_FAILING) && !saved_since(dir, last) {
        let lasted = last.saturating_sub(failing);
        return Some(format!("failing {since} {lasted} {why}"));
    }
    Some(format!("fault {since} {why}"))
}

/// Part a worker's REPLY from the fault on its last line, if there is one.
pub fn split(reply: &[u8]) -> (&[u8], Option<Fault>) {
    let line = reply.trim_ascii_end();
    let start = line.iter().rposition(|&b| b == b'\n').map_or(0, |n| n + 1);
    let fault = || {
        let line = std::str::from_utf8(&line[start..]).ok()?;
        let (word, line) = line.split_once(' ')?;
        let (since, why) = line.split_once(' ')?;
        let (failing, why) = match word {
            "fault" => (None, why),
            "failing" => {
                let (lasted, why) = why.split_once(' ')?;
                (Some(lasted.parse().ok()?), why)
            }
            _ => return None,
        };
        Some(Fault {
            since: since.parse().ok()?,
            why: brief(why),
            failing,
        })
    };
    match fault() {
        Some(fault) => (&reply[..start], Some(fault)),
        None => (reply, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("compute-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A job whose checkpoints fail or work at given hours.
    struct Job(PathBuf);

    impl Job {
        /// Fail a checkpoint, and return the hour that its run began.
        fn fails(&self, hour: f64) -> f64 {
            note(&self.0, "disk full", (hour * 3.6e6) as u64, false).unwrap();
            Record::read(&self.0).unwrap().since as f64 / 3.6e6
        }

        fn works(&self, hour: f64) {
            let images = self.0.join("compute/jobs/task/generation-1");
            fs::create_dir_all(&images).unwrap();
            let image = fs::File::create(images.join("job.dmtcp")).unwrap();
            let at = UNIX_EPOCH + Duration::from_secs_f64(hour * 3600.);
            image.set_modified(at).unwrap();
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn faults_form_a_run_until_checkpoints_have_worked_for_a_while() {
        let job = Job(scratch("faults"));
        let report = |asked: &[&str]| {
            let asked: Vec<_> = asked.iter().map(|word| (*word).to_owned()).collect();
            report(&job.0, &asked)
        };
        assert_eq!(report(&[ASK]), None);
        assert_eq!(job.fails(1.), 1.);
        // Older schedulers know neither word, or only the first.
        assert_eq!(report(&[]), None);
        assert_eq!(report(&[ASK]).unwrap(), "fault 3600000 disk full");
        let failing = || report(&[ASK, ASK_FAILING]).unwrap();
        assert_eq!(failing(), "failing 3600000 0 disk full");
        // However long they go on, without a checkpoint they are one run.
        assert_eq!(job.fails(2.), 1.);
        assert_eq!(failing(), "failing 3600000 3600000 disk full");
        assert_eq!(job.fails(50.), 1.);
        // Nor does it end if they fail every other time.
        for hour in [51., 53., 55., 57.] {
            job.works(hour);
            assert_eq!(failing(), "fault 3600000 disk full");
            assert_eq!(job.fails(hour + 1.), 1.);
        }
        for hour in 59..64 {
            job.works(hour.into());
        }
        assert_eq!(job.fails(64.), 64.);
    }

    #[test]
    fn a_passing_fault_does_not_hide_checkpoints_that_fail_for_good() {
        let job = Job(scratch("faults-lasting"));
        assert_eq!(job.fails(1.), 1.);
        for hour in 2..=6 {
            job.works(hour.into());
        }
        // This could be another one that passes.
        assert_eq!(job.fails(6.5), 1.);
        assert_eq!(job.fails(7.5), 1.);
        assert_eq!(job.fails(8.5), 1.);
        assert_eq!(job.fails(9.5), 6.5);
        // Once is enough.
        assert_eq!(job.fails(10.5), 6.5);
        assert_eq!(job.fails(50.), 6.5);
    }

    #[test]
    fn a_job_that_cannot_run_is_no_checkpoint_that_fails() {
        let job = Job(scratch("faults-stuck"));
        let stuck = |hour: f64, new| {
            let at = (hour * 3.6e6) as u64;
            note(&job.0, &format!("{STUCK}no memory"), at, new).unwrap();
            Record::read(&job.0).unwrap().since as f64 / 3.6e6
        };
        assert_eq!(job.fails(1.), 1.);
        // Even if nothing counted the attempts before.
        assert_eq!(stuck(1.5, false), 1.5);
        assert_eq!(stuck(1.75, false), 1.5);
        assert_eq!(stuck(50., false), 1.5);
        // It ran for a while, without a checkpoint.
        assert_eq!(stuck(51., true), 51.);
        assert_eq!(stuck(60., false), 51.);
        // It runs, but its checkpoints still fail.
        assert_eq!(job.fails(60.5), 60.5);
        assert_eq!(job.fails(61.), 60.5);
        assert_eq!(stuck(61.5, true), 61.5);
    }

    #[test]
    fn the_drain_collects_what_others_leave_once() {
        let runtime = scratch("faults-runtime");
        let dir = scratch("faults-collected");
        collect_from(&runtime, &dir);
        assert!(Record::read(&dir).is_none());
        let why = format!("cannot\nsave \x1b[2J{}no room", "x".repeat(3000));
        fs::write(runtime.join(FAULT), why).unwrap();
        collect_from(&runtime, &dir);
        assert!(!runtime.join(FAULT).exists());
        let why = Record::read(&dir).unwrap().why;
        assert!(why.starts_with("cannot save [2Jxxx"), "{why}");
        assert!(why.ends_with("xxxno room"), "{why}");
        assert!(why.chars().count() <= LONGEST);
        // The job can plant a link in its place.
        fs::remove_file(dir.join(FAULT)).unwrap();
        fs::write(dir.join("secret"), "secret").unwrap();
        std::os::unix::fs::symlink(dir.join("secret"), runtime.join(FAULT)).unwrap();
        collect_from(&runtime, &dir);
        assert!(Record::read(&dir).is_none());
        assert!(runtime.join(FAULT).symlink_metadata().is_err());
        fs::remove_dir_all(runtime).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_fault_is_on_record_once_it_is_collected() {
        let runtime = scratch("faults-stopping");
        let dir = scratch("faults-stopped");
        std::thread::scope(|scope| {
            let stop = scope.spawn(|| {
                for n in 0..100 {
                    // The second follows the first at once, as ExecStop's does
                    // that of a failed dump.
                    for why in ["the dump failed".to_owned(), format!("stop {n}")] {
                        queue::publish(&runtime, FAULT, why.as_bytes()).unwrap();
                    }
                    while uncollected(&runtime) {
                        std::hint::spin_loop();
                    }
                    assert_eq!(Record::read(&dir).unwrap().why, format!("stop {n}"));
                }
            });
            while !stop.is_finished() {
                collect_from(&runtime, &dir);
            }
        });
        fs::remove_dir_all(runtime).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_the_last_line_of_a_reply_can_be_a_fault() {
        let reply = b"pending running: 3 of 9\nfault 12 no space left\n";
        let (rest, fault) = split(reply);
        assert_eq!(rest, b"pending running: 3 of 9\n");
        let mut expected = Fault {
            since: 12,
            why: "no space left".to_owned(),
            failing: None,
        };
        assert_eq!(fault.as_ref(), Some(&expected));
        let (rest, fault) = split(b"pending paused\nfailing 12 34 no space left\n");
        assert_eq!(rest, b"pending paused\n");
        expected.failing = Some(34);
        assert_eq!(fault, Some(expected));
        // As from a worker that knows of no faults, or a job that has none.
        for reply in [
            &b"done\n"[..],
            b"absent\n",
            b"pending running: fault 12 x\n",
            b"pending queued\nfault x y\n",
            b"pending queued\nfailing 12 y\n",
            b"",
        ] {
            assert_eq!(split(reply), (reply, None));
        }
    }
}
