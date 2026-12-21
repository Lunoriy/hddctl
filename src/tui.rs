use crate::activity::Watch;
use crate::catalog::Catalog;
use crate::devices::{Block as Device, Linux, Spin};
use crate::fans::TemperatureCache;
use crate::io_stats::{Bytes, HEAT_INTERVAL, Heat, HeatSampler};
use crate::playback::unix_now;
use crate::pool::{Pool, matching_disk, merge_mount, mounted_drive};
use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Row, Table, TableState, Wrap};
use ratatui::{DefaultTerminal, Frame};
use std::collections::{HashMap, VecDeque};
use std::ffi::CString;
use std::io;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const REFRESH: Duration = Duration::from_secs(2);
const FRAME_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Debug)]
struct DiskRow {
    name: String,
    serial: String,
    spin: Spin,
    temperature: Option<i64>,
    free: Option<u128>,
    cached: bool,
    cold: bool,
}

fn poll_disks(
    pool: &Pool,
    linux: &Linux,
    disks: &[Device],
    free_cache: &mut HashMap<String, (u64, u128)>,
    temperatures: &mut TemperatureCache,
) -> Result<Vec<DiskRow>> {
    let mounts = linux.mounts()?;
    let cold = Catalog::cold_serials(&pool.catalog, pool.cold_shelf_days, unix_now()?)?;
    let mut rows = Vec::with_capacity(pool.drives.len());
    for drive in &pool.drives {
        let disk = matching_disk(drive, disks)?;
        let reading = temperatures.observe(&drive.serial, linux, disk);
        let spin = reading.spin;
        let mut free = None;
        let mut cached = false;
        let mounted = mounted_drive(drive, disks, &mounts);
        let mount = mounted.as_ref().ok().and_then(|mount| *mount);
        if spin == Spin::Active
            && let Some(mount) = mount
            && let Ok(bytes) = free_space(&drive.mount)
        {
            free_cache.insert(drive.serial.clone(), (mount.id, bytes));
            free = Some(bytes);
        }
        if free.is_none()
            && let Some(mount) = mount
            && let Some((id, bytes)) = free_cache.get(&drive.serial)
            && *id == mount.id
        {
            free = Some(*bytes);
            cached = true;
        }
        rows.push(DiskRow {
            name: drive.name.clone(),
            serial: drive.serial.clone(),
            spin,
            temperature: reading.millidegrees,
            free,
            cached,
            cold: disk.is_some() && matches!(mounted, Ok(None)) && cold.contains(&drive.serial),
        });
    }
    Ok(rows)
}

fn free_space(path: &Path) -> io::Result<u128> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut stats = MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: path is NUL-terminated and stats provides writable storage for statvfs.
    let result = unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: statvfs initializes the structure on success.
    let stats = unsafe { stats.assume_init() };
    Ok(u128::from(stats.f_bavail) * u128::from(stats.f_frsize))
}

pub fn run(pool: Pool) -> Result<()> {
    let mut terminal = ratatui::try_init()?;
    let result = dashboard(&mut terminal, Arc::new(pool));
    let restore = ratatui::try_restore();
    result?;
    restore?;
    Ok(())
}

fn dashboard(terminal: &mut DefaultTerminal, pool: Arc<Pool>) -> Result<()> {
    let (snapshots, receiver) = mpsc::sync_channel(1);
    let (_stop, stopped) = mpsc::channel::<()>();
    let config = Arc::clone(&pool);
    thread::spawn(move || {
        let linux = Linux::default();
        let mut free_cache = HashMap::new();
        let mut temperatures = TemperatureCache::new(&config);
        loop {
            let snapshot = linux.passive_disks().and_then(|disks| {
                let rows = poll_disks(&config, &linux, &disks, &mut free_cache, &mut temperatures)?;
                Ok((rows, disks))
            });
            if let Err(mpsc::TrySendError::Disconnected(_)) = snapshots.try_send(snapshot) {
                break;
            }
            if !matches!(
                stopped.recv_timeout(REFRESH),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                break;
            }
        }
    });

    let mut rows: Vec<_> = pool
        .drives
        .iter()
        .map(|drive| DiskRow {
            name: drive.name.clone(),
            serial: drive.serial.clone(),
            spin: Spin::Unknown,
            temperature: None,
            free: None,
            cached: false,
            cold: false,
        })
        .collect();
    let mut disks = Vec::new();
    let mut io = HeatSampler::new(!pool.drives.is_empty());
    let mut heat = Heat::default();
    let mut next_sample = Instant::now();
    let mut status = String::new();
    let mut table = TableState::default();
    let mut activity = Activity::default();
    loop {
        if let Ok(snapshot) = receiver.try_recv() {
            match snapshot {
                Ok((new_rows, devices)) => {
                    rows = new_rows;
                    disks = devices;
                    status.clear();
                }
                Err(error) => {
                    disks.clear();
                    status = format!("Disk poll failed: {error:#}");
                }
            }
        }
        let now = Instant::now();
        if now >= next_sample {
            heat = io.tick(&pool, &disks);
            next_sample = now + HEAT_INTERVAL;
        }
        activity.poll(&pool.merged);
        terminal.draw(|frame| {
            render(frame, &rows, &heat, &activity.label, &status, &mut table);
        })?;
        if event::poll(FRAME_INTERVAL)?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            match key.code {
                KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(());
                }
                KeyCode::Down if !rows.is_empty() => {
                    table.select(Some(
                        table
                            .selected()
                            .map_or(0, |row| (row + 1).min(rows.len() - 1)),
                    ));
                }
                KeyCode::Up if !rows.is_empty() => {
                    table.select(Some(
                        table.selected().map_or(0, |row| row.saturating_sub(1)),
                    ));
                }
                _ => {}
            }
        }
    }
}

#[derive(Default)]
struct Activity {
    watch: Option<Watch>,
    mount_id: Option<u64>,
    last_check: Option<Instant>,
    label: String,
}

impl Activity {
    fn poll(&mut self, merged: &Path) {
        let now = Instant::now();
        if self
            .last_check
            .is_none_or(|last| now.duration_since(last) >= REFRESH)
        {
            self.last_check = Some(now);
            let linux = Linux::default();
            let mount_id = linux
                .mounts()
                .and_then(|mounts| Ok(merge_mount(merged, &mounts)?.map(|mount| mount.id)));
            match mount_id {
                Ok(Some(id)) if self.mount_id == Some(id) && self.watch.is_some() => {}
                Ok(Some(id)) => {
                    self.watch = match Watch::new(merged, false) {
                        Ok(watch) => Some(watch),
                        Err(error) => {
                            self.label = format!("Read tracking unavailable: {error:#}");
                            None
                        }
                    };
                    self.mount_id = Some(id);
                }
                Ok(None) => {
                    self.watch = None;
                    self.mount_id = None;
                    self.label = "Merged view is unmounted.".into();
                }
                Err(error) => {
                    self.watch = None;
                    self.mount_id = None;
                    self.label = format!("Read tracking unavailable: {error:#}");
                }
            }
        }
        if let Some(watch) = &mut self.watch {
            match watch.poll(|_| {}) {
                Ok(path) => {
                    self.label = path.map_or_else(|| "No recent reads.".into(), display_path)
                }
                Err(error) => {
                    self.watch = None;
                    self.label = format!("Read tracking unavailable: {error:#}");
                }
            }
        }
    }
}

fn display_path(path: &Path) -> String {
    let mut display = String::new();
    for character in path.to_string_lossy().chars() {
        if character.is_control() {
            display.extend(character.escape_default());
        } else {
            display.push(character);
        }
    }
    display
}

fn heat_cells(
    history: Option<&VecDeque<Option<Bytes>>>,
    width: usize,
    reading: bool,
) -> Line<'static> {
    let hue = if reading { Color::Cyan } else { Color::Yellow };
    let start = crate::io_stats::HISTORY.saturating_sub(history.map_or(0, VecDeque::len));
    let spans: Vec<_> = (0..width)
        .map(|col| {
            let lower = col * crate::io_stats::HISTORY / width;
            let upper = (col + 1) * crate::io_stats::HISTORY / width;
            let peak = (lower..upper)
                .filter_map(|index| history?.get(index.checked_sub(start)?)?.as_ref())
                .map(|bytes| if reading { bytes.read } else { bytes.written })
                .max();
            let (glyph, color) = match peak {
                None => (" ", Color::DarkGray),
                Some(0) => ("·", Color::DarkGray),
                Some(1..=131_072) => ("▂", hue),
                Some(131_073..=2_097_152) => ("▄", hue),
                Some(2_097_153..=33_554_432) => ("▆", hue),
                Some(_) => ("█", hue),
            };
            Span::styled(glyph, Style::default().fg(color))
        })
        .collect();
    Line::from(spans)
}

fn render(
    frame: &mut Frame,
    disks: &[DiskRow],
    heat: &Heat,
    activity: &str,
    status: &str,
    state: &mut TableState,
) {
    let [drives, reads, footer] = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(4),
        Constraint::Length(if status.is_empty() { 1 } else { 2 }),
    ])
    .areas(frame.area());
    if disks.is_empty() {
        frame.render_widget(
            Paragraph::new("No drives configured.").block(Block::bordered().title("Drives")),
            drives,
        );
    } else {
        let width = (usize::from(drives.width.saturating_sub(8)) * 15 / 100).clamp(1, 24);
        let rows = disks.iter().map(|disk| {
            let spin = match disk.spin {
                Spin::Active => "Active",
                Spin::Standby => "Sleeping",
                Spin::Unknown => "Unknown",
                Spin::Missing => "Missing",
            };
            let temperature = disk.temperature.map_or_else(
                || "—".into(),
                |value| format!("{:.1} °C", value as f64 / 1000.0),
            );
            let free = disk.free.map_or_else(
                || "—".into(),
                |free| {
                    format!(
                        "{:.1} GiB{}",
                        free as f64 / (1_u64 << 30) as f64,
                        if disk.cached { " *" } else { "" }
                    )
                },
            );
            let shelf = if disk.cold { "Cold shelf" } else { "—" };
            let history = heat.history.get(&disk.serial);
            Row::new([
                Line::from(disk.name.clone()),
                Line::from(spin),
                Line::from(temperature),
                Line::from(free),
                Line::from(shelf),
                heat_cells(history, width, true),
                heat_cells(history, width, false),
            ])
        });
        let table = Table::new(
            rows,
            [
                Constraint::Percentage(12),
                Constraint::Percentage(13),
                Constraint::Percentage(12),
                Constraint::Percentage(16),
                Constraint::Percentage(16),
                Constraint::Percentage(15),
                Constraint::Percentage(16),
            ],
        )
        .header(Row::new([
            "Disk", "Spin", "Temp", "Free", "Shelf", "Read", "Write",
        ]))
        .block(Block::bordered().title(format!("Drives · I/O {} · 3 min", heat.source.label())))
        .row_highlight_style(Style::default().bg(Color::DarkGray));
        frame.render_stateful_widget(table, drives, state);
    }
    frame.render_widget(
        Paragraph::new(activity)
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title("Current read")),
        reads,
    );
    let hints = if disks.iter().any(|disk| disk.cached) {
        "q Quit  ↑/↓ Select drive  * Last measured free space"
    } else {
        "q Quit  ↑/↓ Select drive"
    };
    let footer_text = if status.is_empty() {
        hints.into()
    } else {
        format!("{hints}\n{status}")
    };
    frame.render_widget(Paragraph::new(footer_text), footer);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn contents(disks: &[DiskRow], current: &str, size: (u16, u16)) -> Result<String> {
        let backend = TestBackend::new(size.0, size.1);
        let mut terminal = Terminal::new(backend)?;
        let mut heat = Heat {
            source: crate::io_stats::Source::Diskstats,
            ..Heat::default()
        };
        heat.history.insert(
            "s1".into(),
            VecDeque::from([Some(Bytes {
                read: 8_000_000,
                written: 320_000,
            })]),
        );
        terminal
            .draw(|frame| render(frame, disks, &heat, current, "", &mut TableState::default()))?;
        Ok(terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect())
    }

    #[test]
    fn renders_empty_and_small_terminals() -> Result<()> {
        let view = contents(&[], "Merged view is unmounted.", (80, 12))?;
        assert!(view.contains("No drives configured."));
        assert!(view.contains("Merged view is unmounted."));
        contents(&[], "", (15, 3))?;
        Ok(())
    }

    #[test]
    fn renders_fixture_drives_and_current_read() -> Result<()> {
        let rows = [
            DiskRow {
                name: "d1".into(),
                serial: "s1".into(),
                spin: Spin::Active,
                temperature: Some(36_500),
                free: Some(2 << 30),
                cached: false,
                cold: false,
            },
            DiskRow {
                name: "d2".into(),
                serial: "s2".into(),
                spin: Spin::Standby,
                temperature: Some(33_500),
                free: Some(5 << 30),
                cached: true,
                cold: true,
            },
        ];
        let view = contents(&rows, "Frieren - 12.mkv", (80, 12))?;
        for expected in [
            "d1",
            "Active",
            "36.5 °C",
            "d2",
            "Sleeping",
            "33.5 °C",
            "5.0 GiB *",
            "Cold shelf",
            "Frieren - 12.mkv",
            "/proc/diskstats",
            "Read",
            "Write",
            "▆",
            "▄",
        ] {
            assert!(view.contains(expected), "missing {expected}");
        }
        assert!(free_space(tempfile::tempdir()?.path())? > 0);
        Ok(())
    }
}
