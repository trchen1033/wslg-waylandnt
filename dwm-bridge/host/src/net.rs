//! Hyper-V socket client. Connecting to the user's own WSL VM needs no
//! elevation and no registry changes, unlike listening on the Windows side.

use std::io::{self, Read, Write};
use windows::Win32::Networking::WinSock::*;

const AF_HYPERV: i32 = 34;
const HV_PROTOCOL_RAW: i32 = 1;

pub struct HvSocket(SOCKET);
unsafe impl Send for HvSocket {}

fn guid(s: &str) -> Option<[u8; 16]> {
    let v = u128::from_str_radix(&s.replace('-', ""), 16).ok()?;
    let mut b = v.to_be_bytes();
    b[..4].reverse();
    b[4..6].reverse();
    b[6..8].reverse();
    Some(b)
}

fn last_error() -> io::Error {
    io::Error::from_raw_os_error(unsafe { WSAGetLastError() }.0)
}

impl HvSocket {
    pub fn connect(vm_id: &str, port: u32) -> io::Result<Self> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "bad VM id");
        let mut addr = [0u8; 36];
        addr[..2].copy_from_slice(&(AF_HYPERV as u16).to_le_bytes());
        addr[4..20].copy_from_slice(&guid(vm_id).ok_or_else(invalid)?);
        // Linux vsock ports map onto this service GUID template.
        let service = format!("{port:08x}-facb-11e6-bd58-64006a7986d3");
        addr[20..].copy_from_slice(&guid(&service).ok_or_else(invalid)?);
        unsafe {
            let mut data = WSADATA::default();
            if WSAStartup(0x202, &mut data) != 0 {
                return Err(last_error());
            }
            let s = socket(AF_HYPERV, SOCK_STREAM, HV_PROTOCOL_RAW).map_err(|_| last_error())?;
            if connect(s, addr.as_ptr().cast(), addr.len() as i32) != 0 {
                return Err(last_error());
            }
            let size = (4i32 << 20).to_ne_bytes();
            setsockopt(s, SOL_SOCKET, SO_RCVBUF, Some(&size));
            Ok(HvSocket(s))
        }
    }

    pub fn duplicate(&self) -> Self {
        HvSocket(self.0)
    }
}

impl Read for HvSocket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = buf.len().min(1 << 20);
        match unsafe { recv(self.0, &mut buf[..len], SEND_RECV_FLAGS(0)) } {
            n if n >= 0 => Ok(n as usize),
            _ => Err(last_error()),
        }
    }
}

impl Write for HvSocket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match unsafe { send(self.0, buf, SEND_RECV_FLAGS(0)) } {
            n if n >= 0 => Ok(n as usize),
            _ => Err(last_error()),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
