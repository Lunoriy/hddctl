use super::*;
use hddctl::{
    catalog::CountSource,
    dashboard::{HISTORY, Heat},
    devices::Spin,
    names,
};
use model::size;

fn heat_strip(ui: &mut Ui, heat: &Heat, serial: &str, read: bool) {
    let history = heat.history.get(serial);
    let metric = |bytes: &hddctl::dashboard::Bytes| if read { bytes.read } else { bytes.written };
    let last = history.and_then(|h| h.back()?.as_ref()).map(metric);
    ui.horizontal(|ui| {
        ui.add_sized(
            [42., 16.],
            Label::new(
                RichText::new(if read { "READ" } else { "WRITE" })
                    .monospace()
                    .size(11.)
                    .color(MUTED),
            ),
        );
        let (rect, response) = ui.allocate_exact_size(
            vec2((ui.available_width() - 104.).max(100.), 18.),
            Sense::hover(),
        );
        let pitch = rect.width() / HISTORY as f32;
        let start = HISTORY.saturating_sub(history.map_or(0, |h| h.len()));
        let mut tooltip = String::new();
        for n in 0..HISTORY {
            let value = history
                .and_then(|h| h.get(n.checked_sub(start)?)?.as_ref())
                .map(metric);
            let level = value.map_or(0., |v| ((v as f32 + 1.).log2() / 26.).min(1.));
            let intensity = if value.is_none() {
                54
            } else {
                (85. + level * 165.) as u8
            };
            let center = pos2(rect.left() + pitch * (n as f32 + 0.5), rect.center().y);
            let bar =
                Rect::from_center_size(center, vec2((pitch * 0.66).max(1.), 2. + level * 16.));
            ui.painter()
                .rect_filled(bar, 1, Color32::from_gray(intensity));
            if let Some(mouse) = response.hover_pos()
                && (center.x - mouse.x).abs() <= pitch / 2.
            {
                tooltip = format!(
                    "{} s ago · {}",
                    (HISTORY - 1 - n) * 2,
                    value.map_or_else(|| "No sample".into(), |v| size(v.into()))
                );
            }
        }
        response.on_hover_text(tooltip);
        caption(ui, last.map_or_else(|| "—".into(), |v| size(v.into())));
    });
}

fn field(ui: &mut Ui, text: &mut String, hint: &str, focus: &mut bool, width: f32) -> bool {
    let input = ui.add(
        TextEdit::singleline(text)
            .hint_text(hint)
            .desired_width(width)
            .margin(Margin::symmetric(9, 7)),
    );
    if std::mem::take(focus) {
        input.request_focus();
    }
    input.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter))
}

fn more(ui: &mut Ui, count: usize, limit: &mut usize) {
    if count > *limit
        && ui
            .button(format!("Show more  ·  {} remaining", count - *limit))
            .clicked()
    {
        *limit += 50;
    }
}

impl Desktop {
    pub(super) fn content(&mut self, ui: &mut Ui) {
        match self.page {
            Page::Pool => self.dashboard(ui),
            Page::Library => self.library(ui),
            Page::Audit => self.audit(ui),
            Page::Wake => self.plans(ui),
            Page::Maintenance => self.maintenance(ui),
            Page::Migration => self.migration(ui),
            Page::Encryption => self.encryption(ui),
            Page::Settings => self.settings(ui),
        }
    }

    fn dashboard(&mut self, ui: &mut Ui) {
        let Some(pool) = &self.pool else { return };
        let mut sample = false;
        glass(ui, |ui| {
            ui.horizontal_wrapped(|ui|{
                headline(ui,pool.merged.display().to_string());
                ui.with_layout(Layout::right_to_left(Align::Center),|ui|{
                    sample = ui.add_enabled(self.action.is_none(),Button::new("Sample SMART"))
                        .on_hover_text("Checks awake drives, records samples and may send configured ntfy alerts").clicked();
                });
            });
            if let Some(e) = &self.disk_error {
                report(ui, &format!("Disk poll failed · {e}"));
            }
            if let Some(live) = &self.live {
                let awake = live.rows.iter().filter(|d| d.spin == Spin::Active).count();
                let asleep = live.rows.iter().filter(|d| d.spin == Spin::Standby).count();
                caption(
                    ui,
                    format!(
                        "{} DISKS    {} AWAKE    {} ASLEEP    {} UNKNOWN OR MISSING",
                        live.rows.len(),
                        awake,
                        asleep,
                        live.rows.len() - awake - asleep
                    ),
                );
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    caption(ui, "CURRENT READ");
                    ui.label(&live.activity);
                });
            } else if self.disk_error.is_none() {
                caption(ui, "Reading disk inventory…");
            }
        });
        if let Some(live) = &self.live {
            let age = live.at.elapsed().as_secs();
            if age > 5 || self.disk_error.is_some() {
                ui.label(format!("Last successful reading · {age} s ago"));
            }
            if live.rows.is_empty() {
                ui.label("No drives configured. Add [[drives]] in Settings.");
            } else {
                caption(
                    ui,
                    format!(
                        "I/O   /   {}   ·   3 MIN HISTORY   ·   BYTES PER SAMPLE",
                        live.heat.source.label()
                    ),
                );
            }
            for row in &live.rows {
                glass(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        let state = match row.spin {
                            Spin::Active => "Awake",
                            Spin::Standby => "Asleep",
                            Spin::Unknown => "Unknown",
                            Spin::Missing => "Missing",
                        };
                        let awake = row.spin == Spin::Active;
                        Frame::new()
                            .fill(if awake { WHITE } else { INK })
                            .inner_margin(Margin::symmetric(10, 4))
                            .corner_radius(12)
                            .show(ui, |ui| {
                                ui.label(RichText::new(state).size(13.).color(if awake {
                                    INK
                                } else {
                                    WHITE
                                }));
                            });
                        headline(ui, &row.name);
                        caption(ui, &row.serial);
                        if row.cold {
                            ui.label("Cold shelf");
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let free = row.free.map_or_else(|| "—".into(), size);
                            let temp = row.temperature.map_or_else(
                                || "—".into(),
                                |v| format!("{:.1} °C", v as f64 / 1000.),
                            );
                            let cached = |yes| if yes { " (cached)" } else { "" };
                            ui.monospace(format!(
                                "{temp}{}    {free} free{}",
                                cached(row.temperature.is_some() && row.spin == Spin::Standby),
                                cached(row.cached)
                            ));
                        });
                    });
                    ui.spacing_mut().item_spacing.y = 4.;
                    heat_strip(ui, &live.heat, &row.serial, true);
                    heat_strip(ui, &live.heat, &row.serial, false);
                    ui.add_space(5.);
                    if let Some(smart) = live.smart.get(&row.serial) {
                        caption(ui, format!("SMART  /  {smart}"));
                    }
                });
            }
        }
        if sample {
            self.start(ui.ctx(), Action::Sample);
        }
    }

    fn library(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let enter = field(
                ui,
                &mut self.filter,
                "Filter shows or search files and groups",
                &mut self.focus,
                ui.available_width() - 225.,
            );
            if (ui.button("Find files").clicked() || enter) && !self.filter.trim().is_empty() {
                self.request(Some(Query::Files(self.filter.clone())));
            }
            if ui.button("All shows").clicked() {
                self.filter.clear();
                self.request(Some(Query::Shows));
            }
        });
        let mut files = None;
        let mut counts = None;
        let mut wake = None;
        match &self.data {
            Some(Data::Shows(shows)) => {
                let filter = names::show_key(&self.filter);
                let selected: Vec<_> = shows.iter().filter(|s| s.key.contains(&filter)).collect();
                caption(ui, format!("{} SHOWS   /   LOCAL CATALOG", selected.len()));
                for show in selected.iter().take(self.limit) {
                    glass(ui, |ui| {
                        headline(ui, &show.show);
                        ui.horizontal_wrapped(|ui| {
                            if ui.button("Files").clicked() {
                                files = Some(show.show.clone());
                            }
                            if ui.button("Counts").clicked() {
                                counts = Some((
                                    show.show.clone(),
                                    show.seasons.first().copied().unwrap_or(1),
                                ));
                            }
                            if ui.button("Wake preview").clicked() {
                                wake = Some(show.show.clone());
                            }
                            caption(
                                ui,
                                show.seasons
                                    .iter()
                                    .map(|s| format!("S{s:02}"))
                                    .collect::<Vec<_>>()
                                    .join(" · "),
                            );
                        });
                    });
                }
                more(ui, selected.len(), &mut self.limit);
            }
            Some(Data::Files(hits)) => {
                if let Some(Query::Files(query)) = &self.query {
                    caption(ui, format!("{} FILES   /   {query}", hits.len()));
                }
                for hit in hits.iter().take(self.limit) {
                    glass(ui, |ui| {
                        let drive = self
                            .pool
                            .as_ref()
                            .and_then(|p| p.drives.iter().find(|d| d.serial == hit.serial))
                            .map_or(hit.serial.as_str(), |d| &d.name);
                        caption(
                            ui,
                            format!(
                                "{drive}   /   {}   {}",
                                size(hit.size.into()),
                                hit.group.as_deref().unwrap_or_default()
                            ),
                        );
                        report(ui, &hit.path.to_string_lossy());
                    });
                }
                more(ui, hits.len(), &mut self.limit);
            }
            _ => (),
        }
        if let Some(query) = files {
            self.filter.clone_from(&query);
            self.request(Some(Query::Files(query)));
        }
        if let Some((title, season)) = counts {
            self.count_form(title, season);
        }
        if let Some(title) = wake {
            self.wake = title;
            self.go(Page::Wake);
        }
    }

    fn count_form(&mut self, title: String, season: u32) {
        self.title = title;
        self.season = season;
        self.section = Section::Counts;
        self.go(Page::Audit);
        self.prefill_count = true;
    }

    fn audit(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            for section in Section::ALL {
                if ui
                    .selectable_label(self.section == section, format!("{section:?}"))
                    .clicked()
                {
                    self.section = section;
                    self.go(Page::Audit);
                }
            }
        });
        if self.section == Section::Counts {
            self.counts(ui);
            return;
        }
        field(
            ui,
            &mut self.filter,
            "Filter findings by show",
            &mut self.focus,
            ui.available_width() - 24.,
        );
        let mut selected = None;
        if let Some(Data::Findings { notices, shows }) = &self.data {
            report(ui, notices);
            let filter = names::show_key(&self.filter);
            let matches: Vec<_> = shows
                .iter()
                .filter(|(name, _)| names::show_key(name).contains(&filter))
                .collect();
            caption(ui, format!("{} SHOWS WITH FINDINGS", matches.len()));
            for (name, details) in matches.iter().take(self.limit) {
                glass(ui, |ui| {
                    headline(ui, name);
                    report(ui, details);
                    if self.section == Section::Missing && ui.button("Set expected count").clicked()
                    {
                        selected = Some(name.clone());
                    }
                });
            }
            more(ui, matches.len(), &mut self.limit);
        }
        if let Some(name) = selected {
            self.count_form(name, 1);
        }
    }

    fn counts(&mut self, ui: &mut Ui) {
        if self.prefill_count && self.error.is_none() {
            ui.spinner();
            return;
        }
        glass(ui, |ui| {
            headline(ui, "Expected episodes");
            field(
                ui,
                &mut self.title,
                "Show title",
                &mut self.focus,
                ui.available_width() - 22.,
            );
            ui.horizontal_wrapped(|ui| {
                ui.label("Season");
                ui.add(DragValue::new(&mut self.season).range(0..=999));
                ui.label("Episodes");
                ui.add(DragValue::new(&mut self.episodes).range(1..=hddctl::names::MAX_EPISODE));
                if ui
                    .add_enabled(
                        self.action.is_none() && !self.title.trim().is_empty(),
                        primary("Set manual count"),
                    )
                    .clicked()
                {
                    self.start(
                        ui.ctx(),
                        Action::Count {
                            title: self.title.clone(),
                            season: self.season,
                            episodes: self.episodes,
                        },
                    );
                }
            });
            ui.separator();
            ui.label("AniList looks up cataloged titles online. Manual counts take priority.");
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(self.action.is_none(), Button::new("Preview AniList sync"))
                    .clicked()
                {
                    self.start(ui.ctx(), Action::AniList { apply: false });
                }
                if ui
                    .add_enabled(
                        self.action.is_none() && self.anilist_preview,
                        Button::new("Apply AniList sync"),
                    )
                    .clicked()
                {
                    self.start(ui.ctx(), Action::AniList { apply: true });
                }
            });
        });
        if let Some(Data::Counts(entries, gaps)) = &self.data {
            glass(ui, |ui| {
                headline(ui, "Episode gaps");
                report(ui, gaps);
            });
            caption(ui, format!("EXPECTED COUNTS   /   {}", entries.len()));
            for entry in entries.iter().take(self.limit) {
                ui.horizontal_wrapped(|ui| {
                    let source = match entry.source {
                        CountSource::Manual => "Manual",
                        CountSource::Anilist => "AniList",
                    };
                    if ui.button("Edit").clicked() {
                        self.title.clone_from(&entry.show);
                        self.season = entry.season;
                        self.episodes = entry.episodes;
                    }
                    ui.label(format!(
                        "{}  S{:02}  ·  {} episodes  ·  {source}",
                        entry.show, entry.season, entry.episodes
                    ));
                });
            }
            more(ui, entries.len(), &mut self.limit);
        }
    }
    fn plans(&mut self, ui: &mut Ui) {
        glass(ui, |ui| {
            headline(ui, "Wake by show");
            ui.label("Previewing may probe disks. Only Wake applies the selected plan.");
            ui.horizontal(|ui| {
                let previous = self.wake.clone();
                let enter = field(
                    ui,
                    &mut self.wake,
                    "Cataloged show title",
                    &mut self.focus,
                    ui.available_width() - 180.,
                );
                if previous != self.wake {
                    self.request(None);
                }
                if (ui.button("Preview wake").clicked() || enter) && !self.wake.trim().is_empty() {
                    self.request(Some(Query::Wake(self.wake.clone())));
                }
            });
        });
        if ui.button("Preview full pool plan").clicked() {
            self.request(Some(Query::Plan));
        }
        let mut action = None;
        match &self.data {
            Some(Data::Wake(preview)) => glass(ui, |ui| {
                headline(ui, format!("{}   /   {}", preview.title, preview.name));
                caption(ui, &preview.serial);
                report(ui, &preview.plan.to_string());
                if ui
                    .add_enabled(
                        self.action.is_none(),
                        primary(&format!("Wake {}", preview.name)),
                    )
                    .clicked()
                {
                    action = Some(Action::Wake(preview.clone()));
                }
            }),
            Some(Data::Text(text)) => glass(ui, |ui| {
                caption(ui, "POOL PLAN   /   PREVIEW ONLY");
                report(ui, text);
            }),
            _ => (),
        }
        if let Some(action) = action {
            self.start(ui.ctx(), action);
        }
    }

    fn maintenance(&mut self, ui: &mut Ui) {
        let Some(pool) = &self.pool else { return };
        if let Some(Data::Maintenance { scrub, cache }) = &self.data {
            glass(ui, |ui| {
                headline(ui, scrub);
                caption(
                    ui,
                    format!(
                        "{} MB/s   ·   {} day cycle   ·   {} s idle grace",
                        pool.scrub.rate_mbps, pool.scrub.cycle_days, pool.scrub.idle_grace_seconds
                    ),
                );
            });
            glass(ui, |ui| {
                headline(
                    ui,
                    if pool.binge_cache {
                        "Binge cache enabled"
                    } else {
                        "Binge cache disabled"
                    },
                );
                report(ui, &pool.binge_cache_path.to_string_lossy());
                let limit = pool.binge_cache_max_bytes;
                match cache {
                    Ok((count, used)) if pool.binge_cache => {
                        ui.add(
                            ProgressBar::new(*used as f32 / limit as f32)
                                .fill(WHITE)
                                .desired_height(6.),
                        );
                        ui.label(format!(
                            "{count} episodes   ·   {} of {}",
                            size((*used).into()),
                            size(limit.into())
                        ));
                    }
                    Ok(_) => caption(ui, format!("{} limit", size(limit.into()))),
                    Err(e) => report(ui, &format!("{e:#}")),
                }
                ui.label("The hddctl watcher prefetches episodes from awake drives.");
            });
            if ui.button("Edit settings").clicked() {
                self.go(Page::Settings);
            }
        }
    }

    fn migration(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            if ui
                .selectable_label(self.query == Some(Query::Journal), "Journal")
                .clicked()
            {
                self.request(Some(Query::Journal));
            }
            if ui
                .selectable_label(self.query == Some(Query::Migration), "Preview migration")
                .clicked()
            {
                self.request(Some(Query::Migration));
            }
        });
        caption(ui, "READ ONLY   /   MERGERFS TO BUILT-IN FUSE");
        if let Some(Data::Text(text)) = &self.data {
            glass(ui, |ui| report(ui, text));
        }
    }

    fn encryption(&mut self, ui: &mut Ui) {
        if let Some(pool) = &self.pool {
            glass(ui, |ui| {
                headline(
                    ui,
                    if pool.encryption.enabled {
                        "LUKS2 auto-unlock enabled"
                    } else {
                        "LUKS2 auto-unlock disabled"
                    },
                );
                caption(ui, "KEY FILE");
                report(ui, &pool.encryption.key_file.to_string_lossy());
                ui.label("Read-only inspection may wake drives to read disk signatures.");
            });
        }
        if ui.button("Inspect encryption status").clicked() {
            self.request(Some(Query::Encryption));
        }
        if let Some(Data::Encryption(rows)) = &self.data {
            if rows.is_empty() {
                ui.label("No drives configured.");
            }
            for (name, status) in rows {
                glass(ui, |ui| {
                    headline(ui, name);
                    ui.label(status);
                });
            }
        }
    }

    fn settings(&mut self, ui: &mut Ui) {
        let editable = self.action.is_none();
        if self.config.is_none() {
            glass(ui, |ui| {
                headline(ui, "Open a pool");
                ui.label("Enter the path to your hddctl configuration. For a new pool, copy pool.example.toml and set your disk serials first.");
            });
        }
        ui.horizontal(|ui| {
            let unlocked = editable && !self.dirty();
            let enter = ui
                .add_enabled_ui(unlocked, |ui| {
                    field(
                        ui,
                        &mut self.path,
                        "Path to pool.toml",
                        &mut false,
                        ui.available_width() - 135.,
                    )
                })
                .inner;
            if ui.add_enabled(unlocked, Button::new("Load file")).clicked() || (unlocked && enter) {
                self.open(ui.ctx(), self.path.clone().into());
                self.go(Page::Settings);
            }
        });
        if let Some(error) = &self.config_error {
            report(ui, error);
        }
        let Some(config) = &self.config else {
            return;
        };
        if self.path != config.path.to_string_lossy() {
            caption(ui, format!("Still using {}", config.path.display()));
            return;
        }
        let original = config.text.clone();
        let parsed = Pool::from_text(&config.path, &self.draft);
        ui.add_enabled_ui(editable, |ui| {
            glass(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(self.dirty() && parsed.is_ok(), primary("Save settings"))
                        .on_hover_text("Ctrl+S")
                        .clicked()
                    {
                        self.start(ui.ctx(), Action::Save(self.draft.clone()));
                    }
                    if ui
                        .add_enabled(self.dirty(), Button::new("Discard edits"))
                        .clicked()
                    {
                        self.draft = original;
                    }
                    caption(ui, if self.dirty() { "UNSAVED" } else { "SAVED" });
                });
                match parsed {
                    Ok(pool) => {
                        ui.horizontal_wrapped(|ui| {
                            for (label, key, mut value) in [
                                ("Binge cache", "binge_cache", pool.binge_cache),
                                ("Habit spin-up", "habit_spin_up", pool.habit_spin_up),
                                (
                                    "FUSE wake on open",
                                    "fuse.wake_on_open",
                                    pool.fuse.wake_on_open,
                                ),
                                ("FUSE read only", "fuse.read_only", pool.fuse.read_only),
                            ] {
                                if ui.checkbox(&mut value, label).changed() {
                                    model::edit_value(&mut self.draft, key, value);
                                }
                            }
                        });
                        ui.collapsing("Timing and scrub limits", |ui| {
                            Grid::new("timing").show(ui, |ui| {
                                for (label, key, mut value) in [
                                    (
                                        "Cold shelf after (days)",
                                        "cold_shelf_days",
                                        pool.cold_shelf_days,
                                    ),
                                    (
                                        "Habit lead (minutes)",
                                        "habit_lead_minutes",
                                        u32::from(pool.habit_lead_minutes),
                                    ),
                                    (
                                        "Wake timeout (s)",
                                        "fuse.wake_timeout_seconds",
                                        pool.fuse.wake_timeout_seconds,
                                    ),
                                    ("Scrub rate (MB/s)", "scrub.rate_mbps", pool.scrub.rate_mbps),
                                    (
                                        "Scrub cycle (days)",
                                        "scrub.cycle_days",
                                        pool.scrub.cycle_days,
                                    ),
                                    (
                                        "Idle grace (s)",
                                        "scrub.idle_grace_seconds",
                                        pool.scrub.idle_grace_seconds,
                                    ),
                                ] {
                                    ui.label(label);
                                    if ui.add(DragValue::new(&mut value)).changed() {
                                        model::edit_value(&mut self.draft, key, i64::from(value));
                                    }
                                    ui.end_row();
                                }
                            });
                        });
                    }
                    Err(e) => report(ui, &format!("{e:#}")),
                }
                caption(ui, "TOML   /   ALL KEYS");
                ui.add(
                    TextEdit::multiline(&mut self.draft)
                        .code_editor()
                        .desired_width(f32::INFINITY)
                        .desired_rows(14),
                );
            });
        });
    }
}
