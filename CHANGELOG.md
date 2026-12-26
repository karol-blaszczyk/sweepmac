# Changelog

## v0.4.6 — 2026-12-26

- Clicking the menu bar icon opens the window. The menu moved to right-click.
- sweepmac no longer makes macOS ask for access to Desktop, Documents and
  Downloads: the `node_modules` search that runs when the window opens, and the
  repository scan, skip them unless sweepmac has Full Disk Access. Only **Find
  big files**, which looks in Downloads and Desktop, can still ask.
- New app and menu bar icons.

## v0.4.5 — 2026-12-26

- New **Old Claude Code sessions** group (and `-c claude`): the folders Claude
  Code sessions leave in `/private/tmp/claude-<uid>`, once nothing in them has
  changed for 2 days. They held 38 GB on one Mac. A folder is locked while a
  process uses it, or while a Git checkout in it has uncommitted files, stashes
  or commits that may not be pushed. Never preselected, never in `--all`, and
  checked again right before deleting.
- sweepmac says which folders macOS keeps it from reading, with a button that
  opens the Full Disk Access settings. A blocked Trash used to look empty. The
  big-file finder says so too when it can't look in Downloads or Desktop.

## v0.4.4 — 2026-12-25

- The Claude desktop VM image row has a **Delete image…** button. After its own
  confirmation it quits Claude, waits for the VM to stop and deletes the
  unpacked image (8 GB on one Mac). Session data stays. The old hint said to
  delete the whole folder, which would have removed that too.
- Cleaning the uv cache works while uv programs are running. `uv cache prune`
  can't get the cache lock then, so sweepmac removes the cached environments
  that no running process uses and keeps the rest.
- The uv cache size no longer counts APFS clones, which share their disk space
  with other files. One cache was listed as 4.4 GB when deleting all of it
  would have freed 0.4 GB.
- A long failure message in Recent activity no longer draws over the section
  title or runs off the window: the header shortens it, the entry wraps.

## v0.4.3 — 2026-12-21

- Clicking **Open sweepmac** or a warning in the menu bar brings the window
  it already opened to the front instead of starting another one. Each click
  used to open a new window, and every window rescanned the disk at once.
- Scans are faster: catalogue caches are measured eight at a time, and the
  window lists them as soon as they are measured while logs, simulators and
  app data are measured alongside, each on its own thread.
- A failed cache clean in the GUI now says why, in the activity log and, when
  one item failed, in the summary line (for example "the uv cache is in use by
  running uv programs"). It used to say only "FAILED to clean".

## v0.4.2 — 2026-12-21

- The Unity editors row no longer suggests uninstalling unused versions when
  only one editor is installed: it says it is your only editor and offers
  Show in Finder instead of Open Unity Hub.
- Cleaning the uv cache no longer sits on "Cleaning" for five minutes when
  other uv programs are running (`uvx` tools, MCP servers, `uv run` apps hold
  the cache lock for as long as they run). `uv cache prune` now waits 15 s for
  the lock, then reports that the cache is in use and keeps it.
- Releases can be signed with a Developer ID and notarized: the release
  workflow imports the certificate and API key from repository secrets, and
  `packaging/make-app.sh` signs the binaries, app and DMG with the hardened
  runtime, notarizes the DMG and staples the ticket. Without the secrets the
  app is now sealed with a proper ad-hoc signature instead of the linker's
  per-binary one, which Gatekeeper reported as "code has no resources but
  signature indicates they must be present".

## v0.4.1 — 2026-12-21

- Large app data rows in the GUI get the button that fits them: **Open …**
  for the owning app (Unity Hub, Telegram, Codex, Cursor, OrbStack, Docker,
  when installed), **Clear media…** for WhatsApp (the existing confirmation),
  and **Trim VM disk** for Colima, which runs `colima ssh -- sudo fstrim -a`
  and reports how much the disk image shrank. Everything else keeps
  **Show in Finder**.

## v0.4.0 — 2026-12-21

Finds space the catalogue can't name in advance. Prompted by a 4 GB-free Mac
where the biggest items were none of the known caches.

- New `logs` category: log files of 256 MB or more in home dotfolders and
  `~/Library/Application Support`, marked "still growing" when written in the
  last 10 minutes. Cleaning empties them in place (`truncate`), never deletes,
  so a running service keeps its file and the space is freed now.
- New `other` category: folders of 100 MB or more in `~/Library/Caches` and
  `~/.cache` that no target names (Apple's `com.apple.*` excluded). A folder
  that contains a target, such as `Library/Caches/Google`, is opened one level
  so its unlisted siblings still show. Emptied in place when cleaned.
- `logs` and `other` are reported by every scan, including a plain `--clean`,
  but cleaned only when asked for (`-c logs,other` / `--all`); the GUI shows
  them unticked.
- New `dev` targets: GitHub CLI cache (`~/.cache/gh`) and Swift Package
  Manager cache (`~/Library/Caches/org.swift.swiftpm`).
- Simulator devices are listed one by one with size, runtime and days unused
  (from `simctl list devices -j`). `--old-simulators [DAYS]` deletes devices
  unused for DAYS (default 30) with `xcrun simctl delete <udid>`; the GUI has
  per-device ticks and "Select N unused 30+ days". Booted devices are locked.
- `--whatsapp-media` and the GUI's **Chat media** section clear WhatsApp's
  `Message/Media` folder behind their own confirmation, refusing while WhatsApp
  runs.
- New opt-in `big` category and GUI **Big files** section: files of 2 GB or
  more in Movies, Downloads and Desktop (bundles such as `.fcpbundle` measured
  whole). Report only, with **Show in Finder**.
- A tiny dependency-free JSON reader for `simctl` output keeps the CLI
  std-only.

Stops caches ballooning between runs. Prompted by `~/.cache/uv` growing from
3 GB to 30 GB in two weeks of agent runs.

- Size limits per target (`uv` at 5 GB) and a low-free-space limit (15 GB).
  Crossings show in the CLI scan ("Over the limit"), as a GUI banner with
  **Review cleanup**, and in the menu bar as `!` plus one clickable
  "… — Review cleanup…" line per warning.
- Cleaning `uv` runs `uv cache prune --cache-dir ~/.cache/uv` when uv is
  installed, keeping what environments use, and reports what it kept. Without
  uv the folder is deleted as before.
- `sweepmac check [--notify]` and an opt-in weekly LaunchAgent
  (`sweepmac schedule on|off|status`, `dev.sweepmac.check`). It scans and
  notifies, and never deletes.
- `poetry` now cleans only `cache/` and `artifacts/` in
  `~/Library/Caches/pypoetry`. Virtualenvs moved to a new `poetry-venvs`
  target in a new `envs` category: opt-in, never preselected, not part of
  `--all`, with the note "each project needs `poetry install` afterwards".
- Codex chat history (`~/.codex/sessions`) and thread workspaces
  (`~/.codex/visualizations`, the files each Codex thread created) are listed
  under large app data, report only.
- Targets can name `parts` (subfolders to clean) and a `note`.

GUI usability pass:

- Low space and oversized caches show inside the storage summary, in amber,
  with "N GB free after cleaning" beside the free figure. No separate banner
  or second review button.
- One grouped cache list replaces "Recommended cleanup" plus groups, so no
  cache appears twice. Rows under 50 MB fold into "N small items".
- New **Also on this Mac** section: Docker and simulator totals, and the
  large app data the CLI already reported (VM disks, chat apps, Codex), each
  with how to clear it and **Show in Finder**.
- Explanatory text is larger and higher contrast.

## v0.3.3 — 2026-10-15

- New `dev` targets: uv cache (`~/.cache/uv`), npx cache (`~/.npm/_npx`),
  pnpm package store (`~/Library/pnpm/store`) and Puppeteer browsers
  (`~/.cache/puppeteer`). The existing `pnpm` entry only covered pnpm's
  metadata cache, not its store.
- New opt-in `app` target for the ChatGPT Codex runtime, and a new opt-in
  `models` category for Hugging Face downloaded models.
- The scan now reports large app data it never deletes (Telegram, WhatsApp,
  Unity editors, the Claude VM image, simulator runtimes, Colima/OrbStack/
  Docker Desktop VMs, Cursor state), each with how to clear it in the app.
- Fixed `dir_size` counting a hard-linked file once per link; it now counts
  it once, like `du` (Telegram's media reported at twice its real size).

## v0.3.2 — 2026-09-18

- Renamed the app bundle identifier from `ai.sekondbrain.sweepmac` to
  `dev.sweepmac.sweepmac`. sweepmac is a public, personal project — it
  shouldn't carry an org identifier that has nothing to do with it. Not
  user-visible (no persisted preferences use it) and needs no migration; the
  cask's `zap` also trashes any leftover file under the old id.

## v0.3.1 — 2026-09-18

- Fixed `docker_prune_kinds()` running "Unused images" before "Stopped
  containers" — a stopped container still references its image, so
  `docker image prune -af` reclaimed nothing while the panel advertised what
  `docker system df` called reclaimable. Containers now prune first.
  - A prune that ends with `Total reclaimed space: 0B` now logs why instead
    of reporting silent success.
- Git worktrees section gained a one-click "Select all N build dirs" /
  "Select no build dirs" toggle in the section header, for repos with many
  stale worktrees. Build dirs only — removing a worktree stays individual
  opt-in and is never part of a bulk selection.
- `packaging/make-app.sh` now stamps `CFBundleVersion` /
  `CFBundleShortVersionString` from `Cargo.toml` instead of the hardcoded
  value in `packaging/Info.plist`, so the bundled app's reported version
  can't drift from the crate version again.
- Added a Homebrew **cask** (`Casks/sweepmac.rb`): `brew install --cask
  sweepmac` installs the packaged `sweepmac.app` into `/Applications` (the
  release DMG) and links the bundled CLI/GUI onto `PATH`, alongside the
  existing formula which builds binaries only, from source.

## v0.3.0 — 2026-09-09

- New opt-in `git` category: finds git worktrees under a root (agents park
  them under `.claude/worktrees/` and `~/.claude-worktrees/`, each carrying a
  full build directory) and reports per-worktree branch, HEAD, size, and a
  build-vs-source breakdown for `target/`, `node_modules/`, `.next/`,
  `build/`, `dist/`, `__pycache__/`, `.venv/`.
  - A worktree is classified SAFE to remove only when it has no uncommitted
    or untracked changes outside a build directory AND its tip's *tree*
    (not commit SHA) is already reachable from the repo's default branch —
    so rebased/cherry-picked branches are recognized correctly.
  - Discovery is strictly read-only: plumbing only, `GIT_OPTIONAL_LOCKS=0`,
    never `git status`, so it can't leave a stale `.git/index.lock` behind.
  - Removing a SAFE worktree tags its tip as `archive/<branch>` first, then
    deletes the directory, prunes the admin entry, and deletes the branch —
    never bulk, one at a time, via `--remove-worktree <path>` (CLI) or
    **Remove worktree…** (GUI).
  - Regenerable build dirs are selectable cleanup wherever they sit,
    including inside the primary worktree and inside worktrees that must be
    kept.
  - This is a departure from the previous "git repos are never scanned"
    promise — `git` is opt-in (`-c git` / `--all`), not in
    `DEFAULT_CLEAN_CATEGORIES`, and off by default everywhere.
  - Wired into all three front-ends: CLI (`-c git`, `--remove-worktree`),
    GUI (a new "Git worktrees & build caches" section), and the menu bar
    (**Scan git worktrees…**, reported separately from the headline total).

## v0.2.0 — 2026-08-26

- Added 11 popular app caches: Chrome, Firefox, Edge, Arc, Slack, Discord,
  VS Code, Zoom, Notion, Figma, Telegram (31 cache locations total).
- CLI now hides empty and not-installed rows, collapsing them into a single
  "(N more empty or not installed)" line.
- Fixed row overlap and an unreadable checkbox state in the GUI.
- Fixed clippy/rustc 1.98 lints across the binaries.
- Release workflow now has `contents: write` so the DMG attaches to the release.

## v0.1.0 — 2026-08-20

Initial release.

- CLI (`sweepmac`): scan-by-default cache cleaner for regenerable macOS caches
  (`system`, `macos`, `dev`, `xcode` by default; `app` opt-in), plus `--docker`,
  `--simulators`, and a `fix-pty` subcommand.
- GUI (`sweepmac-gui`): category checkboxes, Docker images/volumes panel with
  multi-select delete, node_modules finder with bulk delete.
- Menu bar (`sweepmac-tray`): 🧹 status-bar dropdown with one-click actions.
- Homebrew tap (repo doubles as tap: `Formula/sweepmac.rb`) and a
  drag-to-install DMG built by `packaging/make-app.sh` (unsigned — see README).
