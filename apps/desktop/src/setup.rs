//! First run and Add a disk share the same settings-only workflow.
use crate::{background, finish, skin::*, summary::Message};
use anyhow::{Context as _, Result, ensure};
use eframe::egui::*;
use hddctl::{
    devices::Block,
    pool::{Host, LinuxHost, Pool},
};
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    thread::JoinHandle,
};
use toml_edit::{DocumentMut, Item, Table, value};

pub fn default_path() -> PathBuf {
    let user = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(".config"))
        .join("hddctl/pool.toml");
    [
        PathBuf::from("pool.toml"),
        user.clone(),
        PathBuf::from("/etc/hddctl/pool.toml"),
    ]
    .into_iter()
    .find(|p| p.try_exists().unwrap_or(true))
    .unwrap_or(user)
}

fn home() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

pub fn create(path: &Path, text: &str) -> Result<()> {
    Pool::from_text(path, text)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(text.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)
        .context("Could not create a new settings file")?;
    Ok(())
}

#[derive(Default)]
struct Choice {
    name: String,
    serial: String,
    folder: String,
    label: String,
    selected: bool,
}

fn discover(existing: Option<Pool>) -> Result<Vec<Choice>> {
    fn contains(d: &Block, number: &str) -> bool {
        d.number == number || d.children.iter().any(|c| contains(c, number))
    }
    let host = LinuxHost::default();
    let mounts = host.mounts()?;
    let mut drives = Vec::new();
    for disk in host.serial_disks()? {
        let Some(serial) = disk.serial.as_ref().filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        if disk.kind != "disk"
            || disk.ro
            || existing
                .as_ref()
                .is_some_and(|pool| pool.drives.iter().any(|d| d.serial == *serial))
        {
            continue;
        }
        let folders: Vec<_> = mounts
            .iter()
            .filter(|m| contains(&disk, &m.number))
            .map(|m| &m.target)
            .collect();
        if folders.iter().any(|p| {
            ["/", "/usr", "/boot", "/home", "/var", "/boot/efi"]
                .iter()
                .any(|system| p.as_path() == Path::new(system))
        }) {
            continue;
        }
        let label = disk
            .label
            .as_ref()
            .or_else(|| disk.children.iter().find_map(|c| c.label.as_ref()))
            .cloned()
            .unwrap_or_else(|| disk.path.display().to_string());
        let folder = folders
            .first()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        drives.push(Choice {
            label,
            serial: serial.clone(),
            folder,
            ..Default::default()
        });
    }
    Ok(drives)
}

fn build(path: &Path, original: Option<&str>, merged: &str, choices: &[Choice]) -> Result<String> {
    let mut doc = original.unwrap_or_default().parse::<DocumentMut>()?;
    let mut count = 0;
    if original.is_none() || doc.get("merged").and_then(Item::as_str) != Some(merged) {
        doc["merged"] = value(merged);
    }
    let drives = doc
        .entry("drives")
        .or_insert(Item::ArrayOfTables(Default::default()));
    for disk in choices.iter().filter(|d| d.selected) {
        let mut table = Table::new();
        table["name"] = value(disk.name.trim());
        table["serial"] = value(disk.serial.trim());
        table["mount"] = value(disk.folder.as_str());
        if let Some(tables) = drives.as_array_of_tables_mut() {
            tables.push(table);
        } else if let Some(array) = drives.as_array_mut() {
            array.push(table.into_inline_table());
        } else {
            anyhow::bail!("Invalid drive list");
        }
        count += 1;
    }
    ensure!(count > 0, "Choose a drive");
    let text = doc.to_string();
    Pool::from_text(path, &text)?;
    Ok(text)
}

pub enum Step {
    Cancel,
    Open,
    Save(String),
}

pub struct Wizard {
    page: usize,
    scanning: Option<JoinHandle<Result<Vec<Choice>>>>,
    disks: Vec<Choice>,
    merged: String,
    manual: String,
    original: Option<String>,
    path: PathBuf,
    adding: bool,
    error: Option<Message>,
    picker: Option<Picker>,
}

impl Wizard {
    pub fn new(
        ctx: &Context,
        path: PathBuf,
        original: Option<String>,
        pool: Option<&Pool>,
    ) -> Self {
        let adding = pool.is_some_and(|p| !p.drives.is_empty());
        let merged = pool
            .map(|p| p.merged.clone())
            .unwrap_or_else(|| home().join("Videos/Library"))
            .display()
            .to_string();
        let current = pool.cloned();
        Self {
            page: 0,
            scanning: Some(background(ctx, move || discover(current))),
            disks: Vec::new(),
            merged,
            manual: String::new(),
            original,
            path,
            adding,
            error: None,
            picker: None,
        }
    }

    pub fn page(&self) -> usize {
        self.page
    }

    fn folders(&mut self, ui: &mut Ui) {
        let folder =
            |ui: &mut Ui, text: &mut String, picker: &mut Option<Picker>, target: usize| {
                ui.horizontal(|ui| {
                    ui.add(
                        TextEdit::singleline(text)
                            .desired_width((ui.available_width() - 128.).max(100.)),
                    );
                    if ui.button("Browse…").clicked() {
                        *picker = Some(Picker::new(target, text));
                    }
                });
            };
        if !self.adding {
            headline(ui, "Library folder");
            caption(
                ui,
                "Choose an empty folder where all your shows will appear together.",
            );
            folder(ui, &mut self.merged, &mut self.picker, usize::MAX);
            ui.separator();
        }
        for (i, disk) in self
            .disks
            .iter_mut()
            .enumerate()
            .filter(|(_, d)| d.selected)
        {
            caption(ui, format!("Drive ending in {}", ending(&disk.serial)));
            ui.horizontal_wrapped(|ui| {
                ui.label("Name");
                ui.add(TextEdit::singleline(&mut disk.name).desired_width(155.));
                help(
                    ui,
                    "Use letters, numbers, dashes or underscores. Each drive needs its own name.",
                );
            });
            ui.label("Where do you open this drive on your computer?");
            folder(ui, &mut disk.folder, &mut self.picker, i);
            ui.separator();
        }
    }

    pub fn show(&mut self, ui: &mut Ui) -> Option<Step> {
        if let Some(picker) = &mut self.picker {
            let mut chosen = false;
            let modal = Modal::new("folders".into()).show(ui.ctx(), |ui| {
                ui.set_width((ui.ctx().screen_rect().width() - 100.).min(540.));
                chosen = picker.show(ui);
            });
            if chosen {
                let value = picker.current.display().to_string();
                if picker.target == usize::MAX {
                    self.merged = value;
                } else {
                    self.disks[picker.target].folder = value;
                }
            }
            if chosen || modal.should_close() {
                self.picker = None;
            }
        }
        if self.scanning.as_ref().is_some_and(|job| job.is_finished()) {
            match finish(self.scanning.take().unwrap()) {
                Ok(mut choices) => {
                    for old in self.disks.drain(..).filter(|d| d.selected) {
                        if let Some(found) = choices.iter_mut().find(|d| d.serial == old.serial) {
                            found.selected = true;
                            found.name = old.name;
                            if !old.folder.is_empty() {
                                found.folder = old.folder;
                            }
                        } else {
                            choices.push(old);
                        }
                    }
                    self.disks = choices;
                }
                Err(e) => self.error = Some(Message::error("Couldn’t list your drives", e)),
            }
        }
        let mut next = None;
        caption(
            ui,
            format!(
                "Step {} of 3    /    {}",
                self.page + 1,
                if self.adding {
                    "Add a disk"
                } else {
                    "Set up your library"
                }
            ),
        );
        ui.add(
            ProgressBar::new((self.page + 1) as f32 / 3.)
                .fill(WHITE)
                .desired_height(4.),
        );
        ui.heading(
            [
                "Choose your drives",
                "Choose your folders",
                "Review your choices",
            ][self.page],
        );
        match self.page {
            0 => {
                ui.label("Pick the drives that hold your shows. You can add more later.");
                if self.scanning.is_some() {
                    ui.spinner();
                } else {
                    if self.disks.is_empty() {
                        caption(
                            ui,
                            "No new drives found. Connect a drive and try again, or enter its serial number below.",
                        );
                    }
                    for d in &mut self.disks {
                        ui.checkbox(
                            &mut d.selected,
                            format!("{}   ·   ending in {}", d.label, ending(&d.serial)),
                        )
                        .on_hover_text(&d.serial);
                        if !d.folder.is_empty() {
                            caption(ui, &d.folder);
                        }
                    }
                    ui.collapsing(
                        if self.disks.is_empty() {
                            "Enter a serial number"
                        } else {
                            "Drive missing?"
                        },
                        |ui| {
                            caption(ui, "You can find this number on the drive’s label.");
                            ui.horizontal(|ui| {
                                ui.add(
                                    TextEdit::singleline(&mut self.manual)
                                        .hint_text("Serial number")
                                        .desired_width(210.),
                                );
                                if ui
                                    .add_enabled(
                                        !self.manual.trim().is_empty(),
                                        Button::new("Include drive"),
                                    )
                                    .clicked()
                                {
                                    let serial = self.manual.trim().to_owned();
                                    if let Some(disk) =
                                        self.disks.iter_mut().find(|d| d.serial == serial)
                                    {
                                        disk.selected = true;
                                    } else {
                                        self.disks.push(Choice {
                                            serial,
                                            selected: true,
                                            label: "Drive".into(),
                                            ..Default::default()
                                        });
                                    }
                                    self.manual.clear();
                                }
                            });
                        },
                    );
                }
            }
            1 => self.folders(ui),
            _ => {
                ui.label("This saves your choices only. It won’t erase, move or unlock anything.");
                headline(ui, "Library folder");
                ui.label(&self.merged);
                for d in self.disks.iter().filter(|d| d.selected) {
                    ui.separator();
                    headline(
                        ui,
                        format!("{}   ·   ending in {}", d.name, ending(&d.serial)),
                    );
                    ui.label(&d.folder);
                }
                caption(
                    ui,
                    format!("Settings will be saved in {}", self.path.display()),
                );
            }
        }
        if let Some(error) = &self.error {
            problem(ui, error);
        }
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            if self.page == 0 {
                if ui
                    .button(if self.adding {
                        "Cancel"
                    } else {
                        "Open existing settings"
                    })
                    .clicked()
                {
                    next = Some(if self.adding {
                        Step::Cancel
                    } else {
                        Step::Open
                    });
                }
                if self.scanning.is_none() && ui.button("Look again").clicked() {
                    let pool = self
                        .original
                        .as_ref()
                        .and_then(|s| Pool::from_text(&self.path, s).ok());
                    self.scanning = Some(background(ui.ctx(), move || discover(pool)));
                    self.error = None;
                }
            } else if ui.button("Back").clicked() {
                self.page -= 1;
                self.error = None;
            }
            let enabled = self.disks.iter().any(|d| d.selected) && self.scanning.is_none();
            if ui
                .add_enabled(
                    enabled,
                    primary(if self.page == 2 {
                        "Save these choices"
                    } else {
                        "Continue"
                    }),
                )
                .clicked()
            {
                self.error = None;
                if self.page == 0 {
                    let original = self
                        .original
                        .as_ref()
                        .and_then(|s| Pool::from_text(&self.path, s).ok());
                    let mut names: std::collections::HashSet<_> =
                        self.disks.iter().map(|d| d.name.clone()).collect();
                    let mut n = 1;
                    for d in self.disks.iter_mut().filter(|d| d.selected) {
                        if d.name.is_empty() {
                            loop {
                                let name = format!("Drive-{n}");
                                n += 1;
                                if original.as_ref().is_none_or(|p| p.drive(&name).is_err())
                                    && names.insert(name.clone())
                                {
                                    d.name = name;
                                    break;
                                }
                            }
                        }
                        if d.folder.is_empty() {
                            d.folder = format!("/mnt/hddctl/{}", d.name);
                        }
                    }
                    self.page = 1;
                } else {
                    match build(
                        &self.path,
                        self.original.as_deref(),
                        &self.merged,
                        &self.disks,
                    ) {
                        Ok(text) if self.page == 2 => next = Some(Step::Save(text)),
                        Ok(_) => self.page = 2,
                        Err(e) => {
                            self.error = Some(Message::error(
                                "Check the names and folders",
                                format!("{e:#}"),
                            ))
                        }
                    }
                }
            }
        });
        next
    }
}

fn ending(serial: &str) -> &str {
    &serial[serial.char_indices().rev().nth(5).map_or(0, |(i, _)| i)..]
}

struct Picker {
    target: usize,
    current: PathBuf,
    entries: std::io::Result<Vec<PathBuf>>,
}

impl Picker {
    fn new(target: usize, text: &str) -> Self {
        let path = Path::new(text);
        let current = path
            .ancestors()
            .find(|p| p.is_dir())
            .map(Path::to_owned)
            .unwrap_or_else(home);
        let mut picker = Self {
            target,
            current,
            entries: Ok(Vec::new()),
        };
        picker.read();
        picker
    }

    fn read(&mut self) {
        self.entries = fs::read_dir(&self.current).map(|items| {
            let mut entries: Vec<_> = items
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| e.path())
                .collect();
            entries.sort();
            entries
        });
    }

    fn show(&mut self, ui: &mut Ui) -> bool {
        headline(ui, "Choose a folder");
        ui.label(self.current.display().to_string());
        let mut next = None;
        ui.horizontal(|ui| {
            if ui.button("Home").clicked() {
                next = Some(home());
            }
            if ui.button("Up one level").clicked() {
                next = self.current.parent().map(Path::to_owned);
            }
        });
        ScrollArea::vertical()
            .max_height(ui.ctx().screen_rect().height() * 0.4)
            .show(ui, |ui| match &self.entries {
                Ok(entries) => {
                    for entry in entries {
                        if ui
                            .button(
                                entry
                                    .file_name()
                                    .unwrap_or_default()
                                    .to_string_lossy()
                                    .as_ref(),
                            )
                            .clicked()
                        {
                            next = Some(entry.clone());
                        }
                    }
                }
                Err(_) => {
                    ui.label("Can’t open this folder. Check your permissions.");
                }
            });
        if let Some(path) = next {
            self.current = path;
            self.read();
        }
        ui.horizontal(|ui| {
            if ui.button("Cancel").clicked() {
                ui.close();
            }
            ui.add_enabled(self.entries.is_ok(), primary("Use this folder"))
                .clicked()
        })
        .inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn choice() -> Choice {
        Choice {
            name: "Archive".into(),
            serial: "SN-7".into(),
            folder: "/mnt/archive".into(),
            selected: true,
            ..Default::default()
        }
    }

    #[test]
    fn setup_only_creates_valid_settings_and_never_overwrites() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("nested/pool.toml");
        assert!(build(&path, None, "/mnt/archive/library", &[choice()]).is_err());
        let text = build(&path, None, "/media/shows", &[choice()])?;
        create(&path, &text)?;
        assert!(!Pool::load(&path)?.drives[0].prepare);
        assert!(create(&path, "merged = '/other'").is_err());
        assert_eq!(fs::read_to_string(&path)?, text);
        Ok(())
    }

    #[test]
    fn add_disk_keeps_the_old_settings_and_filters_unselected_drives() -> Result<()> {
        let path = Path::new("/settings/pool.toml");
        let source = "merged='/shows'\n# custom\ncatalog='local'\n[[drives]]\nname='One'\nserial='First'\nmount='/mnt/one'\n";
        let text = build(path, Some(source), "/shows", &[Choice::default(), choice()])?;
        let pool = Pool::from_text(path, &text)?;
        assert_eq!(pool.drives.len(), 2);
        assert!(text.contains("# custom"));
        assert_eq!(pool.catalog, Path::new("/settings/local"));
        assert!(build(path, Some(&text), "/shows", &[choice()]).is_err());
        Ok(())
    }
}
