//! Prefer native snapshots where supported. Keep supporting old, ordinary work directories.
use std::{
    fs::{self, File},
    io,
    os::{
        fd::AsRawFd,
        unix::{fs::MetadataExt, process::CommandExt},
    },
    path::Path,
    process::Command,
};

fn run(cmd: &mut Command) -> io::Result<()> {
    // SAFETY: drop privileged worker capabilities before executing any helper.
    unsafe {
        cmd.pre_exec(crate::caps::drop_all);
    }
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
        fs::remove_dir_all(source)?;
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
    // SAFETY: only syscalls before exec.
    unsafe {
        cmd.pre_exec(crate::caps::drop_all);
    }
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

// Called only for inactive trees under the job lock or private snapshot
// slots. Never descend into a symlink or try to unlink read-only contents.
pub fn remove(path: &Path) -> io::Result<()> {
    if path.is_symlink() {
        return fs::remove_file(path);
    }
    if native(path)? {
        // With user_subvol_rm_allowed, deletion still requires write access
        // on the retired subvolume. Never change the published snapshot.
        if run(subvolume().arg("delete").arg(path)).is_err() {
            run(btrfs()
                .args(["property", "set", "-ts"])
                .arg(path)
                .args(["ro", "false"]))?;
            run(subvolume().arg("delete").arg(path))?;
        }
        return Ok(());
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            remove(&entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    fs::remove_dir(path)
}

// Check the exact mount before creating anything we may be unable to remove.
fn deletable(root: &Path) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    let fd = fs::File::open(root)?;
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd()))?;
    let id = info
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .ok_or_else(|| io::Error::other("unknown mount"))?
        .trim();
    Ok(fs::read_to_string("/proc/self/mountinfo")?
        .lines()
        .any(|line| {
            line.split_whitespace().next() == Some(id)
                && line.split_once(" - btrfs ").is_some_and(|(_, tail)| {
                    tail.split_whitespace().nth(1).is_some_and(|options| {
                        options
                            .split(',')
                            .any(|option| option == "user_subvol_rm_allowed")
                    })
                })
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
    copy_tree_in(None, source, target)
}

// Copy SOURCE, relative to the directory INSIDE if given, to TARGET.
fn copy_tree_in(inside: Option<&str>, source: &Path, target: &Path) -> io::Result<()> {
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
    crate::storage::check(target.parent().unwrap(), size)?;
    copy("--reflink=never")
}

/// Copy the open directory SOURCE to TARGET without looking up its path
/// again, since a job may have replaced that path with a symlink since.
/// A Btrfs subvolume becomes an atomic read-only snapshot. Other trees are
/// copied file by file.
pub fn freeze(source: &File, target: &Path) -> io::Result<()> {
    let meta = source.metadata()?;
    if !meta.is_dir() {
        return Err(io::Error::other("not a directory"));
    }
    // Each helper starts inside the directory through its inherited handle.
    let inside = format!("/proc/self/fd/{}", source.as_raw_fd());
    let mut stat = Command::new("stat");
    stat.current_dir(&inside).args(["-f", "-c", "%T", "."]);
    // SAFETY: only syscalls before exec.
    unsafe {
        stat.pre_exec(crate::caps::drop_all);
    }
    let native = meta.ino() == 256 && stat.output()?.stdout.trim_ascii() == b"btrfs";
    if native {
        let mut cmd = subvolume();
        cmd.current_dir(&inside).args(["snapshot", "-r"]);
        return run(inherit(&mut cmd).arg(".").arg(target));
    }
    copy_tree_in(Some(&inside), Path::new("./."), target)
}

#[cfg(test)]
mod tests {
    use super::*;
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
