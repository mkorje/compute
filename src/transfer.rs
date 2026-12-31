use crate::{queue, room::Claim};
use std::collections::HashSet;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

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

/// How an rsync process that failed has ended.
#[derive(Debug)]
struct Failed(ExitStatus);

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "rsync failed ({})", self.0)
    }
}

impl Error for Failed {}

/// What a worker could not read of a tree, though all else arrived.
#[derive(Debug, PartialEq)]
pub struct Unreadable(String);

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for Unreadable {}

/// rsync's exit status when only some files did not arrive.
const PARTIAL: i32 = 23;

/// What the sender of PART could not read, from what rsync SAID before it
/// ended as PARTIAL. None if the receiver had trouble too, as on a full disk,
/// or if the line that rsync ends with is missing, since SAID may then lack
/// more.
fn unreadable(said: impl BufRead, part: &str) -> Option<Unreadable> {
    let (mut first, mut count) = (None, 0);
    let mut torn = HashSet::new();
    for line in said.split(b'\n') {
        let line = line.ok()?;
        let line = String::from_utf8_lossy(&line);
        // After this line, its other processes only notice that it is over.
        if line.starts_with("rsync error: ") {
            let first = first?;
            return Some(Unreadable(match count {
                1 => first,
                _ => format!("{count} files or directories, first {first}"),
            }));
        }
        // A file that arrived with other contents may do better the next time,
        // unless the sender has said that it cannot read it to its end.
        if let Some(error) = line.strip_prefix("ERROR: ") {
            let name = error.rsplit_once(" failed verification -- ")?.0;
            if torn.contains(name) {
                continue;
            }
            return None;
        }
        let Some((path, reason)) = complaint(&line)? else {
            continue;
        };
        let path = match path.split_once(part.trim_end_matches('/')) {
            Some((_, path)) => path.trim_start_matches('/'),
            None => path,
        };
        // rsync tries such a file twice.
        if line.contains("] read errors mapping ") && !torn.insert(path.to_owned()) {
            continue;
        }
        count += 1;
        first.get_or_insert_with(|| {
            let path = if path.is_empty() { "." } else { path };
            format!("{}: {reason}", shorten(path))
        });
    }
    None
}

// The path that LINE of rsync's errors says will never arrive, and why, if it
// says so of any. None if it is about trouble that may pass.
fn complaint(line: &str) -> Option<Option<(&str, &str)>> {
    if let Some((side, error)) = line
        .strip_prefix("rsync: [")
        .and_then(|line| line.split_once("] "))
    {
        // Such as opendir "PATH" failed: Permission denied (13).
        let path = error
            .split_once('"')
            .and_then(|(_, rest)| rest.rsplit_once('"'));
        let reason = error.rsplit_once(": ");
        return (side == "sender").then_some(Some((path?.0, reason?.1)));
    }
    // A path may have 4095 bytes, and a little less on its way.
    let long = line
        .strip_prefix("filename overflows max-path len by ")
        .and_then(|rest| rest.split_once(": "))
        .map(|(_, path)| path)
        .or_else(|| line.strip_prefix("skipping overly long name: "))
        .or_else(|| line.strip_prefix("temporary filename too long: "));
    Some(long.map(|path| (path, "path too long")))
}

// PATH without its middle, if it is too long to show.
fn shorten(path: &str) -> String {
    const END: usize = 40;
    let chars: Vec<char> = path.chars().collect();
    if chars.len() <= 2 * END + 3 {
        return path.to_owned();
    }
    let (start, end) = (&chars[..END], &chars[chars.len() - END..]);
    format!("{}...{}", String::from_iter(start), String::from_iter(end))
}

// On the receiving host, stop rsync if another writer consumes the
// margin during a long transfer. A failed copy never acknowledges a job.
// CLAIM learns how much has arrived.
pub fn receive(cmd: &mut Command, dir: &Path, claim: Option<&Claim>) -> Result<()> {
    use std::time::{Duration, Instant};
    crate::storage::check(dir, 0)?;
    let mut child = cmd.spawn()?;
    let mut due = Instant::now() + Duration::from_secs(1);
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                return Err(Failed(status).into());
            }
            return Ok(());
        }
        if Instant::now() >= due {
            if let Err(err) = crate::storage::check(dir, 0) {
                let _ = child.kill();
                child.wait()?;
                return Err(err.into());
            }
            if let Some(claim) = claim {
                claim.received(written(child.id()));
            }
            due = Instant::now() + Duration::from_secs(1);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

// What the rsync process ROOT has written so far. It forks a process that
// writes all files, and the others write only a little to that one. An SSH
// client among them does not count. Some filesystems take what was written
// from their free space only with the next sync, which rsync does after each
// file.
fn written(root: u32) -> u64 {
    crate::supervise::tree(root)
        .unwrap_or_default()
        .iter()
        .map(|pid| Path::new("/proc").join(pid.to_string()))
        .filter(|dir| fs::read_to_string(dir.join("comm")).is_ok_and(|name| name.contains("rsync")))
        .filter_map(|dir| {
            fs::read_to_string(dir.join("io"))
                .ok()?
                .lines()
                .find_map(|line| line.strip_prefix("wchar: ")?.parse().ok())
        })
        .max()
        .unwrap_or(0)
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

fn run(cmd: &mut Command, local: Option<&Path>, claim: Option<&Claim>) -> Result<()> {
    if let Some(dir) = local {
        return receive(cmd, dir, claim);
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
    let source = host.and_then(|_| crate::offer::source(input));
    let held = source.as_deref().map_or(Held::Nothing, Held::Perhaps);
    stage_as(&token, root, host, input, held)?;
    Ok(token)
}

/// What the receiver of an upload may hold of it already.
#[derive(Clone, Copy)]
pub enum Held<'a> {
    Nothing,
    /// The copy of it that was offered to the receiver and is claimed for this
    /// upload.
    Offered,
    /// Inputs that resemble it. The receiver finds them by this name and says
    /// whether it has any.
    Perhaps(&'a str),
}

/// Copy INPUT to the upload TOKEN, and send only what differs from what the
/// receiver has HELD. Returns whether it had anything.
pub fn stage_as(
    token: &str,
    root: &str,
    host: Option<&OsStr>,
    input: &Path,
    held: Held,
) -> Result<bool> {
    let input = input.canonicalize()?;
    if !input.is_dir() {
        return Err("input must be a directory".into());
    }
    if host.is_none() && queue::root().canonicalize()?.starts_with(&input) {
        return Err("input directory contains the worker queue".into());
    }
    let dest = location(root, host, &format!(".upload-{token}"))?;
    let bytes = crate::jobs::size(&input);
    let (mut _space, mut claim, mut based) = (None, None, false);
    match (host, held) {
        // An offered copy already has its space.
        (Some(_), Held::Offered) => based = true,
        (Some(host), _) => {
            let name = match held {
                Held::Perhaps(name) => Some(name),
                _ => None,
            };
            let host = host.to_str().ok_or("invalid alias")?;
            let worker = root == queue::DEFAULT_ROOT;
            let (space, found) = crate::storage::hold(host, worker, token, bytes, name)?;
            (_space, based) = (Some(space), found);
        }
        (None, _) => claim = crate::storage::admit(&queue::root(), token, bytes)?,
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
    let basis = based.then(|| crate::offer::basis(token));
    let mut cmd = rsync(
        &source,
        &dest,
        basis.as_deref().map(|dir| Basis::Link(dir.as_ref())),
    );
    if let Err(err) = run(
        &mut cmd,
        host.is_none().then(queue::root).as_deref(),
        claim.as_ref(),
    ) {
        // A remote host reclaims an abandoned upload after a day.
        if host.is_none() && Path::new(&dest).symlink_metadata().is_ok() {
            crate::btrfs::remove(Path::new(&dest))?;
        }
        return Err(err);
    }
    Ok(based)
}

/// A worker's copy of the original inputs that jobs with ORIGIN share, kept
/// beside the queue where jobs cannot read it.
fn cached(origin: &str) -> PathBuf {
    queue::root().join(format!(".input-{origin}"))
}

/// The original inputs of ORIGIN, if this worker keeps them.
pub fn kept(origin: &str) -> Option<PathBuf> {
    let tree = cached(origin).join("tree");
    let found = queue::is_id(origin) && tree.symlink_metadata().is_ok_and(|m| m.is_dir());
    found.then_some(tree)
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
    let tree = kept(origin).ok_or("no kept inputs")?;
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
    renew(origin)?;
    Ok(())
}

/// Keep the inputs that this worker keeps for ORIGIN for another hour.
pub fn renew(origin: &str) -> io::Result<()> {
    queue::publish(&cached(origin), "used", queue::timestamp().as_bytes())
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

/// Copy PART, a tree of the job in DIR, from worker HOST into DEST, on the same
/// filesystem. Files that the job left as they were are linked from the
/// scheduler's own copy of its inputs instead of crossing the network again.
/// Client sessions pull outside the dispatch service, so name the scheduler's
/// SSH settings. CLAIM learns how much has arrived. Fails with Unreadable if
/// the worker could not read some of it and everything else has arrived.
pub fn pull(host: &str, part: &str, dest: &Path, dir: &Path, claim: Option<&Claim>) -> Result<()> {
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
        // Only what rsync says tells which side had trouble.
        let path = dir.join("rsync-errors");
        let mut said = File::options()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)?;
        fs::remove_file(path)?;
        let copied = receive(cmd.stderr(said.try_clone()?), dir, claim);
        said.rewind()?;
        let _ = io::copy(&mut said, &mut io::stderr());
        copied.or_else(|err| {
            let partial = err
                .downcast_ref::<Failed>()
                .is_some_and(|Failed(status)| status.code() == Some(PARTIAL));
            said.rewind()?;
            let lost = partial.then(|| unreadable(BufReader::new(said), part));
            Err(lost.flatten().map_or(err, Into::into))
        })
    };
    if let Some(inputs) = crate::scheduler::inputs(dir) {
        let inputs = Linkable::new(&inputs, dir)?;
        match copy(Some(Basis::Link(inputs.0.canonicalize()?.as_os_str()))) {
            // rsync syncs only the files it receives, not the links.
            Ok(()) => return Ok(sync(dest)?),
            Err(err) if err.is::<Unreadable>() => {
                sync(dest)?;
                return Err(err);
            }
            // A worker from before this refuses to compare checksums.
            Err(err) => eprintln!("compute: {err}, copying the inputs too"),
        }
    }
    copy(None)
}

/// A tree whose files can be linked into a job's directory, and whether it was
/// made for that and goes afterwards.
struct Linkable(PathBuf, bool);

impl Linkable {
    /// TREE itself, or if it is a Btrfs subvolume, which links cannot leave, a
    /// copy of it in DIR that shares the data of its files.
    fn new(tree: &Path, dir: &Path) -> io::Result<Self> {
        let itself = Self(tree.to_owned(), false);
        if !crate::btrfs::native(tree)? {
            return Ok(itself);
        }
        let copy = dir.join("linkable");
        if copy.symlink_metadata().is_ok() {
            crate::btrfs::remove(&copy)?;
        }
        Ok(match crate::btrfs::reflink(tree, &copy) {
            Ok(()) => Self(copy, true),
            // rsync copies what it cannot link.
            Err(_) => {
                if copy.symlink_metadata().is_ok() {
                    crate::btrfs::remove(&copy)?;
                }
                itself
            }
        })
    }
}

impl Drop for Linkable {
    fn drop(&mut self) {
        if self.1
            && let Err(err) = crate::btrfs::remove(&self.0)
        {
            eprintln!("compute: cannot remove {}: {err}", self.0.display());
        }
    }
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
        None => {
            let dir = queue::root().join(id);
            if !dir.join("command").is_file() {
                return Err("unknown job".into());
            }
            // Until then the tree holds only inputs, or a running job's files,
            // which it can swap for symlinks at any moment.
            if !dir.join("result").is_file() {
                let advice = "run compute wait before fetching, or use --snapshot to \
                              copy its tree as it is now";
                return Err(format!("the job has not finished, {advice}").into());
            }
        }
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
            Some(alias) => crate::storage::collected(alias.to_str().ok_or("invalid alias")?, id)?,
            None => crate::jobs::size(Path::new(&source)),
        };
        crate::storage::check_beside(&dest, bytes)?;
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
        receive(&mut rsync(&source, dest.as_os_str(), basis), &dest, None)?;
        if let Some(near) = &near {
            crate::btrfs::remove(near)?;
        }
        if basis.is_some() {
            // rsync syncs only the files it receives.
            sync(&dest)?;
        }
        Ok(())
    })();
    // Leave no partial tree behind, so the same command can run again.
    if copied.is_err() {
        crate::btrfs::remove(&dest)?;
    }
    copied
}

pub fn collect(host: &str, id: &str, dir: &Path) -> Result<()> {
    // Should the worker refuse to link after all, receive stops at the reserve.
    let linked = crate::scheduler::inputs(dir).is_some();
    let bytes = crate::storage::result(host, id, linked)?;
    let claim = crate::storage::admit(dir, &upload_token()?, bytes)?;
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
            "--include=disk_bytes",
            "--include=cpu_starved_ms",
            "--include=cpu_energy_j",
            "--include=gpu_energy_j",
            "--include=restores",
            "--include=retries",
            "--include=rerun",
            "--include=signal",
            "--include=oom",
            "--include=started_at",
            "--include=finished_at",
            "--include=start_error",
            "--include=report",
            "--include=engine",
            "--exclude=*",
            "--",
        ])
        .arg(&source)
        .arg(dir.join("received"));
    receive(&mut metadata, dir, None)?;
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
    pull(
        host,
        &format!("{id}/work/"),
        &dir.join("returned"),
        dir,
        claim.as_ref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_of_a_subvolume_can_be_linked_through_a_copy() {
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!("compute-linkable-{}", std::process::id()));
        let _ = crate::btrfs::remove(&dir);
        let inputs = dir.join("inputs");
        fs::create_dir_all(&dir).unwrap();
        // Only Btrfs has subvolumes, and users cannot always remove them.
        let native = crate::btrfs::deletable(&dir).is_ok_and(|yes| yes)
            && crate::btrfs::create(&inputs, None).is_ok();
        fs::create_dir_all(&inputs).unwrap();
        fs::write(inputs.join("file"), "data").unwrap();
        let linkable = Linkable::new(&inputs, &dir).unwrap();
        let made = linkable.0.clone();
        fs::hard_link(made.join("file"), dir.join("result")).unwrap();
        drop(linkable);
        assert_eq!(made != inputs, native);
        assert_eq!(made.exists(), !native);
        assert!(inputs.join("file").exists());
        assert_eq!(fs::read_to_string(dir.join("result")).unwrap(), "data");
        let links = dir.join("result").metadata().unwrap().nlink();
        assert_eq!(links, if native { 1 } else { 2 });
        crate::btrfs::remove(&dir).unwrap();
    }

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
        run(&mut cmd, None, None).unwrap();
        let inode = |path: PathBuf| path.metadata().unwrap().ino();
        assert_eq!(inode(dest.join("kept")), inode(inputs.join("kept")));
        assert_eq!(fs::read_to_string(dest.join("changed")).unwrap(), "fake");
        assert_eq!(fs::read_to_string(inputs.join("changed")).unwrap(), "data");
        // A client's own files are never shared with what it fetched.
        let copy = dir.join("copy");
        let basis = Basis::Copy(inputs.as_os_str());
        let mut cmd = rsync(&source, copy.as_os_str(), Some(basis));
        run(&mut cmd, None, None).unwrap();
        assert_eq!(fs::read_to_string(copy.join("kept")).unwrap(), "data");
        assert_ne!(inode(copy.join("kept")), inode(inputs.join("kept")));
        assert_eq!(fs::read_to_string(copy.join("changed")).unwrap(), "fake");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_tree_that_the_sender_cannot_read_is_told_from_other_failures() {
        let part = "q-1/work/";
        let lost = |said: &str| unreadable(said.as_bytes(), part).map(|lost| lost.0);
        let file = r#"rsync: [sender] send_files failed to open "/queue/q-1/work/a/key": Permission denied (13)"#;
        let end = "rsync error: some files/attrs were not transferred (see previous errors) (code 23) at main.c(1987) [generator=3.5.2]";
        let one = lost(&format!("{file}\n{end}\n"));
        assert_eq!(one.unwrap(), "a/key: Permission denied (13)");
        let deep = format!("/queue/q-1/work/{}", "d/".repeat(1100));
        let opened =
            format!(r#"rsync: [sender] opendir "{deep}" failed: Cannot allocate memory (12)"#);
        let two = lost(&format!("{opened}\n{file}\n{end}\n")).unwrap();
        let (start, reason) = two.split_once(": ").unwrap();
        assert!(start.starts_with("2 files or directories, first d/d/") && start.len() < 120);
        assert_eq!(reason, "Cannot allocate memory (12)");
        // The working tree itself, and what its end left another process with.
        let whole = concat!(
            r#"rsync: [sender] change_dir "/queue/q-1/work" failed: Permission denied (13)"#,
            "\nrsync error: some files/attrs were not transferred (code 23)\n",
            "rsync: [Receiver] write error: Broken pipe (32)\n"
        );
        assert_eq!(lost(whole).unwrap(), ".: Permission denied (13)");
        // rsync has its own words for paths of more than 4095 bytes.
        for start in [
            "filename overflows max-path len by 15",
            "skipping overly long name",
        ] {
            let long = lost(&format!("{start}: name/name\n{end}\n"));
            assert_eq!(long.unwrap(), "name/name: path too long");
        }
        // A bad block, which rsync also reports as a file that changed.
        let torn = r#"rsync: [sender] read errors mapping "/queue/q-1/work/a/key": Input/output error (5)"#;
        let changed = "ERROR: a/key failed verification -- update discarded.";
        let twice = lost(&format!("{torn}\n{torn}\n{changed}\n{end}\n"));
        assert_eq!(twice.unwrap(), "a/key: Input/output error (5)");
        assert_eq!(lost(&format!("{file}\n{changed}\n{end}\n")), None);
        // The receiver may do better the next time, as once there is space.
        let full = r#"rsync: [receiver] write failed on "/a": No space left on device (28)"#;
        assert_eq!(lost(&format!("{file}\n{full}\n{end}\n")), None);
        assert_eq!(lost(&format!("{end}\n")), None);
        assert_eq!(lost(&format!("{file}\n")), None);
    }

    #[test]
    fn failed_probe_aborts_a_transfer_in_progress() {
        let dir = std::env::temp_dir().join(format!("compute-receiver-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", r#"rmdir "$1" && exec sleep 15"#, "sh"])
            .arg(&dir);
        let err = receive(&mut cmd, &dir, None).unwrap_err();
        assert!(err.to_string().contains("cannot measure"), "{err}");
        assert!(!dir.exists());
    }
}
