use std::{
    env,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

use crate::util::{
    CommandResult, Res, command_timeout, ensure_dir, fail, read_paths_opt, run_command,
    write_atomic,
};

fn git_output(dir: &Path, args: &[&str], what: &str) -> Res<CommandResult> {
    assert!(dir.is_absolute());
    assert!(!what.is_empty());
    let mut command = Command::new("git");
    command.arg("-C").arg(dir).args(args);
    run_command(command, what, command_timeout())
}

pub fn run(dir: &Path, args: &[&str]) -> Res<String> {
    assert!(dir.is_absolute());
    assert!(!args.is_empty());
    let output = git_output(dir, args, &format!("git {}", args.join(" ")))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let detail = if stderr.is_empty() {
        format!("exit {}", output.status.code().unwrap_or(-1))
    } else {
        stderr
    };
    fail(format!("git {}: {detail}", args.join(" ")))
}

pub fn validate_commit(commit: &str) -> Res<()> {
    crate::ensure!(
        matches!(commit.len(), 40 | 64) && commit.bytes().all(|ch| ch.is_ascii_hexdigit()),
        "unexpected commit id: {commit}"
    );
    Ok(())
}

pub fn verify_commit(main_root: &Path, rev: &str) -> Res<String> {
    assert!(main_root.is_absolute());
    crate::ensure!(!rev.is_empty() && !rev.starts_with('-'), "invalid base `{rev}`");
    let output = git_output(
        main_root,
        &["rev-parse", "--verify", "--quiet", &format!("{rev}^{{commit}}")],
        "git rev-parse",
    )?;
    crate::ensure!(output.status.success(), "base `{rev}` is not a commit");
    let commit = String::from_utf8_lossy(&output.stdout).trim().to_string();
    validate_commit(&commit)?;
    Ok(commit)
}

pub fn default_base(main_root: &Path) -> Res<String> {
    assert!(main_root.is_absolute());
    if ref_exists(main_root, "refs/remotes/origin/HEAD") {
        let short = run(main_root, &["rev-parse", "--abbrev-ref", "origin/HEAD"])?;
        let name = short.trim().to_string();
        if !name.is_empty() && name != "origin/HEAD" {
            return Ok(name);
        }
    }
    for branch in ["main", "master"] {
        if ref_exists(main_root, &format!("refs/heads/{branch}")) {
            return Ok(branch.to_string());
        }
    }
    let branch = run(main_root, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .map_err(|_| "cannot determine base branch; pass --base".to_string())?;
    let name = branch.trim().to_string();
    crate::ensure!(!name.is_empty(), "cannot determine base branch; pass --base");
    Ok(name)
}

pub fn ref_exists(repo: &Path, full_ref: &str) -> bool {
    assert!(repo.is_absolute());
    assert!(full_ref.starts_with("refs/"));
    git_output(repo, &["show-ref", "--verify", "--quiet", full_ref], "git show-ref")
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn direct_branch_safe(branch: &str) -> bool {
    assert!(!branch.is_empty());
    let bytes_ok =
        branch.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'));
    let parts_ok = branch.split('/').all(|p| {
        !p.is_empty() && !p.starts_with('.') && !p.ends_with('.') && !p.ends_with(".lock")
    });
    branch.len() <= 255
        && branch != "@"
        && branch != "HEAD"
        && !branch.contains("..")
        && !branch.contains("@{")
        && !branch.contains("//")
        && !branch.ends_with('/')
        && bytes_ok
        && parts_ok
}

fn direct_env_blocks_refs() -> bool {
    [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_CEILING_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_REFLOG_ACTION",
        "GIT_COMMITTER_DATE",
    ]
    .iter()
    .any(|key| env::var_os(key).is_some())
        || ["GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM"]
            .iter()
            .any(|key| env::var_os(key).is_some_and(|value| value != "/dev/null"))
}

struct DirectConfig {
    log: Option<bool>,
    user_name: Option<String>,
    user_email: Option<String>,
}

fn direct_config(common_dir: &Path) -> Option<DirectConfig> {
    assert!(common_dir.is_absolute());
    let path = common_dir.join("config");
    let meta = fs::metadata(&path).ok()?;
    if meta.len() > 1024 * 1024 {
        return None;
    }
    let text = fs::read_to_string(&path).ok()?;
    let mut section = String::new();
    let mut config = DirectConfig { log: None, user_name: None, user_email: None };
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if let Some(inner) = line.strip_prefix('[').and_then(|rest| rest.split(']').next()) {
            section = inner
                .trim()
                .split(|ch: char| ch.is_whitespace() || ch == '"')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if section.starts_with("include") {
                return None;
            }
            continue;
        }
        let Some((key, raw_value)) = line.split_once('=') else { continue };
        let key = key.trim().to_ascii_lowercase();
        let value = raw_value.trim();
        let value = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(value);
        match (section.as_str(), key.as_str()) {
            ("core", "hookspath") => return None,
            ("core", "logallrefupdates") => {
                config.log = match value.to_ascii_lowercase().as_str() {
                    "true" | "yes" | "on" | "1" | "always" => Some(true),
                    "false" | "no" | "off" | "0" => Some(false),
                    _ => return None,
                };
            }
            ("user", "name") => config.user_name = Some(value.to_string()),
            ("user", "email") => config.user_email = Some(value.to_string()),
            _ => {}
        }
    }
    if common_dir.join("hooks").join("reference-transaction").exists() {
        return None;
    }
    Some(config)
}

fn direct_identity(config: &DirectConfig) -> Option<(String, String)> {
    let pick = |key: &str, configured: &Option<String>| match env::var_os(key) {
        Some(value) => value.into_string().ok().filter(|text| !text.is_empty()),
        None => configured.clone(),
    };
    let name = pick("GIT_COMMITTER_NAME", &config.user_name)?;
    let email = pick("GIT_COMMITTER_EMAIL", &config.user_email)?;
    if name.contains(['\n', '\r', '<', '>']) || email.contains(['\n', '\r', '<', '>']) {
        return None;
    }
    Some((name, email))
}

#[repr(C)]
struct DirectTm {
    tm_sec: i32,
    tm_min: i32,
    tm_hour: i32,
    tm_mday: i32,
    tm_mon: i32,
    tm_year: i32,
    tm_wday: i32,
    tm_yday: i32,
    tm_isdst: i32,
    tm_gmtoff: i64,
    tm_zone: *const i8,
}

unsafe extern "C" {
    fn localtime_r(timep: *const i64, result: *mut DirectTm) -> *mut DirectTm;
}

fn direct_reflog_time() -> Option<(i64, String)> {
    let now =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64;
    let mut tm = unsafe { std::mem::zeroed::<DirectTm>() };
    if unsafe { localtime_r(&now, &mut tm) }.is_null() {
        return None;
    }
    let sign = if tm.tm_gmtoff < 0 { '-' } else { '+' };
    let seconds = tm.tm_gmtoff.unsigned_abs();
    Some((now, format!("{sign}{:02}{:02}", seconds / 3600, (seconds % 3600) / 60)))
}

fn direct_ref_lock_path(path: &Path) -> PathBuf {
    assert!(path.is_absolute());
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

fn direct_write_lock(path: &Path, data: &[u8]) -> Option<PathBuf> {
    let lock = direct_ref_lock_path(path);
    let mut file = OpenOptions::new().write(true).create_new(true).open(&lock).ok()?;
    if file.write_all(data).is_err() {
        let _ = fs::remove_file(&lock);
        return None;
    }
    Some(lock)
}

fn direct_object_loose(common_dir: &Path, commit: &str) -> bool {
    assert!(!commit.is_empty());
    commit.len() >= 3 && common_dir.join("objects").join(&commit[..2]).join(&commit[2..]).is_file()
}

fn try_create_branch_direct(main_root: &Path, branch: &str, commit: &str) -> Option<Res<()>> {
    if !direct_branch_safe(branch) || direct_env_blocks_refs() {
        return None;
    }
    let (_, common_dir) = direct_git_dir_pair(main_root)?;
    let config = direct_config(&common_dir)?;
    let log = config.log?;
    let reflog = if log { Some((direct_identity(&config)?, direct_reflog_time()?)) } else { None };
    if !direct_object_loose(&common_dir, commit) {
        return None;
    }
    let refname = format!("refs/heads/{branch}");
    if direct_ref_sha(&common_dir, &refname)?.is_some() {
        return Some(fail(format!("branch `{branch}` already exists")));
    }
    let ref_path = common_dir.join(&refname);
    if let Some(parent) = ref_path.parent() {
        ensure_dir(parent, "create").ok()?;
    }
    let log_entry = match reflog {
        None => None,
        Some(((name, email), (timestamp, tz))) => {
            let log_path = common_dir.join("logs").join(&refname);
            if log_path.exists() {
                return None;
            }
            if let Some(parent) = log_path.parent() {
                ensure_dir(parent, "create").ok()?;
            }
            let zero = "0".repeat(commit.len());
            Some((log_path, format!("{zero} {commit} {name} <{email}> {timestamp} {tz}\n")))
        }
    };
    let ref_lock = direct_write_lock(&ref_path, format!("{commit}\n").as_bytes())?;
    if fs::rename(&ref_lock, &ref_path).is_err() {
        let _ = fs::remove_file(&ref_lock);
        return None;
    }
    if let Some((log_path, line)) = log_entry
        && fs::write(&log_path, line).is_err()
    {
        let _ = fs::remove_file(&ref_path);
        let _ = fs::remove_file(&log_path);
        return None;
    }
    Some(Ok(()))
}

fn try_delete_branch_direct(main_root: &Path, branch: &str, expected_commit: &str) -> Option<()> {
    if !direct_branch_safe(branch) || direct_env_blocks_refs() {
        return None;
    }
    let (_, common_dir) = direct_git_dir_pair(main_root)?;
    direct_config(&common_dir)?;
    let refname = format!("refs/heads/{branch}");
    let ref_path = common_dir.join(&refname);
    let meta = fs::symlink_metadata(&ref_path).ok()?;
    if !meta.is_file()
        || meta.len() > 4096
        || fs::read_to_string(&ref_path).ok()?.trim() != expected_commit
    {
        return None;
    }
    let lock_path = direct_ref_lock_path(&ref_path);
    let lock = OpenOptions::new().write(true).create_new(true).open(&lock_path).ok()?;
    drop(lock);
    if fs::read_to_string(&ref_path).ok().as_deref().map(str::trim) != Some(expected_commit) {
        let _ = fs::remove_file(&lock_path);
        return None;
    }
    if fs::remove_file(&ref_path).is_err() {
        let _ = fs::remove_file(&lock_path);
        return None;
    }
    let _ = fs::remove_file(&lock_path);
    let _ = fs::remove_file(common_dir.join("logs").join(&refname));
    Some(())
}

pub fn create_branch(main_root: &Path, branch: &str, commit: &str) -> Res<()> {
    assert!(main_root.is_absolute());
    assert!(!branch.is_empty());
    validate_commit(commit)?;
    crate::ensure!(!branch.starts_with('-'), "invalid branch name `{branch}`");
    if let Some(result) = try_create_branch_direct(main_root, branch, commit) {
        return result;
    }
    let refname = format!("refs/heads/{branch}");
    let zero = "0".repeat(commit.len());
    let output = git_output(main_root, &["update-ref", &refname, commit, &zero], "git update-ref")?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if stderr.contains("already exists") {
        return fail(format!("branch `{branch}` already exists"));
    }
    if stderr.contains("refusing to update") || stderr.contains("bad name") {
        return fail(format!("invalid branch name `{branch}`"));
    }
    fail(format!("create branch `{branch}`: {stderr}"))
}

pub fn delete_created_branch(main_root: &Path, branch: &str, commit: &str) -> Res<()> {
    assert!(main_root.is_absolute());
    assert!(!branch.is_empty());
    validate_commit(commit)?;
    crate::ensure!(!branch.starts_with('-'), "invalid branch name `{branch}`");
    let Some(current) = branch_head(main_root, branch) else { return Ok(()) };
    if current != commit {
        return Ok(());
    }
    if worktree_branches(main_root)?.iter().any(|checked_out| checked_out == branch) {
        return Ok(());
    }
    if try_delete_branch_direct(main_root, branch, commit).is_some() {
        return Ok(());
    }
    let refname = format!("refs/heads/{branch}");
    let output =
        git_output(main_root, &["update-ref", "-d", &refname, commit], "git update-ref -d")?;
    crate::ensure!(
        output.status.success(),
        "delete orphan branch `{branch}`: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

fn read_small(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() > 4096 {
        return None;
    }
    fs::read_to_string(path).ok()
}

fn direct_git_dir(worktree: &Path) -> Option<PathBuf> {
    assert!(worktree.is_absolute());
    let dotgit = worktree.join(".git");
    let meta = fs::symlink_metadata(&dotgit).ok()?;
    if meta.is_dir() {
        return fs::canonicalize(dotgit).ok();
    }
    if !meta.is_file() || meta.len() > 4096 {
        return None;
    }
    let text = fs::read_to_string(&dotgit).ok()?;
    let raw = Path::new(text.trim().strip_prefix("gitdir: ")?);
    fs::canonicalize(if raw.is_absolute() { raw.to_path_buf() } else { worktree.join(raw) }).ok()
}

fn direct_common_dir(git_dir: &Path) -> Option<PathBuf> {
    assert!(git_dir.is_absolute());
    let common_file = git_dir.join("commondir");
    if !common_file.is_file() {
        return Some(git_dir.to_path_buf());
    }
    let text = read_small(&common_file)?;
    let value = text.trim();
    if value.is_empty() {
        return None;
    }
    let raw = Path::new(value);
    fs::canonicalize(if raw.is_absolute() { raw.to_path_buf() } else { git_dir.join(raw) }).ok()
}

fn direct_ref_sha(common_dir: &Path, full_ref: &str) -> Option<Option<String>> {
    assert!(common_dir.is_absolute());
    assert!(full_ref.starts_with("refs/"));
    if common_dir.join("reftable").is_dir() {
        return None;
    }
    let ref_path = common_dir.join(full_ref);
    match fs::read_to_string(&ref_path) {
        Ok(text) => {
            let value = text.trim();
            if value.is_empty()
                || value.starts_with("ref:")
                || value.len() > 128
                || validate_commit(value).is_err()
            {
                return None;
            }
            Some(Some(value.to_string()))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let packed = common_dir.join("packed-refs");
            let text = match fs::read_to_string(&packed) {
                Ok(text) => text,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(None),
                Err(_) => return None,
            };
            if text.len() > 16 * 1024 * 1024 {
                return None;
            }
            for line in text.lines() {
                if line.starts_with(['#', '^']) {
                    continue;
                }
                let Some((sha, name)) = line.split_once(' ') else { continue };
                if name == full_ref {
                    validate_commit(sha).ok()?;
                    return Some(Some(sha.to_string()));
                }
            }
            Some(None)
        }
        Err(_) => None,
    }
}

fn direct_git_dir_pair(main_root: &Path) -> Option<(PathBuf, PathBuf)> {
    let git_dir = direct_git_dir(main_root)?;
    let common_dir = direct_common_dir(&git_dir)?;
    Some((git_dir, common_dir))
}

pub fn branch_head(main_root: &Path, branch: &str) -> Option<String> {
    assert!(main_root.is_absolute());
    if !branch.is_empty() && !branch.starts_with('-') {
        let safe = Path::new(branch)
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)));
        if safe
            && let Some((_, common_dir)) = direct_git_dir_pair(main_root)
            && let Some(result) = direct_ref_sha(&common_dir, &format!("refs/heads/{branch}"))
        {
            return result;
        }
    }
    let output = git_output(
        main_root,
        &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")],
        "git rev-parse branch",
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let commit = String::from_utf8_lossy(&output.stdout).trim().to_string();
    validate_commit(&commit).ok()?;
    Some(commit)
}

fn direct_worktree_branches(main_root: &Path) -> Option<Vec<String>> {
    if direct_env_blocks_refs() {
        return None;
    }
    let (git_dir, common_dir) = direct_git_dir_pair(main_root)?;
    let mut branches = Vec::new();
    let mut add_head = |dir: &Path| -> Option<()> {
        let text = read_small(&dir.join("HEAD"))?;
        let value = text.trim();
        if let Some(branch) = value.strip_prefix("ref: refs/heads/") {
            if branch.is_empty() || branch.contains(['\n', '\r']) {
                return None;
            }
            branches.push(branch.to_string());
        } else if value.starts_with("ref: ") || validate_commit(value).is_err() {
            return None;
        }
        Some(())
    };
    add_head(&git_dir)?;
    let mut admins = read_paths_opt(&common_dir.join("worktrees")).ok()?;
    if admins.len() > 10_000 {
        return None;
    }
    admins.sort();
    for admin in admins.iter().filter(|admin| admin.is_dir()) {
        add_head(admin)?;
    }
    Some(branches)
}

pub fn worktree_branches(main_root: &Path) -> Res<Vec<String>> {
    assert!(main_root.is_absolute());
    if let Some(branches) = direct_worktree_branches(main_root) {
        return Ok(branches);
    }
    let out = run(main_root, &["worktree", "list", "--porcelain"])?;
    Ok(out
        .lines()
        .filter_map(|line| line.strip_prefix("branch refs/heads/").map(str::to_string))
        .collect())
}

pub fn current_branch(wt: &Path) -> Res<String> {
    assert!(wt.is_absolute());
    let branch = run(wt, &["symbolic-ref", "--quiet", "--short", "HEAD"])?.trim().to_string();
    crate::ensure!(!branch.is_empty(), "HEAD is detached");
    Ok(branch)
}

pub fn update_branch_ref(
    main_root: &Path,
    branch: &str,
    new_commit: &str,
    old_commit: &str,
) -> Res<()> {
    assert!(main_root.is_absolute());
    assert!(!branch.is_empty());
    validate_commit(new_commit)?;
    validate_commit(old_commit)?;
    let refname = format!("refs/heads/{branch}");
    let output =
        git_output(main_root, &["update-ref", &refname, new_commit, old_commit], "git update-ref")?;
    crate::ensure!(
        output.status.success(),
        "move branch `{branch}`: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

pub fn delete_branch(main_root: &Path, branch: &str) -> Res<()> {
    assert!(main_root.is_absolute());
    assert!(!branch.is_empty());
    if direct_branch_safe(branch)
        && let Ok(head) = head_commit(main_root)
        && let Some(tip) = branch_head(main_root, branch)
        && tip == head
        && let Ok(branches) = worktree_branches(main_root)
        && !branches.iter().any(|checked_out| checked_out == branch)
        && try_delete_branch_direct(main_root, branch, &tip).is_some()
    {
        return Ok(());
    }
    run(main_root, &["branch", "-d", branch]).map(|_| ())
}

pub fn worktree_add_detached(main_root: &Path, wt: &Path, rev: &str) -> Res<()> {
    assert!(main_root.is_absolute());
    assert!(wt.is_absolute());
    crate::ensure!(!rev.is_empty() && !rev.starts_with('-'), "invalid base `{rev}`");
    let path = wt.to_string_lossy().into_owned();
    run(main_root, &["worktree", "add", "--quiet", "--detach", &path, rev]).map(|_| ())
}

pub fn refresh_index(wt: &Path) -> Res<()> {
    assert!(wt.is_absolute());
    git_output(wt, &["update-index", "-q", "--refresh"], "git update-index")?;
    Ok(())
}

pub fn head_commit(dir: &Path) -> Res<String> {
    assert!(dir.is_absolute());
    if let Some(git_dir) = direct_git_dir(dir)
        && let Some(text) = read_small(&git_dir.join("HEAD"))
    {
        let value = text.trim();
        if validate_commit(value).is_ok() {
            return Ok(value.to_string());
        }
        if let Some(refname) = value.strip_prefix("ref: ") {
            let refname = refname.trim();
            if refname.starts_with("refs/")
                && let Some(common_dir) = direct_common_dir(&git_dir)
                && let Some(Some(commit)) = direct_ref_sha(&common_dir, refname)
            {
                return Ok(commit);
            }
        }
    }
    let commit = run(dir, &["rev-parse", "HEAD"])?.trim().to_string();
    validate_commit(&commit)?;
    Ok(commit)
}

pub fn reset_hard(wt: &Path, commit: &str) -> Res<()> {
    assert!(wt.is_absolute());
    validate_commit(commit)?;
    run(wt, &["reset", "--hard", commit]).map(|_| ())
}

pub fn diff_quiet(dir: &Path, old: &str, new: &str, paths: &[String]) -> Res<bool> {
    assert!(dir.is_absolute());
    assert!(!paths.is_empty());
    validate_commit(old)?;
    validate_commit(new)?;
    let mut args = vec!["diff", "--quiet", old, new, "--"];
    args.extend(paths.iter().map(String::as_str));
    let output = git_output(dir, &args, "git diff --quiet")?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => fail(format!("git diff --quiet: {}", String::from_utf8_lossy(&output.stderr).trim())),
    }
}

pub fn status_porcelain(wt: &Path) -> Res<String> {
    assert!(wt.is_absolute());
    let output = git_output(wt, &["status", "--porcelain"], "git status")?;
    crate::ensure!(
        output.status.success(),
        "git status in {}: {}",
        wt.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub fn admin_gitdir(admin_dir: &Path) -> Option<PathBuf> {
    assert!(admin_dir.is_absolute());
    let path = PathBuf::from(fs::read_to_string(admin_dir.join("gitdir")).ok()?.trim());
    path.is_absolute().then_some(path)
}

pub fn admin_matches(admin_dir: &Path, wt: &Path) -> bool {
    assert!(admin_dir.is_absolute());
    assert!(wt.is_absolute());
    admin_gitdir(admin_dir).is_some_and(|gitdir| gitdir == wt.join(".git"))
}

pub fn drop_admin(common_dir: &Path, admin_name: &str, wt: &Path) -> Res<bool> {
    assert!(common_dir.is_absolute());
    let admin_dir = common_dir.join("worktrees").join(admin_name);
    if !admin_dir.exists() {
        return Ok(false);
    }
    crate::ensure!(
        admin_matches(&admin_dir, wt),
        "worktree registration {} does not match {}",
        admin_dir.display(),
        wt.display()
    );
    fs::remove_dir_all(&admin_dir).map_err(|e| format!("remove {}: {e}", admin_dir.display()))?;
    Ok(true)
}

fn drop_matching_admins(common_dir: &Path, matches: impl Fn(&Path) -> bool) -> Res<()> {
    assert!(common_dir.is_absolute());
    let dir = common_dir.join("worktrees");
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return fail(format!("read {}: {e}", dir.display())),
    };
    for entry in entries.flatten() {
        let admin = entry.path();
        if admin.is_dir() && matches(&admin) {
            fs::remove_dir_all(&admin).map_err(|e| format!("remove {}: {e}", admin.display()))?;
        }
    }
    Ok(())
}

pub fn drop_registration_for(common_dir: &Path, wt: &Path) -> Res<()> {
    assert!(common_dir.is_absolute());
    assert!(wt.is_absolute());
    drop_matching_admins(common_dir, |admin| admin_matches(admin, wt))
}

pub fn drop_registrations_under(common_dir: &Path, roots: &[&Path]) -> Res<()> {
    assert!(common_dir.is_absolute());
    assert!(!roots.is_empty());
    for root in roots {
        assert!(root.is_absolute());
    }
    drop_matching_admins(common_dir, |admin| {
        admin_gitdir(admin)
            .is_some_and(|gitfile| roots.iter().any(|root| gitfile.starts_with(root)))
    })
}

pub fn golden_admin_from_gitfile(wt: &Path) -> Res<PathBuf> {
    assert!(wt.is_absolute());
    let path = wt.join(".git");
    let text = fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let pointer = text
        .trim()
        .strip_prefix("gitdir: ")
        .ok_or_else(|| format!("bad .git file in {}", wt.display()))?;
    let admin = PathBuf::from(pointer);
    crate::ensure!(admin.is_absolute(), "relative gitdir in {}", path.display());
    Ok(admin)
}

pub fn register_worktree(
    common_dir: &Path,
    admin_name: &str,
    wt: &Path,
    head: &str,
    index_source: &Path,
    lock_reason: &str,
) -> Res<()> {
    assert!(common_dir.is_absolute());
    assert!(wt.is_absolute());
    assert!(index_source.is_absolute());
    assert!(head.ends_with('\n'));
    let worktrees = common_dir.join("worktrees");
    ensure_dir(&worktrees, "create")?;
    let admin_dir = worktrees.join(admin_name);
    fs::create_dir(&admin_dir)
        .map_err(|e| format!("create worktree registration {}: {e}", admin_dir.display()))?;
    let result = write_registration_files(&admin_dir, wt, head, index_source, lock_reason);
    if result.is_err() {
        let _ = fs::remove_dir_all(&admin_dir);
    }
    result
}

fn write_registration_files(
    admin_dir: &Path,
    wt: &Path,
    head: &str,
    index_source: &Path,
    lock_reason: &str,
) -> Res<()> {
    assert!(admin_dir.is_absolute());
    assert!(wt.is_absolute());
    assert!(!lock_reason.is_empty());
    write_atomic(&admin_dir.join("gitdir"), format!("{}\n", wt.join(".git").display()).as_bytes())?;
    write_atomic(&admin_dir.join("commondir"), b"../..\n")?;
    write_atomic(&admin_dir.join("HEAD"), head.as_bytes())?;
    fs::copy(index_source, admin_dir.join("index"))
        .map_err(|e| format!("copy index {}: {e}", index_source.display()))?;
    write_atomic(&admin_dir.join("locked"), format!("{lock_reason}\n").as_bytes())?;
    write_atomic(&wt.join(".git"), format!("gitdir: {}\n", admin_dir.display()).as_bytes())?;
    Ok(())
}
