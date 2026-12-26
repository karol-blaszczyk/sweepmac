//! sweepmac GUI — a focused native window over the shared cleanup core.
//!
//! The screen is ordered by decision risk: what is safe to reclaim comes first
//! and is preselected, conditional developer cleanup is one disclosure away,
//! and anything that destroys data lives in a separate collapsed danger zone
//! that is never bulk-selected.
//!
//! Selection is aggregated by the library (`sweepmac::summarize`), so the rules
//! about what may be selected and when the primary action is live are tested
//! without a window. Scanning and cleaning run on background threads; workers
//! talk back over channels and wake the UI with `request_repaint`.

mod ui;

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use egui::RichText;
use objc2_app_kit::NSRunningApplication;
use sweepmac::{
    action_enabled, app_data, blocked_big_file_roots, blocked_folders, bulk_selectable_keys,
    claude_vm_image, clean_build_dir, clean_target, clear_app_media, clear_other_cache,
    delete_claude_vm_image, delete_simulator, dir_size, disk_free, docker_info_with,
    find_big_files_with, find_claude_sessions, find_git_repos_with, find_node_modules_with,
    find_other_caches, find_runaway_logs, home, human, open_app, open_full_disk_access_settings,
    persist_pty_limit, progress_label, pty_status, raise_pty_limit, remove_claude_session,
    remove_worktree, reveal_in_finder, scan_with, simulator_devices, summarize, target_by_id,
    threshold_warnings, trim_colima_disk, truncate_log, whatsapp_media, AppDataAction, AppDataRow,
    AppMedia, BigFile, BlockedFolder, ClaudeSession, DockerImage, DockerInfo, DockerVolume,
    GitRepo, LogFile, NodeModules, OtherCache, PtyLevel, PtyStatus, Risk, Selectable,
    SelectionSummary, SimDevice, Warning, WindowRequest, Worktree, WorktreeKind, ALL_CATEGORIES,
    DEFAULT_CLEAN_CATEGORIES, FROM_TRAY_ENV, SIM_IDLE_DAYS,
};

use ui::style::{self, Tokens};
use ui::widgets::{self as w, Activity, RowView};

const PTY_TARGET: u64 = 999;
/// Cache rows under this size fold into a "N small items" line in their group.
const SMALL_ROW_BYTES: u64 = 50 * 1024 * 1024;

fn main() -> eframe::Result<()> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([560.0, 720.0])
        .with_min_inner_size([460.0, 520.0])
        .with_title("sweepmac");
    if let Some((rgba, px)) = sweepmac::app_icon_rgba() {
        viewport = viewport.with_icon(egui::IconData {
            rgba,
            width: px,
            height: px,
        });
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "sweepmac",
        options,
        Box::new(|cc| {
            style::install_system_font(&cc.egui_ctx);
            let tokens = resolve_tokens(&cc.egui_ctx);
            style::install(&cc.egui_ctx, &tokens);
            // `--review` (used by the menu bar) opens straight on the review
            // step for the recommended selection, once the first scan lands.
            let review_on_open = std::env::args().any(|a| a == "--review");
            Ok(Box::new(App::new(
                cc.egui_ctx.clone(),
                tokens,
                review_on_open,
            )))
        }),
    )
}

/// When the menu bar launched this window, read its requests from stdin so a
/// second click brings this window forward instead of opening another.
fn listen_to_tray(ctx: &egui::Context) -> Option<Receiver<WindowRequest>> {
    std::env::var_os(FROM_TRAY_ENV)?;
    let (tx, rx) = std::sync::mpsc::channel();
    let ctx = ctx.clone();
    thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if let Some(req) = WindowRequest::parse(&line) {
                if tx.send(req).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        }
    });
    Some(rx)
}

/// Follow the system appearance when macOS reports one; dark otherwise.
fn resolve_tokens(ctx: &egui::Context) -> Tokens {
    match ctx.system_theme() {
        Some(theme) => Tokens::for_theme(theme),
        None => Tokens::dark(),
    }
}

// --- state ---------------------------------------------------------------

struct Row {
    id: &'static str,
    category: &'static str,
    desc: &'static str,
    path: PathBuf,
    size: u64,
}

/// One unit of work in an approved batch.
#[derive(Clone)]
enum Job {
    Cache {
        id: &'static str,
        desc: String,
        size: u64,
        path: PathBuf,
    },
    /// `docker <kind> prune` (kind: builder|image|container|network).
    DockerPrune {
        kind: &'static str,
        label: String,
    },
    NodeModules {
        label: String,
        path: PathBuf,
        size: u64,
    },
    /// A regenerable build directory inside a git worktree.
    BuildDir {
        label: String,
        path: PathBuf,
        size: u64,
    },
    Simulators,
    /// Empty a runaway log file in place.
    TruncateLog {
        label: String,
        path: PathBuf,
        size: u64,
    },
    /// Clear a cache folder the catalogue doesn't name.
    OtherCache {
        label: String,
        path: PathBuf,
        size: u64,
    },
    /// Delete a leftover Claude Code session folder.
    ClaudeSession {
        label: String,
        path: PathBuf,
        size: u64,
    },
    /// `xcrun simctl delete <udid>`.
    SimDevice {
        udid: String,
        label: String,
        size: u64,
    },
}

impl Job {
    fn label(&self) -> String {
        match self {
            Job::Cache { desc, .. } => desc.clone(),
            Job::DockerPrune { label, .. } => label.clone(),
            Job::NodeModules { label, .. }
            | Job::BuildDir { label, .. }
            | Job::TruncateLog { label, .. }
            | Job::OtherCache { label, .. }
            | Job::ClaudeSession { label, .. }
            | Job::SimDevice { label, .. } => label.clone(),
            Job::Simulators => "Unavailable iOS simulators".to_string(),
        }
    }

    fn size(&self) -> u64 {
        match self {
            Job::Cache { size, .. }
            | Job::NodeModules { size, .. }
            | Job::BuildDir { size, .. }
            | Job::TruncateLog { size, .. }
            | Job::OtherCache { size, .. }
            | Job::ClaudeSession { size, .. }
            | Job::SimDevice { size, .. } => *size,
            // Docker/simctl report their own reclaim; we don't pre-credit it.
            Job::DockerPrune { .. } | Job::Simulators => 0,
        }
    }
}

/// The safe, reviewable batch built from the current selection.
#[derive(Clone)]
struct Review {
    jobs: Vec<Job>,
    /// Estimated reclaim, from the sizes we actually measured.
    estimate: u64,
    /// "Developer caches — 3 items · 2.1 GB" lines for the dialog.
    groups: Vec<(String, usize, u64)>,
    /// Selection keys this batch consumes — deselected when it is confirmed.
    keys: Vec<String>,
}

/// An irreversible action, confirmed on its own danger path.
#[derive(Clone)]
enum Danger {
    /// Delete Docker volumes — destroys their contents.
    DockerVolumes { names: Vec<String>, total: u64 },
    /// Clear a chat app's downloaded media — personal data, not a cache.
    AppMedia { media: AppMedia },
    /// Quit Claude, which ends its running sessions, and delete its VM image.
    ClaudeVm { bundle: PathBuf, size: u64 },
}

/// Removing one git worktree. Individual opt-in by design: this is never part
/// of a bulk selection, so it gets its own action and its own confirmation.
#[derive(Clone)]
struct RemoveWorktree {
    wt: Worktree,
}

/// A non-destructive Docker action kept next to its own list.
#[derive(Clone)]
enum DockerAction {
    RemoveImages {
        ids: Vec<String>,
        names: Vec<String>,
        total: u64,
    },
}

enum Msg {
    /// The catalogue is measured: show the caches while the rest runs.
    CachesScanned {
        rows: Vec<Row>,
        disk: (u64, u64),
    },
    Scanned {
        sims: u64,
        pty: Option<PtyStatus>,
        logs: Vec<LogFile>,
        other: Vec<OtherCache>,
        sessions: Vec<ClaudeSession>,
        blocked: Vec<BlockedFolder>,
        sim_devices: Vec<SimDevice>,
        whatsapp: Option<AppMedia>,
        app_data: Vec<AppDataRow>,
    },
    /// The opt-in big-file walk entered a new directory.
    BigProgress(String),
    BigScanned {
        found: Vec<BigFile>,
        blocked: Vec<&'static str>,
    },
    DockerScanned(Option<DockerInfo>),
    NmScanned(Vec<NodeModules>),
    GitScanned(Vec<GitRepo>),
    /// The cache scan is about to measure one target ("Measuring 7 of 34 …").
    ScanProgress(String),
    /// The node_modules walk entered a new directory.
    NmProgress {
        found: usize,
        current: String,
    },
    /// The node_modules walk found one, streamed as soon as it's measured.
    NmFound(NodeModules),
    /// The git-repo walk entered a new directory.
    GitProgress {
        current: String,
    },
    /// The Docker scan is about to run one of its three queries.
    DockerProgress(String),
    Log(String),
    /// About to start job `done` (0-indexed) of `total`.
    Progress {
        done: usize,
        total: usize,
        label: String,
    },
    /// A batch finished: what it freed and whether every job succeeded.
    Done {
        freed: u64,
        ok: bool,
        summary: String,
        rescan: bool,
    },
    NmRemoved {
        path: PathBuf,
    },
}

#[derive(PartialEq)]
enum Phase {
    Scanning,
    Idle,
    Working,
}

struct App {
    ctx: egui::Context,
    tokens: Tokens,
    mark: Option<egui::TextureHandle>,
    phase: Phase,

    rows: Vec<Row>,
    sims: u64,
    disk: (u64, u64),
    pty: Option<PtyStatus>,
    docker: Option<DockerInfo>,
    docker_scanning: bool,
    /// Which of the three Docker queries is currently running, e.g.
    /// "querying Docker (docker images)…". Empty once the scan is done.
    docker_progress: String,
    node_modules: Vec<NodeModules>,
    nm_scanning: bool,
    /// "N found · ~/current/dir" while the node_modules walk is in flight.
    nm_progress: String,
    /// Repositories found by the opt-in git scan. Empty until it is asked for —
    /// walking repos is a departure from the default promise.
    git_repos: Vec<GitRepo>,
    git_scanning: bool,
    /// "walking ~/current/dir" while the git-repo walk is in flight.
    git_progress: String,
    /// True once the user has asked for a repository scan in this session.
    git_requested: bool,

    /// Log files over the runaway threshold, largest first.
    logs: Vec<LogFile>,
    /// Cache folders the catalogue doesn't name.
    other_caches: Vec<OtherCache>,
    /// Folders old Claude Code sessions left behind, largest first.
    sessions: Vec<ClaudeSession>,
    /// Folders macOS doesn't let us read, so their size is missing.
    blocked: Vec<BlockedFolder>,
    /// Every simulator device, largest first.
    sim_devices: Vec<SimDevice>,
    /// WhatsApp's downloaded media, when there is any.
    whatsapp: Option<AppMedia>,
    /// Large app data (VM disks, chat apps, Codex) — report only.
    app_data: Vec<AppDataRow>,
    /// Large files in personal folders. Opt-in: walked only when asked.
    big_files: Vec<BigFile>,
    big_blocked: Vec<&'static str>,
    big_scanning: bool,
    big_progress: String,
    big_requested: bool,

    /// The shared selection for safe/conditional items, keyed by `Selectable`.
    selected: HashSet<String>,
    /// Volumes are deliberately kept out of the shared selection.
    vol_selected: HashSet<String>,
    img_selected: HashSet<String>,

    review: Option<Review>,
    /// Set by `--review`: open the review step as soon as a scan has run.
    review_on_open: bool,
    /// Requests from the menu bar that launched this window.
    window_rx: Option<Receiver<WindowRequest>>,
    danger: Option<Danger>,
    /// Gate on the danger dialog — the user must acknowledge explicitly.
    danger_ack: bool,
    docker_action: Option<DockerAction>,
    remove_wt: Option<RemoveWorktree>,

    activity: Vec<Activity>,
    activity_open: bool,
    log: Vec<String>,
    status: String,
    started: Option<Instant>,
    /// When the current job last reported activity (a new item or a log
    /// line) — drives the "still on this item" stall hint.
    last_progress: Option<Instant>,
    last_scan: Option<Instant>,

    /// Scan-result channel (Msg::Scanned only).
    rx: Option<Receiver<Msg>>,
    /// Worker channel for jobs/danger/docker/pty (Log, Done, NmRemoved) — kept
    /// separate from `rx` so starting work never discards an in-flight scan.
    work_rx: Option<Receiver<Msg>>,
    nm_rx: Option<Receiver<Msg>>,
    docker_rx: Option<Receiver<Msg>>,
    git_rx: Option<Receiver<Msg>>,
    big_rx: Option<Receiver<Msg>>,

    /// Set to stop a running batch after its current item. Reset at the start
    /// of each `run_*`. Scans are read-only and are never cancelled by this —
    /// only the destructive/slow work in `run_jobs`/`run_danger`/
    /// `run_docker_action` checks it.
    cancel: Arc<AtomicBool>,
}

impl App {
    fn new(ctx: egui::Context, tokens: Tokens, review_on_open: bool) -> Self {
        let mark = load_mark(&ctx);
        let mut app = App {
            ctx,
            tokens,
            mark,
            review_on_open,
            window_rx: None,
            phase: Phase::Idle,
            rows: Vec::new(),
            sims: 0,
            disk: (0, 0),
            pty: None,
            docker: None,
            docker_scanning: false,
            docker_progress: String::new(),
            node_modules: Vec::new(),
            nm_scanning: false,
            nm_progress: String::new(),
            git_repos: Vec::new(),
            git_scanning: false,
            git_progress: String::new(),
            git_requested: false,
            logs: Vec::new(),
            other_caches: Vec::new(),
            sessions: Vec::new(),
            blocked: Vec::new(),
            sim_devices: Vec::new(),
            whatsapp: None,
            app_data: Vec::new(),
            big_files: Vec::new(),
            big_blocked: Vec::new(),
            big_scanning: false,
            big_progress: String::new(),
            big_requested: false,
            big_rx: None,
            selected: HashSet::new(),
            vol_selected: HashSet::new(),
            img_selected: HashSet::new(),
            review: None,
            danger: None,
            danger_ack: false,
            docker_action: None,
            remove_wt: None,
            activity: Vec::new(),
            activity_open: false,
            log: Vec::new(),
            status: String::new(),
            started: None,
            last_progress: None,
            last_scan: None,
            rx: None,
            work_rx: None,
            nm_rx: None,
            docker_rx: None,
            git_rx: None,
            cancel: Arc::new(AtomicBool::new(false)),
        };
        app.window_rx = listen_to_tray(&app.ctx);
        app.start_scan();
        app.start_nm_scan();
        app.start_docker_scan();
        app
    }

    // --- scanning (never deletes) ---------------------------------------

    fn start_scan(&mut self) {
        self.phase = Phase::Scanning;
        self.status = "Scanning…".into();
        let (tx, rx): (Sender<Msg>, Receiver<Msg>) = std::sync::mpsc::channel();
        self.rx = Some(rx);
        let ctx = self.ctx.clone();
        thread::spawn(move || {
            // The slower finds (logs, unlisted caches, simulators, app data)
            // run alongside the catalogue scan, each on its own thread, so the
            // whole scan takes about as long as its slowest part.
            thread::scope(|scope| {
                let sims = scope.spawn(|| {
                    home()
                        .ok()
                        .map(|h| h.join("Library/Developer/CoreSimulator"))
                        .filter(|p| p.exists())
                        .map(|p| dir_size(&p))
                        .unwrap_or(0)
                });
                let logs = scope.spawn(find_runaway_logs);
                let other = scope.spawn(find_other_caches);
                let sessions = scope.spawn(find_claude_sessions);
                let sim_devices = scope.spawn(simulator_devices);
                let whatsapp = scope.spawn(|| whatsapp_media().filter(|m| m.size > 0));
                let app_data = scope.spawn(app_data);

                let progress_tx = tx.clone();
                let progress_ctx = ctx.clone();
                let rows: Vec<Row> = scan_with(ALL_CATEGORIES, &mut |done, total, desc| {
                    let _ = progress_tx.send(Msg::ScanProgress(progress_label(
                        "Measured", done, total, desc,
                    )));
                    progress_ctx.request_repaint();
                })
                .unwrap_or_default()
                .into_iter()
                .map(|r| Row {
                    id: r.id,
                    category: r.category,
                    desc: r.desc,
                    path: r.path,
                    size: r.size,
                })
                .collect();
                // Show the caches now; the rest fills in when it lands.
                let _ = tx.send(Msg::CachesScanned {
                    rows,
                    disk: disk_free().unwrap_or((0, 0)),
                });
                let _ = tx.send(Msg::ScanProgress(
                    "Measuring logs, sessions, simulators and app data…".into(),
                ));
                ctx.request_repaint();

                let _ = tx.send(Msg::Scanned {
                    sims: sims.join().unwrap_or(0),
                    pty: pty_status(),
                    logs: logs.join().unwrap_or_default(),
                    other: other.join().unwrap_or_default(),
                    sessions: sessions.join().unwrap_or_default(),
                    blocked: blocked_folders(),
                    sim_devices: sim_devices.join().unwrap_or_default(),
                    whatsapp: whatsapp.join().unwrap_or(None),
                    app_data: app_data.join().unwrap_or_default(),
                });
                ctx.request_repaint();
            });
        });
    }

    fn start_docker_scan(&mut self) {
        self.docker_scanning = true;
        self.docker_progress.clear();
        let (tx, rx): (Sender<Msg>, Receiver<Msg>) = std::sync::mpsc::channel();
        self.docker_rx = Some(rx);
        let ctx = self.ctx.clone();
        thread::spawn(move || {
            let progress_tx = tx.clone();
            let progress_ctx = ctx.clone();
            let info = docker_info_with(&mut |step| {
                let _ = progress_tx.send(Msg::DockerProgress(format!("querying Docker ({step})…")));
                progress_ctx.request_repaint();
            });
            let _ = tx.send(Msg::DockerScanned(info));
            ctx.request_repaint();
        });
    }

    fn start_nm_scan(&mut self) {
        self.nm_scanning = true;
        self.nm_progress.clear();
        let (tx, rx): (Sender<Msg>, Receiver<Msg>) = std::sync::mpsc::channel();
        self.nm_rx = Some(rx);
        let ctx = self.ctx.clone();
        thread::spawn(move || {
            let dir_tx = tx.clone();
            let dir_ctx = ctx.clone();
            let found_count = std::cell::Cell::new(0usize);
            let mut last = Instant::now() - Duration::from_secs(1);
            let mut on_dir = |p: &Path| {
                if last.elapsed() >= Duration::from_millis(80) {
                    last = Instant::now();
                    let _ = dir_tx.send(Msg::NmProgress {
                        found: found_count.get(),
                        current: short_home(p),
                    });
                    dir_ctx.request_repaint();
                }
            };
            let found_tx = tx.clone();
            let found_ctx = ctx.clone();
            let mut on_found = |nm: &NodeModules| {
                found_count.set(found_count.get() + 1);
                let _ = found_tx.send(Msg::NmFound(nm.clone()));
                found_ctx.request_repaint();
            };
            let found = home()
                .map(|h| find_node_modules_with(&h, &mut on_dir, &mut on_found))
                .unwrap_or_default();
            let _ = tx.send(Msg::NmScanned(found));
            ctx.request_repaint();
        });
    }

    /// Walk repositories under $HOME. Opt-in: only ever started by an explicit
    /// click, never as part of the automatic first scan.
    fn start_git_scan(&mut self) {
        self.git_requested = true;
        self.git_scanning = true;
        self.git_progress.clear();
        let (tx, rx): (Sender<Msg>, Receiver<Msg>) = std::sync::mpsc::channel();
        self.git_rx = Some(rx);
        let ctx = self.ctx.clone();
        thread::spawn(move || {
            let dir_tx = tx.clone();
            let dir_ctx = ctx.clone();
            let mut last = Instant::now() - Duration::from_secs(1);
            let mut on_dir = |p: &Path| {
                if last.elapsed() >= Duration::from_millis(80) {
                    last = Instant::now();
                    let _ = dir_tx.send(Msg::GitProgress {
                        current: short_home(p),
                    });
                    dir_ctx.request_repaint();
                }
            };
            let found = home()
                .map(|h| find_git_repos_with(&h, &mut on_dir))
                .unwrap_or_default();
            let _ = tx.send(Msg::GitScanned(found));
            ctx.request_repaint();
        });
    }

    /// Walk Movies, Downloads and Desktop for big files. Opt-in, like the git
    /// scan: these are personal folders, and macOS may ask to allow access.
    fn start_big_scan(&mut self) {
        self.big_requested = true;
        self.big_scanning = true;
        self.big_progress.clear();
        let (tx, rx): (Sender<Msg>, Receiver<Msg>) = std::sync::mpsc::channel();
        self.big_rx = Some(rx);
        let ctx = self.ctx.clone();
        thread::spawn(move || {
            let dir_tx = tx.clone();
            let dir_ctx = ctx.clone();
            let mut last = Instant::now() - Duration::from_secs(1);
            let found = find_big_files_with(&mut |p: &Path| {
                if last.elapsed() >= Duration::from_millis(80) {
                    last = Instant::now();
                    let _ = dir_tx.send(Msg::BigProgress(format!("walking {}", short_home(p))));
                    dir_ctx.request_repaint();
                }
            });
            let _ = tx.send(Msg::BigScanned {
                found,
                blocked: blocked_big_file_roots(),
            });
            ctx.request_repaint();
        });
    }

    /// Every worktree found, flattened — the sections and the review both want
    /// the list without the per-repo nesting.
    fn worktrees(&self) -> impl Iterator<Item = &Worktree> {
        self.git_repos.iter().flat_map(|r| r.worktrees.iter())
    }

    // --- selection ------------------------------------------------------

    /// Every item that participates in the shared selection, in one list, so
    /// the library can do the aggregation and bulk-selection filtering.
    fn selectables(&self) -> Vec<Selectable> {
        let mut items = Vec::new();
        for r in self.rows.iter().filter(|r| r.size > 0) {
            items.push(Selectable::new(cache_key(r.id), r.size, Risk::Regenerable));
        }
        if let Some(d) = &self.docker {
            for (kind, _, size) in docker_prune_kinds(d) {
                items.push(Selectable::new(docker_key(kind), size, Risk::Conditional));
            }
        }
        for nm in &self.node_modules {
            items.push(Selectable::new(
                nm_key(&nm.path),
                nm.size,
                Risk::Conditional,
            ));
        }
        // Build dirs are regenerable wherever they sit — including inside an
        // UNSAFE worktree, where they are usually the bulk of the space. The
        // worktrees themselves are deliberately absent: removing one is an
        // individual decision with its own button, never a bulk tick.
        for b in self.worktrees().flat_map(|w| w.build.iter()) {
            items.push(Selectable::new(
                gitbuild_key(&b.path),
                b.size,
                Risk::Regenerable,
            ));
        }
        for l in &self.logs {
            items.push(Selectable::new(log_key(&l.path), l.size, Risk::Conditional));
        }
        for o in &self.other_caches {
            items.push(Selectable::new(
                other_key(&o.path),
                o.size,
                Risk::Conditional,
            ));
        }
        for s in &self.sessions {
            items.push(
                Selectable::new(session_key(&s.path), s.size, Risk::Conditional)
                    .locked(s.locked.is_some()),
            );
        }
        for d in &self.sim_devices {
            items.push(
                Selectable::new(sim_key(&d.udid), d.size, Risk::Conditional).locked(d.booted()),
            );
        }
        if self.sims > 0 && self.sim_devices.is_empty() {
            // Counted as an item but credited 0 bytes: the tree size is the
            // whole CoreSimulator folder, not what `delete unavailable` frees.
            items.push(Selectable::new("sims", 0, Risk::Conditional));
        }
        // Volumes are listed so bulk-selection filtering can *exclude* them.
        if let Some(d) = &self.docker {
            for v in &d.volumes {
                items.push(
                    Selectable::new(vol_key(&v.name), v.size, Risk::Irreversible).locked(v.in_use),
                );
            }
        }
        items
    }

    fn summary(&self) -> SelectionSummary {
        summarize(&self.selectables(), |k| self.selected.contains(k))
    }

    /// Total of the safe, regenerable caches — the headline number.
    fn safe_reclaimable(&self) -> u64 {
        self.rows
            .iter()
            .filter(|r| DEFAULT_CLEAN_CATEGORIES.contains(&r.category))
            .map(|r| r.size)
            .sum()
    }

    /// Preselect the regenerable caches a scan found. Re-derives only the
    /// cache portion of the selection — Advanced ticks (docker/nm/sims) are the
    /// user's own choices and survive a rescan.
    /// Bring the window forward for each menu bar request; open the review
    /// step for `show review` (now, or once the scan in flight lands).
    fn handle_window_requests(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.window_rx else { return };
        let requests: Vec<WindowRequest> = rx.try_iter().collect();
        for req in requests {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            if req == WindowRequest::ShowReview {
                if self.phase == Phase::Idle {
                    self.review = self.build_review();
                } else {
                    self.review_on_open = true;
                }
            }
        }
    }

    fn apply_recommended_selection(&mut self) {
        self.selected.retain(|k| !k.starts_with("cache:"));
        for r in self
            .rows
            .iter()
            .filter(|r| r.size > 0 && DEFAULT_CLEAN_CATEGORIES.contains(&r.category))
        {
            self.selected.insert(cache_key(r.id));
        }
    }

    fn toggle(&mut self, key: String) {
        if !self.selected.remove(&key) {
            self.selected.insert(key);
        }
    }

    // --- building and running work --------------------------------------

    /// Turn the current selection into a reviewable batch.
    fn build_review(&self) -> Option<Review> {
        let mut jobs: Vec<Job> = Vec::new();
        let mut groups: Vec<(String, usize, u64)> = Vec::new();
        let mut keys: Vec<String> = Vec::new();

        // Caches, grouped for the dialog by their display group.
        for (label, cats) in GROUPS {
            let picked: Vec<&Row> = self
                .rows
                .iter()
                .filter(|r| {
                    r.size > 0
                        && cats.contains(&r.category)
                        && self.selected.contains(&cache_key(r.id))
                })
                .collect();
            if picked.is_empty() {
                continue;
            }
            let bytes: u64 = picked.iter().map(|r| r.size).sum();
            groups.push((label.to_string(), picked.len(), bytes));
            for r in picked {
                keys.push(cache_key(r.id));
                jobs.push(Job::Cache {
                    id: r.id,
                    desc: r.desc.to_string(),
                    size: r.size,
                    path: r.path.clone(),
                });
            }
        }

        // Docker prune categories.
        if let Some(d) = &self.docker {
            let picked: Vec<(&'static str, &'static str, u64)> = docker_prune_kinds(d)
                .into_iter()
                .filter(|(kind, _, _)| self.selected.contains(&docker_key(kind)))
                .collect();
            if !picked.is_empty() {
                let bytes: u64 = picked.iter().map(|(_, _, s)| *s).sum();
                groups.push(("Docker".to_string(), picked.len(), bytes));
                for (kind, label, _) in picked {
                    keys.push(docker_key(kind));
                    jobs.push(Job::DockerPrune {
                        kind,
                        label: label.to_string(),
                    });
                }
            }
        }

        // node_modules.
        let nm: Vec<&NodeModules> = self
            .node_modules
            .iter()
            .filter(|n| self.selected.contains(&nm_key(&n.path)))
            .collect();
        if !nm.is_empty() {
            let bytes: u64 = nm.iter().map(|n| n.size).sum();
            groups.push(("node_modules".to_string(), nm.len(), bytes));
            for n in nm {
                keys.push(nm_key(&n.path));
                jobs.push(Job::NodeModules {
                    label: n.label.clone(),
                    path: n.path.clone(),
                    size: n.size,
                });
            }
        }

        // Git build dirs.
        let builds: Vec<&sweepmac::BuildDir> = self
            .worktrees()
            .flat_map(|w| w.build.iter())
            .filter(|b| self.selected.contains(&gitbuild_key(&b.path)))
            .collect();
        if !builds.is_empty() {
            let bytes: u64 = builds.iter().map(|b| b.size).sum();
            groups.push(("Git build dirs".to_string(), builds.len(), bytes));
            for b in builds {
                keys.push(gitbuild_key(&b.path));
                jobs.push(Job::BuildDir {
                    label: b.label.clone(),
                    path: b.path.clone(),
                    size: b.size,
                });
            }
        }

        // Runaway logs.
        let logs: Vec<&LogFile> = self
            .logs
            .iter()
            .filter(|l| self.selected.contains(&log_key(&l.path)))
            .collect();
        if !logs.is_empty() {
            let bytes: u64 = logs.iter().map(|l| l.size).sum();
            groups.push(("Runaway log files".to_string(), logs.len(), bytes));
            for l in logs {
                keys.push(log_key(&l.path));
                jobs.push(Job::TruncateLog {
                    label: l.label.clone(),
                    path: l.path.clone(),
                    size: l.size,
                });
            }
        }

        // Caches outside the catalogue.
        let others: Vec<&OtherCache> = self
            .other_caches
            .iter()
            .filter(|o| self.selected.contains(&other_key(&o.path)))
            .collect();
        if !others.is_empty() {
            let bytes: u64 = others.iter().map(|o| o.size).sum();
            groups.push(("Other caches".to_string(), others.len(), bytes));
            for o in others {
                keys.push(other_key(&o.path));
                jobs.push(Job::OtherCache {
                    label: o.label.clone(),
                    path: o.path.clone(),
                    size: o.size,
                });
            }
        }

        // Old Claude Code sessions — never a locked one.
        let sessions: Vec<&ClaudeSession> = self
            .sessions
            .iter()
            .filter(|s| s.locked.is_none() && self.selected.contains(&session_key(&s.path)))
            .collect();
        if !sessions.is_empty() {
            let bytes: u64 = sessions.iter().map(|s| s.size).sum();
            groups.push((
                "Old Claude Code sessions".to_string(),
                sessions.len(),
                bytes,
            ));
            for s in sessions {
                keys.push(session_key(&s.path));
                jobs.push(Job::ClaudeSession {
                    label: s.label.clone(),
                    path: s.path.clone(),
                    size: s.size,
                });
            }
        }

        // Simulator devices — never a booted one.
        let devices: Vec<&SimDevice> = self
            .sim_devices
            .iter()
            .filter(|d| !d.booted() && self.selected.contains(&sim_key(&d.udid)))
            .collect();
        if !devices.is_empty() {
            let bytes: u64 = devices.iter().map(|d| d.size).sum();
            groups.push(("Simulator devices".to_string(), devices.len(), bytes));
            for d in devices {
                keys.push(sim_key(&d.udid));
                jobs.push(Job::SimDevice {
                    udid: d.udid.clone(),
                    label: format!("{} ({})", d.name, d.runtime),
                    size: d.size,
                });
            }
        }

        if self.selected.contains("sims") && self.sims > 0 {
            // 0 bytes: only simctl knows how much of the tree is unavailable.
            groups.push(("iOS simulators".to_string(), 1, 0));
            keys.push("sims".to_string());
            jobs.push(Job::Simulators);
        }

        if jobs.is_empty() {
            return None;
        }
        let estimate = jobs.iter().map(|j| j.size()).sum();
        Some(Review {
            jobs,
            estimate,
            groups,
            keys,
        })
    }

    /// Run an approved batch of safe/conditional jobs on a worker thread.
    fn run_jobs(&mut self, jobs: Vec<Job>, estimate: u64) {
        self.phase = Phase::Working;
        self.log.clear();
        self.started = Some(Instant::now());
        self.last_progress = Some(Instant::now());
        self.activity_open = true;
        self.cancel.store(false, Ordering::Relaxed);
        self.status = format!("Cleaning {} item{}…", jobs.len(), w::plural(jobs.len()));
        let (tx, rx): (Sender<Msg>, Receiver<Msg>) = std::sync::mpsc::channel();
        self.work_rx = Some(rx);
        let ctx = self.ctx.clone();
        let cancel = Arc::clone(&self.cancel);
        thread::spawn(move || {
            let mut freed = 0u64;
            let mut failures = 0usize;
            let mut first_failure: Option<String> = None;
            let mut ran = 0usize;
            let count = jobs.len();
            for (i, job) in jobs.into_iter().enumerate() {
                if cancel.load(Ordering::Relaxed) {
                    let remaining = count - i;
                    let _ = tx.send(Msg::Log(format!(
                        "cancelled — {remaining} item{} not run",
                        w::plural(remaining)
                    )));
                    break;
                }
                let _ = tx.send(Msg::Progress {
                    done: i,
                    total: count,
                    label: job.label(),
                });
                ctx.request_repaint();
                match job {
                    Job::Cache {
                        id,
                        desc,
                        size,
                        path,
                    } => {
                        let _ = tx.send(Msg::Log(format!("clean {}", path.display())));
                        ctx.request_repaint();
                        match target_by_id(id).map(|t| clean_target(t, &path)) {
                            Some(Ok(left)) => {
                                let gone = size.saturating_sub(left);
                                freed += gone;
                                let _ = tx
                                    .send(Msg::Log(format!("  cleaned {desc} ({})", human(gone))));
                            }
                            Some(Err(e)) => {
                                failures += 1;
                                let _ = tx.send(Msg::Log(format!("  FAILED to clean {desc}: {e}")));
                                if failures == 1 {
                                    first_failure = Some(format!("{desc}: {e}"));
                                }
                            }
                            None => {
                                failures += 1;
                                let _ = tx.send(Msg::Log(format!("  FAILED to clean {desc}")));
                            }
                        }
                    }
                    Job::DockerPrune { kind, label } => {
                        let args: &[&str] = match kind {
                            "builder" => &["builder", "prune", "-af"],
                            "image" => &["image", "prune", "-af"],
                            "container" => &["container", "prune", "-f"],
                            "network" => &["network", "prune", "-f"],
                            _ => &[],
                        };
                        let _ = tx.send(Msg::Log(format!("$ docker {} — {label}", args.join(" "))));
                        ctx.request_repaint();
                        let (ok, lines) =
                            stream_capture(&tx, &ctx, &cancel, sweepmac::docker_bin(), args);
                        if !ok {
                            failures += 1;
                        } else if reclaimed_nothing(&lines) {
                            let _ = tx.send(Msg::Log(format!("  {}", nothing_pruned(kind))));
                        }
                    }
                    Job::NodeModules { label, path, size } => {
                        let _ = tx.send(Msg::Log(format!("rm -rf {}", path.display())));
                        ctx.request_repaint();
                        match std::fs::remove_dir_all(&path) {
                            Ok(()) => {
                                freed += size;
                                let _ = tx
                                    .send(Msg::Log(format!("  removed {label} ({})", human(size))));
                                let _ = tx.send(Msg::NmRemoved { path });
                            }
                            Err(e) => {
                                failures += 1;
                                let _ = tx.send(Msg::Log(format!("  FAILED {label}: {e}")));
                            }
                        }
                    }
                    Job::BuildDir { label, path, size } => {
                        let _ = tx.send(Msg::Log(format!("rm -rf {}", path.display())));
                        ctx.request_repaint();
                        match clean_build_dir(&path) {
                            Ok(()) => {
                                freed += size;
                                let _ = tx
                                    .send(Msg::Log(format!("  removed {label} ({})", human(size))));
                            }
                            Err(e) => {
                                failures += 1;
                                let _ = tx.send(Msg::Log(format!("  FAILED {label}: {e}")));
                            }
                        }
                    }
                    Job::TruncateLog { label, path, size } => {
                        let _ = tx.send(Msg::Log(format!("truncate {}", path.display())));
                        ctx.request_repaint();
                        match truncate_log(&path) {
                            Ok(()) => {
                                freed += size;
                                let _ = tx
                                    .send(Msg::Log(format!("  emptied {label} ({})", human(size))));
                            }
                            Err(e) => {
                                failures += 1;
                                let _ = tx.send(Msg::Log(format!("  FAILED {label}: {e}")));
                            }
                        }
                    }
                    Job::OtherCache { label, path, size } => {
                        let _ = tx.send(Msg::Log(format!("clear {}", path.display())));
                        ctx.request_repaint();
                        match clear_other_cache(&path) {
                            Ok(()) => {
                                freed += size;
                                let _ = tx
                                    .send(Msg::Log(format!("  cleared {label} ({})", human(size))));
                            }
                            Err(e) => {
                                failures += 1;
                                let _ = tx.send(Msg::Log(format!("  FAILED {label}: {e}")));
                            }
                        }
                    }
                    Job::ClaudeSession { label, path, size } => {
                        let _ = tx.send(Msg::Log(format!("delete {}", path.display())));
                        ctx.request_repaint();
                        match remove_claude_session(&path) {
                            Ok(()) => {
                                freed += size;
                                let _ = tx
                                    .send(Msg::Log(format!("  deleted {label} ({})", human(size))));
                            }
                            Err(e) => {
                                failures += 1;
                                let _ = tx.send(Msg::Log(format!("  FAILED {label}: {e}")));
                            }
                        }
                    }
                    Job::SimDevice { udid, label, size } => {
                        let _ = tx.send(Msg::Log(format!("$ xcrun simctl delete {udid}")));
                        ctx.request_repaint();
                        match delete_simulator(&udid) {
                            Ok(_) => {
                                freed += size;
                                let _ = tx
                                    .send(Msg::Log(format!("  deleted {label} ({})", human(size))));
                            }
                            Err(e) => {
                                failures += 1;
                                let _ = tx.send(Msg::Log(format!("  FAILED {label}: {e}")));
                            }
                        }
                    }
                    Job::Simulators => {
                        // `delete unavailable` only removes devices whose
                        // runtime was itself deleted (an Xcode/runtime
                        // update) — it exits 0 with no output whether or not
                        // there was anything to do, so without this check a
                        // machine with none looks identical to a failure.
                        match sweepmac::simctl_unavailable_count() {
                            Some(0) => {
                                let _ = tx.send(Msg::Log(
                                    "no unavailable simulators to remove — only devices \
                                     orphaned by a removed Xcode/runtime qualify; the rest \
                                     of this folder is real, available device data"
                                        .into(),
                                ));
                            }
                            Some(n) => {
                                let _ = tx.send(Msg::Log(format!(
                                    "$ xcrun simctl delete unavailable ({n} unavailable device{})",
                                    w::plural(n)
                                )));
                                ctx.request_repaint();
                                if stream(
                                    &tx,
                                    &ctx,
                                    &cancel,
                                    "xcrun",
                                    &["simctl", "delete", "unavailable"],
                                ) {
                                    let _ = tx.send(Msg::Log(format!(
                                        "  removed {n} unavailable device{}",
                                        w::plural(n)
                                    )));
                                } else {
                                    failures += 1;
                                }
                            }
                            None => {
                                failures += 1;
                                let _ = tx.send(Msg::Log(
                                    "could not query simctl for unavailable devices".into(),
                                ));
                            }
                        }
                    }
                }
                ran += 1;
                ctx.request_repaint();
            }
            let cancelled = cancel.load(Ordering::Relaxed) && ran < count;
            let ok = failures == 0 && !cancelled;
            let summary = if cancelled {
                format!(
                    "Cancelled after {ran} of {count} item{} · {} reclaimed",
                    w::plural(ran),
                    human(freed)
                )
            } else if ok {
                if freed > 0 {
                    format!(
                        "Cleaned {count} item{} · {}",
                        w::plural(count),
                        human(freed)
                    )
                } else {
                    format!("Cleaned {count} item{}", w::plural(count))
                }
            } else {
                let head = format!(
                    "{failures} of {count} item{} failed · {} reclaimed",
                    w::plural(count),
                    human(freed)
                );
                match (failures, &first_failure) {
                    (1, Some(why)) => format!("{head} · {why}"),
                    _ => head,
                }
            };
            let _ = tx.send(Msg::Done {
                freed,
                ok,
                summary,
                rescan: true,
            });
            let _ = estimate;
            ctx.request_repaint();
        });
    }

    /// Run an irreversible action after its own explicit confirmation.
    fn run_danger(&mut self, d: Danger) {
        self.phase = Phase::Working;
        self.log.clear();
        self.started = Some(Instant::now());
        self.last_progress = Some(Instant::now());
        self.activity_open = true;
        self.cancel.store(false, Ordering::Relaxed);
        let (tx, rx): (Sender<Msg>, Receiver<Msg>) = std::sync::mpsc::channel();
        self.work_rx = Some(rx);
        let ctx = self.ctx.clone();
        let cancel = Arc::clone(&self.cancel);
        match d {
            Danger::ClaudeVm { bundle, .. } => self.run_delete_claude_vm(bundle, tx),
            Danger::DockerVolumes { names, total } => {
                self.status = format!(
                    "Deleting {} volume{} permanently…",
                    names.len(),
                    w::plural(names.len())
                );
                thread::spawn(move || {
                    let count = names.len();
                    for name in &names {
                        let _ = tx.send(Msg::Log(format!("$ docker volume rm {name}")));
                        ctx.request_repaint();
                        let _ = stream(
                            &tx,
                            &ctx,
                            &cancel,
                            sweepmac::docker_bin(),
                            &["volume", "rm", name],
                        );
                    }
                    let _ = tx.send(Msg::Done {
                        freed: 0,
                        ok: true,
                        summary: format!(
                            "Deleted {count} volume{} permanently ({})",
                            w::plural(count),
                            human(total)
                        ),
                        rescan: true,
                    });
                    ctx.request_repaint();
                });
            }
            Danger::AppMedia { media } => {
                self.status = format!("Clearing {}…", media.label);
                thread::spawn(move || {
                    let _ = tx.send(Msg::Log(format!("clear {}", media.path.display())));
                    ctx.request_repaint();
                    let (ok, freed, summary) = match clear_app_media(&media) {
                        Ok(()) => (
                            true,
                            media.size,
                            format!("Cleared {} ({})", media.label, human(media.size)),
                        ),
                        Err(e) => {
                            let _ = tx.send(Msg::Log(format!("  FAILED: {e}")));
                            (false, 0, format!("Could not clear {}: {e}", media.label))
                        }
                    };
                    let _ = cancel;
                    let _ = tx.send(Msg::Done {
                        freed,
                        ok,
                        summary,
                        rescan: true,
                    });
                    ctx.request_repaint();
                });
            }
        }
    }

    /// Quit Claude, then delete its VM image once the VM has let go of it.
    fn run_delete_claude_vm(&mut self, bundle: PathBuf, tx: Sender<Msg>) {
        self.status = "Quitting Claude…".into();
        let ctx = self.ctx.clone();
        let cancel = Arc::clone(&self.cancel);
        thread::spawn(move || {
            let _ = tx.send(Msg::Log("quit Claude".into()));
            ctx.request_repaint();
            let result = quit_app("Claude", CLAUDE_QUIT_WAIT, &cancel).and_then(|()| {
                let _ = tx.send(Msg::Log(format!("delete VM image in {}", bundle.display())));
                ctx.request_repaint();
                delete_claude_vm_image(&bundle, CLAUDE_VM_STOP_WAIT)
            });
            let (ok, freed, summary) = match result {
                Ok(n) => (true, n, format!("Deleted Claude's VM image ({})", human(n))),
                Err(e) => {
                    let _ = tx.send(Msg::Log(format!("  FAILED: {e}")));
                    (false, 0, format!("Could not delete Claude's VM image: {e}"))
                }
            };
            let _ = tx.send(Msg::Done {
                freed,
                ok,
                summary,
                rescan: true,
            });
            ctx.request_repaint();
        });
    }

    fn run_docker_action(&mut self, a: DockerAction) {
        self.phase = Phase::Working;
        self.log.clear();
        self.started = Some(Instant::now());
        self.last_progress = Some(Instant::now());
        self.activity_open = true;
        self.cancel.store(false, Ordering::Relaxed);
        let (tx, rx): (Sender<Msg>, Receiver<Msg>) = std::sync::mpsc::channel();
        self.work_rx = Some(rx);
        let ctx = self.ctx.clone();
        let cancel = Arc::clone(&self.cancel);
        match a {
            DockerAction::RemoveImages { ids, names, total } => {
                self.status = format!("Removing {} image{}…", names.len(), w::plural(names.len()));
                thread::spawn(move || {
                    let count = names.len();
                    let _ = tx.send(Msg::Log(format!("$ docker rmi {}", ids.join(" "))));
                    ctx.request_repaint();
                    let mut args = vec!["rmi"];
                    args.extend(ids.iter().map(|s| s.as_str()));
                    let ok = stream(&tx, &ctx, &cancel, sweepmac::docker_bin(), &args);
                    let summary = if ok {
                        format!(
                            "Removed {count} image{} ({})",
                            w::plural(count),
                            human(total)
                        )
                    } else {
                        format!(
                            "Removing {count} image{} failed — view details",
                            w::plural(count)
                        )
                    };
                    let _ = tx.send(Msg::Done {
                        freed: 0,
                        ok,
                        summary,
                        rescan: true,
                    });
                    ctx.request_repaint();
                });
            }
        }
    }

    /// Remove one SAFE worktree after its own confirmation. The library
    /// archives the tip as a tag before anything is deleted.
    fn run_remove_worktree(&mut self, r: RemoveWorktree) {
        self.phase = Phase::Working;
        self.log.clear();
        self.started = Some(Instant::now());
        self.last_progress = Some(Instant::now());
        self.activity_open = true;
        self.cancel.store(false, Ordering::Relaxed);
        self.status = format!("Removing {}…", r.wt.label);
        let (tx, rx): (Sender<Msg>, Receiver<Msg>) = std::sync::mpsc::channel();
        self.work_rx = Some(rx);
        let ctx = self.ctx.clone();
        thread::spawn(move || {
            let total = r.wt.total;
            let label = r.wt.label.clone();
            let (ok, summary) = match remove_worktree(&r.wt) {
                Ok(log) => {
                    for line in log.lines() {
                        let _ = tx.send(Msg::Log(line.to_string()));
                    }
                    (true, format!("Removed {label} · {}", human(total)))
                }
                Err(e) => {
                    let _ = tx.send(Msg::Log(e.clone()));
                    (false, format!("Could not remove {label}: {e}"))
                }
            };
            let _ = tx.send(Msg::Done {
                freed: if ok { total } else { 0 },
                ok,
                summary,
                rescan: true,
            });
            ctx.request_repaint();
        });
    }

    fn run_pty(&mut self, persist: bool) {
        self.phase = Phase::Working;
        self.log.clear();
        self.started = Some(Instant::now());
        self.last_progress = Some(Instant::now());
        self.activity_open = true;
        self.cancel.store(false, Ordering::Relaxed);
        self.status = "Waiting for your admin password…".into();
        let (tx, rx): (Sender<Msg>, Receiver<Msg>) = std::sync::mpsc::channel();
        self.work_rx = Some(rx);
        let ctx = self.ctx.clone();
        thread::spawn(move || {
            let action = if persist {
                persist_pty_limit(PTY_TARGET)
            } else {
                raise_pty_limit(PTY_TARGET)
            };
            let (ok, summary) = match action {
                Ok(_) => {
                    let extra = if persist {
                        " (persisted to /etc/sysctl.conf)"
                    } else {
                        ""
                    };
                    let _ = tx.send(Msg::Log(format!(
                        "kern.tty.ptmx_max set to {PTY_TARGET}{extra}"
                    )));
                    (true, format!("Terminal limit raised to {PTY_TARGET}"))
                }
                Err(e) if e == "cancelled" => {
                    let _ = tx.send(Msg::Log("cancelled at the password prompt".into()));
                    (false, "Cancelled at the password prompt".to_string())
                }
                Err(e) => {
                    let _ = tx.send(Msg::Log(e.clone()));
                    (false, format!("Could not raise the terminal limit: {e}"))
                }
            };
            let _ = tx.send(Msg::Done {
                freed: 0,
                ok,
                summary,
                rescan: false,
            });
            ctx.request_repaint();
        });
    }

    /// `fstrim` inside the Colima VM, so space a Docker prune freed in the VM
    /// leaves the disk image on the Mac. Deletes nothing; rescans afterwards so
    /// the Colima row shows the new size.
    fn run_trim_colima(&mut self) {
        self.phase = Phase::Working;
        self.log.clear();
        self.started = Some(Instant::now());
        self.last_progress = Some(Instant::now());
        self.activity_open = true;
        self.cancel.store(false, Ordering::Relaxed);
        self.status = "Trimming the Colima VM disk…".into();
        let (tx, rx): (Sender<Msg>, Receiver<Msg>) = std::sync::mpsc::channel();
        self.work_rx = Some(rx);
        let ctx = self.ctx.clone();
        thread::spawn(move || {
            let _ = tx.send(Msg::Log("colima ssh -- sudo fstrim -a".into()));
            ctx.request_repaint();
            let (freed, ok, summary) = match trim_colima_disk() {
                Ok(0) => (
                    0,
                    true,
                    "Colima disk trimmed: nothing to hand back. Prune Docker first \
                     (Advanced developer cleanup), then trim again."
                        .to_string(),
                ),
                Ok(n) => (n, true, format!("Colima disk trimmed, {} freed", human(n))),
                Err(e) => {
                    let _ = tx.send(Msg::Log(e.clone()));
                    (0, false, format!("Could not trim the Colima disk: {e}"))
                }
            };
            let _ = tx.send(Msg::Done {
                freed,
                ok,
                summary,
                rescan: true,
            });
            ctx.request_repaint();
        });
    }

    fn elapsed_secs(&self) -> u64 {
        self.started.map(|t| t.elapsed().as_secs()).unwrap_or(0)
    }

    /// A reassurance line once one item has held the spinner a while, so a
    /// slow (not hung) operation doesn't read as stuck.
    fn stall_hint(&self) -> Option<String> {
        if self.phase != Phase::Working {
            return None;
        }
        let secs = self.last_progress?.elapsed().as_secs();
        (secs > 60).then(|| {
            format!("still on this item for {secs}s — large caches can take several minutes")
        })
    }

    /// Human age of the last completed scan, e.g. "just now", "4 min ago".
    fn last_scan_age(&self) -> Option<String> {
        let secs = self.last_scan?.elapsed().as_secs();
        Some(match secs {
            0..=20 => "just now".to_string(),
            21..=90 => "a minute ago".to_string(),
            _ if secs < 3600 => format!("{} min ago", secs / 60),
            _ => format!("{}h ago", secs / 3600),
        })
    }

    fn push_activity(&mut self, ok: bool, summary: String) {
        let detail = std::mem::take(&mut self.log);
        self.activity.push(Activity {
            ok,
            summary,
            detail,
        });
        let overflow = self.activity.len().saturating_sub(20);
        if overflow > 0 {
            self.activity.drain(0..overflow);
        }
        // Surface the result: the section opens itself once there is news.
        self.activity_open = true;
    }

    fn poll(&mut self) {
        let mut batch: Vec<Msg> = Vec::new();
        if let Some(rx) = &self.rx {
            while let Ok(msg) = rx.try_recv() {
                batch.push(msg);
            }
        }
        if let Some(rx) = &self.work_rx {
            while let Ok(msg) = rx.try_recv() {
                batch.push(msg);
            }
        }
        for msg in batch {
            match msg {
                Msg::Log(line) => {
                    self.log.push(line);
                    let overflow = self.log.len().saturating_sub(400);
                    if overflow > 0 {
                        self.log.drain(0..overflow);
                    }
                    self.last_progress = Some(Instant::now());
                }
                Msg::Progress { done, total, label } => {
                    self.status = progress_label("Cleaning", done, total, &label);
                    self.last_progress = Some(Instant::now());
                }
                Msg::ScanProgress(s) => {
                    if self.phase == Phase::Scanning {
                        self.status = s;
                    }
                }
                Msg::CachesScanned { rows, disk } => {
                    self.rows = rows;
                    self.disk = disk;
                    self.apply_recommended_selection();
                }
                Msg::Scanned {
                    sims,
                    pty,
                    logs,
                    other,
                    sessions,
                    blocked,
                    sim_devices,
                    whatsapp,
                    app_data,
                } => {
                    self.app_data = app_data;
                    self.sims = sims;
                    self.pty = pty;
                    // Drop ticks for items that are gone (emptied, deleted).
                    let live: HashSet<String> = logs
                        .iter()
                        .map(|l| log_key(&l.path))
                        .chain(other.iter().map(|o| other_key(&o.path)))
                        .chain(
                            sessions
                                .iter()
                                .filter(|s| s.locked.is_none())
                                .map(|s| session_key(&s.path)),
                        )
                        .chain(sim_devices.iter().map(|d| sim_key(&d.udid)))
                        .collect();
                    self.selected.retain(|k| {
                        !["log:", "other:", "session:", "sim:"]
                            .iter()
                            .any(|p| k.starts_with(p))
                            || live.contains(k)
                    });
                    self.logs = logs;
                    self.other_caches = other;
                    self.sessions = sessions;
                    self.blocked = blocked;
                    self.sim_devices = sim_devices;
                    self.whatsapp = whatsapp;
                    // A worker may have started while this scan was in flight;
                    // its Done, not the scan, ends the Working phase then.
                    if self.phase == Phase::Scanning {
                        self.phase = Phase::Idle;
                        self.started = None;
                        self.status =
                            format!("{} safely reclaimable", human(self.safe_reclaimable()));
                    }
                    self.last_scan = Some(Instant::now());
                    self.rx = None;
                    if std::mem::take(&mut self.review_on_open) {
                        self.review = self.build_review();
                    }
                }
                Msg::Done {
                    freed,
                    ok,
                    summary,
                    rescan,
                } => {
                    self.phase = Phase::Idle;
                    self.started = None;
                    self.last_progress = None;
                    self.vol_selected.clear();
                    self.img_selected.clear();
                    self.danger_ack = false;
                    self.push_activity(ok, summary);
                    self.status = if freed > 0 {
                        format!("Reclaimed {}", human(freed))
                    } else {
                        "Done".into()
                    };
                    self.work_rx = None;
                    if rescan {
                        // Refresh totals and the selection from reality.
                        self.start_scan();
                        self.start_docker_scan();
                        // Only re-walk repositories if the user opted in once.
                        if self.git_requested {
                            self.start_git_scan();
                        }
                    } else {
                        self.pty = pty_status();
                    }
                }
                Msg::NmRemoved { path } => {
                    self.node_modules.retain(|n| n.path != path);
                    self.selected.remove(&nm_key(&path));
                }
                // Handled by their own channel loops below — this batch only
                // ever sees these via `rx`/`work_rx` if a variant is later
                // wired to the wrong sender, so treat that case as a no-op.
                Msg::DockerScanned(_)
                | Msg::NmScanned(_)
                | Msg::GitScanned(_)
                | Msg::NmProgress { .. }
                | Msg::NmFound(_)
                | Msg::GitProgress { .. }
                | Msg::DockerProgress(_)
                | Msg::BigProgress(_)
                | Msg::BigScanned { .. } => {}
            }
        }

        let mut big_batch: Vec<Msg> = Vec::new();
        if let Some(rx) = &self.big_rx {
            while let Ok(msg) = rx.try_recv() {
                big_batch.push(msg);
            }
        }
        for msg in big_batch {
            match msg {
                Msg::BigProgress(s) => self.big_progress = s,
                Msg::BigScanned { found, blocked } => {
                    self.big_files = found;
                    self.big_blocked = blocked;
                    self.big_scanning = false;
                    self.big_progress.clear();
                    self.big_rx = None;
                }
                _ => {}
            }
        }

        let mut nm_batch: Vec<Msg> = Vec::new();
        if let Some(rx) = &self.nm_rx {
            while let Ok(msg) = rx.try_recv() {
                nm_batch.push(msg);
            }
        }
        for msg in nm_batch {
            match msg {
                Msg::NmProgress { found, current } => {
                    self.nm_progress = format!("{found} found · {current}");
                }
                Msg::NmFound(nm) => {
                    if !self.node_modules.iter().any(|n| n.path == nm.path) {
                        self.node_modules.push(nm);
                        self.node_modules.sort_by_key(|n| std::cmp::Reverse(n.size));
                    }
                }
                Msg::NmScanned(found) => {
                    // Authoritative and already sorted — replaces the
                    // incrementally-streamed rows above.
                    self.node_modules = found;
                    self.nm_scanning = false;
                    self.nm_progress.clear();
                    self.nm_rx = None;
                }
                _ => {}
            }
        }

        let mut git_batch: Vec<Msg> = Vec::new();
        if let Some(rx) = &self.git_rx {
            while let Ok(msg) = rx.try_recv() {
                git_batch.push(msg);
            }
        }
        for msg in git_batch {
            match msg {
                Msg::GitProgress { current } => {
                    self.git_progress = format!("walking {current}");
                }
                Msg::GitScanned(found) => {
                    // Drop selections for build dirs that no longer exist.
                    let live: HashSet<String> = found
                        .iter()
                        .flat_map(|r| r.worktrees.iter())
                        .flat_map(|w| w.build.iter())
                        .map(|b| gitbuild_key(&b.path))
                        .collect();
                    self.selected
                        .retain(|k| !k.starts_with("gitbuild:") || live.contains(k));
                    self.git_repos = found;
                    self.git_scanning = false;
                    self.git_progress.clear();
                    self.git_rx = None;
                }
                _ => {}
            }
        }

        let mut docker_batch: Vec<Msg> = Vec::new();
        if let Some(rx) = &self.docker_rx {
            while let Ok(msg) = rx.try_recv() {
                docker_batch.push(msg);
            }
        }
        for msg in docker_batch {
            match msg {
                Msg::DockerProgress(s) => {
                    self.docker_progress = s;
                }
                Msg::DockerScanned(info) => {
                    self.docker = info;
                    self.docker_scanning = false;
                    self.docker_progress.clear();
                    self.docker_rx = None;
                }
                _ => {}
            }
        }
    }
}

/// Everything a render pass wants to change about app state, collected while
/// the UI holds `&self` and applied once the borrow ends.
#[derive(Default)]
struct Effects {
    /// Shared-selection keys to toggle.
    toggles: Vec<String>,
    vol_toggles: Vec<String>,
    img_toggles: Vec<String>,
    img_set_all: Option<bool>,
    /// `Some(select)` when the git section's select-all was clicked.
    git_set_all: Option<bool>,
    request_images: bool,
    request_volumes: bool,
    /// `Some(persist)` when a pty action was clicked.
    pty_action: Option<bool>,
    rescan_nm: bool,
    rescan_git: bool,
    /// A single worktree the user asked to remove.
    remove_wt: Option<Worktree>,
    /// Tick every simulator device unused for SIM_IDLE_DAYS or more.
    sim_select_idle: bool,
    /// Start (or repeat) the opt-in big-file walk.
    rescan_big: bool,
    /// Show this file in Finder.
    reveal: Option<PathBuf>,
    /// Open the confirmation for clearing WhatsApp media.
    request_media: bool,
    /// Open this app (an app-data row's "Open …").
    open_app: Option<&'static str>,
    /// Trim the Colima VM disk.
    trim_colima: bool,
    /// Open the confirmation for deleting Claude's VM image.
    request_claude_vm: bool,
    /// Open System Settings at Full Disk Access.
    open_privacy: bool,
}

/// How long Claude gets to quit. It may ask the user to confirm first.
const CLAUDE_QUIT_WAIT: Duration = Duration::from_secs(60);
/// How long its VM gets to stop after that.
const CLAUDE_VM_STOP_WAIT: Duration = Duration::from_secs(30);

/// Ask `/Applications/<name>.app` to quit, as Cmd-Q would, and wait until it
/// has. Never forces it: an app that stays open is an error. An app that isn't
/// running is fine.
fn quit_app(name: &str, wait: Duration, cancel: &AtomicBool) -> Result<(), String> {
    let main_exe = format!("/{name}.app/Contents/MacOS/{name}");
    let pids = || -> Result<Vec<i32>, String> {
        let out = Command::new("/bin/ps")
            .args(["-axww", "-o", "pid=,comm="])
            .output()
            .map_err(|e| format!("could not check whether {name} is running: {e}"))?;
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.trim().split_once(' '))
            .filter(|(_, exe)| exe.trim().ends_with(&main_exe))
            .filter_map(|(pid, _)| pid.parse().ok())
            .collect())
    };
    for pid in pids()? {
        if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
            app.terminate();
        }
    }
    let deadline = Instant::now() + wait;
    while !pids()?.is_empty() {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled, nothing was deleted".into());
        }
        if Instant::now() >= deadline {
            return Err(format!("{name} is still open, so nothing was deleted"));
        }
        thread::sleep(Duration::from_millis(300));
    }
    Ok(())
}

/// Display groups for cache categories, in first-screen order.
const GROUPS: &[(&str, &[&str])] = &[
    ("Developer caches", &["dev", "xcode"]),
    ("System caches", &["system", "macos"]),
    ("App caches", &["app"]),
    ("Downloaded ML models", &["models"]),
    ("Python environments", &["envs"]),
];

fn cache_key(id: &str) -> String {
    format!("cache:{id}")
}
fn docker_key(kind: &str) -> String {
    format!("docker:{kind}")
}
fn nm_key(p: &std::path::Path) -> String {
    format!("nm:{}", p.display())
}
fn gitbuild_key(p: &std::path::Path) -> String {
    format!("gitbuild:{}", p.display())
}
fn vol_key(name: &str) -> String {
    format!("vol:{name}")
}
fn log_key(p: &std::path::Path) -> String {
    format!("log:{}", p.display())
}
fn other_key(p: &std::path::Path) -> String {
    format!("other:{}", p.display())
}
fn session_key(p: &std::path::Path) -> String {
    format!("session:{}", p.display())
}
fn sim_key(udid: &str) -> String {
    format!("sim:{udid}")
}

/// "unused 84 days", "booted now", … for a simulator row.
fn sim_note(d: &SimDevice) -> String {
    if d.booted() {
        "booted now".to_string()
    } else if !d.available {
        "unavailable — its runtime was removed".to_string()
    } else {
        match d.idle_days {
            Some(0) => "used today".to_string(),
            Some(1) => "unused 1 day".to_string(),
            Some(n) => format!("unused {n} days"),
            None => "never used".to_string(),
        }
    }
}

/// Display path for a progress line, shortened to `~/…` under the home
/// directory. A local echo of the library's private `short_label`: it isn't
/// exported, and this is small enough not to be worth widening its API for.
fn short_home(p: &Path) -> String {
    home()
        .ok()
        .and_then(|h| p.strip_prefix(&h).ok())
        .map(|rel| format!("~/{}", rel.display()))
        .unwrap_or_else(|| p.display().to_string())
}

/// The Docker prune categories shown in Advanced, with their reclaimable size.
fn docker_prune_kinds(d: &DockerInfo) -> Vec<(&'static str, &'static str, u64)> {
    vec![
        ("builder", "Build cache", d.build_cache),
        // Containers before images: a stopped container still references its
        // image, so `image prune` can free nothing until the container is gone.
        ("container", "Stopped containers", d.containers),
        ("image", "Unused images", d.images),
        ("network", "Unused networks", 0),
    ]
}

/// The window's sweepmac mark: the same alpha-mask glyph the menu bar uses, so
/// the two front-ends read as one product. It is tinted by the text colour at
/// draw time, which is why the mask is loaded rather than a coloured icon.
fn load_mark(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let (rgba, px) = sweepmac::tray_template_rgba(54)?;
    let size = px as usize;
    // Tinting multiplies, so a black mask would stay black: keep the alpha and
    // make the covered pixels white.
    let white: Vec<u8> = rgba.chunks(4).flat_map(|p| [255, 255, 255, p[3]]).collect();
    let image = egui::ColorImage::from_rgba_unmultiplied([size, size], &white);
    Some(ctx.load_texture("sweepmac-mark", image, egui::TextureOptions::LINEAR))
}

// --- rendering -----------------------------------------------------------

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_window_requests(ctx);
        self.poll();
        if self.phase != Phase::Idle {
            ctx.request_repaint();
        }
        // Follow a system appearance change without a restart.
        let wanted = resolve_tokens(ctx);
        if wanted != self.tokens {
            self.tokens = wanted;
            style::install(ctx, &self.tokens);
        }

        self.top_panel(ctx);
        self.bottom_panel(ctx);
        self.central(ctx);
        self.review_dialog(ctx);
        self.danger_dialog(ctx);
        self.docker_action_dialog(ctx);
        self.remove_worktree_dialog(ctx);
    }
}

impl App {
    fn top_panel(&mut self, ctx: &egui::Context) {
        let t = self.tokens;
        egui::TopBottomPanel::top("header")
            .frame(
                egui::Frame::default()
                    .fill(t.canvas)
                    .inner_margin(egui::Margin::symmetric(style::GUTTER, style::PANEL_PAD_Y)),
            )
            .show(ctx, |ui| {
                let right_text = if self.phase == Phase::Scanning {
                    Some(self.status.clone())
                } else {
                    self.last_scan_age().map(|a| format!("Scanned {a}"))
                };
                let res = w::header(
                    ui,
                    &t,
                    self.mark.as_ref(),
                    right_text.as_deref(),
                    self.phase != Phase::Idle,
                );
                if res.rescan_clicked {
                    self.start_scan();
                    self.start_docker_scan();
                    self.start_nm_scan();
                }
                ui.add_space(14.0);
                let warnings = self.warnings();
                let low_space = warnings
                    .iter()
                    .any(|w| matches!(w, Warning::LowFreeSpace { .. }));
                let oversized: Vec<String> = warnings
                    .iter()
                    .filter(|w| matches!(w, Warning::TargetOver { .. }))
                    .map(|w| w.message())
                    .collect();
                w::storage_summary(
                    ui,
                    &t,
                    w::Storage {
                        safe_reclaimable: self.safe_reclaimable(),
                        selected: self.summary().bytes,
                        disk: self.disk,
                        scanning: self.phase == Phase::Scanning,
                        low_space,
                        oversized: &oversized,
                    },
                );
            });
    }

    fn bottom_panel(&mut self, ctx: &egui::Context) {
        let t = self.tokens;
        egui::TopBottomPanel::bottom("actions")
            .frame(
                egui::Frame::default()
                    .fill(t.canvas)
                    .inner_margin(egui::Margin::symmetric(style::GUTTER, 12.0))
                    .stroke(egui::Stroke::new(1.0_f32, t.divider)),
            )
            .show(ctx, |ui| {
                let summary = self.summary();
                let busy = self.phase == Phase::Working;
                let busy_label = busy.then(|| match self.stall_hint() {
                    Some(hint) => format!("{} · {hint}", self.status),
                    None => self.status.clone(),
                });
                let enabled = action_enabled(summary, busy);
                let cancel_pending = self.cancel.load(Ordering::Relaxed);
                let res = w::action_bar(
                    ui,
                    &t,
                    summary,
                    enabled,
                    busy_label.as_deref(),
                    cancel_pending,
                );
                if res.review_clicked {
                    self.review = self.build_review();
                }
                if res.cancel_clicked {
                    self.cancel.store(true, Ordering::Relaxed);
                    self.status = "Cancelling after the current item…".into();
                }
            });
    }

    fn central(&mut self, ctx: &egui::Context) {
        let t = self.tokens;
        egui::CentralPanel::default()
            .frame(
                egui::Frame::default()
                    .fill(t.canvas)
                    .inner_margin(egui::Margin::symmetric(style::GUTTER, 4.0)),
            )
            .show(ctx, |ui| {
                if self.phase == Phase::Scanning && self.rows.is_empty() {
                    ui.centered_and_justified(|ui| {
                        ui.vertical_centered(|ui| {
                            ui.add(egui::Spinner::new().size(26.0).color(t.text_muted));
                            ui.add_space(8.0);
                            ui.label(style::meta(&t, &self.status));
                        });
                    });
                    return;
                }

                // Deferred effects: collected while rendering, applied after.
                let mut fx = Effects::default();

                // Only buttons that START work are gated while an operation
                // runs — checkboxes stay live (a confirmed batch is snapshotted,
                // so selection changes can't affect it), and a background
                // rescan must not grey out the window.
                let can_act = self.phase != Phase::Working;

                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if let Some(pty) = self.pty {
                            if pty.level != PtyLevel::Ok {
                                fx.pty_action = self.pty_notice(ui, &pty, can_act);
                                ui.add_space(style::SECTION_GAP);
                            }
                        }

                        if !self.logs.is_empty() {
                            self.logs_section(ui, &mut fx);
                            ui.add_space(style::SECTION_GAP);
                        }
                        self.caches_header(ui);
                        self.blocked_notice(ui, &mut fx);
                        self.cache_groups(ui, &mut fx);
                        ui.add_space(style::SECTION_GAP);
                        if self.also_on_this_mac(ui, can_act, &mut fx) {
                            ui.add_space(style::SECTION_GAP);
                        }
                        self.advanced_section(ui, can_act, &mut fx);
                        ui.add_space(style::SECTION_GAP);
                        self.git_section(ui, can_act, &mut fx);
                        ui.add_space(style::SECTION_GAP);
                        self.big_files_section(ui, &mut fx);
                        ui.add_space(style::SECTION_GAP);
                        if self.whatsapp.is_some() {
                            self.media_section(ui, can_act, &mut fx);
                            ui.add_space(style::SECTION_GAP);
                        }
                        self.danger_section(ui, can_act, &mut fx);
                        ui.add_space(style::SECTION_GAP);
                        w::activity_section(
                            ui,
                            &t,
                            &self.activity,
                            std::mem::take(&mut self.activity_open),
                            (self.phase == Phase::Working)
                                .then(|| (self.status.as_str(), self.elapsed_secs())),
                            &self.log,
                        );
                        ui.add_space(8.0);
                    });

                // --- apply deferred effects ---
                for key in std::mem::take(&mut fx.toggles) {
                    self.toggle(key);
                }
                for name in std::mem::take(&mut fx.vol_toggles) {
                    if !self.vol_selected.remove(&name) {
                        self.vol_selected.insert(name);
                    }
                }
                for id in std::mem::take(&mut fx.img_toggles) {
                    if !self.img_selected.remove(&id) {
                        self.img_selected.insert(id);
                    }
                }
                if let Some(all) = fx.git_set_all {
                    // Build dirs only. Worktree removal is individual opt-in
                    // and is never swept in by a bulk selection.
                    let keys: Vec<String> = self
                        .worktrees()
                        .flat_map(|w| w.build.iter())
                        .map(|b| gitbuild_key(&b.path))
                        .collect();
                    for k in keys {
                        if all {
                            self.selected.insert(k);
                        } else {
                            self.selected.remove(&k);
                        }
                    }
                }
                if let Some(all) = fx.img_set_all {
                    self.img_selected.clear();
                    if all {
                        if let Some(d) = &self.docker {
                            // Bulk selection uses the library rule, so locked
                            // images can never be swept in.
                            let items: Vec<Selectable> = d
                                .image_list
                                .iter()
                                .map(|i| {
                                    Selectable::new(i.id.clone(), i.size, Risk::Conditional)
                                        .locked(i.in_use)
                                })
                                .collect();
                            self.img_selected = bulk_selectable_keys(&items).into_iter().collect();
                        }
                    }
                }
                if fx.request_images {
                    if let Some(d) = &self.docker {
                        let chosen: Vec<&DockerImage> = d
                            .image_list
                            .iter()
                            .filter(|i| !i.in_use && self.img_selected.contains(&i.id))
                            .collect();
                        if !chosen.is_empty() {
                            self.docker_action = Some(DockerAction::RemoveImages {
                                // Refs, not raw ids: a multi-tagged image must
                                // be untagged name by name (see rmi_refs).
                                ids: chosen.iter().flat_map(|i| i.rmi_refs()).collect(),
                                names: chosen.iter().map(|i| i.name.clone()).collect(),
                                total: chosen.iter().map(|i| i.size).sum(),
                            });
                        }
                    }
                }
                if fx.request_volumes {
                    if let Some(d) = &self.docker {
                        let chosen: Vec<&DockerVolume> = d
                            .volumes
                            .iter()
                            .filter(|v| !v.in_use && self.vol_selected.contains(&v.name))
                            .collect();
                        if !chosen.is_empty() {
                            self.danger_ack = false;
                            self.danger = Some(Danger::DockerVolumes {
                                names: chosen.iter().map(|v| v.name.clone()).collect(),
                                total: chosen.iter().map(|v| v.size).sum(),
                            });
                        }
                    }
                }
                if fx.rescan_nm {
                    self.start_nm_scan();
                }
                if fx.rescan_git {
                    self.start_git_scan();
                }
                if let Some(wt) = std::mem::take(&mut fx.remove_wt) {
                    self.remove_wt = Some(RemoveWorktree { wt });
                }
                if fx.sim_select_idle {
                    let keys: Vec<String> = self
                        .sim_devices
                        .iter()
                        .filter(|d| d.idle())
                        .map(|d| sim_key(&d.udid))
                        .collect();
                    self.selected.extend(keys);
                }
                if fx.open_privacy {
                    if let Err(e) = open_full_disk_access_settings() {
                        self.push_activity(false, format!("Open System Settings: {e}"));
                    }
                }
                if fx.rescan_big {
                    self.start_big_scan();
                }
                if let Some(path) = fx.reveal.take() {
                    if let Err(e) = reveal_in_finder(&path) {
                        self.push_activity(
                            false,
                            format!("Could not reveal {}: {e}", path.display()),
                        );
                    }
                }
                if fx.request_media {
                    if let Some(media) = self.whatsapp.clone() {
                        self.danger_ack = false;
                        self.danger = Some(Danger::AppMedia { media });
                    }
                }
                if let Some(persist) = fx.pty_action {
                    self.run_pty(persist);
                }
                if let Some(app) = fx.open_app.take() {
                    if let Err(e) = open_app(app) {
                        self.push_activity(false, format!("Could not open {app}: {e}"));
                    }
                }
                if fx.request_claude_vm {
                    if let Some((bundle, size)) = claude_vm_image() {
                        self.danger_ack = false;
                        self.danger = Some(Danger::ClaudeVm { bundle, size });
                    } else {
                        self.push_activity(true, "Claude's VM image is already deleted".into());
                    }
                }
                if fx.trim_colima {
                    self.run_trim_colima();
                }
            });
    }

    /// Caches: one heading for the grouped list below. Regenerable caches in
    /// the default categories arrive preselected; nothing is listed twice.
    fn caches_header(&self, ui: &mut egui::Ui) {
        let t = self.tokens;
        let has_any = self.rows.iter().any(|r| r.size > 0);
        style::section_label(ui, &t, "CACHES");
        ui.add_space(2.0);
        ui.label(style::meta(
            &t,
            if has_any {
                "Safe ones are ticked: apps rebuild them the next time they need them."
            } else {
                "Nothing to reclaim — your caches are clear. They refill as you build, \
                 install and browse."
            },
        ));
        ui.add_space(6.0);
    }

    /// Space beyond the caches that needs a decision elsewhere: Docker and
    /// simulators (cleaned under Advanced) and large app data (cleared in the
    /// owning app; report only). Shown open, because on a full disk this is
    /// usually where most of the space is. Returns false when there is nothing.
    fn also_on_this_mac(&self, ui: &mut egui::Ui, can_act: bool, fx: &mut Effects) -> bool {
        let t = self.tokens;
        let docker = self
            .docker
            .as_ref()
            .map(|d| d.build_cache + d.images + d.containers)
            .unwrap_or(0);
        let sims: u64 = self.sim_devices.iter().map(|d| d.size).sum();
        if self.app_data.is_empty() && docker == 0 && sims == 0 {
            return false;
        }
        // No section total: Docker's space lives inside the Colima VM disk
        // listed below, so a sum would count it twice.
        style::section_label(ui, &t, "ALSO ON THIS MAC");
        ui.add_space(2.0);
        let mut parts = Vec::new();
        if docker > 0 {
            parts.push(format!("Docker {}", human(docker)));
        }
        if sims > 0 {
            parts.push(format!("simulator devices {}", human(sims)));
        }
        if !parts.is_empty() {
            ui.label(style::meta(
                &t,
                format!(
                    "{}: clean them under Advanced developer cleanup below.",
                    parts.join(" and ")
                ),
            ));
        }
        if self.app_data.is_empty() {
            return true;
        }
        ui.label(style::meta(
            &t,
            "App data holds your files, messages or VM disks. sweepmac never deletes your data; \
             each line says where to clear it.",
        ));
        ui.add_space(6.0);
        style::group(ui, &t, |ui| {
            for (n, r) in self.app_data.iter().enumerate() {
                if n > 0 {
                    ui.add_space(style::ROW_GAP);
                }
                let (label, enabled) = match r.action {
                    AppDataAction::Reveal => ("Show in Finder".to_string(), true),
                    AppDataAction::OpenApp(app) => (format!("Open {app}"), true),
                    // Only the media; the confirmation says what stays.
                    AppDataAction::ClearWhatsAppMedia => (
                        "Clear media…".to_string(),
                        can_act && self.whatsapp.is_some(),
                    ),
                    AppDataAction::TrimColima => ("Trim VM disk".to_string(), can_act),
                    AppDataAction::DeleteClaudeVm => ("Delete image…".to_string(), can_act),
                };
                if w::action_row(
                    ui,
                    &t,
                    r.label,
                    Some(r.hint),
                    r.size,
                    Some(&r.path.to_string_lossy()),
                    style::quiet_button(&t, &label),
                    enabled,
                ) {
                    match r.action {
                        AppDataAction::Reveal => fx.reveal = Some(r.path.clone()),
                        AppDataAction::OpenApp(app) => fx.open_app = Some(app),
                        AppDataAction::ClearWhatsAppMedia => fx.request_media = true,
                        AppDataAction::TrimColima => fx.trim_colima = true,
                        AppDataAction::DeleteClaudeVm => fx.request_claude_vm = true,
                    }
                }
            }
        });
        true
    }

    /// 4. Cache groups — collapsed unless they hold something selected.
    fn cache_groups(&self, ui: &mut egui::Ui, fx: &mut Effects) {
        let t = self.tokens;
        for (label, cats) in GROUPS {
            let mut rows: Vec<&Row> = self
                .rows
                .iter()
                .filter(|r| cats.contains(&r.category) && r.size > 0)
                .collect();
            rows.sort_by_key(|r| std::cmp::Reverse(r.size));
            if rows.is_empty() {
                continue;
            }
            let bytes: u64 = rows.iter().map(|r| r.size).sum();
            // Open only a group that actually contains a selected item.
            let has_selected = rows
                .iter()
                .any(|r| self.selected.contains(&cache_key(r.id)));
            w::collapsing_group(
                ui,
                &t,
                w::GroupSpec {
                    id: label,
                    title: label,
                    count: rows.len(),
                    bytes,
                    default_open: has_selected,
                    tint: None,
                },
                |ui| {
                    if *label == "Downloaded ML models" {
                        ui.label(style::meta(
                            &t,
                            "Left unselected: each model re-downloads (often GBs) on next use.",
                        ));
                        ui.add_space(4.0);
                    }
                    if *label == "Python environments" {
                        ui.label(style::meta(
                            &t,
                            "Left unselected: these are project environments, not caches.",
                        ));
                        ui.add_space(4.0);
                    }
                    if *label == "App caches" {
                        ui.label(style::meta(
                            &t,
                            "Left unselected: these re-download the next time you open the app.",
                        ));
                        ui.add_space(4.0);
                    }
                    let cache_row = |ui: &mut egui::Ui, r: &Row, fx: &mut Effects| {
                        let toggled = w::select_row(
                            ui,
                            &t,
                            RowView {
                                name: r.desc,
                                note: target_by_id(r.id).map(|t| t.note).filter(|n| !n.is_empty()),
                                size: r.size,
                                checked: self.selected.contains(&cache_key(r.id)),
                                enabled: true,
                                locked: false,
                                lock_note: None,
                                details: Some(&r.path.to_string_lossy()),
                                tint: t.accent,
                            },
                        );
                        if toggled {
                            fx.toggles.push(cache_key(r.id));
                        }
                    };
                    // Tiny rows fold away: they change nothing about the
                    // total but cost reading. Their ticks still apply.
                    let (big, small): (Vec<&Row>, Vec<&Row>) =
                        rows.iter().partition(|r| r.size >= SMALL_ROW_BYTES);
                    for (n, r) in big.iter().enumerate() {
                        if n > 0 {
                            ui.add_space(style::ROW_GAP);
                        }
                        cache_row(ui, r, fx);
                    }
                    if !small.is_empty() {
                        let bytes: u64 = small.iter().map(|r| r.size).sum();
                        if !big.is_empty() {
                            ui.add_space(style::ROW_GAP);
                        }
                        egui::CollapsingHeader::new(style::meta(
                            &t,
                            format!(
                                "{} small item{} · {}",
                                small.len(),
                                w::plural(small.len()),
                                human(bytes)
                            ),
                        ))
                        .id_salt((*label, "small"))
                        .default_open(false)
                        .show(ui, |ui| {
                            for (n, r) in small.iter().enumerate() {
                                if n > 0 {
                                    ui.add_space(style::ROW_GAP);
                                }
                                cache_row(ui, r, fx);
                            }
                        });
                    }
                },
            );
            ui.add_space(8.0);
        }

        if !self.other_caches.is_empty() {
            let bytes: u64 = self.other_caches.iter().map(|o| o.size).sum();
            let has_selected = self
                .other_caches
                .iter()
                .any(|o| self.selected.contains(&other_key(&o.path)));
            w::collapsing_group(
                ui,
                &t,
                w::GroupSpec {
                    id: "other-caches",
                    title: "Other caches",
                    count: self.other_caches.len(),
                    bytes,
                    default_open: has_selected,
                    tint: None,
                },
                |ui| {
                    ui.label(style::meta(
                        &t,
                        "Not in sweepmac's catalogue. Most are app caches that rebuild themselves, \
                         but check the name before you tick one. Each folder is kept and emptied.",
                    ));
                    ui.add_space(4.0);
                    for (n, o) in self.other_caches.iter().enumerate() {
                        if n > 0 {
                            ui.add_space(style::ROW_GAP);
                        }
                        let key = other_key(&o.path);
                        let toggled = w::select_row(
                            ui,
                            &t,
                            RowView {
                                name: &o.label,
                                note: None,
                                size: o.size,
                                checked: self.selected.contains(&key),
                                enabled: true,
                                locked: false,
                                lock_note: None,
                                details: Some(&o.path.to_string_lossy()),
                                tint: t.caution,
                            },
                        );
                        if toggled {
                            fx.toggles.push(key);
                        }
                    }
                },
            );
            ui.add_space(8.0);
        }

        if !self.sessions.is_empty() {
            self.sessions_group(ui, fx);
            ui.add_space(8.0);
        }

        let blocked = |r: &Row| self.blocked.iter().any(|b| b.path.starts_with(&r.path));
        let empty = self
            .rows
            .iter()
            .filter(|r| r.size == 0 && !blocked(r))
            .count();
        if empty > 0 {
            ui.label(style::meta(
                &t,
                format!("{empty} more caches tracked and already empty"),
            ));
        }
    }

    /// Folders old Claude Code sessions left in `/private/tmp`. Never
    /// preselected: besides checkouts they can hold files made for the user.
    fn sessions_group(&self, ui: &mut egui::Ui, fx: &mut Effects) {
        let t = self.tokens;
        let bytes: u64 = self.sessions.iter().map(|s| s.size).sum();
        let selected = |s: &ClaudeSession| self.selected.contains(&session_key(&s.path));
        w::collapsing_group(
            ui,
            &t,
            w::GroupSpec {
                id: "claude-sessions",
                title: "Old Claude Code sessions",
                count: self.sessions.len(),
                bytes,
                default_open: self.sessions.iter().any(selected),
                tint: None,
            },
            |ui| {
                ui.label(style::meta(
                    &t,
                    "Working folders nothing has touched for 2 days or more. Ticking one deletes \
                     every file in it, including any a session made for you. Folders in use or \
                     holding unpushed Git work are locked. sweepmac can't tell when a quiet chat \
                     is still open, so close old chats first.",
                ));
                ui.add_space(4.0);
                let free: Vec<&ClaudeSession> = self
                    .sessions
                    .iter()
                    .filter(|s| s.locked.is_none())
                    .collect();
                if !free.is_empty() {
                    let all = free.iter().all(|s| selected(s));
                    let label = if all {
                        "Clear selection".to_string()
                    } else {
                        let bytes: u64 = free.iter().map(|s| s.size).sum();
                        format!("Select {} unlocked ({})", free.len(), human(bytes))
                    };
                    if ui.add(style::quiet_button(&t, &label)).clicked() {
                        for s in free.iter().filter(|s| selected(s) == all) {
                            fx.toggles.push(session_key(&s.path));
                        }
                    }
                    ui.add_space(4.0);
                }
                for (n, s) in self.sessions.iter().enumerate() {
                    if n > 0 {
                        ui.add_space(style::ROW_GAP);
                    }
                    let key = session_key(&s.path);
                    let locked = s.locked.is_some();
                    let mut note = format!("unused {} days", s.idle_days);
                    if s.checkouts > 0 {
                        note +=
                            &format!(" · {} Git checkout{}", s.checkouts, w::plural(s.checkouts));
                    }
                    let toggled = w::select_row(
                        ui,
                        &t,
                        RowView {
                            name: &s.label,
                            note: Some(&note),
                            size: s.size,
                            checked: !locked && self.selected.contains(&key),
                            enabled: !locked,
                            locked,
                            lock_note: s.locked.as_deref(),
                            details: Some(&s.path.to_string_lossy()),
                            tint: t.caution,
                        },
                    );
                    if toggled && !locked {
                        fx.toggles.push(key);
                    }
                }
            },
        );
    }

    /// Folders macOS won't let sweepmac read. Without this a blocked Trash
    /// looks empty.
    fn blocked_notice(&self, ui: &mut egui::Ui, fx: &mut Effects) {
        if self.blocked.is_empty() {
            return;
        }
        let t = self.tokens;
        let names: Vec<&str> = self.blocked.iter().map(|b| b.label).collect();
        style::tinted_group(ui, &t, t.caution, |ui| {
            ui.label(
                RichText::new(format!(
                    "macOS won't let sweepmac read: {}",
                    names.join(", ")
                ))
                .size(style::T_BODY)
                .strong()
                .color(t.caution),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "So its space is missing from this scan. To include it, turn on sweepmac \
                     under Full Disk Access, then reopen it.",
                )
                .size(style::T_META)
                .color(t.text_secondary),
            );
            ui.add_space(8.0);
            if ui
                .add(style::quiet_button(&t, "Open System Settings"))
                .clicked()
            {
                fx.open_privacy = true;
            }
        });
        ui.add_space(8.0);
    }

    /// 5. Advanced developer cleanup — collapsed, conditional, caution-tinted.
    fn advanced_section(&self, ui: &mut egui::Ui, can_act: bool, fx: &mut Effects) {
        let t = self.tokens;
        let docker_bytes = self
            .docker
            .as_ref()
            .map(|d| d.build_cache + d.images + d.containers)
            .unwrap_or(0);
        let nm_bytes: u64 = self.node_modules.iter().map(|n| n.size).sum();
        let count = self
            .docker
            .as_ref()
            .map(|d| docker_prune_kinds(d).len())
            .unwrap_or(0)
            + self.node_modules.len()
            + if self.sim_devices.is_empty() {
                usize::from(self.sims > 0)
            } else {
                self.sim_devices.len()
            };

        w::collapsing_group(
            ui,
            &t,
            w::GroupSpec {
                id: "advanced",
                title: "Advanced developer cleanup",
                count,
                bytes: docker_bytes + nm_bytes + self.sims,
                default_open: false,
                tint: Some(t.caution),
            },
            |ui| {
                ui.label(style::meta(
                    &t,
                    "Safe in most setups, but worth a deliberate choice — these are rebuilt by \
                     your tools, not by macOS.",
                ));
                ui.add_space(8.0);

                // Docker prune categories.
                if self.docker.is_none() {
                    ui.horizontal(|ui| {
                        if self.docker_scanning {
                            ui.add(egui::Spinner::new().size(12.0).color(t.text_muted));
                            let msg: &str = if self.docker_progress.is_empty() {
                                "querying Docker (docker system df)…"
                            } else {
                                &self.docker_progress
                            };
                            ui.label(style::meta(&t, msg));
                        } else {
                            ui.label(style::meta(&t, "Docker is not reachable — skipped."));
                        }
                    });
                } else if let Some(d) = &self.docker {
                    style::section_label(ui, &t, "DOCKER");
                    ui.add_space(4.0);
                    for (n, (kind, label, size)) in docker_prune_kinds(d).into_iter().enumerate() {
                        if n > 0 {
                            ui.add_space(style::ROW_GAP);
                        }
                        let key = docker_key(kind);
                        let note = match kind {
                            "builder" => Some("Rebuilt on your next docker build"),
                            "image" => Some("Re-pulled or rebuilt when next needed"),
                            "network" => Some("Recreated by compose when needed"),
                            _ => None,
                        };
                        let toggled = w::select_row(
                            ui,
                            &t,
                            RowView {
                                name: label,
                                note,
                                size,
                                checked: self.selected.contains(&key),
                                enabled: true,
                                locked: false,
                                lock_note: None,
                                details: None,
                                tint: t.caution,
                            },
                        );
                        if toggled {
                            fx.toggles.push(key);
                        }
                    }
                    ui.add_space(6.0);
                    ui.label(style::meta(
                        &t,
                        "Pruning frees space inside the Docker VM and keeps running containers. \
                         It does not shrink the ~/.colima disk image on your Mac.",
                    ));

                    // Per-image removal keeps its own list and action: it needs
                    // image ids, and "Remove" is the honest verb for it.
                    if !d.image_list.is_empty() {
                        ui.add_space(10.0);
                        let selectable = d.image_list.iter().filter(|i| !i.in_use).count();
                        let sel: Vec<&DockerImage> = d
                            .image_list
                            .iter()
                            .filter(|i| !i.in_use && self.img_selected.contains(&i.id))
                            .collect();
                        let all = selectable > 0 && sel.len() == selectable;
                        ui.horizontal(|ui| {
                            style::section_label(
                                ui,
                                &t,
                                &format!("IMAGES ({})", d.image_list.len()),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if selectable > 0 {
                                        let lbl = if all { "Select none" } else { "Select all" };
                                        if ui.add(style::quiet_button(&t, lbl)).clicked() {
                                            fx.img_set_all = Some(!all);
                                        }
                                    }
                                },
                            );
                        });
                        ui.add_space(4.0);
                        for (n, img) in d.image_list.iter().enumerate() {
                            if n > 0 {
                                ui.add_space(style::ROW_GAP);
                            }
                            let toggled = w::select_row(
                                ui,
                                &t,
                                RowView {
                                    name: &img.name,
                                    note: None,
                                    size: img.size,
                                    checked: self.img_selected.contains(&img.id),
                                    enabled: !img.in_use,
                                    locked: img.in_use,
                                    lock_note: Some("in use"),
                                    details: Some(&img.id),
                                    tint: t.caution,
                                },
                            );
                            if toggled {
                                fx.img_toggles.push(img.id.clone());
                            }
                        }
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            let total: u64 = sel.iter().map(|i| i.size).sum();
                            ui.label(style::meta(
                                &t,
                                if sel.is_empty() {
                                    "Select unused images to remove".to_string()
                                } else {
                                    format!(
                                        "{} image{} · {}",
                                        sel.len(),
                                        w::plural(sel.len()),
                                        human(total)
                                    )
                                },
                            ));
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let enabled = can_act && !sel.is_empty();
                                    let btn = style::primary_button(
                                        &t,
                                        &format!(
                                            "Remove {} image{}",
                                            sel.len(),
                                            w::plural(sel.len())
                                        ),
                                    );
                                    let resp = ui.add_enabled(enabled, btn);
                                    if resp.clicked() {
                                        fx.request_images = true;
                                    }
                                    if !enabled {
                                        resp.on_disabled_hover_text(
                                            "Tick at least one unused image",
                                        );
                                    }
                                },
                            );
                        });
                    }
                }

                // node_modules.
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    style::section_label(ui, &t, "NODE_MODULES");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.nm_scanning {
                            ui.add(egui::Spinner::new().size(12.0).color(t.text_muted));
                        } else if ui.add(style::quiet_button(&t, "Rescan")).clicked() {
                            fx.rescan_nm = true;
                        }
                    });
                });
                ui.add_space(4.0);
                if self.node_modules.is_empty() {
                    let msg: &str = if self.nm_scanning {
                        if self.nm_progress.is_empty() {
                            "looking for node_modules folders…"
                        } else {
                            &self.nm_progress
                        }
                    } else {
                        "none found"
                    };
                    ui.label(style::meta(&t, msg));
                } else {
                    for (n, nm) in self.node_modules.iter().take(12).enumerate() {
                        if n > 0 {
                            ui.add_space(style::ROW_GAP);
                        }
                        let key = nm_key(&nm.path);
                        let toggled = w::select_row(
                            ui,
                            &t,
                            RowView {
                                name: &nm.label,
                                note: None,
                                size: nm.size,
                                checked: self.selected.contains(&key),
                                enabled: true,
                                locked: false,
                                lock_note: None,
                                details: Some(&nm.path.to_string_lossy()),
                                tint: t.caution,
                            },
                        );
                        if toggled {
                            fx.toggles.push(key);
                        }
                    }
                    if self.node_modules.len() > 12 {
                        ui.add_space(style::ROW_GAP);
                        ui.label(style::meta(
                            &t,
                            format!(
                                "{} more folders found — the largest are listed first",
                                self.node_modules.len() - 12
                            ),
                        ));
                    }
                    ui.add_space(6.0);
                    ui.label(style::meta(
                        &t,
                        "Rebuild any project later with npm / yarn / pnpm install.",
                    ));
                }

                // iOS simulators.
                if self.sims > 0 || !self.sim_devices.is_empty() {
                    ui.add_space(12.0);
                    let idle = self.sim_devices.iter().filter(|d| d.idle()).count();
                    ui.horizontal(|ui| {
                        style::section_label(ui, &t, "IOS SIMULATORS");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if idle > 0
                                && ui
                                    .add(style::quiet_button(
                                        &t,
                                        &format!("Select {idle} unused {SIM_IDLE_DAYS}+ days"),
                                    ))
                                    .clicked()
                            {
                                fx.sim_select_idle = true;
                            }
                        });
                    });
                    ui.add_space(4.0);
                    for (n, d) in self.sim_devices.iter().filter(|d| d.size > 0).enumerate() {
                        if n > 0 {
                            ui.add_space(style::ROW_GAP);
                        }
                        let key = sim_key(&d.udid);
                        let name = format!("{} ({})", d.name, d.runtime);
                        let note = sim_note(d);
                        let toggled = w::select_row(
                            ui,
                            &t,
                            RowView {
                                name: &name,
                                note: Some(&note),
                                size: d.size,
                                checked: self.selected.contains(&key),
                                enabled: !d.booted(),
                                locked: d.booted(),
                                lock_note: Some("booted"),
                                details: Some(&d.udid),
                                tint: t.caution,
                            },
                        );
                        if toggled {
                            fx.toggles.push(key);
                        }
                    }
                    if !self.sim_devices.is_empty() {
                        ui.add_space(6.0);
                        ui.label(style::meta(
                            &t,
                            "Deleting a device removes the apps and data installed in it. Xcode \
                             creates a fresh one when you next pick that device.",
                        ));
                        ui.add_space(8.0);
                    }
                    // Without a device list (simctl didn't answer), fall back to
                    // the folder-level row: `delete unavailable` is all we can do.
                    // With one, unavailable devices are listed and deletable above.
                    if self.sim_devices.is_empty() {
                        let toggled = w::select_row(
                            ui,
                            &t,
                            RowView {
                                name: "iOS simulators (CoreSimulator)",
                                note: Some(
                                    "Size is the whole simulator folder; cleaning deletes only \
                                     unavailable runtimes (xcrun simctl delete unavailable) — \
                                     usually a fraction of it",
                                ),
                                size: self.sims,
                                checked: self.selected.contains("sims"),
                                enabled: true,
                                locked: false,
                                lock_note: None,
                                details: None,
                                tint: t.caution,
                            },
                        );
                        if toggled {
                            fx.toggles.push("sims".to_string());
                        }
                    }
                }
            },
        );
    }

    /// Git worktrees and their build caches. Opt-in: nothing is walked until
    /// the user asks, because scanning repositories at all is a departure from
    /// what the rest of the app promises.
    ///
    /// Three tiers, matching the risk model: build dirs are ordinary
    /// regenerable ticks (even inside a worktree that must be kept), a SAFE
    /// worktree gets its own individual Remove button, and an UNSAFE one is
    /// shown locked with the reason — the Docker-volume quarantine pattern.
    fn git_section(&self, ui: &mut egui::Ui, can_act: bool, fx: &mut Effects) {
        let t = self.tokens;
        let build_bytes: u64 = self.git_repos.iter().map(|r| r.build_bytes()).sum();
        let count: usize = self
            .git_repos
            .iter()
            .map(|r| r.worktrees.iter().map(|w| w.build.len() + 1).sum::<usize>())
            .sum();

        w::collapsing_group(
            ui,
            &t,
            w::GroupSpec {
                id: "git",
                title: "Git worktrees & build caches",
                count,
                bytes: build_bytes,
                default_open: self.git_requested,
                tint: Some(t.caution),
            },
            |ui| {
                if !self.git_requested {
                    ui.label(style::meta(
                        &t,
                        "sweepmac does not look inside your repositories unless you ask. A scan \
                         here is read-only: it runs git plumbing only, never `git status`, so it \
                         cannot leave a lock behind or change a single file.",
                    ));
                    ui.add_space(8.0);
                    if ui
                        .add_enabled(can_act, style::primary_button(&t, "Scan repositories"))
                        .clicked()
                    {
                        fx.rescan_git = true;
                    }
                    return;
                }

                ui.horizontal(|ui| {
                    ui.label(style::meta(
                        &t,
                        "Stale worktrees each carry a full build directory — usually far more \
                         than their source.",
                    ));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.git_scanning {
                            ui.add(egui::Spinner::new().size(12.0).color(t.text_muted));
                        } else if ui.add(style::quiet_button(&t, "Rescan")).clicked() {
                            fx.rescan_git = true;
                        }
                        // One click for the whole section: every build dir here
                        // is regenerable, and ticking 180 of them by hand is the
                        // slowest thing in the app.
                        let builds: Vec<String> = self
                            .worktrees()
                            .flat_map(|w| w.build.iter())
                            .map(|b| gitbuild_key(&b.path))
                            .collect();
                        if !builds.is_empty() {
                            let all = builds.iter().all(|k| self.selected.contains(k));
                            let lbl = if all {
                                "Select no build dirs".to_string()
                            } else {
                                format!("Select all {} build dirs", builds.len())
                            };
                            if ui.add(style::quiet_button(&t, &lbl)).clicked() {
                                fx.git_set_all = Some(!all);
                            }
                        }
                    });
                });
                ui.add_space(8.0);

                if self.git_repos.is_empty() {
                    let msg: &str = if self.git_scanning {
                        if self.git_progress.is_empty() {
                            "walking your repositories…"
                        } else {
                            &self.git_progress
                        }
                    } else {
                        "no git repositories found"
                    };
                    ui.label(style::meta(&t, msg));
                    return;
                }

                for repo in &self.git_repos {
                    style::section_label(ui, &t, &repo.label.to_uppercase());
                    ui.add_space(4.0);
                    for wt in &repo.worktrees {
                        self.git_worktree_rows(ui, wt, can_act, fx);
                        ui.add_space(8.0);
                    }
                    ui.add_space(4.0);
                }
                ui.label(style::meta(
                    &t,
                    "Removing a worktree tags its tip as archive/<branch> first, so no commit is \
                     ever made unreachable. It is never included in a select-all.",
                ));
            },
        );
    }

    /// One worktree: its status line, its build dirs, and its own action.
    fn git_worktree_rows(&self, ui: &mut egui::Ui, wt: &Worktree, can_act: bool, fx: &mut Effects) {
        let t = self.tokens;
        let safe = wt.safety.is_safe();
        let primary = wt.kind == WorktreeKind::Primary;
        let tint = if safe { t.caution } else { t.text_muted };

        ui.horizontal(|ui| {
            ui.label(
                RichText::new(if primary {
                    "repository".to_string()
                } else {
                    wt.branch.clone().unwrap_or_else(|| "detached".to_string())
                })
                .size(style::T_BODY)
                .strong()
                .color(t.text),
            );
            w::status_pill(
                ui,
                &t,
                if primary {
                    "checkout"
                } else if safe {
                    "safe to remove"
                } else {
                    "keep"
                },
                tint,
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(style::meta(
                    &t,
                    format!(
                        "{} build · {} source",
                        human(wt.build_bytes),
                        human(wt.source_bytes)
                    ),
                ));
            });
        });
        ui.label(style::meta(&t, &wt.label));

        // The reason a worktree must be kept is the whole point of showing it.
        if let Some(reason) = wt.safety.reason() {
            ui.label(
                RichText::new(reason)
                    .size(style::T_META)
                    .color(t.text_secondary),
            );
        }

        // Build dirs stay reclaimable whatever the worktree's verdict is.
        for b in &wt.build {
            ui.add_space(style::ROW_GAP);
            let key = gitbuild_key(&b.path);
            let toggled = w::select_row(
                ui,
                &t,
                RowView {
                    name: b
                        .path
                        .file_name()
                        .map(|n| n.to_string_lossy())
                        .unwrap_or_default()
                        .as_ref(),
                    note: Some("Rebuilt by the project's own tooling"),
                    size: b.size,
                    checked: self.selected.contains(&key),
                    enabled: true,
                    locked: false,
                    lock_note: None,
                    details: Some(&b.path.to_string_lossy()),
                    tint: t.accent,
                },
            );
            if toggled {
                fx.toggles.push(key);
            }
        }

        // Removing the worktree itself: individual opt-in, never a checkbox.
        if wt.removable() {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(style::meta(
                    &t,
                    format!("Whole worktree · {}", human(wt.total)),
                ));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(can_act, style::quiet_button(&t, "Remove worktree…"))
                        .clicked()
                    {
                        fx.remove_wt = Some(wt.clone());
                    }
                });
            });
        }
    }

    /// Confirmation for removing one worktree. Not the danger path: the tip is
    /// archived as a tag first, so this reclaims space without losing commits.
    fn remove_worktree_dialog(&mut self, ctx: &egui::Context) {
        let Some(action) = self.remove_wt.clone() else {
            return;
        };
        let t = self.tokens;
        w::backdrop(ctx);
        let mut confirm = false;
        let mut cancel = false;
        let wt = &action.wt;
        egui::Window::new("Remove worktree")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .frame(
                egui::Frame::default()
                    .fill(t.surface)
                    .rounding(egui::Rounding::same(12.0))
                    .inner_margin(egui::Margin::same(18.0))
                    .stroke(egui::Stroke::new(1.0_f32, t.divider)),
            )
            .show(ctx, |ui| {
                ui.set_max_width(390.0);
                ui.label(
                    RichText::new(format!("Reclaim {}", human(wt.total)))
                        .size(20.0)
                        .strong()
                        .color(t.safe),
                );
                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!(
                        "{} is clean, and its content is already on the default branch — the \
                         same tree is on a commit there, even though the branch has its own SHAs.",
                        wt.branch.as_deref().unwrap_or("This worktree")
                    ))
                    .size(style::T_META)
                    .color(t.text_secondary),
                );
                ui.add_space(10.0);
                w::item_manifest(
                    ui,
                    &t,
                    &[
                        (wt.label.clone(), Some(wt.total)),
                        (format!("build output · {}", human(wt.build_bytes)), None),
                        (format!("source · {}", human(wt.source_bytes)), None),
                    ],
                );
                ui.add_space(10.0);
                ui.label(
                    RichText::new(format!(
                        "sweepmac tags the tip as {} first, so every commit stays reachable, then \
                         removes the directory, prunes the admin entry and deletes the branch. \
                         Nothing in your repository's history is lost.",
                        wt.archive_tag()
                    ))
                    .size(style::T_META)
                    .color(t.text_secondary),
                );
                ui.add_space(16.0);
                ui.horizontal(|ui| {
                    if ui.add(style::quiet_button(&t, "Cancel")).clicked() {
                        cancel = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(style::primary_button(&t, "Remove worktree"))
                            .clicked()
                        {
                            confirm = true;
                        }
                    });
                });
            });

        if confirm {
            self.remove_wt = None;
            self.run_remove_worktree(action);
        } else if cancel {
            self.remove_wt = None;
        }
    }

    /// Runaway log files — shown open right under the recommendations, because
    /// a log that grows a gigabyte a day is usually the biggest single item.
    /// Opt-in ticks: emptying a log loses its contents.
    fn logs_section(&self, ui: &mut egui::Ui, fx: &mut Effects) {
        let t = self.tokens;
        let bytes: u64 = self.logs.iter().map(|l| l.size).sum();
        w::collapsing_group(
            ui,
            &t,
            w::GroupSpec {
                id: "runaway-logs",
                title: "Runaway log files",
                count: self.logs.len(),
                bytes,
                default_open: true,
                tint: Some(t.caution),
            },
            |ui| {
                ui.label(style::meta(
                    &t,
                    "Log files over 256 MB. Ticked ones are emptied in place, not deleted, so \
                     whatever writes them keeps running.",
                ));
                if self.logs.iter().any(|l| l.active) {
                    ui.label(style::meta(
                        &t,
                        "\"Still growing\" means a process is writing it right now: it will \
                         refill until that process's log level or rotation is fixed.",
                    ));
                }
                ui.add_space(4.0);
                for (n, l) in self.logs.iter().enumerate() {
                    if n > 0 {
                        ui.add_space(style::ROW_GAP);
                    }
                    let key = log_key(&l.path);
                    let toggled = w::select_row(
                        ui,
                        &t,
                        RowView {
                            name: &l.label,
                            note: l.active.then_some("still growing"),
                            size: l.size,
                            checked: self.selected.contains(&key),
                            enabled: true,
                            locked: false,
                            lock_note: None,
                            details: Some(&l.path.to_string_lossy()),
                            tint: t.caution,
                        },
                    );
                    if toggled {
                        fx.toggles.push(key);
                    }
                }
            },
        );
    }

    /// Big files in Movies, Downloads and Desktop. Opt-in walk, report only:
    /// each row can be shown in Finder, and nothing here is ever selectable.
    fn big_files_section(&self, ui: &mut egui::Ui, fx: &mut Effects) {
        let t = self.tokens;
        ui.horizontal(|ui| {
            style::section_label(ui, &t, "BIG FILES");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.big_scanning {
                    ui.add(egui::Spinner::new().size(12.0).color(t.text_muted));
                } else {
                    let label = if self.big_requested {
                        "Rescan"
                    } else {
                        "Find big files"
                    };
                    if ui.add(style::quiet_button(&t, label)).clicked() {
                        fx.rescan_big = true;
                    }
                }
            });
        });
        ui.add_space(4.0);
        style::group(ui, &t, |ui| {
            if !self.big_requested {
                ui.label(style::meta(
                    &t,
                    "Lists single files of 2 GB or more in Movies, Downloads and Desktop. \
                     Report only — sweepmac never deletes them. macOS may ask to allow access.",
                ));
                return;
            }
            if self.big_scanning && self.big_files.is_empty() {
                let msg: &str = if self.big_progress.is_empty() {
                    "looking for big files…"
                } else {
                    &self.big_progress
                };
                ui.label(style::meta(&t, msg));
                return;
            }
            if !self.big_blocked.is_empty() {
                ui.label(
                    RichText::new(format!(
                        "macOS won't let sweepmac look in {}. Allow it in System Settings → \
                         Privacy & Security → Files & Folders, then rescan.",
                        self.big_blocked.join(", ")
                    ))
                    .size(style::T_META)
                    .color(t.caution),
                );
                if self.big_files.is_empty() {
                    return;
                }
                ui.add_space(4.0);
            }
            if self.big_files.is_empty() {
                ui.label(style::meta(&t, "No files of 2 GB or more."));
                return;
            }
            for (n, f) in self.big_files.iter().take(20).enumerate() {
                if n > 0 {
                    ui.add_space(style::ROW_GAP);
                }
                let note = f.age_days.map(|age| match age {
                    0 => "modified today".to_string(),
                    1 => "modified yesterday".to_string(),
                    n => format!("modified {n} days ago"),
                });
                if w::action_row(
                    ui,
                    &t,
                    &f.label,
                    note.as_deref(),
                    f.size,
                    Some(&f.path.to_string_lossy()),
                    style::quiet_button(&t, "Show in Finder"),
                    true,
                ) {
                    fx.reveal = Some(f.path.clone());
                }
            }
            if self.big_files.len() > 20 {
                ui.add_space(style::ROW_GAP);
                ui.label(style::meta(
                    &t,
                    format!(
                        "{} more — the largest are listed first",
                        self.big_files.len() - 20
                    ),
                ));
            }
        });
    }

    /// Chat media: personal data, not a cache. Kept out of the shared selection
    /// and cleared only through its own confirmation, like Docker volumes.
    fn media_section(&self, ui: &mut egui::Ui, can_act: bool, fx: &mut Effects) {
        let t = self.tokens;
        let Some(m) = &self.whatsapp else { return };
        w::collapsing_group(
            ui,
            &t,
            w::GroupSpec {
                id: "chat-media",
                title: "Chat media",
                count: 1,
                bytes: m.size,
                default_open: false,
                tint: Some(t.danger),
            },
            |ui| {
                ui.label(style::meta(
                    &t,
                    "Photos, videos, voice notes and documents WhatsApp downloaded to this Mac. \
                     Your chats stay and your phone keeps its own copies, but old media may not \
                     download to the Mac again. Never part of Review & Clean.",
                ));
                ui.add_space(8.0);
                if w::action_row(
                    ui,
                    &t,
                    m.label,
                    None,
                    m.size,
                    Some(&m.path.to_string_lossy()),
                    style::danger_button(&t, "Clear media…"),
                    can_act,
                ) {
                    fx.request_media = true;
                }
            },
        );
    }

    /// 6. Irreversible cleanup — data-bearing, never bulk-selected.
    fn danger_section(&self, ui: &mut egui::Ui, can_act: bool, fx: &mut Effects) {
        let t = self.tokens;
        let Some(d) = &self.docker else { return };
        if d.volumes.is_empty() {
            return;
        }
        let total: u64 = d.volumes.iter().map(|v| v.size).sum();
        w::collapsing_group(
            ui,
            &t,
            w::GroupSpec {
                id: "danger",
                title: "Irreversible cleanup",
                count: d.volumes.len(),
                bytes: total,
                default_open: false,
                tint: Some(t.danger),
            },
            |ui| {
                ui.label(
                    RichText::new(
                        "Docker volumes hold real data — databases, uploads, anything a container \
                         wrote. Deleting one cannot be undone, and nothing here is ever included \
                         in Review & Clean.",
                    )
                    .size(style::T_META)
                    .color(t.text_secondary),
                );
                ui.add_space(8.0);
                let sel: Vec<&DockerVolume> = d
                    .volumes
                    .iter()
                    .filter(|v| !v.in_use && self.vol_selected.contains(&v.name))
                    .collect();
                for (n, v) in d.volumes.iter().enumerate() {
                    if n > 0 {
                        ui.add_space(style::ROW_GAP);
                    }
                    let toggled = w::select_row(
                        ui,
                        &t,
                        RowView {
                            name: &v.name,
                            note: None,
                            size: v.size,
                            checked: self.vol_selected.contains(&v.name),
                            enabled: !v.in_use,
                            locked: v.in_use,
                            lock_note: Some("mounted"),
                            details: Some(&v.name),
                            tint: t.danger,
                        },
                    );
                    if toggled {
                        fx.vol_toggles.push(v.name.clone());
                    }
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    let bytes: u64 = sel.iter().map(|v| v.size).sum();
                    ui.label(style::meta(
                        &t,
                        if sel.is_empty() {
                            "Select a volume to delete it permanently".to_string()
                        } else {
                            format!(
                                "{} volume{} · {}",
                                sel.len(),
                                w::plural(sel.len()),
                                human(bytes)
                            )
                        },
                    ));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let enabled = can_act && !sel.is_empty();
                        let resp =
                            ui.add_enabled(enabled, style::danger_button(&t, "Delete permanently"));
                        if resp.clicked() {
                            fx.request_volumes = true;
                        }
                        if !enabled {
                            resp.on_disabled_hover_text(
                                "Tick an unused volume — mounted volumes cannot be deleted",
                            );
                        }
                    });
                });
            },
        );
    }

    /// The macOS pty-exhaustion notice. Not cleanup: a system limit with a fix.
    /// Thresholds the last scan crossed (oversized caches, low free space).
    fn warnings(&self) -> Vec<Warning> {
        threshold_warnings(
            self.rows.iter().map(|r| (r.id, r.size)),
            (self.disk.1 > 0).then_some(self.disk.0),
        )
    }

    fn pty_notice(&self, ui: &mut egui::Ui, pty: &PtyStatus, can_act: bool) -> Option<bool> {
        let t = self.tokens;
        let mut action = None;
        let critical = pty.level == PtyLevel::Critical;
        let tint = if critical { t.danger } else { t.caution };
        style::tinted_group(ui, &t, tint, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(if critical {
                        "Terminal limit reached"
                    } else {
                        "Terminal slots running low"
                    })
                    .size(style::T_BODY)
                    .strong()
                    .color(tint),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("{} / {}", pty.nodes, pty.cap))
                            .size(style::T_META)
                            .monospace()
                            .color(tint),
                    );
                });
            });
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "Old terminal devices pile up over long uptimes and aren't freed by closing \
                     apps. At the cap, new shells fail with \"Device not configured\". Raising the \
                     limit fixes it immediately — no restart.",
                )
                .size(style::T_META)
                .color(t.text_secondary),
            );
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        can_act,
                        style::primary_button(&t, &format!("Raise limit to {PTY_TARGET}")),
                    )
                    .clicked()
                {
                    action = Some(false);
                }
                if ui
                    .add_enabled(can_act, style::quiet_button(&t, "Make permanent"))
                    .clicked()
                {
                    action = Some(true);
                }
                ui.label(style::meta(&t, "asks for your Mac password"));
            });
        });
        action
    }

    /// 3 (GUI spec) — the review step for the safe batch.
    fn review_dialog(&mut self, ctx: &egui::Context) {
        let Some(review) = self.review.clone() else {
            return;
        };
        let t = self.tokens;
        w::backdrop(ctx);
        let mut confirm = false;
        let mut cancel = false;
        egui::Window::new("Review cleanup")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .frame(
                egui::Frame::default()
                    .fill(t.surface)
                    .rounding(egui::Rounding::same(12.0))
                    .inner_margin(egui::Margin::same(18.0))
                    .stroke(egui::Stroke::new(1.0_f32, t.divider)),
            )
            .show(ctx, |ui| {
                ui.set_max_width(390.0);
                // Headline what the dialog's own group rows add up to. Docker
                // reports its exact reclaim only when pruning, so a batch that
                // includes it is an upper bound, not a measurement.
                let promised: u64 = review.groups.iter().map(|(_, _, b)| *b).sum();
                let headline = if promised == 0 {
                    "Size reported after cleanup".to_string()
                } else if promised > review.estimate {
                    format!("Up to {} to reclaim", human(promised))
                } else {
                    format!("{} to reclaim", human(promised))
                };
                ui.label(RichText::new(headline).size(22.0).strong().color(t.safe));
                ui.add_space(10.0);
                for (label, count, bytes) in &review.groups {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(label).size(style::T_BODY).color(t.text));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(style::meta(
                                &t,
                                format!("{count} item{} · {}", w::plural(*count), human(*bytes)),
                            ));
                        });
                    });
                }
                ui.add_space(10.0);
                style::divider(ui, &t);
                ui.add_space(10.0);
                let lines: Vec<(String, Option<u64>)> = review
                    .jobs
                    .iter()
                    .map(|j| {
                        let size = j.size();
                        (j.label(), (size > 0).then_some(size))
                    })
                    .collect();
                w::item_manifest(ui, &t, &lines);
                ui.add_space(10.0);
                // node_modules folders live inside the user's projects, so the
                // blanket "no projects are touched" claim must not cover them.
                let has_nm = review
                    .jobs
                    .iter()
                    .any(|j| matches!(j, Job::NodeModules { .. }));
                let has_build = review
                    .jobs
                    .iter()
                    .any(|j| matches!(j, Job::BuildDir { .. }));
                let has_sessions = review
                    .jobs
                    .iter()
                    .any(|j| matches!(j, Job::ClaudeSession { .. }));
                let note = if has_sessions {
                    "Old Claude Code session folders are deleted permanently with every file in \
                     them, Git checkouts included. Each one is checked again first, and kept if \
                     it is in use or holds unpushed Git work. Caches, build folders and \
                     node_modules in this batch are rebuilt or reinstalled when next needed."
                } else if has_build {
                    "Build directories are deleted from inside your repositories — your tools \
                     rebuild them on the next build. No source, no commits and no worktrees are \
                     touched by this batch."
                } else if has_nm {
                    "Caches are regenerable: your tools rebuild them when next needed. The \
                     selected node_modules folders are deleted permanently from inside your \
                     project directories — rebuild each project with npm / yarn / pnpm install."
                } else {
                    "These are regenerable caches: your tools rebuild them the next time they \
                     need them, so they may reappear later. No documents, projects or Git \
                     repositories are touched."
                };
                ui.label(
                    RichText::new(note)
                        .size(style::T_META)
                        .color(t.text_secondary),
                );
                let has = |f: fn(&Job) -> bool| review.jobs.iter().any(f);
                for (present, extra) in [
                    (
                        has(|j| matches!(j, Job::TruncateLog { .. })),
                        "Runaway log files are emptied in place, not deleted: whatever writes \
                         them keeps running, and their old contents are gone.",
                    ),
                    (
                        has(|j| matches!(j, Job::OtherCache { .. })),
                        "Other caches are outside sweepmac's catalogue: each folder is kept and \
                         emptied.",
                    ),
                    (
                        has(|j| matches!(j, Job::SimDevice { .. })),
                        "Deleted simulator devices lose the apps and data installed in them.",
                    ),
                ] {
                    if present {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(extra)
                                .size(style::T_META)
                                .color(t.text_secondary),
                        );
                    }
                }
                ui.add_space(16.0);
                ui.horizontal(|ui| {
                    if ui.add(style::quiet_button(&t, "Cancel")).clicked() {
                        cancel = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let label = if promised > review.estimate {
                            format!("Clean up to {}", human(promised))
                        } else if promised > 0 {
                            format!("Clean {}", human(promised))
                        } else {
                            "Clean selected".to_string()
                        };
                        if ui.add(style::primary_button(&t, &label)).clicked() {
                            confirm = true;
                        }
                    });
                });
            });

        if confirm {
            self.review = None;
            // The batch consumes its selection: once these run, they must not
            // stay ticked into the next scan.
            for key in &review.keys {
                self.selected.remove(key);
            }
            self.run_jobs(review.jobs, review.estimate);
        } else if cancel {
            self.review = None;
        }
    }

    /// The separate, explicit path for irreversible deletion.
    fn danger_dialog(&mut self, ctx: &egui::Context) {
        let Some(danger) = self.danger.clone() else {
            return;
        };
        let t = self.tokens;
        w::backdrop(ctx);
        let mut confirm = false;
        let mut cancel = false;
        let (window, heading, body, lines, ack, button) = match &danger {
            Danger::DockerVolumes { names, total } => (
                "Delete volumes permanently",
                format!(
                    "Permanently delete {} volume{}",
                    names.len(),
                    w::plural(names.len())
                ),
                format!(
                    "This destroys {} of container data — databases, uploads and anything else \
                     written to these volumes. It cannot be undone, and nothing rebuilds it.",
                    human(*total)
                ),
                names
                    .iter()
                    .map(|n| (n.clone(), None))
                    .collect::<Vec<(String, Option<u64>)>>(),
                "I understand this data cannot be recovered",
                "Delete permanently",
            ),
            Danger::AppMedia { media } => (
                "Clear chat media",
                format!("Clear {}", media.label),
                format!(
                    "Deletes {} of photos, videos, voice notes and documents downloaded to this \
                     Mac. Your chats stay, and your phone keeps its own copies, but old media may \
                     not download to the Mac again. Quit {} first.",
                    human(media.size),
                    media.app
                ),
                vec![(short_home(&media.path), Some(media.size))],
                "I understand the Mac's copies can't be restored",
                "Clear media",
            ),
            Danger::ClaudeVm { bundle, size } => (
                "Delete Claude VM image",
                "Quit Claude and delete its VM image".to_string(),
                format!(
                    "Quits Claude if it is open. That stops every reply, Cowork task and Claude \
                     Code session running in the app. Then deletes {} of VM files. Your session \
                     data stays. Claude rebuilds the image when it next needs it, which takes \
                     the space again.",
                    human(*size)
                ),
                vec![(short_home(bundle), Some(*size))],
                "I understand running Claude sessions will stop",
                "Quit and delete",
            ),
        };
        egui::Window::new(window)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .frame(
                egui::Frame::default()
                    .fill(t.surface)
                    .rounding(egui::Rounding::same(12.0))
                    .inner_margin(egui::Margin::same(18.0))
                    .stroke(egui::Stroke::new(1.5_f32, t.danger.gamma_multiply(0.7))),
            )
            .show(ctx, |ui| {
                ui.set_max_width(390.0);
                ui.label(
                    RichText::new(heading.as_str())
                        .size(17.0)
                        .strong()
                        .color(t.danger),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new(body.as_str())
                        .size(style::T_BODY)
                        .color(t.text),
                );
                ui.add_space(10.0);
                w::item_manifest(ui, &t, &lines);
                ui.add_space(12.0);
                ui.checkbox(
                    &mut self.danger_ack,
                    RichText::new(ack)
                        .size(style::T_META)
                        .color(t.text_secondary),
                );
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if ui.add(style::quiet_button(&t, "Cancel")).clicked() {
                        cancel = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let resp =
                            ui.add_enabled(self.danger_ack, style::danger_button(&t, button));
                        if resp.clicked() {
                            confirm = true;
                        }
                        if !self.danger_ack {
                            resp.on_disabled_hover_text(
                                "Tick the box above to confirm you understand",
                            );
                        }
                    });
                });
            });

        if confirm {
            self.danger = None;
            self.danger_ack = false;
            self.run_danger(danger);
        } else if cancel {
            self.danger = None;
            self.danger_ack = false;
        }
    }

    /// Confirmation for removing selected Docker images (regenerable, so this
    /// is the ordinary accent path — not the danger one).
    fn docker_action_dialog(&mut self, ctx: &egui::Context) {
        let Some(action) = self.docker_action.clone() else {
            return;
        };
        let t = self.tokens;
        w::backdrop(ctx);
        let mut confirm = false;
        let mut cancel = false;
        let DockerAction::RemoveImages { names, total, .. } = &action;
        egui::Window::new("Remove images")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .frame(
                egui::Frame::default()
                    .fill(t.surface)
                    .rounding(egui::Rounding::same(12.0))
                    .inner_margin(egui::Margin::same(18.0))
                    .stroke(egui::Stroke::new(1.0_f32, t.divider)),
            )
            .show(ctx, |ui| {
                ui.set_max_width(390.0);
                ui.label(
                    RichText::new(format!("Remove {}", human(*total)))
                        .size(20.0)
                        .strong()
                        .color(t.safe),
                );
                ui.add_space(8.0);
                ui.label(
                    RichText::new(
                        "These images are not used by any container. Docker re-pulls or rebuilds \
                         them the next time something needs them.",
                    )
                    .size(style::T_META)
                    .color(t.text_secondary),
                );
                ui.add_space(10.0);
                let lines: Vec<(String, Option<u64>)> =
                    names.iter().map(|n| (n.clone(), None)).collect();
                w::item_manifest(ui, &t, &lines);
                ui.add_space(16.0);
                ui.horizontal(|ui| {
                    if ui.add(style::quiet_button(&t, "Cancel")).clicked() {
                        cancel = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let label =
                            format!("Remove {} image{}", names.len(), w::plural(names.len()));
                        if ui.add(style::primary_button(&t, &label)).clicked() {
                            confirm = true;
                        }
                    });
                });
            });

        if confirm {
            self.docker_action = None;
            self.run_docker_action(action);
        } else if cancel {
            self.docker_action = None;
        }
    }
}

/// Run an external command, forwarding each stdout/stderr line to the UI so
/// progress is visible live. Blocks until the command exits; returns whether
/// it ran and exited successfully.
/// Run `prog` and stream its output as `Msg::Log` lines, polling `cancel` so
/// a click on Cancel kills it instead of waiting for it to exit on its own.
///
/// stdout and stderr are drained on separate threads: reading one pipe to EOF
/// before touching the other deadlocks as soon as the child fills the other
/// pipe's OS buffer (64 KB) and blocks on write — a real risk for `docker
/// prune`/`xcrun simctl`, which can write plenty to both.
fn stream(
    tx: &Sender<Msg>,
    ctx: &egui::Context,
    cancel: &AtomicBool,
    prog: &str,
    args: &[&str],
) -> bool {
    stream_capture(tx, ctx, cancel, prog, args).0
}

/// Like [`stream`], but also returns the lines it logged, so the caller can act
/// on what the command said (see `reclaimed_nothing`).
fn stream_capture(
    tx: &Sender<Msg>,
    ctx: &egui::Context,
    cancel: &AtomicBool,
    prog: &str,
    args: &[&str],
) -> (bool, Vec<String>) {
    let mut child = match Command::new(prog)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.send(Msg::Log(format!("could not run {prog}: {e}")));
            ctx.request_repaint();
            return (false, Vec::new());
        }
    };
    let pipes: Vec<Box<dyn Read + Send>> = [
        child
            .stdout
            .take()
            .map(|o| Box::new(o) as Box<dyn Read + Send>),
        child
            .stderr
            .take()
            .map(|e| Box::new(e) as Box<dyn Read + Send>),
    ]
    .into_iter()
    .flatten()
    .collect();
    let out = Arc::new(Mutex::new(Vec::new()));
    let readers: Vec<thread::JoinHandle<()>> = pipes
        .into_iter()
        .map(|pipe| {
            let tx = tx.clone();
            let ctx = ctx.clone();
            let out = Arc::clone(&out);
            thread::spawn(move || {
                for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                    if let Ok(mut o) = out.lock() {
                        o.push(line.clone());
                    }
                    let _ = tx.send(Msg::Log(line));
                    ctx.request_repaint();
                }
            })
        })
        .collect();
    let mut killed = false;
    let status = loop {
        if !killed && cancel.load(Ordering::Relaxed) {
            killed = true;
            let _ = child.kill();
            let _ = tx.send(Msg::Log(format!("killed {prog}")));
            ctx.request_repaint();
        }
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => thread::sleep(Duration::from_millis(50)),
            Err(_) => break None,
        }
    };
    for r in readers {
        let _ = r.join();
    }
    let lines = out.lock().map(|o| o.clone()).unwrap_or_default();
    (status.is_some_and(|s| s.success()), lines)
}

/// True when a `docker ... prune` run ended with "Total reclaimed space: 0B",
/// i.e. it exited cleanly having removed nothing.
fn reclaimed_nothing(lines: &[String]) -> bool {
    lines
        .iter()
        .rev()
        .find_map(|l| l.trim().strip_prefix("Total reclaimed space:"))
        .is_some_and(|rest| {
            let v = rest.trim();
            v == "0" || v.starts_with("0B") || v.starts_with("0 B")
        })
}

/// Why a prune of `kind` can come back empty. The image case is the one that
/// surprises people: `docker system df` counts an image as reclaimable while a
/// *stopped* container still pins it, and `image prune` will not touch it.
fn nothing_pruned(kind: &str) -> &'static str {
    match kind {
        "image" => {
            "nothing removed — every image is still referenced by a container, \
                    and stopped containers count. Clean \"Stopped containers\" first, \
                    then re-scan."
        }
        "builder" => "nothing removed — the build cache is already empty.",
        "container" => "nothing removed — no stopped containers.",
        "network" => "nothing removed — no unused networks.",
        _ => "nothing removed.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_reclaim_is_detected() {
        let lines = vec![
            "Deleted Images:".to_string(),
            "Total reclaimed space: 0B".to_string(),
        ];
        assert!(reclaimed_nothing(&lines));
        assert!(!reclaimed_nothing(&[
            "Total reclaimed space: 2.9GB".to_string()
        ]));
        // No prune summary at all: nothing to report on.
        assert!(!reclaimed_nothing(&["some other output".to_string()]));
    }

    #[test]
    fn a_long_failure_stays_inside_recent_activity() {
        let entries = [Activity {
            ok: false,
            summary: "1 of 1 item failed · 0 B reclaimed · ".to_string()
                + &"long reason ".repeat(20),
            detail: Vec::new(),
        }];
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(540.0, 700.0));
        let mut texts: Vec<(String, egui::Rect)> = Vec::new();
        // Several passes, so the section's opening animation finishes.
        for pass in 0..20 {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(f64::from(pass)),
                ..Default::default()
            };
            let out = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    w::activity_section(ui, &style::Tokens::dark(), &entries, true, None, &[]);
                });
            });
            texts = out
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) => {
                        Some((t.galley.text().to_string(), t.visual_bounding_rect()))
                    }
                    _ => None,
                })
                .collect();
        }
        let title = texts
            .iter()
            .find(|(t, _)| t == "Recent activity")
            .unwrap()
            .1;
        let reasons: Vec<_> = texts.iter().filter(|(t, _)| t.contains("failed")).collect();
        assert_eq!(reasons.len(), 2, "header and entry: {texts:?}");
        for (_, r) in reasons {
            assert!(screen.contains_rect(*r), "{r:?} leaves the window");
            assert!(!r.intersects(title), "{r:?} covers the title {title:?}");
        }
    }
}
