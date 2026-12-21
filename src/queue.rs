//! One durable FIFO per worker. A pending link survives until the result is durable.
use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub const DEFAULT_ROOT: &str = "/var/lib/compute-queue";

pub fn root() -> PathBuf {
    env::var_os("COMPUTE_QUEUE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_ROOT))
}

pub fn is_id(name: &str) -> bool {
    name.strip_prefix("q-")
        .is_some_and(|s| s.len() == 20 && s.bytes().all(|b| b.is_ascii_digit()))
}

pub fn publish(dir: &Path, name: &str, data: &[u8]) -> io::Result<()> {
    let tmp = dir.join(format!(".{name}.tmp"));
    let mut file = File::create(&tmp)?;
    file.write_all(data)?;
    file.sync_all()?;
    fs::rename(tmp, dir.join(name))?;
    File::open(dir)?.sync_all()
}

fn decode(data: &[u8]) -> Result<(u32, Vec<OsString>)> {
    let data = data.strip_suffix(&[0]).ok_or("incomplete submission")?;
    let mut fields = data.split(|b| *b == 0);
    let interval = std::str::from_utf8(fields.next().unwrap())?.parse()?;
    let args: Vec<_> = fields.map(|s| OsString::from_vec(s.to_vec())).collect();
    if args.first().is_none_or(|s| s.is_empty()) {
        return Err("missing command".into());
    }
    Ok((interval, args))
}

pub fn submit(args: &[OsString]) -> Result<Vec<u8>> {
    let (interval, command) = match args {
        [flag, rest @ ..] if flag == "--" => (3600, rest),
        [flag, sep, rest @ ..] if flag == "--no-checkpoint" && sep == "--" => (0, rest),
        [flag, seconds, sep, rest @ ..] if flag == "--interval" && sep == "--" => {
            let seconds = seconds
                .to_str()
                .ok_or(crate::HELP)?
                .parse::<std::num::NonZeroU32>()?;
            (seconds.get(), rest)
        }
        _ => return Err(crate::HELP.into()),
    };
    let mut data = format!("{interval}\0").into_bytes();
    for arg in command {
        data.extend_from_slice(arg.as_encoded_bytes());
        data.push(0);
    }
    decode(&data)?;
    Ok(data)
}

pub fn receive(upload: Option<&str>) -> Result<()> {
    let mut data = Vec::new();
    let mut input = io::stdin().lock();
    let mut header = [0; 8];
    input.read_exact(&mut header)?;
    input.read_to_end(&mut data)?;
    if data.len() as u64 != u64::from_be_bytes(header) {
        return Err("truncated submission".into());
    }
    enqueue(&data, upload)
}

pub fn enqueue(data: &[u8], upload: Option<&str>) -> Result<()> {
    let (_, args) = decode(data)?;
    let root = root();
    let pending = root.join("pending");
    if !pending.is_dir() {
        return Err("queue unavailable: enable services.compute.queue.user on the worker".into());
    }
    let lock = File::open(&pending)?;
    lock.lock()?;
    let id = format!(
        "q-{:020}",
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    );
    let dir = root.join(&id);
    fs::create_dir(&dir)?;
    if let Some(token) = upload {
        if token.len() != 32 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid upload token".into());
        }
        let source = root.join(format!(".upload-{token}"));
        if !source.symlink_metadata()?.is_dir() {
            return Err("missing upload directory".into());
        }
        fs::rename(source, dir.join("work"))?;
    } else {
        fs::create_dir(dir.join("work"))?;
    }
    crate::roots::try_protect(&dir, &args);
    publish(&dir, "command", data)?;
    File::open(root)?.sync_all()?;
    fs::hard_link(dir.join("command"), pending.join(&id))?;
    lock.sync_all()?;
    println!("{id}");
    Ok(())
}

fn execute(dir: &Path) -> Result<String> {
    let (interval, args) = decode(&fs::read(dir.join("command"))?)?;
    let state = dir.join("compute/jobs/task");
    let mut command = if interval == 0 {
        if dir.join("started").exists() {
            return Ok("interrupted (checkpointing disabled)".into());
        }
        let mut cmd = Command::new("nice");
        cmd.args(["-n", "19"]).args(args);
        cmd
    } else {
        if state.join("finished").exists() {
            return Ok("completed".into());
        }
        let mut cmd = Command::new(env::current_exe()?);
        cmd.env("XDG_STATE_HOME", dir);
        if state.exists() {
            cmd.args(["queue-task", "resume", "task"]);
        } else {
            cmd.args(["queue-task", "run", "task", "--interval"])
                .arg(interval.to_string())
                .arg("--")
                .args(args);
        }
        cmd
    };
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("log"))?;
    publish(dir, "started", b"")?;
    let cwd = if state.exists() {
        dir.to_owned()
    } else {
        dir.join("work")
    };
    let status = command
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .status()?;
    Ok(if status.success() {
        "completed".into()
    } else {
        format!("failed ({status})")
    })
}

fn ids(dir: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if is_id(&name) {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

pub fn drain() -> Result<()> {
    let root = root();
    let lock = File::open(&root)?;
    lock.try_lock()?;
    let pending = root.join("pending");
    loop {
        let batch = ids(&pending)?;
        if batch.is_empty() {
            return Ok(());
        }
        for id in batch {
            if crate::shutdown::stopping() {
                return Ok(());
            }
            let dir = root.join(&id);
            if !dir.join("result").exists() {
                let result = execute(&dir).unwrap_or_else(|err| format!("failed ({err})"));
                publish(&dir, "result", result.as_bytes())?;
            }
            crate::roots::release(&dir)?;
            crate::roots::release(&dir.join("compute/jobs/task"))?;
            fs::remove_file(pending.join(id))?;
            File::open(&pending)?.sync_all()?;
        }
    }
}

pub fn status(name: Option<&str>) -> Result<()> {
    let root = root();
    let jobs = match name {
        Some(id) => vec![id.to_owned()],
        None => ids(&root)?,
    };
    for id in jobs {
        let dir = root.join(&id);
        let result = if dir.join("result").exists() {
            fs::read_to_string(dir.join("result"))?
        } else if root.join("pending").join(&id).exists() {
            if dir.join("started").exists() {
                "running / recovering"
            } else {
                "queued"
            }
            .into()
        } else if name.is_some() {
            return Err("unknown job".into());
        } else {
            continue;
        };
        let command = fs::read(dir.join("command"))?;
        let (_, args) = decode(&command)?;
        println!("{id}  {result}  {:?}", args[0]);
    }
    Ok(())
}

pub fn logs(id: &str) -> Result<()> {
    io::copy(
        &mut File::open(root().join(id).join("log"))?,
        &mut io::stdout(),
    )?;
    Ok(())
}

pub fn available() -> bool {
    root().join("pending").is_dir()
}
