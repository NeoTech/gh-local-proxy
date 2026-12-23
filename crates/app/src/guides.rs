//! Step-by-step setups, filled in with this computer's real addresses.

use crate::app::{App, Tab};
use crate::link::{Ask, Command};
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
                self.guide_later(ui, &s);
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
                self.asks.push(Ask::Do(Command::RouteGh(!on)));
            }
            step(ui, 2, "Try it in a terminal.");
            copy_line(ui, "gh api rate_limit", "gh api rate_limit");
            ui.label(dim(self.last(false)));
        });
    }

    fn guide_pushes(&mut self, ui: &mut Ui, set: &Settings) {
        let on = self.model.git_port == Some(set.port);
        guide(ui, "git push on this PC", "Push as usual, look at it here, and send it to GitHub when you want. Repositories keep their origin, and fetching and pulling go straight to GitHub.", onoff(on), true, false, |ui| {
            step(ui, 1, "Turn it on. This redirects pushes to github.com in git's global settings, for SSH and HTTPS alike.");
            let name = if on { "Send pushes straight to GitHub" } else { "Send pushes through the proxy" };
            if ui.button(name).clicked() {
                self.route_git(!on);
            }
            step(ui, 2, "Check it inside a repository. The address starts with this when it is on:");
            ui.label(mono(format!("http://127.0.0.1:{}/git/", set.port)).color(BLUE));
            let check = "git remote get-url --push origin";
            copy_line(ui, check, check);
            ui.label(dim("This only reads git's settings, so the proxy does not notice it."));
            step(ui, 3, "Test the whole way to GitHub. This sends no commits.");
            let test = "git push --dry-run origin HEAD";
            copy_line(ui, test, test);
            self.push_contact(ui);
            step(ui, 4, "Push as usual. git is done at once and says that the push is not on GitHub yet. Send it under Held changes, also after a restart.");
            if self.model.items.values().any(|e| e.method == "PUSH" && e.host.ends_with("github.com")) {
                ui.label(dim(self.last(true)));
            }
            ui.label(dim("Until then, nobody else sees the commits, checks on GitHub do not start, and gh cannot open a pull request for a new branch. git itself believes that they are on GitHub until the next git fetch."));
            ui.label(dim("Pushing the same branch again replaces what waits. Once a repository was pushed through here, pushing also works without internet."));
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

    fn push_contact(&self, ui: &mut Ui) {
        let Some(c) = self.model.state.as_ref().and_then(|s| s.push_contact.as_ref()) else {
            ui.label(dim("git has not come by since the daemon started."));
            return;
        };
        match &c.error {
            None => ui.label(RichText::new(format!("It works. git asked about {} {}, and GitHub answered.", c.repo, ago(c.at))).color(GREEN)),
            Some(e) => ui.label(RichText::new(format!("git came by for {} {}, but GitHub could not be reached: {e}", c.repo, ago(c.at))).color(AMBER)),
        };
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
            ui.label(dim("Click a run under Local repositories to see its steps and log while it goes on. For each workflow file you choose where it runs: on this PC, on GitHub, on both or on neither."));
            ui.label(dim("To keep a single job off GitHub, also in copies of the project, add this line to the job:"));
            let only = format!("if: github.repository_owner == '{LOCAL_OWNER}'");
            copy_line(ui, &only, &only);
            ui.label(dim("A workflow can publish a release without GitHub Actions if you turn on May use my GitHub login for it. Name the repository on GitHub in the command, and push the commit there first:"));
            let release = "gh release create v1.0 dist/* --repo OWNER/NAME --target ${{ github.sha }}";
            copy_line(ui, release, release);
            ui.label(dim("Jobs for ubuntu and macos run here too, in the bash that comes with Git. Setup actions use the version installed on this PC. Other marketplace actions, containers and secrets do not work."));
            step(ui, 5, "Work as usual. Nothing goes to GitHub until you press Push all under Local repositories.");
            ui.label(dim("The address says github.com so that gh recognises it. git sends it to this PC, and GitHub allows no owner name with a dot, so it cannot be mistaken for a real one."));
            ui.add_space(4.0);
            ui.label("Good to know");
            ui.label(dim("If a project has a remote here and one on GitHub, choose once which one gh uses:"));
            let choose = format!("gh repo set-default {LOCAL_OWNER}/{name}");
            copy_line(ui, &choose, &choose);
            ui.label(dim("The daemon must be running. If it is not, git says that it cannot connect, and nothing is sent anywhere."));
            ui.label(dim("Not there: releases, projects, milestones and comments on single lines. gh says so, and nothing is sent to GitHub. Links that gh prints do not open in a browser. Other machines cannot reach local repositories."));
            ui.label(dim("Remove from list deletes nothing. Add the project or the folder again to get it back with its issues. To delete one for good, delete its folder too. Open folder shows where it is."));
        });
    }

    fn guide_later(&mut self, ui: &mut Ui, s: &Snapshot) {
        let on = s.settings.work_locally;
        guide(ui, "Work locally, push all later", "gh repo create makes the repository on this PC. Everything you do with it is recorded, and played back to GitHub when you want.", onoff(on), false, false, |ui| {
            step(ui, 1, "Turn it on. From then on, new repositories land here. Those that are on GitHub already are not affected.");
            if ui.button(if on { "Make new repositories on GitHub again" } else { "Work locally" }).clicked() {
                self.asks.push(Ask::Do(Command::Save(Box::new(Settings { work_locally: !on, ..s.settings.clone() }))));
            }
            if !self.model.routed() {
                ui.label(RichText::new("gh does not go through the proxy yet. Turn that on in the first guide.").color(AMBER));
            }
            step(ui, 2, "Make a repository inside a project folder, as you would on GitHub.");
            let new = "gh repo create NAME --private --source . --push";
            copy_line(ui, new, new);
            step(ui, 3, "Work as usual with git and gh: commits, issues, pull requests, comments and merges. No internet is needed.");
            step(ui, 4, "Press Push all under Local repositories. If the repository is not on GitHub, it is made. The next time, only what is new is sent. Untick a branch there to keep it on this PC.");
            if ui.button("Open Local repositories").clicked() {
                self.tab = Tab::Local;
            }
            ui.label(dim("The same in a terminal, in the folder of this app:"));
            copy_line(ui, "glp repo push-all NAME", "glp repo push-all NAME");
            step(ui, 5, "The project's remote stays on this PC, so you can go on like this. To work with GitHub directly instead, fill in the owner and name:");
            let switch = "git remote set-url origin https://github.com/OWNER/NAME.git";
            copy_line(ui, switch, switch);
            ui.add_space(4.0);
            ui.label("Good to know");
            ui.label(dim("Issues can get other numbers on GitHub. Mentions like #3 are changed to match. Everything is dated the day it is sent and is in your name."));
            ui.label(dim("Squashed and rebased pull requests arrive closed, with a comment. Approvals arrive as comments, because GitHub does not let you approve your own work."));
            ui.label(dim("If a step fails, it stops there. Fix the cause and press Try again, or leave out that step. Nothing is sent twice."));
            ui.label(dim("It goes one way: what others do on GitHub does not come back by itself. Their commits are never overwritten."));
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
            self.machine_on(ui, s, set, 2);
            ui.add_space(4.0);
            ui.label("To undo it on that machine");
            machine_off(ui);
        });
    }

    /// The steps on the other machine, counted from `n`.
    pub fn machine_on(&self, ui: &mut Ui, s: &Snapshot, set: &Settings, n: u8) {
        step(ui, n, "Copy this certificate to the machine. It is valid for api.github.com and uploads.github.com only. Never copy ca-key.pem.");
        copy_line(ui, &s.ca_path, &s.ca_path);
        step(ui, n + 1, "Trust it there.");
        let trust = [
            ("Windows", "certutil -user -addstore Root ca.pem"),
            ("macOS", "security add-trusted-cert -r trustRoot -k ~/Library/Keychains/login.keychain-db ca.pem"),
            ("Debian, Ubuntu", "sudo cp ca.pem /usr/local/share/ca-certificates/gh-local-proxy.crt && sudo update-ca-certificates"),
        ];
        for (name, line) in trust {
            ui.label(dim(name).small());
            copy_line(ui, line, line);
        }
        step(ui, n + 2, "Start gh there with the proxy. The name before the key is what you see here, so give each machine its own.");
        let hidden = if self.show_key { set.access_key.as_str() } else { "••••••••" };
        let lines = |ui: &mut Ui, ip: &str| {
            let address = |key: &str| format!("http://laptop:{key}@{ip}:{}", set.port);
            ui.label(dim("macOS, Linux").small());
            let line = |key: &str| format!("alias gh='HTTPS_PROXY={} gh'", address(key));
            copy_line(ui, &line(hidden), &line(&set.access_key));
            ui.label(dim("Windows PowerShell, for this window").small());
            let line = |key: &str| format!("$env:HTTPS_PROXY = '{}'", address(key));
            copy_line(ui, &line(hidden), &line(&set.access_key));
        };
        // The first is the one this PC uses itself.
        if let Some((first, others)) = s.lan_addresses.split_first() {
            lines(ui, first);
            if !others.is_empty() {
                egui::CollapsingHeader::new("If the machine cannot reach that address").show(ui, |ui| {
                    ui.label(dim("This PC has more. Use the one on the same network as the machine."));
                    others.iter().for_each(|ip| lines(ui, ip));
                });
            }
        }
        let seen = self.model.items.values().rev().find(|e| e.client.contains('(') && e.phase == Phase::Done);
        ui.label(dim(match seen {
            Some(e) => format!("It works. Last seen: {}, {}.", e.client, ago(e.started)),
            None => "No other machine seen yet.".into(),
        }));
    }

    pub fn route_git(&mut self, on: bool) {
        self.asks.push(Ask::Do(Command::RoutePushes(on)));
    }
}

/// Undoes `machine_on` on the other machine.
pub fn machine_off(ui: &mut Ui) {
    step(ui, 1, "Let gh go straight to GitHub again. If you put the line in a file that starts with the terminal, such as .bashrc or your PowerShell profile, remove it there.");
    ui.label(dim("macOS, Linux").small());
    copy_line(ui, "unalias gh", "unalias gh");
    ui.label(dim("Windows PowerShell").small());
    let line = "Remove-Item Env:HTTPS_PROXY";
    copy_line(ui, line, line);
    step(ui, 2, "Stop trusting the certificate.");
    let trust = [
        ("Windows", "certutil -user -delstore Root \"GH Local Proxy (this computer only)\""),
        ("macOS", "security delete-certificate -t -c \"GH Local Proxy (this computer only)\" ~/Library/Keychains/login.keychain-db"),
        ("Debian, Ubuntu", "sudo rm /usr/local/share/ca-certificates/gh-local-proxy.crt && sudo update-ca-certificates --fresh"),
    ];
    for (name, line) in trust {
        ui.label(dim(name).small());
        copy_line(ui, line, line);
    }
    ui.label(dim("git on that machine was never changed. To lock a machine out from here, make a new access key: that locks out all of them until they get the new one."));
}
