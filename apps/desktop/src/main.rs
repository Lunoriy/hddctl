mod model;
mod pages;
mod skin;

use anyhow::Result;
use chrono::Local;
use clap::Parser;
use eframe::egui::*;
use hddctl::pool::Pool;
use model::{Action, Config, Data, Live, Monitor, Query, Section};
use skin::*;
use std::path::PathBuf;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(version, about)]
struct Args {
    #[arg(long, short, value_name = "FILE")]
    config: Option<PathBuf>,
}

fn main() -> eframe::Result {
    let path = Args::parse().config.unwrap_or_else(|| {
        let local = PathBuf::from("pool.toml");
        if local.exists() {
            local
        } else {
            "/etc/hddctl/pool.toml".into()
        }
    });
    let options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_app_id("io.github.Lunoriy.hddctl")
            .with_icon(
                eframe::icon_data::from_png_bytes(include_bytes!(
                    "../io.github.Lunoriy.hddctl.png"
                ))
                .expect("bundled hddctl icon"),
            )
            .with_inner_size([1120., 760.])
            .with_min_inner_size([780., 560.]),
        ..Default::default()
    };
    eframe::run_native(
        "hddctl",
        options,
        Box::new(move |cc| Ok(Box::new(Desktop::new(&cc.egui_ctx, path)))),
    )
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Page {
    Pool,
    Library,
    Audit,
    Wake,
    Maintenance,
    Migration,
    Encryption,
    Settings,
}
const PAGES: [(Page, &str, Key); 8] = [
    (Page::Pool, "Pool", Key::Num1),
    (Page::Library, "Library", Key::Num2),
    (Page::Audit, "Audit", Key::Num3),
    (Page::Wake, "Wake & plan", Key::Num4),
    (Page::Maintenance, "Maintenance", Key::Num5),
    (Page::Migration, "Migration", Key::Num6),
    (Page::Encryption, "Encryption", Key::Num7),
    (Page::Settings, "Settings", Key::Num8),
];

fn background<T: Send + 'static>(
    ctx: &Context,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> JoinHandle<Result<T>> {
    let ctx = ctx.clone();
    thread::spawn(move || {
        let result = work();
        ctx.request_repaint();
        result
    })
}

fn finish<T>(worker: JoinHandle<Result<T>>) -> std::result::Result<T, String> {
    worker
        .join()
        .map_err(|_| "Background task stopped".to_string())?
        .map_err(|e| format!("{e:#}"))
}

struct Desktop {
    frost: TextureHandle,
    page: Page,
    entered: Instant,
    path: String,
    config: Option<Config>,
    pool: Option<Pool>,
    draft: String,
    config_error: Option<String>,
    monitor: Option<Monitor>,
    live: Option<Live>,
    disk_error: Option<String>,
    query: Option<Query>,
    worker: Option<(Query, JoinHandle<Result<Data>>)>,
    updated: Option<Instant>,
    data: Option<Data>,
    error: Option<String>,
    action: Option<JoinHandle<Result<String>>>,
    saving: bool,
    previewing: bool,
    prefill_count: bool,
    message: Option<String>,
    confirm_quit: bool,
    filter: String,
    focus: bool,
    section: Section,
    title: String,
    season: u32,
    episodes: u32,
    wake: String,
    limit: usize,
    anilist_preview: bool,
}

impl Desktop {
    fn new(ctx: &Context, path: PathBuf) -> Self {
        let mut app = Self {
            frost: install(ctx),
            page: Page::Pool,
            entered: Instant::now(),
            path: String::new(),
            config: None,
            pool: None,
            draft: String::new(),
            config_error: None,
            monitor: None,
            live: None,
            disk_error: None,
            query: None,
            worker: None,
            updated: None,
            data: None,
            error: None,
            action: None,
            saving: false,
            previewing: false,
            prefill_count: false,
            message: None,
            confirm_quit: false,
            filter: String::new(),
            focus: false,
            section: Section::Missing,
            title: String::new(),
            season: 1,
            episodes: 12,
            wake: String::new(),
            limit: 50,
            anilist_preview: false,
        };
        app.open(ctx, path);
        app
    }

    fn open(&mut self, ctx: &Context, path: PathBuf) {
        self.path = path.to_string_lossy().into_owned();
        self.monitor = None;
        self.pool = None;
        self.live = None;
        self.disk_error = None;
        self.config_error = None;
        self.config = None;
        self.draft.clear();
        self.title.clear();
        self.wake.clear();
        self.worker = None;
        self.anilist_preview = false;
        let loaded = Config::read(path).and_then(|config| {
            self.draft.clone_from(&config.text);
            let pool = config.pool();
            self.config = Some(config);
            pool
        });
        match loaded {
            Ok(pool) => {
                let repaint = ctx.clone();
                self.monitor = Some(Monitor::start(pool.clone(), move || {
                    repaint.request_repaint()
                }));
                self.pool = Some(pool);
                self.go(Page::Pool);
            }
            Err(e) => {
                if self.config.is_none() {
                    self.config_error = Some(format!("{e:#}"));
                }
                self.go(Page::Settings);
            }
        }
    }

    fn dirty(&self) -> bool {
        self.config
            .as_ref()
            .is_some_and(|config| self.draft != config.text)
    }

    fn go(&mut self, page: Page) {
        self.prefill_count = false;
        self.page = page;
        self.entered = Instant::now();
        self.filter.clear();
        self.focus = false;
        self.request(match page {
            Page::Library => Some(Query::Shows),
            Page::Audit => Some(Query::Audit(self.section)),
            Page::Maintenance => Some(Query::Maintenance),
            Page::Migration => Some(Query::Journal),
            _ => None,
        });
    }

    fn request(&mut self, query: Option<Query>) {
        self.query = query;
        self.data = None;
        self.error = None;
        self.updated = None;
        self.limit = 50;
    }

    fn refresh(&mut self) {
        self.updated = None;
        if let Some(monitor) = &self.monitor {
            let _ = monitor.refresh.try_send(());
        }
    }

    fn start(&mut self, ctx: &Context, action: Action) {
        if self.action.is_some() {
            return;
        }
        if let Some(config) = self.config.clone() {
            self.saving = matches!(action, Action::Save(_));
            self.previewing = matches!(action, Action::AniList { apply: false });
            if matches!(action, Action::AniList { .. } | Action::Count { .. }) {
                self.anilist_preview = false;
            }
            self.action = Some(background(ctx, move || action.run(&config)));
        }
    }

    fn tick(&mut self, ctx: &Context) {
        if let Some(monitor) = &self.monitor
            && let Ok(result) = monitor.updates.try_recv()
        {
            match result {
                Ok(sample) => {
                    self.live = Some(sample);
                    self.disk_error = None;
                }
                Err(e) => self.disk_error = Some(format!("{e:#}")),
            }
        }
        if self.action.as_ref().is_some_and(|job| job.is_finished()) {
            let result = finish(self.action.take().unwrap());
            if result.is_ok() && self.saving {
                let path = self.config.as_ref().unwrap().path.clone();
                self.open(ctx, path);
                self.go(Page::Settings);
            }
            if self.previewing {
                self.anilist_preview = result.is_ok();
            }
            self.saving = false;
            if !self.dirty() {
                self.confirm_quit = false;
            }
            self.message = Some(result.unwrap_or_else(|error| format!("Action failed\n\n{error}")));
            if matches!(self.query, Some(Query::Wake(_))) {
                self.request(None);
            }
            self.refresh();
        }
        if self
            .worker
            .as_ref()
            .is_some_and(|(_, job)| job.is_finished())
        {
            let (key, job) = self.worker.take().unwrap();
            if Some(&key) == self.query.as_ref() {
                self.data = None;
                self.error = None;
                match finish(job) {
                    Ok(data) => {
                        if let Data::Counts(counts, _) = &data
                            && std::mem::take(&mut self.prefill_count)
                        {
                            let title = hddctl::names::show_key(&self.title);
                            self.episodes = counts
                                .iter()
                                .find(|c| c.show_key == title && c.season == self.season)
                                .map_or(12, |entry| entry.episodes);
                        }
                        self.data = Some(data);
                    }
                    Err(error) => self.error = Some(error),
                }
                self.updated = Some(Instant::now());
            }
        }
        if let (Some(query), Some(config)) = (&self.query, &self.config) {
            let interval = match query {
                Query::Maintenance | Query::Journal => Some(5),
                Query::Shows | Query::Files(_) | Query::Audit(_) => Some(30),
                _ => None,
            };
            let due = self.updated.is_none_or(|time| {
                interval.is_some_and(|s| time.elapsed() >= Duration::from_secs(s))
            });
            if due && self.worker.is_none() && self.action.is_none() {
                let query = query.clone();
                let config = config.clone();
                self.worker = Some((query.clone(), background(ctx, move || query.run(&config))));
            }
        }
        ctx.request_repaint_after(Duration::from_secs(1));
    }

    fn shortcuts(&mut self, ctx: &Context) {
        let pressed = |key| ctx.input_mut(|i| i.consume_key(Modifiers::CTRL, key));
        if pressed(Key::Q) || ctx.input(|i| i.viewport().close_requested()) {
            if self.action.is_some() || self.dirty() {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                self.confirm_quit = true;
            } else {
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
        }
        if self.confirm_quit || self.message.is_some() {
            return;
        }
        for (page, _, key) in PAGES {
            if pressed(key) && (page == Page::Settings || self.pool.is_some()) {
                self.go(page);
            }
        }
        if pressed(Key::R) {
            if self.page == Page::Settings && !self.dirty() && self.action.is_none() {
                self.open(ctx, self.path.clone().into());
                self.go(Page::Settings);
            } else {
                self.refresh();
            }
        }
        if pressed(Key::F) && self.pool.is_some() {
            if !matches!(self.page, Page::Library | Page::Audit | Page::Wake) {
                self.go(Page::Library);
            }
            self.focus = true;
        }
        if pressed(Key::S) && self.page == Page::Settings && self.dirty() {
            self.start(ctx, Action::Save(self.draft.clone()));
        }
    }

    fn dialogs(&mut self, ctx: &Context) {
        if self.confirm_quit {
            let modal = Modal::new("quit".into()).show(ctx, |ui| {
                headline(ui, "Close hddctl?");
                if self.action.is_some() {
                    ui.label("Wait for the current action to finish.");
                } else if ui.button("Discard changes and quit").clicked() {
                    if let Some(config) = &self.config {
                        self.draft.clone_from(&config.text);
                    }
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
                ui.button("Stay").clicked()
            });
            if modal.inner || modal.should_close() {
                self.confirm_quit = false;
            }
        } else if let Some(text) = &self.message {
            let modal = Modal::new("result".into()).show(ctx, |ui| {
                ui.set_width((ctx.screen_rect().width() * 0.7).min(740.));
                headline(ui, "hddctl");
                ScrollArea::vertical()
                    .max_height(ctx.screen_rect().height() * 0.60)
                    .show(ui, |ui| report(ui, text));
                ui.add(primary("Close")).clicked()
            });
            if modal.inner || modal.should_close() {
                self.message = None;
            }
        }
    }
}

impl eframe::App for Desktop {
    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        if let Some(monitor) = self.monitor.take() {
            monitor.shutdown();
        }
    }

    fn update(&mut self, ctx: &Context, _: &mut eframe::Frame) {
        self.tick(ctx);
        self.shortcuts(ctx);
        let rect = ctx.screen_rect();
        ctx.layer_painter(LayerId::background()).image(
            self.frost.id(),
            rect,
            Rect::from_min_max(Pos2::ZERO, pos2(1., 1.)),
            WHITE,
        );
        SidePanel::left("rail")
            .resizable(false)
            .exact_width(202.)
            .frame(
                Frame::new()
                    .inner_margin(15)
                    .fill(Color32::from_black_alpha(125)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    mark(ui);
                    ui.label(RichText::new("hddctl").size(23.).strong());
                });
                ui.add_space(16.);
                for (index, (page, name, _)) in PAGES.iter().enumerate() {
                    if index == 4 {
                        ui.separator();
                    }
                    ui.add_enabled_ui(self.pool.is_some() || *page == Page::Settings, |ui| {
                        if nav(ui, index, name, *page == self.page) {
                            self.go(*page);
                        }
                    });
                }
                ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                    if ui
                        .add(
                            Label::new(
                                RichText::new(if self.dirty() {
                                    "Unsaved changes"
                                } else {
                                    "Configuration"
                                })
                                .color(MUTED),
                            )
                            .sense(Sense::click()),
                        )
                        .clicked()
                    {
                        self.go(Page::Settings);
                    }
                    let current = self
                        .config
                        .as_ref()
                        .map(|c| c.path.to_string_lossy())
                        .unwrap_or_else(|| self.path.as_str().into());
                    ui.add(
                        Label::new(RichText::new(current.as_ref()).monospace().size(12.))
                            .truncate(),
                    )
                    .on_hover_text(current.as_ref());
                });
            });
        CentralPanel::default()
            .frame(Frame::new().inner_margin(22))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let title = PAGES.iter().find(|p| p.0 == self.page).unwrap().1;
                    ui.heading(title);
                    ui.painter().text(
                        ui.max_rect().center_top() + vec2(0., 16.),
                        Align2::CENTER_CENTER,
                        Local::now().format("%H:%M:%S").to_string(),
                        FontId::monospace(18.),
                        WHITE,
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if self.page != Page::Settings
                            && ui.button("Refresh").on_hover_text("Ctrl+R").clicked()
                        {
                            self.refresh();
                        }
                        if self.worker.is_some() || self.action.is_some() {
                            ui.spinner();
                        }
                    });
                });
                if self.action.is_some() {
                    caption(ui, "Working…");
                }
                ui.add_space(10.);
                let t = (self.entered.elapsed().as_secs_f32() / 0.18).min(1.);
                if t < 1. {
                    ctx.request_repaint();
                    ui.set_opacity(1. - (1. - t).powi(3));
                }
                ScrollArea::vertical()
                    .id_salt(self.page)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if let Some(error) = &self.error {
                            glass(ui, |ui| report(ui, error));
                        }
                        self.content(ui);
                    });
            });
        self.dialogs(ctx);
    }
}
