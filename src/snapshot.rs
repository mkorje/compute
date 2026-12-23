use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::Duration;

// Persist file data and directory entries before publishing the slot.
fn sync_tree(path: &Path) -> io::Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            sync_tree(&entry.path())?;
        } else if kind.is_file() {
            File::open(entry.path())?.sync_all()?;
        }
    }
    File::open(path)?.sync_all()
}

fn clone_tree(source: &Path, target: &Path, readonly: bool) -> io::Result<()> {
    if target.try_exists()? {
        crate::btrfs::remove(target)?;
    }
    if crate::btrfs::native(source)? {
        return crate::btrfs::snapshot(source, target, readonly);
    }
    crate::btrfs::copy_tree(source, target)
}

pub fn save_work(source: &Path, target: &Path) -> io::Result<()> {
    clone_tree(source, target, true)?;
    sync_tree(target)
}

pub fn restore_work(dir: &Path, work: &Path) -> io::Result<()> {
    let current = dir.join("current");
    let restored = dir.join("restored");
    clone_tree(&current.join("work"), &restored, false)?;
    let previous = dir.join("interrupted");
    if work.try_exists()? {
        if previous.try_exists()? {
            crate::btrfs::remove(&previous)?;
        }
        fs::rename(work, previous)?;
    }
    fs::rename(restored, work)?;
    File::open(work.parent().unwrap())?.sync_all()
}

/// Published in a DMTCP job's directory once a checkpoint spans several processes.
pub const MULTIPROCESS: &str = "multiprocess";

// DMTCP writes one image per process and renames each from a .temp file when complete.
fn images(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut images = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "dmtcp") {
            images.push(path);
        }
    }
    Ok(images)
}

pub fn single_image(dir: &Path) -> io::Result<PathBuf> {
    let mut images = images(dir)?;
    match images.len() {
        1 => Ok(images.remove(0)),
        0 => Err(io::Error::other("no checkpoint image")),
        n => Err(io::Error::other(format!(
            "found {n} process images, but compute restores only single-process DMTCP jobs"
        ))),
    }
}

/// Images DMTCP began in DIR but never completed. DMTCP ends a job whose
/// image it cannot finish writing, for example on a full disk.
pub fn partial_images(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut partial = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".dmtcp.temp"))
        {
            partial.push(path);
        }
    }
    Ok(partial)
}

/// Whether the DMTCP job checkpointing into DIR has saved more than one process.
/// The first time, record it and explain the consequences in the job's log.
/// Image names persist across checkpoints, so the answer never reverts.
pub fn several_processes(dir: &Path) -> bool {
    if dir.join(MULTIPROCESS).exists() {
        return true;
    }
    if !images(dir).is_ok_and(|images| images.len() > 1) {
        return false;
    }
    if let Err(err) = crate::queue::publish(dir, MULTIPROCESS, b"") {
        eprintln!("compute: cannot record a multi-process checkpoint: {err}");
    }
    eprintln!(
        "compute: the job now has more than one process, which compute cannot restore \
         from a DMTCP checkpoint. A pause keeps it in memory, and a stop or reboot may \
         lose its progress. Submit such jobs with --criu or --no-checkpoint."
    );
    true
}

// Only queue jobs have a managed work directory. Never roll back an arbitrary cwd.
pub struct Snapshots {
    dir: PathBuf,
    work: PathBuf,
    listener: UnixListener,
}

impl Snapshots {
    pub fn open(dir: &Path, work: PathBuf) -> io::Result<Self> {
        let path = dir.join("snapshot.sock");
        if path.try_exists()? {
            fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(path)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            dir: dir.into(),
            work,
            listener,
        })
    }

    fn save(dir: &Path, work: &Path) -> io::Result<()> {
        let current = dir.join("current");
        let next = if current.read_link().ok().as_deref() == Some(Path::new("a")) {
            "b"
        } else {
            "a"
        };
        let slot = dir.join(next);
        if slot.try_exists()? {
            crate::btrfs::remove(&slot)?;
        }
        fs::create_dir(&slot)?;
        let image = single_image(dir)?;
        fs::hard_link(&image, slot.join("image.dmtcp"))?;
        if let Err(err) = clone_tree(work, &slot.join("work"), true).and_then(|_| sync_tree(&slot))
        {
            let _ = crate::btrfs::remove(&slot);
            return Err(err);
        }
        let link = dir.join("next");
        if link.is_symlink() {
            fs::remove_file(&link)?;
        }
        symlink(next, &link)?;
        fs::rename(link, current)?;
        File::open(dir)?.sync_all()?;
        // Only retire the previous pair after the pointer is durable.
        let old = dir.join(if next == "a" { "b" } else { "a" });
        if old.exists()
            && let Err(err) = crate::btrfs::remove(&old)
        {
            eprintln!("compute: could not retire old checkpoint: {err}");
        }
        Ok(())
    }

    pub fn restore(&self) -> io::Result<PathBuf> {
        let current = self.dir.join("current");
        let image = single_image(&current)?;
        restore_work(&self.dir, &self.work)?;
        Ok(image)
    }
}

/// Run a DMTCP job until it exits, serving SNAPSHOTS for a paired job and
/// watching DIR for a checkpoint that compute could not restore.
pub fn run(
    dir: &Path,
    snapshots: Option<&Snapshots>,
    command: &mut Command,
) -> io::Result<ExitStatus> {
    let mut child = command.spawn()?;
    let mut several = false;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if let Some(snapshots) = snapshots {
            match snapshots.listener.accept() {
                Ok((mut stream, _)) => {
                    // The hook connects after every process has written its image.
                    several = several || several_processes(dir);
                    if !several {
                        match Snapshots::save(&snapshots.dir, &snapshots.work) {
                            Ok(()) => {
                                let _ = stream.write_all(b"1");
                            }
                            Err(error) => eprintln!("compute: could not save snapshot: {error}"),
                        }
                    }
                    continue;
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(err);
                }
            }
        }
        several = several || several_processes(dir);
        std::thread::sleep(Duration::from_millis(100));
    }
}

impl Drop for Snapshots {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.dir.join("snapshot.sock"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_preserves_current_even_on_failure() {
        let dir = std::env::temp_dir().join(format!("compute-rotate-{}", std::process::id()));
        fs::create_dir_all(dir.join("work")).unwrap();
        let save = || Snapshots::save(&dir, &dir.join("work"));
        File::create(dir.join("test.dmtcp")).unwrap();
        save().unwrap();
        save().unwrap();
        assert!(!dir.join("a").exists());
        fs::remove_dir(dir.join("work")).unwrap();
        assert!(save().is_err());
        assert!(!dir.join("a").exists());
        assert!(dir.join("current/work").exists());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_second_process_image_is_recorded_for_good() {
        let dir = std::env::temp_dir().join(format!("compute-images-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        assert!(!several_processes(&dir));
        File::create(dir.join("ckpt_python3_1.dmtcp")).unwrap();
        // DMTCP renames an image from .temp once it is complete.
        File::create(dir.join("ckpt_sleep_2.dmtcp.temp")).unwrap();
        assert!(!several_processes(&dir));
        assert!(single_image(&dir).is_ok());
        assert_eq!(
            partial_images(&dir).unwrap(),
            [dir.join("ckpt_sleep_2.dmtcp.temp")]
        );
        fs::rename(
            dir.join("ckpt_sleep_2.dmtcp.temp"),
            dir.join("ckpt_sleep_2.dmtcp"),
        )
        .unwrap();
        assert!(partial_images(&dir).unwrap().is_empty());
        assert!(several_processes(&dir));
        assert!(dir.join(MULTIPROCESS).exists());
        assert!(single_image(&dir).is_err());
        // The child's image is stale once it exits, but compute cannot tell.
        fs::remove_file(dir.join("ckpt_sleep_2.dmtcp")).unwrap();
        assert!(several_processes(&dir));
        fs::remove_dir_all(&dir).unwrap();
    }
}
