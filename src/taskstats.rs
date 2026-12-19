//! Minimal client for the kernel's TASKSTATS generic-netlink family, the same
//! per-thread accounting source iotop reads.
//!
//! Only the fields iowho shows are decoded. Offsets are those of
//! `struct taskstats` in `<linux/taskstats.h>`; the struct only ever grows at
//! the end, so they are stable across kernel versions.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use anyhow::{Context, Result, bail};

const NLMSG_HDRLEN: usize = 16;
const GENL_HDRLEN: usize = 4;
const NLA_HDRLEN: usize = 4;

const NLMSG_ERROR: u16 = 2;
const NLM_F_REQUEST: u16 = 1;

const GENL_ID_CTRL: u16 = 0x10;
const CTRL_CMD_GETFAMILY: u8 = 3;
const CTRL_ATTR_FAMILY_ID: u16 = 1;
const CTRL_ATTR_FAMILY_NAME: u16 = 2;

const TASKSTATS_CMD_GET: u8 = 1;
const TASKSTATS_GENL_VERSION: u8 = 1;
const TASKSTATS_CMD_ATTR_PID: u16 = 1;
const TASKSTATS_TYPE_STATS: u16 = 3;
const TASKSTATS_TYPE_AGGR_PID: u16 = 4;

// Offsets into struct taskstats (checked against the v17 header with offsetof).
const OFF_BLKIO_DELAY_TOTAL: usize = 40;
const OFF_SWAPIN_DELAY_TOTAL: usize = 56;
const OFF_AC_UID: usize = 120;
const OFF_READ_BYTES: usize = 248;
const OFF_WRITE_BYTES: usize = 256;
const OFF_CANCELLED_WRITE_BYTES: usize = 264;
const MIN_STATS_LEN: usize = OFF_CANCELLED_WRITE_BYTES + 8;

/// The counters iowho uses for one thread. All are cumulative since the thread
/// started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TaskIo {
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub cancelled_write_bytes: u64,
    pub blkio_delay_ns: u64,
    pub swapin_delay_ns: u64,
    pub uid: u32,
}

pub struct Taskstats {
    sock: OwnedFd,
    family: u16,
    seq: u32,
    buf: Vec<u8>,
}

impl Taskstats {
    pub fn open() -> Result<Self> {
        // SAFETY: plain socket(2) call; the fd is owned immediately below.
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                libc::NETLINK_GENERIC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error()).context("opening a generic netlink socket");
        }
        // SAFETY: fd is a fresh, valid descriptor nobody else owns.
        let sock = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut ts = Taskstats {
            sock,
            family: 0,
            seq: 0,
            buf: vec![0u8; 64 * 1024],
        };
        ts.family = ts
            .resolve_family()
            .context("looking up the TASKSTATS netlink family (is CONFIG_TASKSTATS enabled?)")?;
        Ok(ts)
    }

    fn resolve_family(&mut self) -> Result<u16> {
        let mut name = b"TASKSTATS".to_vec();
        name.push(0);
        let reply = self.request(
            GENL_ID_CTRL,
            CTRL_CMD_GETFAMILY,
            1,
            CTRL_ATTR_FAMILY_NAME,
            &name,
        )?;
        let payload = reply.get(NLMSG_HDRLEN + GENL_HDRLEN..).unwrap_or_default();
        for (ty, val) in Attrs::new(payload) {
            if ty == CTRL_ATTR_FAMILY_ID && val.len() >= 2 {
                return Ok(u16::from_ne_bytes([val[0], val[1]]));
            }
        }
        bail!("the controller's reply had no family id")
    }

    /// Counters for one thread. `Ok(None)` when the thread no longer exists.
    pub fn get(&mut self, tid: u32) -> Result<Option<TaskIo>> {
        let reply = match self.request(
            self.family,
            TASKSTATS_CMD_GET,
            TASKSTATS_GENL_VERSION,
            TASKSTATS_CMD_ATTR_PID,
            &tid.to_ne_bytes(),
        ) {
            Ok(r) => r,
            Err(e) => {
                if let Some(ioe) = e.downcast_ref::<io::Error>()
                    && ioe.raw_os_error() == Some(libc::ESRCH)
                {
                    return Ok(None);
                }
                return Err(e);
            }
        };
        let payload = reply.get(NLMSG_HDRLEN + GENL_HDRLEN..).unwrap_or_default();
        for (ty, val) in Attrs::new(payload) {
            if ty != TASKSTATS_TYPE_AGGR_PID {
                continue;
            }
            for (ity, ival) in Attrs::new(val) {
                if ity == TASKSTATS_TYPE_STATS {
                    return Ok(Some(parse_stats(ival)?));
                }
            }
        }
        bail!("taskstats reply for {tid} carried no statistics")
    }

    /// Send one request and return the first reply message (header included).
    fn request(&mut self, ty: u16, cmd: u8, version: u8, attr: u16, val: &[u8]) -> Result<Vec<u8>> {
        self.seq = self.seq.wrapping_add(1);
        let attr_len = NLA_HDRLEN + val.len();
        let total = NLMSG_HDRLEN + GENL_HDRLEN + align4(attr_len);
        let mut msg = Vec::with_capacity(total);
        msg.extend_from_slice(&(total as u32).to_ne_bytes());
        msg.extend_from_slice(&ty.to_ne_bytes());
        msg.extend_from_slice(&NLM_F_REQUEST.to_ne_bytes());
        msg.extend_from_slice(&self.seq.to_ne_bytes());
        msg.extend_from_slice(&0u32.to_ne_bytes());
        msg.extend_from_slice(&[cmd, version, 0, 0]);
        msg.extend_from_slice(&(attr_len as u16).to_ne_bytes());
        msg.extend_from_slice(&attr.to_ne_bytes());
        msg.extend_from_slice(val);
        msg.resize(total, 0);

        // SAFETY: an all-zero sockaddr_nl is valid; nl_pid 0 addresses the kernel.
        let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        addr.nl_family = libc::AF_NETLINK as u16;
        // SAFETY: msg and addr outlive the call; lengths match the buffers.
        let sent = unsafe {
            libc::sendto(
                self.sock.as_raw_fd(),
                msg.as_ptr().cast(),
                msg.len(),
                0,
                (&raw const addr).cast(),
                size_of::<libc::sockaddr_nl>() as u32,
            )
        };
        if sent < 0 {
            return Err(io::Error::last_os_error().into());
        }

        loop {
            // SAFETY: buf is a valid writable buffer of the given length.
            let n = unsafe {
                libc::recv(
                    self.sock.as_raw_fd(),
                    self.buf.as_mut_ptr().cast(),
                    self.buf.len(),
                    0,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err.into());
            }
            let data = &self.buf[..n as usize];
            if data.len() < NLMSG_HDRLEN {
                bail!("short netlink reply");
            }
            let len = u32::from_ne_bytes(data[0..4].try_into().unwrap()) as usize;
            let mtype = u16::from_ne_bytes(data[4..6].try_into().unwrap());
            let seq = u32::from_ne_bytes(data[8..12].try_into().unwrap());
            if seq != self.seq {
                // A late reply to an earlier request; skip it.
                continue;
            }
            let msg = &data[..len.min(data.len())];
            if mtype == NLMSG_ERROR {
                let code = msg
                    .get(NLMSG_HDRLEN..NLMSG_HDRLEN + 4)
                    .map(|b| i32::from_ne_bytes(b.try_into().unwrap()))
                    .unwrap_or(-libc::EIO);
                if code == 0 {
                    bail!("netlink acknowledged without data");
                }
                return Err(io::Error::from_raw_os_error(-code).into());
            }
            return Ok(msg.to_vec());
        }
    }
}

fn parse_stats(b: &[u8]) -> Result<TaskIo> {
    if b.len() < MIN_STATS_LEN {
        bail!(
            "taskstats structure is only {} bytes, expected at least {MIN_STATS_LEN}",
            b.len()
        );
    }
    let u64_at = |off: usize| u64::from_ne_bytes(b[off..off + 8].try_into().unwrap());
    Ok(TaskIo {
        read_bytes: u64_at(OFF_READ_BYTES),
        write_bytes: u64_at(OFF_WRITE_BYTES),
        cancelled_write_bytes: u64_at(OFF_CANCELLED_WRITE_BYTES),
        blkio_delay_ns: u64_at(OFF_BLKIO_DELAY_TOTAL),
        swapin_delay_ns: u64_at(OFF_SWAPIN_DELAY_TOTAL),
        uid: u32::from_ne_bytes(b[OFF_AC_UID..OFF_AC_UID + 4].try_into().unwrap()),
    })
}

fn align4(n: usize) -> usize {
    (n + 3) & !3
}

/// Iterator over the netlink attributes in a buffer: (type, value).
struct Attrs<'a> {
    rest: &'a [u8],
}

impl<'a> Attrs<'a> {
    fn new(rest: &'a [u8]) -> Self {
        Attrs { rest }
    }
}

impl<'a> Iterator for Attrs<'a> {
    type Item = (u16, &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.len() < NLA_HDRLEN {
            return None;
        }
        let len = u16::from_ne_bytes([self.rest[0], self.rest[1]]) as usize;
        // Strip NLA_F_NESTED / NLA_F_NET_BYTEORDER.
        let ty = u16::from_ne_bytes([self.rest[2], self.rest[3]]) & 0x3fff;
        if len < NLA_HDRLEN || len > self.rest.len() {
            return None;
        }
        let val = &self.rest[NLA_HDRLEN..len];
        self.rest = self.rest.get(align4(len)..).unwrap_or_default();
        Some((ty, val))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attrs_walk_padded_and_nested() {
        // attr type 1, 5-byte payload (padded to 8), then type 2 with u16.
        let mut b = vec![];
        b.extend_from_slice(&9u16.to_ne_bytes());
        b.extend_from_slice(&1u16.to_ne_bytes());
        b.extend_from_slice(b"abcde\0\0\0");
        b.extend_from_slice(&6u16.to_ne_bytes());
        b.extend_from_slice(&(2u16 | 0x8000).to_ne_bytes());
        b.extend_from_slice(&7u16.to_ne_bytes());
        b.extend_from_slice(&[0, 0]);
        let got: Vec<_> = Attrs::new(&b).collect();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], (1, &b"abcde"[..]));
        assert_eq!(got[1].0, 2);
        assert_eq!(got[1].1, &7u16.to_ne_bytes());
    }

    #[test]
    fn parse_stats_reads_offsets() {
        let mut b = vec![0u8; 400];
        b[OFF_READ_BYTES..OFF_READ_BYTES + 8].copy_from_slice(&4096u64.to_ne_bytes());
        b[OFF_WRITE_BYTES..OFF_WRITE_BYTES + 8].copy_from_slice(&8192u64.to_ne_bytes());
        b[OFF_BLKIO_DELAY_TOTAL..OFF_BLKIO_DELAY_TOTAL + 8].copy_from_slice(&7u64.to_ne_bytes());
        b[OFF_AC_UID..OFF_AC_UID + 4].copy_from_slice(&1000u32.to_ne_bytes());
        let s = parse_stats(&b).unwrap();
        assert_eq!(s.read_bytes, 4096);
        assert_eq!(s.write_bytes, 8192);
        assert_eq!(s.blkio_delay_ns, 7);
        assert_eq!(s.uid, 1000);
        assert!(parse_stats(&b[..100]).is_err());
    }
}
