//! Whether a worker runs on its battery, and how much charge is left.
//!
//! The kernel lists chargers and batteries as power supplies. Those of a
//! mouse or a headset say that their scope is a device, and never count. A
//! desktop has none of its own, so it always counts as on mains power.
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SUPPLIES: &str = "/sys/class/power_supply";
pub const ON_BATTERY: &str = "on-battery";
pub const LOW: &str = "battery-low";
/// In the monitor's state, the lowest charge since jobs began to wait for it.
const LOWEST: &str = "battery_low=";
/// The time between readings, which can cost laptop firmware some effort.
const EVERY: Duration = Duration::from_secs(5);
/// How many readings in a row a weaker sign of a charger than a mains adapter
/// must last to end a hold: five minutes. A charger that cannot keep up with
/// jobs would otherwise start and stop them all the time.
const STEADY: u32 = 60;
/// How many percentage points a battery must gain to count as charged, such as
/// during a sleep. Without load it can seem to recover a few.
const GAIN: f64 = 10.;

/// What the supplies say about the machine as a whole.
#[derive(Debug, PartialEq)]
enum Power {
    /// A mains adapter is plugged in, or there is no battery to run from.
    Mains,
    /// Something else seems to power the machine, such as a USB port.
    Charger,
    /// The charge in percent, unless it cannot be read.
    Battery(Option<f64>),
}

/// A battery's charge in percent, and how much it holds in microwatt-hours
/// and in microampere-hours. Most report one of the two.
#[derive(Default)]
struct Battery {
    percent: Option<f64>,
    energy: Option<f64>,
    charge: Option<f64>,
}

fn power(supplies: &Path) -> Power {
    let Ok(entries) = fs::read_dir(supplies) else {
        return Power::Mains;
    };
    let (mut plugged, mut unplugged, mut charger) = (false, false, false);
    let mut discharging = false;
    let mut batteries = Vec::new();
    for supply in entries.flatten().map(|entry| entry.path()) {
        let read = |name: &str| {
            let text = fs::read_to_string(supply.join(name)).ok()?;
            Some(text.trim().to_owned())
        };
        if read("scope").as_deref() == Some("Device") {
            continue;
        }
        let online = || read("online").is_some_and(|value| value != "0");
        match read("type").as_deref() {
            Some("Mains") => match read("online").as_deref() {
                Some("0") => unplugged = true,
                Some(_) => plugged = true,
                None => {}
            },
            Some(kind) if kind.starts_with("USB") || kind == "Wireless" => charger |= online(),
            Some("Battery") if read("present").as_deref() != Some("0") => {
                let status = read("status");
                discharging |= status.as_deref() == Some("Discharging");
                // Firmware can report only one of several chargers.
                charger |= status.as_deref() == Some("Charging");
                let number = |name| read(name)?.parse::<f64>().ok();
                let full = |name| number(name).filter(|&full| full > 0.);
                let (energy, charge) = (full("energy_full"), full("charge_full"));
                let share = |now, full: Option<f64>| Some(number(now)? / full? * 100.);
                batteries.push(Battery {
                    percent: number("capacity")
                        .or_else(|| share("energy_now", energy))
                        .or_else(|| share("charge_now", charge)),
                    energy,
                    charge,
                });
            }
            _ => {}
        }
    }
    // A USB port can be online because it charges a phone, and a charger can
    // be too weak, so a battery that drains outweighs one. Batteries need not
    // say that they drain, as just after the plug is pulled.
    if plugged || (batteries.is_empty() && !unplugged) {
        Power::Mains
    } else if batteries.is_empty() {
        // A battery can vanish for a moment, as around a resume.
        Power::Charger
    } else if discharging || (unplugged && !charger) {
        Power::Battery(charge(&batteries))
    } else {
        Power::Charger
    }
}

/// The charge of all BATTERIES together in percent. They count by their size
/// if they all report it alike.
fn charge(batteries: &[Battery]) -> Option<f64> {
    let sizes = |size: fn(&Battery) -> Option<f64>| -> Option<Vec<f64>> {
        batteries.iter().map(size).collect()
    };
    let sizes = sizes(|battery| battery.energy)
        .or_else(|| sizes(|battery| battery.charge))
        .unwrap_or_else(|| vec![1.; batteries.len()]);
    let mut held = 0.;
    for (battery, size) in batteries.iter().zip(&sizes) {
        held += battery.percent? * size;
    }
    Some(held / sizes.iter().sum::<f64>())
}

/// Watches the battery for a worker that needs at least some charge, or
/// mains power.
pub struct Monitor {
    supplies: PathBuf,
    /// The charge in percent that jobs need on battery power, if any.
    least: Option<f64>,
    /// How many readings in a row found only a charger.
    steady: u32,
    /// The lowest charge since it fell short, until the machine is on mains
    /// power again.
    low: Option<f64>,
    /// The charge that the last reading on battery power found.
    charge: Option<f64>,
    last: Option<(Instant, Reading)>,
}

/// A reading: why jobs must pause, if they must, and what to report.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reading {
    pub hold: Option<&'static str>,
    pub summary: String,
}

impl Monitor {
    /// Go on from the monitor's last STATE, or a restart would forget that the
    /// battery was low. That does not matter to a lower limit than before.
    pub fn new(least: Option<f64>, state: &str) -> Self {
        let low = state
            .split_whitespace()
            .find_map(|field| field.strip_prefix(LOWEST)?.parse().ok());
        let supplies = std::env::var_os("COMPUTE_POWER_SUPPLY")
            .map_or_else(|| PathBuf::from(SUPPLIES), PathBuf::from);
        Self {
            supplies,
            least,
            steady: 0,
            low: low.filter(|low| least.is_some_and(|least| least >= 100. || *low < least)),
            charge: None,
            last: None,
        }
    }

    pub fn poll(&mut self) -> Reading {
        let Some(least) = self.least else {
            return Reading::default();
        };
        if let Some((at, reading)) = &self.last
            && at.elapsed() < EVERY
        {
            return reading.clone();
        }
        let reading = self.judge(least, power(&self.supplies));
        self.last = Some((Instant::now(), reading.clone()));
        reading
    }

    fn judge(&mut self, least: f64, power: Power) -> Reading {
        let enough = |charge: f64| least < 100. && charge >= least;
        let mut short = false;
        self.steady = if power == Power::Charger {
            self.steady + 1
        } else {
            0
        };
        match power {
            Power::Mains => self.low = None,
            Power::Charger if self.steady >= STEADY => self.low = None,
            Power::Charger => {}
            Power::Battery(None) => short = true,
            Power::Battery(Some(charge)) => {
                short = !enough(charge);
                // Without load, a battery can seem to recover. Jobs that went
                // on for that would only drain it further, so wait for mains
                // power, or for more charge than that explains. A firmware's
                // wrong reading, as after a resume, is mostly far too low. It
                // holds jobs only while it lasts, and a single one does not
                // make the next look charged.
                let before = self.charge.replace(charge).unwrap_or(charge);
                self.low = match self.low {
                    Some(low) if enough(charge) && charge >= (low + GAIN).min(100.) => None,
                    Some(low) => Some(low.min(charge.max(before))),
                    None => short.then_some(charge),
                };
            }
        }
        let hold =
            (short || self.low.is_some()).then_some(if least >= 100. { ON_BATTERY } else { LOW });
        let mut summary = match power {
            Power::Mains => " power=mains".into(),
            Power::Charger => " power=charger".into(),
            Power::Battery(charge) => format!(
                " power=battery battery_pct={}",
                crate::pressure::metric(charge)
            ),
        };
        // Hours or a mode can hide the reason, so the charge goes on its own.
        if let Some(low) = self.low {
            summary.push_str(&format!(" {LOWEST}{low}"));
        }
        Reading { hold, summary }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The power that supplies with these attributes amount to.
    fn read(name: &str, supplies: &[(&str, &str)]) -> Power {
        let root = std::env::temp_dir().join(format!("compute-{name}-{}", std::process::id()));
        for (supply, attributes) in supplies {
            let dir = root.join(supply);
            fs::create_dir_all(&dir).unwrap();
            for attribute in attributes.split_whitespace() {
                let (key, value) = attribute.split_once('=').unwrap();
                fs::write(dir.join(key), value.replace('_', " ") + "\n").unwrap();
            }
        }
        let power = power(&root);
        let _ = fs::remove_dir_all(&root);
        power
    }

    const PLUGGED: (&str, &str) = ("AC", "type=Mains online=1");
    const UNPLUGGED: (&str, &str) = ("AC", "type=Mains online=0");

    #[test]
    fn machines_without_a_battery_of_their_own_are_on_mains_power() {
        assert_eq!(read("none", &[]), Power::Mains);
        let mouse = "type=Battery scope=Device status=Discharging capacity=5";
        assert_eq!(read("mouse", &[("hid", mouse)]), Power::Mains);
        // One that is not plugged in needs something else to run from, which
        // may be a battery that is gone only for a moment.
        assert_eq!(read("mouse", &[("hid", mouse), UNPLUGGED]), Power::Charger);
        let empty = ("BAT0", "type=Battery present=0 status=Unknown");
        assert_eq!(read("empty", &[empty, UNPLUGGED]), Power::Charger);
        assert_eq!(read("empty", &[empty, PLUGGED]), Power::Mains);
    }

    #[test]
    fn a_laptop_is_on_battery_once_unplugged() {
        let battery = |status: &str| format!("type=Battery status={status} capacity=80");
        for (name, supply, status, expected) in [
            ("charging", PLUGGED, "Charging", Power::Mains),
            // A charge limit can let a battery drain a little while plugged in.
            ("limited", PLUGGED, "Discharging", Power::Mains),
            ("held", PLUGGED, "Not_charging", Power::Mains),
            // Some firmware reports only the charger with a round plug.
            ("usb-c", UNPLUGGED, "Charging", Power::Charger),
            (
                "draining",
                UNPLUGGED,
                "Discharging",
                Power::Battery(Some(80.)),
            ),
            // The battery's own status can lag behind or say nothing.
            ("lagging", UNPLUGGED, "Full", Power::Battery(Some(80.))),
            ("unknown", UNPLUGGED, "Unknown", Power::Battery(Some(80.))),
        ] {
            let battery = battery(status);
            assert_eq!(
                read(name, &[supply, ("BAT0", &battery)]),
                expected,
                "{name}"
            );
        }
        // Without a charger to ask, only the battery can tell.
        let alone = |name, status| read(name, &[("BAT0", &battery(status))]);
        assert_eq!(alone("alone", "Unknown"), Power::Charger);
        assert_eq!(alone("alone", "Discharging"), Power::Battery(Some(80.)));
    }

    #[test]
    fn a_usb_port_counts_as_a_charger_unless_the_battery_drains() {
        let usb = ("ucsi", "type=USB online=1");
        let battery = |status: &str| format!("type=Battery status={status} capacity=80");
        let (full, drains) = (battery("Not_charging"), battery("Discharging"));
        assert_eq!(
            read("usb", &[UNPLUGGED, usb, ("BAT0", &full)]),
            Power::Charger
        );
        assert_eq!(
            read("usb", &[UNPLUGGED, usb, ("BAT0", &drains)]),
            Power::Battery(Some(80.))
        );
    }

    #[test]
    fn several_batteries_count_by_their_size() {
        let both = |name, first: &str, second: &str| {
            let battery = |rest: &str| format!("type=Battery status=Discharging {rest}");
            let (first, second) = (battery(first), battery(second));
            read(name, &[("BAT0", &first), ("BAT1", &second)])
        };
        assert_eq!(
            both(
                "sizes",
                "capacity=0 energy_full=20000000",
                "capacity=100 energy_full=60000000"
            ),
            Power::Battery(Some(75.))
        );
        assert_eq!(
            both("alike", "capacity=20", "capacity=100 energy_full=60000000"),
            Power::Battery(Some(60.))
        );
        assert_eq!(
            both(
                "charges",
                "charge_now=1000 charge_full=4000",
                "charge_now=3000 charge_full=4000"
            ),
            Power::Battery(Some(50.))
        );
        // Watt-hours and ampere-hours do not compare.
        assert_eq!(
            both(
                "units",
                "capacity=10 energy_full=50000000",
                "capacity=90 charge_full=5000000"
            ),
            Power::Battery(Some(50.))
        );
        assert_eq!(
            both("unreadable", "capacity=20", "energy_full=60000000"),
            Power::Battery(None)
        );
    }

    /// What a monitor that needs LEAST holds jobs for, reading by reading.
    fn holds(least: f64) -> impl FnMut(Power) -> Option<&'static str> {
        let mut monitor = Monitor::new(Some(least), "");
        move |power| monitor.judge(least, power).hold
    }

    fn at(charge: f64) -> Power {
        Power::Battery(Some(charge))
    }

    #[test]
    fn a_low_battery_holds_jobs_until_mains_power_is_back() {
        let mut hold = holds(40.);
        assert_eq!(hold(Power::Mains), None);
        assert_eq!(hold(at(40.)), None);
        // A reading that fails for a moment holds jobs only that long.
        assert_eq!(hold(Power::Battery(None)), Some(LOW));
        assert_eq!(hold(at(41.)), None);
        // So does a wrong one.
        assert_eq!(hold(at(0.)), Some(LOW));
        assert_eq!(hold(at(41.)), None);
        // Once jobs pause, the battery recovers a little.
        assert_eq!(hold(at(39.)), Some(LOW));
        assert_eq!(hold(at(41.)), Some(LOW));
        assert_eq!(hold(at(45.)), Some(LOW));
        assert_eq!(hold(Power::Battery(None)), Some(LOW));
        // A wrong reading meanwhile does not make the next look charged.
        assert_eq!(hold(at(0.)), Some(LOW));
        assert_eq!(hold(at(45.)), Some(LOW));
        assert_eq!(hold(Power::Mains), None);
        assert_eq!(hold(at(45.)), None);
    }

    #[test]
    fn a_restarted_monitor_remembers_a_low_battery() {
        let restart = |state: &str| {
            let mut monitor = Monitor::new(Some(40.), state);
            move |power| monitor.judge(40., power).hold
        };
        // The hours are the reason there, since they come first.
        let state =
            "action=hold reason=outside-hours power=battery battery_pct=42.0 battery_low=39.0";
        let mut hold = restart(state);
        assert_eq!(hold(at(42.)), Some(LOW));
        assert_eq!(hold(at(45.)), Some(LOW));
        assert_eq!(hold(at(50.)), None);
        let mut hold = restart(state);
        assert_eq!(hold(Power::Charger), Some(LOW));
        assert_eq!(hold(Power::Mains), None);
        assert_eq!(hold(at(42.)), None);
        // It was low only for a higher limit, was not low, or nobody knows.
        let higher = state.replace("low=39.0", "low=41.0");
        let clear = "action=run reason=clear power=battery battery_pct=42.0";
        for state in [&higher, clear, ""] {
            assert_eq!(restart(state)(at(42.)), None);
        }
        // What one monitor writes, the next reads.
        let mut monitor = Monitor::new(Some(40.), "");
        monitor.judge(40., at(39.));
        let state = monitor.judge(40., at(42.)).summary;
        assert_eq!(restart(&state)(at(42.)), Some(LOW));
    }

    #[test]
    fn a_battery_that_was_charged_during_a_sleep_is_low_no_more() {
        let mut hold = holds(40.);
        for charge in [39., 20.] {
            assert_eq!(hold(at(charge)), Some(LOW));
        }
        // More than before, but still too little.
        assert_eq!(hold(at(35.)), Some(LOW));
        assert_eq!(hold(at(100.)), None);
        assert_eq!(hold(at(45.)), None);
        assert_eq!(hold(at(35.)), Some(LOW));
        assert_eq!(hold(at(44.)), Some(LOW));
        assert_eq!(hold(at(45.)), None);
        // One that is full was charged, however little it had to gain.
        let mut hold = holds(95.);
        assert_eq!(hold(at(94.)), Some(LOW));
        assert_eq!(hold(at(99.)), Some(LOW));
        assert_eq!(hold(at(100.)), None);
    }

    #[test]
    fn a_charger_that_cannot_keep_up_does_not_start_jobs_again_and_again() {
        for (least, reason) in [(40., LOW), (100., ON_BATTERY)] {
            let mut hold = holds(least);
            assert_eq!(hold(Power::Charger), None);
            // The battery charges again as soon as jobs pause.
            assert_eq!(hold(at(39.)), Some(reason));
            for _ in 1..STEADY {
                assert_eq!(hold(Power::Charger), Some(reason));
            }
            // Draining once more starts the wait again.
            assert_eq!(hold(at(39.)), Some(reason));
            for _ in 1..STEADY {
                assert_eq!(hold(Power::Charger), Some(reason));
            }
            assert_eq!(hold(Power::Charger), None);
        }
    }

    #[test]
    fn a_hundred_percent_asks_for_mains_power() {
        let mut monitor = Monitor::new(Some(100.), "");
        let full = monitor.judge(100., at(100.));
        assert_eq!(full.hold, Some(ON_BATTERY));
        assert_eq!(
            full.summary,
            " power=battery battery_pct=100.0 battery_low=100"
        );
        monitor.judge(100., at(80.));
        assert_eq!(monitor.judge(100., at(100.)).hold, Some(ON_BATTERY));
        assert_eq!(monitor.judge(100., Power::Mains).hold, None);
        // Without the setting, nothing is read or reported.
        assert_eq!(
            Monitor::new(None, "battery_low=39.0").poll(),
            Reading::default()
        );
    }
}
