//! Formatting and sorting shared by the batch and interactive frontends.

use std::cmp::Ordering;

use crate::collect::{Row, Snapshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortCol {
    Id,
    Prio,
    User,
    Read,
    Write,
    Swapin,
    Io,
    Drives,
    Command,
}

impl SortCol {
    pub const ALL: [SortCol; 9] = [
        SortCol::Id,
        SortCol::Prio,
        SortCol::User,
        SortCol::Read,
        SortCol::Write,
        SortCol::Swapin,
        SortCol::Io,
        SortCol::Drives,
        SortCol::Command,
    ];

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&c| c == self).unwrap()
    }

    pub fn next(self) -> SortCol {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    pub fn prev(self) -> SortCol {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }

    pub fn title(self, processes: bool) -> &'static str {
        match self {
            SortCol::Id if processes => "PID",
            SortCol::Id => "TID",
            SortCol::Prio => "PRIO",
            SortCol::User => "USER",
            SortCol::Read => "DISK READ",
            SortCol::Write => "DISK WRITE",
            SortCol::Swapin => "SWAPIN",
            SortCol::Io => "IO>",
            SortCol::Drives => "DRIVES",
            SortCol::Command => "COMMAND",
        }
    }

    /// Numbers sort biggest first by default, text smallest first.
    fn descending_by_default(self) -> bool {
        matches!(
            self,
            SortCol::Read | SortCol::Write | SortCol::Swapin | SortCol::Io
        )
    }
}

pub fn sort_rows(rows: &mut [Row], col: SortCol, reverse: bool) {
    rows.sort_by(|a, b| {
        let o = match col {
            SortCol::Id => a.id.cmp(&b.id),
            SortCol::Prio => a.prio.cmp(&b.prio),
            SortCol::User => a.user.cmp(&b.user),
            SortCol::Read => a.read.total_cmp(&b.read),
            SortCol::Write => a.write.total_cmp(&b.write),
            SortCol::Swapin => a.swapin.total_cmp(&b.swapin),
            SortCol::Io => a.io.total_cmp(&b.io),
            SortCol::Drives => first_drive(a).cmp(first_drive(b)),
            SortCol::Command => a.command.cmp(&b.command),
        };
        let o = if col.descending_by_default() {
            o.reverse()
        } else {
            o
        };
        let o = if reverse { o.reverse() } else { o };
        // Stable tie-break so rows don't jump around between refreshes.
        if o == Ordering::Equal {
            a.id.cmp(&b.id)
        } else {
            o
        }
    });
}

fn first_drive(r: &Row) -> &str {
    r.drives
        .first()
        .map(|d| d.drive.as_str())
        .unwrap_or("\u{10ffff}")
}

pub struct Units {
    pub kilobytes: bool,
    pub accumulated: bool,
}

impl Units {
    /// iotop style: `  1.23 M/s`, or `  1.23 M` when accumulated.
    pub fn bytes(&self, b: f64) -> String {
        let suffix = if self.accumulated { "" } else { "/s" };
        if self.kilobytes {
            return format!("{:7.2} K{suffix}", b / 1024.0);
        }
        let (v, u) = scale(b);
        format!("{v:7.2} {u}{suffix}")
    }

    /// Short form for the DRIVES column: `1.2M`, `512K`, `30B`.
    pub fn short(&self, b: f64) -> String {
        if self.kilobytes {
            return format!("{:.0}K", b / 1024.0);
        }
        let (v, u) = scale(b);
        if v >= 100.0 || u == "B" {
            format!("{v:.0}{u}")
        } else {
            format!("{v:.1}{u}")
        }
    }

    /// The DRIVES cell: each drive with its read+write traffic, biggest first.
    pub fn drives(&self, r: &Row) -> String {
        r.drives
            .iter()
            .map(|d| {
                let mut s = d.drive.clone();
                if d.read > 0.0 {
                    s.push_str(&format!(" r{}", self.short(d.read)));
                }
                if d.write > 0.0 {
                    s.push_str(&format!(" w{}", self.short(d.write)));
                }
                s
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn scale(b: f64) -> (f64, &'static str) {
    const U: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut v = b;
    let mut i = 0;
    while v >= 1000.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    (v, U[i])
}

pub fn percent(p: f64) -> String {
    format!("{p:6.2} %")
}

/// The two summary lines iotop prints above the table.
pub fn summary_lines(s: &Snapshot, units: &Units) -> [String; 2] {
    [
        format!(
            "Total DISK READ:  {} | Total DISK WRITE:  {}",
            units.bytes(s.total_read),
            units.bytes(s.total_write)
        ),
        format!(
            "Actual DISK READ: {} | Actual DISK WRITE: {}",
            units.bytes(s.actual_read),
            units.bytes(s.actual_write)
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units() {
        let u = Units {
            kilobytes: false,
            accumulated: false,
        };
        assert_eq!(u.bytes(0.0), "   0.00 B/s");
        assert_eq!(u.bytes(1536.0), "   1.50 K/s");
        assert_eq!(u.bytes(5.0 * 1024.0 * 1024.0), "   5.00 M/s");
        assert_eq!(u.short(1536.0), "1.5K");
        assert_eq!(u.short(300.0 * 1024.0), "300K");
        let k = Units {
            kilobytes: true,
            accumulated: true,
        };
        assert_eq!(k.bytes(2048.0), "   2.00 K");
    }
}
