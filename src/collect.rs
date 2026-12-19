//! Turns raw counters into the rows iowho shows: per thread or per process,
//! per interval or accumulated, with each row's I/O split across drives.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::Instant;

use anyhow::{Context, Result, anyhow};

use crate::devices::{self, DiskStat, Topology};
use crate::procfs::{self, Users};
use crate::taskstats::{TaskIo, Taskstats};
use crate::trace::{Batch, Key, Tracer};

/// Name used for I/O a task did that could not be tied to a drive.
pub const UNKNOWN_DRIVE: &str = "?";

#[derive(Debug, Clone)]
pub struct DriveShare {
    pub drive: String,
    /// Bytes per second, or accumulated bytes in accumulated mode.
    pub read: f64,
    pub write: f64,
}

#[derive(Debug, Clone)]
pub struct Row {
    /// TID in thread mode, PID in process mode.
    pub id: u32,
    pub prio: String,
    pub user: String,
    pub read: f64,
    pub write: f64,
    /// Percent of the interval spent waiting on swap-in / block I/O.
    pub swapin: f64,
    pub io: f64,
    /// Largest share first.
    pub drives: Vec<DriveShare>,
    pub command: String,
}

impl Row {
    pub fn is_active(&self) -> bool {
        self.read > 0.0
            || self.write > 0.0
            || self.swapin > 0.0
            || self.io > 0.0
            || !self.drives.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct DriveRow {
    pub name: String,
    pub read: f64,
    pub write: f64,
    pub read_iops: f64,
    pub write_iops: f64,
    /// Percent of the interval the drive had I/O in flight.
    pub util: f64,
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub rows: Vec<Row>,
    /// Sum over the shown tasks (iotop's "Total").
    pub total_read: f64,
    pub total_write: f64,
    /// What the drives themselves did (iotop's "Actual"), from /proc/diskstats.
    pub actual_read: f64,
    pub actual_write: f64,
    pub drives: Vec<DriveRow>,
    pub lost_events: u64,
    pub accumulated: bool,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub processes: bool,
    pub accumulated: bool,
    pub only: bool,
    pub pids: HashSet<u32>,
    pub uids: HashSet<u32>,
    /// Drives to restrict to; empty means all.
    pub drives: BTreeSet<String>,
}

/// Per-thread counters for one interval, in bytes and nanoseconds.
#[derive(Debug, Clone, Default)]
struct Delta {
    read: f64,
    write: f64,
    swapin_ns: f64,
    blkio_ns: f64,
    drives: BTreeMap<String, (f64, f64)>,
}

impl Delta {
    fn add(&mut self, o: &Delta) {
        self.read += o.read;
        self.write += o.write;
        self.swapin_ns += o.swapin_ns;
        self.blkio_ns += o.blkio_ns;
        for (k, (r, w)) in &o.drives {
            let e = self.drives.entry(k.clone()).or_default();
            e.0 += r;
            e.1 += w;
        }
    }
}

pub struct Collector {
    ts: Taskstats,
    tracer: Option<Tracer>,
    pub topo: Topology,
    users: Users,
    prev: HashMap<u32, TaskIo>,
    accum: HashMap<u32, Delta>,
    commands: HashMap<u32, String>,
    prev_disk: BTreeMap<String, DiskStat>,
    last: Instant,
    started: Instant,
    page_size: f64,
    pub warnings: Vec<String>,
}

impl Collector {
    pub fn new(trace: bool) -> Result<Self> {
        let needs_root = |e: anyhow::Error| {
            if e.chain().any(|c| {
                c.downcast_ref::<std::io::Error>()
                    .and_then(|io| io.raw_os_error())
                    == Some(libc::EPERM)
            }) {
                anyhow!("{e:#}\niowho needs root (or CAP_NET_ADMIN) to read taskstats; try sudo")
            } else {
                e
            }
        };
        let mut ts = Taskstats::open().map_err(needs_root)?;
        // Resolving the family works for anyone; querying a task does not.
        ts.get(std::process::id())
            .context("querying taskstats for iowho itself")
            .map_err(needs_root)?;
        let mut warnings = vec![];
        let tracer = if trace {
            match Tracer::start() {
                Ok(t) => {
                    if !t.has_dirty {
                        warnings.push(
                            "writeback tracepoint unavailable: buffered writes are only \
                             attributed when flushed"
                                .into(),
                        );
                    }
                    Some(t)
                }
                Err(e) => {
                    warnings.push(format!("no per-drive attribution: {e:#}"));
                    None
                }
            }
        } else {
            None
        };
        if procfs::delayacct_enabled() == Some(false) {
            warnings.push(
                "SWAPIN and IO> need delay accounting: sysctl kernel.task_delayacct=1".into(),
            );
        }
        // SAFETY: sysconf has no memory side effects.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as f64;
        let now = Instant::now();
        Ok(Collector {
            ts,
            tracer,
            topo: Topology::new(),
            users: Users::default(),
            prev: HashMap::new(),
            accum: HashMap::new(),
            commands: HashMap::new(),
            prev_disk: devices::read_diskstats(),
            last: now,
            started: now,
            page_size: page,
            warnings,
        })
    }

    pub fn tracing(&self) -> bool {
        self.tracer.is_some()
    }

    /// Clear accumulated totals (when the user toggles accumulated mode).
    pub fn reset_accumulated(&mut self) {
        self.accum.clear();
        self.started = Instant::now();
    }

    pub fn sample(&mut self, opts: &Options) -> Snapshot {
        let now = Instant::now();
        let secs = now.duration_since(self.last).as_secs_f64().max(1e-3);
        self.last = now;
        self.topo.refresh_if_stale();

        let batch = self.tracer.as_ref().map(Tracer::take).unwrap_or_default();
        let lost = batch.lost;
        let mut traced = self.resolve_trace(batch);

        // Per-thread deltas.
        let tasks = procfs::list_tasks();
        let mut seen = HashSet::with_capacity(tasks.len());
        let mut live_tgids = HashSet::new();
        let mut per_thread: Vec<(u32, u32, u32, Delta)> = Vec::with_capacity(tasks.len());
        for (tgid, tid) in tasks {
            if !opts.pids.is_empty() && !opts.pids.contains(&tid) && !opts.pids.contains(&tgid) {
                continue;
            }
            let Ok(Some(io)) = self.ts.get(tid) else {
                continue;
            };
            if !opts.uids.is_empty() && !opts.uids.contains(&io.uid) {
                continue;
            }
            seen.insert(tid);
            live_tgids.insert(tgid);
            let prev = self.prev.insert(tid, io);
            let mut d = Delta::default();
            if let Some(p) = prev {
                // iotop subtracts truncated writes from the write column.
                let w = io.write_bytes.saturating_sub(io.cancelled_write_bytes);
                let pw = p.write_bytes.saturating_sub(p.cancelled_write_bytes);
                d.read = io.read_bytes.saturating_sub(p.read_bytes) as f64;
                d.write = w.saturating_sub(pw) as f64;
                d.swapin_ns = io.swapin_delay_ns.saturating_sub(p.swapin_delay_ns) as f64;
                d.blkio_ns = io.blkio_delay_ns.saturating_sub(p.blkio_delay_ns) as f64;
            }
            let dev_io = traced.remove(&tid).unwrap_or_default();
            d.drives = attribute(&d, &dev_io, self.page_size);
            per_thread.push((tgid, tid, io.uid, d));
        }
        self.prev.retain(|tid, _| seen.contains(tid));
        self.commands.retain(|tgid, _| live_tgids.contains(tgid));

        // Group into rows.
        let mut groups: BTreeMap<u32, (u32, u32, Delta)> = BTreeMap::new(); // id -> (tgid, uid, delta)
        for (tgid, tid, uid, d) in per_thread {
            let id = if opts.processes { tgid } else { tid };
            let e = groups
                .entry(id)
                .or_insert_with(|| (tgid, uid, Delta::default()));
            e.2.add(&d);
        }

        let elapsed_total = now.duration_since(self.started).as_secs_f64().max(1e-3);
        if opts.accumulated {
            self.accum.retain(|id, _| groups.contains_key(id));
        }
        let mut snap = Snapshot {
            accumulated: opts.accumulated,
            lost_events: lost,
            ..Default::default()
        };
        for (id, (tgid, uid, d)) in groups {
            let (shown, time_base, rate_div) = if opts.accumulated {
                let a = self.accum.entry(id).or_default();
                a.add(&d);
                (a.clone(), elapsed_total, 1.0)
            } else {
                (d, secs, secs)
            };
            let mut drives: Vec<DriveShare> = shown
                .drives
                .iter()
                .filter(|(name, _)| opts.drives.is_empty() || opts.drives.contains(*name))
                .map(|(name, (r, w))| DriveShare {
                    drive: name.clone(),
                    read: r / rate_div,
                    write: w / rate_div,
                })
                .filter(|s| s.read > 0.0 || s.write > 0.0)
                .collect();
            drives.sort_by(|a, b| (b.read + b.write).total_cmp(&(a.read + a.write)));
            let (read, write) = if opts.drives.is_empty() {
                (shown.read / rate_div, shown.write / rate_div)
            } else {
                // Restricted to some drives: only the I/O that landed on them.
                (
                    drives.iter().map(|s| s.read).sum(),
                    drives.iter().map(|s| s.write).sum(),
                )
            };
            if !opts.drives.is_empty() && drives.is_empty() {
                continue;
            }
            let pct = |ns: f64| (ns / (time_base * 1e9) * 100.0).min(99.99);
            let command = self.command_for(tgid, id, opts.processes);
            let row = Row {
                id,
                prio: procfs::io_priority(tgid, id),
                user: self.users.name(uid).to_string(),
                read,
                write,
                swapin: pct(shown.swapin_ns),
                io: pct(shown.blkio_ns),
                drives,
                command,
            };
            snap.total_read += row.read;
            snap.total_write += row.write;
            if opts.only && !row.is_active() {
                continue;
            }
            snap.rows.push(row);
        }

        self.fill_drive_table(&mut snap, secs, opts);
        snap
    }

    fn command_for(&mut self, tgid: u32, id: u32, processes: bool) -> String {
        let base = self
            .commands
            .entry(tgid)
            .or_insert_with(|| procfs::command(tgid))
            .clone();
        if processes || id == tgid {
            return base;
        }
        match procfs::thread_name(tgid, id) {
            Some(t) => format!("{base} [{t}]"),
            None => base,
        }
    }

    /// Resolve trace keys to drive names: tid -> drive -> (read, write, dirtied).
    fn resolve_trace(&mut self, batch: Batch) -> HashMap<u32, BTreeMap<String, (f64, f64, f64)>> {
        let mut out = HashMap::with_capacity(batch.tasks.len());
        for (tid, t) in batch.tasks {
            let mut m: BTreeMap<String, (f64, f64, f64)> = BTreeMap::new();
            for (key, io) in t.devs {
                let drives = match key {
                    Key::Block(dev) => self.topo.drives_for_dev(devices::kernel_dev(dev)),
                    Key::Bdi(name) => self.topo.drives_for_bdi(Key::bdi_name(&name)),
                };
                if drives.is_empty() {
                    continue;
                }
                // A stacked device spread over several drives: split evenly.
                let n = drives.len() as f64;
                for d in drives {
                    let e = m.entry(d).or_default();
                    e.0 += io.read as f64 / n;
                    e.1 += io.write as f64 / n;
                    e.2 += io.dirtied as f64 / n;
                }
            }
            out.insert(tid, m);
        }
        out
    }

    fn fill_drive_table(&mut self, snap: &mut Snapshot, secs: f64, opts: &Options) {
        let cur = devices::read_diskstats();
        for (name, c) in &cur {
            if !opts.drives.is_empty() && !opts.drives.contains(name) {
                continue;
            }
            let Some(p) = self.prev_disk.get(name) else {
                continue;
            };
            let row = DriveRow {
                name: name.clone(),
                read: c.sectors_read.saturating_sub(p.sectors_read) as f64 * 512.0 / secs,
                write: c.sectors_written.saturating_sub(p.sectors_written) as f64 * 512.0 / secs,
                read_iops: c.reads.saturating_sub(p.reads) as f64 / secs,
                write_iops: c.writes.saturating_sub(p.writes) as f64 / secs,
                util: (c.io_ticks_ms.saturating_sub(p.io_ticks_ms) as f64 / (secs * 10.0))
                    .min(100.0),
            };
            snap.actual_read += row.read;
            snap.actual_write += row.write;
            let selected = opts.drives.contains(name);
            if selected || row.read > 0.0 || row.write > 0.0 || row.util > 0.0 {
                snap.drives.push(row);
            }
        }
        snap.drives.sort_by_key(|a| devices::natural_key(&a.name));
        self.prev_disk = cur;
    }
}

/// Split one thread's interval I/O across drives.
///
/// Reads come straight from the block layer, which is exact. Writes follow
/// iotop's meaning (bytes the task dirtied or wrote directly, from taskstats)
/// and are split by where the task's dirtied pages and block-layer writes
/// went. A thread that wrote nothing by taskstats but issued block writes is a
/// flusher (kworker, jbd2...), and its block writes are shown as they are.
/// Any read or write that no traced event explains is put under "?".
fn attribute(
    d: &Delta,
    traced: &BTreeMap<String, (f64, f64, f64)>,
    page_size: f64,
) -> BTreeMap<String, (f64, f64)> {
    let mut out: BTreeMap<String, (f64, f64)> = BTreeMap::new();
    let block_read: f64 = traced.values().map(|v| v.0).sum();
    let weight = |v: &(f64, f64, f64)| v.1 + v.2 * page_size;
    let weight_total: f64 = traced.values().map(weight).sum();
    for (name, v) in traced {
        let read = v.0;
        let write = if d.write > 0.0 && weight_total > 0.0 {
            d.write * weight(v) / weight_total
        } else {
            v.1
        };
        if read > 0.0 || write > 0.0 {
            out.insert(name.clone(), (read, write));
        }
    }
    if d.read > 0.0 && block_read == 0.0 {
        out.entry(UNKNOWN_DRIVE.into()).or_default().0 += d.read;
    }
    if d.write > 0.0 && weight_total == 0.0 {
        out.entry(UNKNOWN_DRIVE.into()).or_default().1 += d.write;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delta(read: f64, write: f64) -> Delta {
        Delta {
            read,
            write,
            ..Default::default()
        }
    }

    #[test]
    fn buffered_writer_split_by_dirtied_pages() {
        let mut t = BTreeMap::new();
        t.insert("nvme0n1".to_string(), (0.0, 0.0, 3.0));
        t.insert("sda".to_string(), (0.0, 0.0, 1.0));
        let out = attribute(&delta(0.0, 16384.0), &t, 4096.0);
        assert_eq!(out["nvme0n1"], (0.0, 12288.0));
        assert_eq!(out["sda"], (0.0, 4096.0));
    }

    #[test]
    fn flusher_keeps_block_writes() {
        let mut t = BTreeMap::new();
        t.insert("sda".to_string(), (0.0, 1_048_576.0, 0.0));
        let out = attribute(&delta(0.0, 0.0), &t, 4096.0);
        assert_eq!(out["sda"], (0.0, 1_048_576.0));
    }

    #[test]
    fn reads_are_exact_and_unexplained_io_goes_to_unknown() {
        let mut t = BTreeMap::new();
        t.insert("sdb".to_string(), (8192.0, 0.0, 0.0));
        let out = attribute(&delta(8192.0, 4096.0), &t, 4096.0);
        assert_eq!(out["sdb"], (8192.0, 0.0));
        assert_eq!(out[UNKNOWN_DRIVE], (0.0, 4096.0));
    }
}
