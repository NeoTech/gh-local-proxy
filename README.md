# GH Local Proxy

Sits between `gh`, `git push` and GitHub. It shows what every `gh` command does,
keeps you under GitHub's rate limits, and keeps pushes and changes here until you
send them. You can also work on this computer only and send everything later.

There is an app for Windows, and a command line tool, `glp`, for Windows and
Linux.

![Repositories: every gh command, per repository](screenshot-repositories.png)

## Install

Get the installer or the zip from the
[release page](https://github.com/NeoTech/gh-local-proxy/releases). It needs
64-bit Windows, and `git` and `gh`. The installer is for your user only and
needs no administrator. With the zip, unpack all files to one folder and start
`gh-local-proxy.exe`. The programs are not signed, so Windows may warn the first
time; `SHA256SUMS.txt` has the checksums. Uninstalling leaves your settings and
local repositories in `%USERPROFILE%\.gh-local-proxy`.

For Linux, see [below](#command-line-and-linux).

## Build and run

Needs Rust with the MSVC toolchain, and `gh`.

    cargo build --release
    target\release\gh-local-proxy.exe

The app starts the daemon, `gh-proxyd.exe`, which must be in the same folder.
Press **Send gh through the proxy** to begin.

Closing the window puts the app in the tray, next to the clock, and the daemon
keeps working. Click the icon to open the window again. An orange dot means that
a change waits for your approval. **Quit and stop the daemon** in the icon's menu
ends both. Stopping the daemon, there or under *Proxy and setup*, also sends
`gh` and `git` straight to GitHub again.

If the daemon crashes, it is started again. If that does not help within a few
tries, `gh` and `git` are sent straight to GitHub. Should they still fail to
connect, for example because the computer lost power, open the app or run:

    target\release\gh-proxyd.exe unroute

## What it does

- **Traffic:** each request with its repository, `gh` command, folder, calling
  agent, result and contents. Credentials are hidden.
- **Pacing:** limits requests per minute and at the same time, keeps a gap
  between changes, spreads requests out when the quota gets low, and waits and
  retries when GitHub refuses.
- **Batches:** identical reads at the same time share one request. GraphQL
  reads (`gh pr`, `gh issue`, `gh repo`) that pile up go to GitHub as one query,
  up to 10, and each `gh` gets its own answer. A lone read is not delayed.
  Changes always go one by one. GitHub has no way to combine different REST
  reads (`gh run`, `gh api repos/…`), so those are only shared and paced. Large
  queries cost about the same quota together as apart; small ones cost less.
- **Free answers:** repeated REST reads are checked with an ETag, which costs no
  quota when nothing changed. Identical answers can also be reused for some
  seconds (off by default).
- **Held changes:** when on, everything that changes something waits for a yes
  or no in the app. `gh` waits too.
- **Git pushes:** when on, `git push` is done at once, but the push stays here.
  You see the commits and the diff, and send it to GitHub when you want. Force
  pushes and deletions are named as such.
- **Work locally:** repositories, issues and pull requests on this PC only, and
  one button that plays all of it back to GitHub.

The app asks GitHub once a day for a new version, unless you turn that off, and
installs it when you press **Update**. A copy from the zip links to the release page.

The *Guides* tab has the steps for each setup, with your own addresses filled in.

## Screens

**Held changes:** pushes that are kept here, and changes that wait for a yes.

![Held changes](screenshot-held-changes.png)

**Local repositories:** repositories on this PC only, and projects you already have.

![Local repositories](screenshot-local-repositories.png)

**Workflow runs:** jobs, steps and log, while they run on this PC.

![Workflow run](screenshot-workflow-run.png)

**Traffic:** each request, with its contents.

![Traffic](screenshot-traffic.png)

**Guides:** steps for each kind of setup.

![Guides](screenshot-guides.png)

**Proxy and setup:** routing, network access and limits.

![Proxy and setup](screenshot-setup.png)

## Git pushes

The switch adds a `pushInsteadOf` redirect to git's global settings, so
repositories keep their origin and fetching is not touched. The daemon keeps a
copy of each pushed repository in `mirrors` and takes the push there. git is done
at once and says that the push is not on GitHub yet.

Each push has a history: arrived, kept, sent, failed or dropped. It is written to
disk before git gets its answer, so nothing is lost when the computer stops. Send
it in the app or with `glp send`; if that fails, it stays and you can try again.
The daemon uses your normal git login. A push goes to GitHub completely or not at
all, and is refused if the branch there changed in the meantime.

- Until you send it, nobody else sees the commits, and `gh` cannot open a pull
  request for a new branch.
- git believes the commits are on GitHub until the next `git fetch`.
- Pushing the same branch again replaces what waits.
- Once a repository was pushed through here, pushing works without internet.

This guards against mistakes, not against someone who wants around it: a
repository with its own `pushurl` is not redirected. Git LFS files must go to
GitHub directly; the guide shows how. Only pushes from this computer are taken.

## Local repositories

The daemon can keep repositories itself, under the owner `local.pc`. Create one
in the app, then use plain git:

    git remote add local https://github.com/local.pc/NAME.git
    git push -u local HEAD

Nothing goes to GitHub until you say so, and no internet is needed. A rule in git's global
settings sends these addresses to the daemon. They keep the form of a GitHub
address so that `gh` can recognise them; GitHub allows no dots in owner names, so
they cannot collide with a real account.

With gh going through the proxy, `gh repo create`, `gh issue` and `gh pr` work
for them too, including reviews, labels, search, `--json`, and merging by merge
commit, squash or rebase. "Fixes #1" closes issue 1 on merge. The daemon answers
these itself from `local.sqlite` and never passes them on:

    gh repo create local.pc/NAME --private --source . --push
    gh issue create
    gh pr create

Not there: releases, projects, milestones and comments on single
lines. `gh repo delete` is refused, because there may be no other copy.

**Add an existing project** in the app takes in a project you already have. The
folder stays where it is and gets a remote named `local`. `origin` is for GitHub. Its branches and tags are copied to a local repository, and the app
shows what is not committed or pushed yet. With a GitHub `origin`, gh goes on
using GitHub in that folder; add `-R local.pc/NAME` for the local one. A bare
repository is used where it is.

Plain `git push` and `git pull` go where your branches point. The switch **git push
and git pull use this PC** makes them follow `local`, for new branches too, or `origin`
again. It changes only the project's own git settings, never an address. When it is on,
fetch what others did on GitHub with `git pull origin BRANCH`.

New repositories go to `repos` in the home folder, or to a folder you choose.

### Work locally, push all later

Turn on **Work locally** in the app, or run `glp work-locally on`. gh must go
through the proxy. The usual command then makes the repository on this computer:

    gh repo create NAME --private --source . --push

What happens in a local repository is recorded: commits, issues, pull requests,
labels, comments, reviews and merges. **Push all**, or `glp repo push-all NAME`,
plays it back to GitHub in order. If there is no such repository on GitHub, it is
made, private unless you asked for a public one. It always goes to the project's
`origin`. If there is none on GitHub yet, it sets `origin`, and the repository on this
PC goes on as `local`; plain `git push` still goes there. The next *Push all* sends only
what is new.

To keep a branch here, untick it above *Push all*, or run
`glp repo branch NAME BRANCH off`. It stays until you turn it on again, and then goes
with everything that happened since. A branch that an unsent pull request needs
always goes along.

- GitHub gives its own numbers, so an issue can get another one. Mentions like
  `#3` in texts are changed to match. Everything is dated the day it is sent and
  is in your name.
- Commits keep their IDs. A squashed or rebased pull request is closed with a
  comment instead of shown as merged, because GitHub cannot see that it was.
- GitHub does not let you approve your own pull request, so reviews arrive as
  comments. Assignees other than you are left out.
- It stops at the first step that fails, and goes on from there the next time.
  You can also leave out that step. What belongs to it is left out too.
- A repository on GitHub that has something in it is refused, unless you say that
  this belongs there. Commits that others pushed are never overwritten.
- It goes one way. What others do on GitHub does not come back by itself. To work
  with GitHub directly from then on, turn off **git push and git pull use this PC**.
- Workflow runs are not played back. Pull requests that were finished before
  0.2.0 arrive as closed issues that say so.

### Workflows

Off by default. Turn on **Run workflows** for a repository in the app, and its
`.github/workflows` run on this PC when you push, open a pull request or call
`gh workflow run`. `gh run list`, `view`, `watch`, `download`, `rerun`,
`cancel` and `gh pr checks` show and steer them.

Click a run in the app to see its jobs, steps and log while it goes on. Each
workflow file has two switches: **This PC** and **GitHub**. The second one turns the
workflow off or on at GitHub Actions at once, for a repository that is there too.
They are the same as `gh workflow disable` with `-R local.pc/NAME` or `-R OWNER/NAME`.

There is no Docker and no sandbox: the commands run directly, with your user
rights. Only turn it on for projects you trust. Workflows get a token that opens
nothing on GitHub, and what they push starts no further workflows.

- Works: `needs`, matrices, `if`, expressions, outputs, `env`, path and branch
  filters, inputs, `concurrency`, time limits; bash, PowerShell, cmd and Python.
- Every job runs on this PC, whatever `runs-on` says. Without `windows` in it the
  shell is the bash that comes with Git, but it is still Windows.
- Built in: `actions/checkout`, `upload-artifact`, `download-artifact`. Setup
  actions (Node, Python, Go, Java, .NET, Rust, Bun, pnpm, Deno, uv) use what is
  installed and warn when the version differs. Cache actions do nothing.
- Fails with a clear message: other actions, containers, reusable workflows.
- Never starts: `schedule` and other events. Secrets and variables are empty.
- To keep a job off GitHub's runners and run it only here, give it
  `if: github.repository_owner == 'local.pc'`.
- Two jobs run at a time, each in a fresh folder. The last 50 runs are kept.

The repositories are normal bare repositories in `repos`. Until you push all of
it, there is no other copy.
Only git itself is needed, and only this computer can reach them.

#### Publish from a local workflow

A workflow's `gh` normally reaches only this computer. Turn on **May use my GitHub
login** for one workflow, or run
`glp repo workflows NAME on --file release.yml --login`, and it can do on GitHub
whatever you can. That way a workflow here can build and publish a release:

    - run: gh release create v1.0 dist/* --repo OWNER/NAME --target ${{ github.sha }}

Name the repository with `--repo`, and push the commit to GitHub first. The
workflow does not get to see your login: the daemon adds it, only while that run
goes on. With *Approve changes first* on, each step of the release waits for your
yes. This guards against mistakes. A workflow runs as you, so it could also find
your login by itself; only run workflows you trust.

### Projects with two remotes

When a project has both a local and a GitHub remote, gh asks once which one it
should use, or you tell it:

    gh repo set-default local.pc/NAME

For a single command, add `-R local.pc/NAME` or `-R OWNER/NAME`.

## Command line and Linux

`glp` does what the app does. Add `--json` for scripts, and `--help` for the rest.

| Command | What |
| --- | --- |
| `glp start`, `stop`, `status` | The daemon |
| `glp route gh on`, `glp route pushes on` | Send gh and git pushes through it |
| `glp waiting`, `show ID` | Pushes and changes that wait, with the diff |
| `glp send ID` or `--all`, `glp drop ID` | Send them to GitHub, or not |
| `glp log -f` | Follow the requests |
| `glp work-locally on` | `gh repo create` stays on this computer |
| `glp repo list`, `new`, `add`, `show NAME` | Local repositories |
| `glp repo workflows NAME on` | Run its workflows here, or one with `--file`. With `--github` it is about GitHub Actions |
| `glp repo local-first NAME on` | Plain `git push` and `git pull` use this computer, or GitHub with `off` |
| `glp repo push-all NAME` | Play everything back to GitHub |
| `glp repo branch NAME BRANCH off` | Keep a branch out of it |
| `glp settings` | Show or change settings |
| `glp update` | Whether there is a new version |

On Linux, unpack the `tar.gz` from the release page (64-bit Intel or AMD, glibc
2.35 or newer, such as Ubuntu 22.04). Keep `glp` and `gh-proxyd` in one folder:

    ./glp start
    ./glp route gh on
    ./glp route pushes on

To start it with the computer, save this as
`~/.config/systemd/user/gh-local-proxy.service`, with your own path:

    [Unit]
    Description=GH Local Proxy

    [Service]
    ExecStart=%h/gh-local-proxy/gh-proxyd
    Restart=on-failure

    [Install]
    WantedBy=default.target

Then run `systemctl --user enable --now gh-local-proxy`, and
`loginctl enable-linger` if it should run while nobody is logged in.

## Other machines

Turn on *Accept machines on the network* under *Proxy and setup* and follow the
steps shown there. The steps to undo it on a machine are there too. Each
machine needs the access key and has to trust `ca.pem`, a certificate that only
works for `api.github.com` and `uploads.github.com`. Keep `ca-key.pem` private.

Only GitHub can be reached through the proxy. Git over HTTPS from other machines
is passed on encrypted: only its size is shown.

## Files

Everything is in `.gh-local-proxy` in your user folder. The log there holds
addresses and results. Contents of requests stay in memory.

| What | Holds |
| --- | --- |
| `mirrors` | Copies of repositories you pushed, with the commits of pushes that wait |
| `pushes.sqlite` | The history of pushes, with their commits' titles and diffs |
| `repos` | Local repositories |
| `local.sqlite` | Their issues, pull requests, and what is not on GitHub yet |

Only delete `mirrors` and `pushes.sqlite` when no push waits. The last two may be
the only copy.

## Code

| Folder | What |
| --- | --- |
| `crates/core` | Shared types and rules: limits, reads and writes, hiding secrets |
| `crates/daemon` | The proxy, and the GitHub stand-in for local repositories (`gql`, `api`, `forge`). Kept pushes are in `queue`, *Push all* in `journal` and `play` |
| `crates/client` | Commands to the daemon, and updates, shared by the app and `glp` |
| `crates/cli` | `glp` |
| `crates/app` | The egui app |

`cargo test --workspace` runs the daemon against a stand-in for GitHub, with the
installed `git` and `gh` in an isolated setup.
`cargo build --features gh-local-proxy/shots` adds a mode that saves a picture
of every screen to the folder in `GH_LOCAL_PROXY_SHOTS`.

`linux.sh` builds the daemon and `glp` for Linux on Windows. It needs clang, and
once a Linux in WSL to take the system libraries from; see the top of the file.

## Release

`release.ps1` runs the tests and builds the installer, the zip and the
Linux `tar.gz` on this computer, without GitHub Actions. `release.ps1 -Publish` also uploads them to
the release page, tagged with the version in `Cargo.toml` and with the notes for
it in `CHANGELOG.md`. Needs [Inno Setup 6](https://jrsoftware.org/isinfo.php).

## License

Copyright 2026 NeoTech. Licensed under the [Apache License 2.0](LICENSE).
