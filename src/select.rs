//! Choose a worker for a submission among the hosts in COMPUTE_HOSTS.
use std::env;
use std::error::Error;
use std::fs;
use std::io::{self, Write};
use std::process::{Command, Stdio};
use std::thread;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Debug, PartialEq)]
pub struct Load {
    queued: usize,
    paused: bool,
    cpus: usize,
    load: f64,
}

impl Load {
    fn parse(line: &str) -> Option<Self> {
        let (mut queued, mut paused, mut cpus, mut load) = (None, None, None, None);
        for field in line.split_whitespace() {
            match field.split_once('=')? {
                ("queued", value) => queued = value.parse().ok(),
                ("paused", value) => paused = Some(value == "1"),
                ("cpus", value) => cpus = value.parse().ok().filter(|&n| n > 0),
                ("load", value) => load = value.parse().ok(),
                // Newer workers may report more.
                _ => {}
            }
        }
        Some(Self {
            queued: queued?,
            paused: paused?,
            cpus: cpus?,
            load: load?,
        })
    }

    fn per_cpu(&self) -> f64 {
        self.load / self.cpus as f64
    }
}

/// The `load` verb prints one line for remote clients to compare workers.
pub fn report() -> Result<()> {
    let (queued, paused) = crate::queue::backlog()?;
    let cpus = thread::available_parallelism().map_or(1, |n| n.get());
    let load = fs::read_to_string("/proc/loadavg")?;
    let load: f64 = load.split_whitespace().next().unwrap_or("").parse()?;
    println!(
        "queued={queued} paused={} cpus={cpus} load={load}",
        u8::from(paused)
    );
    Ok(())
}

pub fn hosts() -> Result<Vec<String>> {
    let list = env::var("COMPUTE_HOSTS")
        .map_err(|_| "set COMPUTE_HOSTS, for example with programs.compute.hosts")?;
    let hosts: Vec<String> = list
        .split([' ', ','])
        .filter(|host| !host.is_empty())
        .map(String::from)
        .collect();
    if hosts.is_empty() {
        return Err("COMPUTE_HOSTS lists no workers".into());
    }
    if let Some(host) = hosts
        .iter()
        .find(|host| host.starts_with('-') || matches!(host.as_str(), "auto" | "all"))
    {
        return Err(format!("invalid worker in COMPUTE_HOSTS: {host}").into());
    }
    Ok(hosts)
}

// Never prompt, so that probes can run side by side.
fn invoke(host: &str, args: &[&str]) -> io::Result<Command> {
    let mut cmd = if host == "local" {
        Command::new(env::current_exe()?)
    } else {
        let mut ssh = Command::new("ssh");
        ssh.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "--", host])
            .arg("compute");
        ssh
    };
    cmd.args(["--host", "local"])
        .args(args)
        .stdin(Stdio::null());
    Ok(cmd)
}

fn probe(host: &str) -> Option<Load> {
    let output = invoke(host, &["load"])
        .ok()?
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| Load::parse(String::from_utf8_lossy(&output.stdout).trim()))?
}

/// Prefer the shortest queue, then the idlest machine per CPU, then list order.
fn choose(candidates: &[(String, Option<Load>)]) -> Option<&str> {
    candidates
        .iter()
        .filter_map(|(host, load)| Some((host, load.as_ref().filter(|l| !l.paused)?)))
        .min_by(|(_, a), (_, b)| {
            a.queued
                .cmp(&b.queued)
                .then(a.per_cpu().total_cmp(&b.per_cpu()))
        })
        .map(|(host, _)| host.as_str())
}

pub fn auto() -> Result<String> {
    let hosts = hosts()?;
    let loads: Vec<_> = thread::scope(|scope| {
        let probes: Vec<_> = hosts
            .iter()
            .map(|host| scope.spawn(|| probe(host)))
            .collect();
        probes
            .into_iter()
            .map(|probe| probe.join().unwrap_or(None))
            .collect()
    });
    let candidates: Vec<_> = hosts.into_iter().zip(loads).collect();
    for (host, load) in &candidates {
        match load {
            None => eprintln!("compute: skipping {host}: unreachable or without a queue"),
            Some(load) if load.paused => eprintln!("compute: skipping {host}: paused"),
            Some(_) => {}
        }
    }
    let host = choose(&candidates).ok_or("no worker is available")?;
    eprintln!("compute: submitting to {host}");
    Ok(host.to_owned())
}

pub fn status_all() -> Result<()> {
    for host in hosts()? {
        println!("{host}:");
        io::stdout().flush()?;
        match invoke(&host, &["status"])?.status() {
            Ok(status) if status.success() => {}
            Ok(status) => println!("  unavailable ({status})"),
            Err(err) => println!("  unavailable ({err})"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(queued: usize, paused: bool, cpus: usize, load: f64) -> Option<Load> {
        Some(Load {
            queued,
            paused,
            cpus,
            load,
        })
    }

    #[test]
    fn parses_reports_and_ignores_unknown_fields() {
        assert_eq!(
            Load::parse("queued=2 paused=0 cpus=16 load=3.5 future=x"),
            load(2, false, 16, 3.5)
        );
        assert_eq!(Load::parse("queued=2 paused=0 cpus=16"), None);
        assert_eq!(Load::parse("queued=2 paused=0 cpus=0 load=1"), None);
    }

    #[test]
    fn prefers_short_queues_then_idle_cpus_then_list_order() {
        let pick = |candidates: Vec<(&str, Option<Load>)>| {
            let candidates: Vec<_> = candidates
                .into_iter()
                .map(|(host, load)| (host.to_owned(), load))
                .collect();
            choose(&candidates).map(str::to_owned)
        };
        let busy = pick(vec![
            ("a", load(1, false, 4, 0.0)),
            ("b", load(0, false, 4, 3.0)),
        ]);
        assert_eq!(busy.as_deref(), Some("b"));
        let idle = pick(vec![
            ("a", load(0, false, 4, 2.0)),
            ("b", load(0, false, 16, 2.0)),
        ]);
        assert_eq!(idle.as_deref(), Some("b"));
        let tie = pick(vec![
            ("a", load(0, false, 4, 0.0)),
            ("b", load(0, false, 4, 0.0)),
        ]);
        assert_eq!(tie.as_deref(), Some("a"));
        let skip = pick(vec![
            ("a", None),
            ("b", load(3, true, 4, 0.0)),
            ("c", load(9, false, 1, 5.0)),
        ]);
        assert_eq!(skip.as_deref(), Some("c"));
        assert_eq!(pick(vec![("a", None)]), None);
    }
}
