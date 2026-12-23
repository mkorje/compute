//! The messages between a CRIU job's supervisor and compute-keeper.
//!
//! Each message is a list of fields, each a byte string without NUL bytes,
//! framed by its length on a Unix stream socket. A message can carry open
//! files, which arrive with its first byte.
use std::ffi::{c_int, c_void};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;

/// Names the socket's descriptor in the environment of the drain and of a
/// CRIU supervisor.
pub const SOCKET: &str = "COMPUTE_KEEPER";
/// Names the keeper's process ID in the drain's environment.
pub const PID: &str = "COMPUTE_KEEPER_PID";

// No request carries more files than this, nor more bytes.
const MAX_FILES: usize = 4;
const MAX_BYTES: usize = 16 << 20;

const SOL_SOCKET: c_int = 1;
const SCM_RIGHTS: c_int = 1;
const MSG_NOSIGNAL: c_int = 0x4000;
const MSG_CTRUNC: c_int = 8;
const MSG_CMSG_CLOEXEC: c_int = 0x4000_0000;

#[repr(C)]
struct IoVec {
    base: *mut c_void,
    len: usize,
}

#[repr(C)]
struct MsgHdr {
    name: *mut c_void,
    name_len: u32,
    iov: *mut IoVec,
    iov_len: usize,
    control: *mut c_void,
    control_len: usize,
    flags: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CmsgHdr {
    len: usize,
    level: c_int,
    kind: c_int,
}

unsafe extern "C" {
    fn sendmsg(fd: c_int, message: *const MsgHdr, flags: c_int) -> isize;
    fn recvmsg(fd: c_int, message: *mut MsgHdr, flags: c_int) -> isize;
}

// Room for the header and MAX_FILES descriptors, aligned for the header.
#[repr(C, align(8))]
struct Control([u8; size_of::<CmsgHdr>() + MAX_FILES * size_of::<c_int>()]);

/// Join FIELDS into one message.
pub fn pack(fields: &[&[u8]]) -> io::Result<Vec<u8>> {
    let mut message = Vec::new();
    for field in fields {
        if field.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a field contains a NUL byte",
            ));
        }
        message.extend_from_slice(field);
        message.push(0);
    }
    Ok(message)
}

/// Split a message into its fields.
pub fn unpack(message: &[u8]) -> io::Result<Vec<Vec<u8>>> {
    let Some(body) = message.strip_suffix(&[0]) else {
        return if message.is_empty() {
            Ok(Vec::new())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unterminated field",
            ))
        };
    };
    Ok(body.split(|&b| b == 0).map(<[u8]>::to_vec).collect())
}

/// Send FIELDS with FILES, which the receiver gets as new descriptors.
pub fn send(socket: &UnixStream, fields: &[&[u8]], files: &[BorrowedFd]) -> io::Result<()> {
    if files.len() > MAX_FILES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "too many files",
        ));
    }
    let body = pack(fields)?;
    if body.len() > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "message too long",
        ));
    }
    let mut frame = (body.len() as u32).to_le_bytes().to_vec();
    frame.extend(body);
    let mut control = Control([0; size_of::<Control>()]);
    let header = CmsgHdr {
        len: size_of::<CmsgHdr>() + std::mem::size_of_val(files),
        level: SOL_SOCKET,
        kind: SCM_RIGHTS,
    };
    // SAFETY: Control has room for the header and every descriptor.
    unsafe {
        let start = control.0.as_mut_ptr();
        std::ptr::write_unaligned(start.cast::<CmsgHdr>(), header);
        let fds = start.add(size_of::<CmsgHdr>()).cast::<c_int>();
        for (n, file) in files.iter().enumerate() {
            std::ptr::write_unaligned(fds.add(n), file.as_raw_fd());
        }
    }
    let mut iov = IoVec {
        base: frame.as_mut_ptr().cast(),
        len: frame.len(),
    };
    let message = MsgHdr {
        name: std::ptr::null_mut(),
        name_len: 0,
        iov: &mut iov,
        iov_len: 1,
        control: if files.is_empty() {
            std::ptr::null_mut()
        } else {
            control.0.as_mut_ptr().cast()
        },
        control_len: if files.is_empty() { 0 } else { header.len },
        flags: 0,
    };
    // SAFETY: every pointer in message refers to a live buffer of the given length.
    let sent = unsafe { sendmsg(socket.as_raw_fd(), &message, MSG_NOSIGNAL) };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }
    // The files travel with the first byte, so the rest may follow plainly.
    let mut writer = socket;
    writer.write_all(&frame[sent as usize..])
}

/// A message's fields and the files that came with it.
pub type Message = (Vec<Vec<u8>>, Vec<OwnedFd>);

/// Receive one message, or None once the other end has closed the socket.
pub fn receive(socket: &UnixStream) -> io::Result<Option<Message>> {
    let mut length = [0u8; 4];
    let mut control = Control([0; size_of::<Control>()]);
    let mut iov = IoVec {
        base: length.as_mut_ptr().cast(),
        len: length.len(),
    };
    let mut message = MsgHdr {
        name: std::ptr::null_mut(),
        name_len: 0,
        iov: &mut iov,
        iov_len: 1,
        control: control.0.as_mut_ptr().cast(),
        control_len: size_of::<Control>(),
        flags: 0,
    };
    let received = loop {
        // SAFETY: every pointer in message refers to a live buffer of the given length.
        let received = unsafe { recvmsg(socket.as_raw_fd(), &mut message, MSG_CMSG_CLOEXEC) };
        if received >= 0 {
            break received as usize;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    };
    let mut files = Vec::new();
    if message.control_len >= size_of::<CmsgHdr>() {
        // SAFETY: the kernel wrote a header of at least this size.
        let header = unsafe { std::ptr::read_unaligned(control.0.as_ptr().cast::<CmsgHdr>()) };
        if header.level == SOL_SOCKET && header.kind == SCM_RIGHTS {
            let count = header
                .len
                .min(message.control_len)
                .saturating_sub(size_of::<CmsgHdr>())
                / size_of::<c_int>();
            for n in 0..count.min(MAX_FILES) {
                // SAFETY: the kernel wrote COUNT descriptors after the header,
                // and each is new to this process.
                files.push(unsafe {
                    let fd = std::ptr::read_unaligned(
                        control
                            .0
                            .as_ptr()
                            .add(size_of::<CmsgHdr>())
                            .cast::<c_int>()
                            .add(n),
                    );
                    OwnedFd::from_raw_fd(fd)
                });
            }
        }
    }
    if message.flags & MSG_CTRUNC != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "too many files"));
    }
    if received == 0 {
        return Ok(None);
    }
    let mut reader = socket;
    reader.read_exact(&mut length[received..])?;
    let length = u32::from_le_bytes(length) as usize;
    if length > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message too long",
        ));
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    Ok(Some((unpack(&body)?, files)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::os::fd::AsFd;

    #[test]
    fn messages_keep_their_fields_and_files() {
        let (client, server) = UnixStream::pair().unwrap();
        let long = vec![b'x'; 300_000];
        // Longer than the socket's buffer, so it arrives in several parts.
        let sender = std::thread::spawn({
            let long = long.clone();
            move || {
                let file = File::open("/dev/null").unwrap();
                send(&client, &[b"launch", b"", &long], &[file.as_fd()]).unwrap();
                send(&client, &[b"wait"], &[]).unwrap();
                client
            }
        });
        let (fields, files) = receive(&server).unwrap().unwrap();
        assert_eq!(fields, [b"launch".to_vec(), Vec::new(), long]);
        assert_eq!(files.len(), 1);
        let (fields, files) = receive(&server).unwrap().unwrap();
        assert_eq!(fields, [b"wait".to_vec()]);
        assert!(files.is_empty());
        drop(sender.join().unwrap());
        assert!(receive(&server).unwrap().is_none());
    }

    #[test]
    fn fields_cannot_hide_a_separator() {
        assert!(pack(&[b"a\0b"]).is_err());
        assert!(unpack(b"unterminated").is_err());
        assert_eq!(unpack(b"").unwrap(), Vec::<Vec<u8>>::new());
    }
}
