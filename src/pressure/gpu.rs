//! NVIDIA telemetry for the queue's exclusive GPU slot. Device-wide load
//! includes our own work, so use pmon attribution to detect foreground demand.
use super::{Level, Response, limit, metric};
use std::collections::VecDeque;
use std::fs;
use std::process::Command;

/// External activity is averaged over this many samples.
const WINDOW: usize = 5;
/// How many of them must reach the threshold too, so that a brief spike, as
/// from a desktop compositor, parks no job whatever the rest of the desktop
/// does.
const SUSTAINED: usize = 2;

#[derive(Clone, Default)]
struct Processes {
    external: usize,
    sm: f64,
    video: f64,
    own_mib: f64,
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
        id.parse::<u32>().ok()?;
        let value = |n: usize| {
            fields
                .get(n)
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(0.)
        };
        if ours.split_whitespace().any(|v| v == id) {
            p.own_mib += value(fb);
        } else {
            p.external += 1;
            p.sm += value(sm);
            p.video += value(enc) + value(dec);
        }
    }
    Some(p)
}

fn smi(args: &[&str]) -> Option<String> {
    let output = Command::new("timeout")
        .args(["-k", "1", "4", "/run/current-system/sw/bin/nvidia-smi"])
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

/// What a sample says about the device as a whole.
struct Device {
    free: Option<f64>,
    load: Option<f64>,
    power: Option<f64>,
    temp: Option<f64>,
    enc: Option<f64>,
    dec: Option<f64>,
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
    /// job. Without samples, assume the worst.
    fn judge(samples: impl ExactSizeIterator<Item = f64> + Clone, threshold: Option<f64>) -> Self {
        let Some(threshold) = threshold else {
            return Demand::Baseline;
        };
        let count = samples.len();
        let Some(newest) = samples.clone().last() else {
            return Demand::Sustained;
        };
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

#[derive(Default)]
pub(super) struct Monitor {
    // Once a job is parked its memory looks free. Retain the pre-park
    // footprint until resume or the end of the service workload.
    parked_mib: f64,
    // Recent external SM and video engine percentages.
    recent: VecDeque<(f64, f64)>,
}

#[derive(Default)]
pub(super) struct Reading {
    pub summary: String,
    pub response: Response,
    /// How other programs use the device, if anyone can tell.
    demand: Option<Demand>,
}

impl Monitor {
    pub fn poll(&mut self, mode: &str) -> Reading {
        if std::env::var_os("COMPUTE_GPU_MONITOR").is_none() {
            return Reading::default();
        }
        let first = self.recent.is_empty();
        let reading = self.sample(mode);
        // A monitor that has just started cannot tell a spike from a game
        // yet. The one before it may have parked a job for that game, which
        // must not return meanwhile.
        if first && reading.demand == Some(Demand::Spike) {
            return self.sample(mode);
        }
        reading
    }

    fn sample(&mut self, mode: &str) -> Reading {
        const QUERY: &str = concat!(
            "--query-gpu=memory.free,utilization.gpu,power.draw,",
            "temperature.gpu,utilization.encoder,utilization.decoder,memory.total"
        );
        let values = smi(&["--id=0", QUERY, "--format=csv,noheader,nounits"]).unwrap_or_default();
        let total = values
            .trim()
            .split(',')
            .nth(6)
            .and_then(|mib| mib.trim().parse::<u64>().ok())
            .map(|mib| mib << 20);
        let tasks = smi(&["pmon", "-i", "0", "-c", "1", "-s", "um"]).unwrap_or_default();
        let ours = fs::read_to_string(format!(
            "{}/compute-gpu.service/workload/cgroup.procs",
            crate::resources::SLICE
        ))
        .unwrap_or_default();
        self.evaluate(
            &values,
            processes(&tasks, &ours),
            !ours.is_empty(),
            mode,
            Limits::config(crate::resources::vram_reserve(total)),
        )
    }

    fn evaluate(
        &mut self,
        csv: &str,
        processes: Option<Processes>,
        running: bool,
        mode: &str,
        limits: Limits,
    ) -> Reading {
        let Device {
            free,
            load,
            power,
            temp,
            enc,
            dec,
        } = Device::parse(csv);
        if let Some(p) = &processes {
            if self.recent.len() == WINDOW {
                self.recent.pop_front();
            }
            // Each process's sample can cover a different moment, so
            // their sum can exceed what the whole device did. The
            // desktop then looked busy while the GPU was nearly idle.
            let sm = load.map_or(p.sm, |load| p.sm.min(load));
            let video = match (enc, dec) {
                (Some(enc), Some(dec)) => p.video.min(enc + dec),
                _ => p.video,
            };
            self.recent.push_back((sm, video));
        }
        let p = processes.as_ref();
        let judge = |pick: fn(&(f64, f64)) -> f64, threshold| match p {
            Some(_) => Demand::judge(self.recent.iter().map(pick), threshold),
            None => Demand::judge([].into_iter(), threshold),
        };
        let sm = judge(|n| n.0, limits.sm);
        let video = judge(|n| n.1, limits.video);
        let demand = p.map(|_| if sm > video { sm } else { video });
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
            demand.map_or("unknown", Demand::name),
        );
        if !running {
            self.parked_mib = 0.;
        }
        let own = p.map_or(0., |v| v.own_mib);
        let required = (self.parked_mib - own).max(0.);
        let high = |value: Option<f64>, threshold: Option<f64>| {
            threshold.is_some_and(|max| value.is_none_or(|n| n >= max))
        };
        let response = if high(temp, limits.temp) {
            Response(Level::Hold, "gpu-temperature")
        } else if high(power, limits.power) {
            Response(Level::Park, "gpu-power")
        } else if limits
            .reserve
            .is_some_and(|min| free.is_none_or(|n| n < min + required))
        {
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
        if response.0 == Level::Park {
            self.parked_mib = self.parked_mib.max(own);
        } else if own > 0. {
            self.parked_mib = 0.;
        }
        if p.is_none() {
            summary.push_str(" pmon=unavailable");
        }
        Reading {
            summary,
            response,
            demand,
        }
    }
}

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
            monitor
                .evaluate(
                    csv,
                    None,
                    true,
                    "unlimited",
                    Limits {
                        temp: Some(80.),
                        power: Some(175.),
                        sm: Some(30.),
                        ..Default::default()
                    },
                )
                .response
        };
        assert_eq!(sample("4000,99,150,65,0,0").0, Level::Run);
        assert_eq!(
            sample("4000,99,180,65,0,0"),
            Response(Level::Park, "gpu-power")
        );
        assert_eq!(
            sample("4000,99,180,85,0,0"),
            Response(Level::Hold, "gpu-temperature")
        );
        assert_eq!(sample("").0, Level::Hold);
    }
    #[test]
    fn attribution() {
        let table = "# gpu pid type sm mem enc dec jpg ofa fb ccpm command\n# Idx ...\n0 11 C 99 70 75 85 - - 4096 0 own\n0 22 G 8 - 0 12 - - 123 0 video";
        let p = processes(table, "11\n").unwrap();
        assert_eq!((p.external, p.sm, p.video, p.own_mib), (1, 8., 12., 4096.));
        let limits = || Limits {
            sm: Some(25.),
            video: Some(10.),
            ..Default::default()
        };
        let csv = "100,100,90.7,51.84,75,97";
        let mut monitor = Monitor::default();
        let mut sample =
            |limits| monitor.evaluate(csv, Some(p.clone()), true, "background", limits);
        let r = sample(limits());
        assert_eq!(r.response, Response::default());
        assert!(r.summary.contains("gpu_c=51.8"));
        assert!(r.summary.ends_with("external_demand=spike"));
        let r = sample(limits());
        assert_eq!(r.response, Response(Level::Park, "external-video"));
        assert!(r.summary.ends_with("external_demand=sustained"));
    }
    #[test]
    fn brief_external_spikes_do_not_park() {
        let mut monitor = Monitor::default();
        let mut sample = |sm| {
            monitor
                .evaluate(
                    "4000,100,100,60,0,0",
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
                    csv,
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
    fn parked_vram_does_not_count_as_foreground_headroom() {
        let mut m = Monitor::default();
        let mut sample = |free: &str, own_mib| {
            m.evaluate(
                free,
                Some(Processes {
                    own_mib,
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
}
