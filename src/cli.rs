use clap::Parser;

/// Per-process disk I/O monitor, like iotop, that also shows which drives each
/// process is actually hitting.
///
/// Needs root (or CAP_NET_ADMIN + CAP_PERFMON): per-task counters come from the
/// kernel's taskstats netlink interface, the same source iotop uses, and the
/// drive attribution comes from the block-layer and writeback tracepoints.
#[derive(Parser, Debug, Clone)]
#[command(version, about, long_about = None)]
pub struct Args {
    /// Only show processes or threads actually doing I/O
    #[arg(short, long)]
    pub only: bool,

    /// Non-interactive mode: print a report every DELAY seconds
    #[arg(short, long)]
    pub batch: bool,

    /// Number of iterations before ending (default: infinite)
    #[arg(short = 'n', long = "iter", value_name = "NUM")]
    pub iterations: Option<u64>,

    /// Delay between iterations, in seconds
    #[arg(short, long, value_name = "SEC", default_value_t = 1.0)]
    pub delay: f64,

    /// Processes or threads to monitor (repeatable, or comma-separated)
    #[arg(short, long = "pid", value_name = "PID", value_delimiter = ',')]
    pub pids: Vec<u32>,

    /// Users to monitor, by name or uid (repeatable, or comma-separated)
    #[arg(short, long = "user", value_name = "USER", value_delimiter = ',')]
    pub users: Vec<String>,

    /// Only show processes, not all threads
    #[arg(short = 'P', long)]
    pub processes: bool,

    /// Show accumulated I/O since iowho started instead of bandwidth
    #[arg(short, long)]
    pub accumulated: bool,

    /// Use kilobytes instead of a human-friendly unit
    #[arg(short, long)]
    pub kilobytes: bool,

    /// Add a timestamp on each line (implies --batch)
    #[arg(short, long)]
    pub time: bool,

    /// Suppress some lines of header (implies --batch). Repeat up to 3 times:
    /// -q drops the column names after the first report, -qq drops them
    /// always, -qqq also drops the I/O summary and the drive table
    #[arg(short, long, action = clap::ArgAction::Count)]
    pub quiet: u8,

    /// Only monitor these drives (repeatable, or comma-separated). Accepts a
    /// drive name (nvme0n1, sda), a /dev path or symlink (/dev/mapper/vg-root,
    /// /dev/disk/by-id/...), a partition, a MAJ:MIN number, or any path on a
    /// mounted filesystem (/home); each resolves to the physical drives under it
    #[arg(
        short = 'D',
        long = "drive",
        value_name = "DRIVE",
        value_delimiter = ','
    )]
    pub drives: Vec<String>,

    /// List the drives iowho can attribute I/O to, and exit. With --drive,
    /// show which drives each argument resolves to instead
    #[arg(long)]
    pub list_drives: bool,

    /// Don't attach to the kernel tracepoints: no per-drive attribution, only
    /// the iotop columns and the drive totals table
    #[arg(long)]
    pub no_trace: bool,
}

impl Args {
    pub fn is_batch(&self) -> bool {
        self.batch || self.time || self.quiet > 0
    }
}
