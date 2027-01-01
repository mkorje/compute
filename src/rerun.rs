//! Run a job's command again after an interruption, for a job without
//! checkpoints whose submitter said that it goes on from its own files.
use crate::queue::{self, publish};
use std::{
    env, fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

/// Marks a job in its directory as one that runs again, and counts its
/// interruptions there. A worker keeps this apart from the job's command,
/// since a drain from before this reads the commands of all queued jobs, and
/// would not know the field.
pub const RERUN: &str = "rerun";
/// In a job's directory: the worker's service stopped as planned while the
/// job ran.
const PLANNED: &str = "stop_planned";
/// In a job's directory: it was suspended in memory.
const SUSPENDED: &str = "suspended";
/// In the directory of any job: the cgroup of its last attempt. Its processes
/// can outlive their drain by the time they take to save their work, and a
/// drain in another slot must not start the job again beside them.
const GROUP: &str = "group";
/// In a job's directory: it waits for those processes to end.
pub const LINGERS: &str = "lingers";
/// How many interruptions in a row end a job that soon meets them.
const LIMIT: u64 = 3;
/// How long a job has to run for an interruption not to count, in
/// milliseconds.
const SOON: u64 = 3_600_000;

/// How the attempts of a job went so far.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Record {
    /// How often it ran again after an interruption.
    pub reruns: u64,
    /// The interruptions in a row that nobody planned and that came soon
    /// after the job started.
    early: u64,
    /// The job's running time before the current attempt, in milliseconds.
    before: u64,
}

impl Record {
    pub fn read(dir: &Path) -> Self {
        let text = crate::jobs::read(dir, RERUN);
        let mut numbers = text.split_whitespace().map(|n| n.parse().unwrap_or(0));
        let mut next = || numbers.next().unwrap_or(0);
        Self {
            reruns: next(),
            early: next(),
            before: next(),
        }
    }

    pub fn encode(&self) -> String {
        format!("{} {} {}", self.reruns, self.early, self.before)
    }

    /// The record for the next attempt of a job that has run for RUNTIME by
    /// now. Its last one was INTERRUPTED, EXCUSED if that cannot be the job's
    /// fault, unless it ended by itself or there was none.
    fn after(self, runtime: u64, interrupted: bool, excused: bool) -> Self {
        let early = interrupted && !excused && runtime.saturating_sub(self.before) < SOON;
        Self {
            reruns: self.reruns + u64::from(interrupted),
            early: if early { self.early + 1 } else { 0 },
            before: runtime,
        }
    }

    /// The record for the next attempt of the job in DIR.
    pub fn next(dir: &Path) -> Self {
        let runtime = crate::jobs::read(dir, "runtime_ms").parse().unwrap_or(0);
        let interrupted = dir.join("started").exists();
        let excused = [PLANNED, SUSPENDED].iter().any(|e| dir.join(e).exists());
        Self::read(dir).after(runtime, interrupted, excused)
    }

    /// Why the job should not run again, if it should not.
    pub fn verdict(&self) -> Option<String> {
        (self.early >= LIMIT).then(|| format!("{LIMIT} times in a row in its first hour"))
    }

    /// Begin the attempt that this record is for, of the job in DIR. If this
    /// fails, the next record is the same as this.
    pub fn begin(&self, dir: &Path) -> io::Result<()> {
        // What the last attempt left behind says nothing about this one.
        for name in [
            "exit",
            "signal",
            "oom",
            queue::GPU_PARKED,
            queue::GPU_HELD,
            queue::GPU_WAIT,
        ] {
            let _ = fs::remove_file(dir.join(name));
        }
        // Tell ExecStop which job this service runs. Without that, a planned
        // stop only counts as any other.
        if let (Some(runtime), Some(id)) = (crate::shutdown::runtime(), dir.file_name())
            && let Err(err) = publish(&runtime, RERUN, id.as_encoded_bytes())
        {
            eprintln!("compute: cannot note which job runs: {err}");
        }
        let again = self.reruns > Self::read(dir).reruns;
        publish(dir, RERUN, self.encode().as_bytes())?;
        for name in [PLANNED, SUSPENDED] {
            let _ = fs::remove_file(dir.join(name));
        }
        // They would excuse a job that now takes the machine down at once.
        let _ = fs::File::open(dir).and_then(|dir| dir.sync_all());
        if again {
            queue::note(dir, "interrupted, so the command runs again");
        }
        Ok(())
    }
}

/// Note that the job in DIR stands still from now on, or not. If its worker
/// goes down meanwhile, as when a battery runs out, that is no fault of the
/// job.
pub fn suspended(dir: &Path, suspended: bool) {
    if suspended && dir.join(RERUN).exists() {
        let _ = publish(dir, SUSPENDED, b"");
    } else if fs::remove_file(dir.join(SUSPENDED)).is_ok() {
        let _ = fs::File::open(dir).and_then(|dir| dir.sync_all());
    }
}

/// What tells the cgroup GROUP from later ones in its place.
fn identity(group: &Path) -> Option<String> {
    let boot = crate::reboot::boot_id()?;
    let number = group.metadata().ok()?.ino();
    Some(format!("{boot} {number} {}", group.display()))
}

/// Note that the processes of the job in DIR start in the cgroup GROUP, if its
/// worker has one for them.
pub fn enter(dir: &Path, group: Option<&Path>) -> io::Result<()> {
    // The last ones may have ended only after the job was said to wait.
    queue::remove_if_exists(&dir.join(LINGERS))?;
    let group = group.and_then(identity).unwrap_or_default();
    publish(dir, GROUP, group.as_bytes())
}

/// Say whether the job in DIR, which no drain runs, waits for the processes of
/// its last attempt. systemd kills those within minutes, but one that hangs in
/// the kernel stays until the machine reboots, and the job with it.
pub fn follow(dir: &Path) {
    let said = dir.join(LINGERS);
    if !alive(dir) {
        let _ = queue::remove_if_exists(&said);
    } else if !said.exists() && publish(dir, LINGERS, b"").is_ok() {
        queue::note(dir, "waiting for the processes of the last attempt to end");
    }
}

/// Whether processes of the last attempt of the job in DIR, which no drain
/// runs, are still there. Nobody can tell on a worker without cgroups.
pub fn alive(dir: &Path) -> bool {
    let last = crate::jobs::read(dir, GROUP);
    let Some(group) = last.splitn(3, ' ').nth(2).map(Path::new) else {
        return false;
    };
    identity(group).as_ref() == Some(&last)
        && fs::read_to_string(group.join("cgroup.events"))
            .is_ok_and(|events| events.lines().any(|line| line == "populated 1"))
}

/// The service's job has ended, so a stop interrupts it no more.
pub fn ended() {
    if let Some(runtime) = crate::shutdown::runtime() {
        let _ = fs::remove_file(runtime.join(RERUN));
    }
}

/// The job of the service with this RUNTIME directory, if it runs again. The
/// job itself can write there, so take no more than an ID from it.
fn running(root: &Path, runtime: &Path) -> Option<PathBuf> {
    let record = queue::read_job_text(&runtime.join(RERUN)).ok()?;
    let id = record.as_str();
    if !queue::is_id(id) {
        return None;
    }
    let dir = root.join(id);
    let pending = root.join("pending").join(id);
    (pending.exists() && dir.join(RERUN).exists()).then_some(dir)
}

/// ExecStop: note that the interruption to come is no fault of the job.
/// systemd also runs this after the service has crashed, but then names no
/// main process.
pub fn stopping(runtime: &Path) -> io::Result<()> {
    if env::var_os("MAINPID").is_none() {
        return Ok(());
    }
    match running(&queue::root(), runtime) {
        Some(dir) => publish(&dir, PLANNED, b""),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_early_interruptions_that_nobody_planned_add_up() {
        let start = Record::default().after(0, false, false);
        assert_eq!(start, Record::default());
        let once = start.after(5_000, true, false);
        let twice = once.after(9_000, true, false);
        assert_eq!((twice.reruns, twice.early), (2, 2));
        assert_eq!(twice.verdict(), None);
        assert!(twice.after(12_000, true, false).verdict().is_some());
        // One that is excused, an hour of work or a try that failed by itself
        // starts the count again.
        for other in [
            twice.after(12_000, true, true),
            twice.after(9_000 + SOON, true, false),
            twice.after(12_000, false, false),
        ] {
            assert_eq!((other.early, other.verdict()), (0, None));
        }
        // Only the time since the last start counts.
        let long = once.after(SOON * 5, true, false);
        assert_eq!(long.after(SOON * 5 + 1, true, false).early, 1);
        assert_eq!(long.after(SOON * 5 + 1, false, false).reruns, 2);
    }

    #[test]
    fn a_record_survives_its_file() {
        let dir = env::temp_dir().join(format!("compute-rerun-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(Record::read(&dir), Record::default());
        let record = Record {
            reruns: 4,
            early: 1,
            before: 7_000,
        };
        publish(&dir, RERUN, record.encode().as_bytes()).unwrap();
        assert_eq!(Record::read(&dir), record);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_job_lives_as_long_as_its_own_cgroup_holds_processes() {
        let root = env::temp_dir().join(format!("compute-group-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (dir, group) = (root.join("job"), root.join("workload"));
        fs::create_dir_all(&dir).unwrap();
        let events = |populated: &str| {
            fs::create_dir_all(&group).unwrap();
            let events = format!("populated {populated}\nfrozen 0\n");
            fs::write(group.join("cgroup.events"), events).unwrap();
        };
        events("1");
        assert!(!alive(&dir));
        enter(&dir, Some(&group)).unwrap();
        assert!(alive(&dir));
        follow(&dir);
        assert!(dir.join(LINGERS).exists());
        events("0");
        assert!(!alive(&dir));
        // The next attempt can begin before anyone follows up on that.
        enter(&dir, Some(&group)).unwrap();
        assert!(!dir.join(LINGERS).exists());
        // Another job runs in its place, or this was before a reboot.
        events("1");
        let earlier = crate::jobs::read(&dir, GROUP);
        let (boot, rest) = earlier.split_once(' ').unwrap();
        let (number, path) = rest.split_once(' ').unwrap();
        for other in [format!("{boot} 1{number} {path}"), format!("x {rest}")] {
            fs::write(dir.join(GROUP), other).unwrap();
            assert!(!alive(&dir));
        }
        // It is gone, or the worker never had one.
        enter(&dir, Some(&group)).unwrap();
        fs::remove_dir_all(&group).unwrap();
        assert!(!alive(&dir));
        enter(&dir, None).unwrap();
        assert!(!alive(&dir));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_job_cannot_point_its_service_at_anything_but_a_job_that_runs_again() {
        let root = env::temp_dir().join(format!("compute-stopping-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let runtime = root.join("runtime");
        let id = "q-00000000000000000042";
        let job = root.join(id);
        for dir in [&runtime, &job, &root.join("pending")] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(root.join("pending").join(id), "").unwrap();
        let named = |name: &str| {
            fs::write(runtime.join(RERUN), name).unwrap();
            running(&root, &runtime)
        };
        assert_eq!(running(&root, &runtime), None);
        assert_eq!(named(id), None);
        fs::write(job.join(RERUN), "").unwrap();
        assert_eq!(named(id), Some(job.clone()));
        for other in ["", "..", "runtime", "/", "q-00000000000000000043"] {
            assert_eq!(named(other), None);
        }
        // It could also plant a link to someone's file.
        fs::write(root.join("elsewhere"), id).unwrap();
        fs::remove_file(runtime.join(RERUN)).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere"), runtime.join(RERUN)).unwrap();
        assert_eq!(running(&root, &runtime), None);
        fs::remove_dir_all(&root).unwrap();
    }
}
