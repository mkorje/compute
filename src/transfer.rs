use crate::queue;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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

fn rsync(source: &OsStr, destination: &OsStr) -> Command {
    let mut cmd = Command::new("rsync");
    cmd.args(["-rltp", "--safe-links", "--chmod=Du+rwx", "--fsync", "--"])
        .arg(source)
        .arg(destination);
    cmd
}

fn copy(source: &OsStr, destination: &OsStr, local: Option<&Path>) -> Result<()> {
    let mut cmd = rsync(source, destination);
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

/// A worker's copy of the original inputs that jobs with ORIGIN share, kept
/// beside the queue where jobs cannot read it.
fn cached(origin: &str) -> PathBuf {
    queue::root().join(format!(".input-{origin}"))
}

fn shared(origin: &str, key: &str) -> Result<()> {
    if !queue::is_id(origin) {
        return Err("expected the job ID of an input's origin".into());
    }
    crate::scheduler::token(key)
}

// Make a new tree durable before anything refers to it.
fn sync(path: &Path) -> io::Result<()> {
    let status = Command::new("sync").arg("-f").arg(path).status()?;
    if !status.success() {
        return Err(io::Error::other(format!("cannot sync {}", path.display())));
    }
    Ok(())
}

/// Stage the inputs this worker keeps for ORIGIN as upload KEY, so that a
/// job sharing them needs no transfer. Fails if it keeps none.
pub fn reuse(origin: &str, key: &str) -> Result<()> {
    shared(origin, key)?;
    let root = queue::root();
    // Reclaim removes kept inputs only while holding this exclusively.
    let lock = crate::reclaim::upload_lock(&root)?;
    lock.lock_shared()?;
    crate::storage::check(&root, 0)?;
    let cache = cached(origin);
    let tree = cache.join("tree");
    if !tree.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Err("no kept inputs".into());
    }
    let upload = root.join(format!(".upload-{key}"));
    if upload.symlink_metadata().is_ok() {
        return Err("upload already exists".into());
    }
    if let Err(err) = crate::btrfs::copy_tree(&tree, &upload).and_then(|_| sync(&upload)) {
        if upload.symlink_metadata().is_ok() {
            crate::btrfs::remove(&upload)?;
        }
        return Err(err.into());
    }
    // Keep them for another hour.
    queue::publish(&cache, "used", queue::timestamp().as_bytes())?;
    Ok(())
}

/// Keep a copy of upload KEY, the original inputs of ORIGIN, for later jobs
/// that share them.
pub fn keep(origin: &str, key: &str) -> Result<()> {
    shared(origin, key)?;
    let root = queue::root();
    let lock = crate::reclaim::upload_lock(&root)?;
    lock.lock_shared()?;
    let cache = cached(origin);
    if cache.join("tree").symlink_metadata().is_ok() {
        return Ok(());
    }
    crate::storage::check(&root, 0)?;
    let upload = root.join(format!(".upload-{key}"));
    if !upload.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Err("missing upload directory".into());
    }
    // A cache appears whole, by rename, so concurrent copies cannot mix.
    let partial = root.join(format!(".input-{origin}.{key}"));
    fs::create_dir(&partial)?;
    let kept = crate::btrfs::copy_tree(&upload, &partial.join("tree"))
        .and_then(|_| sync(&partial))
        .and_then(|_| queue::publish(&partial, "used", queue::timestamp().as_bytes()))
        .and_then(|_| fs::rename(&partial, &cache));
    if let Err(err) = kept {
        crate::btrfs::remove(&partial)?;
        // Another copy won the race.
        if cache.join("tree").symlink_metadata().is_ok() {
            return Ok(());
        }
        return Err(err.into());
    }
    File::open(&root)?.sync_all()?;
    Ok(())
}

/// A worker's read-only copy of a job's working tree, kept beside the
/// queue where jobs cannot write, until its scheduler collects it.
fn frozen(id: &str) -> PathBuf {
    queue::root().join(format!(".snapshot-{id}"))
}

/// Take a stable copy of a job's working tree on this worker, or REMOVE it.
pub fn freeze(id: &str, remove: bool) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    if !queue::is_id(id) {
        return Err("expected a queue job ID".into());
    }
    let target = frozen(id);
    if target.symlink_metadata().is_ok() {
        discard(&target)?;
    }
    if remove {
        return Ok(());
    }
    let dir = queue::root().join(id);
    // The job may have replaced its working tree with a symlink by now.
    let work = fs::OpenOptions::new()
        .read(true)
        .custom_flags(queue::O_NOFOLLOW)
        .open(dir.join("work"))?;
    if crate::btrfs::native_dir(&work)? {
        crate::btrfs::freeze(&work, &target)?;
        return Ok(());
    }
    // Copied file by file, the tree must not change meanwhile.
    let still = queue::hold_still(&dir)?;
    let copied = crate::btrfs::freeze(&work, &target);
    if let Some(reason) = still.release(&dir) {
        eprintln!(
            "compute: the job kept running during the copy, as {reason}, so files it changed meanwhile may be torn"
        );
    }
    copied?;
    Ok(())
}

/// Remove a worker's snapshot copy.
pub fn discard(target: &Path) -> io::Result<()> {
    // A copied tree keeps the job's permissions, which may forbid removal.
    if !crate::btrfs::native(target)? {
        Command::new("chmod")
            .args(["-R", "u+w", "--"])
            .arg(target)
            .status()?;
    }
    crate::btrfs::remove(target)
}

/// Copy PART of a job from worker HOST into DEST, below DIR. Client sessions
/// pull outside the dispatch service, so name the scheduler's SSH settings.
pub fn pull(host: &str, part: &str, dest: &Path, dir: &Path) -> Result<()> {
    let source = location(queue::DEFAULT_ROOT, Some(host.as_ref()), part)?;
    fs::create_dir(dest)?;
    let mut cmd = rsync(&source, dest.as_os_str());
    let config = crate::scheduler::SSH_CONFIG;
    if Path::new(config).is_file() {
        cmd.env("RSYNC_RSH", format!("ssh -F {config}"));
    }
    receive(&mut cmd, dir)
}

/// Copy a job's collected working tree to DESTINATION. With SNAPSHOT, an
/// unfinished job's tree comes from a stable copy taken now.
pub fn fetch(host: Option<&OsStr>, id: &str, destination: &Path, snapshot: bool) -> Result<()> {
    if !queue::is_id(id) {
        return Err("expected a queue job ID".into());
    }
    let mut part = "work".to_owned();
    let mut local = false;
    match host {
        Some(alias) if snapshot => {
            let reply = Command::new("ssh")
                .arg("--")
                .arg(alias)
                .args(["compute", "scheduler", "snapshot", id])
                .stderr(Stdio::inherit())
                .output()?;
            if !reply.status.success() {
                return Err("snapshot unavailable".into());
            }
            part = match reply.stdout.trim_ascii() {
                b"work" => "work".into(),
                b"snapshot" => "snapshot".into(),
                _ => return Err("unexpected snapshot reply".into()),
            };
        }
        Some(alias) => {
            if !Command::new("ssh")
                .arg("--")
                .arg(alias)
                .args(["compute", "scheduler", "ready", id])
                .status()?
                .success()
            {
                return Err("result unavailable, run compute wait before fetching".into());
            }
        }
        None if snapshot && queue::scheduling() => part = crate::scheduler::snapshot(id)?.into(),
        None if snapshot && !queue::root().join(id).join("result").exists() => {
            freeze(id, false)?;
            (part, local) = (format!(".snapshot-{id}"), true);
        }
        None => {}
    }
    let relative = if local {
        format!("{part}/")
    } else {
        format!("{id}/{part}/")
    };
    let copied = copy_out(host, id, &relative, destination);
    if local {
        let removed = freeze(id, true);
        return copied.and(removed);
    }
    copied
}

fn copy_out(host: Option<&OsStr>, id: &str, relative: &str, destination: &Path) -> Result<()> {
    let source = location(queue::SCHEDULER_ROOT, host, relative)?;
    fs::create_dir(destination)?;
    let dest = destination.canonicalize()?;
    if host.is_none() && dest.starts_with(queue::root().join(relative.trim_end_matches('/'))) {
        fs::remove_dir(&dest)?;
        return Err("destination is inside the source directory".into());
    }
    let copied = (|| {
        let bytes = match host {
            // A snapshot is checked while it arrives.
            Some(_) if !relative.ends_with("/work/") => 0,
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
