//! Probe the destination, not the process's current directory. Available blocks
//! already exclude filesystem reservations inaccessible to the queue user.
use std::{io, os::unix::process::CommandExt, path::Path, process::Command};

fn headroom(stats: &str, policy: &str) -> io::Result<u64> {
    let mut fields = stats.split_whitespace().map(str::parse::<u64>);
    let mut next = || {
        fields
            .next()
            .and_then(Result::ok)
            .ok_or_else(|| io::Error::other("invalid filesystem statistics"))
    };
    let unit = next()?;
    let total = unit.saturating_mul(next()?);
    let free = unit.saturating_mul(next()?);
    let reserve = match policy {
        "auto" => (total / 20).clamp(64 << 20, 8 << 30),
        s => s
            .parse::<u64>()
            .map_err(io::Error::other)?
            .saturating_mul(1 << 20),
    };
    Ok(free.saturating_sub(reserve))
}

pub fn available(path: &Path) -> io::Result<u64> {
    let mut cmd = Command::new("stat");
    // SAFETY: only syscalls before exec, including on CRIU workers.
    unsafe {
        cmd.pre_exec(crate::caps::drop_all);
    }
    let result = cmd
        .args(["-f", "-c", "%S %b %a", "--"])
        .arg(path)
        .output()?;
    if !result.status.success() {
        return Err(io::Error::other(format!(
            "cannot measure {}",
            path.display()
        )));
    }
    headroom(
        &String::from_utf8_lossy(&result.stdout),
        crate::resources::policy("diskReserve")
            .as_deref()
            .unwrap_or("0"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn budget_is_in_bytes_and_saturates() {
        assert_eq!(
            headroom("4096 1000000 500000", "auto").unwrap(),
            450000 * 4096
        );
        assert_eq!(headroom("4096 1000 1", "auto").unwrap(), 0);
        assert_eq!(headroom("4096 1000 300", "1").unwrap(), 44 * 4096);
        assert!(headroom("0 x", "0").is_err());
        available(Path::new(".")).unwrap();
    }
}
