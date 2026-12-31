//! Wake workers with magic packets, and tell each that answers when
//! compute woke it, so that it can return to the state it left.
use crate::hours::{Closed, render, stretches};
use std::error::Error;
use std::fs;
use std::net::{Ipv4Addr, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{SystemTime, UNIX_EPOCH};

// A worker that has not answered for this long was not woken by compute.
const STALE: u64 = 3600;

fn packet(address: &str) -> Result<[u8; 102], Box<dyn Error>> {
    let mut mac = [0; 6];
    let mut bytes = address.split(':');
    for byte in &mut mac {
        let part = bytes.next().ok_or("short MAC address")?;
        *byte = u8::from_str_radix(part, 16)?;
    }
    if bytes.next().is_some() {
        return Err("long MAC address".into());
    }
    let mut packet = [0xff; 102];
    for chunk in packet[6..].as_chunks_mut::<6>().0 {
        *chunk = mac;
    }
    Ok(packet)
}

pub fn send(name: &str) -> Result<(), Box<dyn Error>> {
    let target = fs::read_to_string(format!("/etc/compute/wake/{name}"))
        .map_err(|e| format!("cannot read wake target {name}: {e}"))?;
    let (address, broadcast) = target.trim().split_once(' ').ok_or("invalid wake target")?;
    let destination = broadcast.parse::<Ipv4Addr>()?;
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.set_broadcast(true)?;
    socket.send_to(&packet(address)?, (destination, 9))?;
    println!("Sent Wake-on-LAN packet for {name} via {destination}");
    // The scheduler tells the worker once it answers.
    if crate::queue::scheduling()
        && let Err(err) = note(&woken_dir(), name, now())
    {
        eprintln!("compute: cannot record the wake of {name}: {err}");
    }
    Ok(())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn woken_dir() -> PathBuf {
    crate::queue::root().join("woken")
}

fn hours_dir() -> PathBuf {
    crate::queue::root().join("hours")
}

fn hours(dir: &Path, name: &str) -> Vec<Closed> {
    let text = fs::read_to_string(dir.join(name)).unwrap_or_default();
    stretches(&text).unwrap_or_default()
}

/// Remember when the hours of worker NAME keep it from running jobs, which it
/// can no longer tell once it sleeps.
pub fn remember(name: &str, closed: &[Closed]) -> std::io::Result<()> {
    let dir = hours_dir();
    if hours(&dir, name) == closed {
        return Ok(());
    }
    if closed.is_empty() {
        return fs::remove_file(dir.join(name));
    }
    fs::create_dir_all(&dir)?;
    crate::queue::publish(&dir, name, (render(closed) + "\n").as_bytes())
}

/// Whether worker NAME was to run no jobs now, when it last answered.
pub fn closed(name: &str) -> bool {
    let now = now();
    hours(&hours_dir(), name)
        .iter()
        .any(|(from, until)| (*from..*until).contains(&now))
}

fn read(dir: &Path, name: &str) -> Option<(u64, u64)> {
    let text = fs::read_to_string(dir.join(name)).ok()?;
    let (first, last) = text.trim().split_once(' ')?;
    Some((first.parse().ok()?, last.parse().ok()?))
}

/// Record a packet sent to NAME at NOW, keeping the first of this wake.
fn note(dir: &Path, name: &str, now: u64) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let first = read(dir, name)
        .filter(|&(_, last)| now.saturating_sub(last) < STALE)
        .map_or(now, |(first, _)| first);
    crate::queue::publish(dir, name, format!("{first} {now}\n").as_bytes())
}

/// Tell each worker that answers since compute woke it when the packets
/// went out. Forget a wake that no answer followed within an hour.
pub fn confirm() {
    let dir = woken_dir();
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    for name in entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
    {
        if name.starts_with('.') || crate::validate_name(&name).is_err() {
            continue;
        }
        let Some((first, last)) = read(&dir, &name) else {
            let _ = fs::remove_file(dir.join(&name));
            continue;
        };
        let status = crate::scheduler::ssh(&name)
            .args(["queue-woken", &first.to_string(), &last.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        // ssh exits with 255 when it cannot reach the worker.
        let reached = match status.map(|s| s.code()) {
            Ok(Some(0)) => true,
            Ok(Some(255) | None) | Err(_) => false,
            Ok(Some(code)) => {
                eprintln!("{name} refused the note of its wake ({code})");
                true
            }
        };
        if reached || now().saturating_sub(last) >= STALE {
            let _ = fs::remove_file(dir.join(&name));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wake_keeps_its_first_packet_until_it_goes_stale() {
        let dir = std::env::temp_dir().join(format!("compute-woken-{}", std::process::id()));
        note(&dir, "desk", 1000).unwrap();
        note(&dir, "desk", 1300).unwrap();
        assert_eq!(read(&dir, "desk"), Some((1000, 1300)));
        // A packet long after the last starts a new wake.
        note(&dir, "desk", 1300 + STALE).unwrap();
        assert_eq!(read(&dir, "desk"), Some((1300 + STALE, 1300 + STALE)));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn magic_packet_includes_sync_sequence_and_sixteen_mac_copies() {
        let data = packet("02:ab:00:12:34:56").unwrap();
        assert_eq!(&data[..6], &[0xff; 6]);
        assert_eq!(&data[6..], [2, 0xab, 0, 0x12, 0x34, 0x56].repeat(16));
    }
}
