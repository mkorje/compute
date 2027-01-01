//! Files that a client and the worker on its own host hand each other.
//!
//! An input travels to the scheduler, which sends it on to the worker it
//! chooses. If that worker is on the host that submitted the job, the second
//! transfer only brings back what the host already has. So while the client
//! uploads its input, it also offers it to the local worker, if there is
//! one. The client opens the files itself and passes them over a socket, so
//! the worker's account needs no access to the user's directories. On Btrfs
//! and other filesystems with reflinks, the copies share the files' blocks.
//!
//! An offer only saves a transfer. The scheduler's copy stays the job's
//! input: rsync compares checksums with it, links the files that match into
//! the upload and sends the rest. An offer can therefore be incomplete,
//! outdated or removed at any time, and nothing makes it durable before use.
//!
//! A fetch works the other way round. The scheduler holds the result, but if
//! the job ran on the fetching host, its worker passes the client the files
//! of its own copy. Again rsync checks them against the scheduler's copy and
//! sends the rest. Anyone on the host can reach the socket, so the client
//! must name a grant, which it receives through the scheduler.
//!
//! The scheduler also has something to go by when a client submits the same
//! directory again. It sets the inputs of the last job from there aside for the
//! new upload, as if they had been offered.
use std::error::Error;
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File, FileTimes, OpenOptions, Permissions};
use std::io::{self, Read};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::keeper::{receive, send};
use crate::{queue, transfer};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Where the worker on this host takes offers.
const SOCKET: &str = "/run/compute-offer";
/// The file in a finished job's directory that holds its unused grant.
const GRANT: &str = "grant";
/// How long the local worker may leave a fetch waiting.
const PATIENCE: Duration = Duration::from_secs(30);
/// How much to copy between checks of the free space.
const CHUNK: u64 = 1 << 30;

/// The worker's copy of an offer, or of one claimed for the upload KEY.
fn held(root: &Path, key: &str) -> PathBuf {
    root.join(format!(".offer-{key}"))
}

/// Whether NAME, in the queue's directory, is an offer or part of one.
pub fn is_offer(name: &str) -> bool {
    name.strip_prefix(".offer-")
        .map(|key| key.strip_suffix(".partial").unwrap_or(key))
        .is_some_and(|key| crate::scheduler::token(key).is_ok())
}

/// An offer on its way to the local worker.
pub struct Offer {
    key: String,
    started: Instant,
    outcome: mpsc::Receiver<io::Result<bool>>,
}

/// Start offering INPUT to the worker on this host, if there is one and a
/// job for TARGET may run there.
pub fn start(input: &Path, target: &str) -> Option<Offer> {
    let host = fs::read_to_string("/proc/sys/kernel/hostname").ok()?;
    if target != "auto" && target != host.trim() {
        return None;
    }
    let socket = UnixStream::connect(SOCKET).ok()?;
    let key = transfer::upload_token().ok()?;
    let (sender, outcome) = mpsc::channel();
    let (input, name) = (input.to_owned(), key.clone());
    std::thread::spawn(move || {
        let _ = sender.send(give(&socket, &name, &input));
    });
    Some(Offer {
        key,
        started: Instant::now(),
        outcome,
    })
}

impl Offer {
    /// Once the input has reached the scheduler, return the offer's key if
    /// the worker took it. Never wait much longer than the upload took. If
    /// this gives up, the worker discards the offer once this process exits.
    pub fn settle(self) -> Option<String> {
        let patience = self.started.elapsed() + Duration::from_secs(10);
        match self.outcome.recv_timeout(patience) {
            Ok(Ok(true)) => return Some(self.key),
            Ok(Ok(false)) => {}
            Ok(Err(err)) => {
                eprintln!("compute: could not hand the input to the local worker: {err}");
            }
            Err(_) => eprintln!("compute: the local worker is slow to take the input, going on"),
        }
        None
    }
}

// Offer the files below INPUT, and say whether the worker took them.
fn give(socket: &UnixStream, key: &str, input: &Path) -> io::Result<bool> {
    let input = input.canonicalize()?;
    let size = crate::jobs::size(&input).to_string();
    send(socket, &[b"offer", key.as_bytes(), size.as_bytes()], &[])?;
    if !answered(socket, b"ready")? {
        return Ok(false);
    }
    give_files(socket, &input)?;
    send(socket, &[b"done"], &[])?;
    answered(socket, b"kept")
}

fn answered(socket: &UnixStream, expected: &[u8]) -> io::Result<bool> {
    match receive(socket)? {
        Some((fields, _)) if fields == [expected] => Ok(true),
        Some((fields, _)) if fields == [b"refused"] => Ok(false),
        _ => Err(io::Error::other("it gave up, see its journal")),
    }
}

// rsync brings directories and symlinks anyway, so only files are worth it.
// Only one directory is open at a time, however deep they go.
fn give_files(socket: &UnixStream, tree: &Path) -> io::Result<()> {
    let mut dirs = vec![PathBuf::new()];
    while let Some(below) = dirs.pop() {
        for entry in fs::read_dir(tree.join(&below))? {
            let entry = entry?;
            let path = below.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_dir() {
                dirs.push(path);
            } else if kind.is_file() {
                let file = queue::open_job_file(&tree.join(&path), OpenOptions::new().read(true))?;
                send(
                    socket,
                    &[b"file", path.as_os_str().as_bytes()],
                    &[file.as_fd()],
                )?;
            }
        }
    }
    Ok(())
}

/// Serve the client connected to standard input.
pub fn serve() -> Result<()> {
    let socket = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    answer(&queue::root(), &socket)
}

fn answer(root: &Path, socket: &UnixStream) -> Result<()> {
    let Some((fields, _)) = receive(socket)? else {
        return Ok(());
    };
    let fields = fields
        .iter()
        .map(|field| std::str::from_utf8(field))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    match fields.as_slice() {
        ["offer", key, size] => take(root, socket, key, size.parse()?),
        ["fetch", id, grant] => hand_back(root, socket, id, grant),
        _ => Err("invalid request".into()),
    }
}

// Take the offer KEY, of SIZE bytes.
fn take(root: &Path, socket: &UnixStream, key: &str, size: u64) -> Result<()> {
    let key = crate::scheduler::token(key)?;
    // Reclaim removes offers only while holding this exclusively.
    let lock = crate::reclaim::upload_lock(root)?;
    lock.lock_shared()?;
    // Someone who paused or drains the worker wants no more of its work.
    let paused = queue::draining(root) || queue::pause_cause(root).as_deref() == Some("manual");
    let (stored, available) = (stored(root)?, crate::storage::vacant(root)?);
    if paused || !fits(size, stored, available) {
        eprintln!(
            "compute: declined an input of {size} bytes, {}",
            if paused {
                "since the worker is paused".into()
            } else {
                format!("with {stored} bytes of others and {available} bytes available")
            }
        );
        send(socket, &[b"refused"], &[])?;
        return Ok(());
    }
    let partial = root.join(format!(".offer-{key}.partial"));
    fs::create_dir(&partial)?;
    let taken = send(socket, &[b"ready"], &[])
        .map_err(Into::into)
        .and_then(|()| take_files(root, &partial, socket, size))
        .and_then(|()| Ok(fs::rename(&partial, held(root, key))?));
    if let Err(err) = taken {
        crate::btrfs::remove(&partial)?;
        return Err(err);
    }
    send(socket, &[b"kept"], &[])?;
    Ok(())
}

// The space that offers use already.
fn stored(root: &Path) -> io::Result<u64> {
    let mut bytes = 0u64;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_name().to_str().is_some_and(is_offer) {
            bytes = bytes.saturating_add(crate::jobs::size(&entry.path()));
        }
    }
    Ok(bytes)
}

// Offers may use a quarter of the space that jobs could have without them,
// so that they never keep a job from this worker for long.
fn fits(size: u64, stored: u64, available: u64) -> bool {
    stored.saturating_add(size) <= available.saturating_add(stored) / 4
}

fn take_files(root: &Path, tree: &Path, socket: &UnixStream, size: u64) -> Result<()> {
    let mut left = size;
    let mut unchecked = 0;
    loop {
        let Some((fields, files)) = receive(socket)? else {
            return Err("the client left before it had passed every file".into());
        };
        match (fields.as_slice(), <[OwnedFd; 1]>::try_from(files)) {
            ([verb], _) if verb == b"done" => return Ok(()),
            ([verb, path], Ok([file])) if verb == b"file" => {
                let path = Path::new(OsStr::from_bytes(path));
                let copied = copy_file(root, tree, path, file.into(), left, &mut unchecked)?;
                left -= copied;
            }
            _ => return Err("invalid offer".into()),
        }
    }
}

/// Whether PATH names something below the directory that it is joined to.
fn is_below(path: &Path) -> bool {
    path.file_name().is_some()
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

// Copy SOURCE to PATH below TREE, which holds only what this process wrote,
// with the permissions and time that rsync would give it. Return its size,
// at most LEFT.
fn copy_file(
    root: &Path,
    tree: &Path,
    path: &Path,
    source: File,
    left: u64,
    unchecked: &mut u64,
) -> Result<u64> {
    if !is_below(path) {
        return Err("invalid path in an offer".into());
    }
    let meta = source.metadata()?;
    if !meta.is_file() {
        return Err("an offer holds only regular files".into());
    }
    let target = tree.join(path);
    fs::create_dir_all(target.parent().unwrap_or(tree))?;
    let copy = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&target)?;
    let mut copied = 0;
    loop {
        // The kernel shares the blocks where the filesystem can.
        let count = io::copy(&mut (&source).take(CHUNK), &mut &copy)?;
        copied += count;
        if copied > left {
            return Err("the input grew while it was offered".into());
        }
        *unchecked += count;
        if *unchecked >= CHUNK {
            *unchecked = 0;
            crate::storage::check(root, 0)?;
        }
        if count == 0 {
            break;
        }
    }
    copy.set_permissions(Permissions::from_mode(meta.permissions().mode() & 0o777))?;
    copy.set_times(FileTimes::new().set_modified(meta.modified()?))?;
    Ok(copied)
}

/// On the scheduler, what the inputs of a job were copied from, as `source`
/// names it.
pub const SOURCE: &str = "input_source";

/// Comes before that name when a client submits a job.
pub const FROM: &str = "from=";

/// A name for the directory INPUT on this host, which tells the scheduler
/// that two submissions may resemble each other. It reveals nothing else, and
/// a client that names a directory otherwise only sends all of it again.
pub fn source(input: &Path) -> Option<String> {
    let host = fs::read_to_string("/proc/sys/kernel/hostname").ok()?;
    Some(name_of(host.trim(), &input.canonicalize().ok()?))
}

// The scheduler keeps this name, so another one for the same directory would
// make it send everything again.
fn name_of(host: &str, path: &Path) -> String {
    let key = [host.as_bytes(), path.as_os_str().as_bytes()].join(&0);
    format!("{:016x}", crate::history::stable_hash(&key))
}

/// Whether NAME could come from `source`.
pub fn is_source(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The last job on this scheduler whose inputs came from SOURCE and are still
/// here, and those inputs.
pub fn latest(root: &Path, source: &str) -> io::Result<Option<(PathBuf, PathBuf)>> {
    if !is_source(source) {
        return Ok(None);
    }
    let jobs = queue::ids(root)?.into_iter().rev().map(|id| root.join(id));
    Ok(jobs
        .filter(|dir| crate::jobs::read(dir, SOURCE) == source)
        .find_map(|dir| crate::scheduler::inputs(&dir).map(|tree| (dir, tree))))
}

/// Set inputs that resemble the upload KEY aside for it, so that rsync links the
/// files which are still the same. On the scheduler, NAME is the source of the
/// upload, and nobody changes the last inputs from there in place. On a worker,
/// NAME is the origin of inputs that it keeps, and the job may change what it
/// gets, so copy them. The upload takes BYTES of the FREE space. Returns
/// whether there are any.
pub fn set_aside(root: &Path, name: &str, key: &str, bytes: u64, free: u64) -> Result<bool> {
    let key = crate::scheduler::token(key)?;
    let lock = crate::reclaim::upload_lock(root)?;
    lock.lock_shared()?;
    let scheduling = queue::scheduling();
    let tree = if scheduling {
        latest(root, name)?.map(|(_, tree)| tree)
    } else {
        transfer::kept(name)
    };
    let Some(tree) = tree else {
        return Ok(false);
    };
    let basis = held(root, key);
    if basis.symlink_metadata().is_ok() {
        return Err("upload already has an offer".into());
    }
    // A copy can cost more than it spares, so most of it must be of use.
    if !scheduling && crate::jobs::size(&tree) / 2 > bytes {
        return Ok(false);
    }
    let copied = if scheduling {
        // The job may be cleaned meanwhile, and then this fails.
        crate::btrfs::link_tree(&tree, &basis)
    } else {
        // rsync syncs only the files it receives.
        crate::btrfs::copy_tree_within(&tree, &basis, free.saturating_sub(bytes))
            .and_then(|()| transfer::sync(&basis))
    };
    if let Err(err) = copied {
        if basis.symlink_metadata().is_ok() {
            crate::btrfs::remove(&basis)?;
        }
        return Err(err.into());
    }
    Ok(true)
}

/// Whether the upload KEY had files to go by.
pub fn based(key: &str) -> bool {
    crate::scheduler::token(key)
        .is_ok_and(|key| held(&queue::root(), key).symlink_metadata().is_ok())
}

/// The directory whose files rsync may link into the upload KEY, relative to
/// that upload.
pub fn basis(key: &str) -> String {
    format!("../.offer-{key}")
}

/// Claim the offer OFFER for the upload KEY. Fails if this worker holds no
/// such offer. Only one upload can link its files, since a job may later
/// change them in place.
pub fn claim(offer: &str, key: &str) -> Result<()> {
    let offer = crate::scheduler::token(offer)?;
    let key = crate::scheduler::token(key)?;
    let root = queue::root();
    let lock = crate::reclaim::upload_lock(&root)?;
    lock.lock_shared()?;
    let (offered, claimed) = (held(&root, offer), held(&root, key));
    if !offered.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Err("no such offer".into());
    }
    if claimed.symlink_metadata().is_ok() {
        return Err("upload already has an offer".into());
    }
    // rsync syncs only the files it receives.
    transfer::sync(&offered)?;
    fs::rename(offered, claimed)?;
    Ok(())
}

/// Remove the offer claimed for the upload KEY, if any.
pub fn discard(key: &str) -> Result<()> {
    let key = crate::scheduler::token(key)?;
    let claimed = held(&queue::root(), key);
    if claimed.symlink_metadata().is_ok() {
        crate::btrfs::remove(&claimed)?;
    }
    Ok(())
}

/// On the worker, let whoever names the returned grant read the result of
/// job ID once. It must not appear in a command line, which every user of
/// the host can see.
pub fn grant(root: &Path, id: &str) -> Result<String> {
    let dir = root.join(id);
    let _lock = crate::jobs::finished(&dir)?;
    let grant = transfer::upload_token()?;
    queue::publish(&dir, GRANT, grant.as_bytes())?;
    Ok(grant)
}

// Pass the files in the working tree of job ID to a client that names its
// GRANT.
fn hand_back(root: &Path, socket: &UnixStream, id: &str, grant: &str) -> Result<()> {
    let grant = crate::scheduler::token(grant)?;
    if !queue::is_id(id) {
        return Err("invalid job ID".into());
    }
    let dir = root.join(id);
    let granted = || crate::jobs::read(&dir, GRANT) == grant;
    if !granted() {
        send(socket, &[b"refused"], &[])?;
        return Err("a client asked for a result without a grant".into());
    }
    // Nothing removes the tree while this is locked.
    let lock = crate::jobs::finished(&dir)?;
    // Another client may have used the grant meanwhile.
    if !granted() {
        send(socket, &[b"refused"], &[])?;
        return Ok(());
    }
    fs::remove_file(dir.join(GRANT))?;
    // The job may have replaced its tree with a symlink. It has ended, so
    // nothing changes the tree any more.
    let work = dir.join("work");
    if !work.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        send(socket, &[b"refused"], &[])?;
        return Ok(());
    }
    send(socket, &[b"ready"], &[])?;
    give_files(socket, &work)?;
    // The client may clean the job as soon as it has everything.
    drop(lock);
    send(socket, &[b"done"], &[])?;
    Ok(())
}

/// If job ID ran on this host, copy the files of its result from the local
/// worker into a new directory in DEST, and return that. They amount to SIZE
/// bytes on the scheduler SCHEDULER. The copy may differ from the result, so
/// check it against the scheduler's.
pub fn fetch(scheduler: &OsStr, id: &str, dest: &Path, size: u64) -> Option<PathBuf> {
    if !Path::new(SOCKET).exists() {
        return None;
    }
    let host = fs::read_to_string("/proc/sys/kernel/hostname").ok()?;
    // This fails if the job ran elsewhere, its worker has removed its copy
    // or either host predates grants.
    let reply = crate::client::on_scheduler(scheduler, "grant")
        .args([id, host.trim()])
        .output()
        .ok()?;
    let grant = std::str::from_utf8(&reply.stdout).ok()?.trim();
    if !reply.status.success() || crate::scheduler::token(grant).is_err() {
        return None;
    }
    let tree = dest.join(format!(".compute-{}", transfer::upload_token().ok()?));
    let taken = UnixStream::connect(SOCKET)
        .map_err(Into::into)
        .and_then(|socket| take_back(&socket, id, grant, &tree, size));
    match taken {
        Ok(true) => return Some(tree),
        Ok(false) => {}
        Err(err) => eprintln!("compute: could not copy from the local worker: {err}"),
    }
    let _ = crate::btrfs::remove(&tree);
    None
}

// Copy the files of the result of job ID into the new directory TREE, and
// say whether the worker had them.
fn take_back(socket: &UnixStream, id: &str, grant: &str, tree: &Path, size: u64) -> Result<bool> {
    socket.set_read_timeout(Some(PATIENCE))?;
    send(socket, &[b"fetch", id.as_bytes(), grant.as_bytes()], &[])?;
    if !answered(socket, b"ready")? {
        return Ok(false);
    }
    // Directories do not keep their permissions here, so let nobody else in.
    DirBuilder::new().mode(0o700).create(tree)?;
    take_files(tree, tree, socket, size)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, symlink};

    const KEY: &str = "0123456789abcdef0123456789abcdef";

    // A queue and an input directory for the test NAME.
    fn scratch(name: &str) -> (PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("compute-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (root, input) = (base.join("queue"), base.join("input"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(input.join("nested/deep")).unwrap();
        (root, input)
    }

    fn offer(root: &Path, client: impl FnOnce(UnixStream) + Send + 'static) -> Result<()> {
        let (near, far) = UnixStream::pair().unwrap();
        let client = std::thread::spawn(move || client(near));
        let taken = answer(root, &far);
        drop(far);
        client.join().unwrap();
        taken
    }

    #[test]
    fn a_directory_keeps_its_name_in_every_build() {
        let project = Path::new("/home/alice/project");
        let name = name_of("laptop", project);
        // Do not adapt this to a change: schedulers know directories by it.
        assert_eq!(name, "5a220b9b23514f9e");
        assert!(is_source(&name));
        assert_ne!(name_of("lapto", Path::new("p/home/alice/project")), name);
        assert_ne!(name_of("desktop", project), name);
    }

    #[test]
    fn an_offer_holds_the_files_as_rsync_would_send_them() {
        let (root, input) = scratch("offer");
        fs::write(input.join("run"), "#!/bin/sh").unwrap();
        fs::set_permissions(input.join("run"), Permissions::from_mode(0o750)).unwrap();
        fs::write(input.join("nested/deep/data"), vec![7; 300_000]).unwrap();
        fs::write(input.join("empty"), "").unwrap();
        symlink("/etc/passwd", input.join("link")).unwrap();
        let source = input.clone();
        offer(&root, move |socket| {
            assert!(give(&socket, KEY, &source).unwrap());
        })
        .unwrap();
        let tree = held(&root, KEY);
        for name in ["run", "nested/deep/data", "empty"] {
            assert_eq!(
                fs::read(tree.join(name)).unwrap(),
                fs::read(input.join(name)).unwrap()
            );
            let [copy, original] = [&tree, &input].map(|dir| dir.join(name).metadata().unwrap());
            assert_eq!(copy.mode(), original.mode());
            assert_eq!(copy.modified().unwrap(), original.modified().unwrap());
        }
        assert!(tree.join("link").symlink_metadata().is_err());
        assert!(!root.join(format!(".offer-{KEY}.partial")).exists());
        fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    #[test]
    fn an_offer_holds_files_at_any_depth() {
        let (root, input) = scratch("offer-depth");
        // More levels than most processes may have open files.
        let bottom = Path::new(&"d/".repeat(1500)).join("data");
        fs::create_dir_all(input.join(&bottom).parent().unwrap()).unwrap();
        fs::write(input.join(&bottom), "deep").unwrap();
        let source = input.clone();
        offer(&root, move |socket| {
            assert!(give(&socket, KEY, &source).unwrap());
        })
        .unwrap();
        let held = fs::read_to_string(held(&root, KEY).join(&bottom)).unwrap();
        crate::btrfs::remove(root.parent().unwrap()).unwrap();
        assert_eq!(held, "deep");
    }

    #[test]
    fn an_offer_cannot_leave_its_directory_or_stay_partial() {
        let (root, input) = scratch("offer-escape");
        fs::write(input.join("data"), "data").unwrap();
        let source = input.join("data");
        for path in ["../escape", "/tmp/escape", "", ".", "a/../../escape"] {
            let source = source.clone();
            let refused = offer(&root, move |socket| {
                send(&socket, &[b"offer", KEY.as_bytes(), b"4"], &[]).unwrap();
                assert!(answered(&socket, b"ready").unwrap());
                let file = File::open(&source).unwrap();
                send(&socket, &[b"file", path.as_bytes()], &[file.as_fd()]).unwrap();
                assert!(answered(&socket, b"kept").is_err());
            });
            assert!(refused.is_err(), "{path}");
        }
        // Neither a client that leaves early nor one that passes more than
        // it announced or something other than a file leaves anything behind.
        for (size, path) in [("4", None), ("3", Some(source)), ("4", Some(input.clone()))] {
            let refused = offer(&root, move |socket| {
                send(&socket, &[b"offer", KEY.as_bytes(), size.as_bytes()], &[]).unwrap();
                assert!(answered(&socket, b"ready").unwrap());
                if let Some(path) = path {
                    let file = File::open(path).unwrap();
                    send(&socket, &[b"file", b"data"], &[file.as_fd()]).unwrap();
                    assert!(answered(&socket, b"kept").is_err());
                }
            });
            assert!(refused.is_err());
        }
        assert_eq!(
            fs::read_dir(&root)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect::<Vec<_>>(),
            [".uploads.lock"]
        );
        fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_grant_hands_back_one_result_once() {
        const ID: &str = "q-01797914845536547937";
        let (root, dest) = scratch("grant");
        let dir = root.join(ID);
        fs::create_dir_all(dir.join("work/nested")).unwrap();
        fs::write(dir.join("work/nested/output"), "output").unwrap();
        fs::write(dir.join("work/run"), "run").unwrap();
        symlink("/etc/passwd", dir.join("work/link")).unwrap();
        fs::write(dir.join("command"), "").unwrap();
        assert!(grant(&root, ID).is_err(), "the job has not finished");
        fs::write(dir.join("result"), "completed").unwrap();
        let fetch = |key: &str, name: &str, size| {
            let (tree, key) = (dest.join(name), key.to_owned());
            let (sender, taken) = mpsc::channel();
            let answered = offer(&root, move |socket| {
                let taken = take_back(&socket, ID, &key, &tree, size);
                sender.send(taken.map_err(|err| err.to_string())).unwrap();
            });
            (answered.is_ok(), taken.recv().unwrap())
        };
        assert_eq!(fetch(KEY, "none", 9), (false, Ok(false)));
        let key = grant(&root, ID).unwrap();
        // A wrong guess does not use the grant up.
        assert_eq!(fetch(KEY, "guess", 9), (false, Ok(false)));
        assert_eq!(fetch(&key, "tree", 9), (true, Ok(true)));
        assert_eq!(fetch(&key, "again", 9), (false, Ok(false)));
        let tree = dest.join("tree");
        assert_eq!(fs::read(tree.join("nested/output")).unwrap(), b"output");
        assert_eq!(fs::read(tree.join("run")).unwrap(), b"run");
        assert!(tree.join("link").symlink_metadata().is_err());
        // Other users cannot read a private directory's files meanwhile.
        let mode = tree.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        // The worker's copy cannot take more space than the result needs.
        let key = grant(&root, ID).unwrap();
        assert!(fetch(&key, "large", 8).1.is_err());
        // A job can leave a symlink in place of its tree.
        fs::remove_dir_all(dir.join("work")).unwrap();
        symlink("/etc", dir.join("work")).unwrap();
        let key = grant(&root, ID).unwrap();
        assert_eq!(fetch(&key, "followed", 9), (true, Ok(false)));
        fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    #[test]
    fn offers_leave_most_of_the_free_space_to_jobs() {
        assert!(fits(25, 0, 100));
        assert!(!fits(26, 0, 100));
        assert!(fits(5, 20, 80));
        assert!(!fits(6, 20, 80));
        assert!(fits(0, 0, 0));
        assert!(!fits(1, 0, 0));
        assert!(is_offer(&format!(".offer-{KEY}")) && is_offer(&format!(".offer-{KEY}.partial")));
        assert!(!is_offer(".offer-x") && !is_offer(&format!(".upload-{KEY}")));
    }
}
