//! Optional durable store-and-forward scheduling. Never reassign a delivery
//! once a worker may have accepted it, even if SSH loses the acknowledgement.
use crate::{
    jobs::read,
    queue::{self, publish},
    select, transfer,
};
use std::{
    env,
    fs::{self, File},
    io::Write,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn workers() -> Result<Vec<String>> {
    let list = env::var("COMPUTE_WORKERS")
        .or_else(|_| fs::read_to_string("/etc/compute/workers"))
        .map_err(|_| "this host has no scheduler configured")?;
    let mut hosts = Vec::new();
    for host in list.split_whitespace() {
        crate::validate_name(host)?;
        if host.starts_with('-') || matches!(host, "auto" | "all") {
            return Err("invalid scheduler worker".into());
        }
        hosts.push(host.to_owned());
    }
    if hosts.is_empty() {
        return Err("empty scheduler worker list".into());
    }
    Ok(hosts)
}

fn eligible(target: &str) -> Result<Vec<String>> {
    let mut list = workers()?;
    list.retain(|h| target == "auto" || h == target);
    if list.is_empty() {
        return Err("target not configured on scheduler".into());
    }
    Ok(list)
}

pub fn hold(data: &[u8], input: Option<&str>, target: &str, wake: bool) -> Result<String> {
    eligible(target)?;
    queue::store(data, input, Some((target, wake)), None)
}

fn ssh(host: &str) -> Command {
    let mut cmd = Command::new("ssh");
    cmd.args([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=5",
        "--",
        host,
        "compute",
    ]);
    cmd
}

fn token(s: &str) -> Result<()> {
    if s.len() != 32 || !s.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err("invalid delivery token".into());
    }
    Ok(())
}

// The worker keeps an uncollected result safe from retention until acknowledged.
pub fn worker(action: &str, id: &str, key: &str) -> Result<()> {
    if !queue::is_id(id) {
        return Err("invalid job id".into());
    }
    token(key)?;
    let dir = queue::root().join(id);
    if action == "queue-deliver" {
        let data = queue::payload()?;
        queue::store(&data, Some(key), None, Some(id))?;
        return Ok(());
    }
    if read(&dir, "delivery") != key {
        return Err("missing or mismatched delivery receipt".into());
    }
    if dir.join("result").exists() {
        if action == "queue-ack" {
            publish(&dir, "collected", b"")?;
        }
        println!("done");
    } else if queue::root().join("pending").join(id).exists() {
        println!("pending");
    } else {
        return Err("incomplete delivery".into());
    }
    Ok(())
}

fn collect(dir: &Path, id: &str, host: &str, key: &str) -> Result<()> {
    let response = ssh(host).args(["queue-poll", id, key]).output()?;
    if !response.status.success() {
        return Err("worker unavailable or receipt missing, keeping assignment".into());
    }
    if response.stdout == b"pending\n" {
        publish(dir, "progress", b"accepted")?;
        return Ok(());
    }
    if response.stdout != b"done\n" {
        return Err("unexpected worker response".into());
    }
    let work = dir.join("returned");
    if !work.exists() {
        fs::create_dir(&work)?;
    }
    transfer::collect(host, id, dir)?;
    // Rename before publishing success. A crash between renames can resume.
    if !dir.join("submitted").exists() {
        fs::rename(dir.join("work"), dir.join("submitted"))?;
    }
    if !dir.join("work").exists() {
        fs::rename(&work, dir.join("work"))?;
    }
    let result = fs::read(dir.join("received-result"))?;
    publish(dir, "result", &result)?;
    crate::roots::release(dir)?;
    Ok(())
}

fn dispatch(dir: &Path, id: &str) -> Result<()> {
    let route = read(dir, "route");
    let Some((target, wake)) = route.split_once(' ') else {
        return Ok(());
    };
    let assigned = read(dir, "assigned");
    if let Some((host, key)) = assigned.split_once(' ') {
        if !eligible(host)?.iter().any(|s| s == host) {
            return Err("assigned worker removed".into());
        }
        token(key)?;
        if !dir.join("result").exists() {
            collect(dir, id, host, key)?;
        }
        if dir.join("result").exists() {
            crate::roots::release(dir)?;
            if !ssh(host)
                .args(["queue-ack", id, key])
                .stdout(Stdio::null())
                .status()?
                .success()
            {
                return Err("collection acknowledgement pending".into());
            }
            fs::remove_file(dir.join("route"))?;
        }
        return Ok(());
    }
    // A local handoff can be interrupted after the pending link is durable.
    // Do not choose another worker when recovering that transaction.
    if dir.join("result").exists() || queue::root().join("pending").join(id).exists() {
        fs::remove_file(dir.join("route"))?;
        File::open(dir)?.sync_all()?;
        return Ok(());
    }
    if dir.join("paused").exists() || queue::paused(&queue::root()) {
        return Ok(());
    }
    let hosts = eligible(target)?;
    let data = fs::read(dir.join("command"))?;
    let mut job = queue::decode(&data)?;
    job.meta.priority = read(dir, "priority");
    let data = job.encode();
    let Some(host) = select::schedule(&job, &hosts) else {
        if wake == "1"
            && dir
                .join("wake")
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| m.elapsed().ok())
                .is_none_or(|t| t >= Duration::from_secs(300))
        {
            for h in hosts.iter().filter(|s| *s != "local") {
                if Path::new("/etc/compute/wake").join(h).exists() {
                    crate::wake::send(h)?;
                }
            }
            publish(dir, "wake", b"")?;
        }
        return Ok(());
    };
    let root = queue::root();
    if host == "local" {
        let pending = root.join("pending");
        let lock = File::open(&pending)?;
        lock.lock()?;
        if !pending.join(id).exists() && !dir.join("result").exists() {
            fs::hard_link(dir.join("command"), pending.join(id))?;
            lock.sync_all()?;
        }
        fs::remove_file(dir.join("route"))?;
        File::open(dir)?.sync_all()?;
        return Ok(());
    }
    if let Some(env) = job.environment {
        let (_, path) = env.split_once('=').ok_or("missing environment")?;
        crate::nix::copy(&host, Path::new(path))?;
    }
    let key = transfer::stage(Some(host.as_ref()), &dir.join("work"))?;
    let mut child = ssh(&host)
        .args(["queue-deliver", id, &key])
        .stdin(Stdio::piped())
        .spawn()?;
    // Pin before any bytes of the command can reach the worker.
    publish(dir, "assigned", format!("{host} {key}").as_bytes())?;
    let mut pipe = child.stdin.take().unwrap();
    let sent = pipe
        .write_all(&(data.len() as u64).to_be_bytes())
        .and_then(|_| pipe.write_all(&data));
    drop(pipe);
    let status = child.wait()?;
    sent?;
    if !status.success() {
        return Err("delivery uncertain, retaining assignment".into());
    }
    publish(dir, "progress", b"accepted")?;
    Ok(())
}

pub fn tick() -> Result<()> {
    workers()?;
    let root = queue::root();
    let mut jobs = queue::ids(&root)?;
    jobs.retain(|id| root.join(id).join("route").exists());
    jobs.sort_by_cached_key(|id| match read(&root.join(id), "priority").as_str() {
        "high" => 0,
        "low" => 2,
        _ => 1,
    });
    for id in jobs {
        let dir = root.join(&id);
        let Ok(lock) = File::open(&dir) else {
            continue;
        };
        if lock.try_lock().is_err() {
            continue;
        }
        if let Err(e) = dispatch(&dir, &id) {
            eprintln!("{id}: {e}");
            publish(&dir, "progress", e.to_string().as_bytes())?;
        }
    }
    Ok(())
}
