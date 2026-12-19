//! Block device topology: which physical drives a device number, a writeback
//! (bdi) name or a user-supplied path lands on.
//!
//! A "drive" is a whole block device with no `slaves/`: nvme0n1, sda, a loop
//! device. Partitions resolve to their disk, and stacked devices (device
//! mapper, md RAID) resolve to every drive underneath them.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

pub type DevNum = (u32, u32);

/// Split a kernel-internal dev_t (as tracepoints record it: 12-bit major,
/// 20-bit minor) into major and minor.
pub fn kernel_dev(dev: u32) -> DevNum {
    (dev >> 20, dev & 0xf_ffff)
}

fn user_dev(dev: u64) -> DevNum {
    (libc::major(dev), libc::minor(dev))
}

#[derive(Debug, Clone)]
struct Mount {
    fstype: String,
    source: String,
    mountpoint: String,
}

pub struct Topology {
    dev_cache: HashMap<DevNum, Vec<String>>,
    bdi_cache: HashMap<String, Vec<String>>,
    mounts: HashMap<DevNum, Mount>,
    built: Instant,
}

const REFRESH: Duration = Duration::from_secs(10);

impl Topology {
    pub fn new() -> Self {
        Topology {
            dev_cache: HashMap::new(),
            bdi_cache: HashMap::new(),
            mounts: read_mounts(),
            built: Instant::now(),
        }
    }

    /// Forget cached answers now and then, so hot-plugged drives, new device
    /// mapper targets and new mounts are picked up.
    pub fn refresh_if_stale(&mut self) {
        if self.built.elapsed() >= REFRESH {
            *self = Topology::new();
        }
    }

    /// The drives under a block device number. Devices that are not block
    /// devices (NFS, FUSE, tmpfs...) get one pseudo-drive named after the mount.
    pub fn drives_for_dev(&mut self, dev: DevNum) -> Vec<String> {
        if let Some(v) = self.dev_cache.get(&dev) {
            return v.clone();
        }
        let v = match fs::canonicalize(format!("/sys/dev/block/{}:{}", dev.0, dev.1)) {
            Ok(p) => leaves_of(&p, 0),
            Err(_) => vec![self.nonblock_label(dev)],
        };
        self.dev_cache.insert(dev, v.clone());
        v
    }

    /// The drives behind a backing-device-info name, as the writeback
    /// tracepoints report it: `MAJ:MIN` for block-backed filesystems,
    /// `btrfs-N` for btrfs.
    pub fn drives_for_bdi(&mut self, name: &str) -> Vec<String> {
        if let Some(v) = self.bdi_cache.get(name) {
            return v.clone();
        }
        let v = if let Some(dev) = parse_majmin(name) {
            self.drives_for_dev(dev)
        } else if let Some(v) = btrfs_bdi_drives(name) {
            v
        } else {
            vec![name.to_string()]
        };
        self.bdi_cache.insert(name.to_string(), v.clone());
        v
    }

    fn nonblock_label(&self, dev: DevNum) -> String {
        match self.mounts.get(&dev) {
            Some(m) if m.source != "none" && !m.source.is_empty() => {
                format!("{}:{}", m.fstype, m.source)
            }
            Some(m) => format!("{}:{}", m.fstype, m.mountpoint),
            None => format!("{}:{}", dev.0, dev.1),
        }
    }

    /// Resolve one `--drive` argument to drive names.
    pub fn resolve_arg(&mut self, arg: &str) -> Result<Vec<String>> {
        if let Some(dev) = parse_majmin(arg) {
            return Ok(self.drives_for_dev(dev));
        }
        let sys = Path::new("/sys/class/block").join(arg);
        if !arg.contains('/') && sys.exists() {
            return Ok(leaves_of(&fs::canonicalize(&sys)?, 0));
        }
        let path = Path::new(arg);
        let Ok(meta) = fs::metadata(path) else {
            bail!(
                "{arg:?} is not a drive, a block device or an existing path; drives here: {} \
                 (see --list-drives)",
                list_drives()
                    .iter()
                    .map(|d| d.name.as_str())
                    .filter(|n| !n.starts_with("loop"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        };
        if meta.file_type().is_block_device() {
            return Ok(self.drives_for_dev(user_dev(meta.rdev())));
        }
        // A path on a filesystem: the device it lives on.
        let dev = user_dev(meta.dev());
        if Path::new(&format!("/sys/dev/block/{}:{}", dev.0, dev.1)).exists() {
            return Ok(self.drives_for_dev(dev));
        }
        // Filesystems with anonymous device numbers (btrfs, overlayfs on top of
        // one): follow the mount's source if it is a device.
        if let Some(m) = self.mounts.get(&dev).cloned() {
            if m.source.starts_with("/dev/") && m.source != arg {
                return self.resolve_arg(&m.source);
            }
            if m.fstype == "btrfs" {
                let found = btrfs_drives_for_mount(&m.mountpoint);
                if !found.is_empty() {
                    return Ok(found);
                }
            }
        }
        Ok(vec![self.nonblock_label(dev)])
    }
}

fn parse_majmin(s: &str) -> Option<DevNum> {
    let (a, b) = s.split_once(':')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

/// Walk a sysfs block device directory down to the drives it is built on.
fn leaves_of(sysdir: &Path, depth: u32) -> Vec<String> {
    if depth > 16 {
        return vec![];
    }
    if sysdir.join("partition").exists()
        && let Some(parent) = sysdir.parent()
    {
        return leaves_of(parent, depth + 1);
    }
    let mut out = vec![];
    if let Ok(rd) = fs::read_dir(sysdir.join("slaves")) {
        let mut slaves: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        slaves.sort();
        for s in slaves {
            if let Ok(p) = fs::canonicalize(&s) {
                for d in leaves_of(&p, depth + 1) {
                    if !out.contains(&d) {
                        out.push(d);
                    }
                }
            }
        }
    }
    if out.is_empty()
        && let Some(name) = sysdir.file_name().and_then(|n| n.to_str())
    {
        out.push(name.to_string());
    }
    out
}

fn btrfs_fs_dirs() -> Vec<PathBuf> {
    fs::read_dir("/sys/fs/btrfs")
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.join("devices").is_dir())
                .collect()
        })
        .unwrap_or_default()
}

fn btrfs_members(fsdir: &Path) -> Vec<String> {
    let mut out = vec![];
    if let Ok(rd) = fs::read_dir(fsdir.join("devices")) {
        for e in rd.flatten() {
            if let Ok(p) = fs::canonicalize(e.path()) {
                for d in leaves_of(&p, 0) {
                    if !out.contains(&d) {
                        out.push(d);
                    }
                }
            }
        }
    }
    out.sort();
    out
}

fn btrfs_bdi_drives(bdi: &str) -> Option<Vec<String>> {
    for fsdir in btrfs_fs_dirs() {
        let link = fs::read_link(fsdir.join("bdi")).ok()?;
        if link.file_name().and_then(|n| n.to_str()) == Some(bdi) {
            return Some(btrfs_members(&fsdir));
        }
    }
    None
}

fn btrfs_drives_for_mount(mountpoint: &str) -> Vec<String> {
    // The filesystem UUID of a mounted btrfs is the name of its /sys/fs/btrfs
    // directory; find it through the mount's source device instead of an
    // ioctl, by matching any member's drive.
    let Ok(out) = std::process::Command::new("findmnt")
        .args(["-no", "UUID", mountpoint])
        .output()
    else {
        return vec![];
    };
    let uuid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if uuid.is_empty() {
        return vec![];
    }
    btrfs_members(&Path::new("/sys/fs/btrfs").join(uuid))
}

fn read_mounts() -> HashMap<DevNum, Mount> {
    let mut out = HashMap::new();
    let Ok(s) = fs::read_to_string("/proc/self/mountinfo") else {
        return out;
    };
    for line in s.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let l: Vec<&str> = left.split(' ').collect();
        let r: Vec<&str> = right.split(' ').collect();
        if l.len() < 5 || r.len() < 2 {
            continue;
        }
        let Some(dev) = parse_majmin(l[2]) else {
            continue;
        };
        out.entry(dev).or_insert_with(|| Mount {
            fstype: r[0].to_string(),
            source: unescape_mount(r[1]),
            mountpoint: unescape_mount(l[4]),
        });
    }
    out
}

/// mountinfo escapes space, tab, newline and backslash as octal.
fn unescape_mount(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            let v = (b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0');
            out.push(v);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[derive(Debug, Clone)]
pub struct DriveInfo {
    pub name: String,
    pub model: String,
    pub size_bytes: u64,
}

fn is_drive(name: &str) -> bool {
    let slaves = Path::new("/sys/block").join(name).join("slaves");
    fs::read_dir(slaves)
        .map(|mut rd| rd.next().is_none())
        .unwrap_or(true)
}

/// Every drive (leaf whole-disk block device) on the system, loop devices with
/// no backing file left out.
pub fn list_drives() -> Vec<DriveInfo> {
    let mut out = vec![];
    let Ok(rd) = fs::read_dir("/sys/block") else {
        return out;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !is_drive(&name) {
            continue;
        }
        let base = Path::new("/sys/block").join(&name);
        let sectors: u64 = fs::read_to_string(base.join("size"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        if sectors == 0 {
            continue;
        }
        let model = fs::read_to_string(base.join("device/model"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        out.push(DriveInfo {
            name,
            model,
            size_bytes: sectors * 512,
        });
    }
    out.sort_by_key(|a| natural_key(&a.name));
    out
}

/// Sort `sda < sdb < sdaa` and `loop2 < loop10` (shorter prefixes first).
pub fn natural_key(s: &str) -> (usize, String, u64) {
    let digits_at = s.find(|c: char| c.is_ascii_digit()).unwrap_or(s.len());
    let (alpha, num) = s.split_at(digits_at);
    let n = num
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .unwrap_or(0);
    (alpha.len(), alpha.to_string(), n)
}

/// Cumulative per-drive counters from /proc/diskstats.
#[derive(Debug, Clone, Copy, Default)]
pub struct DiskStat {
    pub reads: u64,
    pub sectors_read: u64,
    pub writes: u64,
    pub sectors_written: u64,
    pub io_ticks_ms: u64,
}

pub fn read_diskstats() -> BTreeMap<String, DiskStat> {
    let mut out = BTreeMap::new();
    let Ok(s) = fs::read_to_string("/proc/diskstats") else {
        return out;
    };
    for line in s.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 14 {
            continue;
        }
        let name = f[2];
        if !Path::new("/sys/block").join(name).exists() || !is_drive(name) {
            continue;
        }
        let n = |i: usize| f[i].parse::<u64>().unwrap_or(0);
        out.insert(
            name.to_string(),
            DiskStat {
                reads: n(3),
                sectors_read: n(5),
                writes: n(7),
                sectors_written: n(9),
                io_ticks_ms: n(12),
            },
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_dev_split() {
        assert_eq!(kernel_dev((259 << 20) | 5), (259, 5));
        assert_eq!(kernel_dev((8 << 20) | 16), (8, 16));
    }

    #[test]
    fn majmin() {
        assert_eq!(parse_majmin("259:0"), Some((259, 0)));
        assert_eq!(parse_majmin("btrfs-1"), None);
        assert_eq!(parse_majmin("/dev/sda"), None);
    }

    #[test]
    fn unescape() {
        assert_eq!(unescape_mount(r"/mnt/my\040disk"), "/mnt/my disk");
        assert_eq!(unescape_mount("/plain"), "/plain");
    }

    #[test]
    fn natural_sort() {
        let mut v = vec!["sdaa", "sdb", "loop10", "loop2", "sda", "nvme0n1"];
        v.sort_by_key(|s| natural_key(s));
        assert_eq!(v, ["sda", "sdb", "loop2", "loop10", "nvme0n1", "sdaa"]);
    }

    #[test]
    fn root_filesystem_resolves_to_a_drive() {
        let mut t = Topology::new();
        let drives = t.resolve_arg("/").unwrap();
        assert!(!drives.is_empty());
    }
}
