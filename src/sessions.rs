//! Leftover Claude Code session folders in `/private/tmp/claude-<uid>`.
//!
//! Each session gets a scratch folder there, and nothing removes it when the
//! session ends. They can hold whole Git checkouts, so a folder is only offered
//! once it has been idle for [`CLAUDE_SESSION_IDLE`], and it is locked while a
//! process uses it or while a checkout in it holds work that exists nowhere
//! else. Every check that can't be completed counts as a reason to lock.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, SystemTime};

use crate::{git_cmd, home, in_build_dir, output_with_timeout, would_ask_for_access};

/// A session folder counts as leftover once nothing in it changed for this long.
pub const CLAUDE_SESSION_IDLE: Duration = Duration::from_secs(2 * 24 * 60 * 60);

/// Session folders smaller than this are left out of the report.
pub const CLAUDE_SESSION_MIN_BYTES: u64 = 10 * 1024 * 1024;

/// How long one Git, `ps` or `lsof` query may take before it counts as failed.
const CHECK_TIMEOUT: Duration = Duration::from_secs(60);

/// One leftover session folder.
#[derive(Clone, Debug)]
pub struct ClaudeSession {
    pub path: PathBuf,
    /// The project and session, e.g. `Repositories-sweepmac 281fd732`.
    pub label: String,
    pub size: u64,
    /// Whole days since anything in the folder changed.
    pub idle_days: u64,
    /// Git repositories and worktrees inside.
    pub checkouts: usize,
    /// Why it must not be deleted, if anything stands in the way.
    pub locked: Option<String>,
}

/// What a walk of one idle session folder found.
#[derive(Default)]
struct Contents {
    size: u64,
    newest: Option<SystemTime>,
    /// Folders with a `.git` in them.
    checkouts: Vec<PathBuf>,
    /// Repositories without a working tree.
    bare: Vec<PathBuf>,
    unreadable: bool,
}

/// Command lines, environments and open files of the running processes, as one
/// text. `None` when they could not be read.
struct Usage(Option<String>);

impl Usage {
    fn read(uid: u32) -> Self {
        let mut ps = Command::new("/bin/ps");
        ps.args(["-axwwE", "-o", "command="]);
        let mut lsof = Command::new("/usr/sbin/lsof");
        lsof.args(["-nPw", "-Fn", "-u", &uid.to_string()]);
        let text = |cmd: &mut Command, expect: &str| {
            let out = output_with_timeout(cmd, CHECK_TIMEOUT)?;
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            // lsof exits 1 when any single file can't be examined, so judge by
            // the output instead of the exit code.
            text.contains(expect).then_some(text)
        };
        Usage(
            text(&mut ps, " PATH=")
                .zip(text(&mut lsof, "\nn/"))
                .map(|(a, b)| a + &b),
        )
    }

    /// Whether a running process mentions the session. Its id is part of the
    /// folder's path, so this covers the path too, however it is spelled.
    fn lock_reason(&self, id: &str) -> Option<String> {
        match &self.0 {
            None => Some("couldn't check whether it is in use".into()),
            Some(text) if mentions(text, id) => Some("in use".into()),
            Some(_) => None,
        }
    }
}

/// Whether `id` occurs in `text` as a whole word.
fn mentions(text: &str, id: &str) -> bool {
    let word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric());
    text.match_indices(id).any(|(at, _)| {
        !word(text[..at].chars().next_back()) && !word(text[at + id.len()..].chars().next())
    })
}

/// Claude Code's temp folder for the current user, when there is one. It must
/// be a real folder owned by the user: anyone can create names in `/tmp`.
fn sessions_root() -> Option<(PathBuf, u32)> {
    let uid = fs::metadata(home().ok()?).ok()?.uid();
    let root = PathBuf::from(format!("/private/tmp/claude-{uid}"));
    let meta = fs::symlink_metadata(&root).ok()?;
    (meta.is_dir() && meta.uid() == uid).then_some((root, uid))
}

/// Whether `name` looks like a session's UUID.
fn is_uuid(name: &str) -> bool {
    let lens: Vec<usize> = name.split('-').map(str::len).collect();
    lens == [8, 4, 4, 4, 12] && name.chars().all(|c| c == '-' || c.is_ascii_hexdigit())
}

/// The display label of `path` when it is a session folder directly under
/// `root`: `s/<number>` or `<project>/<uuid>`. Anything else in there (shared
/// caches, state files) is not a session.
fn session_label(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let parts: Vec<&str> = rel.iter().map(|p| p.to_str()).collect::<Option<_>>()?;
    let [group, id] = parts[..] else { return None };
    let real_dir = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    if !real_dir(&root.join(group)) || !real_dir(path) {
        return None;
    }
    if group == "s" && id.len() >= 6 && id.chars().all(|c| c.is_ascii_digit()) {
        return Some(format!("Session {id}"));
    }
    if group.starts_with('-') && is_uuid(id) {
        // `-Users-me-Repositories-app` is the project path with `/` as `-`.
        let project = group.trim_start_matches('-');
        let project = project
            .strip_prefix("Users-")
            .and_then(|p| p.split_once('-'))
            .map_or(project, |(_user, rest)| rest);
        return Some(format!("{project} {}", &id[..8]));
    }
    None
}

/// Every session folder under `root`.
fn session_folders(root: &Path) -> Vec<(PathBuf, String)> {
    let list = |dir: &Path| -> Vec<PathBuf> {
        fs::read_dir(dir)
            .map(|es| es.flatten().map(|e| e.path()).collect())
            .unwrap_or_default()
    };
    list(root)
        .iter()
        .filter(|g| fs::symlink_metadata(g).is_ok_and(|m| m.is_dir()))
        .flat_map(|g| list(g))
        .filter_map(|p| session_label(root, &p).map(|label| (p, label)))
        .collect()
}

/// Levels with more entries than this are split across threads.
const SPLIT_LEVEL: usize = 512;

/// Walk one session folder. `None` as soon as something in it changed after
/// `cutoff`. Goes level by level: new files are mostly near the top, so the
/// folder of an active session is dropped before its big trees are read.
fn walk_idle(session: &Path, cutoff: SystemTime) -> Option<Contents> {
    let mut found = Contents::default();
    let mut linked: HashSet<(u64, u64)> = HashSet::new();
    let mut level = vec![(session.to_path_buf(), false)];
    while !level.is_empty() {
        let per_thread = level.len().div_ceil(crate::SCAN_THREADS).max(SPLIT_LEVEL);
        let parts: Vec<Option<Level>> = thread::scope(|scope| {
            let walks: Vec<_> = level
                .chunks(per_thread)
                .map(|part| scope.spawn(move || walk_level(part, cutoff)))
                .collect();
            // A walk that panicked counts as "recently changed".
            walks.into_iter().map(|w| w.join().ok()?).collect()
        });
        level = Vec::new();
        for part in parts {
            let part = part?;
            found.size += part.contents.size;
            found.newest = found.newest.max(part.contents.newest);
            found.checkouts.extend(part.contents.checkouts);
            found.bare.extend(part.contents.bare);
            found.unreadable |= part.contents.unreadable;
            for (file, bytes) in part.linked {
                if linked.insert(file) {
                    found.size += bytes;
                }
            }
            level.extend(part.below);
        }
    }
    Some(found)
}

/// What one thread found in its part of a level.
#[derive(Default)]
struct Level {
    contents: Contents,
    /// Hard-linked files as `((dev, ino), bytes)`, to be counted once each.
    linked: Vec<((u64, u64), u64)>,
    /// The entries one level down.
    below: Vec<(PathBuf, bool)>,
}

/// Look at `entries`. Each comes with a flag that says whether it is inside a
/// repository's own data, where nothing is a checkout.
fn walk_level(entries: &[(PathBuf, bool)], cutoff: SystemTime) -> Option<Level> {
    let mut out = Level::default();
    let found = &mut out.contents;
    for (path, in_git) in entries {
        let mut in_git = *in_git;
        let Ok(meta) = fs::symlink_metadata(path) else {
            found.unreadable = true;
            continue;
        };
        let modified = meta.modified().ok()?;
        if modified > cutoff {
            return None;
        }
        found.newest = found.newest.max(Some(modified));
        let bytes = meta.blocks() * 512;
        if !meta.is_dir() {
            if meta.nlink() > 1 {
                out.linked.push(((meta.dev(), meta.ino()), bytes));
            } else {
                found.size += bytes;
            }
            continue;
        }
        found.size += bytes;
        let Ok(listing) = fs::read_dir(path) else {
            found.unreadable = true;
            continue;
        };
        let mut names = Vec::new();
        for entry in listing {
            match entry {
                Ok(e) => names.push(e.file_name()),
                Err(_) => found.unreadable = true,
            }
        }
        if !in_git {
            let has = |n: &str| names.iter().any(|x| x == n);
            if has(".git") {
                found.checkouts.push(path.clone());
            }
            if has("HEAD") && has("objects") && has("refs") {
                found.bare.push(path.clone());
                in_git = true;
            }
        }
        for name in names {
            let inside = in_git || name == ".git";
            out.below.push((path.join(name), inside));
        }
    }
    Some(out)
}

/// Run a read-only Git query. Unlike [`crate::git`], a failure keeps apart from
/// an empty answer. `fsmonitor` is off because a checkout's own config could
/// name a program for it, and a partial clone must not start downloading.
fn ask_git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = git_cmd();
    cmd.env("GIT_NO_LAZY_FETCH", "1");
    cmd.args(["-c", "core.fsmonitor=false", "-C"]).arg(dir);
    cmd.args(args);
    match output_with_timeout(&mut cmd, CHECK_TIMEOUT) {
        Some(out) if out.status.success() => {
            Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
        }
        _ => Err("couldn't check a Git checkout".into()),
    }
}

fn count_commits(dir: &Path, revs: &[&str]) -> Result<u64, String> {
    let mut args = vec!["rev-list", "--count"];
    args.extend(revs);
    ask_git(dir, &args)?
        .parse()
        .map_err(|_| "couldn't check a Git checkout".to_string())
}

/// What a repository says when it holds commits no remote-tracking branch has.
/// "Possibly": a single-branch clone doesn't record the branches it pushed, and
/// asking the server would mean going online.
const UNPUSHED: &str = "possibly unpushed commits";

/// Tags kept as single files, which is how tags made here are stored. The ones
/// a clone brought along are packed into one file and exist on the remote.
fn loose_tags(common: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut dirs = vec![common.join("refs/tags")];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if let Some(name) = path.strip_prefix(common).ok().and_then(|p| p.to_str()) {
                out.push(name.to_string());
            }
        }
    }
    out
}

/// `Err` with the reason when deleting `checkout` would lose work: uncommitted
/// files, or commits and stashes that exist only inside `session`. For a
/// worktree of a repository outside the session, `Ok` holds that repository.
fn check_checkout(session: &Path, checkout: &Path) -> Result<Option<PathBuf>, String> {
    // A worktree's `.git` file names its repository. Git would open that, and
    // macOS would ask the user about it if it is in Documents.
    if let (Ok(link), Ok(home)) = (fs::read_to_string(checkout.join(".git")), home()) {
        let repo = Path::new(link.trim_start_matches("gitdir:").trim());
        if would_ask_for_access(repo, &home) {
            return Err("couldn't check a Git checkout".into());
        }
    }
    // With a broken `.git`, Git would answer for a repository further up.
    let top = ask_git(checkout, &["rev-parse", "--show-toplevel"])?;
    if fs::canonicalize(top).ok() != fs::canonicalize(checkout).ok() {
        return Err("couldn't check a Git checkout".into());
    }
    let status = ask_git(
        checkout,
        &["status", "--porcelain", "--untracked-files=normal"],
    )?;
    let changed = status
        .lines()
        .filter(|l| !l.strip_prefix("?? ").is_some_and(in_build_dir))
        .count();
    if changed > 0 {
        return Err("uncommitted changes".into());
    }

    let common = PathBuf::from(ask_git(
        checkout,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?);
    let has_head = ask_git(checkout, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_ok();
    if !common.starts_with(session) {
        // The other repository keeps its branches; only a detached HEAD can
        // hold commits that go away with the worktree.
        if has_head
            && count_commits(
                checkout,
                &["HEAD", "--not", "--branches", "--remotes", "--tags"],
            )? > 0
        {
            return Err("commits on no branch".into());
        }
        return Ok(Some(common));
    }
    let tags = loose_tags(&common);
    let mut revs = vec!["--branches"];
    // Named in full: `--glob=refs/stash` would only match refs below it.
    let stash = ["rev-parse", "--verify", "--quiet", "refs/stash"];
    if ask_git(checkout, &stash).is_ok() {
        revs.push("refs/stash");
    }
    if has_head {
        revs.push("HEAD");
    }
    if tags.len() > 500 {
        revs.push("--tags"); // too many to name one by one
    } else {
        revs.extend(tags.iter().map(String::as_str));
    }
    revs.extend(["--not", "--remotes"]);
    if count_commits(checkout, &revs)? > 0 {
        return Err(UNPUSHED.into());
    }
    let elsewhere = fs::read_dir(common.join("worktrees"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| fs::read_to_string(e.path().join("gitdir")).ok())
        .map(|p| PathBuf::from(p.trim()))
        .any(|p| !p.starts_with(session) && p.exists());
    if elsewhere {
        return Err("a worktree elsewhere needs it".into());
    }
    Ok(None)
}

/// Check every repository in the folder. `Ok` lists `(repository, worktree)`
/// for the worktrees that belong to a repository outside it.
fn check_git(session: &Path, found: &Contents) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let mut outside = Vec::new();
    for checkout in &found.checkouts {
        if let Some(repo) = check_checkout(session, checkout)? {
            outside.push((repo, checkout.clone()));
        }
    }
    for bare in &found.bare {
        if count_commits(bare, &["--all", "--not", "--remotes"])? > 0 {
            return Err(UNPUSHED.into());
        }
    }
    Ok(outside)
}

/// Why the folder must stay, or the outside worktrees deleting it would end.
fn check_session(
    session: &Path,
    found: &Contents,
    usage: &Usage,
) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let id = session.file_name().unwrap_or_default().to_string_lossy();
    if let Some(reason) = usage.lock_reason(&id) {
        return Err(reason);
    }
    if found.unreadable {
        return Err("couldn't read all of it".into());
    }
    check_git(session, found)
}

/// Find leftover Claude Code session folders of at least
/// [`CLAUDE_SESSION_MIN_BYTES`], largest first. Read-only.
pub fn find_claude_sessions() -> Vec<ClaudeSession> {
    let Some((root, uid)) = sessions_root() else {
        return Vec::new();
    };
    let Some(cutoff) = SystemTime::now().checked_sub(CLAUDE_SESSION_IDLE) else {
        return Vec::new();
    };
    find_sessions_in(&root, cutoff, CLAUDE_SESSION_MIN_BYTES, &Usage::read(uid))
}

fn find_sessions_in(
    root: &Path,
    cutoff: SystemTime,
    min_bytes: u64,
    usage: &Usage,
) -> Vec<ClaudeSession> {
    let folders = session_folders(root);
    let next = AtomicUsize::new(0);
    let out = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..crate::SCAN_THREADS.min(folders.len()) {
            scope.spawn(|| {
                while let Some((path, label)) = folders.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let Some(found) = walk_idle(path, cutoff) else {
                        continue;
                    };
                    if found.size < min_bytes {
                        continue;
                    }
                    let idle = found
                        .newest
                        .and_then(|t| SystemTime::now().duration_since(t).ok())
                        .unwrap_or_default();
                    let session = ClaudeSession {
                        path: path.clone(),
                        label: label.clone(),
                        size: found.size,
                        idle_days: idle.as_secs() / 86_400,
                        checkouts: found.checkouts.len() + found.bare.len(),
                        locked: check_session(path, &found, usage).err(),
                    };
                    if let Ok(mut out) = out.lock() {
                        out.push(session);
                    }
                }
            });
        }
    });
    let mut out = out.into_inner().unwrap_or_default();
    out.sort_by_key(|s| std::cmp::Reverse(s.size));
    out
}

/// Delete one leftover session folder. Runs every check again first, because
/// the scan may be old by now, and refuses if any of them fails.
pub fn remove_claude_session(path: &Path) -> Result<(), String> {
    let (root, uid) = sessions_root().ok_or("Claude Code has no temp folder")?;
    let cutoff = SystemTime::now()
        .checked_sub(CLAUDE_SESSION_IDLE)
        .ok_or("the clock is wrong")?;
    remove_session_in(&root, path, cutoff, &Usage::read(uid))
}

fn remove_session_in(
    root: &Path,
    path: &Path,
    cutoff: SystemTime,
    usage: &Usage,
) -> Result<(), String> {
    if session_label(root, path).is_none() {
        return Err("not a Claude session folder".into());
    }
    let found = walk_idle(path, cutoff).ok_or("it was used again, so it was kept")?;
    let outside = check_session(path, &found, usage).map_err(|why| format!("kept: {why}"))?;
    remove_tree(path).map_err(|e| e.to_string())?;
    // Tell the owning repositories, or they keep the branch marked as checked
    // out. The files are gone either way, so a failure here is harmless.
    for (repo, worktree) in outside {
        let mut cmd = git_cmd();
        cmd.arg("--git-dir").arg(&repo);
        cmd.args(["worktree", "remove", "--force"]).arg(&worktree);
        let _ = output_with_timeout(&mut cmd, CHECK_TIMEOUT);
    }
    Ok(())
}

/// `remove_dir_all`, also for trees with read-only folders (Go's module cache).
fn remove_tree(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            make_folders_writable(path);
            fs::remove_dir_all(path)
        }
        other => other,
    }
}

fn make_folders_writable(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    let mode = meta.permissions().mode();
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(mode | 0o700));
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        make_folders_writable(&entry.path());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "123456789012";

    fn idle() -> Usage {
        Usage(Some("/bin/zsh PATH=/usr/bin\nn/dev/null".into()))
    }

    /// A cutoff in the future, so files made by the test count as old.
    fn later() -> SystemTime {
        SystemTime::now() + Duration::from_secs(3600)
    }

    fn sh_git(dir: &Path, args: &[&str]) {
        let ok = Command::new(crate::git_bin())
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            ok.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&ok.stderr)
        );
    }

    /// A temp root with one session, plus a repository outside that root with
    /// one commit on `main`.
    fn fixture(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("sweepmac_cs_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let session = base.join("root/s").join(ID);
        fs::create_dir_all(session.join("scratchpad")).unwrap();
        let origin = base.join("origin");
        fs::create_dir_all(&origin).unwrap();
        sh_git(&origin, &["init", "-q", "-b", "main"]);
        fs::write(origin.join("a.txt"), "a").unwrap();
        sh_git(&origin, &["add", "."]);
        sh_git(&origin, &["commit", "-q", "-m", "first"]);
        let base = fs::canonicalize(base).unwrap();
        (
            base.join("root"),
            base.join("root/s").join(ID),
            base.join("origin"),
        )
    }

    fn clone(session: &Path, origin: &Path) -> PathBuf {
        let to = session.join("scratchpad/clone");
        sh_git(
            session,
            &[
                "clone",
                "-q",
                &origin.to_string_lossy(),
                &to.to_string_lossy(),
            ],
        );
        to
    }

    fn lock_of(root: &Path) -> Option<String> {
        let found = find_sessions_in(root, later(), 0, &idle());
        assert_eq!(found.len(), 1);
        found[0].locked.clone()
    }

    fn done(root: &Path) {
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn only_session_folders_are_found() {
        let (root, session, _) = fixture("names");
        let uuid = "281fd732-4a4d-4858-8299-f7b38a5c0f39";
        let project = root.join("-Users-me-Repositories-app").join(uuid);
        for d in [
            &project,
            &root.join("bundled-skills/1.0"),
            &root.join("s/abc"),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        std::os::unix::fs::symlink(&project, root.join("s/999999999999")).unwrap();
        let mut found = session_folders(&root);
        found.sort();
        assert_eq!(
            found,
            [
                (project, "Repositories-app 281fd732".to_string()),
                (session, format!("Session {ID}")),
            ]
        );
        done(&root);
    }

    #[test]
    fn recent_sessions_are_not_offered_or_removed() {
        let (root, session, _) = fixture("recent");
        let cutoff = SystemTime::now() - Duration::from_secs(3600);
        assert!(find_sessions_in(&root, cutoff, 0, &idle()).is_empty());
        assert!(remove_session_in(&root, &session, cutoff, &idle()).is_err());
        assert!(session.exists());
        done(&root);
    }

    #[test]
    fn a_session_in_use_or_unknown_is_locked() {
        let (root, session, _) = fixture("use");
        let running = Usage(Some(format!("claude --dir /tmp/claude-501/s/{ID}/x")));
        for (usage, why) in [(running, "in use"), (Usage(None), "couldn't check")] {
            let found = find_sessions_in(&root, later(), 0, &usage);
            assert!(found[0].locked.as_deref().unwrap().contains(why));
            assert!(remove_session_in(&root, &session, later(), &usage).is_err());
            assert!(session.exists());
        }
        assert!(!mentions(&format!("9{ID} {ID}0"), ID));
        done(&root);
    }

    #[test]
    fn running_processes_are_seen() {
        let (root, session, _) = fixture("live");
        let uid = fs::metadata(&root).unwrap().uid();
        // Only its working directory names the folder.
        let mut child = Command::new("/bin/sleep")
            .arg("60")
            .current_dir(&session)
            .spawn()
            .unwrap();
        let reason = Usage::read(uid).lock_reason(ID);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(reason.as_deref(), Some("in use"));
        done(&root);
    }

    #[test]
    fn a_pushed_clone_is_free_and_local_work_locks_it() {
        let (root, session, origin) = fixture("clone");
        let repo = clone(&session, &origin);
        assert_eq!(lock_of(&root), None);

        // Build output nobody committed is not work.
        fs::create_dir_all(repo.join("node_modules")).unwrap();
        fs::write(repo.join("node_modules/x.js"), "x").unwrap();
        assert_eq!(lock_of(&root), None);

        fs::write(repo.join("new.txt"), "n").unwrap();
        assert_eq!(lock_of(&root).as_deref(), Some("uncommitted changes"));

        sh_git(&repo, &["add", "new.txt"]);
        sh_git(&repo, &["stash", "-q"]);
        assert_eq!(lock_of(&root).as_deref(), Some(UNPUSHED));
        sh_git(&repo, &["stash", "drop", "-q"]);
        assert_eq!(lock_of(&root), None);

        // Tags that came with the clone are on the remote; one made here isn't.
        sh_git(&repo, &["checkout", "-q", "--detach"]);
        sh_git(&repo, &["commit", "-q", "--allow-empty", "-m", "tagged"]);
        sh_git(&repo, &["tag", "v1"]);
        sh_git(&repo, &["checkout", "-q", "main"]);
        assert_eq!(lock_of(&root).as_deref(), Some(UNPUSHED));
        sh_git(&repo, &["pack-refs", "--all"]);
        assert_eq!(lock_of(&root), None);

        // A commit on a branch that isn't checked out counts too.
        sh_git(&repo, &["checkout", "-q", "-b", "side"]);
        sh_git(&repo, &["commit", "-q", "--allow-empty", "-m", "local"]);
        sh_git(&repo, &["checkout", "-q", "main"]);
        assert_eq!(lock_of(&root).as_deref(), Some(UNPUSHED));
        let err = remove_session_in(&root, &session, later(), &idle()).unwrap_err();
        assert!(err.contains("unpushed"), "{err}");
        assert!(repo.join("a.txt").exists());
        done(&root);
    }

    #[test]
    fn a_broken_or_remoteless_repository_locks_it() {
        let (root, session, origin) = fixture("broken");
        let repo = session.join("scratchpad/broken");
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join(".git"), "gitdir: /nowhere").unwrap();
        assert!(lock_of(&root).unwrap().contains("couldn't check"));
        fs::remove_dir_all(&repo).unwrap();

        let bare = session.join("scratchpad/remote.git");
        sh_git(
            &session,
            &[
                "clone",
                "-q",
                "--bare",
                &origin.to_string_lossy(),
                &bare.to_string_lossy(),
            ],
        );
        assert_eq!(lock_of(&root).as_deref(), Some(UNPUSHED));
        done(&root);
    }

    #[test]
    fn a_worktree_of_an_outside_repository_goes_and_its_branch_stays() {
        let (root, session, origin) = fixture("worktree");
        let wt = session.join("scratchpad/wt");
        sh_git(
            &origin,
            &["worktree", "add", "-q", "-b", "feat", &wt.to_string_lossy()],
        );
        sh_git(&wt, &["commit", "-q", "--allow-empty", "-m", "on feat"]);
        assert_eq!(lock_of(&root), None);

        sh_git(&wt, &["checkout", "-q", "--detach"]);
        sh_git(&wt, &["commit", "-q", "--allow-empty", "-m", "on nothing"]);
        assert_eq!(lock_of(&root).as_deref(), Some("commits on no branch"));
        sh_git(&wt, &["checkout", "-q", "feat"]);

        remove_session_in(&root, &session, later(), &idle()).unwrap();
        assert!(!session.exists());
        sh_git(&origin, &["rev-parse", "--verify", "feat"]);
        assert!(!origin.join(".git/worktrees/wt").exists());
        done(&root);
    }

    #[test]
    fn a_repository_whose_worktree_is_elsewhere_is_locked() {
        let (root, session, origin) = fixture("elsewhere");
        let repo = clone(&session, &origin);
        let wt = root.parent().unwrap().join("outside-wt");
        sh_git(
            &repo,
            &["worktree", "add", "-q", "--detach", &wt.to_string_lossy()],
        );
        assert_eq!(
            lock_of(&root).as_deref(),
            Some("a worktree elsewhere needs it")
        );
        done(&root);
    }

    #[test]
    fn read_only_folders_are_removed_and_other_paths_refused() {
        use std::os::unix::fs::PermissionsExt;
        let (root, session, origin) = fixture("readonly");
        assert!(remove_session_in(&root, &origin, later(), &idle()).is_err());
        assert!(remove_session_in(&root, &root.join("s"), later(), &idle()).is_err());
        let ro = session.join("scratchpad/mod");
        fs::create_dir_all(&ro).unwrap();
        fs::write(ro.join("x.go"), "x").unwrap();
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();
        remove_session_in(&root, &session, later(), &idle()).unwrap();
        assert!(!session.exists());
        assert!(origin.join("a.txt").exists());
        done(&root);
    }
}
