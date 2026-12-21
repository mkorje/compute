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

fn clone_tree(source: &Path, target: &Path) -> io::Result<()> {
    if target.try_exists()? {
        fs::remove_dir_all(target)?;
    }
    let status = Command::new("cp")
        .args(["-a", "--reflink=always", "--"])
        .arg(source)
        .arg(target)
        .status()?;
    if !status.success() {
        return Err(io::Error::other(
            "cannot clone work directory with reflinks",
        ));
    }
    Ok(())
}

pub fn single_image(dir: &Path) -> io::Result<PathBuf> {
    let mut images = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "dmtcp") {
            images.push(path);
        }
    }
    if images.len() != 1 {
        return Err(io::Error::other(
            "expected one single-process checkpoint image",
        ));
    }
    Ok(images.remove(0))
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

    fn save(&self) -> io::Result<()> {
        let current = self.dir.join("current");
        let next = if current.read_link().ok().as_deref() == Some(Path::new("a")) {
            "b"
        } else {
            "a"
        };
        let slot = self.dir.join(next);
        if slot.try_exists()? {
            fs::remove_dir_all(&slot)?;
        }
        fs::create_dir(&slot)?;
        let image = single_image(&self.dir)?;
        fs::hard_link(&image, slot.join("image.dmtcp"))?;
        clone_tree(&self.work, &slot.join("work"))?;
        sync_tree(&slot)?;
        let link = self.dir.join("next");
        if link.is_symlink() {
            fs::remove_file(&link)?;
        }
        symlink(next, &link)?;
        fs::rename(link, current)?;
        File::open(&self.dir)?.sync_all()
    }

    pub fn restore(&self) -> io::Result<PathBuf> {
        let current = self.dir.join("current");
        let image = single_image(&current)?;
        let restored = self.dir.join("restored");
        clone_tree(&current.join("work"), &restored)?;
        let previous = self.dir.join("interrupted");
        if self.work.try_exists()? {
            if previous.try_exists()? {
                fs::remove_dir_all(&previous)?;
            }
            fs::rename(&self.work, previous)?;
        }
        fs::rename(restored, &self.work)?;
        Ok(image)
    }

    pub fn run(&self, command: &mut Command) -> io::Result<ExitStatus> {
        let mut child = command.spawn()?;
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            match self.listener.accept() {
                Ok((mut stream, _)) => match self.save() {
                    Ok(()) => {
                        let _ = stream.write_all(b"1");
                    }
                    Err(error) => eprintln!("compute: could not save snapshot: {error}"),
                },
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(err);
                }
            }
        }
    }
}

impl Drop for Snapshots {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.dir.join("snapshot.sock"));
    }
}
