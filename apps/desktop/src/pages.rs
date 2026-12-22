use super::*;
use hddctl::dashboard::DiskRow;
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
            Page::Drives => self.drives(ui),
            Page::Counts => self.counts(ui),
            Page::Library => self.library(ui),
            Page::Audit | Page::Missing => self.audit(ui),
            Page::Wake => self.plans(ui),
            Page::Maintenance => self.maintenance(ui),
            Page::Migration => self.migration(ui),
            Page::Encryption => self.encryption(ui),
            Page::Settings | Page::Files => self.settings(ui),
        }
    }

    fn library(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let enter = field(
                ui,
                &mut self.filter,
                "Search shows or files",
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
        if ui
            .add_enabled(self.action.is_none(), Button::new("Update my shows"))
            .clicked()
        {
            self.start(ui.ctx(), Action::UpdateShows);
        }
        let mut files = None;
        let mut counts = None;
        let mut wake = None;
        match &self.data {
            Some(Data::Shows(shows)) => {
                let filter = names::show_key(&self.filter);
                let selected: Vec<_> = shows.iter().filter(|s| s.key.contains(&filter)).collect();
                if shows.is_empty() {
                    status(
                        ui,
                        Icon::Library,
                        "Your show list is empty",
                        "Connect your drives and choose Update my shows to start browsing.",
                    );
                } else if selected.is_empty() {
                    ui.label("No shows match that name.");
                } else {
                    caption(ui, summary::quantity(selected.len() as u64, "show"));
                }
                for show in selected.iter().take(self.limit) {
                    glass(ui, |ui| {
                        headline(ui, &show.show);
                        ui.horizontal_wrapped(|ui| {
                            if ui.button("Files").clicked() {
                                files = Some(show.show.clone());
                            }
                            if ui.button("Episode counts").clicked() {
                                counts = Some((
                                    show.show.clone(),
                                    show.seasons.first().copied().unwrap_or(1),
                                ));
                            }
                            if ui.button("Find drive").clicked() {
                                wake = Some(show.show.clone());
                            }
                            caption(
                                ui,
                                show.seasons
                                    .iter()
                                    .map(|s| format!("Season {s}"))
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
                    caption(ui, format!("{} files matching {query}", hits.len()));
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
                        ui.label(
                            hit.path
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .as_ref(),
                        );
                        details(ui, &hit.path.to_string_lossy());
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
        self.go(Page::Counts);
        self.prefill_count = true;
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
                        primary("Save episode count"),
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
            ui.label(
                "AniList can look up episode totals online. Your own counts always take priority.",
            );
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(self.action.is_none(), Button::new("Look up on AniList"))
                    .clicked()
                {
                    self.start(ui.ctx(), Action::AniList { apply: false });
                }
                if ui
                    .add_enabled(
                        self.action.is_none() && self.anilist_preview,
                        Button::new("Use AniList counts"),
                    )
                    .clicked()
                {
                    self.start(ui.ctx(), Action::AniList { apply: true });
                }
            });
        });
        if let Some(Data::Counts(entries, gaps)) = &self.data {
            glass(ui, |ui| {
                headline(ui, "Compare your episodes with saved totals");
                details(ui, gaps);
            });
            caption(ui, format!("Saved counts · {}", entries.len()));
            for entry in entries.iter().take(self.limit) {
                ui.horizontal_wrapped(|ui| {
                    let source = match entry.source {
                        CountSource::Manual => "You",
                        CountSource::Anilist => "AniList",
                    };
                    if ui.button("Edit").clicked() {
                        self.title.clone_from(&entry.show);
                        self.season = entry.season;
                        self.episodes = entry.episodes;
                    }
                    ui.label(format!(
                        "{}  ·  Season {}  ·  {} episodes  ·  {source}",
                        entry.show, entry.season, entry.episodes
                    ));
                });
            }
            more(ui, entries.len(), &mut self.limit);
        }
    }

    fn dashboard(&mut self, ui: &mut Ui) {
        if let Some(error) = &self.disk_error {
            problem(
                ui,
                &Message::error("Couldn’t check your drives", error.clone()),
            );
        } else if let Some(live) = &self.live {
            let (ok, title, body) = if live.at.elapsed().as_secs() > 6 {
                (
                    false,
                    "Waiting for a fresh reading".into(),
                    "The information below may be out of date.".into(),
                )
            } else {
                summary::overview(live)
            };
            let awake = live.rows.iter().filter(|r| r.spin == Spin::Active).count();
            let sleeping = live.rows.iter().filter(|r| r.spin == Spin::Standby).count();
            let mut drives = false;
            glass(ui, |ui| {
                ui.add_space(10.);
                ui.vertical_centered(|ui| {
                    let (r, _) = ui.allocate_exact_size(Vec2::splat(88.), Sense::hover());
                    for (radius, alpha) in [(44., 10), (36., 18), (29., 31)] {
                        ui.painter().circle_filled(
                            r.center(),
                            radius,
                            Color32::from_white_alpha(alpha),
                        );
                    }
                    icon(
                        ui.painter(),
                        r.center(),
                        18.,
                        if ok { Icon::Check } else { Icon::Alert },
                        WHITE,
                    );
                    ui.label(RichText::new(title).size(30.).strong());
                    caption(ui, body);
                    ui.add_space(3.);
                    drives = ui.add(primary("View my drives")).clicked();
                });
                ui.add_space(8.);
                ui.separator();
                ui.columns(3, |cols| {
                    for (col, (value, label)) in cols.iter_mut().zip([
                        (live.rows.len(), "Total drives"),
                        (awake, "Awake"),
                        (sleeping, "Asleep"),
                    ]) {
                        col.vertical_centered(|ui| {
                            ui.label(RichText::new(value.to_string()).size(23.));
                            caption(ui, label);
                        });
                    }
                });
            });
            if drives {
                self.go(Page::Drives);
                return;
            }
        } else {
            status(
                ui,
                Icon::Drives,
                "Checking your drives",
                "This usually takes a few seconds.",
            );
        }
        ui.add_space(4.);
        headline(ui, "Quick actions");
        glass(ui, |ui| {
            if nav(ui, "Check my library", Icon::Check, false, false).clicked() {
                self.ask_library();
            }
            if nav(ui, "Find missing episodes", Icon::Search, false, false).clicked() {
                self.ask_check(
                    Query::Audit(Section::Missing),
                    "Find missing episodes",
                    "Compare the saved episode list with your season totals. Your drives can stay asleep.",
                );
            }
            self.add_disk_button(ui);
        });
    }

    fn drives(&mut self, ui: &mut Ui) {
        let mut action = None;
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(self.action.is_none(), primary("Check drive health"))
                .clicked()
            {
                action = Some(Action::Sample);
            }
            help(
                ui,
                "SMART is a built-in health report. Sleeping drives keep earlier readings.",
            );
        });
        if let Some(error) = &self.disk_error {
            problem(
                ui,
                &Message::error("Couldn’t refresh your drives", error.clone()),
            );
        }
        if let Some(live) = &self.live {
            if live.at.elapsed().as_secs() > 6 {
                ui.label("Showing an older reading while we wait for an update.");
            }
            for row in &live.rows {
                ui.push_id(&row.serial, |ui| {
                    glass(ui, |ui| {
                        if self.drive_card(ui, live, row) {
                            action = Some(Action::Drive(row.name.clone()));
                        }
                    });
                });
            }
            glass(ui, |ui| {
                headline(ui, "Recent activity");
                let current = match live.activity.as_str() {
                    "Merged view is unmounted." => "The library folder is offline.",
                    "No recent reads." => "No recent playback.",
                    s if s.starts_with("Read tracking unavailable") => {
                        "Can’t see which files are in use."
                    }
                    s => s,
                };
                ui.label(current);
                ui.collapsing("Details", |ui| {
                    if let Some(pool) = &self.pool {
                        caption(ui, "Library folder");
                        report(ui, &pool.merged.to_string_lossy());
                    }
                    if current != live.activity {
                        report(ui, &live.activity);
                    }
                });
            });
        }
        if let Some(action) = action {
            self.start(ui.ctx(), action);
        }
    }

    fn drive_card(&self, ui: &mut Ui, live: &Live, row: &DiskRow) -> bool {
        let mut wake = false;

        let state = match row.spin {
            Spin::Active => "Awake",
            Spin::Standby => "Asleep",
            Spin::Unknown => "Status unknown",
            Spin::Missing => "Disconnected",
        };
        let smart = live.smart.get(&row.serial).map(String::as_str);
        ui.horizontal(|ui| {
            symbol(
                ui,
                if row.spin == Spin::Missing {
                    Icon::Alert
                } else {
                    Icon::Drives
                },
            );
            ui.vertical(|ui| {
                headline(ui, format!("{}   ·   {state}", row.name));
                caption(ui, summary::health(smart));
            });
        });
        ui.horizontal_wrapped(|ui| {
            if let Some(temp) = row.temperature {
                ui.label(format!(
                    "{:.1} °C{}",
                    temp as f64 / 1000.,
                    if row.spin == Spin::Standby {
                        " last recorded"
                    } else {
                        ""
                    }
                ));
            }
            if let Some(space) = row.free {
                ui.label(format!(
                    "{} free{}",
                    size(space),
                    if row.cached { " last recorded" } else { "" }
                ));
            }
            if row.cold {
                ui.label("Set aside to save power");
            }
            if row.spin == Spin::Missing {
                caption(ui, "Check the drive’s power and cable before trying again.");
            } else if row.spin != Spin::Active || row.free.is_none() {
                wake = ui
                    .add_enabled(self.action.is_none(), Button::new("Wake this drive"))
                    .clicked();
            }
        });
        ui.collapsing("Details", |ui| {
            caption(ui, format!("Serial number · {}", row.serial));
            if let Some(d) = self.pool.as_ref().and_then(|p| p.drive(&row.name).ok()) {
                ui.label(d.mount.display().to_string());
            }
            if let Some(text) = smart {
                ui.label("Latest SMART health report");
                report(ui, text);
            }
            ui.horizontal_wrapped(|ui| {
                caption(
                    ui,
                    format!("Activity over 3 minutes · {}", live.heat.source.label()),
                );
                help(
                    ui,
                    "Taller bars mean more data was read or written. Hover for amounts.",
                );
            });
            heat_strip(ui, &live.heat, &row.serial, true);
            heat_strip(ui, &live.heat, &row.serial, false);
        });
        wake
    }

    fn ask_library(&mut self) {
        self.ask_check(
            Query::Audit(Section::All),
            "Check my library",
            "Check saved shows for missing episodes, extra copies and playback problems. \
             No files will change.",
        );
    }

    fn audit(&mut self, ui: &mut Ui) {
        if self.page == Page::Audit {
            if self.query.is_none() {
                glass(ui, |ui| {
                    headline(ui, "Is anything missing or hard to play?");
                    ui.label("We can check your saved show list while your drives sleep.");
                    if ui.add(primary("Check my library")).clicked() {
                        self.ask_library();
                    }
                });
                return;
            }
            ui.horizontal_wrapped(|ui| {
                for (section, name) in Section::CHECKS.into_iter().zip([
                    "All issues",
                    "Missing episodes",
                    "Extra copies",
                    "Playback issues",
                    "Compare quality",
                    "Space used",
                ]) {
                    if ui
                        .selectable_label(self.query == Some(Query::Audit(section)), name)
                        .clicked()
                    {
                        self.filter.clear();
                        self.request(Some(Query::Audit(section)));
                    }
                }
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                if ui.button("Edit episode counts").clicked() {
                    self.go(Page::Counts);
                }
                help(
                    ui,
                    "Add a season’s total to find missing episodes at the end of a season.",
                );
            });
        }
        let mut selected = None;
        if let Some(Data::Findings { shows, notices }) = &self.data {
            let missing: u64 = shows.iter().map(|s| s.missing).sum();
            let unscanned = notices.contains("[no catalog scan]");
            let missing_only = self.query == Some(Query::Audit(Section::Missing));
            let summary = if missing_only && missing > 0 {
                let affected: Vec<_> = shows.iter().filter(|s| s.missing > 0).collect();
                let location = if affected.len() == 1 {
                    affected[0].name.clone()
                } else {
                    summary::quantity(affected.len() as u64, "show")
                };
                format!(
                    "{} missing in {location}",
                    summary::quantity(missing, "episode")
                )
            } else if shows.is_empty() && unscanned {
                "Some drives haven’t been checked yet".into()
            } else if missing_only {
                "No missing episodes found".into()
            } else if shows.is_empty() {
                "No issues found in the saved list".into()
            } else if self.query == Some(Query::Audit(Section::Storage)) {
                format!(
                    "Space used by {}",
                    summary::quantity(shows.len() as u64, "show")
                )
            } else {
                format!("Review {}", summary::quantity(shows.len() as u64, "show"))
            };
            glass(ui, |ui| {
                headline(ui, summary);
                if unscanned {
                    ui.label("Some drives have no saved list. Connect them and choose Update my shows in Library.");
                } else {
                    caption(
                        ui,
                        "Based on your saved show list. Your files haven’t changed.",
                    );
                }
                details(ui, notices);
            });
            if !shows.is_empty() {
                field(
                    ui,
                    &mut self.filter,
                    "Filter by show",
                    &mut self.focus,
                    ui.available_width() - 24.,
                );
                let filter = names::show_key(&self.filter);
                let found: Vec<_> = shows
                    .iter()
                    .filter(|s| names::show_key(&s.name).contains(&filter))
                    .collect();
                for item in found.iter().take(self.limit) {
                    ui.push_id(&item.name, |ui| {
                        glass(ui, |ui| {
                            headline(ui, &item.name);
                            ui.label(&item.description);
                            if let Some(season) = item.season
                                && ui.button("Edit episode count").clicked()
                            {
                                selected = Some((item.name.clone(), season));
                            }
                            details(ui, &item.details);
                        })
                    });
                }
                if found.is_empty() {
                    ui.label("No shows match that name.");
                }
                more(ui, found.len(), &mut self.limit);
            }
        }
        if let Some((title, season)) = selected {
            self.count_form(title, season);
        }
    }

    fn plans(&mut self, ui: &mut Ui) {
        glass(ui, |ui| {
            headline(ui, "Which show do you want to watch?");
            caption(
                ui,
                "Looking for a drive may wake it. You’ll review the choice before opening its folder.",
            );
            ui.horizontal_wrapped(|ui| {
                let previous = self.wake.clone();
                let enter = field(
                    ui,
                    &mut self.wake,
                    "Show title",
                    &mut self.focus,
                    ui.available_width() - 175.,
                );
                if self.wake != previous {
                    self.request(None);
                }
                if (ui.add(primary("Find drive")).clicked() || enter)
                    && !self.wake.trim().is_empty()
                {
                    self.request(Some(Query::Wake(self.wake.clone())));
                }
            });
        });
        let mut wake = None;
        if let Some(Data::Wake(preview)) = &self.data {
            glass(ui, |ui| {
                headline(ui, format!("{} is on {}", preview.title, preview.name));
                if ui
                    .add_enabled(self.action.is_none(), primary("Wake this drive"))
                    .clicked()
                {
                    wake = Some(preview.clone());
                }
                details(
                    ui,
                    &format!("Serial number · {}\n{}", preview.serial, preview.plan),
                );
            });
        }
        if let Some(preview) = wake {
            self.start(ui.ctx(), Action::Wake(preview));
        }
        if ui.button("Preview all drive changes").clicked() {
            self.ask_check(
                Query::Plan,
                "Preview drive changes",
                "Checking the drives may wake them. This only shows what hddctl would change.",
            );
        }
        if let Some(Data::Plan(text, count)) = &self.data {
            glass(ui, |ui| {
                if text.lines().any(|l| l.starts_with("Blocked:")) {
                    headline(ui, "Some changes are blocked");
                } else {
                    headline(
                        ui,
                        format!("{} planned", summary::quantity(*count as u64, "step")),
                    );
                }
                ui.label("No changes made. Review the details for any drives that need attention.");
                details(ui, text);
            });
        }
    }
    fn maintenance(&mut self, ui: &mut Ui) {
        let Some(pool) = &self.pool else { return };
        if let Some(Data::Maintenance { scrub, cache }) = &self.data {
            glass(ui, |ui| {
                let state = if scrub.starts_with("Scrub: inactive") {
                    "No file check is running"
                } else if scrub.starts_with("Scrub: paused") {
                    "File checks are paused"
                } else if scrub.starts_with("Scrub: ready") {
                    "Ready to check files"
                } else if scrub.starts_with("Scrub: ") {
                    "Checking files"
                } else {
                    "Couldn’t read the file check status"
                };
                headline(ui, state);
                caption(
                    ui,
                    format!(
                        "Background checks look for changes to your files every {} days and pause during playback.",
                        pool.scrub.cycle_days
                    ),
                );
                details(
                    ui,
                    &format!(
                        "{scrub}\n{} MB/s limit · {} seconds before resuming",
                        pool.scrub.rate_mbps, pool.scrub.idle_grace_seconds
                    ),
                );
            });
            glass(ui, |ui| {
                headline(
                    ui,
                    if pool.binge_cache {
                        "Next episodes are saved for faster playback"
                    } else {
                        "Faster playback is off"
                    },
                );
                caption(
                    ui,
                    "When enabled, the background service can save temporary copies of upcoming episodes while a drive is awake.",
                );
                let limit = pool.binge_cache_max_bytes;
                match cache {
                    Ok((count, used)) if pool.binge_cache => {
                        ui.add(
                            ProgressBar::new(*used as f32 / limit as f32)
                                .fill(WHITE)
                                .desired_height(7.),
                        );
                        ui.label(format!(
                            "{} saved · {} of {}",
                            summary::quantity(*count as u64, "episode"),
                            size((*used).into()),
                            size(limit.into())
                        ));
                    }
                    Ok(_) => caption(ui, format!("Space limit · {}", size(limit.into()))),
                    Err(e) => problem(
                        ui,
                        &Message::error("Couldn’t check temporary storage", format!("{e:#}")),
                    ),
                }
                details(ui, &pool.binge_cache_path.to_string_lossy());
            });
            if ui.button("Change preferences").clicked() {
                self.go(Page::Settings);
            }
        }
    }

    fn migration(&mut self, ui: &mut Ui) {
        if let Some(Data::Text(text)) = &self.data {
            let title = if self.query == Some(Query::Migration) {
                "Preview ready"
            } else if text.contains("No migration journal.") {
                "No previous move found"
            } else {
                "Your last library move"
            };
            glass(ui, |ui| {
                headline(ui, title);
                caption(ui, "You can review the steps here. No files will be moved.");
                details(ui, text);
            });
        }
        if self.query == Some(Query::Journal) {
            if ui.add(primary("Preview the move")).clicked() {
                self.ask_check(
                    Query::Migration,
                    "Preview the move",
                    "See which shows would move. This can take a few minutes.",
                );
            }
        } else if ui.button("Show previous move").clicked() {
            self.request(Some(Query::Journal));
        }
    }

    fn encryption(&mut self, ui: &mut Ui) {
        if let Some(pool) = &self.pool {
            glass(ui, |ui| {
                headline(
                    ui,
                    if pool.encryption.enabled {
                        "Automatic unlocking is on"
                    } else {
                        "Automatic unlocking is off"
                    },
                );
                caption(
                    ui,
                    "Locked drives keep their files private until you unlock them.",
                );
                details(
                    ui,
                    &format!(
                        "Unlock key location · {}",
                        pool.encryption.key_file.display()
                    ),
                );
            });
        }
        if ui.add(primary("Check drive protection")).clicked() {
            self.ask_check(
                Query::Encryption,
                "Check drive protection",
                "This may wake your drives. Locked drives will stay locked.",
            );
        }
        if let Some(Data::Encryption(rows)) = &self.data {
            for (name, text) in rows {
                let label = if text.starts_with("encrypted yes") {
                    if text.contains("unlocked yes") {
                        "Protected and unlocked"
                    } else {
                        "Protected and locked"
                    }
                } else if text.starts_with("encrypted no") {
                    "No encryption found"
                } else {
                    "Couldn’t check protection"
                };
                ui.push_id(name, |ui| {
                    glass(ui, |ui| {
                        headline(ui, format!("{name}   ·   {label}"));
                        if text.contains("key file missing") {
                            caption(ui, "The file used for automatic unlocking is missing.");
                        }
                        details(ui, text);
                    })
                });
            }
        }
    }

    fn settings(&mut self, ui: &mut Ui) {
        let editable = self.action.is_none();
        if self.page == Page::Files {
            glass(ui, |ui| {
                headline(ui, "Open settings");
                ui.horizontal(|ui| {
                    let enabled = editable && !self.dirty();
                    let enter = ui
                        .add_enabled_ui(enabled, |ui| {
                            field(
                                ui,
                                &mut self.path,
                                "Path to your settings file",
                                &mut false,
                                ui.available_width() - 136.,
                            )
                        })
                        .inner;
                    if ui.add_enabled(enabled, Button::new("Open file")).clicked()
                        || (enabled && enter)
                    {
                        self.open(ui.ctx(), self.path.clone().into());
                    }
                });
                if let Some(e) = &self.config_error {
                    problem(
                        ui,
                        &Message::error("Couldn’t open these settings", e.clone()),
                    );
                }
            });
            if let Some(loaded) = &self.config
                && self.path != loaded.path.to_string_lossy()
            {
                caption(ui, format!("Still using {}", loaded.path.display()));
                return;
            }
            if self.config.is_none() {
                if ui.button("Set up a new library").clicked() {
                    self.wizard = Some(setup::Wizard::new(
                        ui.ctx(),
                        self.path.clone().into(),
                        None,
                        None,
                    ));
                }
                return;
            }
        }
        let Some(config) = &self.config else { return };
        let original = config.text.clone();
        let parsed = Pool::from_text(&config.path, &self.draft);
        let valid = parsed.is_ok();
        ui.add_enabled_ui(editable, |ui| {
            if self.page == Page::Files {
                glass(ui, |ui| {
                    headline(ui, "Advanced settings");
                    caption(
                        ui,
                        "Edit the full settings file here. Only save changes you understand.",
                    );
                    ui.add(
                        TextEdit::multiline(&mut self.draft)
                            .code_editor()
                            .desired_width(f32::INFINITY)
                            .desired_rows(10),
                    );
                });
            } else if let Ok(pool) = &parsed {
                glass(ui, |ui| {
                    headline(ui, "Playback");
                    for (label, key, mut value, hint) in [
                        (
                            "Save upcoming episodes for faster playback",
                            "binge_cache",
                            pool.binge_cache,
                            "Keeps temporary copies within your storage limit.",
                        ),
                        (
                            "Wake drives before I usually watch",
                            "habit_spin_up",
                            pool.habit_spin_up,
                            "Uses your viewing history to predict when you’ll watch.",
                        ),
                        (
                            "Wake a drive when I open a file",
                            "fuse.wake_on_open",
                            pool.fuse.wake_on_open,
                            "Applies to hddctl’s built-in library folder.",
                        ),
                        (
                            "Prevent edits in the library folder",
                            "fuse.read_only",
                            pool.fuse.read_only,
                            "Makes the built-in library folder read only.",
                        ),
                    ] {
                        ui.horizontal_wrapped(|ui| {
                            if ui.checkbox(&mut value, label).changed() {
                                model::edit_value(&mut self.draft, key, value);
                            }
                            help(ui, hint);
                        });
                    }
                });
                glass(ui, |ui| {
                    headline(ui, "Timing and file checks");
                    for (label, key, mut value, min, max) in [
                        (
                            "Set aside unused drives after (days)",
                            "cold_shelf_days",
                            pool.cold_shelf_days,
                            0,
                            u32::MAX,
                        ),
                        (
                            "Wake before playback (minutes)",
                            "habit_lead_minutes",
                            pool.habit_lead_minutes.into(),
                            1,
                            60,
                        ),
                        (
                            "Wait for a drive to wake (seconds)",
                            "fuse.wake_timeout_seconds",
                            pool.fuse.wake_timeout_seconds,
                            1,
                            u32::MAX,
                        ),
                        (
                            "File check speed (MB/s)",
                            "scrub.rate_mbps",
                            pool.scrub.rate_mbps,
                            1,
                            u32::MAX,
                        ),
                        (
                            "Check all files every (days)",
                            "scrub.cycle_days",
                            pool.scrub.cycle_days,
                            1,
                            u32::MAX,
                        ),
                        (
                            "Resume checks after playback (seconds)",
                            "scrub.idle_grace_seconds",
                            pool.scrub.idle_grace_seconds,
                            1,
                            u32::MAX,
                        ),
                    ] {
                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .add(DragValue::new(&mut value).range(min..=max))
                                .changed()
                            {
                                model::edit_value(&mut self.draft, key, i64::from(value));
                            }
                            ui.label(label);
                        });
                    }
                });
            }
            if let Err(e) = parsed {
                problem(
                    ui,
                    &Message::error("Some settings need correcting", format!("{e:#}")),
                );
                if self.page != Page::Files && ui.button("Edit settings file").clicked() {
                    self.go(Page::Files);
                }
            }
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(self.dirty() && valid, primary("Save settings"))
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
                if self.dirty() {
                    caption(ui, "Changes haven’t been saved yet.");
                }
            });
        });
    }
}
