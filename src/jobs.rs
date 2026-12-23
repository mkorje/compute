//! Durable job metadata and management commands for the local worker.
use crate::queue::{self, publish};
use std::{
    fs::{self, File},
    io::{self, Write},
    path::Path,
    thread,
    time::{Duration, Instant},
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Default)]
pub struct Metadata {
    pub name: String,
    pub description: String,
    pub limit: u64,
    pub retries: u32,
    pub priority: String,
}

pub fn seconds(s: &str) -> Result<u64> {
    let (n, scale) = match s.as_bytes().last() {
        Some(b'd') => (&s[..s.len() - 1], 86400),
        Some(b'h') => (&s[..s.len() - 1], 3600),
        Some(b'm') => (&s[..s.len() - 1], 60),
        Some(b's') => (&s[..s.len() - 1], 1),
        _ => (s, 1),
    };
    n.parse::<std::num::NonZeroU64>()?
        .get()
        .checked_mul(scale)
        .ok_or_else(|| "duration overflow".into())
}

fn hex(s: &str) -> String {
    s.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}
fn unhex(s: &str) -> Result<String> {
    if !s.is_ascii() || !s.len().is_multiple_of(2) {
        return Err("invalid metadata".into());
    }
    Ok(String::from_utf8(
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16))
            .collect::<std::result::Result<_, _>>()?,
    )?)
}

impl Metadata {
    pub fn set(&mut self, key: &str, val: &str) -> Result<()> {
        match key {
            "name" => self.name = val.into(),
            "description" => self.description = val.into(),
            "time-limit" => self.limit = seconds(val)?,
            "retries" => self.retries = val.parse()?,
            "priority" if matches!(val, "high" | "normal" | "low") => self.priority = val.into(),
            _ => return Err("invalid job option or priority".into()),
        }
        Ok(())
    }
    pub fn header(&self) -> String {
        let mut out = String::new();
        for (key, s) in [
            ("name", &self.name),
            ("description", &self.description),
            ("priority", &self.priority),
        ] {
            if !s.is_empty() {
                out.push_str(&format!(" {key}={}", hex(s)));
            }
        }
        if self.limit > 0 {
            out.push_str(&format!(" time-limit={}", self.limit));
        }
        if self.retries > 0 {
            out.push_str(&format!(" retries={}", self.retries));
        }
        out
    }
    pub fn decode(&mut self, key: &str, val: &str) -> Result<()> {
        if matches!(key, "name" | "description" | "priority") {
            self.set(key, &unhex(val)?)
        } else {
            self.set(key, val)
        }
    }
}

pub fn read(dir: &Path, name: &str) -> String {
    queue::read_job_file(&dir.join(name))
        .ok()
        .and_then(|data| String::from_utf8(data).ok())
        .unwrap_or_default()
}
fn number(dir: &Path, name: &str) -> u64 {
    read(dir, name).trim().parse().unwrap_or(0)
}
fn put(dir: &Path, key: &str, val: u64) {
    let _ = publish(dir, key, val.to_string().as_bytes());
}

pub fn size(path: &Path) -> u64 {
    let Ok(m) = path.symlink_metadata() else {
        return 0;
    };
    if m.is_file() {
        return m.len();
    }
    if !m.is_dir() {
        return 0;
    }
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| size(&entry.path()))
        .fold(0, u64::saturating_add)
}

pub struct Usage<'a> {
    dir: &'a Path,
    group: Option<&'a crate::resources::Budget>,
    start: Instant,
    previous: u64,
    cpu: u64,
    last: u64,
    pub limit: u64,
}
impl<'a> Usage<'a> {
    pub fn new(
        dir: &'a Path,
        group: Option<&'a crate::resources::Budget>,
        limit: u64,
        resume: bool,
    ) -> Self {
        if resume {
            put(dir, "restores", number(dir, "restores") + 1);
        }
        Self {
            dir,
            group,
            start: Instant::now(),
            previous: number(dir, "runtime_ms"),
            cpu: number(dir, "cpu_us"),
            last: 0,
            limit,
        }
    }
    pub fn tick(&mut self, force: bool) -> bool {
        let ms = self.start.elapsed().as_millis() as u64;
        let runtime = ms + self.previous;
        if ms - self.last >= 1000 || force {
            self.last = ms;
            put(self.dir, "runtime_ms", runtime);
            if let Some(g) = self.group {
                if !force && let Err(error) = g.refresh() {
                    eprintln!("compute: cannot update CPU quota: {error}");
                }
                let cpu = read(&g.path, "cpu.stat")
                    .lines()
                    .find_map(|l| l.strip_prefix("usage_usec ")?.parse::<u64>().ok())
                    .unwrap_or(0);
                put(self.dir, "cpu_us", self.cpu + cpu);
                put(self.dir, "memory_bytes", number(&g.path, "memory.current"));
                put(
                    self.dir,
                    "peak_bytes",
                    number(&g.path, "memory.peak").max(number(self.dir, "peak_bytes")),
                );
            }
        }
        self.limit > 0 && runtime / 1000 >= self.limit
    }
}
impl Drop for Usage<'_> {
    fn drop(&mut self) {
        self.tick(true);
        put(self.dir, "memory_bytes", 0);
    }
}

fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\0'..='\x1f' => out.push_str(&format!("\\u{:04x}", c as u32)),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn state(dir: &Path, gpu: bool) -> String {
    if dir.join("result").exists() {
        return read(dir, "result");
    }
    if dir.join("cancel").exists() {
        return "cancelling".into();
    }
    if !queue::scheduling()
        && crate::storage::available(&queue::root()).is_ok_and(|space| space == 0)
    {
        return "waiting for disk space".into();
    }
    if dir.join("paused").exists()
        || queue::paused(&queue::root())
        || (gpu
            && !dir.join("route").exists()
            && crate::pressure::pause().as_deref() == Some(b"--gpu"))
    {
        return "paused".into();
    }
    if dir.join("route").exists() {
        let assigned = read(dir, "assigned");
        return match assigned.split_once(' ') {
            Some((h, _)) => format!("assigned to {h} ({})", read(dir, "progress")),
            None => format!(
                "waiting for {}",
                read(dir, "route")
                    .split_whitespace()
                    .next()
                    .unwrap_or("worker")
            ),
        };
    }
    if dir.join("started").exists() {
        "running / recovering"
    } else {
        "queued"
    }
    .into()
}
pub fn checkpoint(dir: &Path) -> (u64, Option<u64>) {
    let task = dir.join("compute/jobs/task");
    let current = task.join("current");
    let images = if current.exists() { current } else { task };
    let mut bytes = 0;
    let mut age = None;
    for file in fs::read_dir(images).into_iter().flatten().flatten() {
        let path = file.path();
        if path.extension().is_some_and(|e| e == "dmtcp" || e == "img") {
            bytes = u64::saturating_add(bytes, size(&path));
            if let Ok(m) = file.metadata().and_then(|m| m.modified())
                && let Ok(t) = m.elapsed()
            {
                age = Some(age.map_or(t.as_secs(), |old: u64| old.min(t.as_secs())));
            }
        }
    }
    (bytes, age)
}

pub fn inspect(id: &str, json: bool) -> Result<()> {
    let d = queue::root().join(id);
    let job = queue::decode(&queue::read_job_file(&d.join("command"))?)?;
    let meta = job.meta;
    let (bytes, age) = checkpoint(&d);
    let mut fields = vec![
        ("id", quote(id)),
        ("name", quote(&meta.name)),
        ("description", quote(&meta.description)),
        ("status", quote(&state(&d, job.request.gpu))),
        ("priority", quote(&read(&d, "priority"))),
        (
            "checkpoint",
            quote(if job.criu {
                "criu"
            } else if job.interval == 0 {
                "none"
            } else {
                "dmtcp"
            }),
        ),
        (
            "checkpoint_age_s",
            age.map_or("null".into(), |v| v.to_string()),
        ),
        ("checkpoint_bytes", bytes.to_string()),
        ("output_bytes", size(&d.join("work")).to_string()),
        ("time_limit_s", meta.limit.to_string()),
        ("retry_limit", meta.retries.to_string()),
    ];
    for key in [
        "runtime_ms",
        "cpu_us",
        "memory_bytes",
        "peak_bytes",
        "restores",
        "input_bytes",
        "retries",
    ] {
        fields.push((key, number(&d, key).to_string()));
    }
    if json {
        println!(
            "{{{}}}",
            fields
                .iter()
                .map(|(k, v)| format!("\"{k}\":{v}"))
                .collect::<Vec<_>>()
                .join(",")
        );
    } else {
        for (k, v) in fields {
            println!("{k:20} {v}");
        }
    }
    Ok(())
}

pub fn clean(age: &str) -> Result<()> {
    let age = Duration::from_secs(seconds(age)?);
    let root = queue::root();
    for id in queue::ids(&root)? {
        let d = root.join(&id);
        if let Ok(result) = d.join("result").metadata()
            && result.modified()?.elapsed().is_ok_and(|t| t >= age)
            && !root.join("pending").join(&id).exists()
            && !d.join("route").exists()
            && (!d.join("delivery").exists() || d.join("collected").exists())
            && !d.is_symlink()
        {
            let lock = File::open(&d)?;
            if lock.try_lock().is_err() {
                continue;
            }
            crate::btrfs::remove(&d)?;
            println!("{id}");
        }
    }
    Ok(())
}

/// Lock a finished job's directory. Collection and the drain release it
/// shortly after publishing the result.
pub fn finished(d: &Path) -> Result<File> {
    if !d.symlink_metadata().is_ok_and(|m| m.is_dir()) || !d.join("command").is_file() {
        return Err("unknown job".into());
    }
    if !d.join("result").is_file() {
        return Err("job has not finished".into());
    }
    let lock = File::open(d)?;
    lock.lock()?;
    Ok(lock)
}

/// Remove one finished job and its record. A worker keeps a delivered job
/// until its scheduler acknowledges collection.
pub fn remove(id: &str) -> Result<()> {
    let root = queue::root();
    let d = root.join(id);
    let _lock = finished(&d)?;
    if root.join("pending").join(id).exists() {
        return Err("job is still queued".into());
    }
    if d.join("delivery").exists() && !d.join("collected").exists() {
        return Err("the scheduler has not collected this job".into());
    }
    crate::btrfs::remove(&d)?;
    Ok(())
}

pub fn action(action: &str, id: &str, extra: Option<&str>) -> Result<()> {
    let d = queue::root().join(id);
    if !d.join("command").is_file() {
        return Err("unknown job".into());
    }
    match action {
        "inspect" => return inspect(id, extra == Some("--json")),
        "wait" => {
            while !d.join("result").exists() {
                if !d.exists() {
                    return Err("job removed".into());
                }
                thread::sleep(Duration::from_millis(250));
            }
            let result = read(&d, "result");
            let code = match result.as_str() {
                "completed" => 0,
                "cancelled" => 130,
                "timed out" => 124,
                _ => read(&d, "exit")
                    .parse::<i32>()
                    .ok()
                    .filter(|n| *n != 0)
                    .unwrap_or(1),
            };
            std::process::exit(code);
        }
        "follow" => {
            let mut file = None;
            loop {
                let done = d.join("result").exists();
                if file.is_none() {
                    file = queue::open_job_file(&d.join("log"), fs::OpenOptions::new().read(true))
                        .ok();
                }
                if let Some(f) = &mut file {
                    io::copy(f, &mut io::stdout())?;
                    io::stdout().flush()?;
                }
                if done {
                    return Ok(());
                }
                if !d.exists() {
                    return Err("job removed".into());
                }
                thread::sleep(Duration::from_millis(200));
            }
        }
        "retry" => {
            if !d.join("result").exists() {
                return Err("job has not finished".into());
            }
            // Its scheduler places it again. A redelivery replaces this copy.
            if read(&d, "result") == queue::WITHDRAWN {
                return Err("this job was handed back to its scheduler".into());
            }
            // Collection may still hold the lock briefly after publishing the result.
            let lock = File::open(&d)?;
            lock.lock()?;
            let token = if queue::scheduling() {
                crate::scheduler::clone_input(&d)?
            } else {
                crate::transfer::stage(queue::DEFAULT_ROOT, None, &d.join("work"))?
            };
            let command = queue::read_job_file(&d.join("command"))?;
            let id = if queue::scheduling() {
                let target = read(&d, "target");
                let (host, wake) = target.split_once(' ').ok_or("missing original target")?;
                crate::scheduler::hold(&command, Some(&token), host, wake == "1")?
            } else {
                queue::enqueue(&command, Some(&token))?
            };
            println!("{id}");
            return Ok(());
        }
        _ => {}
    }
    if d.join("result").exists() {
        return Err("job already finished".into());
    }
    let _route_lock = if d.join("route").exists() {
        let lock = File::open(&d)?;
        lock.try_lock()
            .map_err(|_| "dispatch in progress, check the assignment first")?;
        Some(lock)
    } else {
        None
    };
    if d.join("assigned").exists() {
        return Err("assignment changed, retry the command".into());
    }
    match action {
        "pause" => publish(&d, "paused", b"")?,
        "resume" => {
            if d.join("paused").exists() {
                fs::remove_file(d.join("paused"))?;
                File::open(&d)?.sync_all()?;
            }
        }
        "priority" => publish(&d, "priority", extra.ok_or("missing priority")?.as_bytes())?,
        "checkpoint" => {
            let job = queue::decode(&queue::read_job_file(&d.join("command"))?)?;
            if job.interval == 0
                || !d.join("started").exists()
                || state(&d, job.request.gpu) == "paused"
            {
                return Err("expected a running checkpointable job".into());
            }
            publish(&d, "checkpoint", b"")?;
            println!("checkpoint requested");
        }
        _ => return Err(crate::HELP.into()),
    }
    Ok(())
}
