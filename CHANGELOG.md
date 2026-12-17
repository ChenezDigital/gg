# Changelog

All notable changes to gg are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and gg uses [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.0] - 2026-12-17

### Added

- The dashboard has an *Update gg* item (`l`) that runs `gg self-update`. It shows a newer release in its title and on that item while it is open: it now starts the daily check itself when it opens, instead of only after you leave it.
- `gg --help` ends with the path of the config file in use, and the dashboard shows it under the Profiles pane.
- Adding or editing a profile offers the key pairs already in `~/.ssh` that no profile uses, so an existing key can be used instead of generating a new one. One that seems to belong to the account is chosen to start with: a key the account lists on github.com or gitlab.com, else one whose comment holds the profile's email, else one whose name or comment holds the username.
- `gg pr`: runs `gh pr` as the GitHub account of the profile the repository's remote authenticates as, whichever account `gh` has active. With no arguments, or only flags, it opens a pull request (`gh pr create`). The repository is passed to `gh` with the remote's SSH alias translated back to the real host. If `gh` isn't logged in to the account, `gg` offers `gh auth login` and then restores the previously active account.

### Changed

- Clone, Init and adding or editing a profile ask everything on one form instead of one question at a time. Clone and Init show theirs over the dashboard. Fields show their defaults, are checked as you type, and fill each other in: Clone's directory follows the repository, and Init's owner, `origin` URL and folder follow the account and name. `gg profile add` and `gg profile edit` use the same form in the terminal. Init no longer asks "Proceed?" separately: submitting the form is the confirmation.
- The dashboard's Repository and Profiles panes are laid out in aligned columns: Repository rows carry a `repo` / `user` / remote-name label, and Profiles lines up name, key status and GitHub user.

### Fixed

- A config without profiles no longer empties gg's managed block in `~/.ssh/config`. Running `gg` once with `GG_CONFIG` pointing at a missing or empty file used to remove the `Host` aliases of every real profile, breaking pushes through them. `gg` now leaves the file alone and warns; removing the last profile with `gg profile remove` still removes its host.
- Profile colors and yellow highlights are readable in Windows PowerShell 5.1, whose console remaps dark magenta to its blue background and dark yellow to near-white. The default profile was invisible there. gg now uses the bright color variants.
- `install.sh` on Linux failed with a 404: it asked for a glibc build (`gg-<arch>-unknown-linux-gnu.tar.gz`) that no release has. It downloads the static musl build again, and no longer adds an application-menu entry, which a command-line program doesn't need. Releases keep building musl, which `gg self-update` downloads.
- An empty `GG_CONFIG` is ignored instead of being taken as the config file's path.

## [0.3.0] - 2026-12-02

### Added

- Starting a repository from the dashboard. When you open `gg` outside a Git repository, the left column becomes a *New repository* menu: *Init* creates one and *Clone* clones one. *Init* walks through owner account, repository name, default branch (`main`), connection (SSH or HTTPS) and, when `gh` is logged in to the account, offers to create the repository on the host too (`gh repo create`, falling back to local-only setup otherwise). Nothing touches disk until a final confirmation, so backing out to clone instead leaves no trace.
- The dashboard header shows the running version, and a `↑ vX.Y.Z available` note when the once-a-day update check has found a newer release.

### Changed

- The dashboard footer is pinned to the bottom of the terminal.

## [0.2.0] - 2026-11-26

### Added

- GitHub CLI (`gh`) integration. `gg setup`, the dashboard's *Add profile* and `gg profile add` offer `gh`'s logged-in accounts as new profiles, pre-filled with the account's username, name and public (or no-reply) email. Setup also asks which `gh` account an imported `~/.ssh/config` entry signs in as.
- New keys (setup, `gg ssh keygen`, dashboard *Generate key* and *Public key*) can be added to the profile's GitHub account with `gh`, using that account's own login. If `gh` lacks the `admin:public_key` permission, gg offers the sign-in that grants it and switches `gh`'s active account back afterwards.
- After a clone, gg asks whether to switch to the new repository. In the dashboard, the Git column becomes available right away; `gg clone` (or leaving the dashboard after switching) opens a shell in the repository.

### Changed

- `~/.ssh/config` is kept in sync automatically: every command and every profile change adds missing aliases and drops stale ones (with a backup), so the dashboard's *Sync config* item is gone and setup no longer asks. `gg ssh sync` remains for the detailed report. Its messages now go to stderr.
- Prompts use the same ✓ / ✗ symbols as the rest of gg, and the dashboard shows changed files as `±` instead of `✎`.
- The "Press any key to return to gg…" line is ended, so the shell prompt after quitting starts on its own line.

## [0.1.1] - 2026-11-26

### Fixed

- Windows: the dashboard no longer shows boxes (`⍰`) or misaligned profile rows in the classic console window used by Windows PowerShell 5.1 and `cmd`. gg now uses symbols every Windows console font has (`*`, `√`, `×`, `►`) there; Windows Terminal, VS Code and ConEmu keep the full set. `GG_GLYPHS=plain|fancy` overrides the choice.
- Windows: Ctrl-C now cancels prompts opened from the dashboard (setup wizard, profile questions such as "Add another profile?") instead of leaving you stuck until you answer.
- Ctrl-C at a prompt now always exits with status 130; it sometimes printed `gg: IO error: read interrupted` and exited with 1.

## [0.1.0] - 2026-11-25

First release.

### Added

- Per-repository Git accounts: commit identity plus SSH host alias and key per profile.
- Interactive dashboard, setup wizard and Git shortcuts (`gg clone`, `gg commit`, `gg push`, ...).
- `~/.ssh/config` management, key generation and `gg ssh test`.
- `gg self-update` and a daily new-release notice.
- Linux (musl), macOS and Windows (x64 and ARM64) builds with checksums and build provenance attestations.
- `install.sh` and `install.ps1` (Windows PowerShell 5.1 and PowerShell 7).

[Unreleased]: https://github.com/ChenezDigital/gg/compare/v0.4.0...HEAD
[0.4.0]: https://github.com/ChenezDigital/gg/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/ChenezDigital/gg/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/ChenezDigital/gg/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/ChenezDigital/gg/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/ChenezDigital/gg/releases/tag/v0.1.0
