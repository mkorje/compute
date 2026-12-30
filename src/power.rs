//! Return a worker that compute woke to the power state it left, once its
//! queue has stayed idle for that state's cooldown and nobody has used it.
//!
//! systemd-sleep and a shutdown unit run `power-record` as root to note
//! the state the machine leaves and when it comes back. The scheduler
//! confirms each wake it caused through the queue's woken file, which
//! starts `power-return` as the queue's user. A polkit rule lets that user
//! suspend, hibernate and power off, but never past a blocking inhibitor.
use std::collections::HashSet;
use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::queue;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The scheduler's confirmation of a wake, in the queue's root.
pub const WOKEN: &str = "woken";
const RECORD: &str = "last";
const O_NOFOLLOW: i32 = 0o400_000;
// Packets repeat every five minutes until the worker answers, and a
// hibernated machine may wait for its disk passphrase in between.
const BEFORE: u64 = 60;
const AFTER: u64 = 600;
const RETRY: Duration = Duration::from_secs(60);

fn record_dir() -> PathBuf {
    env::var_os("COMPUTE_POWER_DIR")
        .map_or_else(|| PathBuf::from("/var/lib/compute-power"), PathBuf::from)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The power state a machine last left and when it came back.
#[derive(Debug, Default, PartialEq)]
pub struct Record {
    /// suspend, hibernate, hybrid-sleep, suspend-then-hibernate, poweroff or reboot.
    pub operation: String,
    /// The step under way when the machine stopped. Only
    /// suspend-then-hibernate's differs, once it hibernates.
    pub phase: String,
    /// When it left, in seconds since the epoch.
    pub left: u64,
    /// When it came back from sleep, in seconds since the epoch.
    pub resumed: Option<u64>,
    /// The same moment on CLOCK_MONOTONIC, in microseconds.
    pub resumed_mono: Option<u64>,
}

impl Record {
    pub fn parse(text: &str) -> Option<Self> {
        let mut record = Record::default();
        for field in text.split_whitespace() {
            let (key, value) = field.split_once('=')?;
            match key {
                "operation" => record.operation = value.to_owned(),
                "phase" => record.phase = value.to_owned(),
                "left" => record.left = value.parse().ok()?,
                "resumed" => record.resumed = Some(value.parse().ok()?),
                "resumed_mono" => record.resumed_mono = Some(value.parse().ok()?),
                _ => {}
            }
        }
        (!record.operation.is_empty()).then_some(record)
    }

    fn render(&self) -> String {
        let mut text = format!(
            "operation={} phase={} left={}",
            self.operation, self.phase, self.left
        );
        if let Some(t) = self.resumed {
            text += &format!(" resumed={t}");
        }
        if let Some(t) = self.resumed_mono {
            text += &format!(" resumed_mono={t}");
        }
        text + "\n"
    }

    /// The command that returns the machine to this state, and how long the
    /// queue must stay idle first.
    pub fn target(&self) -> Option<(&'static str, Class)> {
        Some(match (self.operation.as_str(), self.phase.as_str()) {
            ("hibernate", _) | ("suspend-then-hibernate", "hibernate") => {
                ("hibernate", Class::Hibernate)
            }
            // A fresh suspend-then-hibernate restarts the delay before hibernation.
            ("suspend-then-hibernate", _) => ("suspend-then-hibernate", Class::Sleep),
            ("suspend", _) => ("suspend", Class::Sleep),
            ("hybrid-sleep", _) => ("hybrid-sleep", Class::Sleep),
            ("poweroff", _) => ("poweroff", Class::Poweroff),
            _ => return None,
        })
    }

    /// When the machine came back from this state during the boot that
    /// began at BOOTED, if it did.
    pub fn back(&self, booted: u64) -> Option<u64> {
        match self.operation.as_str() {
            "poweroff" => (self.left <= booted).then_some(booted),
            "reboot" => None,
            _ => self.resumed.filter(|&t| t >= booted && t >= self.left),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Class {
    Sleep,
    Hibernate,
    Poweroff,
}

impl Class {
    fn name(self) -> &'static str {
        match self {
            Class::Sleep => "sleep",
            Class::Hibernate => "hibernate",
            Class::Poweroff => "poweroff",
        }
    }

    /// The idle time before a return, from "sleep=600 hibernate=1800 poweroff=3600".
    fn cooldown(self, settings: &str) -> Duration {
        let default = match self {
            Class::Sleep => 600,
            Class::Hibernate => 1800,
            Class::Poweroff => 3600,
        };
        Duration::from_secs(
            settings
                .split_whitespace()
                .filter_map(|field| field.split_once('='))
                .find(|(key, _)| *key == self.name())
                .and_then(|(_, value)| value.parse().ok())
                .unwrap_or(default),
        )
    }
}

const OPERATIONS: [&str; 6] = [
    "suspend",
    "hibernate",
    "hybrid-sleep",
    "suspend-then-hibernate",
    "poweroff",
    "reboot",
];

/// `power-record pre|post OPERATION`, as a systemd-sleep hook, or
/// `power-record stop` as the ExecStop of a unit that lasts until shutdown.
pub fn record(args: &[String]) -> Result<()> {
    let dir = record_dir();
    let read = || {
        fs::read_to_string(dir.join(RECORD))
            .ok()
            .and_then(|text| Record::parse(&text))
    };
    let record = match args {
        [when, operation] if OPERATIONS.contains(&operation.as_str()) => match when.as_str() {
            "pre" => Record {
                operation: operation.clone(),
                // suspend, hibernate or suspend-after-failed-hibernate.
                phase: env::var("SYSTEMD_SLEEP_ACTION").unwrap_or_else(|_| operation.clone()),
                left: now(),
                ..Record::default()
            },
            "post" => {
                let mut record = read().ok_or("no record of the sleep")?;
                record.resumed = Some(now());
                record.resumed_mono = Some(crate::clock::monotonic_us()?);
                record
            }
            _ => return Err("expected pre or post".into()),
        },
        [stop] if stop == "stop" => {
            let Some(operation) = shutdown_kind()? else {
                // Stopped without a shutdown, as by a configuration switch.
                return Ok(());
            };
            Record {
                operation: operation.into(),
                phase: operation.into(),
                left: now(),
                ..Record::default()
            }
        }
        _ => return Err("usage: compute power-record pre|post OPERATION, or stop".into()),
    };
    queue::publish(&dir, RECORD, record.render().as_bytes())?;
    println!("Recorded {}", record.render().trim_end());
    Ok(())
}

/// Whether systemd is powering the machine off or restarting it.
fn shutdown_kind() -> Result<Option<&'static str>> {
    let jobs = Command::new("systemctl")
        .args(["list-jobs", "--no-legend", "--no-pager", "--plain"])
        .stderr(Stdio::inherit())
        .output()?;
    let jobs = String::from_utf8_lossy(&jobs.stdout);
    let queued = |unit: &str| {
        jobs.lines()
            .any(|line| line.split_whitespace().nth(1) == Some(unit))
    };
    Ok(if queued("poweroff.target") || queued("halt.target") {
        Some("poweroff")
    } else if ["reboot.target", "kexec.target", "soft-reboot.target"]
        .iter()
        .any(|unit| queued(unit))
    {
        Some("reboot")
    } else {
        None
    })
}

/// Whether the machine that came back at BACK answered the wake packets
/// the scheduler sent from FIRST to LAST.
pub fn woke(first: u64, last: u64, back: u64) -> bool {
    back + BEFORE >= first && back <= last + AFTER
}

/// `queue-woken FIRST LAST`: the scheduler's note that it sent this
/// worker wake packets between those times, in seconds since the epoch.
pub fn confirm(first: &str, last: &str) -> Result<()> {
    let (first, last): (u64, u64) = (first.parse()?, last.parse()?);
    if first > last {
        return Err("invalid wake times".into());
    }
    queue::publish(
        &queue::root(),
        WOKEN,
        format!("{first} {last}\n").as_bytes(),
    )?;
    Ok(())
}

/// Whether the worker with the queue in ROOT may go back to sleep by itself
/// once nothing keeps it up. Only workers that return keep a record.
pub fn may_return(root: &Path) -> bool {
    root.join(WOKEN).exists() && record_dir().join(RECORD).exists()
}

fn read_woken(root: &Path) -> Option<(u64, u64)> {
    let mut file = File::options()
        .read(true)
        .custom_flags(O_NOFOLLOW)
        .open(root.join(WOKEN))
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.by_ref().take(64).read_to_string(&mut text).ok()?;
    let (first, last) = text.trim().split_once(' ')?;
    Some((first.parse().ok()?, last.parse().ok()?))
}

/// When this boot began, in seconds since the epoch.
pub fn booted() -> Option<u64> {
    fs::read_to_string("/proc/stat")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()
}

/// A login session, as logind reports it.
#[derive(Debug, Default, PartialEq)]
pub struct Session {
    pub id: String,
    pub user: String,
    pub class: String,
    pub idle: bool,
    /// When IdleHint last changed, on CLOCK_MONOTONIC in microseconds.
    pub idle_since: u64,
    pub locked: bool,
    pub created: u64,
    pub closing: bool,
}

impl Session {
    pub fn parse(text: &str) -> Self {
        let mut session = Session::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let number = || value.parse().unwrap_or(0);
            match key {
                "Id" => session.id = value.to_owned(),
                "Name" => session.user = value.to_owned(),
                "Class" => session.class = value.to_owned(),
                "IdleHint" => session.idle = value == "yes",
                "IdleSinceHintMonotonic" => session.idle_since = number(),
                "LockedHint" => session.locked = value == "yes",
                "TimestampMonotonic" => session.created = number(),
                "State" => session.closing = value == "closing",
                _ => {}
            }
        }
        session
    }
}

fn sessions() -> Result<Vec<Session>> {
    let list = Command::new("loginctl")
        .args(["list-sessions", "--no-legend", "--no-pager"])
        .output()?;
    if !list.status.success() {
        return Err("cannot list login sessions".into());
    }
    let mut sessions = Vec::new();
    for id in String::from_utf8_lossy(&list.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
    {
        let properties = [
            "Id",
            "Name",
            "Class",
            "IdleHint",
            "IdleSinceHintMonotonic",
            "LockedHint",
            "TimestampMonotonic",
            "State",
        ];
        let mut show = Command::new("loginctl");
        show.args(["show-session", id]);
        for property in properties {
            show.arg(format!("--property={property}"));
        }
        let output = show.output()?;
        // A session may end between the two calls.
        if output.status.success() {
            sessions.push(Session::parse(&String::from_utf8_lossy(&output.stdout)));
        }
    }
    Ok(sessions)
}

/// What compute sees of the people who might use the machine after a wake.
pub struct Watch {
    /// Activity after this, on CLOCK_MONOTONIC in microseconds, counts as use.
    since: u64,
    /// Sessions open when the watch began.
    baseline: HashSet<String>,
    /// Sessions seen locked since then.
    locked: HashSet<String>,
    /// compute's own accounts, whose sessions are work rather than use.
    accounts: Vec<String>,
}

impl Watch {
    pub fn new(since: u64, sessions: &[Session], accounts: Vec<String>) -> Self {
        Watch {
            since,
            baseline: sessions.iter().map(|s| s.id.clone()).collect(),
            locked: HashSet::new(),
            accounts,
        }
    }

    fn person(&self, session: &Session) -> bool {
        !session.closing
            && session.class.starts_with("user")
            && !self.accounts.contains(&session.user)
    }

    /// Whether someone has touched a session since the wake.
    fn active(&self, session: &Session) -> bool {
        !session.idle && session.idle_since > self.since
    }

    /// Why someone has used the machine since the wake, if they have.
    /// Activity at a lock screen is not use until it unlocks the session.
    pub fn used(&mut self, sessions: &[Session]) -> Option<String> {
        for session in sessions {
            if !self.person(session) {
                continue;
            }
            let user = &session.user;
            if !self.baseline.contains(&session.id) || session.created > self.since {
                return Some(format!("{user} logged in"));
            }
            if self.active(session) && !session.locked {
                return Some(format!("{user} became active"));
            }
            if session.locked {
                self.locked.insert(session.id.clone());
            } else if self.locked.contains(&session.id) {
                return Some(format!("{user} unlocked their session"));
            }
        }
        None
    }

    /// Why the machine must stay up now, if it must: a session that is
    /// neither idle nor locked, someone at a lock screen, or one of
    /// compute's own connections. A desktop that reports only its lock
    /// never becomes idle, so a lock without activity holds nothing.
    pub fn busy(&self, sessions: &[Session]) -> Option<String> {
        sessions.iter().find_map(|session| {
            if session.closing || !session.class.starts_with("user") {
                None
            } else if self.accounts.contains(&session.user) {
                Some(format!("{} is connected", session.user))
            } else if !session.idle && !session.locked {
                Some(format!(
                    "{}'s session is neither idle nor locked",
                    session.user
                ))
            } else if self.active(session) {
                Some(format!("{} is at the lock screen", session.user))
            } else {
                None
            }
        })
    }
}

/// Why the queue keeps the machine up, if it does: running or pending
/// jobs, or results the scheduler has not collected yet.
fn queue_busy(root: &Path) -> Result<Option<String>> {
    let active = Command::new("systemctl")
        .args([
            "list-units",
            "--no-legend",
            "--no-pager",
            "--plain",
            "--state=active,activating,deactivating,reloading",
            "compute-queue.service",
            "compute-slot-*.service",
            "compute-gpu.service",
        ])
        .output()?;
    if let Some(unit) = String::from_utf8_lossy(&active.stdout)
        .lines()
        .find_map(|line| line.split_whitespace().next())
    {
        return Ok(Some(format!("{unit} is running")));
    }
    unfinished(root)
}

/// Why the queue in ROOT still has work, if it does.
fn unfinished(root: &Path) -> Result<Option<String>> {
    if fs::read_dir(root.join("pending"))?.next().is_some() {
        return Ok(Some("jobs are queued".into()));
    }
    for entry in fs::read_dir(root)? {
        let name = entry?.file_name();
        let Some(id) = name.to_str().filter(|id| queue::is_id(id)) else {
            continue;
        };
        let has = |file: &str| root.join(id).join(file).symlink_metadata().is_ok();
        if has("delivery") && has("result") && !has("collected") {
            return Ok(Some(format!("{id} awaits collection")));
        }
    }
    Ok(None)
}

/// `power-return`: wait while the machine has work or someone uses it,
/// then return it to the state compute woke it from.
pub fn serve() -> Result<()> {
    let root = queue::root();
    let outcome = watch(&root);
    // A later wake writes a new confirmation, which starts this again.
    let _ = fs::remove_file(root.join(WOKEN));
    outcome
}

fn watch(root: &Path) -> Result<()> {
    let Some((first, last)) = read_woken(root) else {
        return Err("no confirmation of a wake".into());
    };
    let record = fs::read_to_string(record_dir().join(RECORD))
        .ok()
        .and_then(|text| Record::parse(&text));
    let Some(record) = record else {
        println!("No record of the state this machine left, so it stays up");
        return Ok(());
    };
    let back = booted().and_then(|booted| record.back(booted));
    let (Some(back), Some((verb, class))) = (back, record.target()) else {
        println!(
            "compute did not wake this machine from {}, so it stays up",
            record.operation
        );
        return Ok(());
    };
    if !woke(first, last, back) {
        println!(
            "This machine came back at {back}, not after compute's wake packets, so it stays up"
        );
        return Ok(());
    }
    let cooldown = class.cooldown(&env::var("COMPUTE_RETURN_AFTER").unwrap_or_default());
    let accounts = env::var("COMPUTE_ACCOUNTS")
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    let poll = Duration::from_secs(
        env::var("COMPUTE_RETURN_POLL")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(5),
    );
    let since = match record.resumed_mono {
        Some(mono) if record.operation != "poweroff" => mono,
        _ => crate::clock::monotonic_us()?,
    };
    let mut people = Watch::new(since, &sessions()?, accounts);
    println!(
        "compute woke this machine from {}. It returns with {verb} after {} seconds without work or use",
        record.phase,
        cooldown.as_secs()
    );
    let mut idle_since = Instant::now();
    let mut reason = String::new();
    let mut retry = None;
    loop {
        let sessions = sessions()?;
        if let Some(why) = people.used(&sessions) {
            println!("{why}, so this machine stays up");
            return Ok(());
        }
        let wait = match queue_busy(root)?.or_else(|| people.busy(&sessions)) {
            Some(why) => {
                idle_since = Instant::now();
                why
            }
            None if idle_since.elapsed() < cooldown => "cooling down".into(),
            None if retry.is_some_and(|at| Instant::now() < at) => reason.clone(),
            None => {
                let _ = fs::remove_file(root.join(WOKEN));
                println!("Returning this machine with {verb}");
                // logind refuses while another user holds a blocking inhibitor.
                let status = Command::new("systemctl")
                    .arg(verb)
                    .stdin(Stdio::null())
                    .status()?;
                if status.success() {
                    return Ok(());
                }
                retry = Some(Instant::now() + RETRY);
                format!("systemctl {verb} failed ({status}), perhaps inhibited")
            }
        };
        if wait != reason {
            println!("Staying up: {wait}");
            reason = wait;
        }
        std::thread::sleep(poll);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(operation: &str, phase: &str) -> Record {
        Record {
            operation: operation.into(),
            phase: phase.into(),
            left: 100,
            resumed: Some(200),
            resumed_mono: Some(5),
        }
    }

    #[test]
    fn queued_jobs_and_uncollected_results_are_work() {
        let root = std::env::temp_dir().join(format!("compute-unfinished-{}", std::process::id()));
        let job = root.join("q-00000000000000000001");
        fs::create_dir_all(root.join("pending")).unwrap();
        fs::create_dir_all(&job).unwrap();
        assert_eq!(unfinished(&root).unwrap(), None);
        std::os::unix::fs::symlink(&job, root.join("pending/q-00000000000000000001")).unwrap();
        assert_eq!(unfinished(&root).unwrap().unwrap(), "jobs are queued");
        fs::remove_file(root.join("pending/q-00000000000000000001")).unwrap();
        // A local job's result needs no collection.
        fs::write(job.join("result"), "completed").unwrap();
        assert_eq!(unfinished(&root).unwrap(), None);
        fs::write(job.join("delivery"), "").unwrap();
        assert_eq!(
            unfinished(&root).unwrap().unwrap(),
            "q-00000000000000000001 awaits collection"
        );
        fs::write(job.join("collected"), "").unwrap();
        assert_eq!(unfinished(&root).unwrap(), None);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn records_round_trip_and_reject_noise() {
        let r = record("suspend-then-hibernate", "hibernate");
        assert_eq!(Record::parse(&r.render()), Some(r));
        let off = Record::parse("operation=poweroff phase=poweroff left=7\n").unwrap();
        assert_eq!((off.left, off.resumed), (7, None));
        assert_eq!(Record::parse(""), None);
        assert_eq!(Record::parse("operation=suspend left=soon"), None);
    }

    #[test]
    fn a_machine_returns_to_the_state_it_left() {
        let target = |operation, phase| record(operation, phase).target();
        assert_eq!(
            target("suspend", "suspend"),
            Some(("suspend", Class::Sleep))
        );
        // Still suspended, it starts the delay before hibernation afresh.
        assert_eq!(
            target("suspend-then-hibernate", "suspend"),
            Some(("suspend-then-hibernate", Class::Sleep))
        );
        assert_eq!(
            target("suspend-then-hibernate", "suspend-after-failed-hibernate"),
            Some(("suspend-then-hibernate", Class::Sleep))
        );
        assert_eq!(
            target("suspend-then-hibernate", "hibernate"),
            Some(("hibernate", Class::Hibernate))
        );
        assert_eq!(
            target("hibernate", "hibernate"),
            Some(("hibernate", Class::Hibernate))
        );
        assert_eq!(
            target("hybrid-sleep", "hybrid-sleep"),
            Some(("hybrid-sleep", Class::Sleep))
        );
        assert_eq!(
            target("poweroff", "poweroff"),
            Some(("poweroff", Class::Poweroff))
        );
        // A reboot comes back by itself.
        assert_eq!(target("reboot", "reboot"), None);
    }

    #[test]
    fn only_a_return_during_this_boot_counts() {
        let slept = record("suspend", "suspend");
        assert_eq!(slept.back(150), Some(200));
        // A crash or power loss since the resume started a new boot.
        assert_eq!(slept.back(300), None);
        let mut asleep = record("suspend", "suspend");
        asleep.resumed = None;
        assert_eq!(asleep.back(50), None);
        let off = Record {
            resumed: None,
            ..record("poweroff", "poweroff")
        };
        assert_eq!(off.back(150), Some(150));
        assert_eq!(off.back(50), None);
        assert_eq!(record("reboot", "reboot").back(150), None);
    }

    #[test]
    fn a_wake_counts_only_soon_after_the_packets() {
        assert!(woke(1000, 1300, 1005));
        assert!(woke(1000, 1300, 950));
        assert!(woke(1000, 1300, 1890));
        assert!(!woke(1000, 1300, 900));
        assert!(!woke(1000, 1300, 1901));
    }

    #[test]
    fn cooldowns_depend_on_the_state() {
        let settings = "sleep=60 hibernate=120 poweroff=600";
        assert_eq!(Class::Sleep.cooldown(settings), Duration::from_secs(60));
        assert_eq!(
            Class::Hibernate.cooldown(settings),
            Duration::from_secs(120)
        );
        assert_eq!(Class::Poweroff.cooldown(settings), Duration::from_secs(600));
        assert_eq!(Class::Poweroff.cooldown(""), Duration::from_secs(3600));
    }

    fn session(id: &str, user: &str) -> Session {
        Session {
            id: id.into(),
            user: user.into(),
            class: "user".into(),
            idle: true,
            idle_since: 10,
            created: 1,
            ..Session::default()
        }
    }

    #[test]
    fn logind_properties_parse() {
        let text = "Id=3\nName=alice\nClass=user\nIdleHint=yes\nIdleSinceHintMonotonic=42\n\
                    LockedHint=no\nTimestampMonotonic=7\nState=active\n";
        let parsed = Session::parse(text);
        assert_eq!(
            parsed,
            Session {
                idle_since: 42,
                created: 7,
                ..session("3", "alice")
            }
        );
    }

    #[test]
    fn use_after_the_wake_keeps_the_machine_up() {
        let accounts = vec!["compute-worker".to_owned()];
        let desk = session("3", "alice");
        let mut watch = Watch::new(100, std::slice::from_ref(&desk), accounts);
        assert_eq!(watch.used(std::slice::from_ref(&desk)), None);
        assert_eq!(watch.busy(std::slice::from_ref(&desk)), None);
        // compute's own connections are work, not use.
        let delivery = Session {
            created: 200,
            idle: false,
            ..session("9", "compute-worker")
        };
        let sessions = [
            Session {
                ..session("3", "alice")
            },
            delivery,
        ];
        assert_eq!(watch.used(&sessions), None);
        assert_eq!(
            watch.busy(&sessions).unwrap(),
            "compute-worker is connected"
        );
        // Managers and greeters are not people.
        let manager = Session {
            class: "manager".into(),
            created: 200,
            ..session("4", "alice")
        };
        assert_eq!(watch.used(&[manager]), None);
        // A session that is neither idle nor locked holds the machine up,
        // but only activity after the wake counts as use.
        let awake = Session {
            idle: false,
            idle_since: 50,
            ..session("3", "alice")
        };
        assert_eq!(watch.used(std::slice::from_ref(&awake)), None);
        assert!(watch.busy(std::slice::from_ref(&awake)).is_some());
        let active = Session {
            idle_since: 150,
            ..awake
        };
        assert_eq!(watch.used(&[active]).unwrap(), "alice became active");
        let login = session("5", "bob");
        assert_eq!(watch.used(&[login]).unwrap(), "bob logged in");
    }

    #[test]
    fn unlocking_after_the_wake_counts_as_use() {
        let locked = Session {
            idle: false,
            locked: true,
            ..session("3", "alice")
        };
        let mut watch = Watch::new(100, std::slice::from_ref(&locked), Vec::new());
        assert_eq!(watch.used(std::slice::from_ref(&locked)), None);
        assert_eq!(watch.busy(std::slice::from_ref(&locked)), None);
        let unlocked = Session {
            locked: false,
            ..locked
        };
        assert_eq!(
            watch.used(&[unlocked]).unwrap(),
            "alice unlocked their session"
        );
    }

    #[test]
    fn activity_at_a_lock_screen_only_holds_the_machine_up() {
        let locked = Session {
            locked: true,
            ..session("3", "alice")
        };
        let mut watch = Watch::new(100, std::slice::from_ref(&locked), Vec::new());
        assert_eq!(watch.busy(std::slice::from_ref(&locked)), None);
        let touched = Session {
            idle: false,
            idle_since: 150,
            ..locked
        };
        assert_eq!(watch.used(std::slice::from_ref(&touched)), None);
        assert_eq!(
            watch.busy(std::slice::from_ref(&touched)).unwrap(),
            "alice is at the lock screen"
        );
        let left = Session {
            idle: true,
            idle_since: 200,
            locked: true,
            ..session("3", "alice")
        };
        assert_eq!(watch.used(std::slice::from_ref(&left)), None);
        assert_eq!(watch.busy(&[left]), None);
        let unlocked = Session {
            locked: false,
            ..touched
        };
        assert!(watch.used(&[unlocked]).is_some());
    }

    #[test]
    fn a_session_opened_after_the_wake_counts_as_use() {
        // The scheduler's note can come after someone has logged in, so
        // the baseline may already hold their session.
        let mut late = Watch::new(100, &[session("6", "carol")], Vec::new());
        let early = Session {
            created: 150,
            ..session("6", "carol")
        };
        assert_eq!(late.used(&[early]).unwrap(), "carol logged in");
    }
}
