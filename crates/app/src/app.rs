use crate::link::{Ask, Command, Link, News};
use crate::theme::*;
use crate::traffic::Traffic;
use crate::widgets::*;
use eframe::egui::{self, Align, Frame, Layout, Margin, RichText, Sense, Stroke, Ui};
use glp_core::{Detail, Exchange, Phase, Settings, Snapshot};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

use crate::tray::{Tray, Wish};

const KEEP: usize = 2000;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Tab {
    Repos,
    Local,
    Held,
    Setup,
    Guides,
    Traffic,
}

/// What a folder is picked for.
#[derive(Clone, Copy, PartialEq)]
pub enum Pick {
    NewRepos,
    Existing,
}

pub struct App {
    link: Link,
    pub tab: Tab,
    pub model: Model,
    pub traffic: Traffic,
    pub repo_filter: String,
    /// Name being typed for a local repository.
    pub new_repo: String,
    /// An existing project that was picked, and the name it gets.
    pub adopting: Option<(PathBuf, String)>,
    /// The local repository about to go to GitHub, and how.
    pub sending: Option<(String, glp_core::PushAll)>,
    /// The workflow run that is open, and what of it.
    pub look: Option<glp_core::Look>,
    /// Bring it into view once it is there.
    pub show_run: bool,
    /// When GitHub was last asked which workflows it runs, by repository.
    pub asked: std::collections::HashMap<String, std::time::Instant>,
    /// A folder dialog to open, and the one that is open.
    pub pick: Option<Pick>,
    picking: Option<(Pick, Receiver<Option<PathBuf>>)>,
    tray: Option<Tray>,
    quitting: bool,
    pub show_key: bool,
    /// Opens the steps for other machines when coming from the setup screen.
    pub open_network: bool,
    /// Settings being edited. Sent once the pointer and keyboard are done.
    pub draft: Option<Settings>,
    /// What screens want done, carried out after drawing.
    pub asks: Vec<Ask>,
    #[cfg(feature = "shots")]
    shots: crate::shots::Shots,
}

#[derive(Default)]
pub struct Model {
    pub state: Option<Snapshot>,
    pub offline: bool,
    pub items: BTreeMap<u64, Exchange>,
    pub details: HashMap<u64, Result<Box<Detail>, String>>,
    pub run: Option<(glp_core::Look, Result<Box<glp_core::RunDetail>, String>)>,
    pub route: Option<PathBuf>,
    pub git_port: Option<u16>,
    pub problem: Option<String>,
    /// A newer version, once GitHub was asked. The time that was.
    pub newer: Option<(Option<String>, f64)>,
    pub updating: Option<&'static str>,
    /// The daemon has stopped and the app can go.
    bye: bool,
}

impl Model {
    pub fn held(&self) -> impl Iterator<Item = &Exchange> {
        self.items.values().filter(|e| e.phase == Phase::Held)
    }

    /// Whether gh on this computer goes through this daemon.
    pub fn routed(&self) -> bool {
        let ours = self.state.as_ref().map(|s| PathBuf::from(&s.socket));
        ours.is_some() && self.route == ours
    }

    /// The newer version that can be had, if there is one.
    pub fn next(&self) -> Option<&str> {
        self.newer.as_ref()?.0.as_deref()
    }

    /// Why this is no time to stop the daemon.
    pub fn busy(&self) -> Option<&'static str> {
        let local = || self.state.iter().flat_map(|s| &s.local);
        if self.held().any(|e| e.method != "PUSH") {
            Some("A command waits for your approval under Held changes.")
        } else if self.items.values().any(|e| matches!(e.phase, Phase::Sent | Phase::Throttled)) {
            Some("Requests are on their way to GitHub.")
        } else if local().any(|r| r.outbox.running) {
            Some("A repository is being sent to GitHub.")
        } else if local().flat_map(|r| &r.runs).any(|r| r.status != "completed") {
            Some("A workflow is running.")
        } else {
            None
        }
    }

    fn take(&mut self, news: News) {
        match news {
            News::State(s) => {
                if self.state.as_ref().is_some_and(|old| old.started != s.started) {
                    self.items.clear();
                    self.details.clear();
                }
                self.offline = false;
                let mut s = *s;
                for e in s.changed.drain(..) {
                    // The answer came in; what was loaded before is incomplete.
                    self.details.remove(&e.id);
                    self.items.insert(e.id, e);
                }
                while self.items.len() > KEEP {
                    let Some(id) = self.items.values().find(|e| e.phase != Phase::Held).map(|e| e.id) else { break };
                    self.items.remove(&id);
                }
                self.state = Some(s);
            }
            News::Offline => {
                self.offline = true;
                self.items.retain(|_, e| !matches!(e.phase, Phase::Held | Phase::Throttled | Phase::Sent));
            }
            News::Detail(id, d) => drop(self.details.insert(id, d)),
            News::Run(at, r) => self.run = Some((at, r)),
            News::Route(r) => self.route = r,
            News::RouteGit(p) => self.git_port = p,
            News::Newer(v) => self.newer = Some((v, glp_core::now())),
            News::Updating(how) => self.updating = how,
            News::Problem(p) => self.problem = Some(p),
            News::Bye => self.bye = true,
        }
    }
}

impl App {
    pub fn new(ctx: &egui::Context) -> Self {
        Self {
            link: Link::open(ctx.clone()),
            tab: Tab::Repos,
            model: Model::default(),
            traffic: Traffic::default(),
            repo_filter: String::new(),
            new_repo: String::new(),
            adopting: None,
            sending: None,
            look: None,
            show_run: false,
            asked: Default::default(),
            pick: None,
            picking: None,
            // Pictures for checking the look need no icon.
            tray: if std::env::var_os("GH_LOCAL_PROXY_SHOTS").is_some() { None } else { Tray::new(ctx).ok() },
            quitting: false,
            show_key: false,
            open_network: false,
            draft: None,
            asks: Vec::new(),
            #[cfg(feature = "shots")]
            shots: Default::default(),
        }
    }

    fn top_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("GH Local Proxy").font(egui::FontId::new(16.0, bold())));
            ui.add_space(8.0);
            match (&self.model.state, self.model.offline) {
                (Some(s), false) => {
                    dot(ui, GREEN);
                    ui.label(mono(&s.listening).color(DIM));
                    if s.settings.lan {
                        badge(ui, "Open to the network", AMBER);
                    }
                }
                _ => {
                    dot(ui, RED);
                    ui.label(dim("Daemon stopped"));
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let held = self.model.held().count() as u64;
                if held > 0 && primary(ui, &format!("Review {}", plural(held, "change", "changes"))).clicked() {
                    self.tab = Tab::Held;
                }
                if self.model.offline {
                    if primary(ui, "Start daemon").clicked() {
                        self.asks.push(Ask::Do(Command::Start));
                    }
                } else if self.model.routed() {
                    ui.label(dim("gh on this PC uses the proxy"));
                    dot(ui, GREEN);
                } else {
                    ui.label(dim("gh on this PC goes straight to GitHub"));
                    dot(ui, AMBER);
                }
            });
        });
    }

    fn tabs(&mut self, ui: &mut Ui) {
        let held = self.model.held().count();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 22.0;
            for (tab, name) in [
                (Tab::Repos, "Repositories".to_owned()),
                (Tab::Local, "Local repositories".into()),
                (Tab::Held, if held > 0 { format!("Held changes ({held})") } else { "Held changes".into() }),
                (Tab::Setup, "Proxy and setup".into()),
                (Tab::Guides, "Guides".into()),
                (Tab::Traffic, "Traffic".into()),
            ] {
                let on = self.tab == tab;
                let text = RichText::new(name).color(if on { TEXT } else { DIM });
                let r = ui.add(egui::Button::new(text).frame(false).sense(Sense::click()));
                if on {
                    let y = ui.max_rect().bottom() + 7.0;
                    ui.painter().hline(r.rect.x_range(), y, Stroke::new(2.0, GREEN));
                }
                if r.clicked() {
                    self.tab = tab;
                }
            }
        });
    }

    fn sidebar(&mut self, ui: &mut Ui) {
        let Some(s) = &self.model.state else { return };
        ui.label(dim("GitHub quota").small());
        ui.add_space(2.0);
        if s.quotas.is_empty() {
            ui.label(dim("Shown after the first request."));
        }
        let accounts = s.quotas.iter().map(|q| &q.account).collect::<std::collections::BTreeSet<_>>().len();
        for q in &s.quotas {
            let share = q.remaining as f32 / q.limit.max(1) as f32;
            let color = if q.blocked_until.is_some() || q.remaining == 0 {
                RED
            } else if q.pacing {
                AMBER
            } else {
                GREEN
            };
            ui.horizontal(|ui| {
                ui.label(quota_name(&q.resource));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(mono(format!("{}/{}", q.remaining, q.limit)));
                });
            });
            bar(ui, share, color);
            let now = glp_core::now();
            let note = match q.blocked_until {
                Some(t) => format!("Paused for {}", span(t - now)),
                None if q.reset <= now => "Full again".into(),
                None if q.pacing => format!("Low, spreading out. Resets in {}", span(q.reset - now)),
                None => format!("Resets in {}", span(q.reset - now)),
            };
            ui.label(dim(note).small());
            if accounts > 1 {
                ui.label(dim(format!("Credential {}", q.account)).small());
            }
            ui.add_space(9.0);
        }
        ui.add_space(10.0);
        ui.label(dim("Clients").small());
        ui.add_space(2.0);
        if s.clients.is_empty() {
            ui.label(dim("None since the daemon started."));
        }
        let mut clients: Vec<_> = s.clients.iter().collect();
        clients.sort_by_key(|(_, n)| std::cmp::Reverse(**n));
        for (name, count) in clients.into_iter().take(14) {
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(mono(count.to_string()).color(DIM));
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        let r = ui.add(egui::Label::new(name).truncate().sense(Sense::click()));
                        if r.on_hover_text("Show this client's traffic").clicked() {
                            self.traffic.filter = name.clone();
                            self.tab = Tab::Traffic;
                        }
                    });
                });
            });
        }
    }

    /// Folder dialogs run beside the window, which goes on drawing.
    fn picked(&mut self, frame: &eframe::Frame) {
        if let Some((what, answer)) = &self.picking {
            match answer.try_recv() {
                Err(TryRecvError::Empty) => return,
                Ok(Some(path)) if *what == Pick::NewRepos => {
                    if let Some(s) = &self.model.state {
                        let set = Settings { repo_folder: path.display().to_string(), ..s.settings.clone() };
                        self.asks.push(Ask::Do(Command::Save(Box::new(set))));
                    }
                }
                Ok(Some(path)) => {
                    let name = path.file_name().unwrap_or_default().to_string_lossy().trim_end_matches(".git").to_owned();
                    let name: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '-' }).collect();
                    self.adopting = Some((path, name.trim_matches(['.', '-']).to_owned()));
                }
                _ => {}
            }
            self.picking = None;
        }
        let Some(what) = self.pick.take() else { return };
        let mut dialog = rfd::FileDialog::new().set_parent(frame).set_title(match what {
            Pick::NewRepos => "Folder for new local repositories",
            Pick::Existing => "Folder of a git project",
        });
        if let (Pick::NewRepos, Some(s)) = (what, &self.model.state) {
            dialog = dialog.set_directory(&s.repo_folder);
        }
        let (tell, answer) = channel();
        std::thread::spawn(move || tell.send(dialog.pick_folder()));
        self.picking = Some((what, answer));
    }

    /// Sends edited settings when nothing is being dragged or typed.
    fn save_draft(&mut self, ctx: &egui::Context) {
        let busy = ctx.egui_wants_keyboard_input() || ctx.input(|i| i.pointer.any_down());
        let Some(s) = self.model.state.as_mut().filter(|_| !busy) else { return };
        if let Some(draft) = self.draft.take()
            && draft != s.settings
        {
            s.settings = draft.clone();
            self.asks.push(Ask::Do(Command::Save(Box::new(draft))));
        }
    }
}

/// Offers a newer version.
pub fn update(ui: &mut Ui, model: &Model, asks: &mut Vec<Ask>) {
    let Some(version) = model.next() else { return };
    ui.horizontal(|ui| {
        if let Some(how) = model.updating {
            ui.spinner();
            ui.label(format!("{how} v{version}"));
            return;
        }
        ui.label(format!("v{version} is out"));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let page = glp_client::update::page(version);
            if !glp_client::update::installed() {
                if primary(ui, "Get it").on_hover_text(&page).clicked() {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(&page));
                }
                return;
            }
            let about = "Downloads it, checks it, and starts the app again. gh and git go straight to GitHub for that moment.";
            let busy = model.busy();
            let button = ui.add_enabled_ui(busy.is_none() && !model.offline, |ui| primary(ui, "Update")).inner;
            if button.on_hover_text(about).on_disabled_hover_text(busy.unwrap_or("The daemon is stopped.")).clicked() {
                asks.push(Ask::Update(version.to_owned()));
            }
        });
    });
}

pub fn quota_name(resource: &str) -> &str {
    match resource {
        "core" => "REST",
        "graphql" => "GraphQL",
        "search" => "Search",
        "code_search" => "Code search",
        other => other,
    }
}

impl eframe::App for App {
    /// Also runs while the window is hidden.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(news) = self.link.news.try_recv() {
            self.model.take(news);
        }
        let held = self.model.held().count() as u64;
        let Some(tray) = &mut self.tray else { return };
        let state = match (held, self.model.offline) {
            (_, true) => "daemon stopped".into(),
            (0, _) => "running".into(),
            (n, _) => format!("{} for you", plural(n, "change waits", "changes wait")),
        };
        tray.say(held > 0, format!("GH Local Proxy: {state}"));
        while let Ok(wish) = tray.wishes.try_recv() {
            match wish {
                Wish::Show => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                Wish::Quit => self.link.ask(Ask::Quit),
            }
        }
        if self.model.bye && !self.quitting {
            self.quitting = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
    }

    fn ui(&mut self, ui: &mut Ui, frame_: &mut eframe::Frame) {
        self.picked(frame_);
        let frame = |fill, x, y| Frame::new().fill(fill).inner_margin(Margin::symmetric(x, y));
        egui::Panel::top("top").frame(frame(PANEL, 18, 10)).show(ui, |ui| self.top_bar(ui));
        egui::Panel::top("tabs").frame(frame(DEEP, 18, 7)).show(ui, |ui| self.tabs(ui));
        if let Some(problem) = self.model.problem.clone() {
            egui::Panel::top("problem").frame(frame(RED.gamma_multiply(0.18), 18, 8)).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(problem).color(RED));
                    if ui.small_button("Dismiss").clicked() {
                        self.model.problem = None;
                    }
                });
            });
        }
        egui::Panel::left("side").exact_size(236.0).resizable(false).frame(frame(PANEL, 16, 14)).show(ui, |ui| {
            if let Some(s) = self.model.state.as_ref().filter(|_| !self.model.offline) {
                let model = &self.model;
                let asks = &mut self.asks;
                let line = |ui: &mut Ui| {
                    update(ui, model, asks);
                    let mine = glp_core::Build::this();
                    ui.horizontal(|ui| {
                        ui.label(mono(format!("v{}", s.version)).color(GREEN));
                        let about = "The commit it was built from. A plus means that there were changes in it that are in no commit.";
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(mono(&s.build.commit).color(DIM)).on_hover_text(about);
                        });
                    });
                    if s.build.at > 0.0 {
                        ui.label(dim(format!("Built {}", ago(s.build.at))).small());
                    }
                    ui.label(dim(format!("Running for {}", span(glp_core::now() - s.started))).small());
                    // After an update one of them can still be the old one.
                    if s.version != env!("CARGO_PKG_VERSION") || s.build != mine {
                        let text = format!("This window is v{} {}. Quit and start again.", env!("CARGO_PKG_VERSION"), mine.commit);
                        ui.add(egui::Label::new(egui::RichText::new(text).color(AMBER).small()).wrap());
                    }
                };
                egui::Panel::bottom("uptime").frame(Frame::new().inner_margin(Margin::symmetric(0, 6))).show(ui, line);
            }
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| self.sidebar(ui));
        });
        egui::CentralPanel::default().frame(frame(BG, 18, 16)).show(ui, |ui| {
            if self.model.state.is_none() {
                return empty(ui, "Starting the daemon", "This takes a moment the first time.");
            }
            match self.tab {
                Tab::Repos => self.repos(ui),
                Tab::Local => self.local(ui),
                Tab::Held => self.held(ui),
                Tab::Setup => self.setup(ui),
                Tab::Guides => self.guides(ui),
                Tab::Traffic => self.traffic_screen(ui),
            }
        });
        let ctx = ui.ctx().clone();
        self.save_draft(&ctx);
        for ask in self.asks.drain(..) {
            self.link.ask(ask);
        }
        #[cfg(feature = "shots")]
        crate::shots::step(self, &ctx);
    }
}

#[cfg(feature = "shots")]
impl App {
    pub fn shots(&mut self) -> &mut crate::shots::Shots {
        &mut self.shots
    }
}
