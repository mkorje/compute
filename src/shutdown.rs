//! Coordinate systemd's ExecStop with the DMTCP or CRIU job in this unit.
use std::env;
use std::error::Error;
use std::fs::{self, File};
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

/// Whether a job in this unit can be asked for a checkpoint.
pub fn registered(runtime: &Path) -> bool {
    runtime.join("port").exists() || runtime.join("criu").exists()
}

fn image(dir: &Path) -> std::io::Result<Option<(PathBuf, u64)>> {
    if !dir.try_exists()? {
        return Ok(None);
    }
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "dmtcp") {
            return Ok(Some((path.clone(), path.metadata()?.ino())));
        }
    }
    Ok(None)
}

/// ExecStop: keep the drain from starting more work, then save the running job.
pub fn checkpoint() -> Result<(), Box<dyn Error>> {
    let runtime = runtime().ok_or("missing worker runtime directory")?;
    // The job can write to this directory, so never follow what it left.
    crate::queue::publish(&runtime, "stopping", b"")?;
    request(&runtime)
}

// Drive managed DMTCP intervals from the drain so a full disk can veto
// the request. Don't wait here: the drain must still handle cancellation.
pub fn periodic(runtime: &Path) -> Result<(), Box<dyn Error>> {
    let images = runtime.join("images");
    if !runtime.join("port").exists() || images.join(crate::snapshot::MULTIPROCESS).exists() {
        return Ok(());
    }
    crate::storage::checkpoint(&images)?;
    let port = fs::read_to_string(runtime.join("port"))?
        .trim()
        .parse::<u16>()?;
    use std::os::unix::process::CommandExt;
    let mut cmd = Command::new("dmtcp_command");
    // SAFETY: the worker may have CRIU capabilities. Drop them before exec.
    unsafe {
        cmd.pre_exec(crate::caps::drop_all);
    }
    if !cmd
        .arg("--coord-port")
        .arg(port.to_string())
        .arg("--checkpoint")
        .output()?
        .status
        .success()
    {
        return Err("DMTCP is busy".into());
    }
    Ok(())
}

/// Request a checkpoint from the job registered in RUNTIME and wait until it is published.
pub fn request(runtime: &Path) -> Result<(), Box<dyn Error>> {
    if runtime.join("criu").exists() {
        return crate::criu::request(runtime);
    }
    let port_file = runtime.join("port");
    if !port_file.exists() {
        return Ok(());
    }
    let images = runtime.join("images");
    // No new image could be restored, so fail without waiting for one.
    let several = || images.join(crate::snapshot::MULTIPROCESS).exists();
    const SEVERAL: &str =
        "the job has more than one process, which compute cannot restore from a DMTCP checkpoint";
    if several() {
        return Err(SEVERAL.into());
    }
    crate::storage::checkpoint(&images)?;
    let port = fs::read_to_string(&port_file)?.trim().parse::<u16>()?;
    let mut dir = images.clone();
    if dir.join("paired").exists() {
        dir.push("current");
    }
    let previous = image(&dir)?;
    let deadline = Instant::now() + Duration::from_secs(60);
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
        // The coordinator acknowledges before its writer renames the temporary image.
        let current = image(&dir)?;
        if current != previous
            && let Some((path, _)) = current
        {
            // An unpaired image directory holds every process. A paired slot
            // only ever holds one image.
            if crate::snapshot::single_image(&dir).is_err() {
                return Err(SEVERAL.into());
            }
            File::open(path)?.sync_all()?;
            File::open(dir)?.sync_all()?;
            return Ok(());
        }
        if Instant::now() >= deadline {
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
        let err = request(&runtime).unwrap_err();
        assert!(err.to_string().contains("more than one process"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(1));
        fs::remove_dir_all(&runtime).unwrap();
    }
}
