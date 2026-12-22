use super::*;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Page {
    Pool,
    Drives,
    Library,
    Audit,
    Missing,
    Counts,
    Wake,
    Maintenance,
    Migration,
    Encryption,
    Settings,
    Files,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Area {
    Home,
    Library,
    Care,
    Settings,
}

impl Page {
    fn area(self) -> Area {
        use Page::*;
        match self {
            Pool | Drives | Wake => Area::Home,
            Library | Audit | Missing | Counts => Area::Library,
            Maintenance | Migration | Encryption => Area::Care,
            Settings | Files => Area::Settings,
        }
    }
    fn info(self) -> (Icon, &'static str, &'static str) {
        use Page::*;
        match self {
            Pool => (
                Icon::Home,
                "Overview",
                "See how your drives are doing and what needs attention.",
            ),
            Drives => (
                Icon::Drives,
                "My drives",
                "See which drives are awake, how much space is left and whether they need care.",
            ),
            Wake => (
                Icon::Wake,
                "Wake a drive",
                "Choose a show to see which drive holds it before you wake it.",
            ),
            Library => (
                Icon::Library,
                "My shows",
                "Browse saved shows and search for files even when your drives are asleep.",
            ),
            Audit => (
                Icon::Check,
                "Library check",
                "Look for missing episodes, extra copies and files that may not play.",
            ),
            Missing => (
                Icon::Search,
                "Missing episodes",
                "Find episodes missing from the saved list for each season.",
            ),
            Counts => (
                Icon::Counts,
                "Episode counts",
                "Tell hddctl how many episodes to expect in a season.",
            ),
            Maintenance => (
                Icon::Care,
                "File care",
                "See when your files are being checked and how much space is used for faster playback.",
            ),
            Migration => (
                Icon::Move,
                "Move library",
                "Review a possible move to hddctl’s built-in storage without moving any files.",
            ),
            Encryption => (
                Icon::Shield,
                "Drive protection",
                "Check which drives are protected and whether they’re locked.",
            ),
            Settings => (
                Icon::Settings,
                "Preferences",
                "Choose how your drives behave during playback and when they’re idle.",
            ),
            Files => (
                Icon::Folder,
                "Settings file",
                "Open another setup or edit all of the saved settings in one place.",
            ),
        }
    }
}

pub const SHORTCUTS: [(Page, Key); 8] = [
    (Page::Pool, Key::Num1),
    (Page::Library, Key::Num2),
    (Page::Audit, Key::Num3),
    (Page::Wake, Key::Num4),
    (Page::Maintenance, Key::Num5),
    (Page::Migration, Key::Num6),
    (Page::Encryption, Key::Num7),
    (Page::Settings, Key::Num8),
];

impl Desktop {
    pub(super) fn layout(&mut self, ctx: &Context) {
        let rect = ctx.screen_rect();
        ctx.layer_painter(LayerId::background()).image(
            self.frost.id(),
            rect,
            Rect::from_min_max(Pos2::ZERO, pos2(1., 1.)),
            WHITE,
        );
        if let Some(wizard) = &mut self.wizard {
            let mut step = None;
            CentralPanel::default()
                .frame(Frame::new().inner_margin(if rect.height() < 640. { 8 } else { 28 }))
                .show(ctx, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.set_max_width(680.);
                        if rect.height() >= 640. {
                            ui.add_space(12.);
                            ui.heading("hddctl");
                            ui.add_space(8.);
                        }
                        ScrollArea::vertical()
                            .id_salt(wizard.page())
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.with_layout(Layout::top_down(Align::Min), |ui| {
                                    glass(ui, |ui| {
                                        ui.add_enabled_ui(self.action.is_none(), |ui| {
                                            step = wizard.show(ui);
                                        });
                                    });
                                });
                            });
                    });
                });
            match step {
                Some(setup::Step::Cancel) => self.wizard = None,
                Some(setup::Step::Open) => {
                    self.wizard = None;
                    self.go(Page::Files);
                }
                Some(setup::Step::Save(text)) => self.start(
                    ctx,
                    Action::Setup {
                        text,
                        create: self.config.is_none(),
                    },
                ),
                None => (),
            }
            return;
        }
        let group = self.page.area();
        let ready = self.pool.is_some();
        SidePanel::left("rail")
            .resizable(false)
            .exact_width(84.)
            .frame(Frame::new().fill(Color32::from_black_alpha(205)))
            .show(ctx, |ui| {
                ui.add_space(14.);
                for (page, title, glyph) in [
                    (Page::Pool, "Home", Icon::Home),
                    (Page::Library, "Library", Icon::Library),
                    (Page::Maintenance, "Care", Icon::Care),
                ] {
                    ui.add_enabled_ui(ready, |ui| {
                        if nav(ui, title, glyph, page.area() == group, true).clicked() {
                            self.go(page);
                        }
                    });
                }
                ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                    ui.add_space(12.);
                    if nav(
                        ui,
                        "Settings",
                        Icon::Settings,
                        group == Area::Settings,
                        true,
                    )
                    .clicked()
                    {
                        self.go(if ready { Page::Settings } else { Page::Files });
                    }
                });
            });
        SidePanel::left("sections")
            .resizable(false)
            .exact_width(218.)
            .frame(
                Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(20, 20, 20, 215))
                    .inner_margin(12),
            )
            .show(ctx, |ui| {
                let (title, pages): (&str, &[_]) = match group {
                    Area::Home => ("Home", &[Page::Pool, Page::Drives, Page::Wake]),
                    Area::Library => (
                        "Library",
                        &[Page::Library, Page::Audit, Page::Missing, Page::Counts],
                    ),
                    Area::Care => (
                        "Care",
                        &[Page::Maintenance, Page::Encryption, Page::Migration],
                    ),
                    Area::Settings => ("Settings", &[Page::Settings, Page::Files]),
                };
                ui.add_space(6.);
                ui.horizontal(|ui| {
                    ui.add_space(8.);
                    ui.label(RichText::new(title).size(23.).strong());
                });
                ui.separator();
                ui.spacing_mut().item_spacing.y = 5.;
                for &page in pages {
                    let (glyph, label, description) = page.info();
                    ui.add_enabled_ui(ready || page == Page::Files, |ui| {
                        if nav(ui, label, glyph, self.page == page, false)
                            .on_hover_text(description)
                            .clicked()
                        {
                            self.go(page);
                        }
                    });
                }
                if group == Area::Home || group == Area::Settings {
                    ui.separator();
                    self.add_disk_button(ui);
                }
                ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                    ui.add_space(5.);
                    if self.dirty() {
                        caption(ui, "Unsaved settings");
                    }
                    if let Some(live) = &self.live {
                        if self.disk_error.is_some() || live.at.elapsed().as_secs() > 6 {
                            caption(ui, "Waiting for updates");
                        } else {
                            caption(
                                ui,
                                format!(
                                    "{} connected",
                                    summary::quantity(
                                        live.rows
                                            .iter()
                                            .filter(|r| r.spin != hddctl::devices::Spin::Missing)
                                            .count() as u64,
                                        "drive"
                                    )
                                ),
                            );
                        }
                    }
                    ui.label(RichText::new("hddctl").size(20.).strong());
                    ui.separator();
                });
            });
        CentralPanel::default()
            .frame(Frame::new().inner_margin(Margin::symmetric(24, 16)))
            .show(ctx, |ui| {
                let (glyph, title, description) = self.page.info();
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(Vec2::splat(24.), Sense::hover());
                    icon(ui.painter(), r.center(), 12., glyph, MUTED);
                    headline(ui, title);
                    if ui.max_rect().width() > 570. {
                        ui.painter().text(
                            ui.max_rect().center_top() + vec2(0., 19.),
                            Align2::CENTER_CENTER,
                            Local::now().format("%H:%M").to_string(),
                            FontId::monospace(17.),
                            MUTED,
                        );
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        help(
                            ui,
                            "Ctrl+1–8 opens the main pages. Ctrl+F finds a show, \
                             Ctrl+R refreshes, Ctrl+S saves and Ctrl+Q quits.",
                        );
                        if ready
                            && self.page.area() != Area::Settings
                            && ui
                                .button("Refresh")
                                .on_hover_text("Check again · Ctrl+R")
                                .clicked()
                        {
                            self.refresh();
                        }
                        if self.worker.is_some() || self.action.is_some() {
                            ui.spinner();
                        }
                    });
                });
                ui.separator();
                let t = (self.entered.elapsed().as_secs_f32() / 0.18).min(1.);
                if t < 1. {
                    ctx.request_repaint();
                    ui.set_opacity(1. - (1. - t).powi(3));
                }
                ScrollArea::vertical()
                    .id_salt((self.page, self.entered))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        caption(ui, description);
                        if self.action.is_some() {
                            ui.label("Working on your request…");
                        }
                        if let Some(error) = &self.error {
                            problem(
                                ui,
                                &Message::error("Couldn’t load this information", error.clone()),
                            );
                        }
                        self.content(ui);
                    });
            });
    }

    pub(super) fn add_disk_button(&mut self, ui: &mut Ui) {
        ui.add_enabled_ui(
            !self.dirty()
                && self.action.is_none()
                && (self.pool.is_some() || self.config.is_none()),
            |ui| {
                if nav(ui, "Add a disk", Icon::Add, false, false)
                    .on_hover_text("Choose drives and folders without erasing anything.")
                    .clicked()
                {
                    self.wizard = Some(setup::Wizard::new(
                        ui.ctx(),
                        self.config
                            .as_ref()
                            .map_or_else(|| self.path.clone().into(), |c| c.path.clone()),
                        self.config.as_ref().map(|c| c.text.clone()),
                        self.pool.as_ref(),
                    ));
                }
            },
        )
        .response
        .on_disabled_hover_text("Save or discard your edits before adding a drive.");
    }
}
