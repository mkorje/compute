//! Resolve one Nix environment locally. Keep its temporary root until acknowledgement.
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn nix(verb: &str) -> Command {
    let mut cmd = Command::new("nix");
    cmd.args(["--extra-experimental-features", "nix-command flakes", verb])
        .stdin(Stdio::null());
    cmd
}

pub struct Root(PathBuf);
impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn binary(path: &Path, spec: &OsStr) -> Result<PathBuf> {
    let bin = path.join("bin");
    let mut names = Vec::new();
    for entry in fs::read_dir(bin)? {
        let file = entry?.path();
        if file.is_file() && file.metadata()?.permissions().mode() & 0o111 != 0 {
            names.push(file);
        }
    }
    if names.len() == 1 {
        return Ok(names.remove(0));
    }
    if let Some((_, name)) = spec.to_str().and_then(|s| s.rsplit_once('#'))
        && let Some(found) = names
            .iter()
            .find(|p| p.file_name() == Some(OsStr::new(name)))
    {
        return Ok(found.clone());
    }
    Err("cannot select a flake executable, use --package with an explicit command".into())
}

pub fn resolve(
    kind: &str,
    spec: &OsStr,
    remote: Option<&OsStr>,
    args: &mut Vec<OsString>,
) -> Result<(Root, String)> {
    let dir = std::env::temp_dir().join(format!(
        "compute-nix-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    DirBuilder::new().mode(0o700).create(&dir)?;
    let root = Root(dir);
    let link = root.0.join("result");
    let mut cmd = if kind == "devshell" {
        let mut c = nix("print-dev-env");
        c.arg("--profile");
        c
    } else {
        let mut c = nix("build");
        c.arg("--out-link");
        c
    };
    if !cmd
        .arg(&link)
        .args(["--no-write-lock-file", "--"])
        .arg(spec)
        .stdout(Stdio::null())
        .status()?
        .success()
    {
        return Err("could not resolve Nix environment".into());
    }
    let path = link.canonicalize()?;
    match kind {
        "flake" => args.insert(0, binary(&path, spec)?.into_os_string()),
        "package" if !path.join("bin").is_dir() => {
            return Err("package has no bin directory".into());
        }
        _ => {}
    }
    if let Some(host) = remote {
        copy(host.to_str().ok_or("expected SSH alias")?, &path, false)?;
    }
    Ok((root, format!("{kind}={}", path.display())))
}

// Prepare the shell at submission time, outside the checkpointed process tree.
pub fn prepare(dir: &Path, env: &str, args: &[OsString]) -> Result<()> {
    let (kind, path) = env.split_once('=').ok_or("missing Nix path")?;
    let path = Path::new(path);
    let mut refs = args.to_vec();
    refs.push(path.as_os_str().to_owned());
    if !crate::roots::needed(&refs).contains(path) {
        return Err("Nix output missing on worker".into());
    }
    crate::roots::protect(dir, &refs)?;
    if !dir.join("roots/path").exists() {
        return Err("failed to register Nix root".into());
    }
    if kind == "devshell" {
        let output = nix("print-dev-env").arg("--offline").arg(path).output()?;
        if !output.status.success() {
            return Err(format!(
                "worker could not load dev shell: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        crate::queue::publish(dir, "environment.bash", &output.stdout)?;
    }
    Ok(())
}

pub fn wrap(dir: &Path, env: &str, args: &mut Vec<OsString>) {
    let (script, value) = if let Some(path) = env.strip_prefix("package=") {
        (
            r#"export PATH="$0/bin:$PATH"; exec -- "$@""#,
            OsString::from(path),
        )
    } else if env.starts_with("devshell=") {
        (
            r#"activate() { source "$0"; }; activate || exit 1; exec -- "$@""#,
            dir.join("environment.bash").into_os_string(),
        )
    } else {
        return;
    };
    args.splice(
        0..0,
        [
            "bash".into(),
            "--noprofile".into(),
            "--norc".into(),
            "-c".into(),
            script.into(),
            value,
        ],
    );
}

pub fn copy(host: &str, path: &Path, worker: bool) -> Result<()> {
    let alias = host;
    if alias.is_empty()
        || alias.starts_with('-')
        || !alias
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@._-".contains(&b))
    {
        return Err("use an SSH alias for Nix transfers".into());
    }
    let info = nix("path-info")
        .args(["--recursive", "--size"])
        .arg(path)
        .output()?;
    if !info.status.success() {
        return Err("could not estimate Nix closure size".into());
    }
    let closure = sizes(std::str::from_utf8(&info.stdout)?).ok_or("unexpected Nix path sizes")?;
    let (free, missing, _held) = crate::storage::store(host, worker, &closure)?;
    if missing > 0 && free <= missing {
        return Err(format!(
            "insufficient disk space for the Nix closure on {host}, which has {} free and lacks {} of it",
            crate::resources::gib(free),
            crate::resources::gib(missing),
        )
        .into());
    }
    if !nix("copy")
        .arg("--to")
        .arg(format!("ssh-ng://{alias}"))
        .arg(path)
        .stdout(Stdio::null())
        .status()?
        .success()
    {
        return Err("Nix closure transfer failed, check SSH and worker store trust".into());
    }
    Ok(())
}

// Store paths with their sizes in bytes, as `nix path-info --size` prints them.
fn sizes(info: &str) -> Option<Vec<(u64, String)>> {
    info.lines()
        .map(|line| {
            let (path, size) = line.split_once(char::is_whitespace)?;
            Some((size.trim().parse().ok()?, path.to_owned()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_follow_padded_paths() {
        let info = "/nix/store/a-b      \t     202272\n/nix/store/c\t7\n";
        let expected = [(202272, "/nix/store/a-b"), (7, "/nix/store/c")];
        assert_eq!(
            sizes(info).unwrap(),
            expected.map(|(size, path)| (size, path.to_owned()))
        );
        assert_eq!(sizes("/nix/store/c\t-\n"), None);
    }
}
