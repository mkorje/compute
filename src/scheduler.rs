//! Durable store-and-forward scheduling. Never reassign a delivery
//! once a worker may have accepted it, even if SSH loses the acknowledgement.
//! The one exception is a job its worker reports withdrawn, because it was
//! draining or could not start the job, which it removed from its queue
//! before answering.
use crate::{
    events::{self, Contact},
    faults, history,
    jobs::{self, read},
    queue::{self, publish},
    select, transfer,
};
use std::{
    env,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime},
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub fn workers() -> Result<Vec<String>> {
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

/// How to rank workers, from the unit of the dispatch service.
fn placement() -> Result<select::Placement> {
    match env::var("COMPUTE_PLACEMENT") {
        Ok(value) => value.parse(),
        Err(env::VarError::NotPresent) => Ok(select::Placement::default()),
        Err(error) => Err(format!("COMPUTE_PLACEMENT: {error}").into()),
    }
}

/// The configured workers that TARGET allows, or an error if there are none.
pub fn eligible(target: &str) -> Result<Vec<String>> {
    let mut list = workers()?;
    list.retain(|h| target == "auto" || h == target);
    if list.is_empty() {
        return Err("target not configured on scheduler".into());
    }
    Ok(list)
}

// Why nothing can be done about a job that is on HOST, which the scheduler no
// longer lists.
fn removed(host: &str) -> String {
    format!("assigned worker removed: {host}")
}

/// Why each eligible worker could not start a held job at the last pass:
/// one line per worker with the host, 1 if the reason lasts, and the reason.
pub const WAITING: &str = "waiting";
/// Created when the scheduler starts holding a job, so its age is the wait.
const HELD_SINCE: &str = "held_since";
/// Marks a job that waits on its worker for the worker's hours. Its age is
/// the time since the worker last said when they start.
const OFF_HOURS: &str = "off_hours";
/// Marks a job whose inputs the scheduler drops once it starts.
pub const RELEASE: &str = "release_input";
/// Marks a job whose inputs the scheduler has dropped.
const RELEASED: &str = "input_released";
/// The job whose original inputs this job's inputs copy. Forks, array
/// elements and retries share their source's origin, so a worker that
/// already holds those inputs needs no second copy.
pub const ORIGIN: &str = "origin";
/// On a worker, the origin of a job whose scheduler drops its inputs. The
/// worker keeps them until a day after the job was collected.
pub const KEEPS: &str = "keeps_inputs";
/// The origin of the last inputs from the same directory before a job's own.
/// The worker that gets the job may keep a copy of those.
pub const RESEMBLES: &str = "resembles";
/// The key of the copy of a job's inputs that the submitting host's own
/// worker took. Only that worker knows it.
pub const OFFER: &str = "offer";

/// The origin of the inputs of the job in DIR. Jobs from before origins
/// were recorded are their own.
pub fn origin(dir: &Path) -> String {
    let origin = read(dir, ORIGIN);
    if queue::is_id(&origin) {
        return origin;
    }
    dir.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_owned()
}

/// The scheduler's copy of the original inputs of the uncollected job in DIR,
/// if it came with any and the scheduler still holds them.
pub fn inputs(dir: &Path) -> Option<PathBuf> {
    if dir.join(RELEASED).exists() || matches!(read(dir, "input_bytes").as_str(), "" | "0") {
        return None;
    }
    // An interrupted collection may have renamed them already.
    let held = ["submitted", "work"].map(|name| dir.join(name));
    held.into_iter()
        .find(|tree| tree.symlink_metadata().is_ok_and(|m| m.is_dir()))
}

// Collection renames the pristine tree before installing results, so until
// then work still holds it. Callers hold the job lock, as collection does.
pub fn clone_input(dir: &Path) -> Result<String> {
    let mut source = dir.join("submitted");
    if !source.try_exists()? {
        if dir.join(RELEASED).exists() {
            return recover_input(dir);
        }
        if dir.join("assigned").exists() && dir.join("result").exists() {
            return Err("missing original inputs".into());
        }
        source = dir.join("work");
    }
    if !source.symlink_metadata()?.is_dir() {
        return Err("invalid original inputs".into());
    }
    let root = queue::root();
    let lock = crate::reclaim::upload_lock(&root)?;
    lock.lock_shared()?;
    let token = crate::transfer::upload_token()?;
    let dest = root.join(format!(".upload-{token}"));
    let result = if crate::btrfs::native(&source)? {
        // The new job's directory cannot take over a read-only one.
        crate::btrfs::snapshot(&source, &dest, false)
    } else {
        crate::btrfs::copy_tree(&source, &dest)
    };
    if let Err(err) = result {
        discard_upload(&token);
        return Err(err.into());
    }
    Ok(token)
}

// The scheduler has dropped the original inputs of the job in DIR, so copy
// them back from the worker that it went to.
fn recover_input(dir: &Path) -> Result<String> {
    let released = "the scheduler released its inputs (--release-input)";
    let assigned = read(dir, "assigned");
    let Some((host, _)) = assigned.split_once(' ') else {
        return Err(format!("{released}, so resubmit it").into());
    };
    let root = queue::root();
    let lock = crate::reclaim::upload_lock(&root)?;
    lock.lock_shared()?;
    let token = transfer::upload_token()?;
    let bytes = read(dir, "input_bytes").parse().unwrap_or(0);
    let claim = crate::storage::admit(&root, &token, bytes)?;
    let source = format!(".input-{}/tree/", origin(dir));
    let dest = root.join(format!(".upload-{token}"));
    eprintln!("compute: copying the inputs back from {host}");
    if let Err(err) = transfer::pull(host, &source, &dest, dir, claim.as_ref()) {
        discard_upload(&token);
        return Err(format!(
            "{released}, and {host} did not send them back ({err}). Try again once it is reachable, or resubmit the job if it has no copy left"
        )
        .into());
    }
    // Whoever gave up on a long copy may ask again, so start nothing.
    if crate::jobs::reader_gone() {
        discard_upload(&token);
        return Err("interrupted".into());
    }
    Ok(token)
}

/// Clone the original inputs of job SOURCE for a new job on TARGET, without
/// another upload.
pub fn fork_input(source: &str, target: &str) -> Result<String> {
    // They may cross the network, so find a wrong target first.
    eligible(target)?;
    let unknown = "unknown job to take inputs from";
    if !queue::is_id(source) {
        return Err(unknown.into());
    }
    let dir = queue::root().join(source);
    if !dir.join("command").is_file() {
        return Err(unknown.into());
    }
    // Collection renames the original tree, so let it finish first.
    let lock = File::open(&dir)?;
    lock.lock()?;
    clone_input(&dir)
}

/// The inputs of a new job.
#[derive(Clone, Copy)]
pub struct Input<'a> {
    /// The key of their upload.
    pub key: &'a str,
    /// The job whose original inputs they copy, if not its own.
    pub origin: Option<&'a str>,
    /// The copy that the client handed to the worker on its own host, if any.
    pub offer: Option<&'a str>,
    /// What the client copied them from, if it says so.
    pub source: Option<&'a str>,
    /// The origin of the last inputs from there before these.
    pub resembled: Option<&'a str>,
}

/// Where the inputs of a fork or retry come from.
#[derive(Default)]
pub struct Lineage {
    origin: Option<String>,
    source: Option<String>,
}

impl Lineage {
    /// Those of the job in DIR.
    pub fn of(dir: &Path) -> Self {
        Self {
            origin: Some(origin(dir)),
            source: Some(read(dir, crate::offer::SOURCE)),
        }
    }

    /// The copy of the job's inputs with KEY.
    pub fn input<'a>(&'a self, key: &'a str) -> Input<'a> {
        Input {
            key,
            origin: self.origin.as_deref(),
            offer: None,
            source: self.source.as_deref(),
            resembled: None,
        }
    }
}

/// Hold a job for placement.
pub fn hold(
    data: &[u8],
    input: Option<Input>,
    target: &str,
    wake: bool,
    release: bool,
) -> Result<String> {
    let root = queue::root();
    let settle = |input: Input| {
        input.offer.map(token).transpose()?;
        // rsync syncs only the files it receives, not the links.
        if crate::offer::based(input.key) {
            transfer::sync(&root)?;
            crate::offer::discard(input.key)?;
        }
        let latest = match (input.origin, input.source) {
            (None, Some(source)) => crate::offer::latest(&root, source)?,
            _ => None,
        };
        Ok(latest.map(|(dir, _)| origin(&dir)))
    };
    let result = input.map_or(Ok(None), settle).and_then(|resembled| {
        eligible(target)?;
        let input = input.map(|input| Input {
            resembled: resembled.as_deref(),
            ..input
        });
        crate::batch::submit(data, input, target, wake, release)
    });
    if result.is_err()
        && let Some(input) = input
    {
        discard_upload(input.key);
    }
    result
}

// Invalid dependency references can reject a submission after the input
// transfer. Only remove unused upload directories with valid tokens.
pub fn discard_upload(key: &str) {
    let Ok(key) = token(key) else {
        return;
    };
    let path = queue::root().join(format!(".upload-{key}"));
    if path.symlink_metadata().is_ok_and(|m| m.is_dir())
        && let Err(e) = crate::btrfs::remove(&path)
    {
        eprintln!("compute: could not reclaim unused upload: {e}");
    }
}

// With --release-input, drop the scheduler's copy of the inputs once the
// worker reports that the job started, since it can no longer be handed
// back. Retry then takes the worker's copy.
fn release_input(dir: &Path) -> Result<()> {
    if !dir.join(RELEASE).exists() || dir.join(RELEASED).exists() {
        return Ok(());
    }
    // Workers keep no copy of empty files, which take no space here either.
    if read(dir, "input_bytes") == "0" {
        return Ok(());
    }
    let work = dir.join("work");
    if work.symlink_metadata().is_ok() {
        crate::btrfs::remove(&work)?;
    }
    publish(dir, RELEASED, b"")?;
    Ok(())
}

// Stage the inputs of job ID in DIR on HOST. A worker that already holds
// inputs from the same origin copies them locally instead of receiving
// them again, and one that receives them keeps a copy for the next job. A
// worker on the submitting host may hold a copy that the client offered it,
// and receives only what differs. Workers that predate this refuse all of
// these requests and receive every copy.
fn stage_inputs(dir: &Path, id: &str, host: &str) -> Result<String> {
    let shared = read(dir, "input_bytes").parse::<u64>().unwrap_or(0) > 0;
    let origin = origin(dir);
    let key = transfer::upload_token()?;
    let quiet = |verb: &str, subject: &str| {
        ssh(host)
            .args([verb, subject, &key])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    };
    if shared && quiet("queue-reuse", &origin) {
        eprintln!("compute: {id} reuses the inputs of {origin} already on {host}");
        return Ok(key);
    }
    let offer = read(dir, OFFER);
    let offered = shared && token(&offer).is_ok() && quiet("queue-claim", &offer);
    if offered {
        eprintln!("compute: {id} was submitted on {host}, which has its inputs");
    }
    let resembled = read(dir, RESEMBLES);
    let held = if offered {
        transfer::Held::Offered
    } else if shared && queue::is_id(&resembled) {
        transfer::Held::Perhaps(&resembled)
    } else {
        transfer::Held::Nothing
    };
    let host_name = Some(host.as_ref());
    let work = dir.join("work");
    let found = transfer::stage_as(&key, queue::DEFAULT_ROOT, host_name, &work, held)?;
    if found && !offered {
        eprintln!("compute: {id} resembles the inputs of {resembled} already on {host}");
    }
    if shared {
        quiet("queue-keep", &origin);
    }
    Ok(key)
}

pub fn ssh(host: &str) -> Command {
    ssh_with(host, &[])
}

/// The same with further SSH OPTIONS.
pub fn ssh_with(host: &str, options: &[&str]) -> Command {
    let mut cmd = Command::new("ssh");
    if Path::new(SSH_CONFIG).is_file() {
        cmd.args(["-F", SSH_CONFIG]);
    }
    cmd.arg("-T");
    for option in ["BatchMode=yes", "ConnectTimeout=5"].iter().chain(options) {
        cmd.args(["-o", option]);
    }
    cmd.args(["--", host, "compute"]);
    cmd
}

/// S, if it could be the token of an upload or a delivery.
pub fn token(s: &str) -> Result<&str> {
    if !queue::is_token(s) {
        return Err("invalid delivery token".into());
    }
    Ok(s)
}

// The worker keeps an uncollected result safe from retention until acknowledged.
// EXTRA holds the scheduler's name for this worker with a delivery and the
// origin of inputs to keep, or what else to report with a poll. Workers have
// always ignored what they do not know there.
pub fn worker(action: &str, id: &str, key: &str, extra: &[String]) -> Result<()> {
    if !queue::is_id(id) {
        return Err("invalid job id".into());
    }
    let key = token(key)?;
    let dir = queue::root().join(id);
    if action == "queue-deliver" {
        let data = queue::payload()?;
        let keeps = extra.get(1).map(String::as_str);
        let keeps = keeps.filter(|origin| queue::is_id(origin));
        let delivery = queue::Delivery { id, keeps };
        queue::store(&data, Some(key), None, Some(delivery))?;
        // The scheduler's name for this worker, for the job's record.
        if let Some(host) = extra.first()
            && crate::validate_name(host).is_ok()
        {
            publish(&dir, "host", host.as_bytes())?;
        }
        return Ok(());
    }
    // A delivery that never reached the queue can be placed again.
    if matches!(action, "queue-poll" | "queue-withdraw") && queue::void(id, key)? {
        println!("absent");
        return Ok(());
    }
    if read(&dir, "delivery") != key {
        return Err("missing or mismatched delivery receipt".into());
    }
    if matches!(action, "queue-poll" | "queue-withdraw") {
        queue::withdraw(id, action == "queue-withdraw")?;
    }
    if dir.join("result").exists() {
        if action == "queue-ack" {
            publish(&dir, "collected", b"")?;
        }
        if read(&dir, "result") == queue::WITHDRAWN && !dir.join("started").exists() {
            if dir.join("unstartable").exists() {
                let error = read(&dir, "start_error");
                println!("unstartable {} {error}", read(&dir, "priority"));
            } else {
                println!("withdrawn {}", read(&dir, "priority"));
            }
        } else {
            println!("done");
        }
    } else if queue::root().join("pending").join(id).exists() {
        let job = queue::decode(&fs::read(dir.join("command"))?)?;
        println!("pending {}", crate::jobs::state(&dir, job.request.gpu));
        if let Some(fault) = faults::report(&dir, extra) {
            println!("{fault}");
        }
    } else {
        return Err("incomplete delivery".into());
    }
    Ok(())
}

/// Attempts to collect a result that its worker cannot read as a whole.
const COLLECTIONS: usize = 3;
/// The time between two that count, since its trouble may pass.
const COLLECT_AGAIN: Duration = Duration::from_secs(60);
/// How many of them have failed.
const UNREADABLE: &str = "unreadable";

// Collect the result of the job in DIR from HOST. Returns what is missing once
// HOST has failed COLLECTIONS times to read it, but has sent everything else.
fn collect_result(dir: &Path, id: &str, host: &str) -> Result<Option<transfer::Unreadable>> {
    let lost = match transfer::collect(host, id, dir) {
        Ok(()) => return Ok(None),
        Err(err) => *err.downcast::<transfer::Unreadable>()?,
    };
    let last = dir.join(UNREADABLE).metadata().and_then(|m| m.modified());
    let again = !last.is_ok_and(|t| t.elapsed().is_ok_and(|t| t < COLLECT_AGAIN));
    let failed = read(dir, UNREADABLE).parse().unwrap_or(0) + usize::from(again);
    if failed < COLLECTIONS {
        if again {
            publish(dir, UNREADABLE, failed.to_string().as_bytes())?;
        }
        return Err(format!("{host} cannot read all of the result yet, {lost}").into());
    }
    Ok(Some(lost))
}

// VERB is queue-poll, or queue-withdraw to ask for an unstarted job back.
fn collect(
    dir: &Path,
    id: &str,
    host: &str,
    key: &str,
    verb: &str,
    contact: &mut Contact,
) -> Result<()> {
    let response = ssh(host)
        .args([verb, id, key, faults::ASK, faults::ASK_FAILING])
        .output()?;
    // SSH's own failures.
    contact.answered(host, response.status.code() != Some(255));
    if !response.status.success() {
        return Err("worker unavailable or receipt missing, keeping assignment".into());
    }
    let (reply, fault) = faults::split(&response.stdout);
    if let Some(state) = reply.strip_prefix(b"pending ") {
        publish(dir, "progress", state.trim_ascii())?;
        // The job runs on whether or not anyone hears.
        if let Some(fault) = fault
            && let Err(e) = events::checkpoint_error(&queue::root(), id, &fault)
        {
            eprintln!("{id}: cannot record its checkpoint error: {e}");
        }
        // Only a started job reports itself running.
        if state.starts_with(b"running") {
            release_input(dir)?;
        }
        return Ok(());
    }
    if let Some(priority) = reply.strip_prefix(b"withdrawn ") {
        return hand_back(dir, id, host, key, priority.trim_ascii(), None);
    }
    if reply == b"absent\n" {
        // The worker discarded the interrupted delivery, so it cannot start.
        let error = "the delivery did not reach the worker's queue";
        record_failure(dir, host, key, error)?;
        eprintln!("{id}: {host} discarded an interrupted delivery");
        return forget_assignment(dir, id, host);
    }
    if let Some(reply) = reply.strip_prefix(b"unstartable ") {
        let reply = String::from_utf8_lossy(reply.trim_ascii());
        let (priority, error) = reply.split_once(' ').unwrap_or((&reply, ""));
        return hand_back(dir, id, host, key, priority.as_bytes(), Some(error));
    }
    if reply != b"done\n" {
        return Err("unexpected worker response".into());
    }
    release_input(dir)?;
    let work = dir.join("returned");
    let lost = collect_result(dir, id, host)?;
    // Rename before publishing success. A crash between renames can resume.
    if !dir.join(RELEASED).exists() && !dir.join("submitted").exists() {
        fs::rename(dir.join("work"), dir.join("submitted"))?;
    } else if dir.join("work").symlink_metadata().is_ok() {
        // From such a pass, which may have collected less than this one.
        crate::btrfs::remove(&dir.join("work"))?;
    }
    fs::rename(&work, dir.join("work"))?;
    let mut result = fs::read(dir.join("received-result"))?;
    if let Some(lost) = lost {
        eprintln!("{id}: {host} still cannot read all of the result, {lost}");
        queue::note(dir, &format!("could not collect {lost}"));
        // Jobs that depend on it must not run without these files.
        if result == b"completed" {
            result = format!("failed to collect {lost}").into_bytes();
        }
    }
    publish(dir, "result", &result)?;
    crate::roots::release(dir)?;
    // The result supersedes any snapshot of the running job.
    for name in ["snapshot", "snapshot-new"] {
        if dir.join(name).symlink_metadata().is_ok() {
            crate::btrfs::remove(&dir.join(name))?;
        }
    }
    Ok(())
}

/// Collect a stable copy of an unfinished job's working tree from its
/// worker. Returns the part of the job to fetch: its collected result once
/// there is one, or the new snapshot.
pub fn snapshot(id: &str) -> Result<&'static str> {
    let dir = queue::root().join(id);
    if !dir.join("command").is_file() {
        return Err("unknown job".into());
    }
    // Dispatch skips the job meanwhile, and snapshots take turns.
    let lock = File::open(&dir)?;
    lock.lock()?;
    if dir.join("result").exists() {
        return Ok("work");
    }
    let assigned = read(&dir, "assigned");
    let Some((host, key)) = assigned.split_once(' ') else {
        return Err("the job has not reached a worker yet".into());
    };
    let key = token(key)?;
    let control = |args: &[&str]| {
        ssh(host)
            .args(["worker-control", id, key])
            .args(args)
            .stdout(Stdio::null())
            .status()
    };
    if !control(&["snapshot", id])?.success() {
        return Err(format!("{host} could not take a snapshot").into());
    }
    let partial = dir.join("snapshot-new");
    if partial.symlink_metadata().is_ok() {
        crate::btrfs::remove(&partial)?;
    }
    let copied = transfer::pull(host, &format!(".snapshot-{id}/"), &partial, &dir, None);
    let _ = control(&["snapshot", id, "--remove"]);
    if let Err(err) = copied {
        if partial.symlink_metadata().is_ok() {
            crate::btrfs::remove(&partial)?;
        }
        return Err(err);
    }
    let current = dir.join("snapshot");
    if current.symlink_metadata().is_ok() {
        crate::btrfs::remove(&current)?;
    }
    fs::rename(&partial, &current)?;
    File::open(&dir)?.sync_all()?;
    Ok("snapshot")
}

/// Ask HOST, if collected job ID ran there, to let a client on that host copy
/// the result from the worker. Returns the grant to name.
pub fn grant(id: &str, host: &str) -> Result<String> {
    let dir = queue::root().join(id);
    if !dir.join("result").exists() {
        return Err("result not collected yet".into());
    }
    let assigned = read(&dir, "assigned");
    let Some((_, key)) = assigned.split_once(' ').filter(|(h, _)| *h == host) else {
        return Err(format!("the job did not run on {host}").into());
    };
    let key = token(key)?;
    let reply = ssh(host)
        .args(["worker-control", id, key, "grant", id])
        .output()?;
    if !reply.status.success() {
        return Err(format!("{host} no longer holds the result").into());
    }
    let grant = String::from_utf8(reply.stdout)?.trim().to_owned();
    token(&grant)?;
    Ok(grant)
}

/// Handbacks after failed starts before the scheduler gives up on a job.
const START_HANDBACKS: usize = 3;

// The worker returned the job unstarted, so dispatch places it again.
// Its copy is removed afterwards, or replaced by a later delivery. A worker
// that failed to start the job is recorded once per delivery.
fn hand_back(
    dir: &Path,
    id: &str,
    host: &str,
    key: &str,
    priority: &[u8],
    failure: Option<&str>,
) -> Result<()> {
    if !ssh(host)
        .args(["queue-ack", id, key])
        .stdout(Stdio::null())
        .status()?
        .success()
    {
        return Err("acknowledgement of the returned job pending".into());
    }
    if matches!(priority, b"high" | b"normal" | b"low") {
        publish(dir, "priority", priority)?;
    }
    if let Some(error) = failure {
        record_failure(dir, host, key, error)?;
        eprintln!("{id}: {host} could not start it: {error}");
    }
    forget_assignment(dir, id, host)?;
    let _ = ssh(host)
        .args(["worker-control", id, key, "clean", id])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    Ok(())
}

// Count a worker's failure to start the job, once per delivery.
fn record_failure(dir: &Path, host: &str, key: &str, error: &str) -> Result<()> {
    let mut failures = read(dir, "start_handbacks");
    if !failures.lines().any(|line| line == format!("{host} {key}")) {
        failures.push_str(&format!("{host} {key}\n"));
        publish(dir, "start_handbacks", failures.as_bytes())?;
    }
    publish(dir, "start_error", error.as_bytes())?;
    Ok(())
}

// Let the next pass place a job that HOST no longer holds.
fn forget_assignment(dir: &Path, id: &str, host: &str) -> Result<()> {
    // A follower waits for progress before it follows a new assignment.
    for name in ["progress", "assigned"] {
        queue::remove_if_exists(&dir.join(name))?;
    }
    File::open(dir)?.sync_all()?;
    eprintln!("{id}: returned by {host}");
    Ok(())
}

/// Prefer workers that have not failed to start the job. Give up after
/// repeated failures.
fn untried(hosts: Vec<String>, failed: &[&str]) -> Option<Vec<String>> {
    if failed.len() >= START_HANDBACKS {
        return None;
    }
    let fresh: Vec<String> = hosts
        .iter()
        .filter(|h| !failed.contains(&h.as_str()))
        .cloned()
        .collect();
    Some(if fresh.is_empty() { hosts } else { fresh })
}

// The workers that may take the job, or None once it failed to start too
// often.
fn candidates(dir: &Path, target: &str) -> Result<Option<Vec<String>>> {
    let failures = read(dir, "start_handbacks");
    let failed: Vec<&str> = failures
        .lines()
        .filter_map(|l| l.split(' ').next())
        .collect();
    Ok(untried(eligible(target)?, &failed))
}

/// How long a held job waits before it reserves the worker closest to
/// fitting it, so that later jobs cannot keep taking what it needs.
const STARVING: Duration = Duration::from_secs(300);

/// How long a delivered job may wait unstarted before another worker that
/// could start it takes it over. Several jobs delivered together start a
/// few seconds apart.
const STUCK: Duration = Duration::from_secs(120);

/// How long until a worker that does not answer gets another wake packet for
/// the same job.
const WAKE_AGAIN: Duration = Duration::from_secs(300);

/// How old the hours of a worker that holds a job until they start may get.
/// It reports at least a week of them, but they could change.
const ASK_HOURS: Duration = Duration::from_secs(3600);

// The eligible worker that could start the job now, if it has waited
// unstarted on HOST for too long. That worker's share is counted for the
// rest of this pass. A worker reports a job that has run there in other
// words, such as retrying, since it would refuse to give that job up.
fn stuck(
    dir: &Path,
    id: &str,
    host: &str,
    target: &str,
    fleet: &mut select::Fleet,
) -> Result<Option<String>> {
    if dir.join("paused").exists()
        || queue::paused(&queue::root())
        || !matches!(
            read(dir, "progress").as_str(),
            "queued" | "waiting for disk space"
        )
        || dir
            .join("assigned")
            .metadata()?
            .modified()?
            .elapsed()
            .ok()
            .is_none_or(|t| t < STUCK)
    {
        return Ok(None);
    }
    let Some(mut others) = candidates(dir, target)? else {
        return Ok(None);
    };
    others.retain(|h| h != host);
    let mut job = queue::decode(&fs::read(dir.join("command"))?)?;
    history::expect(&queue::root(), &mut job);
    let input = read(dir, "input_bytes").parse().unwrap_or(0);
    let Some(other) = fleet.place(&job, &others, input) else {
        return Ok(None);
    };
    fleet.commit(&other, &job, input);
    eprintln!("{id}: still waiting on {host} while {other} can start it, withdrawing");
    Ok(Some(other))
}

// The worker's or scheduler's result stands whether or not anyone hears.
fn announce(id: &str) {
    if let Err(e) = events::finished(&queue::root(), id) {
        eprintln!("{id}: cannot record that it finished: {e}");
    }
}

/// Announce job ID in DIR, which ended while no worker had it, and be done with
/// it. The caller holds its lock. Until the route is gone, each pass tries
/// again, so a crash loses nothing.
pub fn close(dir: &Path, id: &str) -> Result<()> {
    announce(id);
    crate::roots::release(dir)?;
    fs::remove_file(dir.join("route"))?;
    Ok(File::open(dir)?.sync_all()?)
}

/// Send each of HOSTS that has a wake target a packet for the job in DIR,
/// at most every five minutes.
fn wake_for(dir: &Path, hosts: &[String]) -> Result<()> {
    let recent = |t: SystemTime| t.elapsed().is_ok_and(|t| t < WAKE_AGAIN);
    let last = dir.join("wake").metadata().and_then(|m| m.modified());
    if hosts.is_empty() || last.is_ok_and(recent) {
        return Ok(());
    }
    for host in hosts {
        if Path::new("/etc/compute/wake").join(host).exists() {
            crate::wake::send(host)?;
        }
    }
    publish(dir, "wake", b"")?;
    Ok(())
}

/// The state of a job that its worker's monitor pauses for REASON.
fn paused_for(reason: &str) -> String {
    let cause = queue::describe_pause(&format!("monitor:{reason}"));
    format!("paused ({cause})")
}

/// Note whether the job in DIR waits for the hours of HOST, which has just
/// answered, and keep what the scheduler knows of those hours fresh.
fn mind_hours(dir: &Path, host: &str, fleet: &mut select::Fleet) -> Result<()> {
    let marker = dir.join(OFF_HOURS);
    let state = read(dir, "progress");
    // Right after a sleep, which may be a short one, the monitor has yet to
    // say anything.
    if state.starts_with(&paused_for(crate::pressure::UNAVAILABLE)) {
        return Ok(());
    }
    if dir.join("result").exists()
        || !state.starts_with(&paused_for(crate::pressure::OUTSIDE_HOURS))
    {
        queue::remove_if_exists(&marker)?;
        return Ok(());
    }
    let recent = |t: SystemTime| t.elapsed().is_ok_and(|t| t < ASK_HOURS);
    let asked = marker.metadata().and_then(|m| m.modified());
    if !asked.is_ok_and(recent) && fleet.unreachable(&[host.to_owned()]).is_empty() {
        // Without them, the worker would seem open at any time.
        for (_, closed) in fleet.hours().filter(|(h, _)| *h == host) {
            crate::wake::remember(host, closed)?;
        }
        publish(dir, OFF_HOURS, b"")?;
    }
    Ok(())
}

/// Wake HOST, which does not answer, for the job in DIR if that stopped for
/// the worker's hours and they have started. If the worker went to sleep with
/// the job for any other reason, that may have been someone's choice.
fn resume_hours(dir: &Path, host: &str) -> Result<()> {
    if !dir.join(OFF_HOURS).exists()
        || dir.join("paused").exists()
        || queue::paused(&queue::root())
        || crate::wake::closed(host)
    {
        return Ok(());
    }
    wake_for(dir, &[host.to_owned()])
}

fn dispatch(dir: &Path, id: &str, fleet: &mut select::Fleet, contact: &mut Contact) -> Result<()> {
    let route = read(dir, "route");
    let Some((target, wake)) = route.split_once(' ') else {
        return Ok(());
    };
    let assigned = read(dir, "assigned");
    // The worker that takes over a withdrawn job. The worker it left still
    // looks able to start it, so the next pass could choose it again.
    let mut successor = None;
    if let Some((host, key)) = assigned.split_once(' ') {
        if !workers()?.iter().any(|h| h == host) {
            return Err(removed(host).into());
        }
        let key = token(key)?;
        if !dir.join("result").exists() {
            successor = stuck(dir, id, host, target, fleet)?;
            let verb = match successor {
                Some(_) => "queue-withdraw",
                None => "queue-poll",
            };
            let collected = collect(dir, id, host, key, verb, contact);
            let minded = match &collected {
                Ok(()) if wake == "1" => mind_hours(dir, host, fleet),
                Err(_) if wake == "1" && contact.silent(host) => resume_hours(dir, host),
                _ => Ok(()),
            };
            if let Err(e) = minded {
                eprintln!("{id}: cannot follow the hours of {host}: {e}");
            }
            collected?;
        }
        if dir.join("result").exists() {
            announce(id);
            if let Err(e) = history::learn(&queue::root(), id) {
                eprintln!("{id}: cannot remember what it used: {e}");
            }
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
        if successor.is_none() || dir.join("assigned").exists() {
            return Ok(());
        }
    }
    let ready = dir.join("result").exists() || crate::batch::ready(dir)?;
    if dir.join("result").exists() {
        return close(dir, id);
    }
    if !ready {
        return Ok(());
    }
    if dir.join("paused").exists() || queue::paused(&queue::root()) {
        return Ok(());
    }
    let Some(hosts) = candidates(dir, target)? else {
        let error = read(dir, "start_error");
        queue::conclude(dir, &format!("failed to start ({error})"))?;
        return close(dir, id);
    };
    let data = fs::read(dir.join("command"))?;
    let mut job = queue::decode(&data)?;
    job.meta.priority = read(dir, "priority");
    // Workers from before notifications reject the field, and none needs it.
    job.meta.notify = false;
    history::expect(&queue::root(), &mut job);
    let input = read(dir, "input_bytes").parse().unwrap_or(0);
    // Hold the job here until a worker can start it.
    let Some(host) = successor.or_else(|| {
        let host = fleet.place(&job, &hosts, input)?;
        fleet.commit(&host, &job, input);
        Some(host)
    }) else {
        if !dir.join(HELD_SINCE).exists() {
            publish(dir, HELD_SINCE, b"")?;
        }
        let mut reasons = fleet.explain(&job, &hosts, input);
        // A worker that sleeps outside its hours would only wake to wait.
        let (closed, asleep): (Vec<_>, Vec<_>) = fleet
            .unreachable(&hosts)
            .into_iter()
            .partition(|h| crate::wake::closed(h));
        for (_, reason) in reasons.iter_mut().filter(|(h, _)| closed.contains(h)) {
            reason.text += ", outside its hours";
        }
        let held = dir.join(HELD_SINCE).metadata()?.modified()?.elapsed();
        if held.is_ok_and(|t| t >= STARVING)
            && let Some(host) = fleet.reserve(id, &job, &hosts, input)
        {
            for (_, reason) in reasons.iter_mut().filter(|(h, _)| *h == host) {
                reason.text += ", held for this job";
            }
        }
        let reasons: String = reasons
            .into_iter()
            .map(|(h, r)| format!("{h} {} {}\n", u8::from(r.lasting), r.text))
            .collect();
        if read(dir, WAITING) != reasons {
            publish(dir, WAITING, reasons.as_bytes())?;
        }
        if wake == "1" {
            wake_for(dir, &asleep)?;
        }
        return Ok(());
    };
    job.request = fleet.request(&host, &job);
    let data = job.encode();
    let expected = job.request.expectation();
    if read(dir, jobs::EXPECTED) != expected {
        publish(dir, jobs::EXPECTED, expected.as_bytes())?;
    }
    let disk = match job.request.expected_disk {
        0 => String::new(),
        bytes => bytes.to_string(),
    };
    if read(dir, jobs::EXPECTED_DISK) != disk {
        publish(dir, jobs::EXPECTED_DISK, disk.as_bytes())?;
    }
    if let Some(env) = job.environment {
        let (_, path) = env.split_once('=').ok_or("missing environment")?;
        crate::nix::copy(&host, Path::new(path), true)?;
    }
    let key = stage_inputs(dir, id, &host)?;
    let mut deliver = ssh(&host);
    deliver.args(["queue-deliver", id, &key, &host]);
    if dir.join(RELEASE).exists() {
        deliver.arg(origin(dir));
    }
    let mut child = deliver.stdin(Stdio::piped()).spawn()?;
    // Pin before any bytes of the command can reach the worker.
    publish(dir, "assigned", format!("{host} {key}").as_bytes())?;
    for name in [WAITING, HELD_SINCE] {
        queue::remove_if_exists(&dir.join(name))?;
    }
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
    let placement = placement()?;
    let root = queue::root();
    let guard = crate::batch::lock(&root)?;
    let mut jobs = queue::ids(&root)?;
    drop(guard);
    jobs.retain(|id| root.join(id).join("route").exists());
    jobs.sort_by_cached_key(|id| queue::rank(&root.join(id)));
    let mut fleet = select::Fleet::new(placement);
    let mut contact = Contact::default();
    for id in jobs {
        let dir = root.join(&id);
        if !dir.join("result").exists()
            && let Some((host, _)) = read(&dir, "assigned").split_once(' ')
        {
            contact.holds(host, &id);
        }
        let Ok(lock) = File::open(&dir) else {
            continue;
        };
        if lock.try_lock().is_err() {
            continue;
        }
        if let Err(e) = dispatch(&dir, &id, &mut fleet, &mut contact) {
            eprintln!("{id}: {e}");
            publish(&dir, "progress", e.to_string().as_bytes())?;
        }
    }
    if let Err(e) = contact.settle(&root) {
        eprintln!("cannot record which workers answer: {e}");
    }
    for (host, closed) in fleet.hours() {
        if let Err(e) = crate::wake::remember(host, closed) {
            eprintln!("cannot record the hours of {host}: {e}");
        }
    }
    crate::wake::confirm();
    Ok(())
}

/// Remove a collected job and ask its worker to drop its copy. Before the
/// worker acknowledges collection, its copy would outlive retention.
pub fn clean(id: &str) -> Result<()> {
    let dir = queue::root().join(id);
    let _lock = crate::jobs::finished(&dir)?;
    let unpinned = || -> Result<File> {
        let root = queue::root();
        let guard = crate::batch::lock(&root)?;
        if crate::batch::pinned(&root)?.contains(id) {
            return Err("another job is waiting on this result".into());
        }
        Ok(guard)
    };
    if dir.join("route").exists() {
        return Err("collection acknowledgement pending, try again later".into());
    }
    if let Some((host, key)) = read(&dir, "assigned").split_once(' ') {
        // Never block all submissions and dispatch on a disconnected worker.
        drop(unpinned()?);
        let key = token(key)?;
        if !ssh(host)
            .args(["worker-control", id, key, "clean", id])
            .stdout(Stdio::null())
            .status()?
            .success()
        {
            eprintln!("{id}: {host} may keep files of its copy until a later cleanup there");
        }
    }
    // New dependents could have appeared during the SSH call.
    let _guard = unpinned()?;
    crate::reclaim::remove_job(&dir)
}

pub const SSH_CONFIG: &str = "/etc/compute/ssh_config";

// Only fixed verbs and previously validated arguments cross the SSH shell.
// Wait and retry use the collected copy, so wait also guarantees fetch is ready.
pub fn route(args: &[&str], worker: Option<&str>) -> Result<bool> {
    use std::os::unix::process::CommandExt;
    let (action, name) = (args[0], args.get(1).copied());
    let inventory = workers()?;
    let configured = |host: &str| {
        if !inventory.iter().any(|h| h == host) {
            return Err(format!("unknown worker: {host}"));
        }
        Ok(vec![host.to_owned()])
    };
    match action {
        "nodes" => {
            select::nodes(&inventory, name == Some("--json"))?;
            return Ok(true);
        }
        "wake" => {
            eligible(name.ok_or("missing worker")?)?;
            return Ok(false);
        }
        "clean" => return Ok(false),
        "status" if name.is_none() => return Ok(false),
        "mode" | "load" | "pause" | "resume" | "drain" if !name.is_some_and(queue::is_id) => {
            let (hosts, args) = if action == "drain" {
                (configured(name.ok_or("expected a worker")?)?, &args[..1])
            } else if let Some(host) = worker {
                (configured(host)?, args)
            } else {
                // Fleet-wide pauses also hold dispatch.
                if action == "pause" && name.is_none() {
                    queue::pause(Some(""))?;
                }
                if action == "resume" {
                    queue::pause(None)?;
                }
                (inventory.clone(), args)
            };
            // A disconnected worker must not prevent the others receiving controls.
            let mut failed = Vec::new();
            for host in hosts {
                println!("{host}:");
                if !ssh(&host).arg("worker").args(args).status()?.success() {
                    failed.push(host);
                }
            }
            if !failed.is_empty() {
                return Err(format!("unreachable or failed: {}", failed.join(", ")).into());
            }
            return Ok(true);
        }
        _ => {}
    }
    let id = name
        .filter(|s| queue::is_id(s))
        .ok_or("expected scheduler job ID")?;
    if matches!(action, "retry" | "ready" | "snapshot" | "grant") {
        return Ok(false);
    }
    let dir = queue::root().join(id);
    loop {
        if !dir.join("command").is_file() {
            return Err("unknown job".into());
        }
        if dir.join("result").exists() {
            return Ok(false);
        }
        let assigned = read(&dir, "assigned");
        if let Some((host, key)) = assigned.split_once(' ') {
            if !inventory.iter().any(|h| h == host) {
                return Err(removed(host).into());
            }
            let key = token(key)?;
            // The assignment is durable before the worker receives the command.
            // A follower started at submission may arrive in that window.
            if action == "follow" && read(&dir, "progress").is_empty() {
                if crate::jobs::reader_gone() {
                    std::process::exit(crate::jobs::READER_GONE);
                }
                std::thread::sleep(Duration::from_millis(250));
                continue;
            }
            let mut command = ssh(host);
            command.args(["worker-control", id, key]).args(args);
            if matches!(action, "status" | "inspect") {
                let output = command.output()?;
                if !output.status.success() {
                    eprintln!("live state unavailable on {host}, showing scheduler record");
                    return Ok(false);
                }
                std::io::stdout().write_all(&output.stdout)?;
                return Ok(true);
            }
            if action == "follow" {
                // An idle SSH client never notices that its own reader went
                // away, so end it here and the worker's follower ends too.
                let mut child = command.spawn()?;
                loop {
                    if let Some(status) = child.try_wait()? {
                        std::process::exit(status.code().unwrap_or(1));
                    }
                    if crate::jobs::reader_gone() {
                        let _ = child.kill();
                        let _ = child.wait();
                        std::process::exit(crate::jobs::READER_GONE);
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
            return Err(command.exec().into());
        }
        if action != "follow" {
            return Ok(false);
        }
        if crate::jobs::reader_gone() {
            std::process::exit(crate::jobs::READER_GONE);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

pub fn control(id: &str, key: &str, args: Vec<std::ffi::OsString>) -> Result<()> {
    let key = token(key)?;
    if !queue::is_id(id)
        || args.len() > 3
        || args.get(1).is_none_or(|s| s != id)
        || read(&queue::root().join(id), "delivery") != key
    {
        return Err("missing or mismatched delivery receipt".into());
    }
    crate::client::manage(args, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_starts_move_to_other_workers_then_give_up() {
        let hosts = || vec!["a".to_owned(), "b".to_owned()];
        assert_eq!(untried(hosts(), &[]), Some(hosts()));
        assert_eq!(untried(hosts(), &["a"]), Some(vec!["b".to_owned()]));
        // Every worker has failed once, so any may try again.
        assert_eq!(untried(hosts(), &["a", "b"]), Some(hosts()));
        assert_eq!(untried(hosts(), &["a", "b", "a"]), None);
    }

    #[test]
    fn a_job_that_waits_for_hours_reads_as_its_worker_reports_it() {
        assert_eq!(
            paused_for(crate::pressure::OUTSIDE_HOURS),
            "paused (monitor: outside hours)"
        );
    }

    #[test]
    fn a_result_is_compared_only_with_inputs_the_scheduler_holds() {
        let dir = env::temp_dir().join(format!("compute-inputs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("work")).unwrap();
        // A job without inputs has an empty tree.
        fs::write(dir.join("input_bytes"), "0").unwrap();
        assert_eq!(inputs(&dir), None);
        fs::write(dir.join("input_bytes"), "5").unwrap();
        assert_eq!(inputs(&dir), Some(dir.join("work")));
        // A collection that was interrupted had moved them, and work may
        // already hold the result.
        fs::create_dir(dir.join("submitted")).unwrap();
        assert_eq!(inputs(&dir), Some(dir.join("submitted")));
        // Once they are released, work can only hold the result.
        fs::remove_dir(dir.join("submitted")).unwrap();
        fs::write(dir.join(RELEASED), "").unwrap();
        assert_eq!(inputs(&dir), None);
        fs::remove_dir_all(dir).unwrap();
    }
}
