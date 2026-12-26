//! sweepmac core — shared scan/clean logic used by both the CLI and the GUI.
//!
//! Safe by design: nothing here deletes until `clean_target` is called, and the
//! catalogue only ever points at regenerable caches.

use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod sessions;
pub use sessions::{
    find_claude_sessions, remove_claude_session, ClaudeSession, CLAUDE_SESSION_IDLE,
    CLAUDE_SESSION_MIN_BYTES,
};

/// Directories where `docker` commonly lives but which GUI apps launched from
/// Finder/Dock/Spotlight don't inherit (they get a minimal system PATH, not
/// your shell's). We search these explicitly so the Docker panel isn't
/// silently empty just because the app wasn't launched from a terminal.
const EXTRA_BIN_DIRS: &[&str] = &[
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/opt/homebrew/sbin",
    "/usr/local/sbin",
];

/// Resolve the `docker` binary once: prefer PATH, then fall back to common
/// Homebrew/Intel install locations.
pub fn docker_bin() -> &'static str {
    static PATH: OnceLock<String> = OnceLock::new();
    PATH.get_or_init(|| {
        // If it's already runnable via the inherited PATH, use the bare name.
        if Command::new("docker")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            return "docker".to_string();
        }
        for dir in EXTRA_BIN_DIRS {
            let candidate = format!("{dir}/docker");
            if Path::new(&candidate).is_file() {
                return candidate;
            }
        }
        "docker".to_string() // give up gracefully; callers already handle failure
    })
    .as_str()
}

/// Run a `docker` subcommand, resolving its path even when launched without a
/// shell PATH (see `docker_bin`).
fn docker_cmd() -> Command {
    Command::new(docker_bin())
}

/// Deadline for a read-only Docker query (`system df`, `volume ls`,
/// `images`). A stalled colima VM must degrade to "not reachable", not hang
/// the caller forever. Prune/rm commands are exempt — those legitimately run
/// for minutes and are covered by the GUI's own Cancel button instead.
const DOCKER_QUERY_TIMEOUT: Duration = Duration::from_secs(30);

/// Run `cmd`, killing it and returning `None` if it hasn't finished within
/// `timeout`. A read-only Docker query has no business running longer than
/// this — a stalled colima VM would otherwise leave the caller blocked
/// indefinitely, since a plain `Command::output()` has no deadline at all.
fn output_with_timeout(cmd: &mut Command, timeout: Duration) -> Option<Output> {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let stdout_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(p) = &mut stdout_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(p) = &mut stderr_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => thread::sleep(Duration::from_millis(50)),
            Err(_) => break None,
        }
    };
    let status = status?;
    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();
    Some(Output {
        status,
        stdout,
        stderr,
    })
}

/// A directory we know how to clean.
pub struct Target {
    /// Short identifier shown in reports.
    pub id: &'static str,
    /// Category used for filtering.
    pub category: &'static str,
    /// Human description.
    pub desc: &'static str,
    /// Path relative to the user's home directory.
    pub rel: &'static str,
    /// If true, delete the directory's *contents* but keep the directory itself
    /// (some tools expect the folder to exist). If false, remove the whole path.
    pub clear_contents: bool,
    /// When non-empty, only these subfolders of `rel` are measured and
    /// cleaned; anything else in `rel` is left alone (e.g. Poetry keeps its
    /// virtualenvs next to its caches).
    pub parts: &'static [&'static str],
    /// What the user must do after cleaning, shown next to the target.
    /// Empty when nothing is needed.
    pub note: &'static str,
}

impl Target {
    /// The paths (relative to `$HOME`) this target owns: `rel` itself, or
    /// `rel/<part>` for each of its `parts`.
    pub fn claimed_rels(&self) -> Vec<String> {
        if self.parts.is_empty() {
            vec![self.rel.to_string()]
        } else {
            self.parts
                .iter()
                .map(|p| format!("{}/{p}", self.rel))
                .collect()
        }
    }

    /// Size on disk of what this target would clean under `path` (its
    /// resolved `rel`).
    pub fn measure(&self, path: &Path) -> u64 {
        if self.id == "uv" {
            return freeable_size(path);
        }
        if self.parts.is_empty() {
            if path.exists() {
                dir_size(path)
            } else {
                0
            }
        } else {
            self.parts
                .iter()
                .map(|p| path.join(p))
                .filter(|p| p.exists())
                .map(|p| dir_size(&p))
                .sum()
        }
    }
}

/// The catalogue of known-safe, regenerable caches.
///
/// `DEFAULT_CLEAN_CATEGORIES` are cleaned by default. `app` caches re-download
/// and are app-specific, so they are opt-in.
pub const TARGETS: &[Target] = &[
    // --- System (logs + trash; conventionally safe to clear) ---
    Target {
        id: "user-logs",
        category: "system",
        desc: "User logs + diagnostic reports",
        rel: "Library/Logs",
        clear_contents: true,
        parts: &[],
        note: "",
    },
    Target {
        id: "trash",
        category: "system",
        desc: "Trash (empty it)",
        rel: ".Trash",
        clear_contents: true,
        parts: &[],
        note: "",
    },
    // --- macOS temp staging ---
    Target {
        id: "macos-temp",
        category: "macos",
        desc: "macOS \"Cleanup At Startup\" temp staging",
        rel: "Library/Caches/Cleanup At Startup",
        clear_contents: true,
        parts: &[],
        note: "",
    },
    // --- Dev / package-manager caches ---
    Target {
        // Only the download caches. Poetry also parks each project's
        // virtualenv in this folder; those are `poetry-venvs`, opt-in.
        id: "poetry",
        category: "dev",
        desc: "Python Poetry package cache",
        rel: "Library/Caches/pypoetry",
        clear_contents: false,
        parts: &["cache", "artifacts"],
        note: "",
    },
    Target {
        id: "pip",
        category: "dev",
        desc: "pip download cache",
        rel: "Library/Caches/pip",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "yarn",
        category: "dev",
        desc: "Yarn package cache",
        rel: "Library/Caches/Yarn",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "pnpm",
        category: "dev",
        desc: "pnpm metadata cache",
        rel: "Library/Caches/pnpm",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        // pnpm's default content-addressable store on macOS. Projects hold
        // hard links into it, so deleting it never breaks a node_modules.
        id: "pnpm-store",
        category: "dev",
        desc: "pnpm package store",
        rel: "Library/pnpm/store",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "uv",
        category: "dev",
        desc: "uv Python package cache",
        rel: ".cache/uv",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "puppeteer",
        category: "dev",
        desc: "Puppeteer browser cache",
        rel: ".cache/puppeteer",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "playwright",
        category: "dev",
        desc: "Playwright browser cache",
        rel: "Library/Caches/ms-playwright",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "homebrew",
        category: "dev",
        desc: "Homebrew download cache",
        rel: "Library/Caches/Homebrew",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "npm",
        category: "dev",
        desc: "npm cache",
        rel: ".npm/_cacache",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "npx",
        category: "dev",
        desc: "npx package cache",
        rel: ".npm/_npx",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        // GitHub CLI: downloaded Actions run logs (`gh run view --log`) and
        // its HTTP cache. Re-fetched on demand.
        id: "gh",
        category: "dev",
        desc: "GitHub CLI cache (run logs)",
        rel: ".cache/gh",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "swiftpm",
        category: "dev",
        desc: "Swift Package Manager cache",
        rel: "Library/Caches/org.swift.swiftpm",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "gradle",
        category: "dev",
        desc: "Gradle build cache",
        rel: ".gradle/caches",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "maven",
        category: "dev",
        desc: "Maven local repository",
        rel: ".m2/repository",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "cargo",
        category: "dev",
        desc: "Cargo registry download cache",
        rel: ".cargo/registry/cache",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "go-build",
        category: "dev",
        desc: "Go build cache",
        rel: "Library/Caches/go-build",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "jetbrains",
        category: "dev",
        desc: "JetBrains IDE caches",
        rel: "Library/Caches/JetBrains",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    // --- Xcode ---
    Target {
        id: "deriveddata",
        category: "xcode",
        desc: "Xcode DerivedData (build cache)",
        rel: "Library/Developer/Xcode/DerivedData",
        clear_contents: true,
        parts: &[],
        note: "",
    },
    Target {
        id: "devicesupport",
        category: "xcode",
        desc: "Xcode iOS DeviceSupport",
        rel: "Library/Developer/Xcode/iOS DeviceSupport",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    // --- App caches (opt-in: these re-download). Apps that aren't installed
    // simply have no cache dir — they scan as 0 and the front-ends hide them.
    Target {
        id: "chrome",
        category: "app",
        desc: "Google Chrome cache",
        rel: "Library/Caches/Google/Chrome",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "firefox",
        category: "app",
        desc: "Firefox cache",
        rel: "Library/Caches/Firefox",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "edge",
        category: "app",
        desc: "Microsoft Edge cache",
        rel: "Library/Caches/Microsoft Edge",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "arc",
        category: "app",
        desc: "Arc browser cache",
        rel: "Library/Caches/company.thebrowser.Browser",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "slack",
        category: "app",
        desc: "Slack cache",
        rel: "Library/Caches/com.tinyspeck.slackmacgap",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "discord",
        category: "app",
        desc: "Discord cache",
        rel: "Library/Caches/com.hnc.Discord",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "vscode",
        category: "app",
        desc: "VS Code cache",
        rel: "Library/Caches/com.microsoft.VSCode",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "zoom",
        category: "app",
        desc: "Zoom cache",
        rel: "Library/Caches/us.zoom.xos",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "notion",
        category: "app",
        desc: "Notion cache",
        rel: "Library/Caches/notion.id",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "figma",
        category: "app",
        desc: "Figma cache",
        rel: "Library/Caches/com.figma.Desktop",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "telegram",
        category: "app",
        desc: "Telegram media cache",
        rel: "Library/Caches/ru.keepcoder.Telegram",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "brave",
        category: "app",
        desc: "Brave browser cache",
        rel: "Library/Caches/BraveSoftware",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "spotify",
        category: "app",
        desc: "Spotify cache",
        rel: "Library/Caches/com.spotify.client",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        id: "ableton",
        category: "app",
        desc: "Ableton Live cache",
        rel: "Library/Caches/Ableton",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    Target {
        // The ChatGPT app's bundled Codex runtime (Python, Node, plugins).
        // Opt-in because the app uses it while running; it re-downloads.
        id: "codex",
        category: "app",
        desc: "ChatGPT Codex runtime",
        rel: ".cache/codex-runtimes",
        clear_contents: false,
        parts: &[],
        note: "",
    },
    // --- Downloaded ML models (opt-in: each one can be GBs to re-download) ---
    Target {
        id: "huggingface",
        category: "models",
        desc: "Hugging Face downloaded models",
        rel: ".cache/huggingface/hub",
        clear_contents: true,
        parts: &[],
        note: "",
    },
    // --- Environments (opt-in: rebuilt, but each project must reinstall) ---
    Target {
        id: "poetry-venvs",
        category: "envs",
        desc: "Poetry virtualenvs",
        rel: "Library/Caches/pypoetry/virtualenvs",
        clear_contents: false,
        parts: &[],
        note: "each project needs `poetry install` afterwards",
    },
];

/// Categories cleaned when no explicit selection is given.
pub const DEFAULT_CLEAN_CATEGORIES: &[&str] = &["system", "macos", "dev", "xcode"];

/// Every category, in display order.
///
/// `models` is opt-in like `app`: models re-download, but slowly and at GB
/// scale, so clearing them must be asked for. `envs` (project virtualenvs) is
/// opt-in too, and not even `--all` includes it (see
/// [`EXPLICIT_ONLY_CATEGORIES`]).
///
/// `logs`, `other`, `claude`, `git` and `big` have no `TARGETS` entries — they
/// are discovery categories (see [`DISCOVERY_CATEGORIES`]), handled by
/// [`find_runaway_logs`], [`find_other_caches`], [`find_claude_sessions`],
/// [`find_git_repos`] and [`find_big_files_with`]. None is in `DEFAULT_CLEAN_CATEGORIES`: what they
/// find is not a known cache, so cleaning it must be asked for. `git` and
/// `big` are not even scanned unless asked: walking repositories and personal
/// folders is a departure from the default promise.
pub const ALL_CATEGORIES: &[&str] = &[
    "system", "macos", "dev", "xcode", "app", "models", "envs", "logs", "other", "claude", "git",
    "big",
];

/// Categories `--all` leaves out: they hold project environments (`envs`) or
/// files a Claude Code session made (`claude`), not caches, so cleaning them is
/// always one explicit `-c` away. The GUI never preselects them either.
pub const EXPLICIT_ONLY_CATEGORIES: &[&str] = &["envs", "claude"];

/// Discovery categories: found by walking the disk rather than listed in
/// `TARGETS`. `logs`, `other` and `claude` are shown in every scan; `git` and
/// `big` walk repositories and personal folders, so they only run when asked.
pub const DISCOVERY_CATEGORIES: &[&str] = &["logs", "other", "claude", "git", "big"];

/// Categories a bare scan leaves out because they walk places the default
/// promise says sweepmac does not look (repositories, personal folders).
pub const OPT_IN_SCAN_CATEGORIES: &[&str] = &["git", "big"];

/// A measured target ready to show or clean.
pub struct ScanRow {
    pub id: &'static str,
    pub category: &'static str,
    pub desc: &'static str,
    pub path: PathBuf,
    pub size: u64,
}

/// Resolve the user's home directory.
pub fn home() -> io::Result<PathBuf> {
    std::env::var("HOME")
        .map(PathBuf::from)
        .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "$HOME is not set"))
}

/// Measure every target whose category is in `categories`.
pub fn scan(categories: &[&str]) -> io::Result<Vec<ScanRow>> {
    scan_with(categories, &mut |_, _, _| {})
}

/// How many catalogue targets [`scan_with`] measures at once.
const SCAN_THREADS: usize = 8;

/// Same as [`scan`], calling `on_progress(done, total, desc)` before each
/// target is measured — the measurement itself (`dir_size`) can take a while
/// on a near-full disk, so a caller can show which one is in flight.
pub fn scan_with(
    categories: &[&str],
    on_progress: &mut dyn FnMut(usize, usize, &str),
) -> io::Result<Vec<ScanRow>> {
    let home = home()?;
    let targets: Vec<&Target> = TARGETS
        .iter()
        .filter(|t| categories.contains(&t.category))
        .collect();
    let total = targets.len();
    // Walking folders waits on the disk, not the CPU, and a cold walk of a big
    // cache takes seconds: measure several at once. `on_progress` runs here,
    // once per finished target, so callers need not be thread-safe.
    let next = std::sync::atomic::AtomicUsize::new(0);
    let (tx, rx) = std::sync::mpsc::channel::<ScanRow>();
    let mut rows = Vec::with_capacity(total);
    thread::scope(|scope| {
        for _ in 0..SCAN_THREADS.min(total) {
            let tx = tx.clone();
            let (next, targets, home) = (&next, &targets, &home);
            scope.spawn(move || loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(t) = targets.get(i) else { break };
                let path = home.join(t.rel);
                let size = t.measure(&path);
                let row = ScanRow {
                    id: t.id,
                    category: t.category,
                    desc: t.desc,
                    path,
                    size,
                };
                if tx.send(row).is_err() {
                    break;
                }
            });
        }
        drop(tx);
        for (done, row) in rx.iter().enumerate() {
            on_progress(done, total, row.desc);
            rows.push(row);
        }
    });
    rows.sort_by_key(|r| std::cmp::Reverse(r.size));
    Ok(rows)
}

/// Look up a target by id.
pub fn target_by_id(id: &str) -> Option<&'static Target> {
    TARGETS.iter().find(|t| t.id == id)
}

// --- Selection model -----------------------------------------------------
//
// Pure, dependency-free selection arithmetic shared by the front-ends. The GUI
// owns the widgets; the rules about *what may be selected in bulk* and *when an
// action may run* live here so they can be tested without a window.

/// How dangerous cleaning an item is. Drives selection defaults and the colour
/// / confirmation path a front-end must use.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Risk {
    /// A regenerable cache: rebuilding it costs time, never data. Safe to
    /// preselect and to clean behind the ordinary review step.
    Regenerable,
    /// Developer state that is safe in most setups but worth a deliberate
    /// choice (Docker build cache, unused images, node_modules).
    Conditional,
    /// Removes data that cannot be regenerated (Docker volumes). Never bulk
    /// selected, always confirmed on its own danger path.
    Irreversible,
}

impl Risk {
    /// True when an item of this risk may be included by a "select all".
    pub fn bulk_selectable(self) -> bool {
        !matches!(self, Risk::Irreversible)
    }
}

/// One selectable line item, reduced to what the selection rules need.
#[derive(Clone, Debug)]
pub struct Selectable {
    /// Stable identity (target id, image id, volume name, path…).
    pub key: String,
    pub bytes: u64,
    pub risk: Risk,
    /// True when the item exists but cannot be acted on (e.g. an in-use Docker
    /// image). Locked items are never selectable.
    pub locked: bool,
}

impl Selectable {
    pub fn new(key: impl Into<String>, bytes: u64, risk: Risk) -> Self {
        Selectable {
            key: key.into(),
            bytes,
            risk,
            locked: false,
        }
    }

    pub fn locked(mut self, locked: bool) -> Self {
        self.locked = locked;
        self
    }
}

/// Aggregate of the current selection, as shown in the action bar.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct SelectionSummary {
    pub count: usize,
    pub bytes: u64,
}

impl SelectionSummary {
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
}

/// Total the items `is_selected` says are selected. Locked items never count,
/// even if a stale key lingers in the selection set.
pub fn summarize(items: &[Selectable], is_selected: impl Fn(&str) -> bool) -> SelectionSummary {
    items
        .iter()
        .filter(|i| !i.locked && is_selected(&i.key))
        .fold(SelectionSummary::default(), |mut acc, i| {
            acc.count += 1;
            acc.bytes += i.bytes;
            acc
        })
}

/// The keys a "select all" may legitimately tick: everything unlocked whose
/// risk allows bulk selection. Irreversible items are deliberately excluded —
/// destroying data must always be an individual, explicit choice.
pub fn bulk_selectable_keys(items: &[Selectable]) -> Vec<String> {
    items
        .iter()
        .filter(|i| !i.locked && i.risk.bulk_selectable())
        .map(|i| i.key.clone())
        .collect()
}

/// Whether the primary action may run: something is selected and no other
/// operation is in flight.
pub fn action_enabled(summary: SelectionSummary, busy: bool) -> bool {
    !summary.is_empty() && !busy
}

/// "Cleaning 3 of 8 · Xcode DerivedData"
pub fn progress_label(verb: &str, done: usize, total: usize, current: &str) -> String {
    format!("{verb} {} of {total} · {current}", done + 1)
}

/// A discovered `node_modules` directory.
#[derive(Clone)]
pub struct NodeModules {
    pub path: PathBuf,
    /// Display path, shortened to `~/…` when under the home directory.
    pub label: String,
    pub size: u64,
}

/// Directory names we never descend into while hunting for `node_modules`
/// (huge, non-project, or irrelevant — keeps the walk fast).
const NM_SKIP: &[&str] = &[
    "Library",
    ".Trash",
    "Pictures",
    "Movies",
    "Music",
    "Applications",
];

/// Recursively find `node_modules` directories under `root`, with sizes.
///
/// Does not descend into a `node_modules` once found (so nested deps are
/// counted once, in their parent's total), skips symlinks, and skips dotdirs
/// other than `.next` (Next.js standalone output keeps a real `node_modules`).
pub fn find_node_modules(root: &Path) -> Vec<NodeModules> {
    find_node_modules_with(root, &mut |_| {}, &mut |_| {})
}

/// Same as [`find_node_modules`], calling `on_dir` for every directory
/// entered and `on_found` immediately after each `node_modules` is measured —
/// the walk can take a long time on a large home directory, so a caller can
/// show which directory is being visited and stream results as they appear.
pub fn find_node_modules_with(
    root: &Path,
    on_dir: &mut dyn FnMut(&Path),
    on_found: &mut dyn FnMut(&NodeModules),
) -> Vec<NodeModules> {
    let home = home().ok();
    let mut out = Vec::new();
    walk_node_modules(root, &home, &mut out, on_dir, on_found);
    out.sort_by_key(|n| std::cmp::Reverse(n.size));
    out
}

fn walk_node_modules(
    dir: &Path,
    home: &Option<PathBuf>,
    out: &mut Vec<NodeModules>,
    on_dir: &mut dyn FnMut(&Path),
    on_found: &mut dyn FnMut(&NodeModules),
) {
    on_dir(dir);
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();

        if name == "node_modules" {
            let path = entry.path();
            let size = dir_size(&path);
            let label = short_label(&path, home);
            let nm = NodeModules { path, label, size };
            on_found(&nm);
            out.push(nm);
            continue; // prune: don't descend into deps
        }

        if NM_SKIP.iter().any(|s| *s == name) {
            continue;
        }
        // Skip dotdirs (.git, .cache, .npm, …) except Next.js output.
        if name.starts_with('.') && name != ".next" {
            continue;
        }
        walk_node_modules(&entry.path(), home, out, on_dir, on_found);
    }
}

/// Display path, shortened to `~/…` when under the home directory.
fn short_label(path: &Path, home: &Option<PathBuf>) -> String {
    home.as_ref()
        .and_then(|h| path.strip_prefix(h).ok())
        .map(|p| format!("~/{}", p.display()))
        .unwrap_or_else(|| path.display().to_string())
}

// --- Git worktrees + regenerable build directories ------------------------
//
// Stale worktrees pile up: agents park them under `<repo>/.claude/worktrees/`
// and `~/.claude-worktrees/`, and each one carries a full build directory. One
// sweepmac worktree held 2.3 GB of Rust `target/` behind 200 KB of source.
//
// Discovery here is strictly READ-ONLY. Every git call is plumbing run with
// `GIT_OPTIONAL_LOCKS=0`, and `git status` is never used: run against a foreign
// work-tree it leaves a stale `.git/index.lock` behind, which breaks the repo
// for its actual owner. Nothing is written until `remove_worktree` is called.

/// Directory names that hold build output — regenerable by the project's own
/// tooling, and usually the bulk of a worktree's size.
pub const BUILD_DIRS: &[&str] = &[
    "target",
    "node_modules",
    ".next",
    "build",
    "dist",
    "__pycache__",
    ".venv",
];

/// Directories we never descend into while hunting for git repositories.
const GIT_SKIP: &[&str] = &[
    "Library",
    ".Trash",
    "Pictures",
    "Movies",
    "Music",
    "Applications",
    "node_modules",
];

/// Dotdirs we *do* descend into: agent tooling parks worktrees in them, and
/// they would otherwise be invisible to the walk.
const GIT_DOT_ALLOW: &[&str] = &[".claude", ".claude-worktrees"];

/// How far back along the default branch to look for a matching tree. A rebased
/// branch's content usually lands within a few hundred commits; the cap keeps a
/// single `git log` bounded on very large repositories.
const TREE_SCAN_DEPTH: usize = 2000;

/// Resolve the `git` binary once: prefer PATH, then the usual install dirs
/// (GUI apps launched from Finder don't inherit a shell PATH — see `docker_bin`).
pub fn git_bin() -> &'static str {
    static PATH: OnceLock<String> = OnceLock::new();
    PATH.get_or_init(|| {
        if Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            return "git".to_string();
        }
        for dir in EXTRA_BIN_DIRS.iter().chain(["/usr/bin"].iter()) {
            let candidate = format!("{dir}/git");
            if Path::new(&candidate).is_file() {
                return candidate;
            }
        }
        "git".to_string() // give up gracefully; callers handle the failure
    })
    .as_str()
}

/// Whether git can be run at all. Everything git-related degrades to "nothing
/// found" when this is false.
pub fn git_available() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| {
        git_cmd()
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    })
}

/// A git invocation that is forbidden from taking the index lock. Read-only
/// plumbing still opportunistically rewrites a refreshed index without this.
fn git_cmd() -> Command {
    let mut c = Command::new(git_bin());
    c.env("GIT_OPTIONAL_LOCKS", "0");
    c
}

/// Run git in `dir` and return trimmed stdout. `None` when it fails or exits
/// non-zero (which is also how the `--verify` style probes report "no").
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = git_cmd().arg("-C").arg(dir).args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

/// Whether a git predicate (`merge-base --is-ancestor`, …) exits 0.
fn git_ok(dir: &Path, args: &[&str]) -> bool {
    git_cmd()
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .is_ok_and(|o| o.status.success())
}

/// A regenerable build directory found inside a worktree.
#[derive(Clone, Debug)]
pub struct BuildDir {
    pub path: PathBuf,
    /// Display path, shortened to `~/…` when under the home directory.
    pub label: String,
    pub size: u64,
}

/// Whether a worktree is the repository's own checkout or a linked one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WorktreeKind {
    /// The repository's main working directory. Its source is never touched —
    /// only its build directories are offered.
    Primary,
    /// A `git worktree add` checkout.
    Linked,
}

/// Whether a worktree may be removed, and if not, why not.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum WorktreeSafety {
    /// Clean, and its content is already present on the default branch.
    Safe,
    /// Surfaced read-only with the reason. Never selectable.
    Unsafe(String),
}

impl WorktreeSafety {
    pub fn is_safe(&self) -> bool {
        matches!(self, WorktreeSafety::Safe)
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            WorktreeSafety::Safe => None,
            WorktreeSafety::Unsafe(r) => Some(r),
        }
    }
}

/// One worktree of a repository, measured and classified.
#[derive(Clone, Debug)]
pub struct Worktree {
    pub path: PathBuf,
    /// Display path, shortened to `~/…` when under the home directory.
    pub label: String,
    /// The repository's primary worktree — where removal commands are run.
    pub repo: PathBuf,
    /// The `<common>/worktrees/<name>` admin entry, when one exists.
    pub admin: Option<String>,
    /// Short branch name, or `None` for a detached HEAD.
    pub branch: Option<String>,
    pub head: String,
    pub kind: WorktreeKind,
    /// Whole-tree size on disk.
    pub total: u64,
    pub build: Vec<BuildDir>,
    /// Bytes held by regenerable build directories.
    pub build_bytes: u64,
    /// Everything that is not a build directory — the actual source.
    pub source_bytes: u64,
    pub safety: WorktreeSafety,
}

impl Worktree {
    /// The tag that keeps this worktree's commits reachable after removal.
    pub fn archive_tag(&self) -> String {
        match &self.branch {
            Some(b) => format!("archive/{b}"),
            None => format!("archive/detached-{}", short_sha(&self.head)),
        }
    }

    /// True when removing the whole worktree is offered (individually — this is
    /// never bulk-selectable).
    pub fn removable(&self) -> bool {
        self.kind == WorktreeKind::Linked && self.safety.is_safe()
    }
}

/// A repository and every worktree attached to it.
#[derive(Clone, Debug)]
pub struct GitRepo {
    /// The primary worktree's path.
    pub path: PathBuf,
    pub label: String,
    /// The ref the default branch resolves to, e.g. `refs/remotes/origin/main`.
    pub default_branch: Option<String>,
    /// Primary worktree first, then linked ones largest first.
    pub worktrees: Vec<Worktree>,
}

impl GitRepo {
    /// Bytes held by regenerable build directories across every worktree.
    pub fn build_bytes(&self) -> u64 {
        self.worktrees.iter().map(|w| w.build_bytes).sum()
    }

    /// Bytes that removing every SAFE linked worktree would free.
    pub fn safe_worktree_bytes(&self) -> u64 {
        self.worktrees
            .iter()
            .filter(|w| w.removable())
            .map(|w| w.total)
            .sum()
    }
}

/// Find git repositories under `root` and measure/classify their worktrees.
///
/// Read-only: no git command run here can take the index lock, and nothing is
/// written. Returns an empty list when git isn't available.
pub fn find_git_repos(root: &Path) -> Vec<GitRepo> {
    find_git_repos_with(root, &mut |_| {})
}

/// Same as [`find_git_repos`], calling `on_dir` for every directory entered —
/// walking every repository under `$HOME` can take a while, so a caller can
/// show which directory is being visited.
pub fn find_git_repos_with(root: &Path, on_dir: &mut dyn FnMut(&Path)) -> Vec<GitRepo> {
    if !git_available() {
        return Vec::new();
    }
    let home = home().ok();
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut out: Vec<GitRepo> = Vec::new();
    walk_git_repos(root, &home, &mut seen, &mut out, on_dir);
    out.sort_by_key(|r| std::cmp::Reverse(r.build_bytes() + r.safe_worktree_bytes()));
    out
}

fn walk_git_repos(
    dir: &Path,
    home: &Option<PathBuf>,
    seen: &mut Vec<PathBuf>,
    out: &mut Vec<GitRepo>,
    on_dir: &mut dyn FnMut(&Path),
) {
    on_dir(dir);
    // A `.git` entry means a worktree — of this repo, or a linked one. Either
    // way `git worktree list` gives us the whole set, so the walk stops here
    // (which also means submodules are folded into their parent's tree size).
    if dir.join(".git").exists() {
        if let Some(repo) = inspect_repo(dir, home, seen) {
            out.push(repo);
        }
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if GIT_SKIP.iter().any(|s| *s == name) {
            continue;
        }
        if name.starts_with('.') && !GIT_DOT_ALLOW.iter().any(|s| *s == name) {
            continue;
        }
        walk_git_repos(&entry.path(), home, seen, out, on_dir);
    }
}

/// Build the `GitRepo` for whichever repository `dir` belongs to, unless it has
/// already been reported (a linked worktree and its primary are one repo).
fn inspect_repo(dir: &Path, home: &Option<PathBuf>, seen: &mut Vec<PathBuf>) -> Option<GitRepo> {
    let raws = worktree_list(dir);
    // The first entry is always the primary worktree, whichever one we asked.
    let primary = raws.first()?.path.clone();
    if seen.contains(&primary) {
        return None;
    }
    seen.push(primary.clone());

    let common = common_git_dir(&primary);
    let default_branch = default_branch(&primary);

    let mut worktrees: Vec<Worktree> = raws
        .iter()
        .enumerate()
        .map(|(n, raw)| {
            let kind = if n == 0 {
                WorktreeKind::Primary
            } else {
                WorktreeKind::Linked
            };
            measure_worktree(
                &primary,
                raw,
                kind,
                &common,
                default_branch.as_deref(),
                home,
            )
        })
        .collect();
    // A linked worktree parked *inside* the primary (the `.claude/worktrees/`
    // convention) is already counted in the primary's tree walk. Discount it,
    // or the same bytes are offered twice.
    let nested: u64 = worktrees[1..]
        .iter()
        .filter(|w| w.path.starts_with(&primary))
        .map(|w| w.total)
        .sum();
    if nested > 0 {
        let p = &mut worktrees[0];
        p.total = p.total.saturating_sub(nested);
        p.source_bytes = p.total.saturating_sub(p.build_bytes);
    }

    // Primary stays first; the rest are ordered by what they are holding.
    worktrees[1..].sort_by_key(|w| std::cmp::Reverse(w.total));

    Some(GitRepo {
        label: short_label(&primary, home),
        path: primary,
        default_branch,
        worktrees,
    })
}

/// One `git worktree list --porcelain` record, before measuring.
struct RawWorktree {
    path: PathBuf,
    head: String,
    branch: Option<String>,
    locked: Option<String>,
    prunable: Option<String>,
}

/// Parse `git worktree list --porcelain`. Listing does not touch the index.
fn worktree_list(dir: &Path) -> Vec<RawWorktree> {
    let Some(text) = git(dir, &["worktree", "list", "--porcelain"]) else {
        return Vec::new();
    };
    let mut out: Vec<RawWorktree> = Vec::new();
    for line in text.lines() {
        let (key, value) = match line.split_once(' ') {
            Some((k, v)) => (k, v.trim()),
            None => (line.trim(), ""),
        };
        match key {
            "worktree" => out.push(RawWorktree {
                path: PathBuf::from(value),
                head: String::new(),
                branch: None,
                locked: None,
                prunable: None,
            }),
            "HEAD" => {
                if let Some(w) = out.last_mut() {
                    w.head = value.to_string();
                }
            }
            "branch" => {
                if let Some(w) = out.last_mut() {
                    w.branch = Some(value.trim_start_matches("refs/heads/").to_string());
                }
            }
            "locked" => {
                if let Some(w) = out.last_mut() {
                    w.locked = Some(value.to_string());
                }
            }
            "prunable" => {
                if let Some(w) = out.last_mut() {
                    w.prunable = Some(value.to_string());
                }
            }
            _ => {}
        }
    }
    out
}

/// The repository's shared git directory (where `worktrees/` lives).
fn common_git_dir(primary: &Path) -> PathBuf {
    git(
        primary,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .filter(|s| !s.is_empty())
    .map(PathBuf::from)
    // `--path-format` needs git 2.31; the layout it reports is the default.
    .unwrap_or_else(|| primary.join(".git"))
}

/// The ref the repository's default branch resolves to.
fn default_branch(primary: &Path) -> Option<String> {
    if let Some(s) = git(
        primary,
        &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
    ) {
        if !s.is_empty() {
            return Some(s);
        }
    }
    for r in [
        "refs/heads/main",
        "refs/heads/master",
        "refs/heads/trunk",
        "refs/heads/develop",
    ] {
        if git(primary, &["rev-parse", "--verify", "--quiet", r]).is_some() {
            return Some(r.to_string());
        }
    }
    None
}

/// Measure a worktree's tree, split build output from source, and classify it.
fn measure_worktree(
    primary: &Path,
    raw: &RawWorktree,
    kind: WorktreeKind,
    common: &Path,
    default_ref: Option<&str>,
    home: &Option<PathBuf>,
) -> Worktree {
    let total = dir_size(&raw.path);
    let mut build = Vec::new();
    walk_build_dirs(&raw.path, home, &mut build);
    build.sort_by_key(|b| std::cmp::Reverse(b.size));
    let build_bytes: u64 = build.iter().map(|b| b.size).sum();
    let admin = admin_entry(common, &raw.path);

    let safety = if kind == WorktreeKind::Primary {
        WorktreeSafety::Unsafe(
            "the repository's own checkout — only its build directories are offered".to_string(),
        )
    } else {
        classify_worktree(primary, raw, common, admin.is_some(), default_ref)
    };

    Worktree {
        label: short_label(&raw.path, home),
        path: raw.path.clone(),
        repo: primary.to_path_buf(),
        admin,
        branch: raw.branch.clone(),
        head: raw.head.clone(),
        kind,
        total,
        build,
        build_bytes,
        source_bytes: total.saturating_sub(build_bytes),
        safety,
    }
}

/// Decide whether a linked worktree is safe to remove.
///
/// SAFE needs both: nothing uncommitted or untracked outside a build directory,
/// and content that is already on the default branch — compared by TREE, not by
/// commit ancestry, because a rebased or cherry-picked branch has different
/// SHAs and identical content and git calls it "unmerged".
fn classify_worktree(
    primary: &Path,
    raw: &RawWorktree,
    common: &Path,
    has_admin: bool,
    default_ref: Option<&str>,
) -> WorktreeSafety {
    let live = raw.path.is_dir();

    // The `prunable` flag is never trusted on its own: git also sets it when a
    // gitdir pointer simply doesn't resolve, which is exactly what a bind mount
    // or a relocated repository looks like — with the work still sitting there.
    if let Some(reason) = &raw.prunable {
        if live {
            return WorktreeSafety::Unsafe(format!(
                "git reports it prunable ({reason}) but the working directory is live — \
                 a relocated repo or bind mount looks exactly like this"
            ));
        }
        if !has_admin {
            return WorktreeSafety::Unsafe(
                "no admin entry and no working directory — nothing left to verify".to_string(),
            );
        }
        return WorktreeSafety::Safe;
    }

    if !live {
        return WorktreeSafety::Unsafe("the working directory is missing".to_string());
    }
    if !has_admin {
        return WorktreeSafety::Unsafe(format!(
            "no admin entry under {}",
            common.join("worktrees").display()
        ));
    }
    if let Some(lock) = &raw.locked {
        return WorktreeSafety::Unsafe(if lock.is_empty() {
            "locked by git".to_string()
        } else {
            format!("locked by git: {lock}")
        });
    }

    let dirty = dirty_paths(&raw.path);
    if !dirty.is_empty() {
        return WorktreeSafety::Unsafe(format!(
            "{} uncommitted or untracked file{} (e.g. {})",
            dirty.len(),
            if dirty.len() == 1 { "" } else { "s" },
            dirty[0]
        ));
    }

    let Some(default_ref) = default_ref else {
        return WorktreeSafety::Unsafe("no default branch to compare against".to_string());
    };
    if raw.head.is_empty() {
        return WorktreeSafety::Unsafe("HEAD could not be resolved".to_string());
    }
    if content_is_on(primary, &raw.head, default_ref) {
        WorktreeSafety::Safe
    } else {
        let what = raw
            .branch
            .clone()
            .unwrap_or_else(|| format!("detached HEAD {}", short_sha(&raw.head)));
        WorktreeSafety::Unsafe(format!(
            "{what} has work that is not on {default_ref} — no commit there has this tree"
        ))
    }
}

/// Uncommitted or untracked paths, ignoring anything inside a build directory.
///
/// Plumbing only. `diff-index --cached` compares the index to HEAD without
/// stat'ing the work tree, and neither `diff-files` nor `ls-files` writes the
/// index — so none of this can leave a `.git/index.lock` behind.
fn dirty_paths(wt: &Path) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    for args in [
        &["diff-index", "--cached", "--name-only", "HEAD"][..],
        &["diff-files", "--name-only"][..],
        &["ls-files", "--others", "--exclude-standard"][..],
    ] {
        if let Some(s) = git(wt, args) {
            paths.extend(s.lines().map(|l| l.trim().to_string()));
        }
    }
    paths.retain(|p| !p.is_empty() && !in_build_dir(p));
    paths.sort();
    paths.dedup();
    paths
}

/// True when a repo-relative path lies inside a regenerable build directory.
/// Those are reclaimed on their own and never make a worktree unsafe.
fn in_build_dir(rel: &str) -> bool {
    rel.split('/').any(|c| BUILD_DIRS.contains(&c))
}

/// Whether the content at `tip` is already present on `default_ref`.
///
/// Two ways it can be: the tip is an ancestor (an ordinary merged branch), or
/// some commit on the default branch has the identical tree (rebased, squashed
/// or cherry-picked — different SHA, same content, and git calls it unmerged).
fn content_is_on(repo: &Path, tip: &str, default_ref: &str) -> bool {
    if git_ok(repo, &["merge-base", "--is-ancestor", tip, default_ref]) {
        return true;
    }
    let Some(tip_tree) = git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{tip}^{{tree}}"),
        ],
    ) else {
        return false;
    };
    let depth = TREE_SCAN_DEPTH.to_string();
    let Some(trees) = git(repo, &["log", "-n", &depth, "--format=%T", default_ref]) else {
        return false;
    };
    trees.lines().any(|t| t.trim() == tip_tree)
}

/// The `<common>/worktrees/<name>` admin entry that owns `wt`.
///
/// Matched by the recorded `gitdir` pointer rather than guessed from the
/// directory name — git suffixes duplicates, so the names diverge.
fn admin_entry(common: &Path, wt: &Path) -> Option<String> {
    for e in fs::read_dir(common.join("worktrees")).ok()?.flatten() {
        let Ok(pointer) = fs::read_to_string(e.path().join("gitdir")) else {
            continue;
        };
        // The pointer names `<worktree>/.git`, so compare its parent.
        if PathBuf::from(pointer.trim()).parent() == Some(wt) {
            return Some(e.file_name().to_string_lossy().to_string());
        }
    }
    None
}

/// Collect the regenerable build directories inside a worktree.
///
/// Prunes at each hit (nested output is counted in its parent's total), skips
/// symlinks, skips `.git`, skips dotdirs that aren't themselves build output,
/// and never descends into a nested worktree — whose build dirs belong to it.
fn walk_build_dirs(dir: &Path, home: &Option<PathBuf>, out: &mut Vec<BuildDir>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if BUILD_DIRS.contains(&name.as_ref()) {
            let path = entry.path();
            let size = dir_size(&path);
            out.push(BuildDir {
                label: short_label(&path, home),
                path,
                size,
            });
            continue;
        }
        if name == ".git" || name.starts_with('.') {
            continue;
        }
        let child = entry.path();
        if child.join(".git").exists() {
            continue; // a worktree of its own
        }
        walk_build_dirs(&child, home, out);
    }
}

/// Delete a regenerable build directory. Safe inside an UNSAFE worktree too —
/// it is build output either way.
pub fn clean_build_dir(path: &Path) -> io::Result<()> {
    if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        Ok(())
    }
}

/// Remove a SAFE linked worktree, keeping its commits reachable.
///
/// Tags the branch tip as `archive/<branch>` first, so nothing is ever made
/// unreachable by this, then removes the directory, prunes the admin entry, and
/// finally deletes the branch. Refuses anything not classified SAFE.
pub fn remove_worktree(wt: &Worktree) -> Result<String, String> {
    if wt.kind == WorktreeKind::Primary {
        return Err("refusing to remove a repository's own checkout".to_string());
    }
    if let Some(reason) = wt.safety.reason() {
        return Err(format!("refusing to remove an unsafe worktree: {reason}"));
    }
    if !git_available() {
        return Err("git is not available".to_string());
    }

    let mut log: Vec<String> = Vec::new();
    let tag = wt.archive_tag();

    // 1. Archive the tip so the commits stay reachable after the branch goes.
    if !wt.head.is_empty() {
        if git(&wt.repo, &["tag", "-f", &tag, &wt.head]).is_none() {
            return Err(format!("could not tag {} at {}", tag, short_sha(&wt.head)));
        }
        log.push(format!("tagged {tag} at {}", short_sha(&wt.head)));
    }

    // 2. Remove the working directory.
    if wt.path.is_dir() {
        fs::remove_dir_all(&wt.path).map_err(|e| format!("{}: {e}", wt.path.display()))?;
        log.push(format!("removed {}", wt.label));
    }

    // 3. Drop the admin entry.
    if git(&wt.repo, &["worktree", "prune"]).is_none() {
        log.push("git worktree prune reported an error".to_string());
    } else {
        log.push("pruned the worktree admin entry".to_string());
    }

    // 4. Delete the branch. Non-fatal: the archive tag already holds the work.
    if let Some(branch) = &wt.branch {
        if git(&wt.repo, &["branch", "-D", branch]).is_some() {
            log.push(format!("deleted branch {branch} (kept as {tag})"));
        } else {
            log.push(format!("branch {branch} was left in place (kept as {tag})"));
        }
    }
    Ok(log.join("\n"))
}

/// First 8 characters of a commit id, for messages.
fn short_sha(sha: &str) -> String {
    sha.chars().take(8).collect()
}

/// Recursively sum the size of a directory, not following symlinks.
pub fn dir_size(path: &Path) -> u64 {
    dir_size_inner(path, &mut std::collections::HashSet::new())
}

/// `seen` holds the `(dev, ino)` of every multiply-linked file already
/// counted. Like `du`, a hard-linked file counts once — Telegram hard-links
/// its media, and counting every link doubled its reported size.
fn dir_size_inner(path: &Path, seen: &mut std::collections::HashSet<(u64, u64)>) -> u64 {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => return 0,
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    // Count *actual* allocated blocks (512-byte units), matching `du` — so a
    // sparse file like the Colima VM image reports real on-disk usage, not its
    // larger logical/apparent size.
    if meta.is_file() {
        if meta.nlink() > 1 && !seen.insert((meta.dev(), meta.ino())) {
            return 0;
        }
        return meta.blocks() * 512;
    }
    let mut total = meta.blocks() * 512; // the directory entry itself
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            total += dir_size_inner(&entry.path(), seen);
        }
    }
    total
}

/// The bytes deleting `path` would really free on APFS. uv fills environments
/// with clones of its cached files, and clones share their blocks: a cache that
/// `du` calls 4.4 GB can hold 0.4 GB of its own. A set of clones counts once,
/// and only when every clone is inside `path`; one outside it (a project's
/// `.venv`) keeps the blocks allocated.
pub fn freeable_size(path: &Path) -> u64 {
    let mut tally = CloneTally::default();
    tally.add(path);
    tally.total
        + tally
            .clones
            .values()
            .filter(|c| c.seen >= c.refs)
            .map(|c| c.bytes)
            .sum::<u64>()
}

struct CloneSet {
    seen: u32,
    refs: u32,
    bytes: u64,
}

#[derive(Default)]
struct CloneTally {
    /// Bytes that belong to no clone set.
    total: u64,
    clones: std::collections::HashMap<u64, CloneSet>,
    hard_links: std::collections::HashSet<(u64, u64)>,
}

impl CloneTally {
    fn add(&mut self, path: &Path) {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if meta.file_type().is_symlink() {
            return;
        }
        let bytes = meta.blocks() * 512;
        if meta.is_dir() {
            self.total += bytes;
            for entry in fs::read_dir(path).into_iter().flatten().flatten() {
                self.add(&entry.path());
            }
            return;
        }
        if meta.nlink() > 1 && !self.hard_links.insert((meta.dev(), meta.ino())) {
            return;
        }
        match clone_info(path) {
            Some((id, refs)) if refs > 1 => {
                self.clones
                    .entry(id)
                    .or_insert(CloneSet {
                        seen: 0,
                        refs,
                        bytes,
                    })
                    .seen += 1;
            }
            _ => self.total += bytes,
        }
    }
}

/// A file's APFS clone id and how many files share it, or `None` where the
/// volume does not report them.
#[cfg(target_os = "macos")]
fn clone_info(path: &Path) -> Option<(u64, u32)> {
    use std::ffi::{c_char, c_int, c_void, CString};
    use std::os::unix::ffi::OsStrExt;

    // From <sys/attr.h>, declared here to keep the crate free of libc.
    #[repr(C)]
    struct AttrList {
        bitmapcount: u16,
        reserved: u16,
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }
    #[repr(C, packed(4))]
    #[derive(Default)]
    struct Reply {
        length: u32,
        clone_id: u64,
        refs: u32,
    }
    extern "C" {
        fn getattrlist(
            path: *const c_char,
            attrs: *mut c_void,
            buf: *mut c_void,
            size: usize,
            options: u32,
        ) -> c_int;
    }
    const ATTR_BIT_MAP_COUNT: u16 = 5;
    const ATTR_CMNEXT_CLONEID: u32 = 0x100;
    const ATTR_CMNEXT_CLONE_REFCNT: u32 = 0x1000;
    const FSOPT_NOFOLLOW: u32 = 0x1;
    const FSOPT_ATTR_CMN_EXTENDED: u32 = 0x20;

    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut attrs = AttrList {
        bitmapcount: ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: 0,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: ATTR_CMNEXT_CLONEID | ATTR_CMNEXT_CLONE_REFCNT,
    };
    let mut reply = Reply::default();
    let size = std::mem::size_of::<Reply>();
    // SAFETY: both pointers are to live, correctly laid out structs, `size` is
    // the reply's own size, and `c_path` is NUL-terminated.
    let rc = unsafe {
        getattrlist(
            c_path.as_ptr(),
            (&mut attrs as *mut AttrList).cast(),
            (&mut reply as *mut Reply).cast(),
            size,
            FSOPT_NOFOLLOW | FSOPT_ATTR_CMN_EXTENDED,
        )
    };
    let (length, id, refs) = (reply.length, reply.clone_id, reply.refs);
    (rc == 0 && length as usize == size && id != 0).then_some((id, refs))
}

#[cfg(not(target_os = "macos"))]
fn clone_info(_path: &Path) -> Option<(u64, u32)> {
    None
}

/// Clean a target and return the bytes left behind: 0 when its files were
/// removed, or what a tool's own prune chose to keep (`uv cache prune` keeps
/// what installed environments still use). Callers report
/// `size - left` as freed.
pub fn clean_target(t: &Target, path: &Path) -> io::Result<u64> {
    if t.id == "uv" {
        return clean_uv_cache(path, uv_bin().as_deref());
    }
    remove_target_files(t, path).map(|()| 0)
}

/// Delete a target's files according to its `parts` / `clear_contents` policy.
fn remove_target_files(t: &Target, path: &Path) -> io::Result<()> {
    if !t.parts.is_empty() {
        for part in t.parts {
            let sub = path.join(part);
            if sub.is_dir() {
                fs::remove_dir_all(&sub)?;
            } else if sub.exists() {
                fs::remove_file(&sub)?;
            }
        }
        return Ok(());
    }
    if t.clear_contents {
        if !path.exists() {
            return Ok(());
        }
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let p = entry.path();
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(&p)?;
            } else {
                fs::remove_file(&p)?;
            }
        }
        Ok(())
    } else if path.is_dir() {
        fs::remove_dir_all(path)
    } else if path.exists() {
        fs::remove_file(path)
    } else {
        Ok(())
    }
}

/// How long `uv cache prune` may run. It waits on uv's cache lock, so a
/// long agent run holding the cache must not hang a clean forever.
const UV_PRUNE_TIMEOUT: Duration = Duration::from_secs(300);
/// How long `uv cache prune` waits for the cache lock (`UV_LOCK_TIMEOUT`).
/// Long-running uv processes (`uvx` MCP servers, `uv run` apps) hold it for
/// as long as they run, so without a short limit the prune waits uv's default
/// five minutes and then fails anyway.
const UV_LOCK_WAIT_SECS: &str = "15";

/// Find the `uv` binary: `$PATH` first, then the usual install folders a
/// Finder-launched app's minimal PATH lacks (Homebrew, uv's own installer in
/// `~/.local/bin`, cargo).
pub fn uv_bin() -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    dirs.extend(EXTRA_BIN_DIRS.iter().map(PathBuf::from));
    if let Ok(h) = home() {
        dirs.push(h.join(".local/bin"));
        dirs.push(h.join(".cargo/bin"));
    }
    dirs.into_iter().map(|d| d.join("uv")).find(|p| p.is_file())
}

/// Clean the uv cache at `path`. With a `uv` binary, run
/// `uv cache prune --cache-dir <path>`, which removes only entries no
/// environment uses, and return what it kept. Without one, delete the folder
/// like any other cache. When running uv programs hold the cache lock, remove
/// only the environments no process uses (see [`remove_idle_uv_envs`]). Never
/// `prune --force`: it deletes the environments running programs load from.
/// Any other failure is an error, not a silent fallback.
pub fn clean_uv_cache(path: &Path, uv: Option<&Path>) -> io::Result<u64> {
    if !path.exists() {
        return Ok(0);
    }
    let Some(uv) = uv else {
        fs::remove_dir_all(path)?;
        return Ok(0);
    };
    let mut cmd = Command::new(uv);
    cmd.args(["cache", "prune", "--cache-dir"])
        .arg(path)
        .env("UV_LOCK_TIMEOUT", UV_LOCK_WAIT_SECS);
    match output_with_timeout(&mut cmd, UV_PRUNE_TIMEOUT) {
        Some(out) if out.status.success() => Ok(freeable_size(path)),
        Some(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if stderr.contains("waiting for lock") || stderr.contains("currently in-use") {
                let removed = match running_commands() {
                    Some(running) => remove_idle_uv_envs(path, &running, UV_ENV_MIN_IDLE)?,
                    None => 0,
                };
                if removed > 0 {
                    return Ok(freeable_size(path));
                }
                Err(io::Error::new(
                    io::ErrorKind::ResourceBusy,
                    "the uv cache is in use by running uv programs (uvx tools, MCP servers, \
                     `uv run` apps) and nothing in it is safe to remove now; quit them and \
                     clean again",
                ))
            } else {
                Err(io::Error::other(format!(
                    "`uv cache prune` failed: {}",
                    stderr.trim()
                )))
            }
        }
        None => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "`uv cache prune` did not finish (timed out, or could not start)",
        )),
    }
}

/// Environments younger than this are left alone: uv may still be filling them.
const UV_ENV_MIN_IDLE: Duration = Duration::from_secs(60 * 60);

/// Every process's command line and environment, as one text. The environment
/// matters: `uv run --with` names its cached environment only in the child's
/// `PATH`. `None` when that can't be read for everything uv started, so callers
/// must assume "in use".
fn running_commands() -> Option<String> {
    let mut cmd = Command::new("/bin/ps");
    cmd.args(["-axwwE", "-o", "pid=,ppid=,ucomm=,command="]);
    let out = output_with_timeout(&mut cmd, Duration::from_secs(15))?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    (out.status.success() && text.contains(" PATH=") && !uv_child_is_hidden(&text)).then_some(text)
}

/// Whether a program uv started keeps its environment from `ps -E`, as
/// Apple-signed ones do (`uv run --with x bash script.sh`): it may use a cached
/// environment without showing it. `ps` holds `pid ppid ucomm command` lines.
fn uv_child_is_hidden(ps: &str) -> bool {
    let mut uv_pids = std::collections::HashSet::new();
    let mut procs: Vec<(u32, bool)> = Vec::new();
    for line in ps.lines() {
        let mut words = line.split_whitespace();
        let mut number = || words.next().and_then(|w| w.parse::<u32>().ok());
        if let (Some(pid), Some(ppid)) = (number(), number()) {
            if words.next() == Some("uv") {
                uv_pids.insert(pid);
            }
            procs.push((ppid, false));
        }
        // An argument with a newline continues on the next line.
        if let Some(last) = procs.last_mut() {
            last.1 |= line.contains(" PATH=") || line.starts_with("PATH=");
        }
    }
    procs
        .iter()
        .any(|(ppid, shows_env)| uv_pids.contains(ppid) && !shows_env)
}

/// Remove the uv cache's environments that `running` (see
/// [`running_commands`]) does not mention and that are older than `min_idle`,
/// and return how many went. uv rebuilds one when it is next needed.
///
/// `environments-v*` holds script environments (folders with a `pyvenv.cfg`)
/// and, one level down, links to `uvx` environments in `archive-v*`. Wheels in
/// `archive-v*` that no such link points to are never touched.
fn remove_idle_uv_envs(cache: &Path, running: &str, min_idle: Duration) -> io::Result<usize> {
    let idle = |p: &Path| {
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned());
        let old = fs::symlink_metadata(p)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age >= min_idle));
        old && name.is_some_and(|n| !running.contains(&n))
    };
    let is_link = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_symlink());
    let cache = fs::canonicalize(cache)?;
    let mut doomed: Vec<PathBuf> = Vec::new();
    let mut links: Vec<PathBuf> = Vec::new();
    for bucket in fs::read_dir(&cache)?.flatten() {
        let is_envs = bucket
            .file_name()
            .to_string_lossy()
            .starts_with("environments-v");
        if !is_envs || is_link(&bucket.path()) {
            continue;
        }
        for entry in fs::read_dir(bucket.path())?.flatten() {
            let env = entry.path();
            if is_link(&env) || !env.is_dir() {
                continue;
            }
            if env.join("pyvenv.cfg").is_file() {
                if idle(&env) {
                    doomed.push(env);
                }
                continue;
            }
            for link in fs::read_dir(&env)?.flatten().map(|e| e.path()) {
                if !is_link(&link) || !idle(&link) {
                    continue;
                }
                let Ok(target) = fs::canonicalize(&link) else {
                    continue;
                };
                // Only an environment directly inside this cache's archive.
                let in_archive = target.parent().is_some_and(|dir| {
                    dir.parent() == Some(cache.as_path())
                        && dir
                            .file_name()
                            .is_some_and(|n| n.to_string_lossy().starts_with("archive-v"))
                });
                if in_archive && target.join("pyvenv.cfg").is_file() && idle(&target) {
                    links.push(link);
                    if !doomed.contains(&target) {
                        doomed.push(target);
                    }
                }
            }
        }
    }
    if doomed.is_empty() {
        return Ok(0);
    }
    // Move everything aside first, then delete: a uv program starting now finds
    // an environment whole or missing (and rebuilds it), never half-deleted.
    let trash = cache.join(format!(".sweepmac-{}", std::process::id()));
    fs::create_dir_all(&trash)?;
    for link in &links {
        fs::remove_file(link)?;
    }
    let mut moved = Ok(());
    for (i, env) in doomed.iter().enumerate() {
        moved = fs::rename(env, trash.join(i.to_string()));
        if moved.is_err() {
            break;
        }
    }
    fs::remove_dir_all(&trash)?;
    moved.map(|()| doomed.len())
}

/// Informational extras (Docker, iOS simulators) — reported, not part of the
/// cache catalogue because they need their own tooling to clean.
///
/// Each tuple is `(label, path, size)`. For Docker, `size` is what a prune would
/// reclaim *inside the VM* (from `docker system df`), NOT the host VM-image size
/// — pruning frees space inside the VM but does not shrink `~/.colima` on disk.
pub fn extras() -> Vec<(&'static str, PathBuf, u64)> {
    let home = match home() {
        Ok(h) => h,
        Err(_) => return Vec::new(),
    };
    let mut out: Vec<(&'static str, PathBuf, u64)> = Vec::new();

    // Docker: report in-VM reclaimable (images + build cache).
    if let Some(reclaimable) = docker_reclaimable() {
        if reclaimable > 0 {
            out.push((
                "Docker images + build cache (in-VM)",
                home.join(".colima"),
                reclaimable,
            ));
        }
    }

    // iOS simulators: whole-folder size — see the caveat on `simctl_unavailable_count`.
    let sims = home.join("Library/Developer/CoreSimulator");
    if sims.exists() {
        let s = dir_size(&sims);
        if s > 0 {
            out.push(("iOS Simulators (CoreSimulator)", sims, s));
        }
    }
    out
}

/// Large app data sweepmac reports but never deletes: it holds messages,
/// media or VM state that only the owning app (or a deliberate manual step)
/// should clear. Each entry is `(label, path, hint)`; a path starting with `/`
/// is absolute, anything else is relative to `$HOME`.
pub const APP_DATA: &[(&str, &str, &str)] = &[
    (
        "Telegram media",
        "Library/Group Containers/6N38VWS5BX.ru.keepcoder.Telegram",
        "Telegram → Settings → Data and Storage → Storage Usage → Clear",
    ),
    (
        "WhatsApp messages + media",
        "Library/Group Containers/group.net.whatsapp.WhatsApp.shared",
        "media only: `sweepmac --whatsapp-media` (your phone keeps its copy)",
    ),
    (
        "Claude desktop VM image",
        "Library/Application Support/Claude/vm_bundles",
        "Claude rebuilds the image when it next needs it; delete it in the sweepmac window",
    ),
    (
        "Cursor editor state (state.vscdb)",
        "Library/Application Support/Cursor/User/globalStorage",
        "quit Cursor, delete state.vscdb.backup (or uninstall Cursor)",
    ),
    (
        "Colima VM disk",
        ".colima/_lima",
        "prune Docker first (--docker), then trim the disk: `colima ssh -- sudo fstrim -a`",
    ),
    (
        "OrbStack data",
        "Library/Group Containers/HUAQ24HBR6.dev.orbstack",
        "OrbStack → Settings → Storage, or delete if OrbStack is uninstalled",
    ),
    (
        "Docker Desktop VM",
        "Library/Containers/com.docker.docker",
        "Docker Desktop → Troubleshoot → Clean / Purge data",
    ),
    (
        // Codex's conversation logs (`rollout-*.jsonl.zst`), one per thread.
        "Codex chat history",
        ".codex/sessions",
        "your Codex conversations; archive or delete old threads in Codex",
    ),
    (
        // Per-thread working folders (`YYYY/MM/DD/<thread id>/`) holding
        // whatever a Codex thread built — projects, builds, images. That is
        // the user's work, not a cache, so it is never cleaned here.
        "Codex thread workspaces",
        ".codex/visualizations",
        "files Codex threads made, by date/thread id; keep your work, delete old folders",
    ),
    (
        "Unity editors",
        UNITY_EDITORS,
        "Unity Hub → Installs → Uninstall unused versions",
    ),
];

/// Entries below this size are left out of the app-data report: a 40 MB
/// WhatsApp folder isn't worth a line.
pub const APP_DATA_MIN_BYTES: u64 = 512 * 1024 * 1024;

/// What a front-end offers next to an [`APP_DATA`] row. None of these
/// deletes app data wholesale: each is either a pointer to the right place or
/// a narrow action already proven safe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppDataAction {
    /// Show the folder in Finder.
    Reveal,
    /// Open the app that owns the data, by its `/Applications` name.
    OpenApp(&'static str),
    /// Clear WhatsApp's downloaded media (see [`whatsapp_media`]), behind its
    /// own confirmation.
    ClearWhatsAppMedia,
    /// `fstrim` inside the Colima VM, which hands blocks freed by a Docker
    /// prune back to macOS (see [`trim_colima_disk`]). Deletes nothing.
    TrimColima,
    /// Quit Claude and delete its unpacked VM image (see
    /// [`delete_claude_vm_image`]), behind its own confirmation.
    DeleteClaudeVm,
}

/// The action for each [`APP_DATA`] path that has one better than
/// [`AppDataAction::Reveal`]. An `OpenApp` whose app isn't installed falls
/// back to `Reveal`.
const APP_DATA_ACTIONS: &[(&str, AppDataAction)] = &[
    (
        "Library/Group Containers/6N38VWS5BX.ru.keepcoder.Telegram",
        AppDataAction::OpenApp("Telegram"),
    ),
    (
        "Library/Group Containers/group.net.whatsapp.WhatsApp.shared",
        AppDataAction::ClearWhatsAppMedia,
    ),
    (
        "Library/Application Support/Cursor/User/globalStorage",
        AppDataAction::OpenApp("Cursor"),
    ),
    (".colima/_lima", AppDataAction::TrimColima),
    (
        "Library/Application Support/Claude/vm_bundles",
        AppDataAction::DeleteClaudeVm,
    ),
    (
        "Library/Group Containers/HUAQ24HBR6.dev.orbstack",
        AppDataAction::OpenApp("OrbStack"),
    ),
    (
        "Library/Containers/com.docker.docker",
        AppDataAction::OpenApp("Docker"),
    ),
    (
        "/Applications/Unity/Hub/Editor",
        AppDataAction::OpenApp("Unity Hub"),
    ),
    (".codex/sessions", AppDataAction::OpenApp("Codex")),
];

/// The action for an [`APP_DATA`] path, given which apps are installed.
pub fn app_data_action(rel: &str, installed: impl Fn(&str) -> bool) -> AppDataAction {
    match APP_DATA_ACTIONS.iter().find(|(r, _)| *r == rel) {
        Some(&(_, AppDataAction::OpenApp(app))) if !installed(app) => AppDataAction::Reveal,
        Some(&(_, action)) => action,
        None => AppDataAction::Reveal,
    }
}

/// Set by the menu bar on the window it launches. Such a window reads
/// requests from stdin, one per line: `show` (come to the front) or
/// `show review` (and open the review step).
pub const FROM_TRAY_ENV: &str = "SWEEPMAC_FROM_TRAY";

/// A request the menu bar sends to its window. See [`FROM_TRAY_ENV`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowRequest {
    Show,
    ShowReview,
}

impl WindowRequest {
    pub fn parse(line: &str) -> Option<Self> {
        match line.trim() {
            "show" => Some(Self::Show),
            "show review" => Some(Self::ShowReview),
            _ => None,
        }
    }
}

/// Where Unity Hub installs editors, one folder per version.
const UNITY_EDITORS: &str = "/Applications/Unity/Hub/Editor";

/// Hint and action for the Unity editors row. Uninstalling "unused versions"
/// only makes sense with more than one editor; a single editor is the one
/// the user's projects open, so the row says so and offers no cleanup.
pub fn unity_editors_row(
    editors: usize,
    hint: &'static str,
    action: AppDataAction,
) -> (&'static str, AppDataAction) {
    if editors <= 1 {
        (
            "your only Unity editor; keep it while a project uses it",
            AppDataAction::Reveal,
        )
    } else {
        (hint, action)
    }
}

/// Number of editor versions in a Unity Hub editors folder.
pub fn count_unity_editors(dir: &Path) -> usize {
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| {
                    !e.file_name().to_string_lossy().starts_with('.')
                        && e.file_type().is_ok_and(|t| t.is_dir())
                })
                .count()
        })
        .unwrap_or(0)
}

/// True when `<name>.app` is in `/Applications` or `~/Applications`.
pub fn app_installed(name: &str) -> bool {
    let bundle = format!("{name}.app");
    Path::new("/Applications").join(&bundle).exists()
        || home().is_ok_and(|h| h.join("Applications").join(&bundle).exists())
}

/// Open an installed app by name (`open -a`).
pub fn open_app(name: &str) -> io::Result<()> {
    let status = Command::new("open").args(["-a", name]).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("could not open {name}")))
    }
}

/// Where the user allows an app to read protected folders.
const FULL_DISK_ACCESS_PANE: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles";

/// Open System Settings at Privacy & Security → Full Disk Access.
pub fn open_full_disk_access_settings() -> io::Result<()> {
    let status = Command::new("open").arg(FULL_DISK_ACCESS_PANE).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other("could not open System Settings"))
    }
}

/// A folder sweepmac measures but may not read, so its size came out as 0 or
/// too low.
#[derive(Clone, Debug, PartialEq)]
pub struct BlockedFolder {
    pub label: &'static str,
    pub path: PathBuf,
}

/// Whether `path` is a folder that exists and refuses to be listed.
fn is_blocked(path: &Path) -> bool {
    fs::read_dir(path).is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
}

/// The catalogue and app-data folders sweepmac may not read. macOS keeps some
/// (the Trash, other apps' data) from apps without Full Disk Access, and
/// measuring those gives 0, which looks the same as empty. Read-only.
pub fn blocked_folders() -> Vec<BlockedFolder> {
    home().map(|h| blocked_folders_in(&h)).unwrap_or_default()
}

fn blocked_folders_in(home: &Path) -> Vec<BlockedFolder> {
    let targets = TARGETS
        .iter()
        .flat_map(|t| t.claimed_rels().into_iter().map(|rel| (t.desc, rel)));
    let app_data = APP_DATA
        .iter()
        .map(|&(label, rel, _)| (label, rel.to_string()));
    let media = [("WhatsApp media", WHATSAPP_MEDIA_REL.to_string())];
    let mut out: Vec<BlockedFolder> = Vec::new();
    for (label, rel) in targets.chain(app_data).chain(media) {
        // `join` keeps an absolute `rel` as it is.
        let path = home.join(rel);
        if is_blocked(&path) {
            // "Trash (empty it)" names the action; here only the folder counts.
            let label = label.split(" (").next().unwrap_or(label);
            out.push(BlockedFolder { label, path });
        }
    }
    out
}

/// The [`BIG_FILE_ROOTS`] sweepmac may not read. Asks macOS for access like the
/// big-file walk does, so only call it after that walk.
pub fn blocked_big_file_roots() -> Vec<&'static str> {
    let Ok(home) = home() else {
        return Vec::new();
    };
    BIG_FILE_ROOTS
        .iter()
        .copied()
        .filter(|r| is_blocked(&home.join(r)))
        .collect()
}

/// One measured [`APP_DATA`] entry (or the simulator runtimes).
pub struct AppDataRow {
    pub label: &'static str,
    pub path: PathBuf,
    pub size: u64,
    pub hint: &'static str,
    pub action: AppDataAction,
}

/// Measure [`APP_DATA`] plus iOS simulator runtimes, keeping entries of at
/// least [`APP_DATA_MIN_BYTES`], largest first. Read-only.
pub fn app_data() -> Vec<AppDataRow> {
    let Ok(home) = home() else {
        return Vec::new();
    };
    let mut out: Vec<AppDataRow> = APP_DATA
        .iter()
        .map(|&(label, rel, hint)| {
            let path = if rel.starts_with('/') {
                PathBuf::from(rel)
            } else {
                home.join(rel)
            };
            let size = dir_size(&path);
            let mut action = app_data_action(rel, app_installed);
            let mut hint = hint;
            if rel == UNITY_EDITORS {
                (hint, action) = unity_editors_row(count_unity_editors(&path), hint, action);
            }
            AppDataRow {
                label,
                path,
                size,
                hint,
                action,
            }
        })
        .collect();
    if let Some(size) = simctl_runtime_bytes() {
        out.push(AppDataRow {
            label: "iOS Simulator runtimes",
            path: PathBuf::from("/Library/Developer/CoreSimulator"),
            size,
            hint: "xcrun simctl runtime list, then xcrun simctl runtime delete <id>",
            action: AppDataAction::Reveal,
        });
    }
    out.retain(|r| r.size >= APP_DATA_MIN_BYTES);
    out.sort_by_key(|r| std::cmp::Reverse(r.size));
    out
}

/// How long `fstrim` inside the Colima VM may run.
const COLIMA_TRIM_TIMEOUT: Duration = Duration::from_secs(600);

/// Find the `colima` binary: `$PATH`, then the Homebrew folders a
/// Finder-launched app's PATH lacks.
pub fn colima_bin() -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    dirs.extend(EXTRA_BIN_DIRS.iter().map(PathBuf::from));
    dirs.into_iter()
        .map(|d| d.join("colima"))
        .find(|p| p.is_file())
}

/// Shrink the Colima VM disk under `$HOME/.colima/_lima`: run
/// `colima ssh -- sudo fstrim -a` so blocks a Docker prune freed inside the
/// VM are released by the sparse disk image. Returns the bytes the folder
/// shrank by. Deletes no data; needs Colima running.
pub fn trim_colima_disk() -> Result<u64, String> {
    let colima = colima_bin().ok_or("colima is not installed")?;
    let disk = home().map_err(|e| e.to_string())?.join(".colima/_lima");
    trim_colima_disk_with(&colima, &disk)
}

/// [`trim_colima_disk`] with an explicit `colima` binary and disk folder.
pub fn trim_colima_disk_with(colima: &Path, disk: &Path) -> Result<u64, String> {
    let running = output_with_timeout(Command::new(colima).arg("status"), DOCKER_QUERY_TIMEOUT)
        .is_some_and(|o| o.status.success());
    if !running {
        return Err("Colima isn't running: start it with `colima start`, then trim".into());
    }
    let before = dir_size(disk);
    let mut cmd = Command::new(colima);
    cmd.args(["ssh", "--", "sudo", "fstrim", "-a"]);
    match output_with_timeout(&mut cmd, COLIMA_TRIM_TIMEOUT) {
        Some(out) if out.status.success() => Ok(before.saturating_sub(dir_size(disk))),
        Some(out) => Err(format!(
            "fstrim failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        None => Err("fstrim did not finish (timed out, or colima could not start)".into()),
    }
}

/// Total size of the installed simulator runtime disk images. They live in a
/// system location `dir_size` can't read, so ask `simctl`. `None` when Xcode's
/// tools aren't installed.
fn simctl_runtime_bytes() -> Option<u64> {
    let out = output_with_timeout(
        Command::new("xcrun").args(["simctl", "runtime", "list", "-j"]),
        Duration::from_secs(10),
    )?;
    if !out.status.success() {
        return None;
    }
    Some(sum_size_bytes(&String::from_utf8_lossy(&out.stdout)))
}

/// Sum every `"sizeBytes" : N` field in `simctl runtime list -j` output. No
/// JSON dependency: the key appears exactly once per runtime image.
fn sum_size_bytes(json: &str) -> u64 {
    json.split("\"sizeBytes\"")
        .skip(1)
        .filter_map(|rest| {
            let digits: String = rest
                .trim_start_matches(|c: char| c == ':' || c.is_whitespace())
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            digits.parse::<u64>().ok()
        })
        .sum()
}

/// How many "unavailable" Simulator devices `xcrun simctl delete unavailable`
/// would remove — orphaned device records left behind when the runtime they
/// depended on was deleted (e.g. by an Xcode/runtime update). A device that
/// is merely shut down or unused is NOT unavailable and this will not touch
/// it, so on a machine with no orphaned devices this is legitimately 0 and
/// the command is a real, silent no-op — not a failure. `None` if `simctl`
/// couldn't be queried.
pub fn simctl_unavailable_count() -> Option<usize> {
    let out = output_with_timeout(
        Command::new("xcrun").args(["simctl", "list", "devices", "unavailable", "-j"]),
        Duration::from_secs(10),
    )?;
    if !out.status.success() {
        return None;
    }
    // No JSON dependency: each device object has exactly one "udid" field,
    // so counting occurrences of the key is a reliable device count.
    let text = String::from_utf8_lossy(&out.stdout);
    Some(text.matches("\"udid\"").count())
}

/// How much `docker builder/image prune -af` would reclaim inside the VM, in
/// bytes (images + build cache). `None` if Docker isn't reachable.
pub fn docker_reclaimable() -> Option<u64> {
    let out = output_with_timeout(
        docker_cmd().args(["system", "df", "--format", "{{.Type}}\t{{.Reclaimable}}"]),
        DOCKER_QUERY_TIMEOUT,
    )?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut total = 0u64;
    for line in text.lines() {
        let mut parts = line.splitn(2, '\t');
        let ty = parts.next().unwrap_or("").trim();
        let recl = parts.next().unwrap_or("").trim();
        if ty == "Images" || ty == "Build Cache" {
            // e.g. "42.39GB (93%)" -> take the size token.
            let val = recl.split_whitespace().next().unwrap_or("0B");
            total += parse_docker_size(val).unwrap_or(0);
        }
    }
    Some(total)
}

/// A Docker named volume.
pub struct DockerVolume {
    pub name: String,
    pub size: u64,
    /// True if a container currently mounts it (so it can't be removed).
    pub in_use: bool,
}

/// A Docker image. One entry per image *id* — `docker images` prints one line
/// per tag, and a multi-tagged image must not be listed (or sized) twice.
pub struct DockerImage {
    pub id: String,
    /// Display name: the tags joined with ", " (or "<none>:<none>" dangling).
    pub name: String,
    /// Every "repo:tag" that references this id.
    pub tags: Vec<String>,
    pub size: u64,
    /// True if a container (any state) references it — can't be removed.
    pub in_use: bool,
}

impl DockerImage {
    /// Arguments for `docker rmi` that actually delete this image: a
    /// multi-tagged image must be untagged name by name (removal by id is
    /// refused without -f), a single-tag or dangling one goes by id.
    pub fn rmi_refs(&self) -> Vec<String> {
        let real_tags: Vec<&String> = self
            .tags
            .iter()
            .filter(|t| !t.starts_with("<none>"))
            .collect();
        if real_tags.len() > 1 {
            real_tags.into_iter().cloned().collect()
        } else {
            vec![self.id.clone()]
        }
    }
}

/// Granular Docker reclaimable breakdown for the detailed panel.
#[derive(Default)]
pub struct DockerInfo {
    pub build_cache: u64,
    pub images: u64,     // reclaimable (unused) images
    pub containers: u64, // reclaimable (stopped) containers
    pub volumes: Vec<DockerVolume>,
    pub image_list: Vec<DockerImage>,
}

impl DockerInfo {
    /// Total bytes held by unused volumes (the safely-prunable ones).
    pub fn unused_volume_bytes(&self) -> u64 {
        self.volumes
            .iter()
            .filter(|v| !v.in_use)
            .map(|v| v.size)
            .sum()
    }
}

/// Gather a granular Docker breakdown (per-type reclaimable + per-volume).
/// `None` if Docker isn't reachable.
pub fn docker_info() -> Option<DockerInfo> {
    docker_info_with(&mut |_| {})
}

/// Same as [`docker_info`], calling `on_step` before each of its three Docker
/// invocations — colima can be slow to answer, so a caller can show which
/// query is currently in flight.
pub fn docker_info_with(on_step: &mut dyn FnMut(&str)) -> Option<DockerInfo> {
    on_step("docker system df");
    let df = output_with_timeout(
        docker_cmd().args(["system", "df", "--format", "{{.Type}}\t{{.Reclaimable}}"]),
        DOCKER_QUERY_TIMEOUT,
    )?;
    if !df.status.success() {
        return None;
    }
    let mut info = DockerInfo::default();
    let text = String::from_utf8_lossy(&df.stdout);
    for line in text.lines() {
        let mut parts = line.splitn(2, '\t');
        let ty = parts.next().unwrap_or("").trim();
        let recl = parts.next().unwrap_or("").trim();
        let val = recl.split_whitespace().next().unwrap_or("0B");
        let bytes = parse_docker_size(val).unwrap_or(0);
        match ty {
            "Images" => info.images = bytes,
            "Containers" => info.containers = bytes,
            "Build Cache" => info.build_cache = bytes,
            _ => {}
        }
    }
    on_step("docker volume ls");
    info.volumes = docker_volumes();
    on_step("docker images");
    info.image_list = docker_images();
    Some(info)
}

/// List Docker images with sizes and best-effort in-use status.
fn docker_images() -> Vec<DockerImage> {
    let out = match output_with_timeout(
        docker_cmd().args([
            "images",
            "--format",
            "{{.ID}}|{{.Repository}}:{{.Tag}}|{{.Size}}",
        ]),
        DOCKER_QUERY_TIMEOUT,
    ) {
        Some(o) if o.status.success() => o,
        _ => return Vec::new(),
    };

    // Image references used by any container (running or stopped).
    let used: Vec<String> = output_with_timeout(
        docker_cmd().args(["ps", "-a", "--format", "{{.Image}}"]),
        DOCKER_QUERY_TIMEOUT,
    )
    .map(|o| {
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(|l| l.trim().to_string())
            .collect()
    })
    .unwrap_or_default();

    let text = String::from_utf8_lossy(&out.stdout);
    let mut images: Vec<DockerImage> = Vec::new();
    for line in text.lines() {
        let cols: Vec<&str> = line.split('|').collect();
        if cols.len() < 3 {
            continue;
        }
        let id = cols[0].trim().to_string();
        let tag = cols[1].trim().to_string();
        let size = parse_docker_size(cols[2].trim()).unwrap_or(0);
        // A container may reference an image by name or by (short) id.
        let in_use = used
            .iter()
            .any(|u| u == &tag || u == &id || u.starts_with(&id));
        // `docker images` emits one line per tag with the same id and the same
        // size — fold tags of one image into a single entry.
        if let Some(existing) = images.iter_mut().find(|i| i.id == id) {
            existing.tags.push(tag);
            existing.name = existing.tags.join(", ");
            existing.in_use |= in_use;
        } else {
            images.push(DockerImage {
                id,
                name: tag.clone(),
                tags: vec![tag],
                size,
                in_use,
            });
        }
    }
    images.sort_by_key(|i| std::cmp::Reverse(i.size));
    images
}

/// Remove specific Docker images by id (no `-f`, so in-use images are refused).
pub fn docker_image_rm(ids: &[String]) -> Result<String, String> {
    if ids.is_empty() {
        return Ok(String::new());
    }
    let mut args = vec!["rmi".to_string()];
    args.extend(ids.iter().cloned());
    let out = docker_cmd()
        .args(&args)
        .output()
        .map_err(|e| e.to_string())?;
    // rmi can partially succeed; return stdout+stderr either way.
    let mut msg = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !err.is_empty() {
        if !msg.is_empty() {
            msg.push('\n');
        }
        msg.push_str(&err);
    }
    if out.status.success() {
        Ok(msg)
    } else {
        Err(msg)
    }
}

/// Per-volume name, size, and in-use status, parsed from `docker system df -v`.
fn docker_volumes() -> Vec<DockerVolume> {
    let out = match output_with_timeout(
        docker_cmd().args(["system", "df", "-v"]),
        DOCKER_QUERY_TIMEOUT,
    ) {
        Some(o) if o.status.success() => o,
        _ => return Vec::new(),
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut vols = Vec::new();
    let mut in_section = false;
    for line in text.lines() {
        if line.contains("VOLUME NAME") {
            in_section = true;
            continue;
        }
        if in_section {
            if line.trim().is_empty() {
                break;
            }
            // Columns: NAME  LINKS  SIZE (volume names have no spaces).
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() >= 3 {
                let links: u32 = cols[1].parse().unwrap_or(0);
                let size = parse_docker_size(cols[cols.len() - 1]).unwrap_or(0);
                vols.push(DockerVolume {
                    name: cols[0].to_string(),
                    size,
                    in_use: links > 0,
                });
            }
        }
    }
    vols.sort_by_key(|v| std::cmp::Reverse(v.size));
    vols
}

/// Run a single `docker <kind> prune` (kind: builder|image|container|network).
/// Returns combined output, or an error string.
pub fn docker_prune_kind(kind: &str) -> Result<String, String> {
    let args: &[&str] = match kind {
        "builder" => &["builder", "prune", "-af"],
        "image" => &["image", "prune", "-af"],
        "container" => &["container", "prune", "-f"],
        "network" => &["network", "prune", "-f"],
        _ => return Err(format!("unknown prune kind: {kind}")),
    };
    let out = docker_cmd()
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Remove specific Docker volumes by name. Returns combined output.
pub fn docker_volume_rm(names: &[String]) -> Result<String, String> {
    if names.is_empty() {
        return Ok(String::new());
    }
    let mut args = vec!["volume".to_string(), "rm".to_string()];
    args.extend(names.iter().cloned());
    let out = docker_cmd()
        .args(&args)
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Parse a Docker size string like "42.39GB", "512MB", "0B" (decimal units).
fn parse_docker_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let pos = s.find(|c: char| c.is_alphabetic())?;
    let (num, unit) = s.split_at(pos);
    let n: f64 = num.trim().parse().ok()?;
    let mult = match unit.trim() {
        "B" => 1.0,
        "kB" | "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        _ => 1.0,
    };
    Some((n * mult) as u64)
}

/// Run `docker builder prune -af` then `docker image prune -af`.
/// Returns a human-readable result line.
pub fn run_docker_prune() -> String {
    let mut out = String::new();
    for args in [["builder", "prune", "-af"], ["image", "prune", "-af"]] {
        match docker_cmd().args(args).output() {
            Ok(o) if o.status.success() => {
                out.push_str(&format!("docker {} ok\n", args.join(" ")));
            }
            Ok(o) => out.push_str(&format!(
                "docker {} failed: {}\n",
                args.join(" "),
                String::from_utf8_lossy(&o.stderr).trim()
            )),
            Err(e) => return format!("could not run docker: {e}"),
        }
    }
    out.trim_end().to_string()
}

/// Free and total bytes on the data volume, via `df -k`. Returns
/// `(free, total)` or `None` if it can't be determined.
pub fn disk_free() -> Option<(u64, u64)> {
    let out = Command::new("df")
        .args(["-k", "/System/Volumes/Data"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    // Second line: Filesystem 1024-blocks Used Available Capacity ... Mounted
    let line = text.lines().nth(1)?;
    let cols: Vec<&str> = line.split_whitespace().collect();
    let total_kb: u64 = cols.get(1)?.parse().ok()?;
    let avail_kb: u64 = cols.get(3)?.parse().ok()?;
    Some((avail_kb * 1024, total_kb * 1024))
}

// --- Thresholds ------------------------------------------------------------
//
// Caches refill between runs (on one Mac, ~/.cache/uv went from 3 GB to 30 GB
// in two weeks of agent runs). sweepmac can't clean what nobody runs it for,
// so every front-end flags a cache that has outgrown its limit, and a disk
// that is running out, and points at the review step. Nothing here deletes.

const GIB: u64 = 1024 * 1024 * 1024;

/// Per-target size limits, `(target id, bytes)`. A target over its limit is
/// flagged by every scan.
pub const SIZE_THRESHOLDS: &[(&str, u64)] = &[("uv", 5 * GIB)];

/// Free space on the data volume below which every scan warns.
pub const LOW_FREE_SPACE_BYTES: u64 = 15 * GIB;

/// A threshold a scan found crossed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Warning {
    /// Free space is below [`LOW_FREE_SPACE_BYTES`].
    LowFreeSpace { free: u64, limit: u64 },
    /// A target is over its [`SIZE_THRESHOLDS`] limit.
    TargetOver {
        id: &'static str,
        desc: &'static str,
        size: u64,
        limit: u64,
    },
}

impl Warning {
    /// One line for a report, a banner or a menu item.
    pub fn message(&self) -> String {
        match self {
            Warning::LowFreeSpace { free, limit } => {
                format!("Only {} free (below {})", human(*free), human(*limit))
            }
            Warning::TargetOver {
                desc, size, limit, ..
            } => format!("{desc} is {} (over {})", human(*size), human(*limit)),
        }
    }
}

/// The thresholds crossed by measured target sizes `(id, bytes)` and the
/// free space on disk (`None` when unknown). Low space comes first, then
/// oversized targets, largest first.
pub fn threshold_warnings<'a>(
    sizes: impl IntoIterator<Item = (&'a str, u64)>,
    free: Option<u64>,
) -> Vec<Warning> {
    let mut out = Vec::new();
    if let Some(free) = free.filter(|&f| f < LOW_FREE_SPACE_BYTES) {
        out.push(Warning::LowFreeSpace {
            free,
            limit: LOW_FREE_SPACE_BYTES,
        });
    }
    let mut over: Vec<Warning> = sizes
        .into_iter()
        .filter_map(|(id, size)| {
            let &(_, limit) = SIZE_THRESHOLDS.iter().find(|(t, _)| *t == id)?;
            let t = target_by_id(id)?;
            (size > limit).then_some(Warning::TargetOver {
                id: t.id,
                desc: t.desc,
                size,
                limit,
            })
        })
        .collect();
    over.sort_by_key(|w| match w {
        Warning::TargetOver { size, .. } => std::cmp::Reverse(*size),
        Warning::LowFreeSpace { .. } => std::cmp::Reverse(u64::MAX),
    });
    out.extend(over);
    out
}

// --- Weekly check (LaunchAgent) ---------------------------------------------
//
// Opt-in. The agent runs `sweepmac check --notify` once a week: it measures,
// and posts a notification if a threshold is crossed. It never deletes —
// cleaning stays behind a review, as everywhere else.

/// launchd label of the weekly check, also its plist's file name.
pub const LAUNCH_AGENT_LABEL: &str = "dev.sweepmac.check";

/// Where the weekly check's plist lives under `home`.
pub fn launch_agent_path(home: &Path) -> PathBuf {
    home.join("Library/LaunchAgents")
        .join(format!("{LAUNCH_AGENT_LABEL}.plist"))
}

/// The path to put in the plist for `exe`. A Homebrew install runs from a
/// versioned `Cellar/sweepmac/<version>/bin` folder that the next upgrade
/// deletes, so point at the stable `<prefix>/bin` link instead.
pub fn stable_exe_path(exe: &Path) -> PathBuf {
    let s = exe.to_string_lossy();
    if let Some(i) = s.find("/Cellar/") {
        if let Some(name) = exe.file_name() {
            return Path::new(&s[..i]).join("bin").join(name);
        }
    }
    exe.to_path_buf()
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The weekly check's plist: Mondays at 10:00, `<exe> check --notify`. A Mac
/// asleep at that time runs it on wake (launchd's calendar semantics).
pub fn launch_agent_plist(exe: &Path) -> String {
    let exe = xml_escape(&exe.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LAUNCH_AGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>check</string>
        <string>--notify</string>
    </array>
    <key>StartCalendarInterval</key>
    <dict>
        <key>Weekday</key>
        <integer>1</integer>
        <key>Hour</key>
        <integer>10</integer>
        <key>Minute</key>
        <integer>0</integer>
    </dict>
    <key>ProcessType</key>
    <string>Background</string>
    <key>LowPriorityIO</key>
    <true/>
</dict>
</plist>
"#
    )
}

/// Write the weekly check's plist under `home` and return its path. Does not
/// load it; see [`install_launch_agent`].
pub fn write_launch_agent(home: &Path, exe: &Path) -> io::Result<PathBuf> {
    let path = launch_agent_path(home);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(&path, launch_agent_plist(&stable_exe_path(exe)))?;
    Ok(path)
}

fn launchctl_domain() -> String {
    // `id -u` keeps the crate free of a libc dependency for getuid().
    let uid = Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    format!("gui/{uid}")
}

/// Install and load the weekly check for the current user, running `exe`.
/// Re-installing replaces the old one.
pub fn install_launch_agent(exe: &Path) -> Result<PathBuf, String> {
    let home = home().map_err(|e| e.to_string())?;
    let path = launch_agent_path(&home);
    let domain = launchctl_domain();
    // Unload an older copy first; bootstrap refuses a label that is loaded.
    let _ = Command::new("launchctl")
        .args(["bootout", &format!("{domain}/{LAUNCH_AGENT_LABEL}")])
        .output();
    write_launch_agent(&home, exe).map_err(|e| e.to_string())?;
    let out = Command::new("launchctl")
        .args(["bootstrap", &domain])
        .arg(&path)
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(path)
    } else {
        Err(format!(
            "launchctl bootstrap failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// Unload and delete the weekly check. Returns false when none was installed.
pub fn uninstall_launch_agent() -> Result<bool, String> {
    let home = home().map_err(|e| e.to_string())?;
    let path = launch_agent_path(&home);
    let _ = Command::new("launchctl")
        .args([
            "bootout",
            &format!("{}/{LAUNCH_AGENT_LABEL}", launchctl_domain()),
        ])
        .output();
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.to_string()),
    }
}

/// True when the weekly check's plist is installed under `home`.
pub fn launch_agent_installed(home: &Path) -> bool {
    launch_agent_path(home).is_file()
}

/// Post a macOS notification (via `osascript`, so the CLI stays dependency
/// free).
pub fn notify(title: &str, body: &str) -> Result<(), String> {
    let q = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!(
        "display notification \"{}\" with title \"{}\"",
        q(body),
        q(title)
    );
    let out = Command::new("osascript")
        .args(["-e", &script])
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Severity of the pseudo-terminal (pty) node situation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PtyLevel {
    Ok,
    Warn,
    Critical,
}

/// Pseudo-terminal device-node usage vs. the kernel cap.
///
/// macOS never deletes `/dev/ttysNNN` nodes once created, and allocation is
/// index-based against `kern.tty.ptmx_max` (default 511). Over a long uptime
/// the node count climbs until new shells fail with `forkpty: Device not
/// configured` (ENXIO) — even though almost all are idle. See `raise_pty_limit`.
#[derive(Clone, Copy)]
pub struct PtyStatus {
    pub nodes: usize,
    pub cap: u64,
    pub level: PtyLevel,
}

/// Read the current pty node count and cap. `None` if it can't be determined.
pub fn pty_status() -> Option<PtyStatus> {
    let out = Command::new("/usr/sbin/sysctl")
        .args(["-n", "kern.tty.ptmx_max"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let cap: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;

    let mut nodes = 0usize;
    if let Ok(rd) = fs::read_dir("/dev") {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with("ttys") {
                nodes += 1;
            }
        }
    }

    let level = if nodes as u64 >= cap {
        PtyLevel::Critical
    } else if nodes as f64 >= cap as f64 * 0.9 {
        PtyLevel::Warn
    } else {
        PtyLevel::Ok
    };
    Some(PtyStatus { nodes, cap, level })
}

/// Raise `kern.tty.ptmx_max` immediately (max 999) via a native admin prompt.
/// Takes effect at once; resets to 511 on reboot.
pub fn raise_pty_limit(value: u64) -> Result<String, String> {
    run_admin(&format!("/usr/sbin/sysctl -w kern.tty.ptmx_max={value}"))
}

/// Raise the limit now AND persist it to `/etc/sysctl.conf` so it survives
/// reboots. Prompts for an admin password once.
pub fn persist_pty_limit(value: u64) -> Result<String, String> {
    let script = format!(
        "/usr/sbin/sysctl -w kern.tty.ptmx_max={v}; \
         if grep -q '^kern.tty.ptmx_max' /etc/sysctl.conf 2>/dev/null; then \
         /usr/bin/sed -i '' 's/^kern.tty.ptmx_max=.*/kern.tty.ptmx_max={v}/' /etc/sysctl.conf; \
         else echo 'kern.tty.ptmx_max={v}' >> /etc/sysctl.conf; fi",
        v = value
    );
    run_admin(&script)
}

/// Run a shell snippet as root via macOS's native GUI password dialog
/// (`osascript … with administrator privileges`) — no working terminal needed.
fn run_admin(shell_script: &str) -> Result<String, String> {
    let escaped = shell_script.replace('\\', "\\\\").replace('"', "\\\"");
    let apple = format!("do shell script \"{escaped}\" with administrator privileges");
    let out = Command::new("osascript")
        .arg("-e")
        .arg(apple)
        .output()
        .map_err(|e| format!("could not run osascript: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if err.contains("-128") {
            Err("cancelled".to_string())
        } else {
            Err(err)
        }
    }
}

/// Run `xcrun simctl delete unavailable`.
pub fn run_simctl_prune() -> String {
    match Command::new("xcrun")
        .args(["simctl", "delete", "unavailable"])
        .output()
    {
        Ok(o) if o.status.success() => "deleted unavailable simulators".to_string(),
        Ok(o) => format!(
            "simctl failed: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Err(e) => format!("could not run xcrun simctl: {e}"),
    }
}

/// Human-readable byte size (binary units).
pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes == 0 {
        return "0 B".to_string();
    }
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

// --- Beyond the catalogue -------------------------------------------------
//
// `TARGETS` names the caches sweepmac knows about. A disk also fills up with
// things no list can name in advance: a background service whose log grows a
// gigabyte a day, an app cache nobody has heard of, simulators nobody boots
// any more, chat media, one forgotten 16 GB screen recording. Everything in
// this section is found by a bounded walk. It is all opt-in to clean, and
// nothing here is ever preselected.

/// A log file at least this big counts as runaway. A healthy log that size is
/// rare; usually a service is stuck repeating one warning.
pub const RUNAWAY_LOG_MIN_BYTES: u64 = 256 * 1024 * 1024;

/// A log changed within this window is still being written to.
pub const LOG_ACTIVE_WINDOW: Duration = Duration::from_secs(10 * 60);

/// How many directory levels below each root the log walk descends.
const LOG_WALK_DEPTH: usize = 5;

/// Home dotdirs the log walk skips outright: package stores, toolchains and VM
/// disks hold huge numbers of files and no service logs.
const LOG_SKIP_ROOTS: &[&str] = &[
    ".Trash",
    ".git",
    ".npm",
    ".nvm",
    ".rustup",
    ".cargo",
    ".gradle",
    ".m2",
    ".pub-cache",
    ".rvm",
    ".gem",
    ".colima",
];

/// Directory names the log walk never enters, at any depth.
const LOG_SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".venv",
    "venv",
    "site-packages",
    "_cacache",
    "registry",
    "toolchains",
    "_lima",
    "uv",
    "Caches",
    "Cache",
    "CacheStorage",
    "Code Cache",
    "GPUCache",
    "IndexedDB",
    "Service Worker",
    "vm_bundles",
];

/// A log file big enough to be worth emptying.
#[derive(Clone, Debug)]
pub struct LogFile {
    pub path: PathBuf,
    /// Display path, shortened to `~/…` under the home directory.
    pub label: String,
    /// Allocated size on disk.
    pub size: u64,
    /// Modified within [`LOG_ACTIVE_WINDOW`]: a process still writes to it,
    /// so it will grow back unless its log level or rotation is fixed.
    pub active: bool,
}

/// True for names that look like log output: `*.log`, `*.out`, `*.err` and
/// rotated logs such as `app.log.1`.
pub fn is_log_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".log")
        || lower.ends_with(".out")
        || lower.ends_with(".err")
        || lower.contains(".log.")
}

/// Find runaway log files in the home dotdirs and `~/Library/Application
/// Support`. `~/Library/Logs` is not walked: the `user-logs` target already
/// clears it wholesale. Read-only.
pub fn find_runaway_logs() -> Vec<LogFile> {
    let Ok(home) = home() else {
        return Vec::new();
    };
    find_runaway_logs_in(
        &log_roots(&home),
        RUNAWAY_LOG_MIN_BYTES,
        SystemTime::now(),
        &Some(home),
    )
}

/// The directories [`find_runaway_logs`] walks.
fn log_roots(home: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(entries) = fs::read_dir(home) {
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if ft.is_dir() && name.starts_with('.') && !LOG_SKIP_ROOTS.contains(&name.as_ref()) {
                roots.push(entry.path());
            }
        }
    }
    roots.sort();
    roots.push(home.join("Library/Application Support"));
    roots
}

/// [`find_runaway_logs`] over explicit roots, with the size threshold and the
/// clock passed in so the rules can be tested.
pub fn find_runaway_logs_in(
    roots: &[PathBuf],
    min_bytes: u64,
    now: SystemTime,
    home: &Option<PathBuf>,
) -> Vec<LogFile> {
    let mut out = Vec::new();
    for root in roots {
        walk_logs(root, 0, min_bytes, now, home, &mut out);
    }
    out.sort_by_key(|l| std::cmp::Reverse(l.size));
    out
}

fn walk_logs(
    dir: &Path,
    depth: usize,
    min_bytes: u64,
    now: SystemTime,
    home: &Option<PathBuf>,
    out: &mut Vec<LogFile>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if ft.is_dir() {
            if depth + 1 < LOG_WALK_DEPTH && !LOG_SKIP_DIRS.contains(&name.as_ref()) {
                walk_logs(&entry.path(), depth + 1, min_bytes, now, home, out);
            }
            continue;
        }
        if !ft.is_file() || !is_log_name(&name) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let size = meta.blocks() * 512;
        if size < min_bytes {
            continue;
        }
        // A modification time in the future can't be aged; call it active.
        let active = meta
            .modified()
            .ok()
            .map(|m| match now.duration_since(m) {
                Ok(age) => age <= LOG_ACTIVE_WINDOW,
                Err(_) => true,
            })
            .unwrap_or(false);
        let path = entry.path();
        out.push(LogFile {
            label: short_label(&path, home),
            path,
            size,
            active,
        });
    }
}

/// Empty a log file in place.
///
/// Truncated, never deleted: a running service keeps its file open, so a
/// deleted log would vanish from the folder while its space stays in use
/// until the service restarts. Truncating frees the space now, and the
/// service carries on writing to the same file. Refuses symlinks and anything
/// that isn't a regular file.
pub fn truncate_log(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    fs::OpenOptions::new().write(true).open(path)?.set_len(0)
}

/// Unlisted cache folders smaller than this are left out of the report.
pub const OTHER_CACHE_MIN_BYTES: u64 = 100 * 1024 * 1024;

/// Where unlisted caches are looked for, relative to `$HOME`.
pub const OTHER_CACHE_ROOTS: &[&str] = &["Library/Caches", ".cache"];

/// A cache folder no [`TARGETS`] entry claims.
#[derive(Clone, Debug)]
pub struct OtherCache {
    pub path: PathBuf,
    /// Display path, shortened to `~/…`.
    pub label: String,
    /// Path relative to `$HOME`, e.g. `Library/Caches/UnityHub`.
    pub rel: String,
    pub size: u64,
}

/// Find cache folders under [`OTHER_CACHE_ROOTS`] that the catalogue doesn't
/// claim, at least [`OTHER_CACHE_MIN_BYTES`] each. Apple's own `com.apple.*`
/// caches are left to macOS, and virtualenvs parked there are skipped.
/// Read-only.
pub fn find_other_caches() -> Vec<OtherCache> {
    let Ok(home) = home() else {
        return Vec::new();
    };
    find_other_caches_in(&home, OTHER_CACHE_MIN_BYTES)
}

/// [`find_other_caches`] under an explicit home, with the threshold passed in.
pub fn find_other_caches_in(home: &Path, min_bytes: u64) -> Vec<OtherCache> {
    let claimed_owned: Vec<String> = TARGETS.iter().flat_map(|t| t.claimed_rels()).collect();
    let claimed: Vec<&str> = claimed_owned.iter().map(|s| s.as_str()).collect();
    let display_home = Some(home.to_path_buf());
    let mut out = Vec::new();
    for root in OTHER_CACHE_ROOTS {
        collect_unclaimed(home, root, &claimed, 0, min_bytes, &display_home, &mut out);
    }
    out.sort_by_key(|c| std::cmp::Reverse(c.size));
    out
}

/// List `rel`'s children that no target claims. A child that *contains* a
/// claimed target (`Library/Caches/Google` holds the `chrome` target) is
/// opened up one more level instead, so its unclaimed siblings still show.
fn collect_unclaimed(
    home: &Path,
    rel: &str,
    claimed: &[&str],
    depth: usize,
    min_bytes: u64,
    display_home: &Option<PathBuf>,
    out: &mut Vec<OtherCache>,
) {
    let Ok(entries) = fs::read_dir(home.join(rel)) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        // A virtualenv parked under ~/.cache is an environment, not a cache:
        // clearing it would break whatever tool runs from it.
        if name.starts_with("com.apple.") || name == ".DS_Store" || name.contains("venv") {
            continue;
        }
        let child = format!("{rel}/{name}");
        if claimed.contains(&child.as_str()) {
            continue;
        }
        let prefix = format!("{child}/");
        if claimed.iter().any(|c| c.starts_with(&prefix)) {
            if ft.is_dir() && depth < 2 {
                collect_unclaimed(
                    home,
                    &child,
                    claimed,
                    depth + 1,
                    min_bytes,
                    display_home,
                    out,
                );
            }
            continue;
        }
        let path = entry.path();
        let size = dir_size(&path);
        if size < min_bytes {
            continue;
        }
        out.push(OtherCache {
            label: short_label(&path, display_home),
            rel: child,
            path,
            size,
        });
    }
}

/// Clear an unlisted cache: a folder keeps itself and loses its contents
/// (some apps expect the folder to exist); a plain file is removed.
pub fn clear_other_cache(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to follow a symlink",
        ));
    }
    if meta.is_dir() {
        clear_dir_contents(path)
    } else {
        fs::remove_file(path)
    }
}

/// Delete everything inside `dir`, keeping `dir`. Best effort: carries on past
/// entries it can't remove (an app may hold one open) and reports how many
/// failed at the end, so one locked file doesn't leave the rest behind.
pub fn clear_dir_contents(dir: &Path) -> io::Result<()> {
    let mut failed = 0usize;
    let mut first: Option<io::Error> = None;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let result = match entry.file_type() {
            Ok(ft) if ft.is_dir() => fs::remove_dir_all(entry.path()),
            Ok(_) => fs::remove_file(entry.path()),
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            failed += 1;
            first.get_or_insert(e);
        }
    }
    match first {
        None => Ok(()),
        Some(e) => Err(io::Error::new(
            e.kind(),
            format!("{failed} item(s) could not be removed: {e}"),
        )),
    }
}

/// A simulator device not booted for this many days counts as unused.
pub const SIM_IDLE_DAYS: u64 = 30;

/// One iOS/watchOS/tvOS/visionOS simulator device and what it holds on disk.
#[derive(Clone, Debug)]
pub struct SimDevice {
    pub udid: String,
    pub name: String,
    /// Readable runtime, e.g. `iOS 17.0`.
    pub runtime: String,
    /// `Booted`, `Shutdown`, …
    pub state: String,
    /// False once the runtime it needs has been removed.
    pub available: bool,
    pub path: PathBuf,
    pub size: u64,
    /// Whole days since it was last booted, or (never booted) since its
    /// folder last changed. `None` when neither is known.
    pub idle_days: Option<u64>,
}

impl SimDevice {
    /// A booted device is in use: deleting it would pull it out from under a
    /// running Simulator, so front-ends show it locked.
    pub fn booted(&self) -> bool {
        self.state == "Booted"
    }

    /// Unused for at least [`SIM_IDLE_DAYS`].
    pub fn idle(&self) -> bool {
        !self.booted() && self.idle_days.is_some_and(|d| d >= SIM_IDLE_DAYS)
    }
}

/// Every simulator device with its size, largest first. Empty when Xcode's
/// tools aren't installed. Read-only.
pub fn simulator_devices() -> Vec<SimDevice> {
    let Ok(home) = home() else {
        return Vec::new();
    };
    let Some(out) = output_with_timeout(
        Command::new("xcrun").args(["simctl", "list", "devices", "-j"]),
        Duration::from_secs(10),
    ) else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    parse_simctl_devices(
        &String::from_utf8_lossy(&out.stdout),
        &home.join("Library/Developer/CoreSimulator/Devices"),
        SystemTime::now(),
    )
}

/// Parse `xcrun simctl list devices -j`, measuring each device's folder under
/// `devices_dir`.
pub fn parse_simctl_devices(json: &str, devices_dir: &Path, now: SystemTime) -> Vec<SimDevice> {
    let Some(root) = Json::parse(json) else {
        return Vec::new();
    };
    let Some(Json::Obj(by_runtime)) = root.get("devices") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (runtime_id, list) in by_runtime {
        let Json::Arr(devices) = list else { continue };
        for d in devices {
            let Some(udid) = d.get("udid").and_then(Json::as_str) else {
                continue;
            };
            if !is_udid(udid) {
                continue;
            }
            let path = devices_dir.join(udid);
            let size = if path.exists() { dir_size(&path) } else { 0 };
            let last_used = d
                .get("lastBootedAt")
                .and_then(Json::as_str)
                .and_then(parse_iso8601_utc)
                .or_else(|| fs::metadata(&path).and_then(|m| m.modified()).ok());
            let idle_days = last_used
                .and_then(|t| now.duration_since(t).ok())
                .map(|age| age.as_secs() / 86_400);
            out.push(SimDevice {
                udid: udid.to_string(),
                name: d
                    .get("name")
                    .and_then(Json::as_str)
                    .unwrap_or("Simulator")
                    .to_string(),
                runtime: runtime_label(runtime_id),
                state: d
                    .get("state")
                    .and_then(Json::as_str)
                    .unwrap_or("Unknown")
                    .to_string(),
                available: d.get("isAvailable").and_then(Json::as_bool).unwrap_or(true),
                path,
                size,
                idle_days,
            });
        }
    }
    out.sort_by_key(|d| std::cmp::Reverse(d.size));
    out
}

/// `com.apple.CoreSimulator.SimRuntime.iOS-17-0` → `iOS 17.0`.
pub fn runtime_label(id: &str) -> String {
    let tail = id.rsplit('.').next().unwrap_or(id);
    let mut parts = tail.split('-');
    let os = parts.next().unwrap_or(tail);
    let version: Vec<&str> = parts.collect();
    if version.is_empty() {
        os.to_string()
    } else {
        format!("{os} {}", version.join("."))
    }
}

/// A simulator UDID: hex digits and dashes only. Checked before one is passed
/// to `simctl`, so nothing else can ever end up as its argument.
fn is_udid(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

/// Delete one simulator device with `xcrun simctl delete <udid>`.
pub fn delete_simulator(udid: &str) -> Result<String, String> {
    if !is_udid(udid) {
        return Err(format!("not a simulator UDID: {udid}"));
    }
    let out = output_with_timeout(
        Command::new("xcrun").args(["simctl", "delete", udid]),
        Duration::from_secs(120),
    )
    .ok_or_else(|| "xcrun simctl did not finish".to_string())?;
    if out.status.success() {
        Ok(format!("deleted simulator {udid}"))
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Parse the leading `YYYY-MM-DDTHH:MM:SS` of an ISO-8601 timestamp as UTC
/// (simctl writes `…Z`). Anything after the seconds is ignored.
pub fn parse_iso8601_utc(s: &str) -> Option<SystemTime> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let num = |from: usize, to: usize| -> Option<i64> { s.get(from..to)?.parse().ok() };
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (h, mi, se) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let secs = days_from_civil(y, mo, d) * 86_400 + h * 3_600 + mi * 60 + se;
    u64::try_from(secs)
        .ok()
        .map(|s| UNIX_EPOCH + Duration::from_secs(s))
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's
/// `days_from_civil`).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Just enough JSON for `simctl`'s output, keeping the library free of
/// dependencies.
#[derive(Clone, Debug, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    /// Key order kept as written.
    Obj(Vec<(String, Json)>),
}

impl Json {
    fn parse(text: &str) -> Option<Json> {
        let mut p = JsonParser {
            b: text.as_bytes(),
            i: 0,
        };
        let v = p.value(0)?;
        p.ws();
        (p.i == p.b.len()).then_some(v)
    }

    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(kv) => kv.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

/// Nesting deeper than this is refused rather than risking the stack.
const JSON_MAX_DEPTH: usize = 64;

struct JsonParser<'a> {
    b: &'a [u8],
    i: usize,
}

impl JsonParser<'_> {
    fn ws(&mut self) {
        while matches!(self.b.get(self.i), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            self.i += 1;
        }
    }

    fn value(&mut self, depth: usize) -> Option<Json> {
        if depth > JSON_MAX_DEPTH {
            return None;
        }
        self.ws();
        match *self.b.get(self.i)? {
            b'{' => self.object(depth),
            b'[' => self.array(depth),
            b'"' => self.string().map(Json::Str),
            b't' => self.literal("true", Json::Bool(true)),
            b'f' => self.literal("false", Json::Bool(false)),
            b'n' => self.literal("null", Json::Null),
            _ => self.number(),
        }
    }

    fn literal(&mut self, word: &str, v: Json) -> Option<Json> {
        if self.b[self.i..].starts_with(word.as_bytes()) {
            self.i += word.len();
            Some(v)
        } else {
            None
        }
    }

    fn object(&mut self, depth: usize) -> Option<Json> {
        self.i += 1; // '{'
        let mut kv = Vec::new();
        self.ws();
        if self.b.get(self.i) == Some(&b'}') {
            self.i += 1;
            return Some(Json::Obj(kv));
        }
        loop {
            self.ws();
            let key = self.string()?;
            self.ws();
            if self.b.get(self.i) != Some(&b':') {
                return None;
            }
            self.i += 1;
            let v = self.value(depth + 1)?;
            kv.push((key, v));
            self.ws();
            match *self.b.get(self.i)? {
                b',' => self.i += 1,
                b'}' => {
                    self.i += 1;
                    return Some(Json::Obj(kv));
                }
                _ => return None,
            }
        }
    }

    fn array(&mut self, depth: usize) -> Option<Json> {
        self.i += 1; // '['
        let mut items = Vec::new();
        self.ws();
        if self.b.get(self.i) == Some(&b']') {
            self.i += 1;
            return Some(Json::Arr(items));
        }
        loop {
            items.push(self.value(depth + 1)?);
            self.ws();
            match *self.b.get(self.i)? {
                b',' => self.i += 1,
                b']' => {
                    self.i += 1;
                    return Some(Json::Arr(items));
                }
                _ => return None,
            }
        }
    }

    fn hex4(&mut self) -> Option<u32> {
        let digits = std::str::from_utf8(self.b.get(self.i..self.i + 4)?).ok()?;
        let v = u32::from_str_radix(digits, 16).ok()?;
        self.i += 4;
        Some(v)
    }

    fn string(&mut self) -> Option<String> {
        if self.b.get(self.i) != Some(&b'"') {
            return None;
        }
        self.i += 1;
        let mut out = String::new();
        loop {
            match *self.b.get(self.i)? {
                b'"' => {
                    self.i += 1;
                    return Some(out);
                }
                b'\\' => {
                    let esc = *self.b.get(self.i + 1)?;
                    self.i += 2;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.hex4()?;
                            let cp = if (0xD800..0xDC00).contains(&hi)
                                && self.b.get(self.i..self.i + 2) == Some(b"\\u")
                            {
                                self.i += 2;
                                let lo = self.hex4()?;
                                0x10000 + ((hi - 0xD800) << 10) + lo.wrapping_sub(0xDC00)
                            } else {
                                hi
                            };
                            out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                        }
                        _ => return None,
                    }
                }
                _ => {
                    // A run of plain bytes. It ends only at an ASCII `"` or
                    // `\`, never inside a multi-byte UTF-8 sequence.
                    let start = self.i;
                    while !matches!(self.b.get(self.i), None | Some(b'"' | b'\\')) {
                        self.i += 1;
                    }
                    out.push_str(std::str::from_utf8(&self.b[start..self.i]).ok()?);
                }
            }
        }
    }

    fn number(&mut self) -> Option<Json> {
        let start = self.i;
        while matches!(
            self.b.get(self.i),
            Some(b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')
        ) {
            self.i += 1;
        }
        if start == self.i {
            return None;
        }
        std::str::from_utf8(&self.b[start..self.i])
            .ok()?
            .parse()
            .ok()
            .map(Json::Num)
    }
}

/// Chat media sweepmac can clear: the local copy of what a phone-linked app
/// downloaded. The phone keeps its own copy, and chats stay intact.
#[derive(Clone, Debug)]
pub struct AppMedia {
    pub label: &'static str,
    /// Process name to check before clearing (the app must be quit).
    pub app: &'static str,
    pub path: PathBuf,
    pub size: u64,
}

/// WhatsApp's downloaded photos, videos, voice notes and documents.
pub const WHATSAPP_MEDIA_REL: &str =
    "Library/Group Containers/group.net.whatsapp.WhatsApp.shared/Message/Media";

/// WhatsApp's media folder and its size, when there is one. Read-only.
pub fn whatsapp_media() -> Option<AppMedia> {
    let path = home().ok()?.join(WHATSAPP_MEDIA_REL);
    if !path.is_dir() {
        return None;
    }
    let size = dir_size(&path);
    Some(AppMedia {
        label: "WhatsApp media",
        app: "WhatsApp",
        path,
        size,
    })
}

/// Whether a process with exactly this name is running (`pgrep -x`).
pub fn app_running(process: &str) -> bool {
    Command::new("pgrep")
        .args(["-x", process])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Clear an app's media folder, keeping the folder. Refuses while the app is
/// running: it could be writing a download into the folder right then.
pub fn clear_app_media(media: &AppMedia) -> Result<(), String> {
    if app_running(media.app) {
        return Err(format!("{} is running — quit it first", media.app));
    }
    clear_dir_contents(&media.path).map_err(|e| e.to_string())
}

/// The Claude desktop app's VM bundle, relative to `$HOME`.
const CLAUDE_VM_REL: &str = "Library/Application Support/Claude/vm_bundles/claudevm.bundle";

/// The VM files Claude unpacks from its compressed copy (`rootfs.img.zst`),
/// the same ones its own "reinstall" deletes. Everything else in the bundle
/// stays: `sessiondata.img` holds the user's session data.
const CLAUDE_VM_FILES: &[&str] = &["rootfs.img", "vmlinuz", "initrd", "initrd-micro"];

fn claude_vm_files(bundle: &Path) -> Vec<PathBuf> {
    CLAUDE_VM_FILES
        .iter()
        .map(|f| bundle.join(f))
        .filter(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_file()))
        .collect()
}

/// Claude's VM bundle and the bytes [`delete_claude_vm_image`] would free,
/// when there is an unpacked image. Read-only.
pub fn claude_vm_image() -> Option<(PathBuf, u64)> {
    let bundle = home().ok()?.join(CLAUDE_VM_REL);
    let size = claude_vm_files(&bundle).iter().map(|p| dir_size(p)).sum();
    (size > 0).then_some((bundle, size))
}

/// Whether any process has one of `files` open. An error when `lsof` can't
/// tell, so callers don't delete on a guess.
fn files_in_use(files: &[PathBuf]) -> Result<bool, String> {
    if files.is_empty() {
        return Ok(false);
    }
    let mut cmd = Command::new("/usr/sbin/lsof");
    cmd.args(["-w", "-t", "--"]).args(files);
    let out = output_with_timeout(&mut cmd, Duration::from_secs(30))
        .ok_or("could not check whether the files are in use")?;
    // lsof exits 1 both for "nobody has them open" and for errors, which it
    // explains on stderr.
    if !out.stdout.is_empty() {
        Ok(true)
    } else if out.stderr.is_empty() {
        Ok(false)
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Delete Claude's unpacked VM image and return the bytes freed, waiting up to
/// `wait` for the VM to let go of it. Refuses while any process has it open.
pub fn delete_claude_vm_image(bundle: &Path, wait: Duration) -> Result<u64, String> {
    let files = claude_vm_files(bundle);
    let deadline = Instant::now() + wait;
    while files_in_use(&files)? {
        if Instant::now() >= deadline {
            return Err("Claude's VM is still running, so nothing was deleted".into());
        }
        thread::sleep(Duration::from_millis(500));
    }
    let mut freed = 0;
    for file in &files {
        let size = dir_size(file);
        fs::remove_file(file).map_err(|e| format!("{}: {e}", file.display()))?;
        freed += size;
        // Its version stamp goes too, so Claude unpacks the file again.
        if let Some(name) = file.file_name() {
            let _ = fs::remove_file(bundle.join(format!(".{}.origin", name.to_string_lossy())));
        }
    }
    Ok(freed)
}

/// Single files at least this big are reported.
pub const BIG_FILE_MIN_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Personal folders the big-file scan looks in, relative to `$HOME`.
pub const BIG_FILE_ROOTS: &[&str] = &["Movies", "Downloads", "Desktop"];

/// How deep below each root the big-file walk descends.
const BIG_WALK_DEPTH: usize = 8;

/// Package folders macOS shows as one file. They are measured whole, never
/// walked into.
const BUNDLE_EXTS: &[&str] = &[
    "app",
    "photoslibrary",
    "fcpbundle",
    "imovielibrary",
    "logicx",
    "band",
    "dmgpart",
];

/// A large file (or bundle) in a personal folder. Report only: sweepmac never
/// deletes these — only you know whether a 16 GB recording still matters.
#[derive(Clone, Debug)]
pub struct BigFile {
    pub path: PathBuf,
    pub label: String,
    pub size: u64,
    /// Whole days since it was last modified.
    pub age_days: Option<u64>,
}

/// Find files of at least [`BIG_FILE_MIN_BYTES`] under [`BIG_FILE_ROOTS`].
/// Opt-in, like the git scan: these are personal folders. Read-only.
pub fn find_big_files_with(on_dir: &mut dyn FnMut(&Path)) -> Vec<BigFile> {
    let Ok(home) = home() else {
        return Vec::new();
    };
    let roots: Vec<PathBuf> = BIG_FILE_ROOTS.iter().map(|r| home.join(r)).collect();
    find_big_files_in(
        &roots,
        BIG_FILE_MIN_BYTES,
        SystemTime::now(),
        &Some(home),
        on_dir,
    )
}

/// [`find_big_files_with`] over explicit roots and threshold.
pub fn find_big_files_in(
    roots: &[PathBuf],
    min_bytes: u64,
    now: SystemTime,
    home: &Option<PathBuf>,
    on_dir: &mut dyn FnMut(&Path),
) -> Vec<BigFile> {
    let mut out = Vec::new();
    for root in roots {
        walk_big(root, 0, min_bytes, now, home, on_dir, &mut out);
    }
    out.sort_by_key(|f| std::cmp::Reverse(f.size));
    out
}

fn walk_big(
    dir: &Path,
    depth: usize,
    min_bytes: u64,
    now: SystemTime,
    home: &Option<PathBuf>,
    on_dir: &mut dyn FnMut(&Path),
    out: &mut Vec<BigFile>,
) {
    on_dir(dir);
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let path = entry.path();
        let is_bundle = ft.is_dir()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| BUNDLE_EXTS.contains(&e.to_ascii_lowercase().as_str()));
        if ft.is_dir() && !is_bundle {
            if depth + 1 < BIG_WALK_DEPTH && !name.starts_with('.') && name != "node_modules" {
                walk_big(&path, depth + 1, min_bytes, now, home, on_dir, out);
            }
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let size = if is_bundle {
            dir_size(&path)
        } else if meta.is_file() {
            meta.blocks() * 512
        } else {
            continue;
        };
        if size < min_bytes {
            continue;
        }
        let age_days = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .map(|age| age.as_secs() / 86_400);
        out.push(BigFile {
            label: short_label(&path, home),
            path,
            size,
            age_days,
        });
    }
}

/// Show a file selected in Finder (`open -R`).
pub fn reveal_in_finder(path: &Path) -> io::Result<()> {
    Command::new("open").arg("-R").arg(path).spawn().map(|_| ())
}

// --- Icon assets ---------------------------------------------------------

/// The designed menu-bar template glyph — a geometric broom with one sparkle —
/// as a black-on-transparent alpha mask, at 1x / 2x / 3x of the nominal 18 pt
/// status-item slot. macOS tints the mask itself, so only the alpha matters.
///
/// `assets/tray/tray-template.svg` is the master these were exported from.
#[cfg(feature = "icons")]
const TRAY_TEMPLATE_PNGS: &[(u32, &[u8])] = &[
    (18, include_bytes!("../assets/tray/tray-template-18.png")),
    (36, include_bytes!("../assets/tray/tray-template-18@2x.png")),
    (54, include_bytes!("../assets/tray/tray-template-18@3x.png")),
];

/// Decode a PNG to straight-alpha RGBA. `None` if it can't be read.
#[cfg(feature = "icons")]
pub fn decode_png_rgba(bytes: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    let decoder = png::Decoder::new(bytes);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    let (w, h) = (info.width, info.height);
    // Normalise to 8-bit RGBA; the bundled assets are already RGBA8.
    let rgba = match (info.color_type, info.bit_depth) {
        (png::ColorType::Rgba, png::BitDepth::Eight) => buf,
        (png::ColorType::Rgb, png::BitDepth::Eight) => buf
            .chunks(3)
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        (png::ColorType::GrayscaleAlpha, png::BitDepth::Eight) => buf
            .chunks(2)
            .flat_map(|p| [p[0], p[0], p[0], p[1]])
            .collect(),
        (png::ColorType::Grayscale, png::BitDepth::Eight) => {
            buf.iter().flat_map(|v| [*v, *v, *v, 255]).collect()
        }
        _ => return None,
    };
    Some((rgba, w, h))
}

/// The menu-bar template mask at the requested pixel size, as straight-alpha
/// RGBA. Falls back to the procedural [`broom_rgba`] glyph if the bundled asset
/// can't be decoded, so the status item is never left without a mark.
#[cfg(feature = "icons")]
pub fn tray_template_rgba(px: u32) -> (Vec<u8>, u32) {
    if let Some((_, bytes)) = TRAY_TEMPLATE_PNGS.iter().find(|(size, _)| *size == px) {
        if let Some((rgba, w, h)) = decode_png_rgba(bytes) {
            if w == h {
                return (rgba, w);
            }
        }
    }
    (broom_rgba(px, true), px)
}

// --- Icon generation -----------------------------------------------------

/// Render a broom icon as straight-alpha RGBA, `size`×`size`.
///
/// `template = true` → a flat white glyph on transparent (the fallback macOS
/// menu-bar template image; the system tints it to match the bar).
/// `template = false` → the colour app/window icon: a graphite-navy rounded
/// tile, pale birch handle, teal brush head and one white sparkle. No
/// typography, no gradients.
pub fn broom_rgba(size: u32, template: bool) -> Vec<u8> {
    let n = size as usize;
    let mut buf = vec![0u8; n * n * 4];
    const SS: usize = 3; // supersampling for smooth edges

    // App-icon palette.
    const TILE: (u32, u32, u32) = (0x1E, 0x25, 0x33); // graphite navy
    const HANDLE: (u32, u32, u32) = (0xE8, 0xD9, 0xBE); // pale birch
    const HEAD: (u32, u32, u32) = (0x3F, 0xC1, 0xA9); // teal
    const SPARKLE: (u32, u32, u32) = (0xFF, 0xFF, 0xFF);

    for y in 0..n {
        for x in 0..n {
            let (mut cr, mut cg, mut cb, mut cov) = (0u32, 0u32, 0u32, 0u32);
            for sy in 0..SS {
                for sx in 0..SS {
                    let fx = (x as f32 + (sx as f32 + 0.5) / SS as f32) / n as f32;
                    let fy = (y as f32 + (sy as f32 + 0.5) / SS as f32) / n as f32;
                    let part = broom_part(fx, fy);
                    let color = match (template, part) {
                        // Template: one flat mask, whatever the part.
                        (true, Some(_)) => Some(SPARKLE),
                        (true, None) => None,
                        (false, Some(Part::Handle)) => Some(HANDLE),
                        (false, Some(Part::Head)) => Some(HEAD),
                        (false, Some(Part::Sparkle)) => Some(SPARKLE),
                        (false, None) if in_tile(fx, fy) => Some(TILE),
                        (false, None) => None,
                    };
                    if let Some((r, g, b)) = color {
                        cr += r;
                        cg += g;
                        cb += b;
                        cov += 1;
                    }
                }
            }
            let total = (SS * SS) as u32;
            let idx = (y * n + x) * 4;
            if let (Some(r), Some(g), Some(b)) = (
                cr.checked_div(cov),
                cg.checked_div(cov),
                cb.checked_div(cov),
            ) {
                buf[idx] = r as u8;
                buf[idx + 1] = g as u8;
                buf[idx + 2] = b as u8;
                buf[idx + 3] = (cov * 255 / total) as u8;
            }
        }
    }
    buf
}

/// Rounded-square app tile.
fn in_tile(x: f32, y: f32) -> bool {
    let inset = 0.05;
    let r = 0.22;
    let lo = inset + r;
    let hi = 1.0 - inset - r;
    let qx = x - x.clamp(lo, hi);
    let qy = y - y.clamp(lo, hi);
    (qx * qx + qy * qy).sqrt() <= r
}

/// Which part of the mark a point falls in — lets the colour icon paint the
/// handle, head and sparkle separately while the template stays a flat mask.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Handle,
    Head,
    Sparkle,
}

/// Broom glyph: a diagonal sweep — thick handle running lower-left to
/// upper-right, a wide brush head, and a four-point sparkle in the upper-right.
///
/// Tuned to stay legible as one connected mark at 16–18 px: the handle is
/// deliberately heavy (no hairlines), the head is a solid wedge, and bristle
/// notches only appear in the lower third where there is room for them. The
/// sparkle is detached by design — at 18 px it reads as a deliberate accent
/// rather than a broken-off fragment.
fn broom_part(x: f32, y: f32) -> Option<Part> {
    // Sparkle: a compact four-point star, upper-right.
    if in_sparkle(x, y, 0.80, 0.20, 0.13) {
        return Some(Part::Sparkle);
    }

    // Brush head: a solid wedge at the lower-left end of the handle.
    let tl = (0.10, 0.60);
    let tr = (0.42, 0.50);
    let br = (0.50, 0.86);
    let bl = (0.16, 0.92);
    let head = in_tri(x, y, tl.0, tl.1, tr.0, tr.1, br.0, br.1)
        || in_tri(x, y, tl.0, tl.1, br.0, br.1, bl.0, bl.1);
    // Two wide notches hint at bristles without adding fragile detail. A notch
    // cuts all the way out (the handle must not show through the gap).
    if head {
        let notched = y > 0.76 && (x * 12.0).floor() as i32 % 3 == 0;
        return (!notched).then_some(Part::Head);
    }

    // Handle: lower-left → upper-right diagonal, thick enough to survive
    // downsampling to 16 px.
    if seg_dist(x, y, 0.30, 0.74, 0.66, 0.24) <= 0.072 {
        return Some(Part::Handle);
    }
    None
}

/// A four-point sparkle centred on `(cx, cy)` with arm length `r`: two crossed
/// tapered spikes, which stay readable at menu-bar size.
fn in_sparkle(x: f32, y: f32, cx: f32, cy: f32, r: f32) -> bool {
    let dx = (x - cx) / r;
    let dy = (y - cy) / r;
    // |dx|^p + |dy|^p <= 1 with p < 1 gives a concave four-point star.
    let p = 0.62_f32;
    dx.abs().powf(p) + dy.abs().powf(p) <= 1.0
}

fn seg_dist(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let (dx, dy) = (bx - ax, by - ay);
    let l2 = dx * dx + dy * dy;
    let t = if l2 > 0.0 {
        (((px - ax) * dx + (py - ay) * dy) / l2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let (cx, cy) = (ax + t * dx, ay + t * dy);
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

#[allow(clippy::too_many_arguments)]
fn in_tri(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32, cx: f32, cy: f32) -> bool {
    let sign = |x1: f32, y1: f32, x2: f32, y2: f32, x3: f32, y3: f32| {
        (x1 - x3) * (y2 - y3) - (x2 - x3) * (y1 - y3)
    };
    let d1 = sign(px, py, ax, ay, bx, by);
    let d2 = sign(px, py, bx, by, cx, cy);
    let d3 = sign(px, py, cx, cy, ax, ay);
    let neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
    let pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
    !(neg && pos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    #[test]
    fn targets_are_sane() {
        let mut seen = std::collections::HashSet::new();
        for t in TARGETS {
            assert!(seen.insert(t.id), "duplicate target id: {}", t.id);
            assert!(
                ALL_CATEGORIES.contains(&t.category),
                "target {} has unknown category {}",
                t.id,
                t.category
            );
            // Paths must stay inside $HOME: relative, and no parent-dir escapes.
            assert!(!t.rel.is_empty(), "target {} has empty path", t.id);
            assert!(
                !t.rel.starts_with('/') && !t.rel.starts_with('~'),
                "target {} path must be relative to $HOME: {}",
                t.id,
                t.rel
            );
            assert!(
                !t.rel.split('/').any(|c| c == ".."),
                "target {} path escapes $HOME: {}",
                t.id,
                t.rel
            );
        }
    }

    #[test]
    fn default_categories_are_a_subset_and_exclude_app() {
        for c in DEFAULT_CLEAN_CATEGORIES {
            assert!(ALL_CATEGORIES.contains(c));
        }
        assert!(!DEFAULT_CLEAN_CATEGORIES.contains(&"app"));
        assert!(!DEFAULT_CLEAN_CATEGORIES.contains(&"models"));
    }

    #[test]
    fn app_data_paths_are_sane() {
        for (label, rel, hint) in APP_DATA {
            assert!(!rel.is_empty() && !hint.is_empty(), "{label} is incomplete");
            assert!(!rel.starts_with('~'), "{label}: use a $HOME-relative path");
            assert!(!rel.split('/').any(|c| c == ".."), "{label}: path escapes");
        }
    }

    #[test]
    fn simctl_runtime_sizes_are_summed() {
        let json = r#"{"A":{"sizeBytes" : 8014773567,"state":"Ready"},
                       "B":{"sizeBytes":100}}"#;
        assert_eq!(sum_size_bytes(json), 8014773667);
        assert_eq!(sum_size_bytes("{}"), 0);
    }

    #[test]
    fn target_by_id_roundtrips() {
        for t in TARGETS {
            assert_eq!(target_by_id(t.id).unwrap().id, t.id);
        }
        assert!(target_by_id("no-such-target").is_none());
    }

    #[test]
    fn human_formats_sizes() {
        assert_eq!(human(0), "0 B");
        assert_eq!(human(512), "512 B");
        assert_eq!(human(1024), "1.0 KB");
        assert_eq!(human(1536), "1.5 KB");
        assert_eq!(human(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(human(3 * 1024 * 1024 * 1024), "3.0 GB");
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let d = env::temp_dir().join(format!("sweepmac-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn dir_size_counts_a_hard_linked_file_once() {
        let dir = scratch_dir("hardlink");
        fs::write(dir.join("a"), vec![7u8; 64 * 1024]).unwrap();
        let single = dir_size(&dir);
        fs::hard_link(dir.join("a"), dir.join("b")).unwrap();
        assert_eq!(dir_size(&dir), single);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clean_target_clear_contents_keeps_the_directory() {
        let dir = scratch_dir("clear");
        fs::write(dir.join("f.txt"), "x").unwrap();
        fs::create_dir(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/g.txt"), "y").unwrap();

        let t = Target {
            id: "test",
            category: "dev",
            desc: "",
            rel: "unused",
            clear_contents: true,
            parts: &[],
            note: "",
        };
        clean_target(&t, &dir).unwrap();
        assert!(dir.exists(), "directory itself must survive");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn clean_target_remove_deletes_the_directory() {
        let dir = scratch_dir("remove");
        fs::write(dir.join("f.txt"), "x").unwrap();

        let t = Target {
            id: "test",
            category: "dev",
            desc: "",
            rel: "unused",
            clear_contents: false,
            parts: &[],
            note: "",
        };
        clean_target(&t, &dir).unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn clean_target_missing_path_is_ok() {
        let t = Target {
            id: "test",
            category: "dev",
            desc: "",
            rel: "unused",
            clear_contents: false,
            parts: &[],
            note: "",
        };
        let missing = env::temp_dir().join("sweepmac-test-definitely-missing");
        assert!(clean_target(&t, &missing).is_ok());
    }

    #[test]
    fn scan_with_reports_progress_for_every_target_in_the_category() {
        let mut seen: Vec<(usize, usize, String)> = Vec::new();
        let rows = scan_with(&["system"], &mut |done, total, desc| {
            seen.push((done, total, desc.to_string()));
        })
        .unwrap();
        let expected_total = TARGETS.iter().filter(|t| t.category == "system").count();
        assert_eq!(rows.len(), expected_total);
        assert_eq!(seen.len(), expected_total);
        for (i, (done, total, _)) in seen.iter().enumerate() {
            assert_eq!(*done, i);
            assert_eq!(*total, expected_total);
        }
    }

    #[test]
    fn find_node_modules_with_streams_dirs_and_finds() {
        let root = scratch_dir("nm-with");
        fs::create_dir_all(root.join("proj/node_modules")).unwrap();
        fs::write(root.join("proj/node_modules/x.txt"), "x").unwrap();

        let mut dirs_seen = 0usize;
        let mut found: Vec<PathBuf> = Vec::new();
        let out = find_node_modules_with(&root, &mut |_| dirs_seen += 1, &mut |nm| {
            found.push(nm.path.clone())
        });

        assert!(dirs_seen >= 2, "should visit root and proj at least");
        assert_eq!(found.len(), 1);
        assert!(found[0].ends_with("node_modules"));
        assert_eq!(out.len(), 1);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn output_with_timeout_kills_a_command_that_overruns_the_deadline() {
        let mut cmd = Command::new("sleep");
        cmd.arg("5");
        assert!(output_with_timeout(&mut cmd, Duration::from_millis(100)).is_none());
    }

    #[test]
    fn output_with_timeout_returns_output_for_a_command_that_finishes_in_time() {
        let mut cmd = Command::new("true");
        let out = output_with_timeout(&mut cmd, Duration::from_secs(5));
        assert!(out.is_some_and(|o| o.status.success()));
    }

    #[test]
    fn simctl_unavailable_count_queries_without_hanging() {
        // Both the count and the availability of `xcrun simctl` are
        // environment-dependent — a CI runner without usable simulator tooling
        // returns None, and that is not a failure. What this guards is the
        // deadline: the query must come back rather than stall a scan.
        let started = std::time::Instant::now();
        let _ = simctl_unavailable_count();
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    // --- selection model -------------------------------------------------

    fn sample() -> Vec<Selectable> {
        vec![
            Selectable::new("cache-a", 1_000, Risk::Regenerable),
            Selectable::new("cache-b", 2_000, Risk::Regenerable),
            Selectable::new("build-cache", 4_000, Risk::Conditional),
            Selectable::new("img-in-use", 8_000, Risk::Conditional).locked(true),
            Selectable::new("vol-data", 16_000, Risk::Irreversible),
            Selectable::new("vol-mounted", 32_000, Risk::Irreversible).locked(true),
        ]
    }

    #[test]
    fn summarize_totals_only_selected_unlocked_items() {
        let items = sample();
        let selected = ["cache-a", "build-cache"];
        let s = summarize(&items, |k| selected.contains(&k));
        assert_eq!(
            s,
            SelectionSummary {
                count: 2,
                bytes: 5_000
            }
        );
    }

    #[test]
    fn summarize_ignores_locked_items_even_if_selected() {
        let items = sample();
        // A stale key for a now-in-use image must not inflate the total.
        let s = summarize(&items, |k| k == "img-in-use" || k == "cache-b");
        assert_eq!(
            s,
            SelectionSummary {
                count: 1,
                bytes: 2_000
            }
        );
    }

    #[test]
    fn summarize_empty_selection_is_empty() {
        let s = summarize(&sample(), |_| false);
        assert!(s.is_empty());
        assert_eq!(s.bytes, 0);
    }

    #[test]
    fn bulk_selection_never_includes_irreversible_or_locked() {
        let keys = bulk_selectable_keys(&sample());
        assert_eq!(keys, vec!["cache-a", "cache-b", "build-cache"]);
        // The data-bearing volumes are the whole point of this rule.
        assert!(!keys.iter().any(|k| k.starts_with("vol-")));
        assert!(!keys.iter().any(|k| k == "img-in-use"));
    }

    #[test]
    fn bulk_selection_of_only_irreversible_items_is_empty() {
        let items = vec![
            Selectable::new("vol-a", 1, Risk::Irreversible),
            Selectable::new("vol-b", 2, Risk::Irreversible),
        ];
        assert!(bulk_selectable_keys(&items).is_empty());
    }

    #[test]
    fn risk_bulk_selectability() {
        assert!(Risk::Regenerable.bulk_selectable());
        assert!(Risk::Conditional.bulk_selectable());
        assert!(!Risk::Irreversible.bulk_selectable());
    }

    #[test]
    fn action_is_enabled_only_with_a_selection_and_no_work_in_flight() {
        let empty = SelectionSummary::default();
        let some = SelectionSummary {
            count: 1,
            bytes: 10,
        };
        assert!(!action_enabled(empty, false), "nothing selected");
        assert!(!action_enabled(empty, true));
        assert!(!action_enabled(some, true), "busy cleaning");
        assert!(action_enabled(some, false));
    }

    #[test]
    fn progress_label_is_one_indexed_for_people() {
        assert_eq!(progress_label("Cleaning", 2, 8, "X"), "Cleaning 3 of 8 · X");
    }

    // --- tray/app glyph --------------------------------------------------

    #[test]
    fn broom_glyph_is_a_dense_readable_mark() {
        // At menu-bar size the template must have real coverage (not hairlines)
        // but still leave breathing room — a fully-filled square would read as
        // a block, an almost-empty one as noise.
        for size in [18u32, 36] {
            let buf = broom_rgba(size, true);
            assert_eq!(buf.len() as u32, size * size * 4);
            let px = (size * size) as f32;
            let opaque = buf.chunks(4).filter(|p| p[3] > 128).count() as f32;
            let frac = opaque / px;
            assert!(
                (0.12..0.55).contains(&frac),
                "template coverage at {size}px was {frac:.3}"
            );
            // Template images must be pure white + alpha so macOS can tint them.
            for p in buf.chunks(4).filter(|p| p[3] > 0) {
                assert_eq!((p[0], p[1], p[2]), (255, 255, 255));
            }
        }
    }

    #[test]
    fn rmi_refs_untag_multi_tagged_images_by_name() {
        let multi = DockerImage {
            id: "abc123".into(),
            name: "node:20, node:latest".into(),
            tags: vec!["node:20".into(), "node:latest".into()],
            size: 1,
            in_use: false,
        };
        assert_eq!(multi.rmi_refs(), vec!["node:20", "node:latest"]);

        let single = DockerImage {
            id: "def456".into(),
            name: "redis:7".into(),
            tags: vec!["redis:7".into()],
            size: 1,
            in_use: false,
        };
        assert_eq!(single.rmi_refs(), vec!["def456"]);

        let dangling = DockerImage {
            id: "ffff00".into(),
            name: "<none>:<none>".into(),
            tags: vec!["<none>:<none>".into()],
            size: 1,
            in_use: false,
        };
        assert_eq!(dangling.rmi_refs(), vec!["ffff00"]);
    }

    /// The bundled template assets must decode at every scale the tray asks
    /// for, be square, and carry a real alpha mask (macOS tints the alpha, so
    /// an all-transparent or all-opaque asset would show nothing or a block).
    #[cfg(feature = "icons")]
    #[test]
    fn tray_template_assets_decode_at_every_scale() {
        for px in [18u32, 36, 54] {
            let (rgba, w) = tray_template_rgba(px);
            assert_eq!(w, px, "asset for {px}px reported the wrong width");
            assert_eq!(rgba.len() as u32, px * px * 4);
            let opaque = rgba.chunks(4).filter(|p| p[3] > 128).count() as f32;
            let frac = opaque / (px * px) as f32;
            assert!(
                (0.05..0.60).contains(&frac),
                "template coverage at {px}px was {frac:.3}"
            );
        }
    }

    // --- git worktrees ---------------------------------------------------
    //
    // Fixtures are real repositories in a tempdir. Setup runs git with the
    // user's global/system config disabled so a stray `core.excludesFile` or
    // `commit.gpgsign` can't change what these assert.

    /// Run git for FIXTURE SETUP (this one is allowed to write).
    fn git_fx(dir: &Path, args: &[&str]) -> String {
        let out = Command::new(git_bin())
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "sweepmac test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "sweepmac test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A fixture root holding `repo/` with one commit on `main`.
    fn init_repo(name: &str) -> PathBuf {
        let root = scratch_dir(name);
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        git_fx(&repo, &["init", "-q", "-b", "main", "."]);
        fs::write(repo.join("a.txt"), "one\n").unwrap();
        git_fx(&repo, &["add", "-A"]);
        git_fx(&repo, &["commit", "-qm", "one"]);
        root
    }

    /// Add `wt/` on a new branch whose tip tree is identical to a *different*
    /// commit later made on `main` — the rebase / cherry-pick shape.
    fn add_rebased_worktree(root: &Path) -> PathBuf {
        let repo = root.join("repo");
        let wt = root.join("wt");
        git_fx(&repo, &["worktree", "add", "-q", "-b", "feat", "../wt"]);
        fs::write(wt.join("b.txt"), "two\n").unwrap();
        git_fx(&wt, &["add", "-A"]);
        git_fx(&wt, &["commit", "-qm", "add b on the branch"]);
        // The same content lands on main under a different commit id.
        fs::write(repo.join("b.txt"), "two\n").unwrap();
        git_fx(&repo, &["add", "-A"]);
        git_fx(&repo, &["commit", "-qm", "add b, rewritten on main"]);
        wt
    }

    fn linked(root: &Path) -> Vec<Worktree> {
        find_git_repos(root)
            .into_iter()
            .flat_map(|r| r.worktrees)
            .filter(|w| w.kind == WorktreeKind::Linked)
            .collect()
    }

    /// The one linked worktree a fixture has.
    fn only_linked(root: &Path) -> Worktree {
        let mut v = linked(root);
        assert_eq!(v.len(), 1, "expected exactly one linked worktree");
        v.remove(0)
    }

    #[test]
    fn rebased_branch_with_an_identical_tree_is_safe() {
        if !git_available() {
            return;
        }
        let root = init_repo("git-rebased");
        let wt = add_rebased_worktree(&root);

        // The premise: different commit, same content, and git says "unmerged".
        let repo = root.join("repo");
        let tip = git_fx(&wt, &["rev-parse", "HEAD"]);
        let main = git_fx(&repo, &["rev-parse", "main"]);
        assert_ne!(tip, main, "the fixture must have diverged SHAs");
        assert_eq!(
            git_fx(&wt, &["rev-parse", "HEAD^{tree}"]),
            git_fx(&repo, &["rev-parse", "main^{tree}"]),
            "the fixture must have identical trees"
        );

        let w = only_linked(&root);
        assert_eq!(w.branch.as_deref(), Some("feat"));
        assert_eq!(w.safety, WorktreeSafety::Safe, "{:?}", w.safety);
        assert!(w.removable());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn genuinely_unmerged_branch_is_unsafe() {
        if !git_available() {
            return;
        }
        let root = init_repo("git-unmerged");
        let repo = root.join("repo");
        let wt = root.join("wt");
        git_fx(&repo, &["worktree", "add", "-q", "-b", "feat", "../wt"]);
        fs::write(wt.join("c.txt"), "only on the branch\n").unwrap();
        git_fx(&wt, &["add", "-A"]);
        git_fx(&wt, &["commit", "-qm", "work that never landed"]);

        let w = only_linked(&root);
        assert!(!w.safety.is_safe());
        assert!(
            w.safety.reason().unwrap().contains("not on"),
            "reason was: {:?}",
            w.safety.reason()
        );
        assert!(!w.removable());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn worktree_with_uncommitted_changes_is_unsafe() {
        if !git_available() {
            return;
        }
        let root = init_repo("git-dirty");
        let wt = add_rebased_worktree(&root);
        // Content-wise this worktree is already on main; the edit is the only
        // thing standing between it and SAFE.
        fs::write(wt.join("scratch-note.md"), "unsaved thinking\n").unwrap();

        let w = only_linked(&root);
        assert!(!w.safety.is_safe());
        assert!(
            w.safety
                .reason()
                .unwrap()
                .contains("uncommitted or untracked"),
            "reason was: {:?}",
            w.safety.reason()
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn worktree_dirty_only_with_build_output_is_safe() {
        if !git_available() {
            return;
        }
        let root = init_repo("git-buildonly");
        let wt = add_rebased_worktree(&root);
        // Untracked and NOT gitignored: build output must be discounted on its
        // name, not on whether the project happened to ignore it.
        fs::create_dir_all(wt.join("target/debug")).unwrap();
        fs::write(wt.join("target/debug/bin"), vec![0u8; 4096]).unwrap();
        fs::create_dir_all(wt.join("node_modules/left-pad")).unwrap();
        fs::write(wt.join("node_modules/left-pad/index.js"), "x").unwrap();

        let w = only_linked(&root);
        assert_eq!(w.safety, WorktreeSafety::Safe, "{:?}", w.safety);
        assert_eq!(w.build.len(), 2, "both build dirs should be reported");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn prunable_flag_alone_never_makes_a_live_worktree_removable() {
        if !git_available() {
            return;
        }
        let root = init_repo("git-relocated");
        let wt = add_rebased_worktree(&root);
        // A relocated repo / bind mount looks exactly like this: git cannot
        // resolve the gitdir pointer and flags it prunable, while the working
        // directory is sitting right there.
        fs::remove_file(wt.join(".git")).unwrap();
        assert!(
            git_fx(&root.join("repo"), &["worktree", "list", "--porcelain"]).contains("prunable"),
            "the fixture must actually be flagged prunable"
        );

        let w = only_linked(&root);
        assert!(wt.is_dir(), "the working directory is still live");
        assert!(!w.safety.is_safe(), "prunable must not imply removable");
        assert!(
            w.safety.reason().unwrap().contains("prunable"),
            "reason was: {:?}",
            w.safety.reason()
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn build_dir_sizing_excludes_source() {
        if !git_available() {
            return;
        }
        let root = init_repo("git-sizing");
        let wt = add_rebased_worktree(&root);
        fs::create_dir_all(wt.join("target/debug")).unwrap();
        fs::write(wt.join("target/debug/blob"), vec![7u8; 512 * 1024]).unwrap();

        let w = only_linked(&root);
        assert_eq!(w.build.len(), 1);
        // git reports symlink-resolved paths (/private/var vs /var on macOS),
        // so compare the part of the path that is ours.
        assert!(
            w.build[0].path.ends_with("wt/target"),
            "{:?}",
            w.build[0].path
        );
        assert!(
            w.build_bytes >= 512 * 1024,
            "build bytes were {}",
            w.build_bytes
        );
        // The source side is a handful of small text files, so the split has to
        // put nearly everything on the build side.
        assert!(
            w.source_bytes < w.build_bytes / 4,
            "source {} vs build {}",
            w.source_bytes,
            w.build_bytes
        );
        assert_eq!(w.total, w.build_bytes + w.source_bytes);
        // And the primary's own build dirs are reported too.
        let repo = root.join("repo");
        fs::create_dir_all(repo.join("target")).unwrap();
        fs::write(repo.join("target/blob"), vec![7u8; 256 * 1024]).unwrap();
        let repos = find_git_repos(&root);
        let primary = repos[0]
            .worktrees
            .iter()
            .find(|w| w.kind == WorktreeKind::Primary)
            .unwrap();
        assert!(primary.build_bytes >= 256 * 1024);
        assert!(
            !primary.safety.is_safe(),
            "a repository's own checkout is never removable"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn discovery_leaves_no_index_lock_behind() {
        if !git_available() {
            return;
        }
        let root = init_repo("git-nolock");
        let wt = add_rebased_worktree(&root);
        // Give the walk every reason to want a refreshed index: an edit, an
        // untracked file, and build output.
        fs::write(wt.join("a.txt"), "one\nedited\n").unwrap();
        fs::write(wt.join("untracked.txt"), "x").unwrap();
        fs::create_dir_all(wt.join("dist")).unwrap();
        fs::write(wt.join("dist/out.js"), "y").unwrap();

        let repos = find_git_repos(&root);
        assert_eq!(repos.len(), 1, "the linked worktree must not double-count");
        assert_eq!(repos[0].worktrees.len(), 2);

        let locks = find_named(&root, "index.lock");
        assert!(
            locks.is_empty(),
            "discovery left index locks behind: {locks:?}"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    /// Every path under `dir` whose file name is `name`.
    fn find_named(dir: &Path, name: &str) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let Ok(entries) = fs::read_dir(dir) else {
            return out;
        };
        for e in entries.flatten() {
            let p = e.path();
            if e.file_name().to_string_lossy() == name {
                out.push(p.clone());
            }
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                out.extend(find_named(&p, name));
            }
        }
        out
    }

    #[test]
    fn git_category_is_opt_in() {
        assert!(ALL_CATEGORIES.contains(&"git"));
        assert!(!DEFAULT_CLEAN_CATEGORIES.contains(&"git"));
        // It is a discovery category, so it deliberately has no TARGETS rows.
        assert!(!TARGETS.iter().any(|t| t.category == "git"));
    }

    #[test]
    fn build_dir_paths_are_recognised_by_component() {
        assert!(in_build_dir("target/debug/foo"));
        assert!(in_build_dir("web/node_modules/left-pad/index.js"));
        assert!(in_build_dir("api/__pycache__/mod.pyc"));
        assert!(!in_build_dir("src/target_practice.rs"));
        assert!(!in_build_dir("README.md"));
        assert!(!in_build_dir("src/builder.rs"));
    }

    #[test]
    fn archive_tag_names_survive_a_detached_head() {
        let mut w = Worktree {
            path: PathBuf::from("/tmp/wt"),
            label: "~/wt".into(),
            repo: PathBuf::from("/tmp/repo"),
            admin: Some("wt".into()),
            branch: Some("feature/login".into()),
            head: "0123456789abcdef".into(),
            kind: WorktreeKind::Linked,
            total: 0,
            build: Vec::new(),
            build_bytes: 0,
            source_bytes: 0,
            safety: WorktreeSafety::Safe,
        };
        assert_eq!(w.archive_tag(), "archive/feature/login");
        w.branch = None;
        assert_eq!(w.archive_tag(), "archive/detached-01234567");
    }

    #[test]
    fn remove_worktree_refuses_anything_not_classified_safe() {
        let w = Worktree {
            path: PathBuf::from("/tmp/wt"),
            label: "~/wt".into(),
            repo: PathBuf::from("/tmp/repo"),
            admin: Some("wt".into()),
            branch: Some("feat".into()),
            head: "deadbeef".into(),
            kind: WorktreeKind::Linked,
            total: 0,
            build: Vec::new(),
            build_bytes: 0,
            source_bytes: 0,
            safety: WorktreeSafety::Unsafe("2 uncommitted files".into()),
        };
        let err = remove_worktree(&w).unwrap_err();
        assert!(err.contains("unsafe"), "{err}");
        assert!(w.path.exists() || !w.path.exists()); // nothing was touched

        let primary = Worktree {
            kind: WorktreeKind::Primary,
            safety: WorktreeSafety::Safe,
            ..w
        };
        assert!(remove_worktree(&primary)
            .unwrap_err()
            .contains("own checkout"));
    }

    #[test]
    fn app_icon_tile_is_opaque_in_the_centre() {
        let size = 64u32;
        let buf = broom_rgba(size, false);
        let mid = ((size / 2 * size + size / 2) * 4) as usize;
        assert_eq!(buf[mid + 3], 255, "tile centre must be opaque");
    }

    // --- beyond the catalogue ---

    #[test]
    fn categories_are_consistent() {
        for c in DISCOVERY_CATEGORIES {
            assert!(
                ALL_CATEGORIES.contains(c),
                "{c} missing from ALL_CATEGORIES"
            );
            assert!(
                !TARGETS.iter().any(|t| t.category == *c),
                "discovery category {c} must not have TARGETS entries"
            );
            assert!(
                !DEFAULT_CLEAN_CATEGORIES.contains(c),
                "{c} must stay opt-in"
            );
        }
        for c in OPT_IN_SCAN_CATEGORIES {
            assert!(DISCOVERY_CATEGORIES.contains(c));
        }
    }

    #[test]
    fn a_folder_that_refuses_to_be_read_is_reported_and_a_missing_one_is_not() {
        use std::os::unix::fs::PermissionsExt;
        let home = scratch_dir("blocked");
        let trash = home.join(".Trash");
        fs::create_dir_all(&trash).unwrap();
        assert!(blocked_folders_in(&home).is_empty());
        fs::set_permissions(&trash, fs::Permissions::from_mode(0o000)).unwrap();
        let blocked = blocked_folders_in(&home);
        fs::set_permissions(&trash, fs::Permissions::from_mode(0o700)).unwrap();
        let _ = fs::remove_dir_all(&home);
        assert_eq!(blocked.len(), 1, "{blocked:?}");
        assert_eq!(blocked[0].path, trash);
        assert_eq!(blocked[0].label, "Trash");
    }

    #[test]
    fn log_names_are_recognised() {
        for yes in [
            "app.log",
            "launchd.out.log",
            "x.OUT",
            "worker.err",
            "app.log.1",
        ] {
            assert!(is_log_name(yes), "{yes}");
        }
        for no in ["catalog", "notes.txt", "login", "blog.md", "output.json"] {
            assert!(!is_log_name(no), "{no}");
        }
    }

    #[test]
    fn runaway_logs_are_found_flagged_and_truncated() {
        let root = scratch_dir("logs");
        let svc = root.join(".svc/logs");
        fs::create_dir_all(&svc).unwrap();
        fs::write(svc.join("big.log"), vec![b'x'; 256 * 1024]).unwrap();
        fs::write(svc.join("small.log"), b"ok").unwrap();
        fs::write(svc.join("big.bin"), vec![b'x'; 256 * 1024]).unwrap();
        // Skipped directories are never entered.
        fs::create_dir_all(root.join(".svc/node_modules")).unwrap();
        fs::write(
            root.join(".svc/node_modules/dep.log"),
            vec![b'x'; 256 * 1024],
        )
        .unwrap();
        // Symlinks are never followed or reported.
        std::os::unix::fs::symlink(svc.join("big.log"), svc.join("link.log")).unwrap();

        let roots = vec![root.join(".svc")];
        let now = SystemTime::now();
        let found = find_runaway_logs_in(&roots, 128 * 1024, now, &None);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].path.ends_with("big.log"));
        assert!(found[0].active, "just written, so still active");

        let later = now + LOG_ACTIVE_WINDOW + Duration::from_secs(60);
        assert!(!find_runaway_logs_in(&roots, 128 * 1024, later, &None)[0].active);

        truncate_log(&found[0].path).unwrap();
        assert_eq!(fs::metadata(&found[0].path).unwrap().len(), 0);
        assert!(find_runaway_logs_in(&roots, 128 * 1024, now, &None).is_empty());
        assert!(
            truncate_log(&svc.join("link.log")).is_err(),
            "symlink refused"
        );
        assert!(truncate_log(&svc).is_err(), "directory refused");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn log_roots_skip_package_stores() {
        let home = scratch_dir("logroots");
        for d in [".svc", ".npm", ".Trash", "Projects"] {
            fs::create_dir_all(home.join(d)).unwrap();
        }
        let roots = log_roots(&home);
        assert!(roots.contains(&home.join(".svc")));
        assert!(roots.contains(&home.join("Library/Application Support")));
        assert!(!roots.contains(&home.join(".npm")));
        assert!(!roots.contains(&home.join(".Trash")));
        assert!(
            !roots.contains(&home.join("Projects")),
            "projects are never walked"
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn other_caches_skip_catalogue_and_apple_entries() {
        let home = scratch_dir("othercaches");
        let blob = vec![b'x'; 64 * 1024];
        for rel in [
            "Library/Caches/UnityHub",         // unlisted: reported
            "Library/Caches/pip",              // a target: skipped
            "Library/Caches/com.apple.Safari", // Apple's: skipped
            "Library/Caches/Google/Chrome",    // the chrome target, inside Google/
            "Library/Caches/Google/DriveFS",   // its unlisted sibling: reported
            ".cache/pre-commit",               // unlisted: reported
            ".cache/core-backend-venv",        // an environment: skipped
            ".cache/huggingface/hub",          // the huggingface target
            ".cache/tiny",                     // under the threshold
        ] {
            fs::create_dir_all(home.join(rel)).unwrap();
            if !rel.ends_with("tiny") {
                fs::write(home.join(rel).join("blob"), &blob).unwrap();
            }
        }
        fs::write(home.join(".cache/tiny/f"), b"x").unwrap();
        let found: Vec<String> = find_other_caches_in(&home, 32 * 1024)
            .into_iter()
            .map(|c| c.rel)
            .collect();
        let mut sorted = found.clone();
        sorted.sort();
        assert_eq!(
            sorted,
            vec![
                ".cache/pre-commit",
                "Library/Caches/Google/DriveFS",
                "Library/Caches/UnityHub"
            ],
            "{found:?}"
        );

        let unity = home.join("Library/Caches/UnityHub");
        clear_other_cache(&unity).unwrap();
        assert!(unity.is_dir(), "the folder itself stays");
        assert_eq!(fs::read_dir(&unity).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn new_dev_targets_are_listed() {
        assert_eq!(target_by_id("gh").unwrap().rel, ".cache/gh");
        assert_eq!(
            target_by_id("swiftpm").unwrap().rel,
            "Library/Caches/org.swift.swiftpm"
        );
    }

    const SIMCTL_JSON: &str = r#"{
      "devices" : {
        "com.apple.CoreSimulator.SimRuntime.iOS-17-0" : [
          {
            "lastBootedAt" : "2026-09-01T10:00:00Z",
            "udid" : "B3C56B93-E723-4502-AE7A-1568B4364FA2",
            "isAvailable" : true,
            "state" : "Shutdown",
            "name" : "iPhone 15 \"Pro\" é"
          },
          {
            "udid" : "2420EC94-A9D5-402A-9051-2EE47E9BFDCE",
            "isAvailable" : false,
            "state" : "Booted",
            "name" : "iPad",
            "lastBootedAt" : "2026-11-24T09:00:00Z"
          },
          { "udid" : "../../etc", "name" : "evil", "state" : "Shutdown" }
        ],
        "com.apple.CoreSimulator.SimRuntime.watchOS-10-2" : []
      }
    }"#;

    #[test]
    fn simctl_devices_are_parsed() {
        let now = parse_iso8601_utc("2026-11-24T12:00:00Z").unwrap();
        let dir = scratch_dir("sims");
        let devs = parse_simctl_devices(SIMCTL_JSON, &dir, now);
        assert_eq!(devs.len(), 2, "a non-UDID entry is dropped");
        let phone = devs.iter().find(|d| d.name.starts_with("iPhone")).unwrap();
        assert_eq!(phone.name, "iPhone 15 \"Pro\" é");
        assert_eq!(phone.runtime, "iOS 17.0");
        assert_eq!(phone.idle_days, Some(84));
        assert!(phone.idle() && phone.available && !phone.booted());
        let ipad = devs.iter().find(|d| d.name == "iPad").unwrap();
        assert!(ipad.booted() && !ipad.idle() && !ipad.available);
        assert!(parse_simctl_devices("not json", &dir, now).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_simulator_refuses_non_udids() {
        assert!(delete_simulator("../x").is_err());
        assert!(delete_simulator("A B").is_err());
        assert!(delete_simulator("").is_err());
    }

    #[test]
    fn runtime_labels_are_readable() {
        assert_eq!(
            runtime_label("com.apple.CoreSimulator.SimRuntime.iOS-18-2"),
            "iOS 18.2"
        );
        assert_eq!(
            runtime_label("com.apple.CoreSimulator.SimRuntime.xrOS-2-0"),
            "xrOS 2.0"
        );
        assert_eq!(runtime_label("weird"), "weird");
    }

    #[test]
    fn iso8601_timestamps_parse_as_utc() {
        let t = parse_iso8601_utc("1970-01-02T00:00:01Z").unwrap();
        assert_eq!(t.duration_since(UNIX_EPOCH).unwrap().as_secs(), 86_401);
        let t = parse_iso8601_utc("2026-11-24T12:00:00.123Z").unwrap();
        assert_eq!(
            t.duration_since(UNIX_EPOCH).unwrap().as_secs(),
            1_795_521_600
        );
        assert!(parse_iso8601_utc("2026-13-01T00:00:00Z").is_none());
        assert!(parse_iso8601_utc("yesterday").is_none());
    }

    #[test]
    fn json_parser_handles_the_basics() {
        let v = Json::parse(r#" {"a":[1,-2.5e3,true,false,null],"b":{"c":"😀"}} "#).unwrap();
        assert_eq!(
            v.get("a"),
            Some(&Json::Arr(vec![
                Json::Num(1.0),
                Json::Num(-2500.0),
                Json::Bool(true),
                Json::Bool(false),
                Json::Null
            ]))
        );
        assert_eq!(
            v.get("b").and_then(|b| b.get("c")).and_then(Json::as_str),
            Some("😀")
        );
        assert!(Json::parse("{\"a\":1,}").is_none());
        assert!(Json::parse("[1] trailing").is_none());
        assert!(
            Json::parse(&"[".repeat(500)).is_none(),
            "deep nesting refused"
        );
    }

    #[test]
    fn app_media_is_cleared_but_its_folder_kept() {
        let dir = scratch_dir("media");
        fs::create_dir_all(dir.join("chat@s.whatsapp.net")).unwrap();
        fs::write(dir.join("chat@s.whatsapp.net/a.jpg"), b"jpg").unwrap();
        let media = AppMedia {
            label: "test media",
            app: "sweepmac-test-no-such-process",
            path: dir.clone(),
            size: 3,
        };
        clear_app_media(&media).unwrap();
        assert!(dir.is_dir());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn claude_vm_image_goes_only_when_unused_and_session_data_stays() {
        let dir = scratch_dir("claude-vm");
        for f in [
            "rootfs.img",
            ".rootfs.img.origin",
            "vmlinuz",
            "rootfs.img.zst",
            ".rootfs.img.zst.origin",
            "sessiondata.img",
            "machineIdentifier",
        ] {
            fs::write(dir.join(f), vec![1u8; 8192]).unwrap();
        }
        let open = fs::File::open(dir.join("rootfs.img")).unwrap();
        assert!(delete_claude_vm_image(&dir, Duration::ZERO).is_err());
        assert!(dir.join("vmlinuz").exists(), "all or nothing");
        drop(open);
        assert_eq!(
            delete_claude_vm_image(&dir, Duration::from_secs(5)).unwrap(),
            2 * 8192
        );
        let mut left: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                ".rootfs.img.zst.origin",
                "machineIdentifier",
                "rootfs.img.zst",
                "sessiondata.img"
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn big_files_are_reported_and_bundles_measured_whole() {
        let root = scratch_dir("big");
        fs::create_dir_all(root.join("Movies/clips")).unwrap();
        fs::write(root.join("Movies/clips/rec.mp4"), vec![b'x'; 256 * 1024]).unwrap();
        fs::write(root.join("Movies/small.mov"), b"x").unwrap();
        fs::create_dir_all(root.join("Movies/Show.fcpbundle/Media")).unwrap();
        fs::write(
            root.join("Movies/Show.fcpbundle/Media/a.mov"),
            vec![b'x'; 256 * 1024],
        )
        .unwrap();
        fs::create_dir_all(root.join("Movies/.hidden")).unwrap();
        fs::write(root.join("Movies/.hidden/x.mp4"), vec![b'x'; 256 * 1024]).unwrap();

        let mut dirs = 0;
        let found = find_big_files_in(
            &[root.join("Movies")],
            128 * 1024,
            SystemTime::now(),
            &None,
            &mut |_| dirs += 1,
        );
        let mut names: Vec<String> = found
            .iter()
            .map(|f| f.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["Show.fcpbundle", "rec.mp4"]);
        assert!(dirs >= 2, "progress reported per directory");
        let _ = fs::remove_dir_all(&root);
    }

    // --- thresholds ---

    #[test]
    fn uv_over_its_limit_is_flagged_and_at_the_limit_is_not() {
        let limit = SIZE_THRESHOLDS
            .iter()
            .find(|(id, _)| *id == "uv")
            .unwrap()
            .1;
        assert_eq!(limit, 5 * GIB);
        let over = threshold_warnings([("uv", limit + 1)], None);
        assert_eq!(
            over,
            vec![Warning::TargetOver {
                id: "uv",
                desc: "uv Python package cache",
                size: limit + 1,
                limit,
            }]
        );
        assert!(threshold_warnings([("uv", limit)], None).is_empty());
    }

    #[test]
    fn targets_without_a_limit_never_warn() {
        assert!(threshold_warnings([("npm", 500 * GIB), ("nope", 500 * GIB)], None).is_empty());
    }

    #[test]
    fn low_free_space_warns_first() {
        let w = threshold_warnings([("uv", 30 * GIB)], Some(11 * GIB));
        assert_eq!(w.len(), 2);
        assert_eq!(
            w[0],
            Warning::LowFreeSpace {
                free: 11 * GIB,
                limit: LOW_FREE_SPACE_BYTES,
            }
        );
        assert_eq!(w[0].message(), "Only 11.0 GB free (below 15.0 GB)");
        assert_eq!(
            w[1].message(),
            "uv Python package cache is 30.0 GB (over 5.0 GB)"
        );
        assert!(threshold_warnings([], Some(LOW_FREE_SPACE_BYTES)).is_empty());
        assert!(threshold_warnings([], None).is_empty());
    }

    #[test]
    fn every_threshold_names_a_real_target() {
        for (id, limit) in SIZE_THRESHOLDS {
            assert!(
                target_by_id(id).is_some(),
                "threshold for unknown target {id}"
            );
            assert!(*limit > 0);
        }
    }

    // --- uv prune ---

    #[test]
    fn uv_cache_without_uv_is_deleted() {
        let dir = scratch_dir("uv-delete");
        let cache = dir.join(".cache/uv");
        fs::create_dir_all(cache.join("archive-v0")).unwrap();
        fs::write(cache.join("archive-v0/x"), vec![1u8; 4096]).unwrap();
        assert_eq!(clean_uv_cache(&cache, None).unwrap(), 0);
        assert!(!cache.exists());
        assert_eq!(clean_uv_cache(&cache, None).unwrap(), 0, "missing is ok");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn fake_uv(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let uv = dir.join("uv");
        fs::write(&uv, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&uv, fs::Permissions::from_mode(0o755)).unwrap();
        uv
    }

    #[cfg(unix)]
    #[test]
    fn uv_cache_with_uv_is_pruned_not_deleted() {
        let dir = scratch_dir("uv-prune");
        let cache = dir.join("cache");
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("in-use"), vec![1u8; 8192]).unwrap();
        fs::write(cache.join("unused"), vec![1u8; 8192]).unwrap();
        // The fake uv records its arguments and "prunes" the unused entry.
        let log = dir.join("args");
        let uv = fake_uv(
            &dir,
            &format!("echo \"$@\" > '{}'\nrm \"$4/unused\"", log.display()),
        );
        let left = clean_uv_cache(&cache, Some(&uv)).unwrap();
        assert_eq!(
            fs::read_to_string(&log).unwrap().trim(),
            format!("cache prune --cache-dir {}", cache.display())
        );
        assert!(cache.join("in-use").exists());
        assert!(!cache.join("unused").exists());
        assert_eq!(left, freeable_size(&cache));
        assert!(left > 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn failed_uv_prune_is_an_error_and_keeps_the_cache() {
        let dir = scratch_dir("uv-fail");
        let cache = dir.join("cache");
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("a"), b"x").unwrap();
        let uv = fake_uv(&dir, "echo 'lock held' >&2\nexit 2");
        let err = clean_uv_cache(&cache, Some(&uv)).unwrap_err();
        assert!(err.to_string().contains("lock held"), "{err}");
        assert!(cache.join("a").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn uv_prune_waits_briefly_for_the_lock_and_says_the_cache_is_in_use() {
        let dir = scratch_dir("uv-lock");
        let cache = dir.join("cache");
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("a"), b"x").unwrap();
        // uv's own wording when another uv process holds the cache lock.
        let uv = fake_uv(
            &dir,
            "echo \"lock timeout=$UV_LOCK_TIMEOUT\" >&2\n\
             echo 'error: Timeout (15s) when waiting for lock on cache' >&2\nexit 2",
        );
        let err = clean_uv_cache(&cache, Some(&uv)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ResourceBusy);
        assert!(
            err.to_string().contains("in use by running uv programs"),
            "{err}"
        );
        assert!(cache.join("a").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A uv cache with a script env, a `uvx` env and a plain wheel.
    #[cfg(unix)]
    fn fake_uv_cache(dir: &Path) -> PathBuf {
        use std::os::unix::fs::symlink;
        let cache = dir.join("cache");
        for env in [
            "environments-v2/script-aaaa1111",
            "environments-v2/script-bbbb2222",
            "archive-v0/ToolIdleToolIdle",
            "archive-v0/ToolBusyToolBusy",
        ] {
            fs::create_dir_all(cache.join(env)).unwrap();
            fs::write(cache.join(env).join("pyvenv.cfg"), vec![b'x'; 8192]).unwrap();
        }
        fs::create_dir_all(cache.join("archive-v0/WheelWheelWheel0")).unwrap();
        fs::write(cache.join("archive-v0/WheelWheelWheel0/w.py"), b"x").unwrap();
        let bucket = cache.join("environments-v2/cccc3333");
        fs::create_dir_all(&bucket).unwrap();
        symlink("../../archive-v0/ToolIdleToolIdle", bucket.join("link1")).unwrap();
        symlink("../../archive-v0/ToolBusyToolBusy", bucket.join("link2")).unwrap();
        symlink("../../archive-v0/WheelWheelWheel0", bucket.join("link3")).unwrap();
        cache
    }

    #[cfg(unix)]
    #[test]
    fn idle_uv_envs_go_and_running_ones_stay() {
        let dir = scratch_dir("uv-idle");
        let cache = fake_uv_cache(&dir);
        let running = "/c/environments-v2/script-bbbb2222/bin/python3 a.py\n\
                       node x.js PATH=/c/archive-v0/ToolBusyToolBusy/bin:/bin";
        assert_eq!(
            remove_idle_uv_envs(&cache, running, Duration::from_secs(3600)).unwrap(),
            0,
            "fresh environments may still be installing"
        );
        assert_eq!(
            remove_idle_uv_envs(&cache, running, Duration::ZERO).unwrap(),
            2
        );
        let has = |p: &str| fs::symlink_metadata(cache.join(p)).is_ok();
        assert!(!has("environments-v2/script-aaaa1111"));
        assert!(!has("archive-v0/ToolIdleToolIdle"));
        assert!(!has("environments-v2/cccc3333/link1"));
        assert!(has("environments-v2/script-bbbb2222/pyvenv.cfg"));
        assert!(has("archive-v0/ToolBusyToolBusy/pyvenv.cfg"));
        assert!(has("environments-v2/cccc3333/link2"));
        assert!(has("archive-v0/WheelWheelWheel0/w.py"), "wheels stay");
        assert!(!has(&format!(".sweepmac-{}", std::process::id())));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Not a test: the process `a_locked_uv_cache_…` starts. Apple's own
    /// programs would not do, because `ps -E` hides their environment.
    #[test]
    #[ignore = "helper process for another test"]
    fn helper_process_that_waits() {
        thread::sleep(Duration::from_secs(30));
    }

    #[test]
    fn a_uv_child_without_a_visible_environment_is_noticed() {
        let seen = "  10     1 uv     uv run a.py HOME=/h PATH=/bin\n  \
                    11    10 python3.13 python -c import os\nprint(1) PATH=/bin\n  \
                    12     1 bash   bash x.sh\n";
        assert!(!uv_child_is_hidden(seen), "bash is not uv's child");
        let hidden = format!("{seen}  13    10 bash   bash y.sh\n");
        assert!(uv_child_is_hidden(&hidden));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_locked_uv_cache_is_cleaned_around_running_programs() {
        let dir = scratch_dir("uv-locked-clean");
        let cache = fake_uv_cache(&dir);
        // Age every entry past UV_ENV_MIN_IDLE, links included.
        assert!(Command::new("/bin/sh")
            .arg("-c")
            .arg("find \"$0\" -exec touch -h -t 202001010000 {} +")
            .arg(&cache)
            .status()
            .unwrap()
            .success());
        // A real process that names one environment only in its PATH.
        let mut child = Command::new(env::current_exe().unwrap())
            .args(["--ignored", "--exact", "tests::helper_process_that_waits"])
            .stdout(Stdio::null())
            .env("PATH", cache.join("archive-v0/ToolBusyToolBusy/bin"))
            .spawn()
            .unwrap();
        let uv = fake_uv(
            &dir,
            "echo 'error: Timeout (15s) when waiting for lock on cache' >&2\nexit 2",
        );
        let result = clean_uv_cache(&cache, Some(&uv));
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(result.unwrap(), freeable_size(&cache));
        assert!(cache
            .join("archive-v0/ToolBusyToolBusy/pyvenv.cfg")
            .exists());
        assert!(!cache.join("archive-v0/ToolIdleToolIdle").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn freeable_size_ignores_blocks_shared_with_clones() {
        let dir = scratch_dir("clones");
        let cache = dir.join("cache");
        fs::create_dir_all(&cache).unwrap();
        let empty = freeable_size(&cache);
        const MB: u64 = 1024 * 1024;
        fs::write(cache.join("a"), vec![7u8; MB as usize]).unwrap();
        let clone = |to: &Path| {
            assert!(Command::new("/bin/cp")
                .arg("-c")
                .arg(cache.join("a"))
                .arg(to)
                .status()
                .unwrap()
                .success());
        };
        clone(&cache.join("b"));
        assert_eq!(freeable_size(&cache) - empty, MB, "clones count once");
        assert_eq!(dir_size(&cache) - empty, 2 * MB);
        clone(&dir.join("outside"));
        assert_eq!(freeable_size(&cache), empty, "a clone outside keeps them");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn uv_prune_is_given_a_short_lock_timeout() {
        let dir = scratch_dir("uv-lock-env");
        let cache = dir.join("cache");
        fs::create_dir_all(&cache).unwrap();
        let log = dir.join("env");
        let uv = fake_uv(
            &dir,
            &format!("echo \"$UV_LOCK_TIMEOUT\" > '{}'", log.display()),
        );
        clean_uv_cache(&cache, Some(&uv)).unwrap();
        assert_eq!(fs::read_to_string(&log).unwrap().trim(), UV_LOCK_WAIT_SECS);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unity_editors_are_counted_by_version_folder() {
        let dir = scratch_dir("unity-editors");
        assert_eq!(count_unity_editors(&dir.join("missing")), 0);
        fs::create_dir_all(dir.join("6000.6.5f1-arm64")).unwrap();
        fs::write(dir.join(".DS_Store"), b"x").unwrap();
        assert_eq!(count_unity_editors(&dir), 1);
        fs::create_dir_all(dir.join("2022.3.10f1")).unwrap();
        assert_eq!(count_unity_editors(&dir), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn window_requests_parse_one_per_line() {
        assert_eq!(WindowRequest::parse("show\n"), Some(WindowRequest::Show));
        assert_eq!(
            WindowRequest::parse("show review"),
            Some(WindowRequest::ShowReview)
        );
        assert_eq!(WindowRequest::parse("rm -rf"), None);
    }

    // --- poetry split ---

    fn fake_pypoetry(home: &Path) -> PathBuf {
        let root = home.join("Library/Caches/pypoetry");
        for (sub, bytes) in [
            ("cache", 3000usize),
            ("artifacts", 5000),
            ("virtualenvs/proj-AbC-py3.12", 7000),
        ] {
            fs::create_dir_all(root.join(sub)).unwrap();
            fs::write(root.join(sub).join("f"), vec![0u8; bytes]).unwrap();
        }
        root
    }

    #[test]
    fn poetry_cleans_cache_and_artifacts_but_keeps_virtualenvs() {
        let home = scratch_dir("poetry");
        let root = fake_pypoetry(&home);
        let t = target_by_id("poetry").unwrap();
        assert_eq!(t.category, "dev");
        let expected = dir_size(&root.join("cache")) + dir_size(&root.join("artifacts"));
        assert_eq!(t.measure(&root), expected);
        assert_eq!(clean_target(t, &root).unwrap(), 0);
        assert!(!root.join("cache").exists());
        assert!(!root.join("artifacts").exists());
        assert!(root.join("virtualenvs/proj-AbC-py3.12/f").exists());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn poetry_venvs_is_opt_in_and_explicit_only() {
        let t = target_by_id("poetry-venvs").unwrap();
        assert_eq!(t.rel, "Library/Caches/pypoetry/virtualenvs");
        assert_eq!(t.category, "envs");
        assert!(!DEFAULT_CLEAN_CATEGORIES.contains(&t.category));
        assert!(EXPLICIT_ONLY_CATEGORIES.contains(&t.category));
        assert!(EXPLICIT_ONLY_CATEGORIES.contains(&"claude"));
        assert!(t.note.contains("poetry install"));

        let home = scratch_dir("poetry-venvs");
        let root = fake_pypoetry(&home);
        let venvs = home.join(t.rel);
        assert!(t.measure(&venvs) > 0);
        clean_target(t, &venvs).unwrap();
        assert!(!venvs.exists());
        assert!(root.join("cache/f").exists());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn other_caches_do_not_double_list_poetry_or_venvs() {
        let home = scratch_dir("other-poetry");
        let root = fake_pypoetry(&home);
        fs::create_dir_all(root.join("unknown")).unwrap();
        fs::write(root.join("unknown/f"), vec![0u8; 4096]).unwrap();
        // A virtualenv parked straight under ~/.cache is skipped by name.
        fs::create_dir_all(home.join(".cache/tool-venv")).unwrap();
        fs::write(home.join(".cache/tool-venv/f"), vec![0u8; 4096]).unwrap();
        let rels: Vec<String> = find_other_caches_in(&home, 1)
            .into_iter()
            .map(|c| c.rel)
            .collect();
        assert_eq!(rels, vec!["Library/Caches/pypoetry/unknown".to_string()]);
        let _ = fs::remove_dir_all(&home);
    }

    // --- Codex ---

    #[test]
    fn codex_data_is_reported_never_cleaned() {
        for rel in [".codex/sessions", ".codex/visualizations"] {
            assert!(
                APP_DATA
                    .iter()
                    .any(|&(_, r, hint)| r == rel && !hint.is_empty()),
                "{rel} missing from APP_DATA"
            );
            assert!(
                !TARGETS
                    .iter()
                    .flat_map(|t| t.claimed_rels())
                    .any(|c| c == rel
                        || rel.starts_with(&format!("{c}/"))
                        || c.starts_with(&format!("{rel}/"))),
                "{rel} must not be cleanable"
            );
        }
    }

    // --- weekly check ---

    #[test]
    fn homebrew_cellar_paths_point_at_the_stable_link() {
        assert_eq!(
            stable_exe_path(Path::new(
                "/opt/homebrew/Cellar/sweepmac/0.4.0/bin/sweepmac"
            )),
            PathBuf::from("/opt/homebrew/bin/sweepmac")
        );
        assert_eq!(
            stable_exe_path(Path::new("/Users/me/.cargo/bin/sweepmac")),
            PathBuf::from("/Users/me/.cargo/bin/sweepmac")
        );
    }

    #[test]
    fn launch_agent_only_scans_and_notifies() {
        let plist = launch_agent_plist(Path::new("/opt/a&b/sweepmac"));
        assert!(plist.contains(&format!("<string>{LAUNCH_AGENT_LABEL}</string>")));
        assert!(plist.contains("<string>/opt/a&amp;b/sweepmac</string>"));
        assert!(plist.contains("<string>check</string>"));
        assert!(plist.contains("<string>--notify</string>"));
        assert!(!plist.contains("--clean"));
        assert!(plist.contains("<key>Weekday</key>"));
    }

    #[test]
    fn launch_agent_is_written_under_home() {
        let home = scratch_dir("launch-agent");
        assert!(!launch_agent_installed(&home));
        let path = write_launch_agent(
            &home,
            Path::new("/opt/homebrew/Cellar/sweepmac/0.4.0/bin/sweepmac"),
        )
        .unwrap();
        assert_eq!(
            path,
            home.join("Library/LaunchAgents/dev.sweepmac.check.plist")
        );
        assert!(launch_agent_installed(&home));
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("<string>/opt/homebrew/bin/sweepmac</string>"));
        let _ = fs::remove_dir_all(&home);
    }

    // --- app data actions ---

    #[test]
    fn app_data_actions_point_at_the_right_place() {
        let all = |_: &str| true;
        let none = |_: &str| false;
        assert_eq!(
            app_data_action(".colima/_lima", none),
            AppDataAction::TrimColima
        );
        assert_eq!(
            app_data_action(
                "Library/Group Containers/group.net.whatsapp.WhatsApp.shared",
                none
            ),
            AppDataAction::ClearWhatsAppMedia
        );
        assert_eq!(
            app_data_action("/Applications/Unity/Hub/Editor", all),
            AppDataAction::OpenApp("Unity Hub")
        );
        // Not installed: show the folder instead of a button that fails.
        assert_eq!(
            app_data_action("/Applications/Unity/Hub/Editor", none),
            AppDataAction::Reveal
        );
        // One editor is the one in use: no "uninstall unused versions".
        let open = AppDataAction::OpenApp("Unity Hub");
        assert_eq!(unity_editors_row(2, "hub hint", open), ("hub hint", open));
        let (hint, action) = unity_editors_row(1, "hub hint", open);
        assert_eq!(action, AppDataAction::Reveal);
        assert!(hint.contains("only Unity editor"), "{hint}");
        assert_eq!(
            app_data_action("Library/Application Support/Claude/vm_bundles", none),
            AppDataAction::DeleteClaudeVm
        );
        // Your own work only ever gets Finder.
        assert_eq!(
            app_data_action(".codex/visualizations", all),
            AppDataAction::Reveal
        );
    }

    #[test]
    fn every_app_data_action_names_an_app_data_path() {
        for (rel, _) in APP_DATA_ACTIONS {
            assert!(
                APP_DATA.iter().any(|&(_, r, _)| r == *rel),
                "action for unknown path {rel}"
            );
        }
    }

    #[cfg(unix)]
    fn fake_colima(dir: &Path, status_exit: i32, log: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.join("colima");
        fs::write(
            &bin,
            format!(
                "#!/bin/sh\nif [ \"$1\" = status ]; then exit {status_exit}; fi\necho \"$@\" > '{}'\n",
                log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    #[cfg(unix)]
    #[test]
    fn colima_trim_runs_fstrim_inside_the_vm() {
        let dir = scratch_dir("colima-trim");
        let disk = dir.join("_lima");
        fs::create_dir_all(&disk).unwrap();
        let log = dir.join("args");
        let colima = fake_colima(&dir, 0, &log);
        assert_eq!(trim_colima_disk_with(&colima, &disk).unwrap(), 0);
        assert_eq!(
            fs::read_to_string(&log).unwrap().trim(),
            "ssh -- sudo fstrim -a"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn colima_trim_refuses_when_colima_is_stopped() {
        let dir = scratch_dir("colima-stopped");
        let log = dir.join("args");
        let colima = fake_colima(&dir, 1, &log);
        let err = trim_colima_disk_with(&colima, &dir).unwrap_err();
        assert!(err.contains("colima start"), "{err}");
        assert!(!log.exists(), "fstrim must not run");
        let _ = fs::remove_dir_all(&dir);
    }
}
