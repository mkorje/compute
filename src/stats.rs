//! What the jobs that finished lately used, added up for each worker or name.
//!
//! The events of finished jobs hold their records, and outlive the jobs, so
//! cleaning up does not change the past.
use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::energy;
use crate::events::{self, field};
use crate::jobs::{self, quote};
use crate::queue;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Group {
    #[default]
    Worker,
    Name,
}

impl Group {
    /// The field of an event that tells its group.
    fn field(self) -> &'static str {
        match self {
            Group::Worker => "host",
            Group::Name => "name",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Group::Worker => "worker",
            Group::Name => "name",
        }
    }
}

#[derive(Debug, Default, PartialEq)]
struct Options {
    group: Group,
    json: bool,
    /// An age, as in `--since 7d`.
    since: Option<String>,
}

fn options(args: &[OsString]) -> Option<Options> {
    let mut options = Options::default();
    let mut args = args.iter().map(|arg| arg.to_str());
    while let Some(arg) = args.next() {
        match arg? {
            "--json" => options.json = true,
            "--since" => {
                let age = args.next()??;
                // SSH passes it through a shell.
                if jobs::seconds(age).is_err() || !age.bytes().all(|b| b.is_ascii_alphanumeric()) {
                    return None;
                }
                options.since = Some(age.to_owned());
            }
            "--by" => {
                options.group = match args.next()?? {
                    "worker" => Group::Worker,
                    "name" => Group::Name,
                    _ => return None,
                }
            }
            _ => return None,
        }
    }
    Some(options)
}

/// `compute stats ARGS`, on the scheduler REMOTE or the one on this host.
pub fn command(args: &[OsString], remote: Option<&OsStr>) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let options = options(args).ok_or_else(|| crate::help::usage("stats"))?;
    if let Some(host) = remote {
        let mut ssh = crate::client::on_scheduler(host, "stats");
        return Err(ssh.args(args).exec().into());
    }
    if !queue::scheduling() {
        return Err("only a scheduler keeps statistics".into());
    }
    let since = match &options.since {
        Some(age) => {
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
            now.saturating_sub(jobs::seconds(age)?)
        }
        None => 0,
    };
    let events = events::since(&queue::root(), since)?;
    let rows = collect(events.iter().map(String::as_str), options.group);
    if options.json {
        for (key, used) in &rows {
            println!("{}", used.json(options.group, key));
        }
    } else {
        print!("{}", table(&rows, options.group));
    }
    Ok(())
}

/// What some finished jobs came to.
#[derive(Clone, Debug, Default, PartialEq)]
struct Used {
    jobs: u64,
    completed: u64,
    cancelled: u64,
    runtime_ms: u64,
    cpu_us: u64,
    /// On the processors and the GPU, as far as it was measured.
    energy_j: u64,
    /// How many jobs that covers, of those that ran.
    measured: u64,
    ran: u64,
}

/// The whole number that a job's RECORD in JSON gives for KEY. A quote within
/// one of its strings is escaped, so only a member's name can match.
fn number(record: &str, key: &str) -> Option<u64> {
    let (_, value) = record.split_once(&format!("\"{key}\":"))?;
    let end = value.find(|c: char| !c.is_ascii_digit());
    value[..end.unwrap_or(value.len())].parse().ok()
}

impl Used {
    /// What the finished job of EVENT used.
    fn read(event: &str) -> Self {
        let record = field(event, "json");
        let energy = [energy::CPU, energy::GPU].map(|key| number(record, key));
        let number = |key| number(record, key).unwrap_or(0);
        let state = field(event, "state");
        Self {
            jobs: 1,
            completed: u64::from(state == "completed"),
            cancelled: u64::from(state == "cancelled"),
            runtime_ms: number("runtime_ms"),
            cpu_us: number("cpu_us"),
            energy_j: energy.into_iter().flatten().sum(),
            measured: u64::from(energy != [None; 2]),
            ran: u64::from(number("runtime_ms") > 0),
        }
    }

    fn add(&mut self, other: &Self) {
        self.jobs += other.jobs;
        self.completed += other.completed;
        self.cancelled += other.cancelled;
        self.runtime_ms += other.runtime_ms;
        self.cpu_us += other.cpu_us;
        self.energy_j += other.energy_j;
        self.measured += other.measured;
        self.ran += other.ran;
    }

    fn failed(&self) -> u64 {
        self.jobs - self.completed - self.cancelled
    }

    fn json(&self, group: Group, key: &str) -> String {
        let key = if key.is_empty() {
            "null".into()
        } else {
            quote(key)
        };
        let energy = match self.measured {
            0 => "null".into(),
            _ => self.energy_j.to_string(),
        };
        format!(
            "{{\"{}\":{key},\"jobs\":{},\"completed\":{},\"failed\":{},\"cancelled\":{},\
             \"runtime_ms\":{},\"cpu_us\":{},\"energy_j\":{energy},\"measured\":{}}}",
            group.title(),
            self.jobs,
            self.completed,
            self.failed(),
            self.cancelled,
            self.runtime_ms,
            self.cpu_us,
            self.measured,
        )
    }

    fn cells(&self, key: &str) -> Vec<String> {
        vec![
            key.to_owned(),
            self.jobs.to_string(),
            self.completed.to_string(),
            self.failed().to_string(),
            self.cancelled.to_string(),
            events::span(self.runtime_ms),
            events::span(self.cpu_us / 1000),
            match self.measured {
                0 => "-".into(),
                _ => watt_hours(self.energy_j),
            },
        ]
    }
}

fn watt_hours(joules: u64) -> String {
    match joules as f64 / 3600. {
        wh if wh < 999.95 => format!("{wh:.1} Wh"),
        wh => format!("{:.1} kWh", wh / 1000.),
    }
}

/// What the jobs that finished in EVENTS used, for each GROUP. A crash can
/// repeat a job's event.
fn collect<'a>(events: impl Iterator<Item = &'a str>, group: Group) -> BTreeMap<String, Used> {
    let finished = events.filter(|event| field(event, "event") == "finished");
    let jobs: HashMap<_, _> = finished.map(|event| (field(event, "job"), event)).collect();
    let mut rows = BTreeMap::new();
    for event in jobs.into_values() {
        let key = field(event, group.field()).to_owned();
        let row: &mut Used = rows.entry(key).or_default();
        row.add(&Used::read(event));
    }
    rows
}

fn table(rows: &BTreeMap<String, Used>, group: Group) -> String {
    if rows.is_empty() {
        return "no finished jobs\n".into();
    }
    let head = [
        group.title(),
        "jobs",
        "completed",
        "failed",
        "cancelled",
        "runtime",
        "cpu time",
        "energy",
    ];
    let mut lines = vec![head.map(str::to_uppercase).to_vec()];
    let mut total = Used::default();
    // The groups that ran longest come first.
    let mut sorted: Vec<_> = rows.iter().collect();
    sorted.sort_by_key(|(_, used)| std::cmp::Reverse(used.runtime_ms));
    for (key, used) in sorted {
        total.add(used);
        lines.push(used.cells(if key.is_empty() { "-" } else { key }));
    }
    if rows.len() > 1 {
        lines.push(total.cells("total"));
    }
    let width = |i: usize| lines.iter().map(|line| line[i].chars().count()).max();
    let widths: Vec<_> = (0..head.len()).map(|i| width(i).unwrap_or(0)).collect();
    let mut out = String::new();
    for line in &lines {
        for (i, (cell, width)) in line.iter().zip(&widths).enumerate() {
            out += &match i {
                0 => format!("{cell:width$}"),
                _ => format!("  {cell:>width$}"),
            };
        }
        out.push('\n');
    }
    if (1..total.ran).contains(&total.measured) {
        out += &format!(
            "The energy of only {} of the {} jobs that ran was measured.\n",
            total.measured, total.ran
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The event of a job that kept two CPUs busy. Only desktop measures the
    /// energy, of 100 W.
    fn event(job: u32, name: &str, host: &str, state: &str, ms: u64) -> String {
        let energy = match host {
            "desktop" => format!(r#""cpu_energy_j":{},"gpu_energy_j":null"#, ms / 10),
            _ => r#""cpu_energy_j":null,"gpu_energy_j":null"#.into(),
        };
        let record = format!(
            r#"{{"event":"finished","job":{{"name":{},"runtime_ms":{ms},"cpu_us":{},{energy}}}}}"#,
            quote(name),
            ms * 2000
        );
        format!(
            "event=finished\njob=q-{job}\nname={name}\nhost={host}\nstate={state}\njson={record}\n"
        )
    }

    #[test]
    fn finished_jobs_add_up_once_for_each_group() {
        let events = [
            event(1, "sim", "server", "completed", 60_000),
            event(2, "sim", "desktop", "failed", 30_000),
            // Announced twice, as after a crash.
            event(2, "sim", "desktop", "failed", 30_000),
            event(3, "", "desktop", "completed", 7_200_000),
            event(4, "sim", "", "cancelled", 0),
            "event=worker-lost\nhost=server\n".into(),
        ];
        let rows = |group| collect(events.iter().map(String::as_str), group);
        let workers = rows(Group::Worker);
        assert_eq!(
            workers["desktop"].json(Group::Worker, "desktop"),
            r#"{"worker":"desktop","jobs":2,"completed":1,"failed":1,"cancelled":0,"runtime_ms":7230000,"cpu_us":14460000000,"energy_j":723000,"measured":2}"#
        );
        assert!(
            workers[""]
                .json(Group::Worker, "")
                .starts_with(r#"{"worker":null,"jobs":1,"#)
        );
        assert_eq!(
            table(&workers, Group::Worker),
            "\
WORKER   JOBS  COMPLETED  FAILED  CANCELLED  RUNTIME  CPU TIME    ENERGY
desktop     2          1       1          0    2h 0m     4h 1m  200.8 Wh
server      1          1       0          0    1m 0s     2m 0s         -
-           1          0       0          1       0s        0s         -
total       4          2       1          1    2h 1m     4h 3m  200.8 Wh
The energy of only 2 of the 3 jobs that ran was measured.
"
        );
        let names = rows(Group::Name);
        assert_eq!(names["sim"].jobs, 3);
        assert_eq!(names[""].runtime_ms, 7_200_000);
        assert_eq!(watt_hours(3_600_000), "1.0 kWh");
        assert_eq!(table(&BTreeMap::new(), Group::Name), "no finished jobs\n");
    }

    #[test]
    fn a_name_cannot_pass_for_a_number() {
        let name = r#"x","runtime_ms":5,"#;
        let used = Used::read(&event(1, name, "", "completed", 7));
        assert_eq!(used.runtime_ms, 7);
        assert_eq!(number(r#"{"a":null,"b":-1}"#, "a"), None);
    }

    #[test]
    fn options_are_words_that_a_shell_leaves_alone() {
        let parse = |args: &[&str]| {
            let args: Vec<_> = args.iter().map(OsString::from).collect();
            options(&args)
        };
        assert_eq!(parse(&[]), Some(Options::default()));
        let some = parse(&["--by", "name", "--since", "7d", "--json"]).unwrap();
        assert_eq!((some.group, some.json), (Group::Name, true));
        assert_eq!(some.since.as_deref(), Some("7d"));
        for bad in [
            &["--by"][..],
            &["--by", "host"],
            &["--since", "$(id)"],
            &["7d"],
        ] {
            assert_eq!(parse(bad), None);
        }
    }
}
