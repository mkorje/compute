//! Keep the Nix store paths a job names alive until it finishes.
//! Running processes are already roots. A checkpointed or queued job is not.
use std::collections::BTreeSet;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const STORE: &[u8] = b"/nix/store/";
const BASE32: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";

// Store path names are a 32 character hash, a hyphen and a restricted name.
fn store_path(segment: &[u8]) -> Option<PathBuf> {
    let len = segment
        .iter()
        .position(|b| !(b.is_ascii_alphanumeric() || b"+-._?=".contains(b)))
        .unwrap_or(segment.len());
    let name = &segment[..len];
    (name.len() > 33 && name[32] == b'-' && name[..32].iter().all(|b| BASE32.contains(b)))
        .then(|| Path::new(OsStr::from_bytes(STORE)).join(OsStr::from_bytes(name)))
}

fn mentioned(arg: &OsStr) -> impl Iterator<Item = PathBuf> {
    let bytes = arg.as_bytes();
    (0..bytes.len())
        .filter(move |&i| bytes[i..].starts_with(STORE))
        .filter_map(move |i| store_path(&bytes[i + STORE.len()..]))
}

// Resolve a bare command like Command does, then follow profile symlinks.
fn executable(program: &OsStr) -> Option<PathBuf> {
    let found = if program.as_bytes().contains(&b'/') {
        Some(PathBuf::from(program))
    } else {
        env::split_paths(&env::var_os("PATH")?)
            .map(|dir| dir.join(program))
            .find(|path| path.is_file())
    };
    found?.canonicalize().ok()
}

pub fn needed(args: &[OsString]) -> BTreeSet<PathBuf> {
    let mut paths: BTreeSet<_> = args.iter().flat_map(|arg| mentioned(arg)).collect();
    if let Some(path) = args.first().and_then(|program| executable(program)) {
        paths.extend(mentioned(path.as_os_str()));
    }
    paths.retain(|path| path.exists());
    paths
}

/// Register indirect roots under DIR/roots. Non-Nix hosts have nothing to protect.
pub fn protect(dir: &Path, args: &[OsString]) -> io::Result<()> {
    let paths = needed(args);
    if paths.is_empty() {
        return Ok(());
    }
    let roots = dir.join("roots");
    fs::create_dir_all(&roots)?;
    // Numbered links follow the first: path, path-2, path-3 and so on.
    let mut command = Command::new("nix-store");
    // SAFETY: drop_all only makes system calls.
    unsafe { command.pre_exec(crate::caps::drop_all) };
    let output = match command
        .arg("--add-root")
        .arg(roots.join("path"))
        .arg("--realise")
        .args(&paths)
        .stdin(Stdio::null())
        .output()
    {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "nix-store failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

/// Report a failure without blocking the job. Nix also roots running processes.
pub fn try_protect(dir: &Path, args: &[OsString]) {
    if let Err(err) = protect(dir, args) {
        eprintln!("compute: warning: store paths are not protected from garbage collection: {err}");
    }
}

pub fn release(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir.join("roots")) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_store_paths_inside_arguments() {
        let hash = "0123456789abcdfghijklmnpqrsvwxyz";
        let arg = format!("--data=/nix/store/{hash}-input.csv/rows,/nix/store/{hash}-x y");
        let found: Vec<_> = mentioned(OsStr::new(&arg)).collect();
        assert_eq!(
            found,
            [
                PathBuf::from(format!("/nix/store/{hash}-input.csv")),
                PathBuf::from(format!("/nix/store/{hash}-x")),
            ]
        );
        assert_eq!(mentioned(OsStr::new("/nix/store/short-name")).count(), 0);
        assert_eq!(
            mentioned(OsStr::new(&format!("/nix/store/{hash}"))).count(),
            0
        );
    }
}
