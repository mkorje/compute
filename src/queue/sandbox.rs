//! The sandbox that a job, its engine and its supervisor run in.
use std::env;
use std::fs;
use std::io;
use std::path::Path;

use super::PROGRESS;

/// Whose writes a job's Landlock ruleset confines.
#[derive(Clone, Copy, PartialEq)]
pub enum Confined {
    /// A job without checkpoints.
    Plain,
    /// A checkpointed job's own processes, with the engine that saves and
    /// restores them, and a DMTCP job's supervisor once it starts them.
    Checkpointed,
    /// The supervisor of a checkpointed job, which manages its directory.
    Supervisor,
}

/// Confine writes to the job's own trees, its unit's runtime directory,
/// temporary files and devices. The queue, its markers, other jobs, the
/// job's own records and cgroup limits, and other processes' /proc entries
/// stay out of reach. Only a checkpointed job's supervisor, which is
/// compute's own code, may write the rest of the job's directory, and a
/// DMTCP job's supervisor only until it starts the job.
/// The Landlock ruleset for the job in DIR.
pub fn confine(dir: &Path, who: Confined) -> io::Result<crate::landlock::Sandbox> {
    let runtime = crate::shutdown::runtime();
    let work = dir.join("work");
    let home = dir.join("home");
    let report = dir.join(PROGRESS);
    let state = dir.join("compute");
    let log = dir.join("log");
    let mut writable = vec![Path::new("/dev")];
    match who {
        Confined::Supervisor => writable.push(dir),
        Confined::Plain => writable.extend([&*work, &home, &report]),
        // The engine keeps its images in its state, and a restore reopens
        // the job's log by name.
        Confined::Checkpointed => writable.extend([&*work, &home, &report, &state, &log]),
    }
    // Landlock follows symlinks, so never grant what one of these leads to.
    if let Some(link) = writable.iter().find(|path| path.is_symlink()) {
        return Err(io::Error::other(format!("{} is a symlink", link.display())));
    }
    let queue = dir.parent().unwrap().canonicalize()?;
    for tmp in [Path::new("/tmp"), Path::new("/var/tmp")] {
        if !queue.starts_with(tmp) {
            writable.push(tmp);
        }
    }
    writable.extend(runtime.as_deref());
    let extra = env::var_os("COMPUTE_READABLE").unwrap_or_default();
    let mut paths: Vec<_> = env::split_paths(&extra)
        .filter(|p| p.is_absolute())
        .collect();
    paths.push(env::current_exe()?);
    paths.push(dir.join("environment.bash"));
    // libcuda names its threads through /proc/self/task, and the driver's
    // checkpoint API finds a process's CUDA state by those names. Where
    // /proc hides processes the job cannot trace, as on the worker service,
    // the job's Landlock domain hides every process outside the job, and
    // root owns the system's own settings. Elsewhere a job could change
    // the settings of every process of the queue's user, so /proc stays
    // read-only.
    let (updatable, proc): (&[&Path], _) = if proc_hides_others() {
        (&[Path::new("/proc")], None)
    } else {
        (&[], Some("/proc"))
    };
    let mut readable: Vec<_> = [
        "/nix/store",
        "/nix/var/nix/profiles",
        "/bin",
        "/usr",
        "/lib",
        "/lib64",
        "/etc",
        "/sys",
        "/run/current-system",
        "/run/opengl-driver",
        "/run/systemd/resolve",
        "/run/compute-quota",
        "/run/compute-pressure",
        "/var/empty",
    ]
    .map(Path::new)
    .to_vec();
    readable.extend(proc.map(Path::new));
    readable.extend(paths.iter().map(|p| p.as_path()));
    for path in writable.iter().chain(updatable).chain(&readable) {
        if let Ok(path) = path.canonicalize()
            && queue.starts_with(path)
        {
            return Err(io::Error::other("sandbox path exposes the queue"));
        }
    }
    crate::landlock::Sandbox::new(&writable, updatable, &readable)
}

/// Whether /proc hides the processes that this one cannot trace, as under
/// ProtectProc=invisible.
fn proc_hides_others() -> bool {
    fs::read_to_string("/proc/self/mountinfo").is_ok_and(|mounts| hides_others(&mounts))
}

fn hides_others(mounts: &str) -> bool {
    // The last mount on /proc is the visible one. Its superblock options
    // follow the filesystem type and source.
    mounts
        .lines()
        .rfind(|line| line.split(' ').nth(4) == Some("/proc"))
        .and_then(|line| line.split_once(" - "))
        .is_some_and(|(_, rest)| {
            let mut fields = rest.split(' ');
            fields.next() == Some("proc")
                && fields.nth(1).is_some_and(|options| {
                    options.split(',').any(|option| {
                        matches!(
                            option.strip_prefix("hidepid="),
                            Some("noaccess" | "invisible" | "ptraceable" | "1" | "2" | "4")
                        )
                    })
                })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_never_gets_what_a_link_in_place_of_its_trees_names() {
        let queue = env::temp_dir().join(format!("compute-confine-{}", std::process::id()));
        let _ = fs::remove_dir_all(&queue);
        let (dir, other) = (queue.join("job"), queue.join("other"));
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir(&other).unwrap();
        let refused = |name: &str, who| {
            std::os::unix::fs::symlink(&other, dir.join(name)).unwrap();
            let sandbox = confine(&dir, who);
            fs::remove_file(dir.join(name)).unwrap();
            sandbox.is_err_and(|err| err.to_string().ends_with(&format!("{name} is a symlink")))
        };
        let plain = ["work", "home", PROGRESS].map(|name| refused(name, Confined::Plain));
        let checkpointed = ["work", "home", PROGRESS, "compute", "log"]
            .map(|name| refused(name, Confined::Checkpointed));
        fs::remove_dir_all(&queue).unwrap();
        assert_eq!(plain, [true; 3]);
        assert_eq!(checkpointed, [true; 5]);
    }

    #[test]
    fn proc_writes_need_a_proc_that_hides_other_processes() {
        let mount = |options: &str| {
            format!(
                "1 2 0:5 / /sys rw - sysfs sysfs rw\n40 74 0:44 / /proc rw,nosuid shared:18 - proc proc {options}\n"
            )
        };
        assert!(hides_others(&mount("rw,hidepid=invisible")));
        assert!(hides_others(&mount("rw,hidepid=2")));
        assert!(!hides_others(&mount("rw")));
        assert!(!hides_others(&mount("rw,hidepid=off")));
        // Only the last mount on /proc is visible.
        let covered = mount("rw,hidepid=invisible") + "50 40 0:60 / /proc rw - proc proc rw\n";
        assert!(!hides_others(&covered));
    }
}
