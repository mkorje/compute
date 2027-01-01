//! Prefer native snapshots where supported. Keep supporting old, ordinary work directories.
use std::{
    ffi::{CStr, CString, OsStr, c_char, c_int, c_long, c_ulong},
    fs::{self, File},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
        },
    },
    path::Path,
    process::Command,
};

use crate::sys::{O_CLOEXEC, O_NOFOLLOW, O_PATH, ioctl, openat};

unsafe extern "C" {
    fn fstatfs(fd: c_int, filesystem: *mut c_long) -> c_int;
    fn unlinkat(dir: c_int, path: *const c_char, flags: c_int) -> c_int;
    fn renameat(from: c_int, old: *const c_char, to: c_int, new: *const c_char) -> c_int;
}

const AT_REMOVEDIR: c_int = 0x200;
/// More than a struct statfs holds, which begins with the filesystem's type.
const STATFS_WORDS: usize = 32;
const BTRFS_SUPER_MAGIC: c_long = 0x9123_683e;
const BTRFS_IOC_SUBVOL_GETFLAGS: c_ulong = 0x8008_9419;
const BTRFS_IOC_SUBVOL_SETFLAGS: c_ulong = 0x4008_941a;
const BTRFS_SUBVOL_RDONLY: u64 = 1 << 1;

/// How many levels of a tree to remove at once, each of which takes two
/// descriptors.
const LEVELS: usize = 32;

fn run(cmd: &mut Command) -> io::Result<()> {
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "{cmd:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    Ok(())
}

fn btrfs() -> Command {
    Command::new(std::env::var_os("COMPUTE_BTRFS").unwrap_or_else(|| "btrfs".into()))
}

fn subvolume() -> Command {
    let mut cmd = btrfs();
    cmd.arg("subvolume");
    cmd
}

fn inherit(cmd: &mut Command) -> &mut Command {
    if !crate::queue::scheduling()
        && let Some(group) = crate::resources::policy("qgroup").filter(|s| !s.is_empty())
    {
        cmd.arg("-i").arg(group);
    }
    cmd
}

pub fn create(work: &Path, input: Option<&Path>) -> io::Result<()> {
    run(inherit(subvolume().arg("create")).arg(work))?;
    if let Some(source) = input {
        run(Command::new("cp")
            .args(["-a", "--reflink=always", "--"])
            .arg(source.join("."))
            .arg(work))?;
        remove(source)?;
    }
    Ok(())
}

// Inode 256 identifies a subvolume root only on Btrfs.
pub fn native(path: &Path) -> io::Result<bool> {
    let meta = path.symlink_metadata()?;
    if !meta.is_dir() || meta.ino() != 256 {
        return Ok(false);
    }
    let mut cmd = Command::new("stat");
    let out = cmd.args(["-f", "-c", "%T", "--"]).arg(path).output()?;
    if !out.status.success() {
        return Err(io::Error::other("cannot identify filesystem"));
    }
    Ok(out.stdout.trim_ascii() == b"btrfs")
}

pub fn snapshot(source: &Path, target: &Path, readonly: bool) -> io::Result<()> {
    let mut cmd = subvolume();
    cmd.arg("snapshot");
    if readonly {
        cmd.arg("-r");
    }
    run(inherit(&mut cmd).arg(source).arg(target))
}

/// Where a helper finds the open directory DIR: a child process changes
/// into this between fork and exec, while it still shares the descriptor.
fn inside(dir: &File) -> String {
    format!("/proc/self/fd/{}", dir.as_raw_fd())
}

fn unlink_at(dir: &File, name: &CStr, flags: c_int) -> io::Result<()> {
    // SAFETY: DIR is open and NAME is a C string.
    if unsafe { unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

// Open the directory NAME in DIR to remove what is in it, failing if it is
// anything else, such as a symlink that replaced it.
fn open_dir_at(dir: &File, name: &CStr) -> io::Result<File> {
    // SAFETY: DIR is open, NAME is a C string, and these flags take no mode.
    let fd = unsafe {
        openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            O_PATH | O_NOFOLLOW | O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new descriptor that nothing else owns.
    let opened = unsafe { File::from_raw_fd(fd) };
    if !opened.metadata()?.is_dir() {
        return Err(io::Error::other(format!(
            "{} changed while it was being removed",
            name.to_string_lossy()
        )));
    }
    // A read-only snapshot refuses this. Whatever needs it fails and says why.
    let _ = unseal(&opened);
    Ok(opened)
}

// Let the user list, change and move DIR, which a job may have forbidden even
// to its own user.
fn unseal(dir: &File) -> io::Result<()> {
    grant(dir, 0o700)
}

// Add BITS to the mode of the open FILE, which can be only a path.
fn grant(file: &File, bits: u32) -> io::Result<()> {
    let mode = file.metadata()?.mode();
    if mode & bits == bits {
        return Ok(());
    }
    fs::set_permissions(inside(file), fs::Permissions::from_mode(mode | bits))
}

/// Give the user back the permissions BITS for PATH, which a job may have taken
/// away even from its own user. Refuses a symlink.
pub fn permit(path: &Path, bits: u32) -> io::Result<()> {
    let file = File::options()
        .read(true)
        .custom_flags(O_PATH | O_NOFOLLOW)
        .open(path)?;
    if file.metadata()?.is_symlink() {
        return Err(io::Error::other(format!("{} is a symlink", path.display())));
    }
    grant(&file, bits)
}

/// Move the directory SOURCE to TARGET, which is in another directory. That
/// changes SOURCE too, so it takes permission to write there, which a job may
/// have given up.
pub fn move_dir(source: &Path, target: &Path) -> io::Result<()> {
    let mode = source.symlink_metadata()?.permissions();
    permit(source, 0o700)?;
    fs::rename(source, target)?;
    // Only the owner may set a mode, even the same one.
    if mode.mode() & 0o700 != 0o700 {
        fs::set_permissions(target, mode)?;
    }
    Ok(())
}

// Move the directory NAME in DIR up into TOP, whose contents all go. MOVED
// counts such moves to find a name that is free.
fn lift(dir: &File, name: &CStr, top: &File, moved: &mut usize) -> io::Result<()> {
    loop {
        *moved += 1;
        let free = CString::new(format!(".removed-{moved}"))?;
        // SAFETY: both directories are open and both names are C strings.
        let done = unsafe {
            renameat(
                dir.as_raw_fd(),
                name.as_ptr(),
                top.as_raw_fd(),
                free.as_ptr(),
            )
        };
        if done == 0 {
            return Ok(());
        }
        // The job, or a removal that was interrupted, may have left this name.
        let err = io::Error::last_os_error();
        if !matches!(
            err.kind(),
            io::ErrorKind::AlreadyExists
                | io::ErrorKind::DirectoryNotEmpty
                | io::ErrorKind::NotADirectory
        ) {
            return Err(err);
        }
    }
}

/// Remove PATH and everything below it. A running job can replace any
/// directory in its own tree with a symlink at any moment, so after PATH's
/// parent, every step works relative to a directory already open, and
/// nothing below PATH is ever followed or opened except as a directory.
/// That also goes for the permissions of a directory that forbids removal.
/// The job also decides how deep its tree goes, so only a fixed number of
/// directories is ever open.
pub fn remove(path: &Path) -> io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other(format!("cannot remove {}", path.display())))?;
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    // The user may be allowed to change this directory, but not to list it.
    let parent = File::options()
        .read(true)
        .custom_flags(O_PATH)
        .open(parent)?;
    let name = CString::new(name.as_bytes())?;
    let Some(top) = enter(&parent, &name)? else {
        return Ok(());
    };
    let mut moved = 0;
    loop {
        let before = moved;
        for entry in fs::read_dir(inside(&top))? {
            remove_at(&top, &entry?.file_name(), LEVELS, &top, &mut moved)?;
        }
        if moved == before {
            return unlink_at(&parent, &name, AT_REMOVEDIR);
        }
    }
}

// Open the directory NAME in PARENT to empty it. Anything else is gone after
// this, as is a subvolume.
fn enter(parent: &File, name: &CStr) -> io::Result<Option<File>> {
    // Files, symlinks and FIFOs go without being opened.
    match unlink_at(parent, name, 0) {
        Err(err) if err.kind() == io::ErrorKind::IsADirectory => {}
        other => return other.map(|()| None),
    }
    let dir = open_dir_at(parent, name)?;
    if native_dir(&dir)? {
        return destroy(parent, name, dir).map(|()| None);
    }
    Ok(Some(dir))
}

// Remove NAME in PARENT with up to LEVELS of directories. Deeper ones move up
// into TOP, to be removed from there.
fn remove_at(
    parent: &File,
    name: &OsStr,
    levels: usize,
    top: &File,
    moved: &mut usize,
) -> io::Result<()> {
    let name = CString::new(name.as_bytes())?;
    let Some(dir) = enter(parent, &name)? else {
        return Ok(());
    };
    if levels == 0 {
        // An empty one can go from here.
        return match unlink_at(parent, &name, AT_REMOVEDIR) {
            Err(err) if err.kind() == io::ErrorKind::DirectoryNotEmpty => {
                lift(parent, &name, top, moved)
            }
            other => other,
        };
    }
    for entry in fs::read_dir(inside(&dir))? {
        remove_at(&dir, &entry?.file_name(), levels - 1, top, moved)?;
    }
    unlink_at(parent, &name, AT_REMOVEDIR)
}

// Delete the subvolume NAME in PARENT, open as SUBVOLUME_DIR. Deletion
// goes by name within PARENT, and the kernel refuses anything there but a
// subvolume.
fn destroy(parent: &File, name: &CStr, subvolume_dir: File) -> io::Result<()> {
    // A leading "./" keeps a name that starts with "-" from being an option.
    let relative = Path::new(".").join(OsStr::from_bytes(name.to_bytes()));
    let delete = || {
        run(subvolume()
            .current_dir(inside(parent))
            .arg("delete")
            .arg(&relative))
    };
    if delete().is_ok() {
        return Ok(());
    }
    // With user_subvol_rm_allowed, deletion still requires write access on
    // the retired subvolume. Callers never remove a published snapshot.
    make_writable(&subvolume_dir)?;
    unseal(&subvolume_dir)?;
    drop(subvolume_dir);
    delete()
}

// Let the snapshot open as SUBVOLUME be changed. Its mode cannot change before
// that, and may keep the user from entering it, as the btrfs program would.
fn make_writable(subvolume: &File) -> io::Result<()> {
    // The handle is only a path. Whoever could make the snapshot can read it.
    let dir = File::open(inside(subvolume))?;
    let mut flags = 0u64;
    // SAFETY: both pass a live integer of the size that the request names.
    unsafe {
        if ioctl(dir.as_raw_fd(), BTRFS_IOC_SUBVOL_GETFLAGS, &raw mut flags) < 0 {
            return Err(io::Error::last_os_error());
        }
        flags &= !BTRFS_SUBVOL_RDONLY;
        if ioctl(dir.as_raw_fd(), BTRFS_IOC_SUBVOL_SETFLAGS, &raw const flags) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Whether an ordinary user may remove subvolumes at ROOT. Check the exact mount
/// before creating anything we may be unable to remove.
pub fn deletable(root: &Path) -> io::Result<bool> {
    Ok(crate::storage::mount(root)?
        .split_once(" - btrfs ")
        .and_then(|(_, tail)| tail.split_whitespace().nth(1))
        .is_some_and(|options| {
            options
                .split(',')
                .any(|option| option == "user_subvol_rm_allowed")
        }))
}

// Called at allocation under the pending lock, in the submitting worker
// account. Probe on the actual queue mount, including quota inheritance.
pub fn use_native(root: &Path) -> io::Result<bool> {
    if !crate::queue::scheduling() {
        match crate::resources::policy("diskBackend").as_deref() {
            Some("btrfs") => return Ok(true),
            Some("auto") => {}
            _ => return Ok(false),
        }
    }
    if !deletable(root)? {
        return Ok(false);
    }
    let probe = root.join(".storage-probe");
    if probe.try_exists()? {
        remove(&probe)?;
    }
    fs::create_dir(&probe)?;
    let work = probe.join("work");
    let saved = probe.join("saved");
    let result = create(&work, None)
        .and_then(|_| snapshot(&work, &saved, true))
        .and_then(|_| snapshot(&saved, &probe.join("restore"), false));
    remove(&probe)?;
    if let Err(err) = result {
        eprintln!("compute: native probe failed, using ordinary workspace: {err}");
        return Ok(false);
    }
    Ok(true)
}

pub fn copy_tree(source: &Path, target: &Path) -> io::Result<()> {
    copy_tree_in(None, source, target, crate::storage::check_beside)
}

/// The same for the tree of a running job, which need not leave alone what
/// transfers under way have claimed.
pub fn copy_running(source: &Path, target: &Path) -> io::Result<()> {
    copy_tree_in(None, source, target, crate::storage::check)
}

/// The same, but a copy that shares no data has to fit into the ROOM there is.
pub fn copy_tree_within(source: &Path, target: &Path, room: u64) -> io::Result<()> {
    copy_tree_in(None, source, target, |_, size| {
        if size >= room {
            return Err(io::Error::other(format!("no room to copy {size} bytes")));
        }
        Ok(())
    })
}

// Copy SOURCE, relative to the directory INSIDE if given, to TARGET, if CHECK
// finds room there for a full copy.
fn copy_tree_in(
    inside: Option<&str>,
    source: &Path,
    target: &Path,
    check: impl Fn(&Path, u64) -> io::Result<()>,
) -> io::Result<()> {
    let policy = if crate::queue::scheduling() {
        None
    } else {
        crate::resources::policy("diskBackend")
    };
    let copy = |mode: &str| {
        let mut cp = Command::new("cp");
        if let Some(dir) = inside {
            cp.current_dir(dir);
        }
        run(cp.args(["-a", mode, "--"]).arg(source).arg(target))
    };
    if policy.as_deref() != Some("copy") {
        match copy("--reflink=always") {
            Ok(()) => return Ok(()),
            Err(err) if policy.as_deref() == Some("reflink") => return Err(err),
            Err(_) => {
                if target.try_exists()? {
                    remove(target)?;
                }
            }
        }
    }
    let size = match inside {
        Some(dir) => crate::jobs::size(&Path::new(dir).join(source)),
        None => crate::jobs::size(source),
    };
    check(target.parent().unwrap(), size)?;
    copy("--reflink=never")
}

/// Copy the tree SOURCE to a plain directory TARGET that shares its data.
pub fn reflink(source: &Path, target: &Path) -> io::Result<()> {
    let mut cp = Command::new("cp");
    run(cp
        .args(["-a", "--reflink=always", "--"])
        .arg(source)
        .arg(target))
}

/// Make TARGET a plain directory with the files of the tree SOURCE, which nobody
/// may change in place. They are links, or if SOURCE is a subvolume, which links
/// cannot leave, copies that share its data.
pub fn link_tree(source: &Path, target: &Path) -> io::Result<()> {
    if native(source)? {
        return reflink(source, target);
    }
    let mut cp = Command::new("cp");
    run(cp.args(["-al", "--"]).arg(source).arg(target))
}

/// Whether the open directory SOURCE is a Btrfs subvolume, which freeze
/// snapshots atomically.
pub fn native_dir(source: &File) -> io::Result<bool> {
    let meta = source.metadata()?;
    if !meta.is_dir() {
        return Err(io::Error::other("not a directory"));
    }
    if meta.ino() != 256 {
        return Ok(false);
    }
    // The user may not be allowed to enter it, as the stat program would.
    let mut filesystem = [0; STATFS_WORDS];
    // SAFETY: the array is larger than the C library's struct statfs.
    if unsafe { fstatfs(source.as_raw_fd(), filesystem.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(filesystem[0] == BTRFS_SUPER_MAGIC)
}

/// Copy the open directory SOURCE to TARGET without looking up its path
/// again, since a job may have replaced that path with a symlink since.
/// A Btrfs subvolume becomes an atomic read-only snapshot. Other trees are
/// copied file by file, so hold the job still first.
pub fn freeze(source: &File, target: &Path) -> io::Result<()> {
    // Each helper starts inside the directory through its inherited handle.
    if native_dir(source)? {
        let mut cmd = subvolume();
        cmd.current_dir(inside(source)).args(["snapshot", "-r"]);
        return run(inherit(&mut cmd).arg(".").arg(target));
    }
    let check = crate::storage::check_beside;
    copy_tree_in(Some(&inside(source)), Path::new("./."), target, check)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("compute-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn removal_never_follows_or_opens_what_a_job_planted() {
        let root = scratch("remove");
        let outside = root.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("record"), "kept").unwrap();
        let tree = root.join("tree");
        fs::create_dir_all(tree.join("a/b")).unwrap();
        fs::write(tree.join("a/b/file"), "x").unwrap();
        symlink(&outside, tree.join("a/link")).unwrap();
        symlink(outside.join("record"), tree.join("a/b/record")).unwrap();
        let fifo = tree.join("a/fifo");
        assert!(
            Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        // A symlink given as the tree itself goes, not what it names.
        symlink(&outside, root.join("named")).unwrap();
        remove(&root.join("named")).unwrap();
        remove(&tree).unwrap();
        let kept = fs::read_to_string(outside.join("record"));
        let gone = tree.symlink_metadata().is_err();
        remove(&root).unwrap();
        assert_eq!(kept.unwrap(), "kept");
        assert!(gone);
    }

    #[test]
    fn a_directory_swapped_for_a_symlink_is_not_entered() {
        let root = scratch("swapped");
        fs::create_dir(root.join("outside")).unwrap();
        fs::write(root.join("outside/record"), "kept").unwrap();
        // As if a job replaced the directory after removal found it.
        symlink("outside", root.join("generation")).unwrap();
        let parent = File::open(&root).unwrap();
        let entered = open_dir_at(&parent, c"generation");
        let kept = fs::read_to_string(root.join("outside/record"));
        remove(&root).unwrap();
        assert!(entered.is_err());
        assert_eq!(kept.unwrap(), "kept");
    }

    #[test]
    fn directories_that_forbid_removal_go_too() {
        let root = scratch("sealed");
        let tree = root.join("tree");
        // One that cannot be changed, listed or entered, and all of them.
        for mode in [0o555, 0o333, 0o666, 0o000] {
            let inner = tree.join(format!("{mode:o}/inner"));
            fs::create_dir_all(&inner).unwrap();
            fs::write(inner.join("file"), "x").unwrap();
            for dir in [&inner, inner.parent().unwrap()] {
                fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
            }
        }
        fs::set_permissions(&tree, fs::Permissions::from_mode(0o500)).unwrap();
        // The mode of what a symlink names stays.
        let outside = root.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o500)).unwrap();
        symlink(&outside, root.join("named")).unwrap();
        let entered = open_dir_at(&File::open(&root).unwrap(), c"named");
        let removed = remove(&tree);
        let kept = outside.metadata().unwrap().mode() & 0o777;
        remove(&root).unwrap();
        assert!(entered.is_err());
        removed.unwrap();
        assert_eq!(kept, 0o500);
    }

    #[test]
    fn a_read_only_snapshot_that_nobody_may_enter_goes_too() {
        let root = scratch("closed-snapshot");
        // Only Btrfs has snapshots, and users cannot always remove them.
        if deletable(&root).is_ok_and(|yes| yes) {
            let (work, saved) = (root.join("work"), root.join("saved"));
            create(&work, None).unwrap();
            for mode in [0o600, 0o400] {
                fs::set_permissions(&work, fs::Permissions::from_mode(mode)).unwrap();
                snapshot(&work, &saved, true).unwrap();
                remove(&saved).unwrap();
                assert!(!saved.exists());
            }
        }
        remove(&root).unwrap();
    }

    #[test]
    fn clone_preserves_source() {
        let root = std::env::temp_dir().join(format!("compute-copy-{}", std::process::id()));
        let source = root.join("source");
        let target = root.join("target");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("data"), "original").unwrap();
        copy_tree(&source, &target).unwrap();
        fs::write(target.join("data"), "changed").unwrap();
        assert_eq!(fs::read(source.join("data")).unwrap(), b"original");
        remove(&root).unwrap();
    }
}
