//! Non-interactive output (`-b`), modelled on `iotop -b`.

use std::io::Write;
use std::time::Duration;

use anyhow::Result;

use crate::cli::Args;
use crate::collect::{Collector, Options, Snapshot};
use crate::view::{self, SortCol, Units};

pub fn run(args: &Args, mut collector: Collector, opts: Options) -> Result<()> {
    let delay = Duration::from_secs_f64(args.delay.max(0.1));
    let units = Units {
        kilobytes: args.kilobytes,
        accumulated: args.accumulated,
    };
    let mut out = std::io::stdout().lock();
    for w in &collector.warnings {
        writeln!(out, "iowho: {w}")?;
    }
    // Prime the counters; the first report covers one full interval.
    collector.sample(&opts);
    let mut i = 0u64;
    loop {
        if args.iterations.is_some_and(|n| i >= n) {
            break;
        }
        std::thread::sleep(delay);
        let mut snap = collector.sample(&opts);
        view::sort_rows(&mut snap.rows, SortCol::Io, false);
        let r = print_report(&mut out, args, &units, &snap, i == 0);
        if let Err(e) = r {
            // Reader went away (| head): stop quietly.
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe)
            {
                return Ok(());
            }
            return Err(e);
        }
        i += 1;
    }
    Ok(())
}

fn print_report(
    out: &mut impl Write,
    args: &Args,
    units: &Units,
    s: &Snapshot,
    first: bool,
) -> Result<()> {
    let ts = if args.time {
        format!("{} ", clock())
    } else {
        String::new()
    };
    if args.quiet < 3 {
        for l in view::summary_lines(s, units) {
            writeln!(out, "{ts}{l}")?;
        }
        if !s.drives.is_empty() {
            writeln!(
                out,
                "{ts}{:<12} {:>12} {:>12} {:>8} {:>8} {:>7}",
                "DRIVE", "READ", "WRITE", "R/s", "W/s", "UTIL"
            )?;
            for d in &s.drives {
                writeln!(
                    out,
                    "{ts}{:<12} {:>12} {:>12} {:>8.1} {:>8.1} {:>7}",
                    d.name,
                    Units {
                        kilobytes: units.kilobytes,
                        accumulated: false
                    }
                    .bytes(d.read),
                    Units {
                        kilobytes: units.kilobytes,
                        accumulated: false
                    }
                    .bytes(d.write),
                    d.read_iops,
                    d.write_iops,
                    view::percent(d.util)
                )?;
            }
        }
        if s.lost_events > 0 {
            writeln!(
                out,
                "{ts}warning: kernel dropped {} trace events; drive split is partial",
                s.lost_events
            )?;
        }
    }
    if args.quiet == 0 || (args.quiet == 1 && first) {
        let id = if args.processes { "PID" } else { "TID" };
        writeln!(
            out,
            "{ts}{id:>7} {:>5} {:<8} {:>13} {:>13} {:>8} {:>8}  {:<28} COMMAND",
            "PRIO", "USER", "DISK READ", "DISK WRITE", "SWAPIN", "IO>", "DRIVES"
        )?;
    }
    for r in &s.rows {
        writeln!(
            out,
            "{ts}{:>7} {:>5} {:<8} {:>13} {:>13} {:>8} {:>8}  {:<28} {}",
            r.id,
            r.prio,
            truncate(&r.user, 8),
            units.bytes(r.read),
            units.bytes(r.write),
            view::percent(r.swapin),
            view::percent(r.io),
            units.drives(r),
            r.command
        )?;
    }
    out.flush()?;
    Ok(())
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Local wall-clock time, HH:MM:SS.
pub fn clock() -> String {
    // SAFETY: time/localtime_r write only into the provided struct.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
    }
}
