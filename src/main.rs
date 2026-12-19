mod batch;
mod cli;
mod collect;
mod devices;
mod procfs;
mod taskstats;
mod trace;
mod tui;
mod view;

use std::collections::{BTreeSet, HashSet};
use std::io::IsTerminal;

use anyhow::{Result, bail};
use clap::Parser;

use crate::cli::Args;
use crate::collect::{Collector, Options};
use crate::devices::Topology;

fn main() {
    if let Err(e) = run() {
        eprintln!("iowho: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let args = Args::parse();
    if !(args.delay.is_finite() && args.delay > 0.0) {
        bail!("--delay must be a positive number of seconds");
    }

    let mut topo = Topology::new();
    let mut drives = BTreeSet::new();
    for d in &args.drives {
        let resolved = topo.resolve_arg(d)?;
        if args.list_drives {
            println!("{d} -> {}", resolved.join(", "));
        }
        drives.extend(resolved);
    }
    if args.list_drives {
        if args.drives.is_empty() {
            list_drives();
        }
        return Ok(());
    }
    let mut uids = HashSet::new();
    for u in &args.users {
        match procfs::resolve_user(u) {
            Some(uid) => {
                uids.insert(uid);
            }
            None => bail!("unknown user {u:?}"),
        }
    }
    let opts = Options {
        processes: args.processes,
        accumulated: args.accumulated,
        only: args.only,
        pids: args.pids.iter().copied().collect(),
        uids,
        drives,
    };

    let collector = Collector::new(!args.no_trace)?;
    if args.is_batch() || !std::io::stdout().is_terminal() {
        batch::run(&args, collector, opts)
    } else {
        tui::run(&args, collector, opts)
    }
}

fn list_drives() {
    let drives = devices::list_drives();
    let (loops, drives): (Vec<_>, Vec<_>) =
        drives.into_iter().partition(|d| d.name.starts_with("loop"));
    println!("{:<12} {:>10}  MODEL", "DRIVE", "SIZE");
    for d in drives {
        println!(
            "{:<12} {:>10}  {}",
            d.name,
            human_size(d.size_bytes),
            d.model
        );
    }
    if !loops.is_empty() {
        let names: Vec<&str> = loops.iter().map(|d| d.name.as_str()).collect();
        println!(
            "...and {} loop devices ({} to {}); select one with -D loopN",
            loops.len(),
            names[0],
            names[names.len() - 1]
        );
    }
}

fn human_size(b: u64) -> String {
    let mut v = b as f64;
    for u in ["B", "K", "M", "G", "T", "P"] {
        if v < 1024.0 {
            return format!("{v:.1}{u}");
        }
        v /= 1024.0;
    }
    format!("{v:.1}E")
}
