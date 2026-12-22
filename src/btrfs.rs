//! Native snapshots are opt-in. Keep supporting old, ordinary work directories.
use std::{
    fs, io,
    os::unix::{fs::MetadataExt, process::CommandExt},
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
    if let Some(group) = crate::resources::policy("qgroup").filter(|s| !s.is_empty()) {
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
