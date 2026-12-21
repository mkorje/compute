use std::error::Error;
use std::fs;
use std::net::{Ipv4Addr, UdpSocket};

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
    for chunk in packet[6..].chunks_exact_mut(6) {
        chunk.copy_from_slice(&mac);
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
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_packet_includes_sync_sequence_and_sixteen_mac_copies() {
        let data = packet("02:ab:00:12:34:56").unwrap();
        assert_eq!(&data[..6], &[0xff; 6]);
        assert_eq!(&data[6..], [2, 0xab, 0, 0x12, 0x34, 0x56].repeat(16));
    }
}
