//! The parameters of `compute sweep`. The scheduler turns one submission into
//! a job for each combination of their values, as it expands an array, so
//! workers see only ordinary commands.
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The most jobs of one submission.
pub const JOBS: u32 = 10_000;

#[derive(Debug, PartialEq)]
struct Param {
    name: String,
    values: Vec<String>,
}

/// Every combination of some parameters' values.
#[derive(Debug, PartialEq)]
pub struct Sweep {
    params: Vec<Param>,
    pub count: u32,
}

/// The first and last number of a range such as 1-100, and the width of the
/// first, since the numbers of 01-10 all have two digits.
fn range(text: &str) -> Result<Option<(u64, u64, usize)>> {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let Some((first, last)) = text
        .split_once('-')
        .filter(|(first, last)| digits(first) && digits(last))
    else {
        return Ok(None);
    };
    let (low, high) = (first.parse()?, last.parse()?);
    if high < low {
        return Err(format!("the range {text} must ascend").into());
    }
    Ok(Some((low, high, first.len())))
}

impl Param {
    /// NAME=VALUES, where VALUES are separated by commas and can be ranges of
    /// whole numbers.
    fn parse(spec: &str) -> Result<Self> {
        let (name, list) = (spec.split_once('='))
            .ok_or_else(|| format!("expected --param NAME=VALUES, not {spec:?}"))?;
        crate::validate_name(name)?;
        if name.starts_with('-') {
            return Err("a parameter's name cannot start with a hyphen".into());
        }
        let mut values = Vec::new();
        for item in list.split(',') {
            if item.is_empty() {
                return Err(format!("{name} has an empty value").into());
            }
            match range(item)? {
                Some((low, high, _)) if high - low >= u64::from(JOBS) => return Err(too_many()),
                Some((low, high, width)) => {
                    values.extend((low..=high).map(|n| format!("{n:0width$}")));
                }
                None => values.push(item.to_owned()),
            }
            if values.len() > JOBS as usize {
                return Err(too_many());
            }
        }
        let mut seen = std::collections::HashSet::new();
        if let Some(twice) = values.iter().find(|value| !seen.insert(*value)) {
            return Err(format!("{name} has the value {twice} twice").into());
        }
        Ok(Self {
            name: name.to_owned(),
            values,
        })
    }

    /// Where a command names this parameter.
    fn mark(&self) -> String {
        format!("{{{}}}", self.name)
    }
}

fn too_many() -> Box<dyn std::error::Error> {
    format!("a sweep can have at most {JOBS} jobs").into()
}

impl Sweep {
    /// The sweep that SPECS, each as in `--param SPEC`, ask for, or None
    /// without any.
    pub fn parse(specs: &[String]) -> Result<Option<Self>> {
        let mut params: Vec<Param> = Vec::new();
        let mut count: u32 = 1;
        for spec in specs {
            let param = Param::parse(spec)?;
            if params.iter().any(|other| other.name == param.name) {
                return Err(
                    format!("{} is given twice, so list all values once", param.name).into(),
                );
            }
            count = (count.checked_mul(param.values.len() as u32))
                .filter(|count| *count <= JOBS)
                .ok_or_else(too_many)?;
            params.push(param);
        }
        Ok((!params.is_empty()).then_some(Self { params, count }))
    }

    /// Each parameter's value in job INDEX. The last one changes first.
    fn values(&self, index: u32) -> Vec<&str> {
        let mut rest = index as usize;
        let mut values: Vec<_> = (self.params.iter().rev())
            .map(|param| {
                let value = &param.values[rest % param.values.len()];
                rest /= param.values.len();
                &value[..]
            })
            .collect();
        values.reverse();
        values
    }

    /// The command ARGS of job INDEX. Each {NAME} becomes that parameter's
    /// value. If there are none, the parameters follow as --NAME=VALUE.
    pub fn command(&self, args: &[OsString], index: u32) -> Result<Vec<OsString>> {
        let values = self.values(index);
        let marks: Vec<_> = self.params.iter().map(Param::mark).collect();
        let mut used = vec![false; marks.len()];
        let mut command: Vec<_> = (args.iter())
            .map(|arg| {
                let mut out = Vec::new();
                let mut rest = arg.as_bytes();
                while let Some(&byte) = rest.first() {
                    let found = (marks.iter()).position(|mark| rest.starts_with(mark.as_bytes()));
                    if let Some(i) = found {
                        used[i] = true;
                        out.extend(values[i].as_bytes());
                        rest = &rest[marks[i].len()..];
                    } else {
                        out.push(byte);
                        rest = &rest[1..];
                    }
                }
                OsString::from_vec(out)
            })
            .collect();
        if !used.contains(&true) {
            let params = self.params.iter().zip(values);
            command.extend(params.map(|(param, value)| format!("--{}={value}", param.name).into()));
        } else if let Some(i) = used.iter().position(|used| !used) {
            // Its jobs would repeat each other.
            return Err(format!("the command names other parameters but not {}", marks[i]).into());
        }
        Ok(command)
    }

    /// What tells job INDEX from the others, such as `n=1 seed=4`.
    pub fn describe(&self, index: u32) -> String {
        let params = self.params.iter().zip(self.values(index));
        let params: Vec<_> = params
            .map(|(p, value)| format!("{}={value}", p.name))
            .collect();
        params.join(" ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sweep(specs: &[&str]) -> Result<Sweep> {
        let specs: Vec<_> = specs.iter().map(|s| s.to_string()).collect();
        Sweep::parse(&specs).map(Option::unwrap)
    }

    fn command(sweep: &Sweep, args: &[&str], index: u32) -> Vec<String> {
        let args: Vec<_> = args.iter().map(OsString::from).collect();
        let command = sweep.command(&args, index).unwrap();
        let command = command.into_iter().map(|arg| arg.into_string().unwrap());
        command.collect()
    }

    #[test]
    fn a_sweep_covers_every_combination_once() {
        let sweep = sweep(&["n=1,2,3", "seed=1-100"]).unwrap();
        assert_eq!(sweep.count, 300);
        let all: Vec<_> = (0..300).map(|i| sweep.describe(i)).collect();
        assert_eq!(all[..2], ["n=1 seed=1", "n=1 seed=2"]);
        assert_eq!(all[299], "n=3 seed=100");
        assert_eq!(
            all.iter().collect::<std::collections::HashSet<_>>().len(),
            300
        );
        assert_eq!(
            command(&sweep, &["./simulation", "x"], 100),
            ["./simulation", "x", "--n=2", "--seed=1"]
        );
    }

    #[test]
    fn a_command_can_say_where_its_parameters_go() {
        let sweep = sweep(&["n=1", "method={n},b c"]).unwrap();
        let args = ["env", "N={n}", "./{method}-{n}{n}", "{}", "{other}", "{n"];
        // A value is never taken for a parameter.
        assert_eq!(
            command(&sweep, &args, 0),
            ["env", "N=1", "./{n}-11", "{}", "{other}", "{n"]
        );
        assert_eq!(command(&sweep, &args, 1)[2], "./b c-11");
        let error = sweep.command(&["./run".into(), "{n}".into()], 0);
        assert!(error.unwrap_err().to_string().contains("not {method}"));
    }

    #[test]
    fn only_ascending_whole_numbers_make_a_range() {
        let values = |spec: &str| Param::parse(spec).unwrap().values;
        assert_eq!(values("n=08-11,3"), ["08", "09", "10", "11", "3"]);
        assert_eq!(values("n=9-10"), ["9", "10"]);
        assert_eq!(values("rate=1e-3,-1,0.5,a-b"), ["1e-3", "-1", "0.5", "a-b"]);
        assert_eq!(values("day=2026-01-02,x=y"), ["2026-01-02", "x=y"]);
        assert_eq!(values("n=1-10000").len(), 10_000);
        for bad in [
            "n",
            "=1",
            "n=",
            "n=1,",
            "n=3-2",
            "-n=1",
            "a b=1",
            "n=1,1",
            "n=1-3,2",
            "n=0-10000",
            "n=0-18446744073709551615",
            "n=1-99999999999999999999",
            "n=1-6000,10000-16000",
        ] {
            assert!(Param::parse(bad).is_err(), "{bad}");
        }
        assert!(sweep(&["n=1-100", "m=1-100"]).is_ok());
        assert!(sweep(&["n=1-100", "m=1-101"]).is_err());
        assert!(sweep(&["n=1", "n=2"]).is_err());
    }
}
