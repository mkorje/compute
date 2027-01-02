//! NVIDIA telemetry for the queue's exclusive GPU slot. Device-wide load
//! includes our own work, so use pmon attribution to detect foreground demand.
use super::{Level, Response, limit, metric};
use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// External activity is averaged over this many samples.
const WINDOW: usize = 5;
/// How many of them must reach the threshold too, so that a brief spike, as
/// from a desktop compositor, parks no job whatever the rest of the desktop
/// does.
const SUSTAINED: usize = 2;
/// How often to look for a sudden loss of VRAM between two samples.
const GLANCE: Duration = Duration::from_millis(50);
/// Readings of one process's VRAM can differ this much, in MiB.
const SLACK: f64 = 64.;
/// For how many samples a process that may use the encoder or decoder accounts
/// for their load. The driver averages, so the load outlasts the process.
const RECENT: usize = 3;
/// What a sample that failed counts as, in percent. The desktop may be busy.
const UNKNOWN: (f64, f64) = (100., 100.);

#[derive(Clone, Default)]
struct Processes {
    external: usize,
    sm: f64,
    video: f64,
    own_video: f64,
    /// The VRAM in MiB that each of the job's processes holds.
    own: Vec<(u32, f64)>,
}

/// The VRAM in MiB that processes hold together.
fn total(held: &[(u32, f64)]) -> f64 {
    held.iter().map(|(_, mib)| mib).sum()
}

fn processes(text: &str, ours: &str) -> Option<Processes> {
    let mut rows = text.lines();
    let header = rows.find(|line| line.trim_start().starts_with("# gpu"))?;
    let header: Vec<_> = header.split_whitespace().skip(1).collect();
    let column = |key: &str| header.iter().position(|name| *name == key);
    let (pid, sm, enc, dec, fb) = (
        column("pid")?,
        column("sm")?,
        column("enc")?,
        column("dec")?,
        column("fb")?,
    );
    let mut p = Processes::default();
    for row in rows {
        let fields: Vec<_> = row.split_whitespace().collect();
        if fields.first() != Some(&"0") {
            continue;
        }
        let id = *fields.get(pid)?;
        if id == "-" {
            continue;
        }
        let number = id.parse::<u32>().ok()?;
        let value = |n: usize| {
            fields
                .get(n)
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(0.)
        };
        if ours.split_whitespace().any(|v| v == id) {
            p.own_video += value(enc) + value(dec);
            p.own.push((number, value(fb)));
        } else {
            p.external += 1;
            p.sm += value(sm);
            p.video += value(enc) + value(dec);
        }
    }
    Some(p)
}

/// The VRAM in MiB that the driver's list of APPS gives for the processes
/// OURS, unless it lists none of them or cannot tell for one.
fn held_in(apps: &str, ours: &str) -> Option<f64> {
    let mut listed = apps
        .lines()
        .filter_map(|line| line.split_once(','))
        .filter(|(pid, _)| ours.split_whitespace().any(|p| p == pid.trim()))
        .map(|(_, mib)| mib.trim().parse::<f64>().ok())
        .peekable();
    listed.peek()?;
    listed.sum()
}

/// Whether the process with these MAPS has loaded one of the driver's video
/// libraries. A CUDA program cannot reach the encoder or decoder without.
fn uses_video(maps: &str) -> bool {
    ["/libnvcuvid.so", "/libnvidia-encode.so"]
        .iter()
        .any(|library| maps.contains(library))
}

fn smi(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new("timeout")
        .args(["-k", "1", "4", program])
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

/// Follows the device's free VRAM while a job runs. Another program can take
/// all of it within a fraction of the time that one sample needs.
#[derive(Default)]
struct Watch {
    /// The last reading in MiB, and when it came.
    latest: Arc<Mutex<Option<(Instant, f64)>>>,
    wanted: Arc<AtomicBool>,
    reader: Option<(Instant, JoinHandle<()>)>,
}

impl Watch {
    /// Start or stop reading from PROGRAM. Without readings, only the samples tell how
    /// much VRAM is free.
    fn follow(&mut self, program: &str, wanted: bool) {
        self.wanted.store(wanted, Ordering::Relaxed);
        let recent = Duration::from_secs(10);
        if !wanted
            || self.reader.as_ref().is_some_and(|(started, reader)| {
                !reader.is_finished() || started.elapsed() < recent
            })
        {
            return;
        }
        let child = Command::new(program)
            .args([
                "--id=0",
                "--query-gpu=memory.free",
                "--format=csv,noheader,nounits",
                "--loop-ms=250",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let (latest, wanted) = (self.latest.clone(), self.wanted.clone());
        let reader = thread::spawn(move || {
            let Ok(mut child) = child else {
                return;
            };
            let lines = child.stdout.take().map(BufReader::new);
            for line in lines.into_iter().flat_map(BufRead::lines) {
                let free = line.ok().and_then(|line| line.trim().parse().ok());
                *latest.lock().unwrap() = free.map(|free| (Instant::now(), free));
                if !wanted.load(Ordering::Relaxed) {
                    break;
                }
            }
            *latest.lock().unwrap() = None;
            let _ = child.kill();
            let _ = child.wait();
        });
        self.reader = Some((Instant::now(), reader));
    }

    /// The VRAM free now, in MiB, if a reading came after SINCE and is not old.
    fn free(&self, since: Option<Instant>) -> Option<f64> {
        let (at, free) = (*self.latest.lock().unwrap())?;
        (Some(at) > since && at.elapsed() < Duration::from_secs(1)).then_some(free)
    }
}

/// What a sample says about the device as a whole.
#[derive(Clone, Copy, Default)]
struct Device {
    free: Option<f64>,
    load: Option<f64>,
    power: Option<f64>,
    temp: Option<f64>,
    enc: Option<f64>,
    dec: Option<f64>,
    /// Its VRAM in bytes.
    total: Option<u64>,
}

impl Device {
    fn parse(csv: &str) -> Self {
        let mut values = csv.trim().split(',');
        let mut value = || {
            values
                .next()?
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite() && *n >= 0.)
        };
        Self {
            free: value(),
            load: value(),
            power: value(),
            temp: value(),
            enc: value(),
            dec: value(),
            total: value().map(|mib| (mib as u64) << 20),
        }
    }
}

/// How other programs use an engine of the device.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
enum Demand {
    /// Less than would park a job, as from an open desktop.
    Baseline,
    /// Much, but not for long enough to tell.
    Spike,
    Sustained,
}

impl Demand {
    /// Judge recent SAMPLES, the newest last, by the THRESHOLD that parks a
    /// job.
    fn judge(samples: impl ExactSizeIterator<Item = f64> + Clone, threshold: Option<f64>) -> Self {
        let Some(threshold) = threshold else {
            return Demand::Baseline;
        };
        let count = samples.len();
        let newest = samples.clone().last().unwrap_or(0.);
        let high = samples.clone().filter(|&n| n >= threshold).count();
        let average = samples.sum::<f64>() / count as f64;
        if average >= threshold && high >= SUSTAINED {
            Demand::Sustained
        } else if newest >= threshold {
            Demand::Spike
        } else {
            Demand::Baseline
        }
    }

    fn name(self) -> &'static str {
        match self {
            Demand::Baseline => "baseline",
            Demand::Spike => "spike",
            Demand::Sustained => "sustained",
        }
    }
}

pub(super) struct Monitor {
    // nvidia-smi, the cgroup that holds the job's processes, and /proc.
    program: String,
    workload: PathBuf,
    proc: PathBuf,
    // Once a job is parked its memory looks free. Retain what each of its
    // processes held before that until resume or until they have exited.
    parked: Vec<(u32, f64)>,
    // Whether the last decision was to keep the job off the device.
    wanted: bool,
    // What they held in the last sample that could tell.
    own: Vec<(u32, f64)>,
    // What other programs held before the job took any, or less if some of
    // them have ended since.
    others_mib: Option<f64>,
    // For how many more samples the encoder's and decoder's load can be the
    // job's own.
    plays: usize,
    // Recent external SM and video engine percentages.
    recent: VecDeque<(f64, f64)>,
    // The last sample.
    device: Device,
    processes: Option<Processes>,
    // What the job held on the device just before that, if known, and when
    // the device answered.
    held: Option<f64>,
    sampled: Option<Instant>,
    watch: Watch,
    // The free VRAM below which a running job has to park. Nothing has to
    // happen before the next sample without one.
    alarm: Option<f64>,
    // The VRAM still free after other programs suddenly took much of it.
    loss: Option<f64>,
}

impl Default for Monitor {
    fn default() -> Self {
        Self {
            program: "/run/current-system/sw/bin/nvidia-smi".into(),
            workload: Path::new(crate::resources::SLICE).join("compute-gpu.service/workload"),
            proc: "/proc".into(),
            parked: Vec::new(),
            wanted: false,
            own: Vec::new(),
            others_mib: None,
            plays: 0,
            recent: VecDeque::new(),
            device: Device::default(),
            processes: None,
            held: None,
            sampled: None,
            watch: Watch::default(),
            alarm: None,
            loss: None,
        }
    }
}

#[derive(Default)]
pub(super) struct Reading {
    pub summary: String,
    pub response: Response,
    /// Whether the job should leave the device, even if the response is to
    /// hold every job.
    pub wanted: bool,
    /// How other programs use the device, if the monitor looks.
    demand: Option<Demand>,
}

impl Reading {
    /// Whether other programs keep the device busy, and do not only hold VRAM.
    pub fn in_use(&self) -> bool {
        self.demand == Some(Demand::Sustained)
    }
}

impl Monitor {
    pub fn poll(&mut self, mode: &str) -> Reading {
        if std::env::var_os("COMPUTE_GPU_MONITOR").is_none() {
            return Reading::default();
        }
        self.decide(mode, |total| {
            Limits::config(crate::resources::vram_reserve(total))
        })
    }

    /// Decide by a new sample, or by two if the monitor has just started and
    /// cannot tell a spike from a game yet. The monitor before it may have
    /// parked a job for that game, which must not return meanwhile. LIMITS
    /// apply to a device with this many bytes of VRAM.
    fn decide(&mut self, mode: &str, limits: impl Fn(Option<u64>) -> Limits) -> Reading {
        let first = self.recent.is_empty();
        let reading = self.sample(mode, &limits);
        if first && reading.demand == Some(Demand::Spike) {
            return self.sample(mode, &limits);
        }
        reading
    }

    /// Take a sample and decide by it, or at once if other programs suddenly
    /// take VRAM.
    fn sample(&mut self, mode: &str, limits: impl Fn(Option<u64>) -> Limits) -> Reading {
        const QUERY: &str = concat!(
            "--query-gpu=memory.free,utilization.gpu,power.draw,",
            "temperature.gpu,utilization.encoder,utilization.decoder,memory.total"
        );
        if let Some(free) = self.loss.take() {
            return self.yield_vram(free, mode, limits(self.device.total));
        }
        self.begin();
        let before = self.held();
        let args = ["--id=0", QUERY, "--format=csv,noheader,nounits"];
        let device = Device::parse(&smi(&self.program, &args).unwrap_or_default());
        // The job can have grown or shrunk in between. The smaller reading
        // makes it seem to grow more until the next, and others less.
        let held = before.and_then(|before| Some(before.min(self.held()?)));
        let answered = Instant::now();
        // Counting the processes' use takes the driver about a second.
        let (done, sampling) = mpsc::channel();
        let program = self.program.clone();
        thread::spawn(move || {
            let _ = done.send(smi(&program, &["pmon", "-i", "0", "-c", "1", "-s", "um"]));
        });
        let limits = limits(device.total);
        let tasks = loop {
            match sampling.recv_timeout(GLANCE) {
                Err(RecvTimeoutError::Timeout) => {}
                tasks => break tasks.ok().flatten().unwrap_or_default(),
            }
            // Drop this sample then. It may hold what the job had on the
            // device before it parks.
            if let Some(free) = self.lost() {
                return self.yield_vram(free, mode, limits);
            }
        };
        let ours = self.ours();
        let running = !ours.is_empty();
        self.forget_exited(&ours);
        let reading = self.evaluate(device, processes(&tasks, &ours), running, mode, limits);
        (self.held, self.sampled) = (held, Some(answered));
        self.watch.follow(&self.program, running);
        reading
    }

    /// Wait for TIME, or until other programs suddenly take VRAM.
    pub fn wait(&mut self, time: Duration) {
        let end = Instant::now() + time;
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            self.loss = self.lost();
            if self.loss.is_some() {
                return;
            }
            // Nothing sets the alarm meanwhile.
            thread::sleep(self.alarm.map_or(left, |_| left.min(GLANCE)));
        }
    }

    /// The job's processes.
    fn ours(&self) -> String {
        fs::read_to_string(self.workload.join("cgroup.procs")).unwrap_or_default()
    }

    /// The VRAM that a running job holds now, in MiB, if the driver tells.
    fn held(&self) -> Option<f64> {
        let ours = self.ours();
        if ours.is_empty() {
            return None;
        }
        let args = [
            "--query-compute-apps=pid,used_memory",
            "--format=csv,noheader,nounits",
        ];
        held_in(&smi(&self.program, &args)?, &ours)
    }

    /// The VRAM still free if other programs have taken so much since the
    /// last sample that the running job has to park. What the job took itself
    /// can wait for the next sample, or its short peaks would now park it.
    fn lost(&mut self) -> Option<f64> {
        let alarm = self.alarm?;
        let before = self.watch.free(self.sampled).filter(|&n| n < alarm)?;
        let own = self.held();
        // The job may have been at a peak that has passed by now.
        let asked = Instant::now();
        let free = loop {
            if let Some(free) = self.watch.free(Some(asked)) {
                break free.max(before);
            }
            if asked.elapsed() >= Duration::from_secs(1) {
                return None;
            }
            thread::sleep(GLANCE);
        };
        // Whatever this finds, the next sample decides again.
        self.alarm = None;
        (free < alarm && self.taken(free, own, alarm)).then_some(free)
    }

    /// Whether other programs took so much VRAM since the last sample that
    /// this alone would leave less than ALARM, given what is FREE now and what
    /// the job's OWN processes hold. If nobody can tell, leave it to the next
    /// sample. A job that returns to the device takes much by itself.
    fn taken(&self, free: f64, own: Option<f64>, alarm: f64) -> bool {
        self.device
            .free
            .zip(self.held)
            .zip(own)
            .is_some_and(|((was, held), own)| {
                let theirs = was - free - (own - held);
                theirs > SLACK && was - theirs < alarm
            })
    }

    /// Need no room for parked processes that are not among OURS any more.
    fn forget_exited(&mut self, ours: &str) {
        self.parked
            .retain(|&(pid, _)| ours.split_whitespace().any(|v| v.parse() == Ok(pid)));
    }

    /// Decide by the last sample, but for the VRAM still FREE.
    fn yield_vram(&mut self, free: f64, mode: &str, limits: Limits) -> Reading {
        self.device.free = Some(free);
        self.respond(true, mode, limits)
    }

    fn evaluate(
        &mut self,
        device: Device,
        processes: Option<Processes>,
        running: bool,
        mode: &str,
        limits: Limits,
    ) -> Reading {
        self.device = device;
        let Device { load, enc, dec, .. } = device;
        let processes = processes.map(|p| self.attribute(p));
        let used = processes.as_ref().map_or(UNKNOWN, |p| {
            // Each process's sample can cover a different moment, so
            // their sum can exceed what the whole device did. The
            // desktop then looked busy while the GPU was nearly idle.
            let sm = load.map_or(p.sm, |load| p.sm.min(load));
            let video = match (enc, dec) {
                (Some(enc), Some(dec)) => p.video.min(enc + dec),
                _ => p.video,
            };
            (sm, video)
        });
        if self.recent.len() == WINDOW {
            self.recent.pop_front();
        }
        self.recent.push_back(used);
        self.processes = processes;
        self.respond(running, mode, limits)
    }

    /// Look at the job before the device. A process can end while a sample is
    /// taken, and its load would then seem to be someone else's.
    fn begin(&mut self) {
        self.plays = self.plays.saturating_sub(1);
        self.look_for_video();
    }

    /// Find out who keeps the encoder or decoder busy that no process in P
    /// claims to use. The driver can count nothing for some that play video.
    /// It is not the job if that cannot use those engines, or is parked.
    fn attribute(&mut self, mut p: Processes) -> Processes {
        let video = self.device.enc.unwrap_or(0.) + self.device.dec.unwrap_or(0.);
        if video > 0. && p.video + p.own_video == 0. {
            self.look_for_video();
            let parked = total(&self.parked) > 0. && total(&p.own) == 0.;
            if parked || self.plays == 0 {
                p.video = video;
            }
        }
        p
    }

    /// Note whether one of the job's processes may use the encoder or decoder.
    /// That of compute-keeper in the same cgroup holds capabilities, so only
    /// its maps are out of reach.
    fn look_for_video(&mut self) {
        let found = self.ours().split_whitespace().any(|pid| {
            fs::read(self.proc.join(pid).join("maps"))
                .is_ok_and(|maps| uses_video(&String::from_utf8_lossy(&maps)))
        });
        if found {
            self.plays = RECENT;
        }
    }

    /// Decide by the last sample.
    fn respond(&mut self, running: bool, mode: &str, limits: Limits) -> Reading {
        let Device {
            free,
            load,
            power,
            temp,
            enc,
            dec,
            ..
        } = self.device;
        let p = self.processes.as_ref();
        let judge = |pick: fn(&(f64, f64)) -> f64, threshold| {
            Demand::judge(self.recent.iter().map(pick), threshold)
        };
        let sm = judge(|n| n.0, limits.sm);
        let video = judge(|n| n.1, limits.video);
        let demand = if sm > video { sm } else { video };
        let mut summary = format!(
            " gpu_free_mib={} gpu_pct={} gpu_w={} gpu_c={} enc_pct={} dec_pct={} external_pids={} external_sm_pct={} external_video_pct={} external_demand={}",
            metric(free),
            metric(load),
            metric(power),
            metric(temp),
            metric(enc),
            metric(dec),
            p.map_or_else(|| "-".into(), |v| v.external.to_string()),
            metric(p.map(|v| v.sm)),
            metric(p.map(|v| v.video)),
            p.map_or("unknown", |_| demand.name()),
        );
        let previous = total(&self.own);
        if !running {
            self.parked.clear();
            self.own.clear();
        }
        let own = p.map_or(0., |v| total(&v.own));
        if let Some(p) = p
            && running
        {
            self.own.clone_from(&p.own);
        }
        // A job that was free to return may be back, and would count twice if
        // the processes could not be read.
        let required = if p.is_none() && !self.wanted {
            0.
        } else {
            (total(&self.parked) - own).max(0.)
        };
        let high = |value: Option<f64>, threshold: Option<f64>| {
            threshold.is_some_and(|max| value.is_none_or(|n| n >= max))
        };
        let least = limits.reserve.map(|min| min + required);
        let short = least.is_some_and(|least| free.is_none_or(|n| n < least));
        let response = if high(power, limits.power) {
            Response(Level::Park, "gpu-power")
        } else if short {
            Response(Level::Park, "vram-reserve")
        } else if mode == "unlimited" {
            Response::default()
        } else if sm == Demand::Sustained {
            Response(Level::Park, "external-gpu")
        } else if video == Demand::Sustained {
            Response(Level::Park, "external-video")
        } else {
            Response::default()
        };
        let wanted = response.0 == Level::Park;
        self.wanted = wanted;
        let response = if high(temp, limits.temp) {
            Response(Level::Hold, "gpu-temperature")
        } else {
            response
        };
        if wanted {
            if total(&self.own) > total(&self.parked) {
                self.parked.clone_from(&self.own);
            }
        } else if own > 0. {
            self.parked.clear();
        }
        self.alarm = least.filter(|_| running && response == Response::default());
        if let (Some(_), Some(free), Some(vram)) = (p, free, self.device.total) {
            let vram = vram as f64 / (1 << 20) as f64;
            // The device answers before the processes. A program of the job that
            // ended in between held VRAM in the last sample too.
            if total(&self.parked) == 0. {
                // The smaller reading can only make others seem to hold more.
                let others = (vram - free - own.min(previous)).max(0.);
                self.others_mib = if own == 0. && previous == 0. {
                    Some(others)
                } else {
                    // They can also have ended while the job runs.
                    self.others_mib.map(|known| known.min(others))
                };
            }
            // Whatever others have taken since can become free again.
            let room = (self.others_mib.zip(limits.reserve))
                .map(|(others, reserve)| (vram - others - reserve).max(0.))
                .filter(|&room| short && total(&self.parked) > room);
            if let Some(room) = room {
                let held = total(&self.parked);
                summary.push_str(&format!(" {JOB_VRAM}={held:.0} {ROOM}={room:.0}"));
            }
        }
        if p.is_none() {
            summary.push_str(" pmon=unavailable");
        }
        Reading {
            summary,
            response,
            wanted,
            demand: Some(demand),
        }
    }
}

/// What a parked job held that is too large even beside what other programs
/// held before it, and what would fit beside that, both in MiB.
pub const JOB_VRAM: &str = "gpu_job_mib";
pub const ROOM: &str = "gpu_room_mib";

#[derive(Default)]
struct Limits {
    temp: Option<f64>,
    power: Option<f64>,
    reserve: Option<f64>,
    sm: Option<f64>,
    video: Option<f64>,
}
impl Limits {
    fn config(reserve: u64) -> Self {
        Self {
            temp: limit("GPU_TEMP"),
            power: limit("GPU_POWER"),
            reserve: (reserve > 0).then(|| reserve as f64 / (1 << 20) as f64),
            sm: limit("EXTERNAL_GPU"),
            video: limit("EXTERNAL_VIDEO"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn safeguards_remain_active_in_unlimited_mode() {
        let mut monitor = Monitor::default();
        let mut sample = |csv| {
            let limits = Limits {
                temp: Some(80.),
                power: Some(175.),
                sm: Some(30.),
                ..Default::default()
            };
            let reading = monitor.evaluate(Device::parse(csv), None, true, "unlimited", limits);
            (reading.response, reading.wanted)
        };
        assert_eq!(sample("4000,99,150,65,0,0"), (Response::default(), false));
        assert_eq!(
            sample("4000,99,180,65,0,0"),
            (Response(Level::Park, "gpu-power"), true)
        );
        // A hot device holds every job, and may be wanted besides.
        let hot = Response(Level::Hold, "gpu-temperature");
        assert_eq!(sample("4000,99,150,85,0,0"), (hot, false));
        assert_eq!(sample("4000,99,180,85,0,0"), (hot, true));
        assert_eq!(sample("").0.0, Level::Hold);
    }
    #[test]
    fn attribution() {
        let table = "# gpu pid type sm mem enc dec jpg ofa fb ccpm command\n# Idx ...\n0 11 C 99 70 75 85 - - 4096 0 own\n0 22 G 8 - 0 12 - - 123 0 video";
        let p = processes(table, "11\n").unwrap();
        assert_eq!(
            (p.external, p.sm, p.video, total(&p.own)),
            (1, 8., 12., 4096.)
        );
        let limits = || Limits {
            sm: Some(25.),
            video: Some(10.),
            ..Default::default()
        };
        let csv = "100,100,90.7,51.84,75,97";
        let mut monitor = Monitor::default();
        let mut sample = |limits| {
            monitor.evaluate(
                Device::parse(csv),
                Some(p.clone()),
                true,
                "background",
                limits,
            )
        };
        let r = sample(limits());
        assert_eq!(r.response, Response::default());
        assert!(r.summary.contains("gpu_c=51.8"));
        assert!(r.summary.ends_with("external_demand=spike"));
        assert!(!r.in_use());
        let r = sample(limits());
        assert_eq!(r.response, Response(Level::Park, "external-video"));
        assert!(r.summary.ends_with("external_demand=sustained") && r.in_use());
    }
    #[test]
    fn brief_external_spikes_do_not_park() {
        let mut monitor = Monitor::default();
        let mut sample = |sm| {
            monitor
                .evaluate(
                    Device::parse("4000,100,100,60,0,0"),
                    Some(Processes {
                        external: 1,
                        sm,
                        ..Default::default()
                    }),
                    true,
                    "background",
                    Limits {
                        sm: Some(30.),
                        ..Default::default()
                    },
                )
                .response
                .0
        };
        for _ in 0..WINDOW {
            assert_eq!(sample(5.), Level::Run);
        }
        // One compositor spike averages out.
        assert_eq!(sample(80.), Level::Run);
        for _ in 0..WINDOW {
            assert_eq!(sample(5.), Level::Run);
        }
        // Nor does one add up with what the desktop always uses.
        for _ in 0..WINDOW {
            assert_eq!(sample(20.), Level::Run);
        }
        assert_eq!(sample(100.), Level::Run);
        for _ in 0..WINDOW {
            assert_eq!(sample(20.), Level::Run);
        }
        for _ in 0..WINDOW {
            assert_eq!(sample(5.), Level::Run);
        }
        // Sustained use, such as a game, parks within a few seconds.
        assert_eq!(sample(80.), Level::Run);
        assert_eq!(sample(80.), Level::Park);
    }
    #[test]
    fn external_use_cannot_exceed_the_device() {
        let mut monitor = Monitor::default();
        let mut sample = |csv| {
            monitor
                .evaluate(
                    Device::parse(csv),
                    Some(Processes {
                        external: 9,
                        sm: 46.,
                        video: 30.,
                        ..Default::default()
                    }),
                    true,
                    "background",
                    Limits {
                        sm: Some(30.),
                        video: Some(20.),
                        ..Default::default()
                    },
                )
                .response
        };
        // Desktop processes reported 46% while the device did 2%, as on one test host.
        for _ in 0..2 * WINDOW {
            assert_eq!(sample("6500,2,24,50,0,5").0, Level::Run);
        }
        for _ in 0..WINDOW {
            sample("6500,60,24,50,0,5");
        }
        assert_eq!(
            sample("6500,60,24,50,0,5"),
            Response(Level::Park, "external-gpu")
        );
        for _ in 0..WINDOW {
            sample("6500,0,24,50,25,10");
        }
        assert_eq!(
            sample("6500,0,24,50,25,10"),
            Response(Level::Park, "external-video")
        );
    }
    #[test]
    fn video_that_nobody_claims_parks_a_job_that_uses_none() {
        const BROWSER: &str = "0 22 C+G 0 0 0 0 - - 90 0 web";
        const JOB: &str = "0 11 C - - - - - - 1000 0 train";
        let dir = std::env::temp_dir().join(format!("compute-decoder-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("11")).unwrap();
        let run = |pids: &str| fs::write(dir.join("cgroup.procs"), pids).unwrap();
        let load = |library: &str| {
            let maps = format!("7f00-7f01 r-xp 0 0:1 5 /lib/{library}.so.1\n");
            fs::write(dir.join("11/maps"), maps).unwrap();
        };
        let video = Response(Level::Park, "external-video");
        // The device decodes, and pmon counts nothing for the browser.
        let (busy, idle) = ("6000,60,90,50,0,40", "6000,60,90,50,0,0");
        let mut monitor = Monitor {
            workload: dir.clone(),
            proc: dir.clone(),
            ..Default::default()
        };
        // The job's processes as a sample begins and as it ends.
        let mut sample = |before, after, csv, rows: &[&str]| {
            let table = format!(
                "# gpu pid type sm mem enc dec jpg ofa fb ccpm command\n{}",
                rows.join("\n")
            );
            run(before);
            monitor.begin();
            run(after);
            let ours = monitor.ours();
            let limits = Limits {
                sm: Some(30.),
                video: Some(20.),
                ..Default::default()
            };
            let p = processes(&table, &ours);
            let running = !ours.is_empty();
            let r = monitor.evaluate(Device::parse(csv), p, running, "background", limits);
            (r.response, r.summary)
        };
        // A job that has nothing to do with video. The maps of a process that
        // has just ended are gone.
        let own = "11\n12\n";
        load("libcuda");
        assert_eq!(
            sample(own, own, busy, &[JOB, BROWSER]).0,
            Response::default()
        );
        let (response, summary) = sample(own, own, busy, &[JOB, BROWSER]);
        assert_eq!(response, video);
        assert!(summary.contains("external_video_pct=40.0"), "{summary}");
        // The video goes on once the job is off the device.
        for _ in 0..WINDOW {
            assert_eq!(sample(own, own, busy, &[BROWSER]).0, video);
        }
        for _ in 0..WINDOW {
            sample(own, own, idle, &[BROWSER]);
        }
        // The job returns and completes.
        assert_eq!(
            sample(own, own, idle, &[JOB, BROWSER]).0,
            Response::default()
        );
        // Jobs that decode by themselves never park for that, also not if they
        // begin or end while the monitor takes a sample, or between two.
        load("libnvcuvid");
        for (before, after) in [
            ("11", "11"),
            ("11", ""),
            ("", ""),
            ("", "11"),
            ("11", ""),
            ("", ""),
            ("", ""),
            ("11", ""),
        ] {
            assert_eq!(
                sample(before, after, busy, &[BROWSER]).0,
                Response::default()
            );
        }
        // A job without a library that follows them uses none.
        load("libcuda");
        for _ in 0..WINDOW {
            sample("11", "11", busy, &[BROWSER]);
        }
        assert_eq!(sample("11", "11", busy, &[BROWSER]).0, video);
        fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn a_job_survives_one_sample_without_processes() {
        let mut monitor = Monitor::default();
        let mut sample = |own_mib: Option<f64>| {
            let known = own_mib.map(|own_mib| Processes {
                own: vec![(11, own_mib)],
                ..Default::default()
            });
            let limits = Limits {
                sm: Some(30.),
                video: Some(30.),
                reserve: Some(1024.),
                ..Default::default()
            };
            monitor.evaluate(
                Device::parse("3000,99,90,50,0,0"),
                known,
                true,
                "background",
                limits,
            )
        };
        for _ in 0..WINDOW {
            assert_eq!(sample(Some(4000.)).response, Response::default());
        }
        let r = sample(None);
        assert_eq!(r.response, Response::default());
        assert!(
            r.summary
                .ends_with("external_demand=unknown pmon=unavailable")
        );
        assert_eq!(sample(Some(4000.)).response, Response::default());
        // Two of the last few are too many. What the job held is still known.
        assert_eq!(sample(None).response, Response(Level::Park, "external-gpu"));
        assert_eq!(total(&monitor.parked), 4000.);
        // A monitor that has never seen the processes parks the job at once.
        let mut monitor = Monitor::default();
        let limits = || Limits {
            video: Some(30.),
            ..Default::default()
        };
        for expected in [Level::Run, Level::Park] {
            let r = monitor.evaluate(Device::default(), None, true, "background", limits());
            assert_eq!(r.response.0, expected);
        }
    }
    #[test]
    fn parked_vram_does_not_count_as_foreground_headroom() {
        let mut m = Monitor::default();
        let mut sample = |free: &str, own_mib| {
            m.evaluate(
                Device::parse(free),
                Some(Processes {
                    own: vec![(11, own_mib)],
                    ..Default::default()
                }),
                true,
                "background",
                Limits {
                    reserve: Some(1024.),
                    ..Default::default()
                },
            )
            .response
            .0
        };
        assert_eq!(sample("500", 4096.), Level::Park);
        assert_eq!(sample("4596", 0.), Level::Park);
        assert_eq!(sample("5120", 0.), Level::Run);
    }

    #[test]
    fn a_failed_reading_does_not_count_a_returned_job_twice() {
        let mut m = Monitor::default();
        let mut sample = |free: &str, own_mib: Option<f64>| {
            let processes = own_mib.map(|mib| Processes {
                own: vec![(11, mib)],
                ..Default::default()
            });
            let limits = Limits {
                reserve: Some(1024.),
                ..Default::default()
            };
            let reading = m.evaluate(Device::parse(free), processes, true, "background", limits);
            reading.response.0
        };
        assert_eq!(sample("500", Some(4096.)), Level::Park);
        // Until there is room for the job, a reading that fails changes nothing.
        assert_eq!(sample("4596", None), Level::Park);
        assert_eq!(sample("5200", Some(0.)), Level::Run);
        // Then it may be back on the device.
        assert_eq!(sample("1104", None), Level::Run);
        assert_eq!(sample("1104", Some(4096.)), Level::Run);
        // Without readings, the reserve still holds.
        assert_eq!(sample("1000", None), Level::Park);
    }
    #[test]
    fn a_job_that_its_own_size_keeps_parked_is_told_apart() {
        // Whether it parks, and what the state then says of the job.
        let sample = |m: &mut Monitor, free: u32, own_mib| {
            let known = Processes {
                own: vec![(11, own_mib)],
                ..Default::default()
            };
            let limits = Limits {
                reserve: Some(1024.),
                ..Default::default()
            };
            let device = Device::parse(&format!("{free},99,90,50,0,0,8192"));
            let reading = m.evaluate(device, Some(known), true, "background", limits);
            let says = reading.summary.split_once(" gpu_job_mib=");
            let says = says.map(|(_, says)| says.to_owned());
            (reading.response.0 == Level::Park, says)
        };
        // A desktop and a model hold more than the reserve.
        let mut m = Monitor::default();
        assert_eq!(sample(&mut m, 6192, 0.), (false, None));
        let too_large = (true, Some("6000 gpu_room_mib=5168".to_owned()));
        assert_eq!(sample(&mut m, 192, 6000.), too_large);
        assert_eq!(sample(&mut m, 6192, 0.), too_large);
        // A game that takes the rest changes nothing about that.
        assert_eq!(sample(&mut m, 3000, 0.), too_large);
        // One of its programs ends during a sample, and the next begins.
        let mut m = Monitor::default();
        for (free, own) in [(6192, 0.), (1192, 5000.), (1192, 0.), (1192, 5000.)] {
            assert_eq!(sample(&mut m, free, own), (false, None));
        }
        assert_eq!(sample(&mut m, 700, 5000.), (true, None));
        // The model unloads after the job has begun, and the job grows.
        let mut m = Monitor::default();
        for (free, own) in [(6192, 0.), (5892, 300.), (7892, 300.), (2192, 6000.)] {
            assert_eq!(sample(&mut m, free, own), (false, None));
        }
        assert_eq!(sample(&mut m, 700, 6000.), (true, None));
        // This job runs well until a game takes the rest, and returns after it.
        let mut m = Monitor::default();
        assert_eq!(sample(&mut m, 6192, 0.), (false, None));
        assert_eq!(sample(&mut m, 1192, 5000.), (false, None));
        assert_eq!(sample(&mut m, 700, 5000.), (true, None));
        assert_eq!(sample(&mut m, 5700, 0.), (true, None));
        assert_eq!(sample(&mut m, 6192, 0.), (false, None));
    }

    #[test]
    fn a_parked_job_needs_no_room_for_a_process_that_has_exited() {
        let mut monitor = Monitor::default();
        let mut sample = |free: u32, own: &str, ours: &str| {
            let table = format!("# gpu pid type sm enc dec fb command\n{own}");
            let limits = Limits {
                reserve: Some(1000.),
                ..Default::default()
            };
            let device = Device::parse(&format!("{free},50,100,50,0,0,8192"));
            monitor.forget_exited(ours);
            let processes = processes(&table, ours);
            monitor
                .evaluate(device, processes, true, "background", limits)
                .response
        };
        let both = "0 11 C 50 - - 3000 train\n0 12 C 50 - - 2000 train\n";
        assert_eq!(sample(2000, both, "11 12"), Response::default());
        assert_eq!(sample(900, both, "11 12"), SHORT);
        // A game took some of what the job left.
        assert_eq!(sample(4500, "", "11 12"), SHORT);
        assert_eq!(sample(4500, "", "11"), Response::default());
        // Nor does the job return while others need the rest.
        assert_eq!(sample(900, "", "11"), SHORT);
        assert_eq!(sample(3900, "", "11"), SHORT);
        // One that never held any still runs.
        assert_eq!(sample(1000, "", "10"), Response::default());

        // The job can take more until it has parked.
        let grown = "0 11 C 50 - - 4000 train\n0 12 C 50 - - 2000 train\n\
                     0 13 C 50 - - 1000 train\n";
        assert_eq!(sample(2000, both, "11 12"), Response::default());
        assert_eq!(sample(900, both, "11 12"), SHORT);
        assert_eq!(sample(100, grown, "11 12 13"), SHORT);
        assert_eq!(sample(7100, "", "11 12 13"), SHORT);
        assert_eq!(sample(7100, "", "11 12"), Response::default());
    }

    /// A monitor of a job that holds VRAM on a test double of the device.
    struct Desk(PathBuf, Monitor);
    impl Desk {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("compute-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("cgroup.procs"), "11\n").unwrap();
            // Its state is the free VRAM and what the job holds. A reading of
            // the processes makes it the next one, and then takes a while. One
            // of what the job holds can come just after or before a peak ends.
            let script = r##"#!/bin/sh
                cd "${0%/*}"
                read -r free own < state
                case "$*" in
                    *--loop-ms*)
                        while read -r free own < state && echo "$free"; do sleep 0.02; done;;
                    *compute-apps*)
                        test -e after && mv after state && read -r free own < state
                        echo "11, $own"
                        if test -e fall; then mv fall state; fi;;
                    pmon*)
                        test -e next && mv next state && sleep 3
                        read -r free own < state
                        echo "# gpu pid type sm mem enc dec jpg ofa fb ccpm command"
                        echo "0 11 C 50 - - - - - $own 0 train"
                        for busy in spike game; do
                            if test -e $busy; then echo "0 22 G 90 - - - - - 0 0 $busy"; fi
                        done
                        rm -f spike;;
                    *) echo "$free, 50, 100, 50, 0, 0, 8192";;
                esac
            "##;
            fs::write(dir.join("text"), script).unwrap();
            // A child of another test could still hold a file open that this
            // process wrote, and nobody could run it then.
            let copied = Command::new("install")
                .args(["-m", "755", "text", "nvidia-smi"])
                .current_dir(&dir)
                .status();
            assert!(copied.unwrap().success());
            let monitor = Monitor {
                program: dir.join("nvidia-smi").to_str().unwrap().into(),
                workload: dir.clone(),
                ..Default::default()
            };
            let mut desk = Self(dir, monitor);
            desk.put("state", 6000, 1000);
            assert_eq!(desk.sample(), Response::default());
            // The first readings must arrive before anything happens.
            let deadline = Instant::now() + Duration::from_secs(30);
            while desk.1.watch.free(None).is_none() {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(10));
            }
            desk
        }
        fn put(&self, name: &str, free: u32, own: u32) {
            fs::write(self.0.join("new"), format!("{free} {own}\n")).unwrap();
            fs::rename(self.0.join("new"), self.0.join(name)).unwrap();
        }
        fn sample(&mut self) -> Response {
            let limits = |_| Limits {
                reserve: Some(1024.),
                sm: Some(30.),
                ..Default::default()
            };
            self.1.decide("background", limits).response
        }
    }
    impl Drop for Desk {
        fn drop(&mut self) {
            let program = self.1.program.clone();
            self.1.watch.follow(&program, false);
            let deadline = Instant::now() + Duration::from_secs(30);
            let reader = |desk: &Self| desk.1.watch.reader.as_ref().unwrap().1.is_finished();
            while !reader(self) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    const SHORT: Response = Response(Level::Park, "vram-reserve");

    #[test]
    fn vram_that_others_take_parks_a_job_between_samples() {
        let mut desk = Desk::new("vram-taken");
        desk.put("state", 500, 1000);
        desk.1.wait(Duration::from_secs(60));
        assert_eq!(desk.1.loss, Some(500.));
        assert_eq!(desk.sample(), SHORT);
        // Once is enough.
        assert_eq!((desk.1.loss, desk.1.alarm), (None, None));
        // What the job leaves is no room for others, nor for the job.
        desk.put("state", 1500, 0);
        assert_eq!(desk.sample(), SHORT);
        assert_eq!(total(&desk.1.parked), 1000.);
        desk.put("state", 2024, 0);
        assert_eq!(desk.sample(), Response::default());
    }
    #[test]
    fn vram_that_others_take_parks_a_job_during_a_sample() {
        let mut desk = Desk::new("vram-sampled");
        // The sample itself still found enough.
        desk.put("next", 500, 1000);
        assert_eq!(desk.sample(), SHORT);
        assert_eq!(total(&desk.1.parked), 1000.);
    }
    #[test]
    fn vram_that_the_job_takes_waits_for_the_next_sample() {
        let mut desk = Desk::new("vram-grown");
        let began = Instant::now();
        desk.put("state", 500, 6500);
        desk.1.wait(Duration::from_millis(500));
        assert_eq!(desk.1.loss, None);
        assert!(began.elapsed() >= Duration::from_millis(500));
        assert_eq!(desk.sample(), SHORT);
        // A peak can pass before the driver says what the job holds.
        desk.put("state", 6000, 1000);
        desk.1.parked.clear();
        assert_eq!(desk.sample(), Response::default());
        desk.put("after", 6000, 1000);
        desk.put("state", 500, 6500);
        desk.1.wait(Duration::from_millis(500));
        assert_eq!(desk.1.loss, None);
        // So can one that is under way as the sample begins.
        desk.put("fall", 6000, 1000);
        desk.put("state", 500, 6500);
        assert_eq!(desk.sample(), Response::default());
        assert_eq!(desk.1.held, Some(1000.));
        // It also waits if the job grows while a sample is under way.
        assert_eq!(desk.sample(), Response::default());
        desk.put("next", 500, 6500);
        assert_eq!(desk.sample(), Response::default());
        desk.1.wait(Duration::from_millis(500));
        assert_eq!(desk.1.loss, None);
    }
    #[test]
    fn a_monitor_that_starts_during_a_game_leaves_the_job_parked() {
        let mut desk = Desk::new("vram-game");
        let start = |desk: &mut Desk| {
            let (program, workload) = (desk.1.program.clone(), desk.0.clone());
            desk.1.watch.follow(&program, false);
            let watch = std::mem::take(&mut desk.1.watch);
            desk.1 = Monitor {
                program,
                workload,
                watch,
                ..Default::default()
            };
        };
        desk.put("game", 0, 0);
        start(&mut desk);
        assert_eq!(desk.sample(), Response(Level::Park, "external-gpu"));
        // A single spike just then still parks nothing.
        fs::remove_file(desk.0.join("game")).unwrap();
        desk.put("spike", 0, 0);
        start(&mut desk);
        assert_eq!(desk.sample(), Response::default());
        assert_eq!(desk.1.recent.len(), 2);
    }
    #[test]
    fn a_job_that_returns_to_the_device_is_not_parked_for_what_it_takes() {
        let mut desk = Desk::new("vram-returned");
        desk.put("state", 500, 4000);
        assert_eq!(desk.sample(), SHORT);
        desk.put("state", 5500, 0);
        assert_eq!(desk.sample(), Response::default());
        // Someone else takes a little at the same time.
        desk.put("state", 1400, 4000);
        desk.1.wait(Duration::from_millis(500));
        assert_eq!(desk.1.loss, None);
        assert_eq!(desk.sample(), Response::default());
    }
    #[test]
    fn nothing_parks_early_if_nobody_can_tell_who_took_the_vram() {
        let m = Monitor {
            device: Device::parse("6000"),
            held: Some(1000.),
            ..Default::default()
        };
        assert!(m.taken(500., Some(1000.), 1024.));
        assert!(m.taken(500., Some(1500.), 1024.));
        assert!(!m.taken(500., Some(6480.), 1024.));
        // Without what the job took, enough would be left.
        assert!(!m.taken(500., Some(3000.), 1024.));
        assert!(!m.taken(500., None, 1024.));
        assert_eq!(held_in("7, 50\n11, 100\n12, 20\n", "11\n12\n"), Some(120.));
        assert_eq!(held_in("7, 50\n11, 100\n12, [N/A]\n", "11\n12\n"), None);
        assert_eq!(held_in("7, 50\n", "11\n12\n"), None);
    }
}
