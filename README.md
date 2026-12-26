# sweepmac

[![ci](https://github.com/karol-blaszczyk/sweepmac/actions/workflows/ci.yml/badge.svg)](https://github.com/karol-blaszczyk/sweepmac/actions/workflows/ci.yml)
[![license: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

A tiny macOS cleanup helper. Finds regenerable caches (the kind that rebuild
themselves on next use), reports how much space each is holding, and clears the
ones you pick.

**Safe by default** — running it just *scans*. Nothing is deleted unless you
pass `--clean` (CLI) or confirm in the review dialog (GUI). Documents and
projects are never scanned. Anything that would destroy data — Docker volumes —
is quarantined in its own confirmation path and is never bulk-selected.

**On git repositories**: earlier versions never looked at them at all. As of
v0.3.0 they can be scanned, but only when you ask — `-c git` / `--all` on the
CLI, a **Scan repositories** button in the GUI, **Scan git worktrees…** in the
menu bar. Nothing walks a repository on its own. That scan is strictly
read-only: it runs git plumbing (`rev-parse`, `diff-index --cached`,
`ls-files`, `log`) with `GIT_OPTIONAL_LOCKS=0` and never `git status`, which
against a foreign work-tree leaves a stale `.git/index.lock` that breaks the
repo. See [Git worktrees](#git-worktrees).

Ships as three front-ends over one shared core (`src/lib.rs`):

- **CLI** (`sweepmac`) — zero dependencies, Rust std only.
- **GUI** (`sweepmac-gui`) — a native window built with
  [egui/eframe](https://github.com/emilk/egui), opt-in behind the `gui` feature.
- **Menu bar** (`sweepmac-tray`) — a monochrome broom glyph in the macOS
  top-right status bar that reports what's reclaimable and hands cleanup to the
  window's review step, built with
  [tray-icon](https://github.com/tauri-apps/tray-icon) + tao, opt-in behind the
  `tray` feature.

Both GUI and tray are feature-gated so a plain `cargo install` keeps the CLI
dependency-free.

## Install

### Homebrew cask — the app (recommended)

```bash
brew tap karol-blaszczyk/sweepmac https://github.com/karol-blaszczyk/sweepmac
brew install --cask sweepmac
```

That drops `sweepmac.app` in `/Applications` (the menu-bar agent) and puts the
`sweepmac` and `sweepmac-gui` binaries on your PATH from inside the bundle, so
one command gets you all three front-ends. `brew upgrade --cask sweepmac`
updates it; `brew uninstall --cask sweepmac` removes it cleanly.

Releases up to v0.4.1 are **not signed or notarized**, so the first launch
needs one extra step: when macOS blocks it, choose **Done** (not "Move to
Trash"), then allow it under **System Settings → Privacy & Security →
"Open Anyway"**. A release built with the signing secrets below is signed with
a Developer ID and notarized, and opens without that step.

### Homebrew formula — CLI only

Builds from source on your machine, so nothing is ever quarantined and no
signing is involved. No `.app`: you get three binaries and run the tray from a
terminal.

```bash
brew install karol-blaszczyk/sweepmac/sweepmac   # sweepmac, sweepmac-gui, sweepmac-tray
```

Track `main` with `brew install --HEAD karol-blaszczyk/sweepmac/sweepmac`.

### DMG

Every [release](https://github.com/karol-blaszczyk/sweepmac/releases) attaches a
`sweepmac.dmg` with a drag-to-install `sweepmac.app` — the same artifact the
cask installs, if you would rather not go through Homebrew. Same Gatekeeper
step as above, or clear the flag yourself:

```bash
xattr -d com.apple.quarantine /Applications/sweepmac.app
```

### From a checkout

```bash
# CLI only (tiny, no deps):
cargo install --path .

# CLI + GUI:
cargo install --path . --features gui

# Everything (CLI + GUI + menu-bar app):
cargo install --path . --features "gui tray"
# binaries land in ~/.cargo/bin/{sweepmac,sweepmac-gui,sweepmac-tray}
```

## Menu bar (top-right)

```bash
sweepmac-tray
```

Adds a monochrome broom glyph to the macOS menu bar — a proper template image,
so macOS tints it for light and dark menu bars automatically
([assets/tray](assets/tray)). **Click it to open the window**, or to bring it to
the front when it is already open. A right-click shows a small menu:

- `{amount} safely reclaimable` and `{free} free of {total}` — status only.
- **Scan now** — measures; never deletes.
- **Review recommended cleanup…** — opens the window on its review step.
- **Scan git worktrees…** — opt-in; reports reclaimable build dirs and how many
  worktrees are safe to remove. Deliberately a separate line, not folded into
  the headline total.
- **Open sweepmac** / **Quit**.

When a scan finds a limit crossed (see [Limits and the weekly
check](#limits-and-the-weekly-check)), the status item shows `!` and each
warning is added to the top of the menu as `… — Review cleanup…`, one click
from the window's review step.

The menu bar never deletes anything on its own: every cleanup goes through the
window's review step. Scanning runs off the main thread so the menu never
blocks.

> Run straight from the terminal it works, but also shows a Dock icon. To make
> it a pure background menu-bar app (no Dock icon) and launch it at login, wrap
> it in a minimal `.app` bundle with `LSUIElement = true` in its Info.plist and
> add it to System Settings → General → Login Items.

## GUI

```bash
sweepmac-gui
```

A single window, ordered by how risky each decision is:

1. **Storage summary** — the anchor: `10.7 GB safely reclaimable`, a capacity
   meter, and `8.5 GB free of 460.4 GB` next to `19.2 GB free after cleaning`
   (the words use the meter's blue and green, so they double as its legend).
   Under 15 GB free the free figure turns amber with "low on space"; a cache
   over its size limit gets its own amber line here.
2. **Runaway log files** — shown open whenever a scan finds a log over 256 MB
   in a home dotfolder or `~/Library/Application Support`. Never preselected.
   A ticked log is emptied in place, not deleted, so whatever writes it keeps
   running; "still growing" marks one written in the last 10 minutes.
3. **Caches** — one grouped list (Developer / System / App caches, ML models,
   Python environments, Other caches), each group showing its item count and
   total. Safe caches arrive ticked and their groups open; app caches, models
   and Poetry virtualenvs are never preselected. Rows under 50 MB fold into an
   "N small items" line. **Other caches** lists folders over 100 MB in
   `~/Library/Caches` and `~/.cache` that the catalogue doesn't name — opt-in,
   emptied in place. **Old Claude Code sessions** lists the folders sessions
   left in `/private/tmp`, see [below](#old-claude-code-sessions). When macOS
   keeps sweepmac from reading a folder (usually the Trash), a notice here names
   it and opens the **Full Disk Access** settings, because its size would
   otherwise show as empty.
4. **Also on this Mac** — where the rest of the space is: Docker and simulator
   devices (cleaned under Advanced), and large app data such as VM disks, chat
   apps and Codex, each with how to clear it. Its button goes to the right
   place: **Open Unity Hub** / **Open Telegram** / **Open Codex** (when
   installed), **Clear media…** for WhatsApp (its own confirmation, media
   only), **Trim VM disk** for Colima, **Delete image…** for the Claude VM (its
   own confirmation, quits Claude first), and **Show in Finder** for the rest.
5. **Advanced developer cleanup** — collapsed: Docker build cache, unused
   images, stopped containers and networks, plus the `node_modules` finder and
   every iOS simulator device with its size and how long it has been unused
   (**Select N unused 30+ days**; a booted device is locked). Per-image removal
   has its own list, with in-use images locked.
6. **Git worktrees & build caches** — collapsed and empty until you press
   **Scan repositories**. Each worktree shows its branch, its size split into
   build output vs. source, and a verdict. Build directories are ordinary
   selectable rows; a worktree verified safe gets its own **Remove worktree…**
   button; an unsafe one is shown read-only with the reason.
7. **Big files** — empty until you press **Find big files**: single files of
   2 GB or more in Movies, Downloads and Desktop, each with **Show in Finder**.
   Report only — sweepmac never deletes them.
8. **Chat media** — WhatsApp's downloaded media. Never part of Review & Clean:
   **Clear media…** opens its own confirmation, and refuses while WhatsApp is
   running. Your chats stay and your phone keeps its own copies.
9. **Irreversible cleanup** — a separate collapsed danger zone for Docker
   volumes, which hold real data. These are never included by Review & Clean or
   by any select-all, and deleting them needs its own confirmation.
10. **Recent activity** — collapsed until something happens, then it opens with
   the result and the full output behind a details toggle.

Rows have a checkbox and a size, not a button each. One persistent action bar at
the bottom reports `3 items selected · 4.7 GB` and offers **Review & Clean**,
which opens a review dialog listing exactly what will go, what it should
reclaim, and a final `Clean 4.7 GB`. With nothing selected it reads
`Select items to clean` and stays disabled.

Scanning and cleaning run on background threads, so the window never freezes and
a background rescan never greys out the controls. The window follows your macOS
light/dark appearance.

## Usage

```bash
sweepmac                      # dry run: scan everything and report sizes
sweepmac --clean              # clean default categories (system, macos, dev, xcode)
sweepmac --clean --all        # also clean app caches (Brave/Spotify/Ableton — they re-download)
sweepmac --clean -c envs      # delete Poetry virtualenvs (never part of --all)
sweepmac check                # report caches over their limit and low free space
sweepmac check --notify       # …and post a notification if any (what the weekly check runs)
sweepmac schedule on          # opt-in weekly check (LaunchAgent); `off` / `status`
sweepmac --clean -c dev,xcode # clean only the given categories
sweepmac --clean --docker     # also: docker builder/image prune -af
sweepmac --clean --simulators # also: xcrun simctl delete unavailable
sweepmac --clean --old-simulators [DAYS]  # delete simulator devices unused for DAYS (default 30)
sweepmac --clean -c logs      # empty runaway log files (over 256 MB) in place
sweepmac --clean -c other     # clear cache folders the catalogue doesn't name
sweepmac --clean -c claude    # delete Claude Code session folders untouched for 2+ days
sweepmac -c big               # report files over 2 GB in Movies/Downloads/Desktop
sweepmac --clean --whatsapp-media   # clear WhatsApp's downloaded media (asks separately)
sweepmac --clean -y           # skip the confirmation prompt
sweepmac -c git               # find git worktrees + their build dirs (opt-in)
sweepmac --clean -c git       # delete those build dirs (regenerable)
sweepmac --remove-worktree <path>   # remove ONE verified-safe worktree
sweepmac fix-pty              # raise the macOS pty limit (fixes "out of pty devices")
sweepmac fix-pty --persist    # …and make it survive reboots (/etc/sysctl.conf)
sweepmac --help
```

## Categories

| Category | Targets |
|----------|---------|
| `system` | User logs + diagnostic reports (`~/Library/Logs`), Trash |
| `macos`  | "Cleanup At Startup" temp staging |
| `dev`    | Poetry (`cache/` + `artifacts/` only), pip, uv (`uv cache prune` when uv is installed), Yarn, pnpm (cache + store), npm, npx, GitHub CLI, Swift Package Manager, Playwright, Puppeteer, Homebrew, Gradle, Maven, Cargo, Go build, JetBrains caches |
| `xcode`  | DerivedData (build cache), iOS DeviceSupport symbols |
| `git`    | Git worktrees and their regenerable build dirs *(opt-in — the only category that looks inside a repository)* |
| `app`    | Chrome, Firefox, Edge, Arc, Brave, Slack, Discord, VS Code, Zoom, Notion, Figma, Telegram, Spotify, Ableton caches, ChatGPT Codex runtime *(opt-in — these re-download; apps you don't have scan as empty and are hidden)* |
| `models` | Hugging Face downloaded models *(opt-in — each re-downloads, often GBs)* |
| `envs`   | Poetry virtualenvs (`~/Library/Caches/pypoetry/virtualenvs`) *(opt-in, never in `--all` — each project needs `poetry install` afterwards)* |
| `logs`   | Log files over 256 MB in home dotfolders and `~/Library/Application Support`, emptied in place *(reported by every scan, cleaned only when asked)* |
| `other`  | Folders over 100 MB in `~/Library/Caches` and `~/.cache` that no target names, emptied in place *(reported by every scan, cleaned only when asked)* |
| `claude` | Claude Code session folders over 10 MB in `/private/tmp/claude-<uid>`, untouched for 2+ days *(reported by every scan, deleted only with `-c claude`, never in `--all`)* |
| `big`    | Files over 2 GB in Movies, Downloads and Desktop *(opt-in, report only — never deleted)* |

`system`, `macos`, `dev`, and `xcode` are cleaned by default — note that
includes **emptying the Trash**. `app`, `models`, `logs`, `other`, `git` and
`big` are opt-in via `--category` or `--all`; `envs` and `claude` only via `-c envs` / `-c claude`, and you can narrow any run with
`-c` (e.g. `-c dev,xcode` to leave Trash and logs alone). A bare `sweepmac`
scan — and a plain `--clean` — reports runaway logs, unlisted caches and old
Claude Code session folders so they can't hide, but still does not walk repositories or personal folders.

## Old Claude Code sessions

Every Claude Code session gets a working folder in `/private/tmp/claude-<uid>`,
and it stays behind when the session ends. Agents clone repositories there, so
the folders add up. sweepmac lists one once nothing in it has changed for 2
days, and locks it when:

- a running process names it, works in it or has a file in it open;
- a Git checkout in it has uncommitted files, a stash, or commits that no
  remote-tracking branch has. sweepmac doesn't go online to ask, so a
  single-branch clone stays locked even after you pushed from it;
- a worktree somewhere else belongs to a repository in it;
- any of these checks fails.

The same checks run again right before a folder is deleted. Two things they
can't see: loose files a session made for you, and a chat that is still open but
has been quiet for days. Look inside before you tick a folder.

## Limits and the weekly check

Caches refill between runs: on one Mac `~/.cache/uv` grew from 3 GB to 30 GB
in two weeks of agent runs. Every scan (CLI, GUI, menu bar) flags:

- a cache over its limit — today `uv` over 5 GB;
- free space under 15 GB.

Limits live in `SIZE_THRESHOLDS` and `LOW_FREE_SPACE_BYTES` in
[src/lib.rs](src/lib.rs). Cleaning `uv` runs `uv cache prune` when `uv` is on
`PATH` (or in Homebrew, `~/.local/bin`, `~/.cargo/bin`), which keeps entries
installed environments still use; without uv the folder is deleted. While uv
programs are running (`uvx` tools, MCP servers, `uv run` apps) prune can't get
the cache lock, so sweepmac removes only the cached environments no process is
using. The size shown for `uv` is what cleaning can free: files shared with
your project venvs (APFS clones) are left out, so it is lower than `du`.

`sweepmac schedule on` installs a LaunchAgent
(`~/Library/LaunchAgents/dev.sweepmac.check.plist`) that runs
`sweepmac check --notify` on Mondays at 10:00. It only measures and posts a
notification; it never deletes. `sweepmac schedule off` removes it.

## App data sweepmac only reports

Some big folders hold your data, not caches, so the scan lists them with a hint
and never deletes them: Telegram and WhatsApp, Cursor state,
Colima/OrbStack/Docker Desktop VMs, Unity editors, simulator runtimes, and
Codex's chat history (`~/.codex/sessions`) and thread workspaces
(`~/.codex/visualizations`, the files each Codex thread created, such as a
whole project).

Three narrow actions are offered because they are safe: WhatsApp's downloaded
media can be cleared (chats stay; refused while WhatsApp runs), and the GUI's
**Trim VM disk** runs `colima ssh -- sudo fstrim -a`, which lets the sparse
Colima disk image give back space a Docker prune freed inside the VM. It
deletes nothing and needs Colima running. The GUI's **Delete image…** on the
Claude desktop VM quits Claude, waits for the VM to stop, and deletes the
unpacked VM files. It keeps `sessiondata.img` (your sessions) and the compressed
copy, from which Claude rebuilds the image when it next needs it.

## Extras

Docker/Colima and iOS simulators are reported in the scan but cleaned through
their own tooling (they need it):

- `--docker` runs `docker builder prune -af` and `docker image prune -af`.
- `--simulators` runs `xcrun simctl delete unavailable`.
- `--old-simulators [DAYS]` runs `xcrun simctl delete <udid>` for each device
  not booted in DAYS (default 30). Booted devices are never touched. The scan
  lists every device with its size and idle time.
- `--whatsapp-media` empties WhatsApp's `Message/Media` folder after its own
  confirmation, and refuses while WhatsApp is running.

> The Colima VM disk image (`~/.colima`) doesn't shrink just from pruning inside
> it. To fully reclaim it when Docker is empty: `colima stop && colima delete`,
> remove any leftover `~/.colima/_lima/_disks/*`, then `colima start` to recreate
> a fresh small VM. sweepmac intentionally does *not* automate this, since it
> stops Docker.

## Git worktrees

Agents (Claude Code and similar) park worktrees under `<repo>/.claude/worktrees/`
and `~/.claude-worktrees/`, and each one carries a full build directory — one
sweepmac worktree held 2.3 GB of Rust `target/` behind 200 KB of source. The
`git` category finds this, but only when asked (`-c git` / `--all` / the GUI's
**Scan repositories** button / the tray's **Scan git worktrees…**):

- **Discovery is read-only.** Every git call is plumbing (`rev-parse`,
  `diff-index --cached`, `diff-files`, `ls-files`, `log`) run with
  `GIT_OPTIONAL_LOCKS=0`, never `git status` — which against a foreign
  work-tree leaves a stale `.git/index.lock` that breaks the repo for its
  actual owner.
- **Build dirs are ordinary cleanup.** `target/`, `node_modules/`, `.next/`,
  `build/`, `dist/`, `__pycache__/`, `.venv/` are reported and selectable in
  *every* worktree, including the primary one — they're regenerable wherever
  they sit, even inside a worktree that must otherwise be kept.
- **A worktree is SAFE to remove only if both hold:** no uncommitted or
  untracked changes outside a build directory, and its branch tip's *tree*
  matches a commit reachable from the repository's default branch — or is an
  ancestor of it. Trees, not commit ancestry: a rebased or cherry-picked branch
  has a different SHA and identical content, and `git branch --merged` calls it
  unmerged. sweepmac walks the default branch's history comparing
  `<commit>^{tree}` against the tip's tree instead.
- **`prunable` is never trusted alone.** Git sets that flag when a worktree's
  gitdir pointer doesn't resolve — which also happens under a bind mount or a
  relocated repo, with the working directory still live. sweepmac checks the
  admin entry under `<repo>/.git/worktrees/<name>/` and whether the directory
  itself exists before drawing any conclusion.
- **Removal is never bulk.** A SAFE worktree gets its own **Remove worktree…**
  button (GUI) or `--remove-worktree <path>` (CLI) — one at a time, matching
  how Docker volumes are quarantined. Before deleting anything, sweepmac tags
  the branch tip as `archive/<branch>` so the commits stay reachable, *then*
  removes the directory, runs `git worktree prune`, and deletes the branch.
- **UNSAFE worktrees are shown, never selectable** — with the specific reason
  (uncommitted changes, unmerged content, missing directory, `prunable` but
  live, …), so you always know why one was left alone.

## Fixing "out of pty devices"

Long macOS uptimes with heavy terminal/tmux/IDE use can exhaust the default
pty limit. `sweepmac fix-pty` raises `kern.tty.ptmx_max` (prompts for an admin
password via the native macOS dialog); `--persist` also writes it to
`/etc/sysctl.conf` so it survives reboots.

## Signing releases

`packaging/make-app.sh` signs and notarizes when it is given a Developer ID
(see the comment at its top); without one it seals the app with an ad-hoc
signature, fine for local use. The release workflow reads these repository
secrets, and builds ad-hoc signed (with a warning) while they are missing:

| Secret | What it holds |
|--------|---------------|
| `MACOS_CERT_P12` | A **Developer ID Application** certificate and its private key, exported as `.p12`, base64-encoded |
| `MACOS_CERT_PASSWORD` | The password chosen when exporting that `.p12` |
| `NOTARY_KEY_P8` | An App Store Connect API key (`.p8`, Developer role or higher), base64-encoded |
| `NOTARY_KEY_ID` | That key's ID |
| `NOTARY_ISSUER_ID` | The issuer ID shown above the keys in App Store Connect |

## Adding a target

Edit the `TARGETS` array in [src/lib.rs](src/lib.rs) — each entry is a path
relative to `$HOME`, a category, a description, whether to clear the
directory's contents or remove it entirely, optional `parts` (clean only these
subfolders) and an optional `note` shown next to it.

## Layout

```
src/lib.rs        shared core: catalogue, scan/clean, Docker, git, selection rules
src/main.rs       CLI (Rust std only, zero dependencies)
src/bin/gui.rs    window: state, workers, sections, review/danger dialogs
src/bin/ui/       presentation only — style.rs (design tokens), widgets.rs
src/bin/tray.rs   menu-bar front-end
assets/app/       app icon (SVG master + PNGs)
assets/tray/      menu-bar template glyph (SVG master + 1x/2x/3x PNG masks)
```

The GUI and tray are feature-gated (`gui`, `tray`), so a default
`cargo build` produces the CLI with no dependencies at all. Selection rules —
what a bulk select may tick, when the primary action is live — live in the
library so they are unit-tested without a window.

## License

[MIT](LICENSE)
