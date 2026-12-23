//! Choose a worker for a submission from the scheduler inventory.
use crate::{
    queue::{Capacity, Submission},
    resources,
};
use std::env;
use std::error::Error;
use std::fs;

use std::process::Stdio;
use std::thread;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Debug, PartialEq)]
pub struct Load {
    queued: usize,
    paused: bool,
    draining: bool,
    cpus: usize,
    load: f64,
    memory: u64,
    disk: Option<u64>,
    vram: Option<u64>,
    criu: bool,
    arch: String,
    accel: String,
    kernel: String,
    /// What running jobs leave free, from workers that report it.
    free: Option<Capacity>,
}

impl Load {
    fn parse(line: &str) -> Option<Self> {
        let (mut queued, mut paused, mut cpus, mut load) = (None, None, None, None);
        let (mut memory, mut vram, mut criu, mut draining) = (0, None, false, false);
        let mut disk = None;
        let (mut running, mut free_cpus, mut free_memory, mut gpu_running) =
            (None, None, None, false);
        let mut withheld = 0;
        let (mut arch, mut accel, mut kernel) = ("-".to_string(), "-".to_string(), "-".to_string());
        for field in line.split_whitespace() {
            match field.split_once('=')? {
                ("queued", value) => queued = value.parse().ok(),
                ("paused", value) => paused = Some(value == "1"),
                ("cpus", value) => cpus = value.parse().ok().filter(|&n| n > 0),
                ("load", value) => load = value.parse().ok(),
                ("disk", value) => disk = Some(value.parse().ok()?),
                ("memory", value) => memory = value.parse().ok()?,
                ("vram", value) => vram = value.parse().ok(),
                ("criu", value) => criu = value == "1",
                ("draining", value) => draining = value == "1",
                ("running", value) => running = value.parse().ok(),
                ("free_cpus", value) => free_cpus = value.parse().ok(),
                ("withheld_cpus", value) => withheld = value.parse().ok()?,
                ("free_memory", value) => free_memory = value.parse().ok(),
                ("gpu_running", value) => gpu_running = value == "1",
                ("arch", v) => arch = v.into(),
                ("accelerator", v) => accel = v.into(),
                ("kernel", v) => kernel = v.into(),
                // Newer workers may report more.
                _ => {}
            }
        }
        Some(Self {
            queued: queued?,
            paused: paused?,
            draining,
            cpus: cpus?,
            load: load?,
            memory,
            disk,
            arch,
            accel,
            kernel,
            vram,
            criu,
            // Older workers report no capacity.
            free: (|| {
                Some(Capacity {
                    cpus: free_cpus?,
                    withheld,
                    memory: free_memory?,
                    disk: disk?,
                    running: running?,
                    gpu: gpu_running,
                })
            })(),
        })
    }

    fn fits(&self, job: &Submission) -> Result<()> {
        if self.disk.is_some_and(|n| n <= crate::storage::budget(job))
            || (self.disk.is_none() && job.request.disk > 0)
        {
            return Err("insufficient available disk space".into());
        }
        let r = &job.request;
        if r.cpus > self.cpus {
            return Err("insufficient CPUs".into());
        }
        if r.memory > self.memory {
            return Err("insufficient available memory".into());
        }
        if r.gpu && self.vram.is_none_or(|n| n < r.vram) {
            return Err("GPU unavailable or insufficient VRAM".into());
        }
        if job.criu && !self.criu {
            return Err("CRIU unavailable".into());
        }
        Ok(())
    }

    fn per_cpu(&self) -> f64 {
        self.load / self.cpus as f64
    }

    /// Whether the worker could start the job now, with INPUT bytes staged.
    fn startable(&self, job: &Submission, input: u64) -> bool {
        let needed = crate::storage::budget(job).saturating_add(input);
        !self.paused
            && !self.draining
            && self
                .free
                .as_ref()
                .is_some_and(|free| free.admits(&job.request, needed))
    }
}

fn local(probe_gpu: bool) -> Result<Load> {
    let (queued, paused, draining) = crate::queue::backlog()?;
    let free = crate::queue::capacity(&crate::queue::root())?;
    let cpus = thread::available_parallelism().map_or(1, |n| n.get());
    let load = fs::read_to_string("/proc/loadavg")?
        .split_whitespace()
        .next()
        .unwrap_or("")
        .parse()?;
    Ok(Load {
        queued,
        paused,
        draining,
        cpus,
        load,
        arch: env::consts::ARCH.into(),
        kernel: fs::read_to_string("/proc/sys/kernel/osrelease")
            .unwrap_or_default()
            .trim()
            .into(),
        accel: if resources::policy("gpu").as_deref() == Some("1") {
            "nvidia"
        } else {
            "disabled"
        }
        .into(),
        memory: resources::memory(),
        disk: Some(free.disk),
        vram: if probe_gpu {
            resources::gpu().map(|g| g.0)
        } else {
            None
        },
        criu: resources::policy("criu").as_deref() == Some("1"),
        free: Some(free),
    })
}

pub fn admit(job: &Submission, delivered: bool) -> Result<()> {
    let mut worker = local(job.request.gpu)?;
    // Standalone CRIU experiments run without the NixOS module.
    if resources::policy("criu").is_none() {
        worker.criu = true;
    }
    // A scheduler has durably assigned this job. A transient dip after
    // staging should wait in the queue rather than lose its receipt.
    if delivered {
        worker.disk = Some(u64::MAX);
    }
    worker.fits(job)
}

pub fn report() -> Result<()> {
    let Load {
        queued,
        paused,
        draining,
        cpus,
        load,
        memory,
        disk,
        vram,
        criu,
        arch,
        accel,
        kernel,
        free,
    } = local(true)?;
    let free = free.unwrap_or_default();
    let vram = if crate::pressure::pause().as_deref() == Some(b"--gpu") {
        None
    } else {
        vram
    };
    println!(
        "queued={queued} paused={} draining={} cpus={cpus} load={load} memory={memory} disk={} vram={} criu={} arch={arch} accelerator={accel} kernel={kernel} dmtcp=1 running={} free_cpus={} free_memory={} gpu_running={} withheld_cpus={}",
        // Older schedulers skip a draining worker as paused.
        u8::from(paused || draining),
        u8::from(draining),
        disk.unwrap_or(0),
        vram.map_or_else(|| "-".to_owned(), |n| n.to_string()),
        u8::from(criu),
        free.running,
        free.cpus,
        free.memory,
        u8::from(free.gpu),
        free.withheld,
    );
    Ok(())
}

fn probe(host: &str) -> Option<Load> {
    let output = crate::scheduler::ssh(host)
        .args(["worker", "load"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| Load::parse(String::from_utf8_lossy(&output.stdout).trim()))?
}

/// Prefer a worker that can start the job now, then the shortest queue,
/// then the idlest machine per CPU, then list order.
fn choose(
    candidates: &[(String, Option<Load>)],
    startable: impl Fn(&Load) -> bool,
) -> Option<&str> {
    candidates
        .iter()
        .filter_map(|(host, load)| {
            Some((host, load.as_ref().filter(|l| !l.paused && !l.draining)?))
        })
        .min_by(|(_, a), (_, b)| {
            startable(b)
                .cmp(&startable(a))
                .then(a.queued.cmp(&b.queued))
                .then(a.per_cpu().total_cmp(&b.per_cpu()))
        })
        .map(|(host, _)| host.as_str())
}

fn candidates(hosts: &[String]) -> Vec<(String, Option<Load>)> {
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
    hosts.iter().cloned().zip(loads).collect()
}

pub fn nodes(hosts: &[String], json: bool) -> Result<()> {
    use crate::jobs::quote;
    if !json {
        println!(
            "HOST STATE CPUS FREE-CPUS LOAD RAM-GiB FREE-RAM-GiB VRAM-GiB CRIU RUNNING QUEUED ARCH ACCELERATOR KERNEL DISK-GiB"
        );
    }
    for (host, load) in candidates(hosts) {
        let Some(l) = load else {
            if json {
                println!(r#"{{"host":{},"state":"unreachable"}}"#, quote(&host));
            } else {
                println!("{host} unreachable");
            }
            continue;
        };
        let state = match (l.draining, l.queued, l.paused) {
            (true, 0, _) => "drained",
            (true, _, _) => "draining",
            (false, _, true) => "paused",
            _ => "online",
        };
        let free = l.free.as_ref();
        let running = free.map(|f| f.running);
        // The worker counts running jobs among its queued ones.
        let queued = l.queued.saturating_sub(running.unwrap_or(0));
        if json {
            let number = |n: Option<u64>| n.map_or_else(|| "null".to_owned(), |n| n.to_string());
            println!(
                r#"{{"host":{},"state":"{state}","cpus":{},"free_cpus":{},"load":{},"memory_bytes":{},"free_memory_bytes":{},"vram_bytes":{},"gpu_running":{},"criu":{},"running":{},"queued":{queued},"arch":{},"accelerator":{},"kernel":{},"disk_bytes":{}}}"#,
                quote(&host),
                l.cpus,
                number(free.map(|f| f.room(false) as u64)),
                l.load,
                l.memory,
                number(free.map(|f| f.memory)),
                number(l.vram),
                free.is_some_and(|f| f.gpu),
                l.criu,
                number(running.map(|n| n as u64)),
                quote(&l.arch),
                quote(&l.accel),
                quote(&l.kernel),
                number(l.disk),
            );
            continue;
        }
        let gib = |n: u64| format!("{:.2}", n as f64 / 1073741824.);
        let dash = || "-".to_string();
        println!(
            "{host} {state} {} {} {} {} {} {} {} {} {queued} {} {} {} {}",
            l.cpus,
            free.map_or_else(dash, |f| f.room(false).to_string()),
            l.load,
            gib(l.memory),
            free.map_or_else(dash, |f| gib(f.memory)),
            l.vram.map_or_else(dash, gib),
            l.criu,
            running.map_or_else(dash, |n| n.to_string()),
            l.arch,
            l.accel,
            l.kernel,
            l.disk.map_or_else(dash, gib)
        );
    }
    Ok(())
}

pub fn schedule(job: &Submission, hosts: &[String], input: u64) -> Option<String> {
    let mut candidates = candidates(hosts);
    for (_, load) in &mut candidates {
        *load = load.take().filter(|l| {
            l.fits(job).is_ok()
                && l.disk
                    .is_none_or(|n| n > input.saturating_add(crate::storage::budget(job)))
        });
    }
    choose(&candidates, |load| load.startable(job, input)).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(queued: usize, paused: bool, cpus: usize, load: f64) -> Option<Load> {
        Some(Load {
            queued,
            paused,
            draining: false,
            cpus,
            load,
            arch: "-".into(),
            accel: "-".into(),
            kernel: "-".into(),
            memory: 0,
            disk: None,
            vram: None,
            criu: false,
            free: None,
        })
    }

    #[test]
    fn parses_reports_and_ignores_unknown_fields() {
        assert_eq!(
            Load::parse("queued=2 paused=0 cpus=16 load=3.5 future=x"),
            load(2, false, 16, 3.5)
        );
        assert!(
            Load::parse("queued=0 paused=1 draining=1 cpus=1 load=0").is_some_and(|l| l.draining)
        );
        assert_eq!(Load::parse("queued=2 paused=0 cpus=16"), None);
        assert_eq!(Load::parse("queued=2 paused=0 cpus=0 load=1"), None);
        let report = "queued=3 paused=0 cpus=8 load=1 disk=900 running=2 free_cpus=5 free_memory=4096 gpu_running=1 withheld_cpus=2";
        let free = Capacity {
            cpus: 5,
            withheld: 2,
            memory: 4096,
            disk: 900,
            running: 2,
            gpu: true,
        };
        assert_eq!(Load::parse(report).unwrap().free, Some(free));
    }

    #[test]
    fn prefers_a_worker_that_can_start_the_job_now() {
        let submit = |args: &[&str]| {
            let args: Vec<_> = args.iter().map(std::ffi::OsString::from).collect();
            crate::queue::submit(&args).unwrap().job
        };
        let job = submit(&["--cpus", "2", "--memory", "1G", "--", "true"]);
        let worker = |queued, running, cpus| {
            let mut load = load(queued, false, 8, 0.0).unwrap();
            load.free = Some(Capacity {
                cpus,
                memory: 2 << 30,
                disk: u64::MAX,
                running,
                ..Capacity::default()
            });
            load
        };
        // Busy cores outweigh a shorter queue, and an older worker's
        // capacity is unknown.
        let candidates = vec![
            ("full".to_owned(), Some(worker(1, 1, 1))),
            ("legacy".to_owned(), load(0, false, 8, 0.0)),
            ("spare".to_owned(), Some(worker(2, 2, 4))),
        ];
        assert_eq!(choose(&candidates, |l| l.startable(&job, 0)), Some("spare"));
        // A job without requests waits for an idle worker.
        let alone = submit(&["--", "true"]);
        assert!(!worker(0, 1, 4).startable(&alone, 0));
        assert!(worker(0, 0, 8).startable(&alone, 0));
    }

    #[test]
    fn prefers_short_queues_then_idle_cpus_then_list_order() {
        let pick = |candidates: Vec<(&str, Option<Load>)>| {
            let candidates: Vec<_> = candidates
                .into_iter()
                .map(|(host, load)| (host.to_owned(), load))
                .collect();
            choose(&candidates, |_| false).map(str::to_owned)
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
        let mut draining = load(0, false, 4, 0.0);
        draining.as_mut().unwrap().draining = true;
        let drained = pick(vec![("a", draining), ("b", load(2, false, 4, 1.0))]);
        assert_eq!(drained.as_deref(), Some("b"));
        assert_eq!(pick(vec![("a", None)]), None);
    }
}
