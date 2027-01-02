//! Coordinate systemd's ExecStop with the DMTCP or CRIU job in this unit.
use std::env;
use std::error::Error;
use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub fn runtime() -> Option<PathBuf> {
    env::var_os("COMPUTE_RUNTIME").map(PathBuf::from)
}

pub fn stopping() -> bool {
    runtime().is_some_and(|dir| dir.join("stopping").exists())
}

pub fn register(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let Some(runtime) = runtime() else {
        return Ok(Vec::new());
    };
    let link = runtime.join("images");
    if link.is_symlink() {
        fs::remove_file(&link)?;
    }
    symlink(dir, link)?;
    Ok(vec![PathBuf::from("--port-file"), runtime.join("port")])
}

pub fn unregister() {
    if let Some(runtime) = runtime() {
        let _ = fs::remove_file(runtime.join("port"));
        let _ = fs::remove_file(runtime.join("criu"));
    }
}

/// Whether a job in this unit can be asked for a checkpoint. The file for the
/// port of DMTCP's coordinator can exist before the port is in it.
pub fn registered(runtime: &Path) -> bool {
    let port = runtime.join("port");
    runtime.join("criu").exists()
        || crate::queue::read_job_text(&port).is_ok_and(|port| !port.trim().is_empty())
}

/// How long a DMTCP checkpoint may make no progress. Tests shorten this.
fn patience() -> Duration {
    let set = env::var("COMPUTE_CHECKPOINT_PATIENCE").ok();
    Duration::from_secs(set.and_then(|s| s.parse().ok()).unwrap_or(60))
}

/// How much DMTCP has written of the images that it has yet to finish for
/// the job in DIR, and of deleted files for them.
fn written(dir: &Path) -> u64 {
    let partial = crate::snapshot::partial_images(dir).unwrap_or_default();
    let size = |path: &PathBuf| path.symlink_metadata().map_or(0, |m| m.len());
    partial.iter().map(size).sum()
}

/// A process of the job below this one that DMTCP does not run, such as a
/// static program that the job started. DMTCP begins no checkpoint until
/// that has ended. compute's and DMTCP's own helpers do not count.
fn outsider() -> Option<String> {
    let own = std::process::id();
    let exe = |pid: u32| fs::read_link(format!("/proc/{pid}/exe")).ok();
    let pids = crate::supervise::tree(own).ok()?;
    pids.into_iter().find_map(|pid| {
        // A process that is ending has no memory left.
        let maps = fs::read(format!("/proc/{pid}/maps")).ok()?;
        let maps = String::from_utf8_lossy(&maps);
        let name = fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
        let name = name.trim_end();
        let helper = pid == own
            || exe(pid) == exe(own)
            || name.starts_with("dmtcp_")
            || name.starts_with("mtcp_")
            || matches!(name, "nice" | "gzip" | "igzip" | "b2sum" | "cp" | "btrfs");
        let outside = !helper && !maps.is_empty() && !maps.contains("/libdmtcp.so");
        outside.then(|| name.replace(char::is_control, " "))
    })
}

/// The newest complete checkpoint in DIR, with an identity that changes
/// with every new one.
fn newest(dir: &Path) -> std::io::Result<Option<(Vec<PathBuf>, u64)>> {
    if !dir.try_exists()? {
        return Ok(None);
    }
    let images = crate::snapshot::newest(dir)?;
    let Some(first) = images.first() else {
        return Ok(None);
    };
    // The job's supervisor retires older generations meanwhile.
    match first.symlink_metadata() {
        Ok(metadata) => Ok(Some((images, metadata.ino()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// ExecStop: keep the drain from starting more work, then save the running job.
pub fn checkpoint() -> Result<(), Box<dyn Error>> {
    let runtime = runtime().ok_or("missing worker runtime directory")?;
    // The job can write to this directory, so never follow what it left.
    crate::queue::publish(&runtime, "stopping", b"")?;
    if let Err(err) = crate::rerun::stopping(&runtime) {
        eprintln!("compute: cannot note that this stop was planned: {err}");
    }
    let saved = request(&runtime, &mut || Ok(()));
    if let Err(why) = &saved {
        crate::faults::leave_at_stop(
            &runtime,
            &format!("the worker stopped without saving the job: {why}"),
        );
    }
    saved
}

// Drive managed DMTCP intervals from the drain so a full disk can veto
// the request. Don't wait here: the drain must still handle cancellation.
// Returns false if DMTCP cannot take the request now, as while it writes a
// checkpoint or while the job starts or ends.
pub fn periodic(runtime: &Path) -> Result<bool, Box<dyn Error>> {
    let images = runtime.join("images");
    if !runtime.join("port").exists() || images.join(crate::snapshot::MULTIPROCESS).exists() {
        return Ok(true);
    }
    crate::storage::checkpoint(&images)?;
    let port = crate::queue::read_job_text(&runtime.join("port")).unwrap_or_default();
    let Ok(port) = port.trim().parse::<u16>() else {
        return Ok(false);
    };
    let asked = Command::new("dmtcp_command")
        .arg("--coord-port")
        .arg(port.to_string())
        .arg("--checkpoint")
        .output()?;
    Ok(asked.status.success())
}

/// Request a checkpoint from the job registered in RUNTIME and wait until it
/// is published, until neither its images nor the copy of the job's files have
/// grown for a while, except while the disk takes them, or, unless it is a CRIU
/// job, until MEANWHILE fails.
pub fn request(
    runtime: &Path,
    meanwhile: &mut dyn FnMut() -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    if runtime.join("criu").exists() {
        return crate::criu::request(runtime);
    }
    let port_file = runtime.join("port");
    if !port_file.exists() {
        return Ok(());
    }
    // Syncing refuses to follow a link in the job's directory's place.
    let images = runtime.join("images").canonicalize()?;
    // No new image could be restored, so fail without waiting for one.
    let several = || images.join(crate::snapshot::MULTIPROCESS).exists();
    const SEVERAL: &str =
        "the job has more than one process, which compute cannot restore from a DMTCP checkpoint";
    if several() {
        return Err(SEVERAL.into());
    }
    crate::storage::checkpoint(&images)?;
    let port = crate::queue::read_job_text(&port_file)?
        .trim()
        .parse::<u16>()?;
    let mut dir = images.clone();
    let paired = dir.join("paired").exists();
    if paired {
        dir.push("current");
    }
    let identity =
        |newest: &Option<(Vec<PathBuf>, u64)>| newest.as_ref().map(|(i, ino)| (i[0].clone(), *ino));
    let previous = identity(&newest(&dir)?);
    let mut deadline = Instant::now() + patience();
    let mut progress = written(&images);
    let mut copied = crate::snapshot::copied(&images);
    let mut accepted = false;
    let mut refusal = String::new();
    while port_file.exists() {
        // The coordinator refuses while a periodic checkpoint is in progress or
        // before a restarted process reconnects. A periodic image also counts.
        if !accepted {
            let output = Command::new("dmtcp_command")
                .arg("--coord-port")
                .arg(port.to_string())
                .arg("--checkpoint")
                .output()?;
            accepted = output.status.success();
            refusal = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        }
        if several() {
            return Err(SEVERAL.into());
        }
        // The coordinator acknowledges before its writers rename the temporary images.
        let current = newest(&dir)?;
        if identity(&current) != previous
            && let Some((images, _)) = current
        {
            // An older hook writes every process's image into an unpaired job's
            // directory, where an exited child's image looks like a live one.
            if !paired && images.len() > 1 && !crate::snapshot::generational(&dir)? {
                return Err(SEVERAL.into());
            }
            // Pairing already made a paired slot durable.
            if !paired {
                crate::snapshot::sync_images(&dir, &images)?;
            }
            return Ok(());
        }
        // A large image can take many minutes. The service manager gives a
        // planned stop only a fixed time.
        let now = written(&images);
        if now != progress && !stopping() {
            progress = now;
            deadline = Instant::now() + patience();
        }
        meanwhile()?;
        if Instant::now() >= deadline {
            // The job's files are copied once its images are written. Measuring
            // the copy can take a while, so look only now whether it has grown.
            // Nobody can see how far the sync after that has come.
            if paired && !stopping() {
                let now = crate::snapshot::copied(&images);
                if now != copied || crate::snapshot::syncing(&images) {
                    copied = now;
                    deadline = Instant::now() + patience();
                    continue;
                }
            }
            if let Some(name) = outsider() {
                return Err(format!("the job runs {name}, which DMTCP cannot save").into());
            }
            return Err(if accepted {
                "timed out waiting for a new checkpoint".into()
            } else {
                format!("checkpoint refused: {refusal}").into()
            });
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // DMTCP ends a job whose image it cannot finish writing.
    if crate::snapshot::partial_images(&images).is_ok_and(|partial| !partial.is_empty()) {
        return Err("the job ended while writing its checkpoint".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_that_starts_or_ends_is_not_a_failed_checkpoint() {
        let job = env::temp_dir().join(format!("compute-periodic-{}", std::process::id()));
        let _ = fs::remove_dir_all(&job);
        let task = job.join("compute/jobs/task");
        fs::create_dir_all(&task).unwrap();
        let args = ["--", "true"].map(std::ffi::OsString::from);
        let submission = crate::queue::submit("submit", &args).unwrap().job;
        fs::write(job.join("command"), submission.encode()).unwrap();
        symlink(&task, job.join("images")).unwrap();
        // Its coordinator has yet to write the port.
        fs::write(job.join("port"), "").unwrap();
        assert!(!periodic(&job).unwrap() && !registered(&job));
        fs::write(job.join("port"), "7779\n").unwrap();
        assert!(registered(&job));
        fs::remove_file(job.join("port")).unwrap();
        assert!(periodic(&job).unwrap());
        fs::remove_dir_all(&job).unwrap();
    }

    #[test]
    fn a_multi_process_job_refuses_checkpoint_requests_at_once() {
        let runtime = env::temp_dir().join(format!("compute-request-{}", std::process::id()));
        let _ = fs::remove_dir_all(&runtime);
        fs::create_dir_all(runtime.join("images")).unwrap();
        // Nothing listens here, so a request that reached DMTCP would wait.
        fs::write(runtime.join("port"), "1").unwrap();
        fs::write(
            runtime.join("images").join(crate::snapshot::MULTIPROCESS),
            "",
        )
        .unwrap();
        let started = Instant::now();
        let err = request(&runtime, &mut || Ok(())).unwrap_err();
        assert!(err.to_string().contains("more than one process"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(1));
        fs::remove_dir_all(&runtime).unwrap();
    }
}
