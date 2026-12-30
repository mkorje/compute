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

/// A directory whose files the receiver uses instead of receiving them, once
/// their checksums match.
#[derive(Clone, Copy)]
enum Basis<'a> {
    /// Link them, so nobody may change them in place afterwards.
    Link(&'a OsStr),
    Copy(&'a OsStr),
}

fn rsync(source: &OsStr, destination: &OsStr, basis: Option<Basis>) -> Command {
    let mut cmd = Command::new("rsync");
    cmd.args(["-rltp", "--safe-links", "--chmod=Du+rwx", "--fsync"]);
    if let Some(basis) = basis {
        let (option, dir) = match basis {
            Basis::Link(dir) => ("--link-dest", dir),
            Basis::Copy(dir) => ("--copy-dest", dir),
        };
        cmd.arg("--checksum").arg(option).arg(dir);
    }
    cmd.arg("--").arg(source).arg(destination);
    cmd
}

fn run(cmd: &mut Command, local: Option<&Path>) -> Result<()> {
    if let Some(dir) = local {
        return receive(cmd, dir);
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
    let token = upload_token()?;
    stage_as(&token, root, host, input, false)?;
    Ok(token)
}

/// Copy INPUT to the upload TOKEN. If the receiver holds an OFFERED copy of
/// it, send only what differs.
pub fn stage_as(
    token: &str,
    root: &str,
    host: Option<&OsStr>,
    input: &Path,
    offered: bool,
) -> Result<()> {
    let input = input.canonicalize()?;
    if !input.is_dir() {
        return Err("input must be a directory".into());
    }
    if host.is_none() && queue::root().canonicalize()?.starts_with(&input) {
        return Err("input directory contains the worker queue".into());
    }
    let dest = location(root, host, &format!(".upload-{token}"))?;
    let bytes = crate::jobs::size(&input);
    if let Some(host) = host {
        // An offered copy already has its space.
        if !offered
            && crate::storage::remote(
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
    let basis = offered.then(|| crate::offer::basis(token));
    let mut cmd = rsync(
        &source,
        &dest,
        basis.as_deref().map(|dir| Basis::Link(dir.as_ref())),
    );
    if let Err(err) = run(&mut cmd, host.is_none().then(queue::root).as_deref()) {
        // A remote host reclaims an abandoned upload after a day.
        if host.is_none() && Path::new(&dest).symlink_metadata().is_ok() {
            crate::btrfs::remove(Path::new(&dest))?;
        }
        return Err(err);
    }
    Ok(())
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

/// Make a new tree durable before anything refers to it.
pub fn sync(path: &Path) -> io::Result<()> {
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

/// Copy PART, a tree of the job in DIR, from worker HOST into DEST, below
/// DIR. Files that the job left as they were are linked from the scheduler's
/// own copy of its inputs instead of crossing the network again. Client
/// sessions pull outside the dispatch service, so name the scheduler's SSH
/// settings.
pub fn pull(host: &str, part: &str, dest: &Path, dir: &Path) -> Result<()> {
    let source = location(queue::DEFAULT_ROOT, Some(host.as_ref()), part)?;
    if !dest.exists() {
        fs::create_dir(dest)?;
    }
    let config = crate::scheduler::SSH_CONFIG;
    let copy = |basis: Option<Basis>| {
        let mut cmd = rsync(&source, dest.as_os_str(), basis);
        if Path::new(config).is_file() {
            cmd.env("RSYNC_RSH", format!("ssh -F {config}"));
        }
        receive(&mut cmd, dir)
    };
    if let Some(inputs) = crate::scheduler::inputs(dir) {
        match copy(Some(Basis::Link(inputs.canonicalize()?.as_os_str()))) {
            // rsync syncs only the files it receives, not the links.
            Ok(()) => return Ok(sync(dest)?),
            // A worker from before this refuses to compare checksums.
            Err(err) => eprintln!("compute: {err}, copying the inputs too"),
        }
    }
    copy(None)
}

/// Copy a job's collected working tree to DESTINATION. With SNAPSHOT, an
/// unfinished job's tree comes from a stable copy taken now. Files that this
/// host already HOLDS in a directory, such as the job's inputs, are copied
/// from there.
pub fn fetch(
    host: Option<&OsStr>,
    id: &str,
    destination: &Path,
    snapshot: bool,
    holds: Option<&Path>,
) -> Result<()> {
    if !queue::is_id(id) {
        return Err("expected a queue job ID".into());
    }
    let holds = holds.map(Path::canonicalize).transpose()?;
    if holds.as_ref().is_some_and(|dir| !dir.is_dir()) {
        return Err("input must be a directory".into());
    }
    let mut part = "work".to_owned();
    let mut local = false;
    match host {
        Some(alias) if snapshot => {
            let reply = crate::client::on_scheduler(alias, "snapshot")
                .arg(id)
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
            if !crate::client::on_scheduler(alias, "ready")
                .arg(id)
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
    let copied = copy_out(host, id, &relative, destination, holds.as_deref());
    if local {
        let removed = freeze(id, true);
        return copied.and(removed);
    }
    copied
}

/// The smallest result worth asking the local worker for, since that takes
/// another two connections.
const WORTHWHILE: u64 = 4 << 20;

fn copy_out(
    host: Option<&OsStr>,
    id: &str,
    relative: &str,
    destination: &Path,
    holds: Option<&Path>,
) -> Result<()> {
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
        // If the job ran on this host, only what differs from its worker's
        // copy has to cross the network.
        let near = host
            .filter(|_| bytes >= WORTHWHILE)
            .and_then(|alias| crate::offer::fetch(alias, id, &dest, bytes));
        // rsync cannot both link and copy, and the worker's copy holds the
        // inputs too.
        let basis = match (&near, holds) {
            (Some(near), _) => Some(Basis::Link(near.as_os_str())),
            (None, Some(holds)) if host.is_some() => Some(Basis::Copy(holds.as_os_str())),
            _ => None,
        };
        receive(&mut rsync(&source, dest.as_os_str(), basis), &dest)?;
        if let Some(near) = &near {
            fs::remove_dir_all(near)?;
        }
        if basis.is_some() {
            // rsync syncs only the files it receives.
            sync(&dest)?;
        }
        Ok(())
    })();
    // Leave no partial tree behind, so the same command can run again.
    if copied.is_err() {
        fs::remove_dir_all(&dest)?;
    }
    copied
}

pub fn collect(host: &str, id: &str, dir: &Path) -> Result<()> {
    // Should the worker refuse to link after all, receive stops at the reserve.
    let linked = crate::scheduler::inputs(dir).is_some();
    crate::storage::check(dir, crate::storage::result(host, id, linked)?)?;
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
            "--include=peak_held_bytes",
            "--include=peak_vram_bytes",
            "--include=peak_cpu_percent",
            "--include=cpu_starved_ms",
            "--include=cpu_energy_j",
            "--include=gpu_energy_j",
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
    pull(host, &format!("{id}/work/"), &dir.join("returned"), dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_files_that_match_the_basis_are_linked() {
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!("compute-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (inputs, tree, dest) = (dir.join("inputs"), dir.join("tree"), dir.join("dest"));
        fs::create_dir_all(&inputs).unwrap();
        fs::create_dir(&tree).unwrap();
        let time = std::time::SystemTime::UNIX_EPOCH;
        for (name, before, after) in [("kept", "data", "data"), ("changed", "data", "fake")] {
            // A job can change a file without changing its size or time.
            for (dir, text) in [(&inputs, before), (&tree, after)] {
                fs::write(dir.join(name), text).unwrap();
                let file = File::options().write(true).open(dir.join(name)).unwrap();
                file.set_modified(time).unwrap();
            }
        }
        let mut source = tree.into_os_string();
        source.push("/");
        let mut cmd = rsync(
            &source,
            dest.as_os_str(),
            Some(Basis::Link(inputs.as_os_str())),
        );
        run(&mut cmd, None).unwrap();
        let inode = |path: PathBuf| path.metadata().unwrap().ino();
        assert_eq!(inode(dest.join("kept")), inode(inputs.join("kept")));
        assert_eq!(fs::read_to_string(dest.join("changed")).unwrap(), "fake");
        assert_eq!(fs::read_to_string(inputs.join("changed")).unwrap(), "data");
        // A client's own files are never shared with what it fetched.
        let copy = dir.join("copy");
        let basis = Basis::Copy(inputs.as_os_str());
        let mut cmd = rsync(&source, copy.as_os_str(), Some(basis));
        run(&mut cmd, None).unwrap();
        assert_eq!(fs::read_to_string(copy.join("kept")).unwrap(), "data");
        assert_ne!(inode(copy.join("kept")), inode(inputs.join("kept")));
        assert_eq!(fs::read_to_string(copy.join("changed")).unwrap(), "fake");
        fs::remove_dir_all(dir).unwrap();
    }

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
