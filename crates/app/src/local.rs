//! Repositories kept on this computer.

use crate::app::{App, Pick};
use crate::link::{Ask, Command};
use crate::theme::*;
use crate::widgets::*;
use eframe::egui::{self, Align, Key, Layout, TextEdit, Ui};
use glp_core::{FlowChange, LOCAL_OWNER, LocalFlow, LocalRepo, LocalRun, Look, Project, PushAll, Settings};

pub fn address(name: &str) -> String {
    format!("https://github.com/{LOCAL_OWNER}/{name}.git")
}

impl App {
    pub fn local(&mut self, ui: &mut Ui) {
        let Some(s) = self.model.state.clone() else { return };
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            card(ui, |ui| {
                ui.label(title("New local repository"));
                ui.label(dim("Kept on this PC. Works without internet, and goes to GitHub only when you push all of it. There is no other copy, so include it in your backup."));
                ui.add_space(4.0);
                ui.add_enabled_ui(!self.model.offline, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(mono(format!("{LOCAL_OWNER}/")).color(DIM));
                        let field = ui.add(TextEdit::singleline(&mut self.new_repo).hint_text("name").desired_width(260.0));
                        let enter = field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                        let name = self.new_repo.trim().to_owned();
                        let clicked = ui.add_enabled_ui(!name.is_empty(), |ui| primary(ui, "Create").clicked()).inner;
                        if (clicked || enter) && !name.is_empty() {
                            self.asks.push(Ask::Do(Command::NewRepo(name)));
                            self.new_repo.clear();
                        }
                    });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label(dim("New ones go to"));
                        ui.label(mono(&s.repo_folder)).on_hover_text("Repositories you already have stay where they are.");
                        if ui.small_button("Change folder…").clicked() {
                            self.pick = Some(Pick::NewRepos);
                        }
                        if !s.settings.repo_folder.is_empty() && ui.small_button("Use standard folder").clicked() {
                            self.asks.push(Ask::Do(Command::Save(Box::new(Settings { repo_folder: String::new(), ..s.settings.clone() }))));
                        }
                    });
                });
            });
            card(ui, |ui| {
                let about = "gh repo create makes the repository on this PC instead of on GitHub. Issues, pull requests and commits stay here too, until you push all of it. Needs gh to go through the proxy.";
                setting(ui, "Work locally", about, |ui| {
                    let mut on = s.settings.work_locally;
                    ui.add_enabled_ui(!self.model.offline, |ui| {
                        if switch(ui, &mut on, "Work locally").changed() {
                            self.asks.push(Ask::Do(Command::Save(Box::new(Settings { work_locally: on, ..s.settings.clone() }))));
                        }
                    });
                });
            });
            card(ui, |ui| self.adopt(ui));
            ui.add_space(6.0);
            if s.local.is_empty() {
                card(ui, |ui| empty(ui, "No local repositories yet", "Name one above. The steps to fill it appear here."));
            }
            let mut repos = s.local.clone();
            repos.sort_by(|a, b| b.updated.total_cmp(&a.updated));
            // A new one has no commits yet and is what you came for.
            repos.sort_by_key(|r| r.branch.is_some());
            for r in &repos {
                self.local_one(ui, r);
            }
        });
    }

    fn adopt(&mut self, ui: &mut Ui) {
        ui.label(title("Add an existing project"));
        ui.label(dim("The folder stays where it is and gets one more git remote. Its branches and tags are copied to a local repository. A remote to GitHub is left alone."));
        ui.add_space(4.0);
        let Some((path, mut name)) = self.adopting.clone() else {
            ui.add_enabled_ui(!self.model.offline, |ui| {
                if ui.button("Choose folder…").clicked() {
                    self.pick = Some(Pick::Existing);
                }
            });
            return;
        };
        ui.label(mono(path.display().to_string()));
        ui.horizontal(|ui| {
            ui.label(mono(format!("{LOCAL_OWNER}/")).color(DIM));
            ui.add(TextEdit::singleline(&mut name).desired_width(260.0));
            self.adopting = Some((path.clone(), name.clone()));
            if ui.add_enabled_ui(!name.trim().is_empty(), |ui| primary(ui, "Add").clicked()).inner {
                self.asks.push(Ask::Do(Command::Adopt { path, name: name.trim().to_owned() }));
                self.adopting = None;
            }
            if ui.button("Cancel").clicked() {
                self.adopting = None;
            }
        });
    }

    fn local_one(&mut self, ui: &mut Ui, r: &LocalRepo) {
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(title(format!("{LOCAL_OWNER}/{}", r.name)).color(BLUE));
                if r.missing {
                    badge(ui, "Not found", RED);
                } else if r.branch.is_none() {
                    badge(ui, "Empty", AMBER);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("Open folder").clicked() {
                        let _ = std::process::Command::new("explorer").arg(&r.path).spawn();
                    }
                    let about = format!("Deletes nothing: {} and your project folder stay as they are. To get it back with its issues, add one of them again under Add an existing project.", r.path);
                    if ui.add_enabled(!self.model.offline, egui::Button::new("Remove from list")).on_hover_text(about).clicked() {
                        self.asks.push(Ask::Do(Command::Forget(r.name.clone())));
                    }
                });
            });
            if r.missing {
                ui.label(dim(format!("{} cannot be found. Is it on a drive that is not connected?", r.path)));
                return;
            }
            if let Some(p) = &r.project {
                project(ui, p);
                if !p.here.is_empty() && !p.hub.is_empty() && !p.missing {
                    let mut on = p.pushes_here;
                    let now = if on {
                        format!("On: they use this PC ({}). GitHub gets it with Push all. For what others did on GitHub: git pull {} {}", p.here, p.hub, p.branch)
                    } else {
                        format!("Off: they use GitHub ({}). Turn it on to push here first and send it to GitHub later with Push all.", p.hub)
                    };
                    let runs = if r.run_workflows { " Each push here runs the workflows that are on." } else { "" };
                    setting(ui, "git push and git pull use this PC", &(now + runs), |ui| {
                        let control = ui.add_enabled_ui(!self.model.offline, |ui| switch(ui, &mut on, "git push and git pull use this PC")).inner;
                        if control.changed() {
                            self.asks.push(Ask::Do(Command::LocalFirst { repo: r.name.clone(), on }));
                        }
                    });
                }
            }
            if let Some(branch) = &r.branch {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 16.0;
                    ui.label(mono(branch).color(GREEN));
                    ui.label(dim(plural(r.branches as u64, "branch", "branches")));
                    ui.label(dim(ago(r.updated)));
                    ui.add(egui::Label::new(dim(&r.subject)).truncate());
                });
                let line = format!("git clone {}", address(&r.name));
                copy_line(ui, &line, &line);
                self.outbox(ui, r);
                items(ui, r);
                self.workflows(ui, r);
            } else {
                fill(ui, &r.name);
            }
        });
    }
}

impl App {
    /// What GitHub has not got yet, and the button that sends it.
    fn outbox(&mut self, ui: &mut Ui, r: &LocalRepo) {
        let o = &r.outbox;
        if o.count == 0 && o.target.is_empty() && o.branches.is_empty() {
            return;
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let left = match (o.count, o.target.as_str()) {
                (0, "") => "Nothing to send".into(),
                (0, to) if o.branches.is_empty() => format!("Everything is on GitHub, in {to}"),
                (0, to) => format!("The rest is on GitHub, in {to}"),
                (n, "") => format!("{} not on GitHub", plural(n as u64, "step", "steps")),
                (n, to) => format!("{} not in {to} yet", plural(n as u64, "step", "steps")),
            };
            ui.label(title(left));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if o.running {
                    ui.label(egui::RichText::new(format!("Sending, {} done", o.done)).color(BLUE));
                    ui.spinner();
                } else if o.count > 0 && self.sending.as_ref().is_none_or(|(n, _)| *n != r.name) {
                    ui.add_enabled_ui(!self.model.offline, |ui| {
                        let again = o.error.is_some();
                        if primary(ui, if again { "Try again" } else { "Push all" }).clicked() {
                            match o.target.is_empty() {
                                true => self.sending = Some((r.name.clone(), PushAll { to: Some(r.name.clone()), public: Some(o.public), ..Default::default() })),
                                false => self.asks.push(Ask::Do(Command::PushAll { repo: r.name.clone(), how: Default::default() })),
                            }
                        }
                        if again && !o.target.is_empty() && ui.button("Leave out this step").clicked() {
                            self.asks.push(Ask::Do(Command::PushAll { repo: r.name.clone(), how: PushAll { skip: true, ..Default::default() } }));
                        }
                    });
                }
            });
        });
        if !o.running && (o.branches.len() > 1 || o.branches.iter().any(|b| !b.goes)) {
            ui.horizontal_wrapped(|ui| {
                ui.label(dim("Branches to send"));
                for b in &o.branches {
                    let mut goes = b.goes;
                    let about = match b.needed {
                        Some(n) => format!("Pull request #{n} needs this branch on GitHub."),
                        None if b.goes => "Click to keep this branch on this PC only, until you tick it again.".into(),
                        None => "Stays on this PC. Tick it to send it with the rest.".into(),
                    };
                    let can = b.needed.is_none() && !self.model.offline;
                    if ui.add_enabled(can, egui::Checkbox::new(&mut goes, &b.name)).on_hover_text(&about).on_disabled_hover_text(&about).changed() {
                        let how = glp_core::BranchChoice { name: b.name.clone(), goes };
                        self.asks.push(Ask::Do(Command::Branch { repo: r.name.clone(), how }));
                    }
                }
            });
        }
        if let Some(e) = &o.error {
            ui.label(egui::RichText::new(e).color(RED));
        }
        if let Some((_, how)) = self.sending.as_mut().filter(|(n, _)| *n == r.name) {
            let (mut go, mut stop) = (false, false);
            ui.horizontal(|ui| {
                ui.label(dim("Name on GitHub"));
                ui.add(TextEdit::singleline(how.to.get_or_insert_default()).hint_text("name or owner/name").desired_width(260.0));
                go = primary(ui, "Push all to GitHub").clicked();
                stop = ui.button("Cancel").clicked();
            });
            ui.checkbox(how.public.get_or_insert(o.public), "Make it public: everyone can see it. Otherwise it is private.");
            ui.checkbox(&mut how.existing, "It is on GitHub already and has something in it. Add this to it.");
            ui.label(dim("Makes the repository if it is not there, then sends the steps below in order, in your name and with today's date. Issue numbers can change; mentions like #3 follow."));
            if go {
                let mut how = how.clone();
                how.to = how.to.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty() && *t != r.name);
                self.asks.push(Ask::Do(Command::PushAll { repo: r.name.clone(), how }));
            }
            if go || stop {
                self.sending = None;
            }
        }
        if o.count > 0 {
            egui::CollapsingHeader::new("Steps").id_salt((&r.path, "steps")).show(ui, |ui| {
                o.steps.iter().for_each(|s| drop(ui.label(dim(s))));
                if o.count > o.steps.len() {
                    ui.label(dim(format!("and {} more", o.count - o.steps.len())));
                }
            });
        }
    }

    fn workflows(&mut self, ui: &mut Ui, r: &LocalRepo) {
        if r.workflows == 0 && r.runs.is_empty() && !r.run_workflows {
            return;
        }
        ui.add_space(4.0);
        let head = format!("Run workflows on this PC ({})", plural(r.workflows as u64, "file", "files"));
        let about = "Runs the commands in .github/workflows on this PC, with your user rights, when you push. Only for projects you trust.";
        setting(ui, &head, about, |ui| {
            let mut on = r.run_workflows;
            ui.add_enabled_ui(!self.model.offline, |ui| {
                if switch(ui, &mut on, "Run workflows on this PC").changed() {
                    self.asks.push(Ask::Do(Command::Workflows { repo: r.name.clone(), on }));
                }
            });
        });
        for f in &r.flows {
            self.flow(ui, r, f);
        }
        if let Some(e) = &r.flows_error {
            ui.label(egui::RichText::new(e).color(RED));
        }
        // Someone can switch them on GitHub's page too.
        let old = self.asked.get(&r.path).is_none_or(|t| t.elapsed().as_secs() > 60);
        if old && !self.model.offline && !r.flows.is_empty() && !r.outbox.target.is_empty() {
            self.asked.insert(r.path.clone(), std::time::Instant::now());
            self.asks.push(Ask::Do(Command::AskGithub(r.name.clone())));
        }
        if r.runs.is_empty() {
            if r.run_workflows {
                ui.label(dim("No runs yet. The next push starts them."));
            }
            return;
        }
        let going = r.runs.iter().filter(|r| r.status != "completed").count();
        let head = match going {
            0 => plural(r.runs.len() as u64, "run", "runs"),
            n => format!("{}, {n} going", plural(r.runs.len() as u64, "run", "runs")),
        };
        egui::CollapsingHeader::new(head).id_salt((&r.path, "runs")).default_open(true).show(ui, |ui| {
            for run in r.runs.iter().take(8) {
                self.run(ui, r, run);
            }
            if r.runs.len() > 8 {
                ui.label(dim("Older ones: gh run list"));
            }
        });
    }

    fn flow(&mut self, ui: &mut Ui, r: &LocalRepo, f: &LocalFlow) {
        let mut change = |how: FlowChange| {
            let how = FlowChange { file: f.path.clone(), ..how };
            self.asks.push(Ask::Do(Command::Workflow { repo: r.name.clone(), how }));
        };
        let offline = self.model.offline;
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let here = f.on && r.run_workflows;
                let mut login = f.login;
                let about = "Off: gh in this workflow reaches only this PC.\nOn: when it runs on this PC, it can do on GitHub whatever you can, such as publish a release. The workflow does not see your login, and changes wait under Held changes if you turned that on.";
                if ui.add_enabled(here && !offline, egui::Checkbox::new(&mut login, "May use my GitHub login")).on_hover_text(about).changed() {
                    change(FlowChange { login: Some(login), ..Default::default() });
                }
                ui.add_space(14.0);
                let about = match (r.outbox.target.as_str(), f.github) {
                    ("", _) => "This repository is not on GitHub yet.".to_owned(),
                    (_, None) if r.flows_asking => "Asking GitHub…".to_owned(),
                    (to, None) => format!("Not found in {to}. Push it there first, or check your internet."),
                    (to, Some(true)) => format!("GitHub Actions runs it for {to}. Click to stop that. Takes effect at once."),
                    (to, Some(false)) => format!("GitHub Actions does not run it for {to}. Click to let it. Takes effect at once."),
                };
                let can = f.github.is_some() && !r.flows_asking && !offline;
                if place(ui, "GitHub", f.github == Some(true), can, &about) {
                    change(FlowChange { github: f.github.map(|on| !on), ..Default::default() });
                }
                let about = if r.run_workflows { "Runs here when you push to this local repository." } else { "Turn on Run workflows on this PC first." };
                if place(ui, "This PC", here, r.run_workflows && !offline, about) {
                    change(FlowChange { on: Some(!f.on), ..Default::default() });
                }
                ui.label(dim("Runs on"));
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.label(&f.name);
                    ui.add(egui::Label::new(mono(f.path.rsplit('/').next().unwrap_or("")).color(DIM)).truncate());
                });
            });
        });
    }

    fn run(&mut self, ui: &mut Ui, r: &LocalRepo, run: &LocalRun) {
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(dim(ago(run.started)).small());
                let (text, color) = match (run.status.as_str(), run.conclusion.as_str()) {
                    ("queued", _) => ("Waiting", AMBER),
                    ("in_progress", _) => ("Running", AMBER),
                    (_, "success") => ("Passed", GREEN),
                    (_, "failure") => ("Failed", RED),
                    (_, "skipped") => ("Skipped", DIM),
                    _ => ("Stopped", DIM),
                };
                ui.label(egui::RichText::new(text).color(color));
                if run.status != "completed" && ui.small_button("Stop").clicked() {
                    self.asks.push(Ask::Do(Command::StopRun(run.id)));
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    badge(ui, &run.workflow, BLUE);
                    ui.label(mono(&run.branch).color(DIM));
                    let open = self.look.is_some_and(|l| l.run == run.id);
                    let text = format!("{} {}", if open { "▼" } else { "►" }, run.title);
                    let title = ui.add(egui::Label::new(text).truncate().sense(egui::Sense::click()));
                    if title.on_hover_text("Click to see its steps and log").on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        self.open_run((!open).then_some(Look { run: run.id, ..Default::default() }));
                    }
                });
            });
        });
        if self.look.is_some_and(|l| l.run == run.id) {
            self.inside(ui, r, run);
        }
    }

    pub fn open_run(&mut self, look: Option<Look>) {
        self.show_run = look.is_some_and(|l| self.look.is_none_or(|old| old.run != l.run));
        self.look = look;
        self.asks.push(Ask::Look(look));
    }

    /// Jobs, steps and the log of the run that is open.
    fn inside(&mut self, ui: &mut Ui, r: &LocalRepo, run: &LocalRun) {
        let Some(look) = self.look else { return };
        let detail = match &self.model.run {
            Some((at, Ok(d))) if at.run == run.id => d.clone(),
            Some((at, Err(e))) if at.run == run.id => {
                ui.label(egui::RichText::new(e).color(RED));
                return;
            }
            _ => {
                ui.label(dim("Loading"));
                return;
            }
        };
        let mut next = look;
        let frame = egui::Frame::new().fill(BG).corner_radius(6).inner_margin(10).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                for (i, j) in detail.jobs.iter().enumerate() {
                    let text = format!("{} {}  {}", sign(&j.status, &j.conclusion).0, j.name, took(j.started, j.completed));
                    if ui.selectable_label(i == detail.job, egui::RichText::new(text).color(sign(&j.status, &j.conclusion).1)).clicked() {
                        next = Look { run: run.id, job: Some(i), step: None };
                    }
                }
            });
            let Some(job) = detail.jobs.get(detail.job) else { return };
            for n in &job.notes {
                ui.label(egui::RichText::new(n).color(if n.starts_with("error") { RED } else { AMBER }));
            }
            ui.separator();
            for (i, s) in job.steps.iter().enumerate() {
                ui.horizontal(|ui| {
                    let (mark, color) = sign(&s.status, &s.conclusion);
                    ui.label(egui::RichText::new(mark).color(color));
                    // Steps that did not begin have nothing to show.
                    let begun = s.started > 0.0;
                    let name = egui::Button::selectable(i == detail.step, &s.name);
                    if ui.add_enabled(begun, name).clicked() {
                        next = Look { run: run.id, job: Some(detail.job), step: Some(i) };
                    }
                    ui.label(dim(took(s.started, s.completed)).small());
                });
            }
            if job.steps.is_empty() {
                ui.label(dim("Waits for its turn."));
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let name = job.steps.get(detail.step).map_or("", |s| s.name.as_str());
                ui.label(title(format!("Log: {name}")));
                if look.step.is_some() || look.job.is_some() {
                    if ui.small_button("Follow what runs").on_hover_text("Go to the step that is running, or that failed").clicked() {
                        next = Look { run: run.id, ..Default::default() };
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.small_button("Copy log").clicked() {
                        ui.ctx().copy_text(detail.log.clone());
                    }
                });
            });
            let whole = format!("gh run view {} -R {LOCAL_OWNER}/{} --log", run.id, r.name);
            if detail.cut {
                ui.label(dim("Only the end is shown. All of it, when the run is over:"));
                copy_line(ui, &whole, &whole);
            }
            let lines: Vec<&str> = detail.log.lines().collect();
            egui::Frame::new().fill(DEEP).corner_radius(4).inner_margin(8).show(ui, |ui| {
                ui.set_width(ui.available_width());
                let height = ui.text_style_height(&egui::TextStyle::Monospace);
                // Stays at the end while more comes in, until one scrolls up.
                let area = egui::ScrollArea::both().id_salt((run.id, detail.job, detail.step)).max_height(280.0).auto_shrink([false, true]).stick_to_bottom(true);
                area.show_rows(ui, height, lines.len().max(1), |ui, range| {
                    if lines.is_empty() {
                        ui.label(dim("No output yet."));
                    }
                    for l in lines.get(range).unwrap_or_default() {
                        let color = if l.contains("##[error]") || l.starts_with("error") || l.contains("FAILED") { RED } else { TEXT };
                        ui.add(egui::Label::new(mono(*l).color(color)).extend());
                    }
                });
            });
            if !detail.artifacts.is_empty() {
                ui.label(dim(format!("Artifacts: {}. Get them with:", detail.artifacts.join(", "))));
                let get = format!("gh run download {} -R {LOCAL_OWNER}/{}", run.id, r.name);
                copy_line(ui, &get, &get);
            }
        });
        if std::mem::take(&mut self.show_run) {
            frame.response.scroll_to_me(Some(Align::TOP));
        }
        if next != look {
            self.open_run(Some(next));
        }
    }
}

/// A mark for how a job or step stands.
fn sign(status: &str, conclusion: &str) -> (&'static str, egui::Color32) {
    match (status, conclusion) {
        ("in_progress", _) => ("●", AMBER),
        ("completed", "success") => ("✔", GREEN),
        ("completed", "failure") => ("✖", RED),
        ("completed", _) => ("–", DIM),
        _ => ("○", DIM),
    }
}

fn took(started: f64, completed: f64) -> String {
    if started <= 0.0 {
        return String::new();
    }
    let s = (if completed > 0.0 { completed } else { glp_core::now() } - started).max(0.0) as u64;
    if s < 60 { format!("{s} s") } else { format!("{} min {} s", s / 60, s % 60) }
}

/// The folder someone works in, and what is not in the repository yet.
fn project(ui: &mut Ui, p: &Project) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 12.0;
        ui.label(dim("Project"));
        if ui.add(egui::Label::new(mono(&p.path)).sense(egui::Sense::click())).on_hover_text("Click to open").clicked() {
            let _ = std::process::Command::new("explorer").arg(&p.path).spawn();
        }
        if p.missing {
            ui.label(egui::RichText::new("cannot be read now").color(RED));
            return;
        }
        if !p.branch.is_empty() {
            ui.label(mono(&p.branch).color(GREEN));
        }
        if p.changed > 0 {
            ui.label(egui::RichText::new(plural(p.changed as u64, "file not committed", "files not committed")).color(AMBER));
        }
        if p.ahead > 0 {
            let about = if p.here.is_empty() { "These are not in the local repository.".into() } else { format!("They can be on GitHub already. To put them here: git push {} {}", p.here, p.branch) };
            ui.label(egui::RichText::new(plural(p.ahead as u64, "commit not in the repository here", "commits not in the repository here")).color(AMBER)).on_hover_text(about);
        }
        if p.changed + p.ahead == 0 && !p.branch.is_empty() {
            ui.label(dim("all of it is in the repository here"));
        }
    });
}

fn items(ui: &mut Ui, r: &LocalRepo) {
    let open = |pull: bool| r.items.iter().filter(|i| i.pull == pull && i.state == "OPEN").count() as u64;
    if r.items.is_empty() {
        ui.label(dim("No issues or pull requests yet."));
        return;
    }
    let head = format!("{} open, {} open", plural(open(false), "issue", "issues"), plural(open(true), "pull request", "pull requests"));
    egui::CollapsingHeader::new(head).id_salt(&r.path).default_open(true).show(ui, |ui| {
        const MOST: usize = 30;
        // Open ones first; the list comes newest first.
        let mut list: Vec<_> = r.items.iter().collect();
        list.sort_by_key(|i| i.state != "OPEN");
        for i in list.iter().take(MOST) {
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(dim(ago(i.updated)).small());
                    let (text, color) = match i.state.as_str() {
                        "OPEN" => ("Open", GREEN),
                        "MERGED" => ("Merged", PURPLE),
                        _ => ("Closed", DIM),
                    };
                    ui.label(egui::RichText::new(text).color(color));
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.label(mono(format!("#{}", i.number)).color(DIM));
                        if i.pull {
                            badge(ui, "PR", BLUE);
                        }
                        for l in &i.labels {
                            badge(ui, l, AMBER);
                        }
                        let show = format!("gh {} view {} -R {LOCAL_OWNER}/{} --comments", if i.pull { "pr" } else { "issue" }, i.number, r.name);
                        let title = ui.add(egui::Label::new(&i.title).truncate().sense(egui::Sense::click()));
                        if title.on_hover_text(format!("Click to copy: {show}")).clicked() {
                            ui.ctx().copy_text(show);
                        }
                    });
                });
            });
        }
        if list.len() > MOST {
            ui.label(dim(format!("And {} more. gh issue list and gh pr list show them all.", list.len() - MOST)));
        }
    });
}

/// How to get commits into a new repository.
pub fn fill(ui: &mut Ui, name: &str) {
    ui.label(dim("From a project that has commits, inside its folder:"));
    let add = format!("git remote add local {}", address(name));
    copy_line(ui, &add, &add);
    copy_line(ui, "git push -u local HEAD", "git push -u local HEAD");
    ui.label(dim("Or start empty:"));
    let clone = format!("git clone {}", address(name));
    copy_line(ui, &clone, &clone);
}

/// One of the places a workflow can run. True when it was clicked.
fn place(ui: &mut Ui, name: &str, on: bool, can: bool, about: &str) -> bool {
    let mut now = on;
    ui.add_enabled_ui(can, |ui| {
        ui.label(name);
        switch(ui, &mut now, name).on_hover_text(about).on_disabled_hover_text(about).changed()
    })
    .inner
}
