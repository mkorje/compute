//! Tell before a job starts whether DMTCP can save its program.
//!
//! DMTCP lives in a library that the dynamic loader preloads into each
//! process. A program with an older glibc than DMTCP's own fails to start
//! with it, and so does one that uses musl. A static program never loads it
//! and runs on unsaved, unless it only launches another program: that one
//! does load it.
//!
//! This looks only at the command itself, or at what runs it if that is a
//! script. What else a job starts shows once its restore is tested.
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Scripts can name another script as their interpreter, as deep as Linux
/// allows.
const NESTED: usize = 5;
/// The longest first line that Linux reads from a script.
const LINE: usize = 256;
/// How long the program's own loader may take.
const PATIENCE: Duration = Duration::from_secs(10);

/// Why DMTCP cannot save a job.
#[derive(Debug, PartialEq)]
pub struct Obstacle {
    /// In a sentence.
    pub why: String,
    /// Whether the job cannot even start under DMTCP.
    pub fatal: bool,
}

impl Obstacle {
    /// One line, for the process that asked for it.
    pub fn encode(&self) -> String {
        let why = self.why.replace(char::is_control, " ");
        format!("{} {why}", if self.fatal { "fatal" } else { "likely" })
    }

    pub fn decode(line: &str) -> Option<Self> {
        let (kind, why) = line.trim_end().split_once(' ')?;
        Some(Self {
            why: why.replace(char::is_control, " "),
            fatal: kind == "fatal",
        })
    }
}

/// What keeps DMTCP from saving a job that runs PROGRAM, looked up in PATH.
/// None if nothing speaks against it, or if this cannot tell.
pub fn obstacle(program: &OsStr, path: &OsStr) -> Option<Obstacle> {
    let file = resolve(program, path, NESTED)?;
    let (fatal, why) = match inspect(&file).ok()?? {
        Program::Static => (false, "is statically linked"),
        Program::Narrow => (false, "is a 32-bit program"),
        Program::Dynamic(loader) => {
            let name = loader.file_name()?.to_string_lossy().into_owned();
            if name.starts_with("ld-musl") {
                (true, "uses musl instead of glibc")
            } else if name.starts_with("ld-linux") && !loads(&loader, &file) {
                (true, "uses a glibc too old for DMTCP")
            } else {
                return None;
            }
        }
    };
    Some(Obstacle {
        why: format!("DMTCP cannot save {}, which {why}", file.display()),
        fatal,
    })
}

/// The binary that a command starts: PROGRAM itself, or what interprets it.
fn resolve(program: &OsStr, path: &OsStr, depth: usize) -> Option<PathBuf> {
    let file = if program.as_bytes().contains(&b'/') {
        PathBuf::from(program)
    } else {
        env::split_paths(path)
            .map(|dir| dir.join(program))
            .find(|file| executable(file))?
    };
    let mut start = [0; LINE];
    let length = open(&file).ok()?.read_at(&mut start, 0).ok()?;
    let Some(line) = start[..length].strip_prefix(b"#!") else {
        return Some(file);
    };
    let mut words = line
        .split(|&b| b == b'\n')
        .next()?
        .split(|b| b" \t".contains(b))
        .filter(|word| !word.is_empty())
        .map(OsStr::from_bytes);
    let mut interpreter = words.next()?;
    if Path::new(interpreter).file_name() == Some(OsStr::new("env")) {
        // Such as `env python3` or `env -S NAME=value python3 -u`.
        interpreter = words
            .find(|word| !word.as_bytes().starts_with(b"-") && !word.as_bytes().contains(&b'='))?;
    }
    resolve(interpreter, path, depth.checked_sub(1)?)
}

fn executable(file: &Path) -> bool {
    file.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Open a regular file, but wait for nothing, since a job can name any.
fn open(path: &Path) -> io::Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(crate::queue::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

#[derive(Debug, PartialEq)]
enum Program {
    Static,
    /// For a CPU with narrower words than DMTCP's.
    Narrow,
    /// Started by this loader.
    Dynamic(PathBuf),
}

/// What kind of program FILE holds, if it is an ELF file for this machine's
/// byte order.
fn inspect(path: &Path) -> io::Result<Option<Program>> {
    const LOADER: u32 = 3;
    let file = open(path)?;
    let mut header = [0; 64];
    if file.read_at(&mut header, 0)? < header.len() || !header.starts_with(b"\x7fELF") {
        return Ok(None);
    }
    // The class, then the byte order.
    let native = if cfg!(target_endian = "little") { 1 } else { 2 };
    if header[5] != native {
        return Ok(None);
    }
    if header[4] != 2 {
        return Ok(Some(Program::Narrow));
    }
    let half = |bytes: &[u8]| u16::from_ne_bytes(bytes.try_into().unwrap());
    let long = |bytes: &[u8]| u64::from_ne_bytes(bytes.try_into().unwrap());
    let (table, size, count) = (
        long(&header[32..40]),
        half(&header[54..56]),
        half(&header[56..58]),
    );
    for index in 0..count {
        let mut segment = [0; 56];
        let at = table.saturating_add(u64::from(index) * u64::from(size));
        file.read_exact_at(&mut segment, at)?;
        if u32::from_ne_bytes(segment[..4].try_into().unwrap()) == LOADER {
            let length = long(&segment[32..40]).min(4096) as usize;
            let mut name = vec![0; length];
            file.read_exact_at(&mut name, long(&segment[8..16]))?;
            name.truncate(name.iter().position(|&b| b == 0).unwrap_or(length));
            return Ok(Some(Program::Dynamic(OsString::from_vec(name).into())));
        }
    }
    // A loader has none itself, but preloads as well.
    let loader = path
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.starts_with("ld-") || name.starts_with("ld.so"));
    Ok((!loader).then_some(Program::Static))
}

/// Whether LOADER can preload DMTCP into FILE. It lists the libraries that it
/// would load, and complains about versions that they lack, but runs nothing.
/// What it complains about without DMTCP too is not DMTCP's doing.
fn loads(loader: &Path, file: &Path) -> bool {
    let Some(library) = env::var_os("PATH").and_then(|path| {
        let launcher = env::split_paths(&path)
            .map(|dir| dir.join("dmtcp_launch"))
            .find(|file| executable(file))?;
        let root = launcher.canonicalize().ok()?;
        let library = root.ancestors().nth(2)?.join("lib/dmtcp/libdmtcp.so");
        library.exists().then_some(library)
    }) else {
        return true;
    };
    let mut preload = library.into_os_string();
    if let Some(plugin) = env::var_os("COMPUTE_DMTCP_PLUGIN") {
        preload.push(":");
        preload.push(plugin);
    }
    let (Some(alone), Some(preloaded)) = (
        complaints(loader, file, None),
        complaints(loader, file, Some(&preload)),
    ) else {
        return true;
    };
    preloaded.iter().all(|line| alone.contains(line))
}

/// The versions of libraries that LOADER misses to run FILE with PRELOAD, or
/// None if it does not say in time.
fn complaints(loader: &Path, file: &Path, preload: Option<&OsStr>) -> Option<Vec<String>> {
    let mut command = Command::new(loader);
    command.arg("--list").arg(file).env_remove("LD_PRELOAD");
    if let Some(preload) = preload {
        command.env("LD_PRELOAD", preload);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    // The job brings the loader, which may leave a process that keeps the pipe.
    let stderr = child.stderr.take()?;
    let (send, received) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut errors = Vec::new();
        let read = stderr.take(1 << 16).read_to_end(&mut errors);
        let _ = send.send(read.map(|_| errors));
    });
    let errors = received.recv_timeout(PATIENCE);
    let _ = child.kill();
    let _ = child.wait();
    let errors = errors.ok()?.ok()?;
    let errors = String::from_utf8_lossy(&errors);
    let missing = errors
        .lines()
        .filter(|l| l.contains("not found (required by"));
    Some(missing.map(str::to_owned).collect())
}

/// What the development shell in SCRIPT sets the variable NAME to, as `nix
/// print-dev-env` writes it, without running the shell's hook.
pub fn shell_variable(script: &str, name: &str) -> Option<String> {
    let quoted = script.lines().find_map(|line| {
        let value = line.strip_prefix(name)?;
        value.strip_prefix("='")
    })?;
    Some(quoted.strip_suffix('\'')?.replace("'\\''", "'"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn elf(class: u8, loader: Option<&str>) -> Vec<u8> {
        let mut data = vec![0; 64];
        data[..4].copy_from_slice(b"\x7fELF");
        data[4] = class;
        data[5] = if cfg!(target_endian = "little") { 1 } else { 2 };
        data[32..40].copy_from_slice(&64u64.to_ne_bytes());
        data[54..56].copy_from_slice(&56u16.to_ne_bytes());
        data[56..58].copy_from_slice(&2u16.to_ne_bytes());
        // A segment to load, then the loader's name.
        let mut segment = [0; 56];
        segment[0..4].copy_from_slice(&1u32.to_ne_bytes());
        data.extend(segment);
        if let Some(loader) = loader {
            segment[0..4].copy_from_slice(&3u32.to_ne_bytes());
            segment[8..16].copy_from_slice(&(64 + 2 * 56u64).to_ne_bytes());
            segment[32..40].copy_from_slice(&(loader.len() as u64 + 1).to_ne_bytes());
        }
        data.extend(segment);
        data.extend(loader.unwrap_or_default().bytes());
        data.push(0);
        data
    }

    #[test]
    fn a_program_that_dmtcp_cannot_enter_is_named() {
        let dir = env::temp_dir().join(format!("compute-program-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, data: &[u8]| {
            let path = dir.join(name);
            fs::write(&path, data).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        };
        write("static", &elf(2, None));
        write("narrow", &elf(1, None));
        write("musl", &elf(2, Some("/lib/ld-musl-x86_64.so.1")));
        write("other", &elf(2, Some("/lib/ld-other.so.1")));
        write("ld-linux-x86-64.so.2", &elf(2, None));
        write("cut", &elf(2, None)[..80]);
        write("script", b"#!/usr/bin/env static\n");
        write("split", b"#! /usr/bin/env -S A=b musl -u\n");
        write("nested", format!("#!{}/script\n", dir.display()).as_bytes());
        write("loop", format!("#!{}/loop\n", dir.display()).as_bytes());
        write("text", b"echo no interpreter\n");
        let find = |name: &str| obstacle(OsStr::new(name), dir.as_os_str());
        for (name, program, fatal, reason) in [
            ("static", "static", false, "is statically linked"),
            ("script", "static", false, "is statically linked"),
            ("nested", "static", false, "is statically linked"),
            ("narrow", "narrow", false, "is a 32-bit program"),
            ("musl", "musl", true, "uses musl instead of glibc"),
            ("split", "musl", true, "uses musl instead of glibc"),
        ] {
            let path = dir.join(program);
            let why = format!("DMTCP cannot save {}, which {reason}", path.display());
            let found = find(name).unwrap();
            assert_eq!(Obstacle::decode(&found.encode()).as_ref(), Some(&found));
            assert_eq!(found, Obstacle { why, fatal });
        }
        for name in ["other", "ld-linux-x86-64.so.2", "cut", "loop", "text"] {
            assert_eq!(find(name), None, "{name}");
        }
        assert_eq!(find("absent"), None);
        // A name with a slash is not looked up.
        assert_eq!(obstacle(OsStr::new("./static"), dir.as_os_str()), None);
        assert!(obstacle(dir.join("static").as_os_str(), OsStr::new("")).is_some());
        let fifo = Command::new("mkfifo").arg(dir.join("fifo")).status();
        assert!(fifo.unwrap().success());
        assert!(obstacle(dir.join("fifo").as_os_str(), OsStr::new("")).is_none());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_development_shell_tells_its_path() {
        let script = "PATH=${PATH:-}\nHOST_PATH='/no'\nPATH='/a:/b'\\''c'\nexport PATH\n";
        assert_eq!(shell_variable(script, "PATH").unwrap(), "/a:/b'c");
        assert_eq!(shell_variable("PATH=/a\n", "PATH"), None);
        assert_eq!(shell_variable(script, "LD_LIBRARY_PATH"), None);
    }
}
