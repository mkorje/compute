use crate::queue;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::process::Command;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn location(root: &str, host: Option<&OsStr>, path: &str) -> Result<OsString> {
    let Some(host) = host else {
        return Ok(queue::root().join(path).into_os_string());
    };
    let host = host.to_str().ok_or("invalid SSH alias")?;
    if host.is_empty() || host.starts_with('-') || host.contains([':', '/', ' ']) {
        return Err("use an SSH alias for file transfers".into());
    }
    Ok(format!("{host}:{}/{path}", root).into())
}

// On the receiving host, stop rsync if another writer consumes the
// margin during a long transfer. A failed copy never acknowledges a job.
pub fn receive(cmd: &mut Command, dir: &Path) -> Result<()> {
    use std::time::{Duration, Instant};
    crate::storage::check(dir, 0)?;
    let mut child = cmd.spawn()?;
    let mut due = Instant::now() + Duration::from_secs(1);
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                return Err(format!("rsync failed ({status})").into());
            }
            return Ok(());
        }
        if Instant::now() >= due {
            if let Err(err) = crate::storage::check(dir, 0) {
                let _ = child.kill();
                child.wait()?;
                return Err(err.into());
            }
            due = Instant::now() + Duration::from_secs(1);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn copy(source: &OsStr, destination: &OsStr, local: Option<&Path>) -> Result<()> {
    let mut cmd = Command::new("rsync");
    cmd.args(["-rltp", "--safe-links", "--chmod=Du+rwx", "--fsync", "--"])
        .arg(source)
        .arg(destination);
    if let Some(dir) = local {
        return receive(&mut cmd, dir);
    }
    let status = cmd.status()?;
    if !status.success() {
        return Err(format!("rsync failed ({status})").into());
    }
    Ok(())
}

pub fn upload_token() -> Result<String> {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}

pub fn stage(root: &str, host: Option<&OsStr>, input: &Path) -> Result<String> {
    let input = input.canonicalize()?;
    if !input.is_dir() {
        return Err("input must be a directory".into());
    }
    if host.is_none() && queue::root().canonicalize()?.starts_with(&input) {
        return Err("input directory contains the worker queue".into());
    }
    let token = upload_token()?;
    let dest = location(root, host, &format!(".upload-{token}"))?;
    let bytes = crate::jobs::size(&input);
    if let Some(host) = host {
        if crate::storage::remote(
            host.to_str().ok_or("invalid alias")?,
            root == queue::DEFAULT_ROOT,
            "queue",
        )? <= bytes
        {
            return Err("insufficient disk space for input".into());
        }
    } else {
        crate::storage::check(&queue::root(), bytes)?;
    }
    let mut source = input.into_os_string();
    source.push("/");
    let _upload = if host.is_none() {
        let lock = crate::reclaim::upload_lock(&queue::root())?;
        lock.lock_shared()?;
        Some(lock)
    } else {
        None
    };
    if let Err(err) = copy(&source, &dest, host.is_none().then(queue::root).as_deref()) {
        // A remote host reclaims an abandoned upload after a day.
        if host.is_none() && Path::new(&dest).symlink_metadata().is_ok() {
            crate::btrfs::remove(Path::new(&dest))?;
        }
        return Err(err);
    }
    Ok(token)
}

pub fn fetch(host: Option<&OsStr>, id: &str, destination: &Path) -> Result<()> {
    if !queue::is_id(id) {
        return Err("expected a queue job ID".into());
    }
    if let Some(alias) = host
        && !Command::new("ssh")
            .arg("--")
            .arg(alias)
            .args(["compute", "scheduler", "ready", id])
            .status()?
            .success()
    {
        return Err("result unavailable, run compute wait before fetching".into());
    }
    let source = location(queue::SCHEDULER_ROOT, host, &format!("{id}/work/"))?;
    fs::create_dir(destination)?;
    let dest = destination.canonicalize()?;
    if host.is_none() && dest.starts_with(queue::root().join(id).join("work")) {
        fs::remove_dir(&dest)?;
        return Err("destination is inside the source directory".into());
    }
    let copied = (|| {
        let bytes = match host {
            Some(alias) => {
                crate::storage::remote(alias.to_str().ok_or("invalid alias")?, false, id)?
            }
            None => crate::jobs::size(Path::new(&source)),
        };
        crate::storage::check(&dest, bytes)?;
        copy(&source, dest.as_os_str(), Some(&dest))
    })();
    // Leave no partial tree behind, so the same command can run again.
    if copied.is_err() {
        fs::remove_dir_all(&dest)?;
    }
    copied
}

pub fn collect(host: &str, id: &str, dir: &Path) -> Result<()> {
    crate::storage::check(dir, crate::storage::remote(host, true, id)?)?;
    let source = location(queue::DEFAULT_ROOT, Some(host.as_ref()), &format!("{id}/"))?;
    let mut metadata = Command::new("rsync");
    metadata
        .args([
            "-rltp",
            "--safe-links",
            "--fsync",
            "--include=log",
            "--include=result",
            "--include=exit",
            "--include=runtime_ms",
            "--include=cpu_us",
            "--include=peak_bytes",
            "--include=restores",
            "--include=retries",
            "--include=signal",
            "--include=oom",
            "--include=started_at",
            "--include=finished_at",
            "--include=start_error",
            "--include=report",
            "--exclude=*",
            "--",
        ])
        .arg(&source)
        .arg(dir.join("received"));
    receive(&mut metadata, dir)?;
    for item in fs::read_dir(dir.join("received"))? {
        let item = item?;
        if item.file_name() != "result" {
            queue::publish(
                dir,
                item.file_name().to_str().ok_or("invalid filename")?,
                &fs::read(item.path())?,
            )?;
        }
    }
    queue::publish(
        dir,
        "received-result",
        &fs::read(dir.join("received/result"))?,
    )?;
    copy(
        &location(
            queue::DEFAULT_ROOT,
            Some(host.as_ref()),
            &format!("{id}/work/"),
        )?,
        dir.join("returned").as_os_str(),
        Some(dir),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_probe_aborts_a_transfer_in_progress() {
        let dir = std::env::temp_dir().join(format!("compute-receiver-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", r#"rmdir "$1" && exec sleep 15"#, "sh"])
            .arg(&dir);
        let err = receive(&mut cmd, &dir).unwrap_err();
        assert!(err.to_string().contains("cannot measure"), "{err}");
        assert!(!dir.exists());
    }
}
