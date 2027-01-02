//! Going back to a checkpoint that the user chose.
//!
//! The worker keeps the newest checkpoint and the one before it. `compute
//! restore` records the number of the one to restore in the job's
//! directory. The drain checks that checkpoint while the job runs on, then
//! stops the job without a new checkpoint, which would displace the older
//! one, and hands the request to the next attempt. The supervisor makes
//! that checkpoint the job's last one before it restores the job as usual,
//! so a crash at any point only repeats or drops the request.
//!
//! Checkpoints newer than the chosen one are set aside, not removed, until
//! the job takes its next. The user can therefore return to them, and a
//! restore falls back to them if the chosen one turns out unusable.
//!
//! A checkpoint's number is the engine's own where it can be. The engine
//! counts on from the checkpoint it restored, though, so a job that went
//! back would use numbers again. compute therefore records the highest
//! number given, and gives the next one if the engine's is taken.
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{criu, queue, snapshot};

/// In a job's directory, the checkpoint to go back to.
const REQUEST: &str = "restore";
/// The request that the drain has taken over for the job's next attempt.
const TAKEN: &str = "restore_from";
/// Published after `started` by a drain that heeds requests. One from before
/// can still run a job after an upgrade.
const HEEDED: &str = "heeds_restore";
/// Names a checkpoint that the job went back past, by its number.
const ASIDE: &str = "aside-";
/// Within a checkpoint whose directory does not name its number.
pub const NUMBER: &str = "number";
/// The highest number that the job's checkpoints have had.
const HIGHEST: &str = "highest";

/// A complete checkpoint of a job.
pub struct Checkpoint {
    pub number: u64,
    dir: PathBuf,
    pub taken: Option<SystemTime>,
    /// The size of its images, with the files that DMTCP saved with them.
    pub bytes: u64,
    /// Whether it holds the job's files.
    pub files: bool,
    /// Whether the job went back past it.
    pub aside: bool,
}

impl Checkpoint {
    fn read(number: u64, dir: &Path, aside: bool) -> io::Result<Self> {
        let (mut taken, mut images) = (None, Vec::new());
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "dmtcp" && e != "img") {
                continue;
            }
            let metadata = entry.metadata()?;
            if metadata.is_file() {
                taken = taken.max(metadata.modified().ok());
                images.push(path);
            }
        }
        let files = dir.join("work").symlink_metadata();
        Ok(Self {
            number,
            dir: dir.to_owned(),
            taken,
            bytes: crate::snapshot::bytes(dir, &images),
            files: files.is_ok_and(|m| m.is_dir()),
            aside,
        })
    }

    /// Where it is.
    pub fn path(&self) -> &Path {
        &self.dir
    }

    fn request(&self) -> Request {
        let taken = self
            .taken
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |t| t.as_nanos());
        Request {
            number: self.number,
            taken,
        }
    }

    pub fn json(&self) -> String {
        let taken = self
            .taken
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or("null".into(), |t| t.as_secs().to_string());
        format!(
            r#"{{"number":{},"taken_at":{taken},"bytes":{},"files":{},"aside":{}}}"#,
            self.number, self.bytes, self.files, self.aside
        )
    }
}

/// A checkpoint that the user chose. The time tells it from a later one,
/// should the job have replaced it or started over meanwhile.
#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    pub number: u64,
    taken: u128,
}

impl Request {
    fn read(dir: &Path, name: &str) -> Option<Self> {
        Self::parse(&crate::jobs::read(dir, name))
    }

    fn parse(text: &str) -> Option<Self> {
        let (number, taken) = text.split_once(' ')?;
        Some(Self {
            number: number.parse().ok()?,
            taken: taken.parse().ok()?,
        })
    }

    /// The checkpoint in TASK that this chose, if it is still kept.
    pub fn find(&self, task: &Path) -> Option<Checkpoint> {
        kept(task).into_iter().find(|c| c.request() == *self)
    }
}

/// Where the checkpoints that the job in TASK could be restored from are, by
/// number, not counting those it went back past.
fn live(task: &Path) -> io::Result<Vec<(u64, PathBuf)>> {
    if task.join("criu").exists() {
        criu::kept(task)
    } else {
        snapshot::kept(task)
    }
}

/// The checkpoints kept for the job whose engine keeps its state in TASK,
/// oldest first.
pub fn kept(task: &Path) -> Vec<Checkpoint> {
    list(task, |_| false).unwrap_or_default()
}

/// The same, or an error that is not about the checkpoints if it MATTERS.
fn list(task: &Path, matters: fn(&io::Error) -> bool) -> io::Result<Vec<Checkpoint>> {
    fn unless<T>(matters: fn(&io::Error) -> bool, result: io::Result<T>) -> io::Result<Option<T>> {
        match result {
            Err(error) if matters(&error) => Err(error),
            // The job's supervisor may replace any of them meanwhile.
            result => Ok(result.ok()),
        }
    }
    let mut kept = Vec::new();
    for (number, dir) in unless(matters, live(task))?.unwrap_or_default() {
        kept.extend(unless(matters, Checkpoint::read(number, &dir, false))?);
    }
    // One that was superseded can go at any moment.
    let newest = kept.iter().map(|c| c.number).max();
    let aside = unless(matters, aside(task))?.unwrap_or_default();
    for (number, dir) in aside.into_iter().filter(|(n, _)| newest <= Some(*n)) {
        if kept.iter().all(|c| c.number != number) {
            kept.extend(unless(matters, Checkpoint::read(number, &dir, true))?);
        }
    }
    kept.sort_by_key(|c| c.number);
    Ok(kept)
}

/// The checkpoints in TASK that the job went back past, oldest first. The
/// job can write there, so only real directories count.
pub fn aside(task: &Path) -> io::Result<Vec<(u64, PathBuf)>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(task)? {
        let entry = entry?;
        let number = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix(ASIDE))
            .and_then(|number| number.parse().ok());
        if let Some(number) = number
            && entry.file_type()?.is_dir()
        {
            found.push((number, entry.path()));
        }
    }
    found.sort();
    Ok(found)
}

/// Where checkpoint NUMBER of the job in TASK waits, if it was set aside.
pub fn find_aside(task: &Path, number: u64) -> io::Result<Option<PathBuf>> {
    Ok(aside(task)?
        .into_iter()
        .find_map(|(n, path)| (n == number).then_some(path)))
}

/// Set checkpoint NUMBER, in PATH, aside.
pub fn set_aside(task: &Path, number: u64, path: &Path) -> io::Result<()> {
    let target = task.join(format!("{ASIDE}{number}"));
    if target.symlink_metadata().is_ok() {
        snapshot::discard(task, &target)?;
    }
    fs::rename(path, target)?;
    if let Some(parent) = path.parent().filter(|parent| *parent != task) {
        File::open(parent)?.sync_all()?;
    }
    File::open(task)?.sync_all()
}

/// Remove what was set aside, once the job has a newer checkpoint.
pub fn forget_aside(task: &Path) -> io::Result<()> {
    for (_, path) in aside(task)? {
        snapshot::discard(task, &path)?;
    }
    Ok(())
}

/// The number that NAME in DIR holds, if any. A shortage must not pass for
/// none, which would change what the checkpoints are called.
pub fn number(dir: &Path, name: &str) -> io::Result<Option<u64>> {
    match queue::read_job_text(&dir.join(name)) {
        Err(error) if snapshot::shortage(&error) => Err(error),
        text => Ok(text.ok().and_then(|text| text.trim().parse().ok())),
    }
}

/// The number that the checkpoint in PATH records, or else the one that it
/// will get, given that the engine calls it NATURAL.
pub fn number_of(task: &Path, path: &Path, natural: u64) -> io::Result<u64> {
    // `record` may be at work, and changes what comes next last.
    let next = next(task, natural)?;
    Ok(number(path, NUMBER)?.unwrap_or(next))
}

/// The number for the next checkpoint in TASK, which the engine calls
/// NATURAL.
pub fn next(task: &Path, natural: u64) -> io::Result<u64> {
    let highest = number(task, HIGHEST)?;
    Ok(natural.max(highest.map_or(0, |highest| highest.saturating_add(1))))
}

/// Give the next checkpoint in TASK a number that none before it had.
pub fn assign(task: &Path, natural: u64) -> io::Result<u64> {
    let number = next(task, natural)?;
    queue::publish(task, HIGHEST, number.to_string().as_bytes())?;
    Ok(number)
}

/// Give the checkpoint in PATH, which is already complete, its number. Until
/// it has one it counts as the next, so the highest number must not change
/// first: the checkpoint would pass for the one after itself.
pub fn record(task: &Path, path: &Path, natural: u64) -> io::Result<()> {
    let number = next(task, natural)?.to_string();
    queue::publish(path, NUMBER, number.as_bytes())?;
    queue::publish(task, HIGHEST, number.as_bytes())
}

/// Before a restore, complete the records of the checkpoints in TASK, which
/// an older build or a sudden stop can have left out.
pub fn settle(task: &Path) -> io::Result<()> {
    let live = match live(task) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        live => live?,
    };
    if !task.join("criu").exists() {
        for (number, path) in &live {
            // An older hook keeps its only checkpoint in TASK itself.
            if path != task && !path.join(NUMBER).exists() {
                queue::publish(path, NUMBER, number.to_string().as_bytes())?;
            }
        }
        // The last record belongs to the last checkpoint or a later dump.
        if let Some((_, path)) = live.last()
            && path != task
            && !path.join(crate::clock::RECORD).exists()
        {
            snapshot::keep_clocks(task, path)?;
        }
    }
    // A stop can come between a new checkpoint and the removal of those that
    // it supersedes.
    let newest = live.iter().map(|(number, _)| *number).max();
    if aside(task)?.last().map(|(number, _)| *number) < newest {
        forget_aside(task)?;
    }
    let numbers = live.iter().map(|(number, _)| *number);
    let highest = numbers.chain(aside(task)?.into_iter().map(|(number, _)| number));
    if let Some(highest) = highest.max()
        && number(task, HIGHEST)?.is_none_or(|known| known < highest)
    {
        queue::publish(task, HIGHEST, highest.to_string().as_bytes())?;
    }
    Ok(())
}

fn modified(dir: &Path, name: &str) -> Option<SystemTime> {
    let metadata = dir.join(name).symlink_metadata();
    metadata.and_then(|metadata| metadata.modified()).ok()
}

/// Record that the drain, which has just marked the job in DIR started,
/// heeds requests.
pub fn heed(dir: &Path) -> io::Result<()> {
    queue::publish(dir, HEEDED, b"")
}

/// Whether the last attempt at the job in DIR ran under a drain that heeds
/// requests. A drain from before published only `started`.
fn heeded(dir: &Path) -> bool {
    modified(dir, HEEDED).is_some_and(|heeded| Some(heeded) >= modified(dir, "started"))
}

/// The checkpoint that the running job in DIR has yet to go back to. Its
/// current attempt has already taken over any other request.
pub fn pending(dir: &Path) -> Option<Request> {
    Request::read(dir, REQUEST)
}

/// Hand the request over to the job's next attempt.
pub fn hand_over(dir: &Path) -> io::Result<()> {
    fs::rename(dir.join(REQUEST), dir.join(TAKEN))?;
    File::open(dir)?.sync_all()
}

/// Take over a request made while the job in DIR was stopped, for the
/// attempt that is about to resume it. One that an older drain ignored
/// when it last resumed the job is out of date. Returns that one.
pub fn take(dir: &Path) -> io::Result<Option<u64>> {
    let Some(asked) = modified(dir, REQUEST) else {
        return Ok(None);
    };
    // A drain that heeds requests took over any that it found. Times alone
    // cannot tell, since the clock can have been set back.
    if !heeded(dir) && modified(dir, "started").is_some_and(|started| started > asked) {
        let ignored = pending(dir).map(|request| request.number);
        fs::remove_file(dir.join(REQUEST))?;
        return Ok(ignored);
    }
    hand_over(dir)?;
    Ok(None)
}

/// Drop any request, such as one for the checkpoints of an earlier attempt.
pub fn forget(dir: &Path) {
    for name in [REQUEST, TAKEN] {
        let _ = fs::remove_file(dir.join(name));
    }
}

/// Check that the images of checkpoint NUMBER in TASK are intact.
pub fn verify(task: &Path, number: u64) -> Result<(), String> {
    let checkpoint = kept(task)
        .into_iter()
        .find(|checkpoint| checkpoint.number == number)
        .ok_or("is no longer kept")?;
    let intact = if task.join("criu").exists() {
        criu::verify(&checkpoint.dir)
    } else {
        snapshot::images(&checkpoint.dir).and_then(|images| snapshot::intact(&images))
    };
    intact
        .map_err(|error| format!("cannot be checked ({error})"))?
        .map_err(|why| format!("is damaged ({why})"))
}

/// Before a restore, make the checkpoint that the user chose for the job in
/// DIR its last one. Without it, the job resumes from its newest, since
/// failing the job would lose more. An error says that the system ran short
/// of something, so that another attempt may still find it.
pub fn apply(dir: &Path, task: &Path) -> io::Result<()> {
    let request = match queue::read_job_text(&dir.join(TAKEN)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        request => request,
    };
    let gone_back = request.and_then(|request| {
        let request =
            Request::parse(&request).ok_or_else(|| io::Error::other("invalid request"))?;
        let number = request.number;
        let kept = list(task, snapshot::passing)?;
        let back = if kept.iter().all(|c| c.request() != request) {
            false
        } else if task.join("criu").exists() {
            criu::go_back(task, number)?
        } else {
            snapshot::go_back(task, number)?
        };
        if back {
            eprintln!("compute: going back to checkpoint {number}, as requested");
        } else {
            eprintln!("compute: checkpoint {number} is no longer kept");
        }
        Ok(())
    });
    if let Err(error) = gone_back {
        let why = format!("cannot go back to the chosen checkpoint: {error}");
        if snapshot::passing(&error) {
            return Err(io::Error::new(error.kind(), why));
        }
        eprintln!("compute: {why}");
    }
    let _ = fs::remove_file(dir.join(TAKEN));
    Ok(())
}

fn ago(taken: Option<SystemTime>) -> String {
    let Some(seconds) = taken.and_then(|t| t.elapsed().ok()).map(|t| t.as_secs()) else {
        return "just now".into();
    };
    let (minutes, hours, days) = (seconds / 60, seconds / 3600, seconds / 86400);
    if minutes == 0 {
        format!("{seconds}s ago")
    } else if hours == 0 {
        format!("{minutes}m ago")
    } else if days == 0 {
        format!("{hours}h {}m ago", minutes % 60)
    } else {
        format!("{days}d {}h ago", hours % 24)
    }
}

fn size(bytes: u64) -> String {
    if bytes < 1 << 30 {
        format!("{:.1} MiB", bytes as f64 / (1u64 << 20) as f64)
    } else {
        crate::resources::gib(bytes)
    }
}

/// List the checkpoints of the unfinished job in DIR, or have it go back to
/// the one numbered WANTED.
pub fn command(
    dir: &Path,
    job: &queue::Submission,
    wanted: Option<u64>,
) -> Result<(), Box<dyn std::error::Error>> {
    if job.interval == 0 {
        return Err("the job runs without checkpoints".into());
    }
    let kept = kept(&dir.join("compute/jobs/task"));
    if kept.is_empty() {
        return Err("the job has no checkpoint yet".into());
    }
    let Some(wanted) = wanted else {
        let requested = pending(dir).or_else(|| Request::read(dir, TAKEN));
        println!("{:<10}  {:<12}  SIZE", "CHECKPOINT", "TAKEN");
        for c in &kept {
            let note = if requested == Some(c.request()) {
                "  chosen for the next restore"
            } else if c.aside {
                "  the job went back past it, kept until its next checkpoint"
            } else {
                ""
            };
            println!(
                "{:<10}  {:<12}  {}{note}",
                c.number,
                ago(c.taken),
                size(c.bytes)
            );
        }
        return Ok(());
    };
    let Some(chosen) = kept.iter().find(|c| c.number == wanted) else {
        let numbers: Vec<_> = kept.iter().map(|c| c.number.to_string()).collect();
        return Err(format!(
            "no checkpoint {wanted}, the job has {}",
            numbers.join(" and ")
        )
        .into());
    };
    // Only a running job has a drain that must heed this one.
    let running = matches!(
        File::open(dir)?.try_lock(),
        Err(fs::TryLockError::WouldBlock)
    );
    if running && !heeded(dir) {
        return Err(
            "the worker still runs this job under an older version of compute. \
             Try again once its queue service has restarted"
                .into(),
        );
    }
    let paused = crate::jobs::phase(dir, job.request.gpu) == "paused";
    let request = chosen.request();
    let text = format!("{} {}", request.number, request.taken);
    queue::publish(dir, REQUEST, text.as_bytes())?;
    println!(
        "going back to checkpoint {wanted}, taken {}{}",
        ago(chosen.taken),
        if paused {
            ", once the job's pause ends"
        } else if running {
            ", if it is intact. The job's log says how it goes"
        } else {
            ", once the job resumes"
        }
    );
    if !chosen.files {
        println!("It holds no files, so the job's working directory stays as it is");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_reaches_only_the_next_attempt() {
        let dir = std::env::temp_dir().join(format!("compute-rollback-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        let taken = || Request::read(&dir, TAKEN).map(|request| request.number);
        let tick = || std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(take(&dir).unwrap(), None);
        fs::write(dir.join("started"), "").unwrap();
        assert!(!heeded(&dir));
        heed(&dir).unwrap();
        assert!(heeded(&dir));
        tick();
        fs::write(dir.join(REQUEST), "4 70").unwrap();
        assert_eq!(pending(&dir).map(|r| r.number), Some(4));
        // The attempt that takes it over must not stop for it again.
        assert_eq!(take(&dir).unwrap(), None);
        assert_eq!((pending(&dir), taken()), (None, Some(4)));
        // A later request stops that attempt, and replaces the first, though
        // the drain hands it over itself.
        fs::write(dir.join(REQUEST), "5 80").unwrap();
        hand_over(&dir).unwrap();
        assert_eq!((pending(&dir), taken()), (None, Some(5)));
        forget(&dir);
        assert_eq!(taken(), None);
        // A drain from before requests has resumed the job since.
        fs::write(dir.join(REQUEST), "4 70").unwrap();
        tick();
        fs::write(dir.join("started"), "").unwrap();
        assert!(!heeded(&dir));
        assert_eq!(take(&dir).unwrap(), Some(4));
        assert_eq!((pending(&dir), taken()), (None, None));
        // The clock was ahead when this version last started the job.
        heed(&dir).unwrap();
        for name in ["started", HEEDED] {
            let ahead = SystemTime::now() + std::time::Duration::from_secs(3600);
            let file = File::options().write(true).open(dir.join(name)).unwrap();
            file.set_modified(ahead).unwrap();
        }
        assert!(heeded(&dir));
        fs::write(dir.join(REQUEST), "4 70").unwrap();
        assert_eq!(take(&dir).unwrap(), None);
        assert_eq!((pending(&dir), taken()), (None, Some(4)));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_request_names_one_checkpoint_for_good() {
        let dir = std::env::temp_dir().join(format!("compute-chosen-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let task = dir.join("compute/jobs/task");
        let image = task.join("generation-4/ckpt_python3_1.dmtcp");
        fs::create_dir_all(image.parent().unwrap()).unwrap();
        fs::write(&image, "image").unwrap();
        let request = kept(&task)[0].request();
        let ask = || fs::write(dir.join(TAKEN), format!("4 {}", request.taken)).unwrap();
        ask();
        assert!(verify(&task, 4).is_ok() && verify(&task, 5).is_err());
        assert!(request.find(&task).is_some());
        // Another checkpoint of the same number is not the one it chose.
        let later = SystemTime::now() + std::time::Duration::from_secs(5);
        File::options()
            .write(true)
            .open(&image)
            .unwrap()
            .set_modified(later)
            .unwrap();
        assert!(request.find(&task).is_none());
        apply(&dir, &task).unwrap();
        assert!(!dir.join(TAKEN).exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn numbers_are_never_used_again() {
        let task = std::env::temp_dir().join(format!("compute-numbers-{}", std::process::id()));
        let _ = fs::remove_dir_all(&task);
        let write = |n: u32| {
            let generation = task.join(format!("generation-{n}"));
            fs::create_dir_all(&generation).unwrap();
            fs::write(generation.join("ckpt_python3_1.dmtcp"), "image").unwrap();
        };
        let numbers = || kept(&task).iter().map(|c| c.number).collect::<Vec<_>>();
        // A build from before numbers left only its generations.
        write(4);
        write(5);
        settle(&task).unwrap();
        assert_eq!(numbers(), [4, 5]);
        assert!(snapshot::go_back(&task, 4).unwrap());
        // DMTCP counts on from generation 4.
        write(5);
        // The one that it went back past is as good as gone.
        assert_eq!(numbers(), [4, 6]);
        // Both came from generation 5, and each is kept if it goes back now.
        assert!(snapshot::go_back(&task, 4).unwrap());
        assert_eq!(numbers(), [4, 5, 6]);
        assert!(snapshot::go_back(&task, 5).unwrap());
        assert_eq!(numbers(), [4, 5, 6]);
        let live: Vec<_> = live(&task).unwrap().into_iter().map(|(n, _)| n).collect();
        assert_eq!(live, [4, 5]);
        // The next restore drops what the last checkpoint superseded.
        assert!(snapshot::go_back(&task, 6).unwrap());
        settle(&task).unwrap();
        assert_eq!(assign(&task, 6).unwrap(), 7);
        assert_eq!(assign(&task, 9).unwrap(), 9);
        fs::remove_dir_all(task).unwrap();
    }

    #[test]
    fn a_new_checkpoint_has_one_number_from_the_start() {
        let task = std::env::temp_dir().join(format!("compute-record-{}", std::process::id()));
        let _ = fs::remove_dir_all(&task);
        fs::create_dir(&task).unwrap();
        // The job went back, so its engine's numbers are two behind.
        assign(&task, 2).unwrap();
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let seen = scope.spawn(|| {
                let mut seen = std::collections::BTreeSet::new();
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    for natural in 1..=50 {
                        let path = task.join(format!("generation-{natural}"));
                        if path.exists() {
                            seen.insert((natural, number_of(&task, &path, natural).unwrap()));
                        }
                    }
                }
                seen
            });
            for natural in 1..=50 {
                let path = task.join(format!("generation-{natural}"));
                fs::create_dir(&path).unwrap();
                record(&task, &path, natural).unwrap();
            }
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            for (natural, number) in seen.join().unwrap() {
                assert_eq!(number, natural + 2);
            }
        });
        fs::remove_dir_all(task).unwrap();
    }

    #[test]
    fn ages_are_short() {
        let at =
            |seconds| ago(SystemTime::now().checked_sub(std::time::Duration::from_secs(seconds)));
        assert_eq!(at(125), "2m ago");
        assert_eq!(at(2 * 3600 + 61), "2h 1m ago");
        assert_eq!(at(3 * 86400 + 7300), "3d 2h ago");
        assert_eq!(ago(None), "just now");
    }
}
