//! Coordinate systemd's ExecStop with the DMTCP process in this unit.
use std::env;
use std::error::Error;
use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn runtime() -> Option<PathBuf> {
    env::var_os("COMPUTE_RUNTIME").map(PathBuf::from)
}

pub fn stopping() -> bool {
    runtime().is_some_and(|dir| dir.join("stopping").exists())
}

pub fn register(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let Some(runtime) = runtime() else {
        return Ok(Vec::new());
    };
    let link = runtime.join("images");
    if link.is_symlink() {
        fs::remove_file(&link)?;
    }
    symlink(dir, link)?;
    Ok(vec![PathBuf::from("--port-file"), runtime.join("port")])
}

pub fn unregister() {
    if let Some(runtime) = runtime() {
        let _ = fs::remove_file(runtime.join("port"));
    }
}

fn image(dir: &Path) -> std::io::Result<Option<(PathBuf, u64)>> {
    if !dir.try_exists()? {
        return Ok(None);
    }
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "dmtcp") {
            return Ok(Some((path.clone(), path.metadata()?.ino())));
        }
    }
    Ok(None)
}

pub fn checkpoint() -> Result<(), Box<dyn Error>> {
    let runtime = runtime().ok_or("missing worker runtime directory")?;
    File::create(runtime.join("stopping"))?;
    let port_file = runtime.join("port");
    if !port_file.exists() {
        return Ok(());
    }
    let port = fs::read_to_string(&port_file)?.trim().parse::<u16>()?;
    let mut dir = runtime.join("images");
    if dir.join("paired").exists() {
        dir.push("current");
    }
    let previous = image(&dir)?;
    let status = Command::new("dmtcp_command")
        .arg("--coord-port")
        .arg(port.to_string())
        .arg("--checkpoint")
        .status()?;
    if !status.success() {
        return Err("checkpoint request failed".into());
    }
    // The coordinator acknowledges before its writer renames the temporary image.
    let deadline = Instant::now() + Duration::from_secs(60);
    while port_file.exists() {
        let current = image(&dir)?;
        if current != previous
            && let Some((path, _)) = current
        {
            File::open(path)?.sync_all()?;
            File::open(dir)?.sync_all()?;
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("timed out waiting for a new checkpoint".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}
