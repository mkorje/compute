//! Record where each checkpoint was written, so that a restore on a changed
//! host can say what changed. A restore that then fails is easier to
//! explain, and a CPU that lacks a feature the job used would otherwise
//! crash it much later, without a reason.
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read};
use std::path::Path;

/// Describes the host that wrote the checkpoint in its directory.
pub const RECORD: &str = "host";

// What a restore depends on, one `key value` line each.
fn describe() -> String {
    let mut out = String::new();
    if let Ok(kernel) = fs::read_to_string("/proc/sys/kernel/osrelease") {
        out.push_str(&format!("kernel {}\n", kernel.trim()));
    }
    // Its store path names the build, with the DMTCP and CRIU it runs.
    if let Ok(exe) = std::env::current_exe() {
        out.push_str(&format!("compute {}\n", exe.display()));
    }
    if let Ok(driver) = fs::read_to_string("/sys/module/nvidia/version") {
        out.push_str(&format!("nvidia {}\n", driver.trim()));
    }
    let cpuinfo = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let flags = cpuinfo.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        matches!(key.trim(), "flags" | "Features").then(|| value.trim().to_owned())
    });
    if let Some(flags) = flags {
        out.push_str(&format!("cpu {flags}\n"));
    }
    out
}

/// Record this host in the checkpoint directory DIR.
pub fn record(dir: &Path) -> io::Result<()> {
    crate::queue::publish(dir, RECORD, describe().as_bytes())
}

fn field<'a>(record: &'a str, key: &str) -> Option<&'a str> {
    record.lines().find_map(|line| {
        let (name, value) = line.split_once(' ')?;
        (name == key).then_some(value)
    })
}

/// How the host described by NOW differs from THEN, where a checkpoint was
/// written, in sentences for the job's log.
fn differences(then: &str, now: &str) -> Vec<String> {
    let mut found = Vec::new();
    for (key, name) in [
        ("kernel", "kernel"),
        ("nvidia", "NVIDIA driver"),
        ("compute", "compute build"),
    ] {
        match (field(then, key), field(now, key)) {
            (Some(was), Some(is)) if was != is => found.push(format!(
                "the checkpoint was written under {name} {was}, and this host has {is}"
            )),
            (Some(was), None) => found.push(format!(
                "the checkpoint was written under {name} {was}, which this host lacks"
            )),
            _ => {}
        }
    }
    let flags = |record| -> BTreeSet<&str> {
        field(record, "cpu")
            .unwrap_or_default()
            .split_whitespace()
            .collect()
    };
    let (had, has) = (flags(then), flags(now));
    let missing: Vec<_> = had.difference(&has).copied().collect();
    if !has.is_empty() && !missing.is_empty() {
        found.push(format!(
            "this CPU lacks features of the one that wrote the checkpoint, \
             so the job may crash if it uses them: {}",
            missing.join(" ")
        ));
    }
    found
}

/// Explain in the job's log how this host differs from the one that wrote
/// the checkpoint in DIR. Checkpoints from before records pass silently.
pub fn compare(dir: &Path) {
    let mut record = String::new();
    // The job can write its checkpoint directories, so bound what this reads.
    let read = crate::queue::open_job_file(&dir.join(RECORD), fs::OpenOptions::new().read(true))
        .and_then(|file| file.take(1 << 16).read_to_string(&mut record));
    match read {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return,
        Err(err) => {
            eprintln!("compute: cannot read where the checkpoint was written: {err}");
            return;
        }
    }
    for difference in differences(&record, &describe()) {
        eprintln!("compute: {difference}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restore_names_what_changed_since_its_checkpoint() {
        let then =
            "kernel 6.1\ncompute /nix/store/a/bin/compute\nnvidia 550.1\ncpu fpu sse2 avx2\n";
        assert!(differences(then, then).is_empty());
        let now = "kernel 6.2\ncompute /nix/store/a/bin/compute\ncpu fpu sse2\n";
        assert_eq!(
            differences(then, now),
            [
                "the checkpoint was written under kernel 6.1, and this host has 6.2",
                "the checkpoint was written under NVIDIA driver 550.1, which this host lacks",
                "this CPU lacks features of the one that wrote the checkpoint, \
                 so the job may crash if it uses them: avx2",
            ]
        );
        // A record that omits something says nothing about it.
        assert!(differences("kernel 6.2\n", now).is_empty());
        let here = describe();
        assert!(field(&here, "kernel").is_some() && field(&here, "compute").is_some());
        assert!(differences(&here, &here).is_empty());
    }
}
