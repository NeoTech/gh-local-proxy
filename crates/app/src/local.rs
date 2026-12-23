//! Repositories kept on this computer.

use crate::app::{App, Pick};
use crate::link::{Ask, Command};
use crate::theme::*;
use crate::widgets::*;
use eframe::egui::{self, Align, Key, Layout, TextEdit, Ui};
use glp_core::{LOCAL_OWNER, LocalRepo, LocalRun, Project, PushAll, Settings};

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
                    if (r.in_place || r.missing) && ui.button("Remove from list").on_hover_text("The folder and its files stay as they are.").clicked() {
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
        if o.count == 0 && o.target.is_empty() {
            return;
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let left = match (o.count, o.target.as_str()) {
                (0, to) => format!("Everything is on GitHub, in {to}"),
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
        let head = format!("Run workflows ({})", plural(r.workflows as u64, "file", "files"));
        let about = "Runs the commands in .github/workflows on this PC, with your user rights, when you push. Only for projects you trust.";
        setting(ui, &head, about, |ui| {
            let mut on = r.run_workflows;
            ui.add_enabled_ui(!self.model.offline, |ui| {
                if switch(ui, &mut on, "Run workflows").changed() {
                    self.asks.push(Ask::Do(Command::Workflows { repo: r.name.clone(), on }));
                }
            });
        });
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
                    let log = if run.conclusion == "failure" { "--log-failed" } else { "--log" };
                    let show = format!("gh run view {} -R {LOCAL_OWNER}/{} {log}", run.id, r.name);
                    let title = ui.add(egui::Label::new(&run.title).truncate().sense(egui::Sense::click()));
                    if title.on_hover_text(format!("Click to copy: {show}")).clicked() {
                        ui.ctx().copy_text(show);
                    }
                });
            });
        });
    }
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
            ui.label(egui::RichText::new(plural(p.ahead as u64, "commit not pushed", "commits not pushed")).color(AMBER));
        }
        if p.changed + p.ahead == 0 && !p.branch.is_empty() {
            ui.label(dim("all pushed"));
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
