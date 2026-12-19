# iowho

A per-process disk I/O monitor for Linux, like `iotop`, that also shows **which
drives** each process is actually hitting, and can be limited to one or more
drives.

```
Total DISK READ:     4.10 M/s | Total DISK WRITE:   120.00 M/s
Actual DISK READ:    4.12 M/s | Actual DISK WRITE:  118.41 M/s
DRIVE             READ        WRITE      R/s      W/s    UTIL
nvme0n1       4.12 M/s    96.20 M/s     31.0    812.0  38.10 %  ████████
sdb           0.00 B/s    22.21 M/s      0.0    177.0  71.00 %  ██████████████
    PID  PRIO USER      DISK READ   DISK WRITE  SWAPIN     IO>   DRIVES                     COMMAND
  48211  be/4 postgres   4.10 M/s    96.00 M/s  0.00 %  41.20 %  nvme0n1 r4.1M w96M        postgres: checkpointer
  50117  be/4 root       0.00 B/s    24.00 M/s  0.00 %   0.00 %  sdb w24M                   rsync -a /data /backup
```

## Usage

```
sudo iowho                      # interactive, all drives
sudo iowho -D nvme0n1           # only I/O that lands on nvme0n1
sudo iowho -D sda,sdb -o -P     # two drives, only active processes
sudo iowho -D /var/lib/docker   # whatever drive(s) that path lives on
sudo iowho -b -n 5 -o           # batch: 5 reports, then exit
iowho --list-drives             # the drives on this machine (no root needed)
iowho --list-drives -D /home    # what a --drive argument resolves to
```

`-D/--drive` takes a drive name, a partition, a `/dev` path or symlink
(`/dev/mapper/...`, `/dev/disk/by-id/...`), a `MAJ:MIN` number, or any path on
a mounted filesystem. Partitions resolve to their drive, and device mapper or md
RAID devices resolve to every drive under them.

The iotop options are all there: `-o -b -n -d -p -u -P -a -k -t -q`. So are its
keys: `←/→` sort column, `r` reverse, `o` only active, `p` processes, `a`
accumulated, `i` ionice the selected row, `q` quit. iowho adds `d` to change
the drive filter while it runs, and `h` for help.

## How it works

| What | Source |
| --- | --- |
| DISK READ, DISK WRITE, SWAPIN, IO> | taskstats netlink, as iotop |
| DRIVES column | `block:block_bio_queue` and `writeback:writeback_dirty_folio` tracepoints, read through perf ring buffers |
| Drive table, "Actual" line | `/proc/diskstats` |

Reads are attributed exactly: the block layer records which device each bio
went to and which task submitted it. Writes are harder, because buffered
writes reach the disk later, from a kernel flusher thread. iowho keeps iotop's
meaning for DISK WRITE (bytes the task dirtied or wrote directly). It splits
those bytes across drives by where the task's dirtied pages and block-layer
writes went. Flusher threads (`kworker/...flush`, `jbd2`) show the writes
they actually issue. I/O that no trace event explains (NFS, FUSE, a dropped
event) appears under `?`, or under the mount's name.

No eBPF toolchain is needed: the tracepoints are read with plain
`perf_event_open`.

## Requirements

- Linux with taskstats (`CONFIG_TASKSTATS`, `CONFIG_TASK_IO_ACCOUNTING`) and
  tracefs. Every mainstream distribution kernel has both.
- Root, or `CAP_NET_ADMIN` plus `CAP_PERFMON` plus read access to tracefs.
- For SWAPIN and IO>: `sysctl kernel.task_delayacct=1`, as with iotop.

## Build

```
cargo build --release
sudo ./target/release/iowho
```

## License

MIT or Apache-2.0, at your option.
