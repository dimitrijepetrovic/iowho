//! Interactive full-screen view, with iotop's keys plus a drive filter.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Cell, Clear, Paragraph, Row as TRow, Table, TableState, Wrap,
};

use crate::cli::Args;
use crate::collect::{Collector, Options, Row, Snapshot};
use crate::procfs::{self, IoClass};
use crate::view::{self, SortCol, Units};

enum Mode {
    Normal,
    Help,
    Prompt { kind: PromptKind, text: String },
}

#[derive(Clone, Copy)]
enum PromptKind {
    Drives,
    Ionice { id: u32, process: bool },
}

struct App {
    opts: Options,
    only: bool,
    kilobytes: bool,
    sort: SortCol,
    reverse: bool,
    snap: Snapshot,
    table: TableState,
    selected: Option<u32>,
    mode: Mode,
    status: Option<(String, Instant)>,
    warnings: Vec<String>,
    tracing: bool,
}

pub fn run(args: &Args, mut collector: Collector, mut opts: Options) -> Result<()> {
    let delay = Duration::from_secs_f64(args.delay.max(0.1));
    // `only` is applied when drawing, so toggling it takes effect at once.
    let only = opts.only;
    opts.only = false;
    let mut app = App {
        opts,
        only,
        kilobytes: args.kilobytes,
        sort: SortCol::Io,
        reverse: false,
        snap: Snapshot::default(),
        table: TableState::default(),
        selected: None,
        mode: Mode::Normal,
        status: None,
        warnings: collector.warnings.clone(),
        tracing: collector.tracing(),
    };
    app.snap = collector.sample(&app.opts);

    let mut terminal = ratatui::init();
    let result = (|| -> Result<()> {
        let mut next = Instant::now() + delay;
        let mut iterations = 0u64;
        loop {
            terminal.draw(|f| app.draw(f))?;
            let timeout = next.saturating_duration_since(Instant::now());
            if event::poll(timeout)? {
                if let Event::Key(k) = event::read()?
                    && k.kind == KeyEventKind::Press
                    && app.key(k, &mut collector)
                {
                    return Ok(());
                }
                continue;
            }
            app.snap = collector.sample(&app.opts);
            iterations += 1;
            if args.iterations.is_some_and(|n| iterations >= n) {
                return Ok(());
            }
            next = Instant::now() + delay;
        }
    })();
    ratatui::restore();
    result
}

impl App {
    fn units(&self) -> Units {
        Units {
            kilobytes: self.kilobytes,
            accumulated: self.snap.accumulated,
        }
    }

    fn visible_rows(&self) -> Vec<Row> {
        let mut rows: Vec<Row> = self
            .snap
            .rows
            .iter()
            .filter(|r| !self.only || r.is_active())
            .cloned()
            .collect();
        view::sort_rows(&mut rows, self.sort, self.reverse);
        rows
    }

    fn set_status(&mut self, s: impl Into<String>) {
        self.status = Some((s.into(), Instant::now()));
    }

    /// Returns true to quit.
    fn key(&mut self, k: KeyEvent, collector: &mut Collector) -> bool {
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            return true;
        }
        match &mut self.mode {
            Mode::Help => {
                self.mode = Mode::Normal;
                return false;
            }
            Mode::Prompt { kind, text } => {
                match k.code {
                    KeyCode::Esc => self.mode = Mode::Normal,
                    KeyCode::Backspace => {
                        text.pop();
                    }
                    KeyCode::Char(c) => text.push(c),
                    KeyCode::Enter => {
                        let (kind, text) = (*kind, text.clone());
                        self.mode = Mode::Normal;
                        self.apply_prompt(kind, &text, collector);
                    }
                    _ => {}
                }
                return false;
            }
            Mode::Normal => {}
        }
        let rows = self.visible_rows();
        let pos = self
            .selected
            .and_then(|id| rows.iter().position(|r| r.id == id));
        let move_to = |i: isize| {
            if rows.is_empty() {
                return None;
            }
            let i = i.clamp(0, rows.len() as isize - 1) as usize;
            Some(rows[i].id)
        };
        match k.code {
            KeyCode::Char('q') | KeyCode::Char('Q') => return true,
            KeyCode::Left => self.sort = self.sort.prev(),
            KeyCode::Right => self.sort = self.sort.next(),
            KeyCode::Char('r') | KeyCode::Char('R') => self.reverse = !self.reverse,
            KeyCode::Char('o') | KeyCode::Char('O') => self.only = !self.only,
            KeyCode::Char('p') | KeyCode::Char('P') => {
                self.opts.processes = !self.opts.processes;
                self.selected = None;
                collector.reset_accumulated();
                self.set_status(if self.opts.processes {
                    "showing processes"
                } else {
                    "showing threads"
                });
            }
            KeyCode::Char('a') | KeyCode::Char('A') => {
                self.opts.accumulated = !self.opts.accumulated;
                collector.reset_accumulated();
                self.set_status(if self.opts.accumulated {
                    "accumulating since now"
                } else {
                    "showing bandwidth"
                });
            }
            KeyCode::Char('k') | KeyCode::Char('K') => self.kilobytes = !self.kilobytes,
            KeyCode::Char('d') | KeyCode::Char('D') => {
                let current = self
                    .opts
                    .drives
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(",");
                self.mode = Mode::Prompt {
                    kind: PromptKind::Drives,
                    text: current,
                };
            }
            KeyCode::Char('i') | KeyCode::Char('I') => match self.selected {
                Some(id) => {
                    self.mode = Mode::Prompt {
                        kind: PromptKind::Ionice {
                            id,
                            process: self.opts.processes,
                        },
                        text: String::new(),
                    }
                }
                None => self.set_status("select a row first (up/down)"),
            },
            KeyCode::Char('h') | KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Down => self.selected = move_to(pos.map_or(0, |p| p as isize + 1)),
            KeyCode::Up => self.selected = move_to(pos.map_or(0, |p| p as isize - 1)),
            KeyCode::PageDown => self.selected = move_to(pos.map_or(0, |p| p as isize + 20)),
            KeyCode::PageUp => self.selected = move_to(pos.map_or(0, |p| p as isize - 20)),
            KeyCode::Home => self.selected = move_to(0),
            KeyCode::End => self.selected = move_to(isize::MAX),
            KeyCode::Esc => self.selected = None,
            _ => {}
        }
        false
    }

    fn apply_prompt(&mut self, kind: PromptKind, text: &str, collector: &mut Collector) {
        match kind {
            PromptKind::Drives => {
                let mut set = BTreeSet::new();
                for arg in text.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    match collector.topo.resolve_arg(arg) {
                        Ok(d) => set.extend(d),
                        Err(e) => {
                            self.set_status(format!("{e:#}"));
                            return;
                        }
                    }
                }
                self.set_status(if set.is_empty() {
                    "all drives (from next refresh)".to_string()
                } else {
                    format!(
                        "drives: {} (from next refresh)",
                        set.iter().cloned().collect::<Vec<_>>().join(", ")
                    )
                });
                self.opts.drives = set;
            }
            PromptKind::Ionice { id, process } => {
                let Some((class, level)) = parse_ionice(text) else {
                    self.set_status("expected: rt N | be N | idle   (N = 0..7, 0 is highest)");
                    return;
                };
                let tids = if process {
                    procfs::threads_of(id)
                } else {
                    vec![id]
                };
                let mut failed = None;
                for t in &tids {
                    if let Err(e) = procfs::set_io_priority(*t, class, level) {
                        failed = Some(e);
                    }
                }
                match failed {
                    Some(e) => self.set_status(format!("ionice {id}: {e}")),
                    None => self.set_status(format!("ionice {id}: {text}")),
                }
            }
        }
    }

    fn draw(&mut self, f: &mut Frame) {
        let units = self.units();
        let rows = self.visible_rows();
        let drive_h = (self.snap.drives.len().max(1) as u16 + 1).min(9);
        let [summary, drives, table, footer] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Length(drive_h),
            Constraint::Min(3),
            Constraint::Length(1),
        ])
        .areas(f.area());

        // Summary.
        let [l1, l2] = view::summary_lines(&self.snap, &units);
        let mut third = vec![];
        if !self.opts.drives.is_empty() {
            third.push(Span::styled(
                format!(
                    "drives: {} ",
                    self.opts
                        .drives
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(",")
                ),
                Style::new().fg(Color::Cyan).bold(),
            ));
        }
        if !self.tracing {
            third.push(Span::styled(
                "no per-drive attribution ",
                Style::new().fg(Color::Yellow),
            ));
        }
        if self.snap.lost_events > 0 {
            third.push(Span::styled(
                format!("{} trace events dropped ", self.snap.lost_events),
                Style::new().fg(Color::Yellow),
            ));
        }
        if let Some(w) = self.warnings.first() {
            third.push(Span::styled(w.clone(), Style::new().fg(Color::DarkGray)));
        }
        f.render_widget(
            Paragraph::new(vec![Line::raw(l1), Line::raw(l2), Line::from(third)]),
            summary,
        );

        // Drive table.
        let rate = Units {
            kilobytes: self.kilobytes,
            accumulated: false,
        };
        let header = TRow::new(["DRIVE", "READ", "WRITE", "R/s", "W/s", "UTIL", ""])
            .style(Style::new().add_modifier(Modifier::BOLD | Modifier::REVERSED));
        let drows: Vec<TRow> = if self.snap.drives.is_empty() {
            vec![TRow::new([Cell::from("(no drive activity)").dark_gray()])]
        } else {
            self.snap
                .drives
                .iter()
                .map(|d| {
                    let bar = "█".repeat((d.util / 5.0).round() as usize);
                    TRow::new([
                        Cell::from(d.name.clone()).bold(),
                        Cell::from(rate.bytes(d.read)),
                        Cell::from(rate.bytes(d.write)),
                        Cell::from(format!("{:8.1}", d.read_iops)),
                        Cell::from(format!("{:8.1}", d.write_iops)),
                        Cell::from(view::percent(d.util)),
                        Cell::from(bar).fg(util_color(d.util)),
                    ])
                })
                .collect()
        };
        let dt = Table::new(
            drows,
            [
                Constraint::Length(14),
                Constraint::Length(12),
                Constraint::Length(12),
                Constraint::Length(9),
                Constraint::Length(9),
                Constraint::Length(9),
                Constraint::Length(20),
            ],
        )
        .header(header);
        f.render_widget(dt, drives);

        // Task table.
        let titles: Vec<Cell> = SortCol::ALL
            .iter()
            .map(|&c| {
                let mut t = c.title(self.opts.processes).to_string();
                if c == self.sort {
                    t.push_str(if self.reverse { "▲" } else { "▼" });
                    Cell::from(t).style(Style::new().fg(Color::Yellow).bold())
                } else {
                    Cell::from(t)
                }
            })
            .collect();
        let header = TRow::new(titles).style(Style::new().add_modifier(Modifier::REVERSED));
        let trows: Vec<TRow> = rows
            .iter()
            .map(|r| {
                let style = if r.is_active() {
                    Style::new()
                } else {
                    Style::new().dark_gray()
                };
                TRow::new([
                    Cell::from(format!("{:>7}", r.id)),
                    Cell::from(r.prio.clone()),
                    Cell::from(r.user.clone()),
                    Cell::from(units.bytes(r.read)),
                    Cell::from(units.bytes(r.write)),
                    Cell::from(view::percent(r.swapin)),
                    Cell::from(view::percent(r.io)),
                    Cell::from(units.drives(r)).fg(Color::Cyan),
                    Cell::from(r.command.clone()),
                ])
                .style(style)
            })
            .collect();
        let tt = Table::new(
            trows,
            [
                Constraint::Length(8),
                Constraint::Length(5),
                Constraint::Length(9),
                Constraint::Length(12),
                Constraint::Length(12),
                Constraint::Length(9),
                Constraint::Length(9),
                Constraint::Length(30),
                Constraint::Min(10),
            ],
        )
        .header(header)
        .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED));
        let sel = self
            .selected
            .and_then(|id| rows.iter().position(|r| r.id == id));
        if sel.is_none() {
            self.selected = None;
        }
        self.table.select(sel);
        f.render_stateful_widget(tt, table, &mut self.table);

        // Footer: prompt, status or key hints.
        let footer_line = match &self.mode {
            Mode::Prompt {
                kind: PromptKind::Drives,
                text,
            } => Line::from(vec![
                Span::styled(
                    "drives (comma-separated; empty = all): ",
                    Style::new().bold(),
                ),
                Span::raw(format!("{text}█")),
            ]),
            Mode::Prompt {
                kind: PromptKind::Ionice { id, .. },
                text,
            } => Line::from(vec![
                Span::styled(
                    format!("ionice {id} (rt N | be N | idle): "),
                    Style::new().bold(),
                ),
                Span::raw(format!("{text}█")),
            ]),
            _ => match &self.status {
                Some((s, t)) if t.elapsed() < Duration::from_secs(4) => {
                    Line::styled(s.clone(), Style::new().fg(Color::Yellow))
                }
                _ => Line::styled(
                    "q quit  ←→ sort  r reverse  o only  p procs  a accum  d drives  i ionice  ↑↓ select  h help",
                    Style::new().dark_gray(),
                ),
            },
        };
        f.render_widget(Paragraph::new(footer_line), footer);

        if matches!(self.mode, Mode::Help) {
            let area = f.area();
            let w = area.width.min(72);
            let h = area.height.min(22);
            let popup = ratatui::layout::Rect {
                x: area.x + (area.width - w) / 2,
                y: area.y + (area.height - h) / 2,
                width: w,
                height: h,
            };
            f.render_widget(Clear, popup);
            f.render_widget(
                Paragraph::new(HELP).wrap(Wrap { trim: false }).block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title(" iowho keys (any key closes) "),
                ),
                popup,
            );
        }
    }
}

const HELP: &str = "\
 ← →        change the sort column        r   reverse the sort
 o          only tasks doing I/O         p   processes / threads
 a          accumulated / bandwidth      k   kilobytes / human units
 d          choose drives to monitor (name, /dev path, mountpoint)
 ↑ ↓ PgUp PgDn Home End   select a row   Esc clear the selection
 i          set the I/O priority of the selected row (rt|be N, idle)
 q          quit

 DISK READ/WRITE are iotop's numbers (taskstats). DRIVES splits them
 by drive: reads exactly from the block layer, writes by where the
 task's dirtied pages and block writes went. Writeback threads show
 the flushes they issue. '?' is I/O no trace event explained.
 The drive table at the top is the drives' own counters.";

fn util_color(u: f64) -> Color {
    if u >= 80.0 {
        Color::Red
    } else if u >= 40.0 {
        Color::Yellow
    } else {
        Color::Green
    }
}

fn parse_ionice(s: &str) -> Option<(IoClass, u32)> {
    let mut it = s.split_whitespace();
    let class = match it.next()?.to_ascii_lowercase().as_str() {
        "rt" | "realtime" => IoClass::Rt,
        "be" | "best-effort" => IoClass::Be,
        "idle" => return Some((IoClass::Idle, 0)),
        _ => return None,
    };
    let level: u32 = it.next().unwrap_or("4").parse().ok()?;
    (level <= 7).then_some((class, level))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ionice_parsing() {
        assert_eq!(parse_ionice("be 2"), Some((IoClass::Be, 2)));
        assert_eq!(parse_ionice("rt"), Some((IoClass::Rt, 4)));
        assert_eq!(parse_ionice("idle"), Some((IoClass::Idle, 0)));
        assert_eq!(parse_ionice("be 9"), None);
        assert_eq!(parse_ionice("x"), None);
    }
}
