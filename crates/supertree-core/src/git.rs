use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::util::{CommandResult, Res, command_timeout, fail, run_command, write_atomic};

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
    if commit.len() != 40 && commit.len() != 64 {
        return fail(format!("unexpected commit id: {commit}"));
    }
    if !commit.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return fail(format!("unexpected commit id: {commit}"));
    }
    Ok(())
}

pub fn verify_commit(main_root: &Path, rev: &str) -> Res<String> {
    assert!(main_root.is_absolute());
    if rev.is_empty() || rev.starts_with('-') {
        return fail(format!("invalid base `{rev}`"));
    }
    let output = git_output(
        main_root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ],
        "git rev-parse",
    )?;
    if !output.status.success() {
        return fail(format!("base `{rev}` is not a commit"));
    }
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
    if name.is_empty() {
        return fail("cannot determine base branch; pass --base");
    }
    Ok(name)
}

pub fn ref_exists(repo: &Path, full_ref: &str) -> bool {
    assert!(repo.is_absolute());
    assert!(full_ref.starts_with("refs/"));
    git_output(
        repo,
        &["show-ref", "--verify", "--quiet", full_ref],
        "git show-ref",
    )
    .map(|output| output.status.success())
    .unwrap_or(false)
}

pub fn create_branch(main_root: &Path, branch: &str, commit: &str) -> Res<()> {
    assert!(main_root.is_absolute());
    assert!(!branch.is_empty());
    validate_commit(commit)?;
    if branch.starts_with('-') {
        return fail(format!("invalid branch name `{branch}`"));
    }
    let refname = format!("refs/heads/{branch}");
    let zero = "0".repeat(commit.len());
    let output = git_output(
        main_root,
        &["update-ref", &refname, commit, &zero],
        "git update-ref",
    )?;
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
    if branch.starts_with('-') {
        return fail(format!("invalid branch name `{branch}`"));
    }
    let Some(current) = branch_head(main_root, branch) else {
        return Ok(());
    };
    if current != commit {
        return Ok(());
    }
    let branches = worktree_branches(main_root)?;
    if branches.iter().any(|checked_out| checked_out == branch) {
        return Ok(());
    }
    let refname = format!("refs/heads/{branch}");
    let output = git_output(
        main_root,
        &["update-ref", "-d", &refname, commit],
        "git update-ref -d",
    )?;
    if output.status.success() {
        return Ok(());
    }
    fail(format!(
        "delete orphan branch `{branch}`: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    ))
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
    let pointer = text.trim().strip_prefix("gitdir: ")?;
    let raw = Path::new(pointer);
    let path = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        worktree.join(raw)
    };
    fs::canonicalize(path).ok()
}

fn direct_common_dir(git_dir: &Path) -> Option<PathBuf> {
    assert!(git_dir.is_absolute());
    let common_file = git_dir.join("commondir");
    if common_file.is_file() {
        let meta = fs::metadata(&common_file).ok()?;
        if meta.len() > 4096 {
            return None;
        }
        let text = fs::read_to_string(&common_file).ok()?;
        let value = text.trim();
        if value.is_empty() {
            return None;
        }
        let raw = Path::new(value);
        let path = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            git_dir.join(raw)
        };
        return fs::canonicalize(path).ok();
    }
    Some(git_dir.to_path_buf())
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
            if value.is_empty() || value.starts_with("ref:") || value.len() > 128 {
                return None;
            }
            validate_commit(value).ok()?;
            Some(Some(value.to_string()))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let packed = common_dir.join("packed-refs");
            let text = match fs::read_to_string(&packed) {
                Ok(text) => text,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Some(None);
                }
                Err(_) => return None,
            };
            if text.len() > 16 * 1024 * 1024 {
                return None;
            }
            for line in text.lines() {
                if line.starts_with('#') || line.starts_with('^') {
                    continue;
                }
                let Some((sha, name)) = line.split_once(' ') else {
                    continue;
                };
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
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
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

pub fn worktree_branches(main_root: &Path) -> Res<Vec<String>> {
    assert!(main_root.is_absolute());
    let out = run(main_root, &["worktree", "list", "--porcelain"])?;
    let mut branches = Vec::new();
    for line in out.lines() {
        if let Some(full) = line.strip_prefix("branch refs/heads/") {
            branches.push(full.to_string());
        }
    }
    Ok(branches)
}

pub fn current_branch(wt: &Path) -> Res<String> {
    assert!(wt.is_absolute());
    let out = run(wt, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    let branch = out.trim().to_string();
    if branch.is_empty() {
        return fail("HEAD is detached");
    }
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
    let output = git_output(
        main_root,
        &["update-ref", &refname, new_commit, old_commit],
        "git update-ref",
    )?;
    if output.status.success() {
        return Ok(());
    }
    fail(format!(
        "move branch `{branch}`: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

pub fn delete_branch(main_root: &Path, branch: &str) -> Res<()> {
    assert!(main_root.is_absolute());
    assert!(!branch.is_empty());
    run(main_root, &["branch", "-d", branch]).map(|_| ())
}

pub fn worktree_add_detached(main_root: &Path, wt: &Path, rev: &str) -> Res<()> {
    assert!(main_root.is_absolute());
    assert!(wt.is_absolute());
    if rev.is_empty() || rev.starts_with('-') {
        return fail(format!("invalid base `{rev}`"));
    }
    let path = wt.to_string_lossy().into_owned();
    run(
        main_root,
        &["worktree", "add", "--quiet", "--detach", &path, rev],
    )
    .map(|_| ())
}

pub fn refresh_index(wt: &Path) -> Res<()> {
    assert!(wt.is_absolute());
    git_output(wt, &["update-index", "-q", "--refresh"], "git update-index")?;
    Ok(())
}

pub fn head_commit(dir: &Path) -> Res<String> {
    assert!(dir.is_absolute());
    if let Some(git_dir) = direct_git_dir(dir) {
        let head_path = git_dir.join("HEAD");
        if let Ok(meta) = fs::metadata(&head_path)
            && meta.len() <= 4096
            && let Ok(text) = fs::read_to_string(&head_path)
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
    }
    let out = run(dir, &["rev-parse", "HEAD"])?;
    let commit = out.trim().to_string();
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
    let mut args: Vec<&str> = vec!["diff", "--quiet", old, new, "--"];
    for path in paths {
        args.push(path.as_str());
    }
    let output = git_output(dir, &args, "git diff --quiet")?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => fail(format!(
            "git diff --quiet: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}

pub fn status_porcelain(wt: &Path) -> Res<String> {
    assert!(wt.is_absolute());
    let output = git_output(wt, &["status", "--porcelain"], "git status")?;
    if !output.status.success() {
        return fail(format!(
            "git status in {}: {}",
            wt.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub fn admin_gitdir(admin_dir: &Path) -> Option<PathBuf> {
    assert!(admin_dir.is_absolute());
    let text = fs::read_to_string(admin_dir.join("gitdir")).ok()?;
    let path = PathBuf::from(text.trim());
    if path.is_absolute() { Some(path) } else { None }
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
    if !admin_matches(&admin_dir, wt) {
        return fail(format!(
            "worktree registration {} does not match {}",
            admin_dir.display(),
            wt.display()
        ));
    }
    fs::remove_dir_all(&admin_dir).map_err(|e| format!("remove {}: {e}", admin_dir.display()))?;
    Ok(true)
}

pub fn drop_registration_for(common_dir: &Path, wt: &Path) -> Res<()> {
    assert!(common_dir.is_absolute());
    assert!(wt.is_absolute());
    let dir = common_dir.join("worktrees");
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return fail(format!("read {}: {e}", dir.display())),
    };
    for entry in entries.flatten() {
        let admin = entry.path();
        if admin.is_dir() && admin_matches(&admin, wt) {
            fs::remove_dir_all(&admin).map_err(|e| format!("remove {}: {e}", admin.display()))?;
        }
    }
    Ok(())
}

pub fn drop_registrations_under(common_dir: &Path, roots: &[&Path]) -> Res<()> {
    assert!(common_dir.is_absolute());
    assert!(!roots.is_empty());
    for root in roots {
        assert!(root.is_absolute());
    }
    let dir = common_dir.join("worktrees");
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return fail(format!("read {}: {e}", dir.display())),
    };
    for entry in entries.flatten() {
        let admin = entry.path();
        if !admin.is_dir() {
            continue;
        }
        let Some(gitfile) = admin_gitdir(&admin) else {
            continue;
        };
        if roots.iter().any(|root| gitfile.starts_with(root)) {
            fs::remove_dir_all(&admin).map_err(|e| format!("remove {}: {e}", admin.display()))?;
        }
    }
    Ok(())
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
    if !admin.is_absolute() {
        return fail(format!("relative gitdir in {}", path.display()));
    }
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
    fs::create_dir_all(&worktrees).map_err(|e| format!("create {}: {e}", worktrees.display()))?;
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
    write_atomic(
        &admin_dir.join("gitdir"),
        format!("{}\n", wt.join(".git").display()).as_bytes(),
    )?;
    write_atomic(&admin_dir.join("commondir"), b"../..\n")?;
    write_atomic(&admin_dir.join("HEAD"), head.as_bytes())?;
    fs::copy(index_source, admin_dir.join("index"))
        .map_err(|e| format!("copy index {}: {e}", index_source.display()))?;
    write_atomic(
        &admin_dir.join("locked"),
        format!("{lock_reason}\n").as_bytes(),
    )?;
    write_atomic(
        &wt.join(".git"),
        format!("gitdir: {}\n", admin_dir.display()).as_bytes(),
    )?;
    Ok(())
}
