//! Step-by-step setups, filled in with this computer's real addresses.

use crate::app::{App, Tab};
use crate::link::Ask;
use crate::theme::*;
use crate::widgets::*;
use eframe::egui::{self, Align, Color32, Layout, RichText, Ui};
use glp_core::{LOCAL_OWNER, Phase, Settings, Snapshot};

fn step(ui: &mut Ui, n: u8, text: &str) {
    ui.add_space(4.0);
    ui.horizontal_top(|ui| {
        ui.label(RichText::new(format!("{n}.")).color(GREEN));
        ui.add(egui::Label::new(text).wrap());
    });
}

fn guide(ui: &mut Ui, name: &str, about: &str, status: (&str, Color32), open: bool, force: bool, add: impl FnOnce(&mut Ui)) {
    card(ui, |ui| {
        ui.horizontal(|ui| {
            dot(ui, status.1);
            ui.label(title(name));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(RichText::new(status.0).color(status.1));
            });
        });
        ui.label(dim(about));
        egui::CollapsingHeader::new("Steps").id_salt(name).default_open(open).open(force.then_some(true)).show(ui, |ui| {
            add(ui);
            ui.add_space(4.0);
        });
    });
    ui.add_space(6.0);
}

fn onoff(on: bool) -> (&'static str, Color32) {
    if on { ("On", GREEN) } else { ("Off", DIM) }
}

impl App {
    pub fn guides(&mut self, ui: &mut Ui) {
        let Some(s) = self.model.state.clone() else { return };
        let set = self.draft.clone().unwrap_or_else(|| s.settings.clone());
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            ui.add_enabled_ui(!self.model.offline, |ui| {
                self.guide_gh(ui);
                self.guide_pushes(ui, &set);
                self.guide_local(ui, &s);
                self.guide_network(ui, &s, &set);
            });
            guide(ui, "Undo everything", "For when gh or git cannot connect, or before you remove this app.", ("", DIM), false, false, |ui| {
                step(ui, 1, "Stop the daemon under Proxy and setup. gh and git then go straight to GitHub again. Local repositories wait until it runs again.");
                step(ui, 2, "If the app does not start, or before you remove it, run this in a terminal. It also removes the rule for local repositories. The repositories themselves stay.");
                let exe = std::env::current_exe().unwrap_or_default().with_file_name("gh-proxyd.exe");
                let line = format!("& \"{}\" unroute", exe.display());
                copy_line(ui, &line, &line);
                step(ui, 3, "If the computer was turned off while the daemon was running, gh and pushes fail until you open this app or run the line above.");
            });
        });
    }

    fn last(&self, push: bool) -> String {
        let hit = self.model.items.values().rev().find(|e| (e.method == "PUSH") == push && e.host.ends_with("github.com"));
        match hit {
            Some(e) => format!("It works. Last seen: {}, {}.", what(e), ago(e.started)),
            None => "Nothing seen yet.".into(),
        }
    }

    fn guide_gh(&mut self, ui: &mut Ui) {
        let on = self.model.routed();
        guide(ui, "gh on this PC", "See, pace and approve what gh does.", onoff(on), !on, false, |ui| {
            step(ui, 1, "Turn it on. This sets http_unix_socket in gh's own settings.");
            let name = if on { "Send gh straight to GitHub" } else { "Send gh through the proxy" };
            if ui.button(name).clicked() {
                self.asks.push(Ask::Route(!on));
            }
            step(ui, 2, "Try it in a terminal.");
            copy_line(ui, "gh api rate_limit", "gh api rate_limit");
            ui.label(dim(self.last(false)));
        });
    }

    fn guide_pushes(&mut self, ui: &mut Ui, set: &Settings) {
        let on = self.model.git_port == Some(set.port);
        guide(ui, "git push on this PC", "See the commits and the diff before they reach GitHub. Repositories keep their origin, and fetching and pulling go straight to GitHub.", onoff(on), true, false, |ui| {
            step(ui, 1, "Turn it on. This redirects pushes to github.com in git's global settings, for SSH and HTTPS alike.");
            let name = if on { "Send pushes straight to GitHub" } else { "Send pushes through the proxy" };
            if ui.button(name).clicked() {
                self.route_git(!on, set);
            }
            step(ui, 2, "Check it inside a repository. The address starts with this when it is on:");
            ui.label(mono(format!("http://127.0.0.1:{}/git/", set.port)).color(BLUE));
            let check = "git remote get-url --push origin";
            copy_line(ui, check, check);
            step(ui, 3, "Push as usual. git waits in the terminal until you approve under Held changes. The first push from a repository takes longer, because a copy is fetched.");
            ui.label(dim(self.last(true)));
            ui.add_space(4.0);
            ui.label("If it does not work");
            ui.label(dim("The address is still github.com: the repository has its own push address. Remove it with this, if you do not need it."));
            let own = "git config --unset-all remote.origin.pushurl";
            copy_line(ui, own, own);
            ui.label(dim("GitHub cannot be reached: the daemon uses your normal git login but cannot ask for a password. For SSH, load the key into ssh-agent. This must work without a question:"));
            let ssh = "ssh -o BatchMode=yes -T git@github.com";
            copy_line(ui, ssh, ssh);
            ui.label(dim("The repository uses Git LFS: send its large files directly. Fill in the owner and name."));
            let lfs = "git config lfs.url https://github.com/OWNER/NAME.git/info/lfs";
            copy_line(ui, lfs, lfs);
        });
    }

    fn guide_local(&mut self, ui: &mut Ui, s: &Snapshot) {
        let n = s.local.len() as u64;
        let count = plural(n, "repository", "repositories");
        let status = if n > 0 { (count.as_str(), GREEN) } else { ("None yet", DIM) };
        guide(ui, "Repositories on this PC only", "Clone, fetch and push with normal git commands, without internet or a GitHub account.", status, false, false, |ui| {
            step(ui, 1, "Create one under Local repositories. The first time, this adds a rule for these addresses to git's global settings.");
            if ui.button("Open Local repositories").clicked() {
                self.tab = Tab::Local;
            }
            let name = s.local.iter().max_by(|a, b| a.updated.total_cmp(&b.updated)).map_or("NAME", |r| r.name.as_str());
            step(ui, 2, "Fill it.");
            crate::local::fill(ui, name);
            step(ui, 3, "Use gh for issues and pull requests, inside the project folder.");
            if !self.model.routed() {
                ui.label(RichText::new("gh does not go through the proxy yet. Turn that on in the first guide.").color(AMBER));
            }
            copy_line(ui, "gh issue create", "gh issue create");
            copy_line(ui, "gh pr create", "gh pr create");
            copy_line(ui, "gh pr merge", "gh pr merge");
            ui.label(dim("gh can also make the repository. This replaces steps 1 and 2:"));
            let new = format!("gh repo create {LOCAL_OWNER}/NAME --private --source . --push");
            copy_line(ui, &new, &new);
            step(ui, 4, "If the project has files in .github/workflows, you can turn on Run workflows under Local repositories.");
            ui.label(dim("They then run on this PC when you push or open a pull request, without Docker and with your user rights. Only turn this on for projects you trust."));
            copy_line(ui, "gh run list", "gh run list");
            copy_line(ui, "gh pr checks", "gh pr checks");
            ui.label(dim("Jobs for ubuntu and macos run here too, in the bash that comes with Git. Setup actions use the version installed on this PC. Other marketplace actions, containers and secrets do not work."));
            step(ui, 5, "Work as usual. Pushes to local repositories do not wait for approval, but you see them under Traffic.");
            ui.label(dim("The address says github.com so that gh recognises it. git sends it to this PC, and GitHub allows no owner name with a dot, so it cannot be mistaken for a real one."));
            ui.add_space(4.0);
            ui.label("Good to know");
            ui.label(dim("The daemon must be running. If it is not, git says that it cannot connect, and nothing is sent anywhere."));
            ui.label(dim("Not there: releases, projects, milestones and comments on single lines. gh says so, and nothing is sent to GitHub. Links that gh prints do not open in a browser. Other machines cannot reach local repositories."));
            ui.label(dim("To delete one that was made here, delete its folder. Open folder shows where it is. Remove from list only takes it off the list."));
        });
    }

    fn guide_network(&mut self, ui: &mut Ui, s: &Snapshot, set: &Settings) {
        let come = std::mem::take(&mut self.open_network);
        guide(ui, "gh on another machine", "One quota and one log for several machines. Pushes from other machines are not shown or held.", onoff(set.lan), false, come, |ui| {
            step(ui, 1, "Accept machines on the network, under Proxy and setup.");
            if !set.lan {
                if ui.button("Open Proxy and setup").clicked() {
                    self.tab = Tab::Setup;
                }
                ui.label(dim("The next steps appear when it is on."));
                return;
            }
            step(ui, 2, "Copy this certificate to the machine. It is valid for api.github.com and uploads.github.com only. Never copy ca-key.pem.");
            copy_line(ui, &s.ca_path, &s.ca_path);
            step(ui, 3, "Trust it there.");
            let trust = [
                ("Windows", "certutil -user -addstore Root ca.pem"),
                ("macOS", "security add-trusted-cert -r trustRoot -k ~/Library/Keychains/login.keychain-db ca.pem"),
                ("Debian, Ubuntu", "sudo cp ca.pem /usr/local/share/ca-certificates/gh-local-proxy.crt && sudo update-ca-certificates"),
            ];
            for (name, line) in trust {
                ui.label(dim(name).small());
                copy_line(ui, line, line);
            }
            step(ui, 4, "Start gh there with the proxy. The name before the key is what you see here, so give each machine its own.");
            let hidden = if self.show_key { set.access_key.as_str() } else { "••••••••" };
            for ip in &s.lan_addresses {
                let address = |key: &str| format!("http://laptop:{key}@{ip}:{}", set.port);
                ui.label(dim("macOS, Linux").small());
                let line = |key: &str| format!("alias gh='HTTPS_PROXY={} gh'", address(key));
                copy_line(ui, &line(hidden), &line(&set.access_key));
                ui.label(dim("Windows PowerShell, for this window").small());
                let line = |key: &str| format!("$env:HTTPS_PROXY = '{}'", address(key));
                copy_line(ui, &line(hidden), &line(&set.access_key));
            }
            if s.lan_addresses.len() > 1 {
                ui.label(dim("This PC has several addresses. Use the one on the same network as the machine.").small());
            }
            let seen = self.model.items.values().rev().find(|e| e.client.contains('(') && e.phase == Phase::Done);
            ui.label(dim(match seen {
                Some(e) => format!("It works. Last seen: {}, {}.", e.client, ago(e.started)),
                None => "No other machine seen yet.".into(),
            }));
        });
    }

    pub fn route_git(&mut self, on: bool, set: &Settings) {
        self.asks.push(Ask::RouteGit(on.then(|| (set.port, set.git_key.clone()))));
    }
}
