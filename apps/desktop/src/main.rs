mod model;
mod navigation;
mod pages;
mod setup;
mod skin;
mod summary;

use anyhow::Result;
use chrono::Local;
use clap::Parser;
use eframe::egui::*;
use hddctl::pool::Pool;
use model::{Action, Config, Data, Live, Monitor, Query, Section};
use navigation::{Page, SHORTCUTS};
use skin::*;
use std::path::PathBuf;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use summary::Message;

#[derive(Parser)]
#[command(version, about)]
struct Args {
    #[arg(long, short, value_name = "FILE")]
    config: Option<PathBuf>,
}

fn main() -> eframe::Result {
    let path = Args::parse().config.unwrap_or_else(setup::default_path);
    let options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_app_id("io.github.Lunoriy.hddctl")
            .with_icon(
                eframe::icon_data::from_png_bytes(include_bytes!(
                    "../io.github.Lunoriy.hddctl.png"
                ))
                .expect("bundled hddctl icon"),
            )
            .with_inner_size([1180., 800.])
            .with_min_inner_size([820., 580.]),
        ..Default::default()
    };
    eframe::run_native(
        "hddctl",
        options,
        Box::new(move |cc| Ok(Box::new(Desktop::new(&cc.egui_ctx, path)))),
    )
}

enum Decision {
    Action(Action),
    Inspect(Query, &'static str, &'static str),
}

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
    action: Option<JoinHandle<Result<Message>>>,
    decision: Option<Decision>,
    wizard: Option<setup::Wizard>,
    saving: bool,
    previewing: bool,
    prefill_count: bool,
    message: Option<Message>,
    confirm_quit: bool,
    filter: String,
    focus: bool,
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
            decision: None,
            wizard: None,
            saving: false,
            previewing: false,
            prefill_count: false,
            message: None,
            confirm_quit: false,
            filter: String::new(),
            focus: false,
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
        self.wizard = None;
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
        let missing = !path.try_exists().unwrap_or(true);
        let loaded = Config::read(path.clone()).and_then(|config| {
            self.draft.clone_from(&config.text);
            let pool = config.pool();
            self.config = Some(config);
            pool
        });
        match loaded {
            Ok(pool) => {
                if pool.drives.is_empty() {
                    self.wizard = Some(setup::Wizard::new(
                        ctx,
                        path,
                        Some(self.draft.clone()),
                        Some(&pool),
                    ));
                }
                let repaint = ctx.clone();
                self.monitor = Some(Monitor::start(pool.clone(), move || {
                    repaint.request_repaint()
                }));
                self.pool = Some(pool);
                self.go(Page::Pool);
            }
            Err(e) => {
                if missing
                    || self
                        .config
                        .as_ref()
                        .is_some_and(|c| c.text.trim().is_empty())
                {
                    let original = self.config.as_ref().map(|c| c.text.clone());
                    self.wizard = Some(setup::Wizard::new(ctx, path, original, None));
                } else {
                    self.config_error = Some(format!("{e:#}"));
                }
                self.go(Page::Files);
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
        let query = match page {
            Page::Library => Some(Query::Shows),
            Page::Missing => Some(Query::Audit(Section::Missing)),
            Page::Counts => Some(Query::Audit(Section::Counts)),
            Page::Maintenance => Some(Query::Maintenance),
            Page::Migration => Some(Query::Journal),
            _ => None,
        };
        self.request(query);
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
        self.refresh_drives();
    }

    fn refresh_drives(&self) {
        if let Some(monitor) = &self.monitor {
            let _ = monitor.refresh.try_send(());
        }
    }

    fn start(&mut self, ctx: &Context, action: Action) {
        if self.action.is_some() {
            return;
        }
        if matches!(action, Action::Setup { .. }) {
            // The wizard's final review is the confirmation.
            self.execute(ctx, action);
        } else {
            self.decision = Some(Decision::Action(action));
        }
    }

    fn execute(&mut self, ctx: &Context, action: Action) {
        let config = self.config.clone().unwrap_or_else(|| Config {
            path: self.path.clone().into(),
            text: String::new(),
        });
        self.saving = matches!(action, Action::Save(_) | Action::Setup { .. });
        self.previewing = matches!(action, Action::AniList { apply: false });
        if matches!(action, Action::AniList { .. } | Action::Count { .. }) {
            self.anilist_preview = false;
        }
        self.action = Some(background(ctx, move || action.run(&config)));
    }

    fn ask_check(&mut self, query: Query, title: &'static str, body: &'static str) {
        self.decision = Some(Decision::Inspect(query, title, body));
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
                let from_setup = self.wizard.is_some();
                let path = self
                    .config
                    .as_ref()
                    .map_or_else(|| self.path.clone().into(), |c| c.path.clone());
                self.open(ctx, path);
                if !from_setup && self.pool.is_some() {
                    self.go(Page::Settings);
                }
            }
            if self.previewing {
                self.anilist_preview = result.is_ok();
            }
            self.saving = false;
            if !self.dirty() {
                self.confirm_quit = false;
            }
            self.message = Some(
                result
                    .unwrap_or_else(|error| Message::error("Couldn’t finish that request", error)),
            );
            // Re-read the saved list after edits, but never repeat a drive
            // probe just because an unrelated background action finished.
            match self.query {
                Some(Query::Wake(_)) if self.data.is_some() => self.request(None),
                Some(Query::Plan | Query::Migration | Query::Encryption | Query::Wake(_)) => (),
                _ => self.updated = None,
            }
            self.refresh_drives();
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
        if self.confirm_quit
            || self.message.is_some()
            || self.decision.is_some()
            || self.wizard.is_some()
        {
            return;
        }
        for (page, key) in SHORTCUTS {
            if pressed(key) && self.pool.is_some() {
                self.go(page);
            }
        }
        if pressed(Key::R) {
            if matches!(self.page, Page::Settings | Page::Files)
                && !self.dirty()
                && self.action.is_none()
            {
                self.open(ctx, self.path.clone().into());
                self.go(Page::Files);
            } else {
                self.refresh();
            }
        }
        if pressed(Key::F) && self.pool.is_some() {
            if !matches!(
                self.page,
                Page::Library | Page::Audit | Page::Wake | Page::Missing | Page::Counts
            ) {
                self.go(Page::Library);
            }
            self.focus = true;
        }
        if pressed(Key::S) && matches!(self.page, Page::Settings | Page::Files) && self.dirty() {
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
        } else if let Some(message) = &self.message {
            let modal = Modal::new("result".into()).show(ctx, |ui| {
                ui.set_width((ctx.screen_rect().width() * 0.68).min(560.));
                headline(ui, &message.title);
                ui.label(&message.body);
                ScrollArea::vertical()
                    .max_height(ctx.screen_rect().height() * 0.48)
                    .show(ui, |ui| details(ui, &message.details));
                ui.add(primary("Close")).clicked()
            });
            if modal.inner || modal.should_close() {
                self.message = None;
            }
        } else if let Some(decision) = &self.decision {
            let (label, body) = match decision {
                Decision::Action(action) => action.confirmation(),
                Decision::Inspect(_, label, body) => (*label, body.to_string()),
            };
            let mut accept = false;
            let modal = Modal::new("confirm".into()).show(ctx, |ui| {
                ui.set_width(435.);
                headline(ui, format!("{label}?"));
                ui.label(body);
                ui.horizontal_wrapped(|ui| {
                    let cancel = ui.button("Cancel").clicked();
                    accept = ui.add(primary(label)).clicked();
                    cancel
                })
                .inner
            });
            if modal.inner || modal.should_close() {
                self.decision = None;
            } else if accept {
                match self.decision.take().unwrap() {
                    Decision::Action(action) => self.execute(ctx, action),
                    Decision::Inspect(query, _, _) => {
                        match query {
                            Query::Audit(Section::Missing) => self.go(Page::Missing),
                            Query::Audit(Section::All) => self.go(Page::Audit),
                            _ => (),
                        }
                        self.request(Some(query));
                    }
                }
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
        self.layout(ctx);
        self.dialogs(ctx);
    }
}
