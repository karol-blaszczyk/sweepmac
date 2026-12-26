//! sweepmac CLI — find and clear regenerable macOS caches.
//!
//! Safe by default: bare `sweepmac` just scans. Deletion needs `--clean` and a
//! confirmation (skip with `-y`). See `--help`.

use std::collections::BTreeMap;
use std::io::{self, Write};

use sweepmac::{
    app_data, blocked_big_file_roots, blocked_folders, clean_build_dir, clean_target,
    clear_app_media, clear_other_cache, delete_simulator, disk_free, extras, find_big_files_with,
    find_claude_sessions, find_git_repos, find_other_caches, find_runaway_logs, git_available,
    home, human, install_launch_agent, launch_agent_installed, launch_agent_path, notify,
    persist_pty_limit, pty_status, raise_pty_limit, remove_claude_session, remove_worktree,
    run_docker_prune, run_simctl_prune, scan, simulator_devices, target_by_id, threshold_warnings,
    truncate_log, uninstall_launch_agent, whatsapp_media, BigFile, ClaudeSession, GitRepo, LogFile,
    OtherCache, PtyLevel, SimDevice, Warning, Worktree, WorktreeKind, ALL_CATEGORIES,
    DEFAULT_CLEAN_CATEGORIES, EXPLICIT_ONLY_CATEGORIES, OPT_IN_SCAN_CATEGORIES, SIM_IDLE_DAYS,
    TARGETS,
};

const PTY_TARGET: u64 = 999;

struct Options {
    clean: bool,
    assume_yes: bool,
    docker: bool,
    simulators: bool,
    /// Delete simulator devices unused for at least this many days.
    old_simulators: Option<u64>,
    /// Clear WhatsApp's downloaded media (its own confirmation).
    whatsapp_media: bool,
    categories: Option<Vec<String>>, // None = use defaults
    all: bool,
    fix_pty: bool,
    persist: bool,
    /// Path of a single worktree to remove (individual opt-in — never bulk).
    remove_worktree: Option<String>,
    /// `check`: measure the default caches and report crossed thresholds.
    check: bool,
    /// With `check`: also post a macOS notification when something is crossed.
    notify: bool,
    /// `schedule on|off|status`: the opt-in weekly check LaunchAgent.
    schedule: Option<String>,
}

fn main() {
    let opts = match parse_args() {
        Ok(o) => o,
        Err(code) => std::process::exit(code),
    };

    if opts.fix_pty {
        run_fix_pty(opts.persist);
        return;
    }

    if let Some(path) = opts.remove_worktree.clone() {
        run_remove_worktree(&path, opts.assume_yes);
        return;
    }

    if let Some(action) = opts.schedule.as_deref() {
        std::process::exit(run_schedule(action));
    }

    if opts.check {
        run_check(opts.notify);
        return;
    }

    // Which categories are in play.
    let active: Vec<&str> = if opts.all {
        // `envs` holds project virtualenvs: never swept in by --all.
        ALL_CATEGORIES
            .iter()
            .copied()
            .filter(|c| !EXPLICIT_ONLY_CATEGORIES.contains(c))
            .collect()
    } else if let Some(c) = &opts.categories {
        c.iter().map(|s| s.as_str()).collect()
    } else if opts.clean {
        DEFAULT_CLEAN_CATEGORIES.to_vec()
    } else {
        // A bare scan shows every cache, but still does not walk repositories
        // or personal folders: `git` and `big` are opt-in via `-c` or `--all`.
        ALL_CATEGORIES
            .iter()
            .copied()
            .filter(|c| !OPT_IN_SCAN_CATEGORIES.contains(c))
            .collect()
    };
    // Runaway logs, unlisted caches and Claude session folders are always
    // *reported* (unless the user narrowed the scan with -c), so a plain
    // `--clean` still shows them. They are only *cleaned* when their category
    // is asked for.
    let report = |cat: &str| active.contains(&cat) || opts.categories.is_none();
    let clean_logs = opts.clean && active.contains(&"logs");
    let clean_other = opts.clean && active.contains(&"other");
    let clean_claude = opts.clean && active.contains(&"claude");

    let rows = match scan(&active) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    };

    println!("\n  sweepmac — scanning {} cache locations…\n", rows.len());
    print_table(&rows);

    let total: u64 = rows.iter().map(|r| r.size).sum();
    println!("  {}", "─".repeat(58));
    println!("  {:<40} {:>15}", "reclaimable from caches", human(total));
    print_warnings(&threshold_warnings(
        rows.iter().map(|r| (r.id, r.size)),
        disk_free().map(|(free, _)| free),
    ));

    // Repositories are only looked at when the `git` category is asked for —
    // scanning them at all is a departure from the default promise.
    let repos = if active.contains(&"git") {
        scan_git_repos()
    } else {
        Vec::new()
    };
    let git_build: u64 = repos.iter().map(|r| r.build_bytes()).sum();
    if !repos.is_empty() {
        print_git(&repos);
        println!("  {}", "─".repeat(58));
        println!(
            "  {:<40} {:>15}",
            "reclaimable from git build dirs",
            human(git_build)
        );
    }

    let logs = if report("logs") {
        find_runaway_logs()
    } else {
        Vec::new()
    };
    print_logs(&logs, clean_logs);
    let others = if report("other") {
        find_other_caches()
    } else {
        Vec::new()
    };
    print_other(&others, clean_other);
    let sessions = if report("claude") {
        find_claude_sessions()
    } else {
        Vec::new()
    };
    print_claude(&sessions, clean_claude);

    print_extras();
    let sim_days = opts.old_simulators.unwrap_or(SIM_IDLE_DAYS);
    let sims = simulator_devices();
    print_sim_devices(&sims, sim_days);
    print_app_data();
    if active.contains(&"big") {
        print_big(&find_big_files_with(&mut |_| {}), &blocked_big_file_roots());
    }
    print_blocked();
    print_pty();

    if !opts.clean {
        println!(
            "\n  This was a dry run. To actually delete, re-run with --clean\n  (see --help for category and docker/simulator options).\n"
        );
        return;
    }

    // --- Clean mode ---
    let logs_bytes: u64 = if clean_logs {
        logs.iter().map(|l| l.size).sum()
    } else {
        0
    };
    let other_bytes: u64 = if clean_other {
        others.iter().map(|o| o.size).sum()
    } else {
        0
    };
    let free_sessions: Vec<&ClaudeSession> = if clean_claude {
        sessions.iter().filter(|s| s.locked.is_none()).collect()
    } else {
        Vec::new()
    };
    let claude_bytes: u64 = free_sessions.iter().map(|s| s.size).sum();
    let old_sims: Vec<&SimDevice> = if opts.old_simulators.is_some() {
        sims.iter()
            .filter(|d| !d.booted() && d.idle_days.is_some_and(|n| n >= sim_days))
            .collect()
    } else {
        Vec::new()
    };
    let media = if opts.whatsapp_media {
        whatsapp_media().filter(|m| m.size > 0)
    } else {
        None
    };

    let nonempty = rows.iter().filter(|r| r.size > 0).count();
    if nonempty == 0
        && git_build == 0
        && logs_bytes == 0
        && other_bytes == 0
        && claude_bytes == 0
        && old_sims.is_empty()
        && media.is_none()
        && !opts.docker
        && !opts.simulators
    {
        println!("\n  Nothing to clean — caches are already empty.\n");
        return;
    }

    if nonempty > 0 {
        println!(
            "\n  About to clean {nonempty} location(s), reclaiming ~{}.",
            human(total)
        );
    } else {
        println!("\n  About to clean:");
    }
    if opts.docker {
        println!("  + prune Docker build cache and unused images");
    }
    if opts.simulators {
        println!("  + delete unavailable iOS simulators");
    }
    if !old_sims.is_empty() {
        let bytes: u64 = old_sims.iter().map(|d| d.size).sum();
        println!(
            "  + delete {} simulator device(s) unused for {sim_days}+ days ({})",
            old_sims.len(),
            human(bytes)
        );
    }
    if git_build > 0 {
        println!(
            "  + delete {} of regenerable build dirs in {} repo(s)",
            human(git_build),
            repos.len()
        );
    }
    if logs_bytes > 0 {
        println!(
            "  + empty {} runaway log file(s) in place ({})",
            logs.len(),
            human(logs_bytes)
        );
    }
    if other_bytes > 0 {
        println!(
            "  + clear {} unlisted cache folder(s) ({})",
            others.len(),
            human(other_bytes)
        );
    }
    if claude_bytes > 0 {
        println!(
            "  + delete {} old Claude Code session folder(s) and every file in them (up to {})",
            free_sessions.len(),
            human(claude_bytes)
        );
    }

    if !opts.assume_yes && !confirm("\n  Proceed? [y/N] ") {
        println!("  Aborted. Nothing was deleted.\n");
        return;
    }

    // WhatsApp media is personal data, not a cache: it gets its own question,
    // asked before anything runs so the answer can't be lost in the output.
    let media = media.filter(|m| {
        println!(
            "\n  WhatsApp media: {} of photos, videos, voice notes and documents\n  downloaded to this Mac. Your chats stay, and your phone keeps its own\n  copies — but old media may not download to the Mac again.",
            human(m.size)
        );
        opts.assume_yes || confirm("  Clear WhatsApp media too? [y/N] ")
    });

    let mut freed: u64 = 0;
    for row in &rows {
        if row.size == 0 {
            continue;
        }
        let Some(t) = target_by_id(row.id) else {
            continue;
        };
        match clean_target(t, &row.path) {
            Ok(left) => {
                let gone = row.size.saturating_sub(left);
                freed += gone;
                if left > 0 {
                    println!(
                        "  ✓ pruned  {:<24} ({}, kept {} in use)",
                        row.id,
                        human(gone),
                        human(left)
                    );
                } else {
                    println!("  ✓ cleared {:<24} ({})", row.id, human(gone));
                }
            }
            Err(e) => eprintln!("  ✗ {:<24} {}", row.id, e),
        }
    }

    // Build dirs only. Removing a worktree is never part of a bulk clean —
    // it needs --remove-worktree, one at a time.
    for repo in &repos {
        for wt in &repo.worktrees {
            for b in &wt.build {
                match clean_build_dir(&b.path) {
                    Ok(()) => {
                        freed += b.size;
                        println!("  ✓ removed {:<24} ({})", b.label, human(b.size));
                    }
                    Err(e) => eprintln!("  ✗ {:<24} {}", b.label, e),
                }
            }
        }
    }

    if clean_logs {
        for l in &logs {
            match truncate_log(&l.path) {
                Ok(()) => {
                    freed += l.size;
                    println!("  ✓ emptied {:<24} ({})", l.label, human(l.size));
                }
                Err(e) => eprintln!("  ✗ {:<24} {}", l.label, e),
            }
        }
    }

    if clean_other {
        for o in &others {
            match clear_other_cache(&o.path) {
                Ok(()) => {
                    freed += o.size;
                    println!("  ✓ cleared {:<24} ({})", o.label, human(o.size));
                }
                Err(e) => eprintln!("  ✗ {:<24} {}", o.label, e),
            }
        }
    }

    for s in &free_sessions {
        match remove_claude_session(&s.path) {
            Ok(()) => {
                freed += s.size;
                println!("  ✓ deleted {:<24} ({})", s.label, human(s.size));
            }
            Err(e) => eprintln!("  ✗ {:<24} {}", s.label, e),
        }
    }

    if opts.docker {
        println!("\n  Pruning Docker…\n{}", indent(&run_docker_prune()));
    }
    if opts.simulators {
        println!("\n  {}", run_simctl_prune());
    }
    for d in &old_sims {
        match delete_simulator(&d.udid) {
            Ok(_) => {
                freed += d.size;
                println!(
                    "  ✓ deleted simulator {} ({}, {})",
                    d.name,
                    d.runtime,
                    human(d.size)
                );
            }
            Err(e) => eprintln!("  ✗ simulator {}: {e}", d.name),
        }
    }
    if let Some(m) = &media {
        match clear_app_media(m) {
            Ok(()) => {
                freed += m.size;
                println!("  ✓ cleared {:<24} ({})", m.label, human(m.size));
            }
            Err(e) => eprintln!("  ✗ {:<24} {e}", m.label),
        }
    }

    println!("\n  Done. Reclaimed ~{}.\n", human(freed));
}

/// Runaway logs: big, and often still being written to.
fn print_logs(logs: &[LogFile], cleaning: bool) {
    if logs.is_empty() {
        return;
    }
    let bytes: u64 = logs.iter().map(|l| l.size).sum();
    println!("\n  Runaway log files ({}):", human(bytes));
    for l in logs.iter().take(12) {
        let note = if l.active { "  still growing" } else { "" };
        println!(
            "  • {:<40} {:>9}{note}",
            truncate_left(&l.label, 40),
            human(l.size)
        );
    }
    if logs.len() > 12 {
        println!("    ({} more)", logs.len() - 12);
    }
    if logs.iter().any(|l| l.active) {
        println!(
            "    \"still growing\" means a running process writes it: it refills unless\n    that process's log level or rotation is fixed."
        );
    }
    if !cleaning {
        println!("    └ empty them in place (not deleted): sweepmac --clean -c logs");
    }
}

/// Cache folders sweepmac has no entry for.
fn print_other(others: &[OtherCache], cleaning: bool) {
    if others.is_empty() {
        return;
    }
    let bytes: u64 = others.iter().map(|o| o.size).sum();
    println!(
        "\n  Other caches — not in sweepmac's catalogue ({}):",
        human(bytes)
    );
    for o in others.iter().take(15) {
        println!(
            "  • {:<40} {:>9}",
            truncate_left(&o.label, 40),
            human(o.size)
        );
    }
    if others.len() > 15 {
        println!("    ({} more)", others.len() - 15);
    }
    if !cleaning {
        println!("    └ most rebuild themselves; check the names, then: sweepmac --clean -c other");
    }
}

/// Folders that finished Claude Code sessions left in `/private/tmp`.
fn print_claude(sessions: &[ClaudeSession], cleaning: bool) {
    if sessions.is_empty() {
        return;
    }
    let free: u64 = sessions
        .iter()
        .filter(|s| s.locked.is_none())
        .map(|s| s.size)
        .sum();
    println!(
        "\n  Old Claude Code session folders — untouched for 2+ days ({} can go):",
        human(free)
    );
    for s in sessions.iter().take(15) {
        let lock = s
            .locked
            .as_ref()
            .map(|why| format!("  kept: {why}"))
            .unwrap_or_default();
        println!(
            "  • {:<40} {:>9}  {}d old{lock}",
            truncate_left(&s.label, 40),
            human(s.size),
            s.idle_days
        );
    }
    if sessions.len() > 15 {
        println!("    ({} more)", sessions.len() - 15);
    }
    if !cleaning {
        println!(
            "    └ they may hold files a session made for you; look in /private/tmp/claude-*, \
             then: sweepmac --clean -c claude"
        );
    }
}

/// Folders macOS did not let us measure, so a 0 above isn't read as "empty".
fn print_blocked() {
    let blocked = blocked_folders();
    if blocked.is_empty() {
        return;
    }
    let names: Vec<&str> = blocked.iter().map(|b| b.label).collect();
    println!(
        "\n  ⚠ macOS blocked sweepmac from reading: {}\n    └ that space is missing above; allow your terminal in System Settings →\n      Privacy & Security → Full Disk Access",
        names.join(", ")
    );
}

/// Every simulator device, with how long it has been idle.
fn print_sim_devices(devs: &[SimDevice], days: u64) {
    let shown: Vec<&SimDevice> = devs.iter().filter(|d| d.size > 0).collect();
    if shown.is_empty() {
        return;
    }
    println!("\n  iOS simulator devices:");
    for d in shown.iter().take(12) {
        let when = if d.booted() {
            "booted now".to_string()
        } else if !d.available {
            "unavailable".to_string()
        } else {
            match d.idle_days {
                Some(0) => "used today".to_string(),
                Some(n) => format!("unused {n}d"),
                None => "never used".to_string(),
            }
        };
        let name = format!("{} ({})", d.name, d.runtime);
        println!(
            "  • {:<34} {:>9}  {when}",
            truncate(&name, 34),
            human(d.size)
        );
    }
    if shown.len() > 12 {
        println!("    ({} more)", shown.len() - 12);
    }
    let idle: Vec<&&SimDevice> = shown
        .iter()
        .filter(|d| !d.booted() && d.idle_days.is_some_and(|n| n >= days))
        .collect();
    if !idle.is_empty() {
        let bytes: u64 = idle.iter().map(|d| d.size).sum();
        println!(
            "    └ {} unused for {days}+ days ({}): sweepmac --clean --old-simulators [DAYS]",
            idle.len(),
            human(bytes)
        );
    }
}

/// Large single files in personal folders. Never deleted by sweepmac.
fn print_big(files: &[BigFile], blocked: &[&str]) {
    if !blocked.is_empty() {
        println!(
            "\n  ⚠ macOS blocked sweepmac from looking for big files in: {}",
            blocked.join(", ")
        );
        if files.is_empty() {
            return;
        }
    }
    if files.is_empty() {
        println!("\n  Big files: none of 2 GB or more in Movies, Downloads or Desktop.");
        return;
    }
    println!("\n  Big files (report only — sweepmac never deletes these):");
    for f in files.iter().take(20) {
        let age = f
            .age_days
            .map(|d| match d {
                0 => "  today".to_string(),
                n => format!("  {n}d old"),
            })
            .unwrap_or_default();
        println!(
            "  • {:<40} {:>9}{age}",
            truncate_left(&f.label, 40),
            human(f.size)
        );
    }
    if files.len() > 20 {
        println!("    ({} more)", files.len() - 20);
    }
}

fn print_table(rows: &[sweepmac::ScanRow]) {
    println!("  {:<12} {:<34} {:>9}", "ID", "WHAT", "SIZE");
    println!("  {}", "─".repeat(58));
    // Empty caches (including apps that simply aren't installed) are hidden —
    // a row of dashes says nothing actionable.
    let hidden = rows.iter().filter(|r| r.size == 0).count();
    for row in rows.iter().filter(|r| r.size > 0) {
        println!(
            "  {:<12} {:<34} {:>9}",
            row.id,
            truncate(row.desc, 34),
            human(row.size)
        );
        if let Some(t) = target_by_id(row.id).filter(|t| !t.note.is_empty()) {
            println!("  {:<12} └ {}", "", t.note);
        }
    }
    if hidden > 0 {
        println!(
            "  {:<12} {:<34} {:>9}",
            "",
            format!("({hidden} more empty or not installed)"),
            ""
        );
    }
}

/// Thresholds a scan found crossed, with the way to act on them.
fn print_warnings(warnings: &[Warning]) {
    if warnings.is_empty() {
        return;
    }
    println!("\n  Over the limit:");
    for w in warnings {
        println!("  ! {}", w.message());
    }
    println!("    └ review and clean: sweepmac --clean (asks before deleting)");
}

/// `sweepmac check [--notify]`: measure the default caches and free space,
/// print crossed thresholds, and optionally notify. Never deletes. This is
/// what the weekly LaunchAgent runs.
fn run_check(notify_user: bool) {
    let rows = scan(DEFAULT_CLEAN_CATEGORIES).unwrap_or_default();
    let warnings = threshold_warnings(
        rows.iter().map(|r| (r.id, r.size)),
        disk_free().map(|(free, _)| free),
    );
    if warnings.is_empty() {
        println!("  All caches within limits.");
        return;
    }
    print_warnings(&warnings);
    if notify_user {
        let mut body: Vec<String> = warnings.iter().take(2).map(|w| w.message()).collect();
        if warnings.len() > 2 {
            body.push(format!("and {} more", warnings.len() - 2));
        }
        let body = format!("{}. Open sweepmac to review cleanup.", body.join("; "));
        if let Err(e) = notify("sweepmac", &body) {
            eprintln!("  note: could not post a notification: {e}");
        }
    }
}

/// `sweepmac schedule on|off|status`: the opt-in weekly check. It only scans
/// and notifies; deleting always goes through a review.
fn run_schedule(action: &str) -> i32 {
    let Ok(home) = home() else {
        eprintln!("error: $HOME is not set");
        return 1;
    };
    match action {
        "on" => {
            let exe = match std::env::current_exe() {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("error: cannot find this program's path: {e}");
                    return 1;
                }
            };
            match install_launch_agent(&exe) {
                Ok(path) => {
                    println!(
                        "  ✓ Weekly check on (Mondays 10:00): {}\n    It scans and notifies when a limit is crossed. It never deletes.",
                        path.display()
                    );
                    0
                }
                Err(e) => {
                    eprintln!("  ✗ {e}");
                    1
                }
            }
        }
        "off" => match uninstall_launch_agent() {
            Ok(true) => {
                println!("  ✓ Weekly check off.");
                0
            }
            Ok(false) => {
                println!("  Weekly check was not on.");
                0
            }
            Err(e) => {
                eprintln!("  ✗ {e}");
                1
            }
        },
        "status" => {
            if launch_agent_installed(&home) {
                println!(
                    "  Weekly check: on ({})",
                    launch_agent_path(&home).display()
                );
            } else {
                println!("  Weekly check: off (turn on with `sweepmac schedule on`)");
            }
            0
        }
        other => {
            eprintln!("error: unknown schedule action '{other}' (on, off or status)");
            2
        }
    }
}

/// Discover repositories under `$HOME`. Read-only: nothing here can take a
/// git index lock (see `find_git_repos`).
fn scan_git_repos() -> Vec<GitRepo> {
    if !git_available() {
        eprintln!("  note: git is not available — skipping the git category.");
        return Vec::new();
    }
    let Ok(home) = home() else {
        return Vec::new();
    };
    println!("\n  Looking for git repositories under {}…", home.display());
    find_git_repos(&home)
}

/// Report every repository's worktrees: what they hold, and whether removing
/// them is safe. UNSAFE ones are informational only.
fn print_git(repos: &[GitRepo]) {
    println!("\n  Git worktrees and build caches:\n");
    for repo in repos {
        let default = repo
            .default_branch
            .as_deref()
            .unwrap_or("(no default branch)");
        println!("  {}  [{}]", repo.label, default);
        for wt in &repo.worktrees {
            let kind = match wt.kind {
                WorktreeKind::Primary => "repo",
                WorktreeKind::Linked => "worktree",
            };
            let branch = wt.branch.as_deref().unwrap_or("(detached)");
            println!(
                "    {:<8} {:<30} {:<10} {:>9}",
                kind,
                truncate_left(&wt.label, 30),
                truncate(branch, 10),
                human(wt.total)
            );
            println!(
                "             HEAD {:<8}  build {:>9} · source {:>9}",
                short(&wt.head),
                human(wt.build_bytes),
                human(wt.source_bytes)
            );
            match &wt.safety {
                s if s.is_safe() => println!(
                    "             SAFE to remove — sweepmac tags archive/{} first\n             └ sweepmac --remove-worktree {}",
                    wt.branch.as_deref().unwrap_or("…"),
                    wt.path.display()
                ),
                s => println!("             KEEP — {}", s.reason().unwrap_or("")),
            }
        }
        println!();
    }
    println!(
        "  Build dirs ({}) are regenerable and cleaned by --clean.",
        sweepmac::BUILD_DIRS.join(", ")
    );
    println!("  Worktree removal is never bulk: use --remove-worktree <path>, one at a time.");
}

/// Remove one SAFE worktree, after showing exactly what will happen.
fn run_remove_worktree(target: &str, assume_yes: bool) {
    let repos = scan_git_repos();
    let found: Option<&Worktree> = repos
        .iter()
        .flat_map(|r| r.worktrees.iter())
        .find(|w| w.path.ends_with(target.trim_end_matches('/')) || w.label == target);

    let Some(wt) = found else {
        eprintln!("error: no worktree found at '{target}'.");
        eprintln!("       Run `sweepmac -c git` to list what sweepmac can see.");
        std::process::exit(1);
    };

    if let Some(reason) = wt.safety.reason() {
        eprintln!("\n  Refusing to remove {}:\n    {reason}\n", wt.label);
        eprintln!(
            "  Its build dirs ({}) are still reclaimable with `sweepmac --clean -c git`.",
            human(wt.build_bytes)
        );
        std::process::exit(1);
    }

    println!("\n  Remove worktree {}", wt.label);
    println!(
        "    branch      {}",
        wt.branch.as_deref().unwrap_or("(detached)")
    );
    println!("    HEAD        {}", short(&wt.head));
    println!(
        "    reclaims    {} ({} build, {} source)",
        human(wt.total),
        human(wt.build_bytes),
        human(wt.source_bytes)
    );
    println!(
        "\n  sweepmac will tag {} at {} so the commits stay reachable,",
        wt.archive_tag(),
        short(&wt.head)
    );
    println!("  remove the directory, prune the admin entry, then delete the branch.");

    if !assume_yes && !confirm("\n  Proceed? [y/N] ") {
        println!("  Aborted. Nothing was removed.\n");
        return;
    }
    match remove_worktree(wt) {
        Ok(log) => println!(
            "\n{}\n\n  Done. Reclaimed ~{}.\n",
            indent(&log),
            human(wt.total)
        ),
        Err(e) => {
            eprintln!("\n  ✗ {e}\n");
            std::process::exit(1);
        }
    }
}

/// First 8 characters of a commit id.
fn short(sha: &str) -> String {
    sha.chars().take(8).collect()
}

fn print_extras() {
    let extras = extras();
    if extras.is_empty() {
        return;
    }
    println!("\n  Extras (need their own flags to clean):");
    for (label, _p, size) in extras {
        println!("  • {:<34} {:>9}", label, human(size));
    }
    println!("    └ Docker build cache/images: --docker · unavailable simulators: --simulators");
}

/// Large app data sweepmac never deletes — where the space is and how to
/// clear it from the owning app.
fn print_app_data() {
    let rows = app_data();
    if rows.is_empty() {
        return;
    }
    println!("\n  Large app data (clear it in the app — sweepmac never deletes these):");
    for r in rows {
        println!("  • {:<34} {:>9}", truncate(r.label, 34), human(r.size));
        println!("    └ {}", r.hint);
    }
}

fn indent(s: &str) -> String {
    s.lines()
        .map(|l| format!("    {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Show pseudo-terminal node usage, warning when near/at the kernel cap.
fn print_pty() {
    let Some(pty) = pty_status() else { return };
    let pct = if pty.cap > 0 {
        pty.nodes as f64 / pty.cap as f64 * 100.0
    } else {
        0.0
    };
    match pty.level {
        PtyLevel::Ok => {
            println!(
                "\n  pty terminals: {}/{} nodes ({:.0}%)",
                pty.nodes, pty.cap, pct
            );
        }
        PtyLevel::Warn => {
            println!(
                "\n  ⚠ pty terminals: {}/{} nodes ({:.0}%) — getting close to the cap.\n    Run `sweepmac fix-pty` to raise the limit.",
                pty.nodes, pty.cap, pct
            );
        }
        PtyLevel::Critical => {
            println!(
                "\n  ⚠ pty LIMIT REACHED: {}/{} nodes — new shells will fail with\n    \"Device not configured\". Run `sweepmac fix-pty` to fix instantly (no reboot).",
                pty.nodes, pty.cap
            );
        }
    }
}

/// Raise (and optionally persist) the pty node cap via a native admin prompt.
fn run_fix_pty(persist: bool) {
    if let Some(pty) = pty_status() {
        println!(
            "\n  pty terminals: {}/{} nodes (cap {})",
            pty.nodes, pty.cap, pty.cap
        );
    }
    println!(
        "  Raising kern.tty.ptmx_max to {PTY_TARGET}{}…",
        if persist {
            " and persisting to /etc/sysctl.conf"
        } else {
            ""
        }
    );
    println!("  (a macOS password dialog will appear)\n");

    let result = if persist {
        persist_pty_limit(PTY_TARGET)
    } else {
        raise_pty_limit(PTY_TARGET)
    };
    match result {
        Ok(_) => {
            println!("  ✓ kern.tty.ptmx_max is now {PTY_TARGET}.");
            if !persist {
                println!("    (resets on reboot — use `sweepmac fix-pty --persist` to make it permanent)");
            }
        }
        Err(e) if e == "cancelled" => println!("  Cancelled at the password prompt."),
        Err(e) => {
            eprintln!("  ✗ failed: {e}");
            std::process::exit(1);
        }
    }
}

fn confirm(prompt: &str) -> bool {
    print!("{prompt}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    if io::stdin().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim().to_lowercase().as_str(), "y" | "yes")
}

/// Truncate a path from the LEFT — the tail (worktree name) is what identifies
/// it, so that is the half worth keeping.
fn truncate_left(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    let mut out = String::from("…");
    out.extend(s.chars().skip(n - max.saturating_sub(1)));
    out
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn parse_args() -> Result<Options, i32> {
    let mut opts = Options {
        clean: false,
        assume_yes: false,
        docker: false,
        simulators: false,
        old_simulators: None,
        whatsapp_media: false,
        categories: None,
        all: false,
        fix_pty: false,
        persist: false,
        remove_worktree: None,
        check: false,
        notify: false,
        schedule: None,
    };

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_help();
                return Err(0);
            }
            "scan" => {}
            "check" => opts.check = true,
            "--notify" => opts.notify = true,
            "schedule" => {
                let action = args.get(i + 1).filter(|a| !a.starts_with('-'));
                if action.is_some() {
                    i += 1;
                }
                opts.schedule = Some(action.cloned().unwrap_or_else(|| "status".into()));
            }
            "fix-pty" => opts.fix_pty = true,
            "--persist" => opts.persist = true,
            "--clean" => opts.clean = true,
            "-y" | "--yes" => opts.assume_yes = true,
            "--docker" => opts.docker = true,
            "--simulators" => opts.simulators = true,
            "--old-simulators" => {
                // Optional day count: `--old-simulators 60`.
                let days = args.get(i + 1).and_then(|a| a.parse::<u64>().ok());
                if days.is_some() {
                    i += 1;
                }
                opts.old_simulators = Some(days.unwrap_or(SIM_IDLE_DAYS));
            }
            "--whatsapp-media" => opts.whatsapp_media = true,
            "--all" => opts.all = true,
            "--remove-worktree" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --remove-worktree needs a worktree path");
                    return Err(2);
                }
                opts.remove_worktree = Some(args[i].clone());
            }
            "--category" | "-c" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --category needs a value (e.g. dev,macos)");
                    return Err(2);
                }
                let cats: Vec<String> = args[i]
                    .split(',')
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect();
                for c in &cats {
                    if !ALL_CATEGORIES.contains(&c.as_str()) {
                        eprintln!(
                            "error: unknown category '{c}'. Valid: {}",
                            ALL_CATEGORIES.join(", ")
                        );
                        return Err(2);
                    }
                }
                opts.categories = Some(cats);
            }
            other => {
                eprintln!("error: unknown argument '{other}' (try --help)");
                return Err(2);
            }
        }
        i += 1;
    }
    Ok(opts)
}

fn print_help() {
    let mut by_cat: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for t in TARGETS {
        by_cat.entry(t.category).or_default().push(t.id);
    }
    println!(
        "sweepmac — tiny macOS cleanup helper

USAGE:
    sweepmac [scan]                 Dry run: scan and report sizes (default)
    sweepmac --clean                Clean default categories ({defaults})
    sweepmac --clean --all          Also clean app caches + ML models (re-download)
    sweepmac --clean -c envs        Delete Poetry virtualenvs (never in --all;
                                    each project needs `poetry install` after)
    sweepmac --clean -c models      Clean downloaded ML models only
    sweepmac --clean -c dev,xcode   Clean only the given categories
    sweepmac --clean --docker       Also prune Docker build cache + images
    sweepmac --clean --simulators   Also delete unavailable iOS simulators
    sweepmac --clean --old-simulators [DAYS]
                                    Delete simulator devices unused for DAYS
                                    (default {sim_days}); booted ones are kept
    sweepmac --clean -c logs        Empty runaway log files in place
    sweepmac --clean -c other       Clear cache folders not in the catalogue
    sweepmac --clean -c claude      Delete Claude Code session folders untouched
                                    for 2+ days (never in --all); ones in use or
                                    with unpushed Git work are kept
    sweepmac -c big                 Report files over 2 GB in Movies,
                                    Downloads and Desktop (never deleted)
    sweepmac --clean --whatsapp-media
                                    Clear WhatsApp's downloaded media (asks
                                    separately; your phone keeps its copy)
    sweepmac -c git                 Find git worktrees + their build dirs
    sweepmac --clean -c git         Delete those build dirs (regenerable)
    sweepmac --remove-worktree <p>  Remove one SAFE worktree (archives it first)
    sweepmac check [--notify]       Report caches over their limit and low disk
                                    space (uv over 5 GB, under 15 GB free)
    sweepmac schedule on|off|status Opt-in weekly `check --notify` LaunchAgent;
                                    it notifies, it never deletes
    sweepmac fix-pty [--persist]    Raise the macOS pty limit (fixes \"out of
                                    pty devices\"); --persist survives reboots

OPTIONS:
    -c, --category <csv>   Comma-separated categories: {cats}
        --all              Include every category but envs and claude (adds app caches, models AND git)
        --clean            Actually delete (otherwise it's a dry run)
    -y, --yes              Skip the confirmation prompt
        --docker           Run `docker builder/image prune -af`
        --simulators       Run `xcrun simctl delete unavailable`
        --old-simulators [DAYS]
                           `xcrun simctl delete` each device unused for DAYS
        --whatsapp-media   Clear WhatsApp media (refuses while WhatsApp runs)
        --remove-worktree <path>
                           Remove a single SAFE git worktree. Tags its tip as
                           archive/<branch> first, so no commit is ever lost.
        --persist          With fix-pty: also write to /etc/sysctl.conf
    -h, --help             Show this help

CATEGORIES:",
        defaults = DEFAULT_CLEAN_CATEGORIES.join(", "),
        cats = ALL_CATEGORIES.join(", "),
        sim_days = SIM_IDLE_DAYS,
    );
    for (cat, ids) in by_cat {
        println!("    {cat:<8} {}", ids.join(", "));
    }
    println!(
        "    {:<8} log files over 256 MB, emptied in place (reported by default)",
        "logs"
    );
    println!(
        "    {:<8} cache folders the catalogue doesn't name (reported by default)",
        "other"
    );
    println!(
        "    {:<8} old Claude Code session folders in /private/tmp (reported by default)",
        "claude"
    );
    println!(
        "    {:<8} git worktrees + regenerable build dirs (opt-in)",
        "git"
    );
    println!(
        "    {:<8} files over 2 GB in Movies/Downloads/Desktop, report only (opt-in)",
        "big"
    );
    println!(
        "\nSafe by default: only regenerable caches are touched, and nothing is\ndeleted without --clean. App caches, ML models, virtualenvs and the git category are opt-in, and\nrepositories are only looked at when you ask for `-c git` (or --all).\nEven then, --clean only deletes regenerable build dirs; removing a worktree\nis always one explicit --remove-worktree at a time, and only when sweepmac\nhas verified its content is already on the default branch.\n"
    );
}
