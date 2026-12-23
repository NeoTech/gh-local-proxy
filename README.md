# GH Local Proxy

A Windows app that sits between `gh` and GitHub. It shows what every `gh`
command does, keeps you under GitHub's rate limits, and can hold changes until
you approve them.

![Repositories: every gh command, per repository](screenshot-repositories.png)

## Install

Get the installer or the zip from the
[release page](https://github.com/NeoTech/gh-local-proxy/releases). It needs
64-bit Windows, and `git` and `gh`. The installer is for your user only and
needs no administrator. With the zip, unpack all files to one folder and start
`gh-local-proxy.exe`. The programs are not signed, so Windows may warn the first
time; `SHA256SUMS.txt` has the checksums. Uninstalling leaves your settings and
local repositories in `%USERPROFILE%\.gh-local-proxy`.

## Build and run

Needs Rust with the MSVC toolchain, and `gh`.

    cargo build --release
    target\release\gh-local-proxy.exe

The app starts the daemon, `gh-proxyd.exe`, which must be in the same folder.
Press **Send gh through the proxy** to begin.

Closing the window puts the app in the tray, next to the clock, and the daemon
keeps working. Click the icon to open the window again. An orange dot means that
a change waits for your approval. **Quit and stop the daemon** in the icon's menu
ends both. Stopping the daemon, there or under *Proxy and setup*, also sends `gh` and `git` straight to GitHub again. If the daemon was killed
and `gh` or `git push` cannot connect, run:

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
- **Git pushes:** when on, `git push` waits while the app shows the commits and
  the diff. Force pushes and deletions are named as such.

The *Guides* tab has the steps for each setup, with your own addresses filled in.

## Screens

**Held changes:** read a change or a push before it reaches GitHub.

![Held changes](screenshot-held-changes.png)

**Local repositories:** repositories on this PC only, and projects you already have.

![Local repositories](screenshot-local-repositories.png)

**Traffic:** each request, with its contents.

![Traffic](screenshot-traffic.png)

**Guides:** steps for each kind of setup.

![Guides](screenshot-guides.png)

**Proxy and setup:** routing, network access and limits.

![Proxy and setup](screenshot-setup.png)

## Git pushes

The switch adds a `pushInsteadOf` redirect to git's global settings, so
repositories keep their origin and fetching is not touched. The daemon keeps a
copy of each pushed repository in `mirrors`, runs git there, and after approval
pushes on to GitHub with your normal git login. The push is all or nothing, and
fails if the branch on GitHub changed while it waited.

This guards against mistakes, not against someone who wants around it: a
repository with its own `pushurl` is not redirected. Git LFS files must go to
GitHub directly; the guide shows how. Only pushes from this computer are taken.

## Local repositories

The daemon can keep repositories itself, under the owner `local.pc`. Create one
in the app, then use plain git:

    git remote add local https://github.com/local.pc/NAME.git
    git push -u local HEAD

Nothing goes to GitHub and no internet is needed. A rule in git's global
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
lines. `gh repo delete` is refused, because there is no other copy.

**Add an existing project** in the app takes in a project you already have. The
folder stays where it is and gets a remote: `origin` if it has none, otherwise
`local`. Its branches and tags are copied to a local repository, and the app
shows what is not committed or pushed yet. With a GitHub `origin`, gh goes on
using GitHub in that folder; add `-R local.pc/NAME` for the local one. A bare
repository is used where it is.

New repositories go to `repos` in the home folder, or to a folder you choose.

### Workflows

Off by default. Turn on **Run workflows** for a repository in the app, and its
`.github/workflows` run on this PC when you push, open a pull request or call
`gh workflow run`. `gh run list`, `view`, `watch`, `download`, `rerun`,
`cancel` and `gh pr checks` show and steer them.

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
- Two jobs run at a time, each in a fresh folder. The last 50 runs are kept.

The repositories are normal bare repositories in `repos`. There is no other copy.
Only git itself is needed, and only this computer can reach them.

## Other machines

Turn on *Accept machines on the network* and follow the steps shown there. Each
machine needs the access key and has to trust `ca.pem`, a certificate that only
works for `api.github.com` and `uploads.github.com`. Keep `ca-key.pem` private.

Only GitHub can be reached through the proxy. Git over HTTPS from other machines
is passed on encrypted: only its size is shown.

## Files

Everything is in `%USERPROFILE%\.gh-local-proxy`. The log there holds addresses
and results. Contents of requests stay in memory.
Copies of repositories you pushed are in `mirrors`; they can be deleted.
Local repositories are in `repos`, their issues and pull requests in
`local.sqlite`; those are the only copy.

## Code

| Folder | What |
| --- | --- |
| `crates/core` | Shared types and rules: limits, reads and writes, hiding secrets |
| `crates/daemon` | The proxy, and the GitHub stand-in for local repositories (`gql`, `api`, `forge`) |
| `crates/app` | The egui app |

`cargo test --workspace` runs the daemon against a stand-in for GitHub, with the
installed `git` and `gh` in an isolated setup.
`cargo build --features gh-local-proxy/shots` adds a mode that saves a picture
of every screen to the folder in `GH_LOCAL_PROXY_SHOTS`.

## Release

`release.ps1` runs the tests and builds the installer and the zip on this
computer, without GitHub Actions. `release.ps1 -Publish` also uploads them to
the release page, tagged with the version in `Cargo.toml` and with the notes for
it in `CHANGELOG.md`. Needs [Inno Setup 6](https://jrsoftware.org/isinfo.php).

## License

Copyright 2026 NeoTech. Licensed under the [Apache License 2.0](LICENSE).
