//! Per-task, per-device I/O attribution from kernel tracepoints, read through
//! perf_event ring buffers (no eBPF toolchain needed).
//!
//! Two tracepoints are used:
//!
//! * `block:block_bio_queue` fires when a bio is submitted to a block device,
//!   in the context of the submitting task. It gives exact bytes for reads,
//!   direct I/O and synchronous writes, and for the kernel flusher threads'
//!   writeback.
//! * `writeback:writeback_dirty_folio` fires when a task dirties a page-cache
//!   folio, in that task's context. It tells which device a buffered writer's
//!   data will land on, long before the flusher thread actually writes it.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering, fence};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::{Context, Result, bail};
use perf_event_open_sys as sys;

/// Where an event landed, before it is resolved to drive names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key {
    /// Kernel dev_t of the block device (a partition or a whole disk).
    Block(u32),
    /// Backing-device-info name, NUL padded (`259:0`, `btrfs-1`).
    Bdi([u8; 32]),
}

impl Key {
    pub fn bdi_name(name: &[u8; 32]) -> &str {
        let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        std::str::from_utf8(&name[..end]).unwrap_or("?")
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DevIo {
    /// Bytes read at the block layer.
    pub read: u64,
    /// Bytes written at the block layer.
    pub write: u64,
    /// Page-cache folios dirtied.
    pub dirtied: u64,
}

#[derive(Debug, Default)]
pub struct TaskTrace {
    pub tgid: u32,
    pub devs: HashMap<Key, DevIo>,
}

/// Everything seen since the last `Tracer::take`.
#[derive(Debug, Default)]
pub struct Batch {
    pub tasks: HashMap<u32, TaskTrace>,
    /// Samples the kernel dropped because a ring buffer was full.
    pub lost: u64,
}

pub struct Tracer {
    shared: Arc<Mutex<Batch>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    pub has_dirty: bool,
}

impl Tracer {
    pub fn start() -> Result<Self> {
        let root = tracefs_root()?;
        let bio = BioFmt::load(&root)?;
        let dirty = DirtyFmt::load(&root).ok();
        let has_dirty = dirty.is_some();

        let page = page_size();
        let mut rings = vec![];
        let mut keep_open = vec![];
        for cpu in online_cpus()? {
            let lead = open_tracepoint(bio.id as u64, cpu, (RING_PAGES * page / 4) as u32)
                .with_context(|| format!("perf_event_open(block:{}) on cpu {cpu}", bio.name))?;
            let ring = Ring::map(lead, page)?;
            if let Some(d) = &dirty {
                let fd = open_tracepoint(d.id as u64, cpu, 0).with_context(|| {
                    format!("perf_event_open(writeback:{}) on cpu {cpu}", d.name)
                })?;
                // Send this event's samples into the block event's ring.
                // SAFETY: both fds are valid perf events on the same cpu.
                if unsafe { sys::ioctls::SET_OUTPUT(fd.as_raw_fd(), ring.fd.as_raw_fd()) } < 0 {
                    return Err(io::Error::last_os_error()).context("PERF_EVENT_IOC_SET_OUTPUT");
                }
                keep_open.push(fd);
            }
            rings.push(ring);
        }

        let shared = Arc::new(Mutex::new(Batch::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let (s2, st2) = (shared.clone(), stop.clone());
        let thread = std::thread::Builder::new()
            .name("iowho-trace".into())
            .spawn(move || {
                let _keep_open = keep_open;
                reader_loop(rings, bio, dirty, s2, st2);
            })?;
        Ok(Tracer {
            shared,
            stop,
            thread: Some(thread),
            has_dirty,
        })
    }

    pub fn take(&self) -> Batch {
        std::mem::take(&mut *self.shared.lock().unwrap())
    }
}

impl Drop for Tracer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Data pages per CPU ring (must be a power of two): 256 KiB with 4 KiB pages.
const RING_PAGES: usize = 64;

fn page_size() -> usize {
    // SAFETY: sysconf has no memory side effects.
    let p = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if p > 0 { p as usize } else { 4096 }
}

pub fn tracefs_root() -> Result<PathBuf> {
    for p in ["/sys/kernel/tracing", "/sys/kernel/debug/tracing"] {
        let p = Path::new(p);
        if p.join("events/block").is_dir() {
            return Ok(p.to_path_buf());
        }
    }
    bail!(
        "tracefs is not readable (need root; if it is not mounted: \
         mount -t tracefs nodev /sys/kernel/tracing)"
    )
}

/// Field offsets from a tracepoint's `format` file.
#[derive(Debug)]
struct Format {
    id: u16,
    fields: HashMap<String, (usize, usize)>,
}

impl Format {
    fn load(root: &Path, system: &str, name: &str) -> Result<Format> {
        let dir = root.join("events").join(system).join(name);
        let id = fs::read_to_string(dir.join("id"))
            .with_context(|| format!("reading {}", dir.join("id").display()))?
            .trim()
            .parse()?;
        let text = fs::read_to_string(dir.join("format"))?;
        Ok(Format {
            id,
            fields: parse_format(&text),
        })
    }

    fn field(&self, name: &str) -> Result<(usize, usize)> {
        self.fields
            .get(name)
            .copied()
            .with_context(|| format!("tracepoint has no field {name}"))
    }
}

fn parse_format(text: &str) -> HashMap<String, (usize, usize)> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("field:") else {
            continue;
        };
        let mut parts = rest.split(';').map(str::trim);
        let decl = parts.next().unwrap_or_default();
        let mut offset = None;
        let mut size = None;
        for p in parts {
            if let Some(v) = p.strip_prefix("offset:") {
                offset = v.parse().ok();
            } else if let Some(v) = p.strip_prefix("size:") {
                size = v.parse().ok();
            }
        }
        let name = decl.rsplit(' ').next().unwrap_or_default();
        let name = name.split('[').next().unwrap_or_default();
        if let (Some(o), Some(s)) = (offset, size) {
            out.insert(name.to_string(), (o, s));
        }
    }
    out
}

struct BioFmt {
    id: u16,
    name: &'static str,
    dev: usize,
    nr_sector: usize,
    rwbs: (usize, usize),
}

impl BioFmt {
    fn load(root: &Path) -> Result<Self> {
        let mut last_err = None;
        // block_bio_queue fires in the submitter's context; block_io_start is
        // the closest equivalent if a kernel ever drops it.
        for name in ["block_bio_queue", "block_io_start"] {
            match Format::load(root, "block", name) {
                Ok(f) => {
                    return Ok(BioFmt {
                        id: f.id,
                        name,
                        dev: f.field("dev")?.0,
                        nr_sector: f.field("nr_sector")?.0,
                        rwbs: f.field("rwbs")?,
                    });
                }
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap())
    }
}

struct DirtyFmt {
    id: u16,
    name: &'static str,
    bdi: (usize, usize),
}

impl DirtyFmt {
    fn load(root: &Path) -> Result<Self> {
        let mut last_err = None;
        for name in ["writeback_dirty_folio", "writeback_dirty_page"] {
            match Format::load(root, "writeback", name) {
                Ok(f) => {
                    return Ok(DirtyFmt {
                        id: f.id,
                        name,
                        bdi: f.field("name")?,
                    });
                }
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap())
    }
}

fn online_cpus() -> Result<Vec<i32>> {
    let s = fs::read_to_string("/sys/devices/system/cpu/online")?;
    parse_cpu_list(s.trim())
}

fn parse_cpu_list(s: &str) -> Result<Vec<i32>> {
    let mut out = vec![];
    for part in s.split(',').filter(|p| !p.is_empty()) {
        match part.split_once('-') {
            Some((a, b)) => out.extend(a.parse::<i32>()?..=b.parse::<i32>()?),
            None => out.push(part.parse()?),
        }
    }
    Ok(out)
}

fn open_tracepoint(id: u64, cpu: i32, watermark_bytes: u32) -> io::Result<OwnedFd> {
    // SAFETY: perf_event_attr is plain old data; all-zero is a valid start.
    let mut attr: sys::bindings::perf_event_attr = unsafe { std::mem::zeroed() };
    attr.type_ = sys::bindings::PERF_TYPE_TRACEPOINT;
    attr.size = size_of::<sys::bindings::perf_event_attr>() as u32;
    attr.config = id;
    attr.__bindgen_anon_1.sample_period = 1;
    attr.sample_type = (sys::bindings::PERF_SAMPLE_TID | sys::bindings::PERF_SAMPLE_RAW) as u64;
    if watermark_bytes > 0 {
        attr.set_watermark(1);
        attr.__bindgen_anon_2.wakeup_watermark = watermark_bytes;
    }
    // SAFETY: attr is initialised; pid -1 with a cpu means every task on it.
    let fd = unsafe {
        sys::perf_event_open(
            &mut attr,
            -1,
            cpu,
            -1,
            sys::bindings::PERF_FLAG_FD_CLOEXEC as _,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a fresh descriptor nobody else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

struct Ring {
    fd: OwnedFd,
    base: *mut u8,
    len: usize,
    page: usize,
    data_size: u64,
    scratch: Vec<u8>,
}

// The mapping is only ever touched by the reader thread that owns the Ring.
unsafe impl Send for Ring {}

impl Ring {
    fn map(fd: OwnedFd, page: usize) -> Result<Ring> {
        let len = (RING_PAGES + 1) * page;
        // SAFETY: mapping a perf event fd as documented in perf_event_open(2).
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(io::Error::last_os_error()).context("mmap of the perf ring buffer");
        }
        Ok(Ring {
            fd,
            base: base.cast(),
            len,
            page,
            data_size: (RING_PAGES * page) as u64,
            scratch: Vec::with_capacity(512),
        })
    }

    /// Hand every complete record in the ring to `f`, then release the space.
    fn drain(&mut self, mut f: impl FnMut(&[u8])) {
        let meta = self.base.cast::<sys::bindings::perf_event_mmap_page>();
        // SAFETY: meta points at the mapped control page; data_head/data_tail
        // are accessed with volatile operations and the fences perf requires.
        unsafe {
            let head = std::ptr::read_volatile(&raw const (*meta).data_head);
            fence(Ordering::Acquire);
            let mut tail = std::ptr::read_volatile(&raw const (*meta).data_tail);
            let data = self.base.add(self.page);
            while head.wrapping_sub(tail) >= 8 {
                let mut hdr = [0u8; 8];
                self.copy_out(data, tail, &mut hdr);
                let size = u16::from_ne_bytes([hdr[6], hdr[7]]) as u64;
                if size < 8 || head.wrapping_sub(tail) < size {
                    break;
                }
                let mut rec = std::mem::take(&mut self.scratch);
                rec.resize(size as usize, 0);
                self.copy_out(data, tail, &mut rec);
                f(&rec);
                self.scratch = rec;
                tail = tail.wrapping_add(size);
            }
            fence(Ordering::SeqCst);
            std::ptr::write_volatile(&raw mut (*meta).data_tail, tail);
        }
    }

    /// Copy `out.len()` bytes starting at ring position `pos`, across the wrap.
    unsafe fn copy_out(&self, data: *const u8, pos: u64, out: &mut [u8]) {
        let start = (pos % self.data_size) as usize;
        let first = out.len().min(self.data_size as usize - start);
        // SAFETY: both ranges lie inside the mapped data area.
        unsafe {
            std::ptr::copy_nonoverlapping(data.add(start), out.as_mut_ptr(), first);
            if first < out.len() {
                std::ptr::copy_nonoverlapping(data, out.as_mut_ptr().add(first), out.len() - first);
            }
        }
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        // SAFETY: base/len are exactly what mmap returned.
        unsafe { libc::munmap(self.base.cast(), self.len) };
    }
}

fn reader_loop(
    mut rings: Vec<Ring>,
    bio: BioFmt,
    dirty: Option<DirtyFmt>,
    shared: Arc<Mutex<Batch>>,
    stop: Arc<AtomicBool>,
) {
    let mut pfds: Vec<libc::pollfd> = rings
        .iter()
        .map(|r| libc::pollfd {
            fd: r.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    while !stop.load(Ordering::Relaxed) {
        // SAFETY: pfds is a valid array of pollfd for the call's duration.
        unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, 200) };
        let mut batch = shared.lock().unwrap();
        for ring in rings.iter_mut() {
            ring.drain(|rec| handle_record(rec, &bio, dirty.as_ref(), &mut batch));
        }
    }
}

fn handle_record(rec: &[u8], bio: &BioFmt, dirty: Option<&DirtyFmt>, batch: &mut Batch) {
    let ty = u32::from_ne_bytes(rec[0..4].try_into().unwrap());
    match ty {
        sys::bindings::PERF_RECORD_SAMPLE => {
            if rec.len() < 20 {
                return;
            }
            let pid = u32::from_ne_bytes(rec[8..12].try_into().unwrap());
            let tid = u32::from_ne_bytes(rec[12..16].try_into().unwrap());
            let raw_len = u32::from_ne_bytes(rec[16..20].try_into().unwrap()) as usize;
            let Some(raw) = rec.get(20..20 + raw_len) else {
                return;
            };
            if raw.len() < 2 {
                return;
            }
            let common_type = u16::from_ne_bytes([raw[0], raw[1]]);
            if common_type == bio.id {
                if let Some((dev, bytes, is_write)) = decode_bio(raw, bio) {
                    let t = batch.tasks.entry(tid).or_default();
                    t.tgid = pid;
                    let d = t.devs.entry(Key::Block(dev)).or_default();
                    if is_write {
                        d.write += bytes;
                    } else {
                        d.read += bytes;
                    }
                }
            } else if let Some(df) = dirty
                && common_type == df.id
            {
                let (off, size) = df.bdi;
                let Some(name) = raw.get(off..off + size.min(32)) else {
                    return;
                };
                let mut key = [0u8; 32];
                key[..name.len()].copy_from_slice(name);
                let t = batch.tasks.entry(tid).or_default();
                t.tgid = pid;
                t.devs.entry(Key::Bdi(key)).or_default().dirtied += 1;
            }
        }
        sys::bindings::PERF_RECORD_LOST => {
            if let Some(b) = rec.get(16..24) {
                batch.lost += u64::from_ne_bytes(b.try_into().unwrap());
            }
        }
        _ => {}
    }
}

/// (kernel dev_t, bytes, is_write) for a read or write bio; None for flushes,
/// discards and the like.
fn decode_bio(raw: &[u8], f: &BioFmt) -> Option<(u32, u64, bool)> {
    let dev = u32::from_ne_bytes(raw.get(f.dev..f.dev + 4)?.try_into().ok()?);
    let nr = u32::from_ne_bytes(raw.get(f.nr_sector..f.nr_sector + 4)?.try_into().ok()?);
    let rwbs = raw.get(f.rwbs.0..f.rwbs.0 + f.rwbs.1)?;
    let is_write = classify_rwbs(rwbs)?;
    Some((dev, nr as u64 * 512, is_write))
}

/// The op letter of an rwbs string, after an optional leading `F` (preflush):
/// `R...` is a read, `W...` a write. Discards, flushes and others are skipped.
fn classify_rwbs(rwbs: &[u8]) -> Option<bool> {
    let s = match rwbs {
        [b'F', rest @ ..] if matches!(rest.first(), Some(b'R' | b'W' | b'D' | b'F' | b'N')) => rest,
        s => s,
    };
    match s.first()? {
        b'R' => Some(false),
        b'W' => Some(true),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BIO_FORMAT: &str = "name: block_bio_queue
ID: 1234
format:
\tfield:unsigned short common_type;\toffset:0;\tsize:2;\tsigned:0;
\tfield:unsigned char common_flags;\toffset:2;\tsize:1;\tsigned:0;
\tfield:unsigned char common_preempt_count;\toffset:3;\tsize:1;\tsigned:0;
\tfield:int common_pid;\toffset:4;\tsize:4;\tsigned:1;

\tfield:dev_t dev;\toffset:8;\tsize:4;\tsigned:0;
\tfield:sector_t sector;\toffset:16;\tsize:8;\tsigned:0;
\tfield:unsigned int nr_sector;\toffset:24;\tsize:4;\tsigned:0;
\tfield:char rwbs[10];\toffset:28;\tsize:10;\tsigned:0;
\tfield:char comm[16];\toffset:38;\tsize:16;\tsigned:0;
";

    #[test]
    fn format_parsing() {
        let f = parse_format(BIO_FORMAT);
        assert_eq!(f["dev"], (8, 4));
        assert_eq!(f["nr_sector"], (24, 4));
        assert_eq!(f["rwbs"], (28, 10));
        assert_eq!(f["common_type"], (0, 2));
    }

    #[test]
    fn rwbs() {
        assert_eq!(classify_rwbs(b"R\0\0"), Some(false));
        assert_eq!(classify_rwbs(b"RA"), Some(false));
        assert_eq!(classify_rwbs(b"WS"), Some(true));
        assert_eq!(classify_rwbs(b"FWFS"), Some(true));
        assert_eq!(classify_rwbs(b"FF"), None);
        assert_eq!(classify_rwbs(b"D"), None);
        assert_eq!(classify_rwbs(b"N"), None);
    }

    #[test]
    fn decode_a_bio_sample() {
        let fields = parse_format(BIO_FORMAT);
        let f = BioFmt {
            id: 1234,
            name: "block_bio_queue",
            dev: fields["dev"].0,
            nr_sector: fields["nr_sector"].0,
            rwbs: fields["rwbs"],
        };
        let mut raw = vec![0u8; 56];
        raw[0..2].copy_from_slice(&1234u16.to_ne_bytes());
        raw[8..12].copy_from_slice(&((259u32 << 20) | 5).to_ne_bytes());
        raw[24..28].copy_from_slice(&8u32.to_ne_bytes());
        raw[28..30].copy_from_slice(b"WS");
        assert_eq!(decode_bio(&raw, &f), Some(((259 << 20) | 5, 4096, true)));
    }

    #[test]
    fn cpu_lists() {
        assert_eq!(
            parse_cpu_list("0-3,6,8-9").unwrap(),
            vec![0, 1, 2, 3, 6, 8, 9]
        );
        assert_eq!(parse_cpu_list("0").unwrap(), vec![0]);
    }
}
