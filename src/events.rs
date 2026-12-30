//! What happened to jobs and workers, for anyone who wants to know.
//!
//! The scheduler's dispatch passes publish each event as a file of
//! `name=value` lines, named after its time, in a directory of the
//! scheduler's state. The names order the events, so a reader needs only
//! the last one it saw to go on from there, and events outlive their jobs.
//! `compute events --exec` runs a command for each, on the client. What
//! that does, such as showing a desktop notification, is not compute's
//! concern.
use crate::faults::Fault;
use crate::jobs::{self, quote, read};
use crate::queue::{self, Submission, publish};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString, c_int};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Where the scheduler keeps its events, below its state directory.
const EVENTS: &str = "events";
/// Marks a finished job whose event is recorded.
const ANNOUNCED: &str = "announced";
/// Names the last run of an unfinished job's checkpoint errors that has an
/// event.
const FAULTED: &str = "announced_fault";
/// Holds a file for each worker that did not answer when last asked about a
/// job it holds. The file says so once an event has.
const UNREACHABLE: &str = "unreachable";
/// How long a worker may be out of reach before that is worth an event. A
/// reboot takes less.
const LOST: Duration = Duration::from_secs(300);
/// How long the scheduler keeps events.
const RETENTION: Duration = Duration::from_secs(30 * 86400);

fn is_cursor(name: &str) -> bool {
    name.len() == 20 && name.bytes().all(|b| b.is_ascii_digit())
}

/// The names of the events in DIR after CURSOR, oldest first.
fn after(dir: &Path, cursor: &str) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut names = Vec::new();
    for entry in entries {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if is_cursor(&name) && name.as_str() > cursor {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

fn cursor(nanos: u128) -> String {
    format!("{nanos:020}")
}

/// An event about to be recorded.
struct Event {
    kind: &'static str,
    /// Whether someone asked to be told.
    notify: bool,
    title: String,
    text: String,
    /// What else a command may want to know, one line each.
    fields: Vec<(&'static str, String)>,
    /// The same for programs, as the names and values of JSON members.
    details: Vec<(&'static str, String)>,
}

impl Event {
    /// Record the event under ROOT.
    fn record(self, root: &Path) -> Result<()> {
        let dir = root.join(EVENTS);
        if !dir.is_dir() {
            fs::create_dir(&dir)?;
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
        // Readers would miss an event before one they have seen, even if the
        // clock went back.
        let newest = after(&dir, "")?.pop();
        let newest = newest.map_or(Ok(0), |name| name.parse::<u128>())?;
        let cursor = cursor(now.as_nanos().max(newest + 1));
        let time = now.as_secs().to_string();
        let (title, text) = (line(&self.title), line(&self.text));
        let mut out = String::new();
        for (name, value) in [
            ("event", self.kind),
            ("time", &time),
            ("notify", if self.notify { "1" } else { "0" }),
            ("title", &title),
            ("text", &text),
        ]
        .into_iter()
        .chain(self.fields.iter().map(|(name, value)| (*name, &value[..])))
        {
            out += &format!("{name}={}\n", line(value));
        }
        let details = self.details.iter();
        let details: String = details.map(|(k, v)| format!(",\"{k}\":{v}")).collect();
        out += &format!(
            "json={{\"event\":{},\"cursor\":{},\"time\":{time},\"notify\":{},\"title\":{},\"text\":{}{details}}}\n",
            quote(self.kind),
            quote(&cursor),
            self.notify,
            quote(&title),
            quote(&text),
        );
        Ok(publish(&dir, &cursor, out.as_bytes())?)
    }
}

/// S on one line, without anything a terminal would act on.
fn line(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// What to call JOB: its name, or else the start of its command.
fn label(job: &Submission) -> String {
    const LONGEST: usize = 48;
    let mut label = if job.meta.name.is_empty() {
        let words: Vec<_> = job.args.iter().map(|arg| arg.to_string_lossy()).collect();
        words.join(" ")
    } else {
        job.meta.name.clone()
    };
    if label.chars().count() > LONGEST {
        label = label.chars().take(LONGEST - 1).collect();
        label.push('…');
    }
    label
}

/// The same, with the index of an array's element.
fn title(job: &Submission) -> String {
    match job.meta.index {
        Some(index) => format!("{}[{index}]", label(job)),
        None => label(job),
    }
}

/// The IDs of the elements of JOB's array.
fn elements(job: &Submission) -> Result<impl Iterator<Item = String> + Clone> {
    let first = job.meta.group.strip_prefix("q-").ok_or("invalid array")?;
    let first: u128 = first.parse()?;
    Ok((0..u128::from(job.meta.count)).map(move |i| format!("q-{:020}", first + i)))
}

fn span(ms: u64) -> String {
    match ms / 1000 {
        s @ 0..60 => format!("{s}s"),
        s @ 60..3600 => format!("{}m {}s", s / 60, s % 60),
        s => format!("{}h {}m", s / 3600, s % 3600 / 60),
    }
}

fn submission(dir: &Path) -> Result<Submission> {
    queue::decode(&queue::read_job_file(&dir.join("command"))?)
}

/// Record once that job ID under ROOT has finished, and that its array has
/// once no other element is left. An element asks for no notification of
/// its own, since its array does.
pub fn finished(root: &Path, id: &str) -> Result<()> {
    let dir = root.join(id);
    if dir.join(ANNOUNCED).exists() {
        return Ok(());
    }
    let job = submission(&dir)?;
    let state = jobs::phase(&dir, false);
    let result = read(&dir, "result");
    let host = jobs::host(&dir);
    let element = !job.meta.group.is_empty();
    let outcome = match state {
        "completed" => "completed",
        "failed_to_start" => "could not start",
        "timed_out" => "timed out",
        "interrupted" => "was interrupted",
        "cancelled" => "was cancelled",
        "dependency_failed" => "did not run",
        _ => "failed",
    };
    let mut text = Vec::new();
    if !matches!(state, "completed" | "cancelled" | "timed_out") {
        text.push(result.clone());
    }
    if !host.is_empty() {
        text.push(format!("on {host}"));
    }
    if let Ok(ms @ 1..) = read(&dir, "runtime_ms").trim().parse() {
        text.push(format!("after {}", span(ms)));
    }
    text.push(id.to_owned());
    Event {
        kind: "finished",
        // Whoever cancelled the job knows.
        notify: job.meta.notify && !element && state != "cancelled",
        title: format!("{} {outcome}", title(&job)),
        text: text.join(", "),
        fields: vec![
            ("job", id.to_owned()),
            ("name", job.meta.name.clone()),
            ("host", host),
            ("state", state.to_owned()),
            ("result", result),
        ],
        details: vec![("job", jobs::record(&dir, id)?)],
    }
    .record(root)?;
    // Announce the array first. A crash can then repeat an event, but not
    // lose one.
    if element {
        array(root, id, &job)?;
    }
    Ok(publish(&dir, ANNOUNCED, b"")?)
}

/// Record that a checkpoint of unfinished job ID under ROOT failed, once for
/// each run of faults. What fails a checkpoint of one element of an array
/// often fails those of the others, so only the first asks for a
/// notification.
pub fn checkpoint_error(root: &Path, id: &str, fault: &Fault) -> Result<()> {
    let dir = root.join(id);
    let run = fault.since.to_string();
    if read(&dir, FAULTED) == run {
        return Ok(());
    }
    let job = submission(&dir)?;
    let told = !job.meta.group.is_empty()
        && elements(&job)?.any(|id| root.join(id).join(FAULTED).exists());
    let host = jobs::host(&dir);
    let mut text = vec![fault.why.clone()];
    if !host.is_empty() {
        text.push(format!("on {host}"));
    }
    text.push(id.to_owned());
    Event {
        kind: "checkpoint-error",
        notify: job.meta.notify && !told,
        title: format!("{} had a checkpoint error", title(&job)),
        text: text.join(", "),
        fields: vec![
            ("job", id.to_owned()),
            ("name", job.meta.name.clone()),
            ("host", host),
            ("error", fault.why.clone()),
        ],
        details: vec![
            ("error", quote(&fault.why)),
            ("job", jobs::record(&dir, id)?),
        ],
    }
    .record(root)?;
    Ok(publish(&dir, FAULTED, run.as_bytes())?)
}

/// Record that the array of JOB has finished, unless an element other than
/// LAST is still to be announced.
fn array(root: &Path, last: &str, job: &Submission) -> Result<()> {
    let group = &job.meta.group;
    let elements = elements(job)?.map(|id| (root.join(&id), id == last));
    // Only a finished job can have been removed.
    if elements
        .clone()
        .any(|(dir, last)| !last && dir.exists() && !dir.join(ANNOUNCED).exists())
    {
        return Ok(());
    }
    let (mut completed, mut cancelled, mut failed, mut removed) = (0, 0, 0, 0);
    for (dir, _) in elements {
        let number = if !dir.exists() {
            &mut removed
        } else {
            match jobs::phase(&dir, false) {
                "completed" => &mut completed,
                "cancelled" => &mut cancelled,
                _ => &mut failed,
            }
        };
        *number += 1;
    }
    let count = job.meta.count;
    let mut text = Vec::new();
    for (number, what) in [
        (completed, "completed"),
        (failed, "failed"),
        (cancelled, "cancelled"),
        (removed, "already removed"),
    ] {
        if number > 0 {
            text.push(format!("{number} {what}"));
        }
    }
    text.push(group.clone());
    let (state, title) = match (failed, cancelled) {
        (0, 0) => ("completed", "completed".to_owned()),
        (0, _) => ("cancelled", "was cancelled in part".to_owned()),
        _ => (
            "failed",
            format!("finished with {failed} of {count} failed"),
        ),
    };
    Event {
        kind: "array-finished",
        notify: job.meta.notify && cancelled < count,
        title: format!("{} {title}", label(job)),
        text: text.join(", "),
        fields: vec![
            ("array", group.clone()),
            ("name", job.meta.name.clone()),
            ("state", state.to_owned()),
        ],
        details: vec![(
            "array",
            format!(
                "{{\"id\":{},\"name\":{},\"count\":{count},\"completed\":{completed},\
                 \"failed\":{failed},\"cancelled\":{cancelled},\"removed\":{removed}}}",
                quote(group),
                quote(&job.meta.name),
            ),
        )],
    }
    .record(root)
}

/// Which workers hold unfinished jobs, and whether they answered during a
/// dispatch pass.
#[derive(Default)]
pub struct Contact(BTreeMap<String, Holder>);

#[derive(Default)]
struct Holder {
    jobs: Vec<String>,
    /// Unknown if the pass did not get to ask.
    answered: Option<bool>,
}

impl Contact {
    pub fn holds(&mut self, host: &str, id: &str) {
        let holder = self.0.entry(host.to_owned()).or_default();
        holder.jobs.push(id.to_owned());
    }

    pub fn answered(&mut self, host: &str, answered: bool) {
        let holder = self.0.entry(host.to_owned()).or_default();
        holder.answered = Some(answered || holder.answered == Some(true));
    }

    /// Record workers that have been out of reach for a while, and those
    /// that are back.
    pub fn settle(self, root: &Path) -> Result<()> {
        let dir = root.join(UNREACHABLE);
        if !dir.is_dir() {
            fs::create_dir(&dir)?;
        }
        for (host, holder) in &self.0 {
            let path = dir.join(host);
            let since = path.metadata().and_then(|m| m.modified()).ok();
            let told = read(&dir, host);
            match (holder.answered, since) {
                (Some(false), None) => publish(&dir, host, b"")?,
                (Some(false), Some(since))
                    if told.is_empty() && since.elapsed().is_ok_and(|t| t >= LOST) =>
                {
                    let notify = holder.jobs.iter().any(|id| {
                        submission(&root.join(id)).is_ok_and(|submission| submission.meta.notify)
                    });
                    self.report(root, host, "worker-lost", notify)?;
                    publish(&dir, host, if notify { b"notified" } else { b"told" })?;
                }
                (Some(true), Some(_)) => {
                    if !told.is_empty() {
                        self.report(root, host, "worker-back", told == "notified")?;
                    }
                    fs::remove_file(path)?;
                }
                _ => {}
            }
        }
        // A worker without jobs is not asked, so nobody knows any more.
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if !self.0.contains_key(&*entry.file_name().to_string_lossy()) {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

    fn report(&self, root: &Path, host: &str, kind: &'static str, notify: bool) -> Result<()> {
        // A worker that is back may just have returned some of them.
        let jobs = self.0[host].jobs.iter();
        let jobs = jobs.filter(|id| !root.join(id).join("result").exists());
        let ids: Vec<_> = jobs.map(|id| quote(id)).collect();
        let text = match ids.len() {
            0 => "its jobs have finished".to_owned(),
            1 => "it holds 1 unfinished job".to_owned(),
            n => format!("it holds {n} unfinished jobs"),
        };
        Event {
            kind,
            notify,
            title: if kind == "worker-lost" {
                format!("{host} is out of reach")
            } else {
                format!("{host} is back")
            },
            text,
            fields: vec![("host", host.to_owned())],
            details: vec![(
                "worker",
                format!("{{\"host\":{},\"jobs\":[{}]}}", quote(host), ids.join(",")),
            )],
        }
        .record(root)
    }
}

/// Remove events that are too old for anyone to ask about.
pub fn expire(root: &Path) -> io::Result<()> {
    let dir = root.join(EVENTS);
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let limit = now.map_or(0, |t| t.saturating_sub(RETENTION).as_nanos());
    let limit = cursor(limit);
    for name in after(&dir, "")? {
        if name < limit {
            fs::remove_file(dir.join(name))?;
        }
    }
    Ok(())
}

/// What `compute events` was asked for.
#[derive(Debug, Default, PartialEq)]
struct Options {
    json: bool,
    follow: bool,
    /// The form that --exec reads: every line of an event, then an empty one.
    raw: bool,
    since: Option<String>,
    command: Vec<OsString>,
}

fn options(args: &[OsString]) -> Option<Options> {
    let mut options = Options::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.to_str()? {
            "--json" => options.json = true,
            "--follow" | "-f" => options.follow = true,
            "--raw" => options.raw = true,
            "--since" => {
                let since = args.next()?.to_str()?;
                // SSH passes it through a shell.
                let word = since.bytes().all(|b| b.is_ascii_alphanumeric());
                if !word || (!is_cursor(since) && jobs::seconds(since).is_err()) {
                    return None;
                }
                options.since = Some(since.to_owned());
            }
            "--exec" => {
                options.command = args.by_ref().cloned().collect();
                if options.command.is_empty() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    let shown = options.json || options.follow || options.raw || options.since.is_some();
    (options.command.is_empty() || !shown).then_some(options)
}

/// `compute events ARGS`, on the scheduler REMOTE or the one on this host.
pub fn command(args: &[OsString], remote: Option<&OsStr>) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let options = options(args).ok_or_else(|| crate::help::usage("events"))?;
    let Some(host) = remote else {
        // Client keys reach this too, and must not gain a shell.
        if !options.command.is_empty() {
            return Err("--exec runs on a client, through COMPUTE_SCHEDULER".into());
        }
        if !queue::scheduling() {
            return Err("only a scheduler records events".into());
        }
        return show(&queue::root().join(EVENTS), &options);
    };
    if options.command.is_empty() {
        let mut ssh = crate::client::on_scheduler(host, "events");
        return Err(ssh.args(args).exec().into());
    }
    follow(host, &options.command)
}

/// Print the events in DIR that OPTIONS ask for.
fn show(dir: &Path, options: &Options) -> Result<()> {
    let mut last = match &options.since {
        Some(since) if is_cursor(since) => since.clone(),
        Some(age) => {
            let age = Duration::from_secs(jobs::seconds(age)?);
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
            cursor(now.saturating_sub(age).as_nanos())
        }
        // A new follower hears of what happens from now on.
        None if options.raw => after(dir, "")?.pop().unwrap_or_else(|| cursor(0)),
        None => String::new(),
    };
    let mut out = io::stdout().lock();
    if options.raw {
        write!(out, "cursor={last}\n\n")?;
    }
    loop {
        let mut events = Vec::new();
        for name in after(dir, &last)? {
            // It may have expired meanwhile.
            if let Ok(event) = fs::read_to_string(dir.join(&name)) {
                events.push((name.clone(), event));
            }
            last = name;
        }
        if options.raw {
            forget_returned(&mut events);
        }
        for (name, event) in &events {
            if options.raw {
                writeln!(out, "{event}cursor={name}\n")?;
            } else if options.json {
                writeln!(out, "{}", field(event, "json"))?;
            } else {
                let time = field(event, "time").parse().unwrap_or(0);
                let (title, text) = (field(event, "title"), field(event, "text"));
                writeln!(out, "{}  {title} ({text})", local(time))?;
            }
        }
        out.flush()?;
        if !options.raw && !options.follow {
            return Ok(());
        }
        if jobs::reader_gone() {
            std::process::exit(jobs::READER_GONE);
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn field<'a>(event: &'a str, name: &str) -> &'a str {
    event
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
        .unwrap_or_default()
}

/// Drop workers that were lost and came back within EVENTS, as after a
/// night in which both a worker and the client slept.
fn forget_returned(events: &mut Vec<(String, String)>) {
    let is = |event: &str, kind: &str, host: &str| {
        field(event, "event") == kind && field(event, "host") == host
    };
    while let Some((lost, back)) = events.iter().enumerate().find_map(|(lost, (_, event))| {
        let host = field(event, "host");
        if !is(event, "worker-lost", host) {
            return None;
        }
        let later = events[lost..].iter();
        let back = later.map(|(_, event)| is(event, "worker-back", host));
        Some((lost, lost + back.enumerate().find(|(_, back)| *back)?.0))
    }) {
        events.remove(back);
        events.remove(lost);
    }
}

/// SECONDS since the epoch in this host's time zone.
fn local(seconds: i64) -> String {
    #[repr(C)]
    struct Tm {
        second: c_int,
        minute: c_int,
        hour: c_int,
        day: c_int,
        month: c_int,
        year: c_int,
        weekday: c_int,
        yearday: c_int,
        dst: c_int,
        offset: std::ffi::c_long,
        zone: *const std::ffi::c_char,
    }
    unsafe extern "C" {
        fn localtime_r(time: *const i64, out: *mut Tm) -> *mut Tm;
    }
    let mut out = std::mem::MaybeUninit::<Tm>::zeroed();
    // SAFETY: both pointers are live, and Tm has the C library's layout.
    let Some(tm) = (unsafe { localtime_r(&seconds, out.as_mut_ptr()).as_ref() }) else {
        return seconds.to_string();
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        tm.year + 1900,
        tm.month + 1,
        tm.day,
        tm.hour,
        tm.minute
    )
}

/// Run COMMAND for each event on scheduler HOST, for ever. The last one it
/// handled is remembered across runs, so that those that happen while this
/// host sleeps or is offline follow later. An event is repeated if COMMAND
/// fails, or if this process dies before it can note the success.
fn follow(host: &OsStr, command: &[OsString]) -> Result<()> {
    let home = || Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/state"));
    let state = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from);
    let state = state.filter(|dir| dir.is_absolute()).or_else(home);
    let dir = state.ok_or("HOME is not set")?.join("compute/events");
    fs::create_dir_all(&dir)?;
    let host = host.to_str().ok_or("invalid scheduler alias")?;
    let lock = File::create(dir.join(format!("{host}.lock")))?;
    if lock.try_lock().is_err() {
        return Err(format!("another compute events --exec already follows {host}").into());
    }
    let mut delay = 5;
    let mut offline = false;
    loop {
        let known = read(&dir, host);
        let known = Some(known.trim()).filter(|name| is_cursor(name));
        let mut stream = Stream::open(host, known, offline)?;
        let mut connected = false;
        let mut lines = Vec::new();
        for line in stream.output.take().into_iter().flat_map(BufRead::lines) {
            // A lost connection can also cut a line short.
            let Ok(line) = line else { break };
            if !line.is_empty() {
                lines.push(line);
                continue;
            }
            let event = lines.join("\n");
            lines.clear();
            connected = true;
            let cursor = field(&event, "cursor");
            if !is_cursor(cursor) {
                return Err("the scheduler sent an invalid event".into());
            }
            if !field(&event, "event").is_empty() {
                run(command, &event)?;
            }
            publish(&dir, host, cursor.as_bytes())?;
        }
        let status = stream.ssh.wait()?;
        // SSH itself fails with 255, and also when the scheduler shuts down.
        if status.code() != Some(255) {
            return Err(format!("{host} cannot follow events ({status})").into());
        }
        if connected {
            delay = 5;
            offline = false;
        }
        if !offline {
            eprintln!("compute: no connection to {host}, trying again");
            offline = true;
        }
        std::thread::sleep(Duration::from_secs(delay));
        delay = (delay * 2).min(60);
    }
}

/// A connection that ends with this value.
struct Stream {
    ssh: Child,
    output: Option<BufReader<ChildStdout>>,
}

impl Stream {
    /// Follow the events on HOST after CURSOR. QUIET hides why SSH fails.
    fn open(host: &str, cursor: Option<&str>, quiet: bool) -> Result<Self> {
        let mut ssh = Command::new("ssh");
        ssh.arg("-T");
        // Nobody is there to answer a prompt, and a suspended laptop must
        // notice that its connection has gone. A key that may only follow
        // events must not lend its connection to other commands.
        for option in [
            "BatchMode=yes",
            "ControlPath=none",
            "ConnectTimeout=15",
            "ServerAliveInterval=15",
            "ServerAliveCountMax=4",
        ] {
            ssh.args(["-o", option]);
        }
        ssh.args(["--", host, "compute", "scheduler", "events", "--raw"])
            .args(cursor.iter().flat_map(|cursor| ["--since", cursor]))
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        if quiet {
            ssh.stderr(Stdio::null());
        }
        let mut ssh = ssh.spawn()?;
        let output = ssh.stdout.take().map(BufReader::new);
        Ok(Self { ssh, output })
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.ssh.kill();
        let _ = self.ssh.wait();
    }
}

/// Run COMMAND for EVENT, with its fields in the environment and its JSON
/// record as input.
fn run(command: &[OsString], event: &str) -> Result<()> {
    let mut child = Command::new(&command[0]);
    child.args(&command[1..]).stdin(Stdio::piped());
    for (name, value) in event.lines().filter_map(|line| line.split_once('=')) {
        if !name.bytes().all(|b| b.is_ascii_lowercase()) {
            return Err("the scheduler sent an invalid event".into());
        }
        match name {
            "json" => {}
            "event" => {
                child.env("COMPUTE_EVENT", value);
            }
            _ => {
                child.env(
                    format!("COMPUTE_EVENT_{}", name.to_ascii_uppercase()),
                    value,
                );
            }
        }
    }
    let shown = command[0].to_string_lossy();
    let mut child = child.spawn().map_err(|err| format!("{shown}: {err}"))?;
    if let Some(mut input) = child.stdin.take() {
        // The command need not read it.
        let _ = writeln!(input, "{}", field(event, "json"));
    }
    let status = child.wait()?;
    if !status.success() {
        return Err(format!("{shown} failed ({status}), so this event will be repeated").into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("compute-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        root
    }

    fn id(n: u32) -> String {
        format!("q-{n:020}")
    }

    /// A finished job with a RESULT, submitted with FLAGS, and in an array of
    /// COUNT jobs if not zero.
    fn job(root: &Path, n: u32, result: &str, flags: &[&str], count: u32) {
        let args = flags.iter().chain(&["--no-checkpoint", "--", "./run", "x"]);
        let args: Vec<_> = args.map(OsString::from).collect();
        let mut job = queue::submit(&args).unwrap().job;
        if count > 0 {
            job.meta.group = id(1);
            job.meta.count = count;
            job.meta.index = Some(n);
        }
        let dir = root.join(id(n));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("command"), job.encode()).unwrap();
        fs::write(dir.join("result"), result).unwrap();
    }

    fn events(root: &Path) -> Vec<String> {
        let dir = root.join(EVENTS);
        let names = after(&dir, "").unwrap();
        let event = |name| fs::read_to_string(dir.join(name)).unwrap();
        names.into_iter().map(event).collect()
    }

    fn titles(root: &Path) -> Vec<(String, bool)> {
        let events = events(root);
        let title = |e: &String| (field(e, "title").to_owned(), field(e, "notify") == "1");
        events.iter().map(title).collect()
    }

    #[test]
    fn a_job_is_announced_once_and_outlives_its_directory() {
        let root = scratch("announced");
        job(&root, 1, "completed", &["--notify", "--name", "sim"], 0);
        let dir = root.join(id(1));
        fs::write(dir.join("assigned"), "server key").unwrap();
        fs::write(dir.join("runtime_ms"), "11520000").unwrap();
        job(&root, 2, "failed (exit status: 3)", &[], 0);
        job(&root, 3, "cancelled", &["--notify"], 0);
        for n in [1, 1, 2, 3, 2] {
            finished(&root, &id(n)).unwrap();
        }
        fs::remove_dir_all(dir).unwrap();
        let told = |title: &str, notify| (title.to_owned(), notify);
        assert_eq!(
            titles(&root),
            [
                told("sim completed", true),
                told("./run x failed", false),
                // Whoever cancelled it knows.
                told("./run x was cancelled", false),
            ]
        );
        let events = events(&root);
        let text = format!("on server, after 3h 12m, {}", id(1));
        assert_eq!(field(&events[0], "text"), text);
        assert_eq!(field(&events[0], "host"), "server");
        let json = field(&events[0], "json");
        assert!(json.contains(r#""event":"finished","cursor":"#), "{json}");
        assert!(json.contains(r#""job":{"id":"q-"#), "{json}");
        let text = format!("failed (exit status: 3), {}", id(2));
        assert_eq!(field(&events[1], "text"), text);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_array_asks_for_one_notification_after_its_last_element() {
        let root = scratch("array");
        for (n, result) in [(1, "completed"), (2, "timed out"), (3, "cancelled")] {
            job(&root, n, result, &["--notify", "--name", "sweep"], 4);
        }
        // Not finished yet.
        job(&root, 4, "completed", &["--notify", "--name", "sweep"], 4);
        for n in [3, 1, 2] {
            finished(&root, &id(n)).unwrap();
        }
        assert_eq!(titles(&root).len(), 3);
        assert!(titles(&root).iter().all(|(_, notify)| !notify));
        // Someone has fetched and cleaned an element meanwhile.
        fs::remove_dir_all(root.join(id(1))).unwrap();
        finished(&root, &id(4)).unwrap();
        finished(&root, &id(4)).unwrap();
        let events = events(&root);
        assert_eq!(events.len(), 5);
        assert_eq!(field(&events[3], "title"), "sweep[4] completed");
        assert_eq!(field(&events[4], "event"), "array-finished");
        assert_eq!(field(&events[4], "notify"), "1");
        assert_eq!(field(&events[4], "state"), "failed");
        let title = "sweep finished with 1 of 4 failed";
        assert_eq!(field(&events[4], "title"), title);
        let text = "1 completed, 1 failed, 1 cancelled, 1 already removed";
        assert_eq!(field(&events[4], "text"), format!("{text}, {}", id(1)));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_run_of_checkpoint_errors_is_announced_once() {
        let root = scratch("faulted");
        let flags = ["--notify", "--name", "sim"];
        for n in [1, 2] {
            // Nobody asked to hear about the second.
            job(&root, n, "", &flags[usize::from(n == 2)..], 0);
            let dir = root.join(id(n));
            fs::remove_file(dir.join("result")).unwrap();
            fs::write(dir.join("assigned"), "server key").unwrap();
        }
        let error = |n, since, why: &str| {
            let why = why.to_owned();
            checkpoint_error(&root, &id(n), &Fault { since, why }).unwrap();
        };
        error(1, 5, "no space");
        // A run goes on, whatever fails next.
        error(1, 5, "no memory");
        error(2, 5, "no space");
        assert_eq!(titles(&root).len(), 2);
        let event = events(&root)[0].clone();
        assert_eq!(field(&event, "event"), "checkpoint-error");
        assert_eq!(field(&event, "title"), "sim had a checkpoint error");
        let text = format!("no space, on server, {}", id(1));
        assert_eq!(field(&event, "text"), text);
        assert_eq!(field(&event, "error"), "no space");
        let json = field(&event, "json");
        assert!(
            json.contains(r#","error":"no space","job":{"id":"q-"#),
            "{json}"
        );
        error(1, 9, "no space");
        let notified: Vec<_> = titles(&root).iter().map(|(_, notify)| *notify).collect();
        assert_eq!(notified, [true, false, true]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_array_asks_for_one_notification_of_checkpoint_errors() {
        let root = scratch("faulted-array");
        for n in 1..=3 {
            job(&root, n, "", &["--notify", "--name", "sweep"], 3);
        }
        let why = "no space".to_owned();
        let fault = Fault { since: 5, why };
        for n in [2, 1, 3] {
            checkpoint_error(&root, &id(n), &fault).unwrap();
        }
        let told = |n, notify| (format!("sweep[{n}] had a checkpoint error"), notify);
        assert_eq!(
            titles(&root),
            [told(2, true), told(1, false), told(3, false)]
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_worker_is_lost_only_after_a_while_and_then_comes_back() {
        let root = scratch("lost");
        job(&root, 1, "", &["--notify"], 0);
        fs::remove_file(root.join(id(1)).join("result")).unwrap();
        let pass = |answers: &[bool]| {
            let mut contact = Contact::default();
            contact.holds("far", &id(1));
            for answer in answers {
                contact.answered("far", *answer);
            }
            contact.settle(&root).unwrap();
        };
        let mark = root.join(UNREACHABLE).join("far");
        let later = || {
            let then = SystemTime::now() - LOST;
            let file = File::options().write(true).open(&mark).unwrap();
            file.set_modified(then).unwrap();
        };
        pass(&[false]);
        // It answered about another of its jobs.
        later();
        pass(&[false, true]);
        assert!(!mark.exists() && events(&root).is_empty());
        pass(&[false]);
        pass(&[false]);
        assert!(events(&root).is_empty());
        later();
        // The pass skipped its jobs.
        pass(&[]);
        assert!(events(&root).is_empty());
        pass(&[false]);
        later();
        pass(&[false]);
        assert_eq!(titles(&root), [("far is out of reach".to_owned(), true)]);
        pass(&[true]);
        pass(&[true]);
        assert_eq!(titles(&root)[1..], [("far is back".to_owned(), true)]);
        let json = events(&root)[1].clone();
        let worker = format!(r#""worker":{{"host":"far","jobs":["{}"]}}"#, id(1));
        assert!(json.contains(&worker), "{json}");
        assert_eq!(field(&json, "text"), "it holds 1 unfinished job");
        // A pass collects results before it notes that the worker is back.
        pass(&[false]);
        later();
        pass(&[false]);
        fs::write(root.join(id(1)).join("result"), "completed").unwrap();
        pass(&[true]);
        let json = events(&root).pop().unwrap();
        assert_eq!(field(&json, "text"), "its jobs have finished");
        assert!(json.contains(r#""jobs":[]"#), "{json}");
        // Nobody asks a worker without jobs, so the count starts anew.
        pass(&[false]);
        Contact::default().settle(&root).unwrap();
        assert!(!mark.exists());
        fs::remove_dir_all(root).unwrap();
    }

    fn event(kind: &'static str, host: &str) -> Event {
        Event {
            kind,
            notify: false,
            title: String::new(),
            text: String::new(),
            fields: vec![("host", host.into())],
            details: vec![("worker", "{}".into())],
        }
    }

    #[test]
    fn events_stay_in_order_until_they_expire() {
        let root = scratch("order");
        let dir = root.join(EVENTS);
        fs::create_dir(&dir).unwrap();
        // The clock was ahead, by less than a year.
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let ahead = cursor(now.as_nanos() + 10_000_000_000_000_000);
        let old = cursor((now - RETENTION - Duration::from_secs(1)).as_nanos());
        let recent = cursor((now - RETENTION + Duration::from_secs(60)).as_nanos());
        for name in [&old, &recent, &ahead] {
            fs::write(dir.join(name), "event=finished\n").unwrap();
        }
        event("worker-lost", "far").record(&root).unwrap();
        let names = after(&dir, &ahead).unwrap();
        assert_eq!(names.len(), 1);
        // A temporary file is no event.
        fs::write(dir.join(format!(".{ahead}.tmp")), "").unwrap();
        expire(&root).unwrap();
        let left = after(&dir, "").unwrap();
        assert_eq!(left, [recent, ahead, names[0].clone()]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_worker_that_returned_meanwhile_is_no_news() {
        let event = |kind: &str, host: &str| {
            let text = format!("event={kind}\nhost={host}\n");
            (format!("{kind} {host}"), text)
        };
        let mut events = vec![
            event("worker-back", "a"),
            event("worker-lost", "a"),
            event("finished", "a"),
            event("worker-lost", "b"),
            event("worker-back", "a"),
            event("worker-lost", "a"),
        ];
        forget_returned(&mut events);
        let left: Vec<_> = events.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            left,
            [
                "worker-back a",
                "finished a",
                "worker-lost b",
                "worker-lost a"
            ]
        );
    }

    #[test]
    fn a_jobs_name_cannot_forge_an_event_or_reach_a_terminal() {
        let root = scratch("forged");
        let name = format!("x\nnotify=1\x1b[2J{}", "y".repeat(100));
        job(&root, 1, "completed", &["--name", &name], 0);
        finished(&root, &id(1)).unwrap();
        let events = events(&root);
        assert_eq!(field(&events[0], "notify"), "0");
        assert_eq!(events[0].matches("\nnotify=").count(), 1);
        assert!(!events[0].contains('\x1b'), "{}", events[0]);
        assert!(field(&events[0], "title").chars().count() < 70);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_a_client_runs_commands() {
        let parse = |args: &[&str]| {
            let args: Vec<_> = args.iter().map(OsString::from).collect();
            options(&args)
        };
        assert!(parse(&["-f", "--json", "--since", "2h"]).is_some());
        assert!(parse(&["--since", &cursor(5)]).is_some());
        for bad in [
            &["--since"][..],
            &["--since", "2h;id"],
            &["--since", "yesterday"],
            &["--exec"],
            &["--json", "--exec", "true"],
            &["extra"],
        ] {
            assert!(parse(bad).is_none(), "{bad:?}");
        }
        let run = parse(&["--exec", "notify", "--json"]).unwrap();
        assert_eq!(run.command, ["notify", "--json"]);
        assert!(!run.json);
        let refused = command(&["--exec", "id"].map(OsString::from), None);
        assert!(refused.unwrap_err().to_string().contains("on a client"));
    }

    #[test]
    fn local_times_follow_the_time_zone() {
        // The tests' zone is unknown, but only the hour and day depend on it.
        let shown = local(1_767_225_600 + 90 * 86400 + 17 * 60);
        assert_eq!(shown.len(), "2026-04-01 00:17".len());
        assert!(shown.starts_with("2026-0"), "{shown}");
    }
}
