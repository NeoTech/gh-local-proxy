# Changes

## 0.5.1

- **Work on this PC first, with plain `git push` and `git pull`.** A switch per
  project under *Local repositories* makes your branches follow `local` (this PC) or
  `origin` (GitHub). In a terminal: `glp repo local-first NAME on`.
- **`origin` is always GitHub.** Adding a project names the repository on this PC
  `local`, also when there is no `origin` yet. *Push all* always goes to `origin`. If
  there is none, it makes the repository on GitHub and sets it. A project from
  `gh repo create` with *Work locally* on gets its `origin` renamed to `local` then.
- "Commits not pushed" now says what it means: they are not in the repository on this
  PC. They can be on GitHub already.
- `release.ps1` asks GitHub through `gh` instead of ssh.

Needs `git` and `gh`, and 64-bit Windows or 64-bit Linux with glibc 2.35 or newer.

## 0.5.0

- **Update from inside the app.** It asks GitHub once a day whether there is a new
  version. *Update* downloads it, compares it with the checksum in the release,
  installs it and starts the app again. You can turn the question off under *Proxy
  and setup*. This works from this version on, for copies from the installer.
- **Choose which branches *Push all* sends.** Untick a branch and it stays on this
  PC until you tick it again, or use `glp repo branch NAME BRANCH off`.
- **The daemon keeps running** when the terminal or program that started it closes,
  and comes back by itself after a crash.
- **Other machines:** *Proxy and setup* shows the steps to turn it on and off on
  another machine, ready to copy.
- `glp update` tells whether there is a new version.

Needs `git` and `gh`, and 64-bit Windows or 64-bit Linux with glibc 2.35 or newer.

## 0.4.0

- **Choose where each workflow runs**: on this PC, on GitHub, on both or on
  neither. Two switches per workflow under *Local repositories*, or
  `glp repo workflows NAME off --file build.yml --github`.
- **Remove from list** works for every local repository, and deletes nothing. Add
  the project again and it is back with its issues.
- The app shows at the bottom left which build it is: version, commit and when it
  was built. `glp --version` and `glp status` tell the commit too.

Needs `git` and `gh`, and 64-bit Windows or 64-bit Linux with glibc 2.35 or newer.

## 0.3.0

- **Look into a workflow run.** Click a run in the app to see its jobs, steps and
  log while it goes on.
- **Switch single workflows on and off**, in the app or with
  `glp repo workflows NAME off --file build.yml`.
- **Publish from a local workflow.** A workflow can be allowed to use your GitHub
  login, for example to create a release without GitHub Actions. Off by default.
- `gh` works in projects that have both a local and a GitHub remote. It used to
  say "cannot answer for local and GitHub repositories at once".
- Programs that workflows start on Windows let your other programs go first.
- `release.ps1` works from Git Bash, and when GitHub's ssh is slow to answer.

Needs `git` and `gh`, and 64-bit Windows or 64-bit Linux with glibc 2.35 or newer.

## 0.2.0

- **Pushes no longer wait.** `git push` is done at once. The push is kept on this
  computer, and you send it to GitHub when you want, also after a restart.
- **Work locally, push all later.** With *Work locally* on, `gh repo create`
  makes the repository on this computer. Commits, issues, pull requests, comments
  and merges are recorded, and *Push all* plays them back to GitHub in order. It
  makes the repository there if there is none, and goes on where it stopped.
- **Command line.** `glp` does what the app does, for scripts and for computers
  without a screen.
- **Linux.** The daemon and `glp` run on 64-bit Linux. The app is for Windows.
- The push guide has a test that sends nothing, and shows when git came by. It
  used to say "Nothing seen yet" until the first push with new commits.
- Pushes and local repositories work with git's `safe.bareRepository=explicit`.

Needs `git` and `gh`, and 64-bit Windows or 64-bit Linux with glibc 2.35 or newer.

## 0.1.0

First release.

- Shows every request `gh` makes, paces them under GitHub's limits, and can hold
  changes and `git push` until you approve them.
- Batches reads: many `gh` commands at once become a few requests.
- Local repositories on this PC only, with issues, pull requests and workflows.
- Stays in the tray when the window is closed.

Needs 64-bit Windows, and `git` and `gh`.
