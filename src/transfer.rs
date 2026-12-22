use crate::queue;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::process::Command;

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

fn copy(source: &OsStr, destination: &OsStr) -> Result<()> {
    let status = Command::new("rsync")
        .args(["-rltp", "--safe-links", "--chmod=Du+rwx", "--fsync", "--"])
        .arg(source)
        .arg(destination)
        .status()?;
    if !status.success() {
        return Err(format!("rsync failed ({status})").into());
    }
    Ok(())
}

pub fn stage(root: &str, host: Option<&OsStr>, input: &Path) -> Result<String> {
    let input = input.canonicalize()?;
    if !input.is_dir() {
        return Err("input must be a directory".into());
    }
    if host.is_none() && queue::root().canonicalize()?.starts_with(&input) {
        return Err("input directory contains the worker queue".into());
    }
    let mut bytes = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let token = format!("{:032x}", u128::from_be_bytes(bytes));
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
    copy(&source, &dest)?;
    Ok(token)
}

pub fn fetch(host: Option<&OsStr>, id: &str, destination: &Path) -> Result<()> {
    if !queue::is_id(id) {
        return Err("expected a queue job ID".into());
    }
    if let Some(alias) = host
        && !Command::new("ssh")
            .arg("--")
            .arg(alias)
            .args(["compute", "scheduler", "ready", id])
            .status()?
            .success()
    {
        return Err("result unavailable, run compute wait before fetching".into());
    }
    let source = location(queue::SCHEDULER_ROOT, host, &format!("{id}/work/"))?;
    fs::create_dir(destination)?;
    let dest = destination.canonicalize()?;
    if host.is_none() && dest.starts_with(queue::root().join(id).join("work")) {
        return Err("destination is inside the source directory".into());
    }
    copy(&source, dest.as_os_str())
}

pub fn collect(host: &str, id: &str, dir: &Path) -> Result<()> {
    crate::storage::check(dir, crate::storage::remote(host, true, id)?)?;
    let source = location(queue::DEFAULT_ROOT, Some(host.as_ref()), &format!("{id}/"))?;
    let status = Command::new("rsync")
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
            "--exclude=*",
            "--",
        ])
        .arg(&source)
        .arg(dir.join("received"))
        .status()?;
    if !status.success() {
        return Err("failed to collect job metadata".into());
    }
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
    )
}
