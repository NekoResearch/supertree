use std::fs;
use std::path::{Path, PathBuf};

use crate::git;
use crate::image;
use crate::lock::FileLock;
use crate::model::{CloneMeta, TrashEntry};
use crate::repo::Repo;
use crate::util::{Res, fail, now_id};

pub fn remove(repo: &Repo, name: &str, force: bool, delete_branch: bool) -> Res<()> {
    repo.ensure_state()?;
    let state_clone = repo.clone_dir(name);
    let meta = CloneMeta::load(&state_clone.join("meta"))
        .map_err(|_| format!("no clone named `{name}`"))?;
    let wt = PathBuf::from(&meta.path);
    let mount = PathBuf::from(&meta.mount);
    check_removable(&wt, &mount, name, force)?;
    let admin_name = repo.admin_name(name);
    let admin_dir = repo.admin_dir(&admin_name);
    if admin_dir.exists() && !git::admin_matches(&admin_dir, &wt) {
        return fail(format!(
            "worktree registration {} does not match clone `{name}`",
            admin_dir.display()
        ));
    }
    let trash_entry = move_out_of_the_way(repo, name, force, &state_clone, &mount, &admin_dir)?;
    spawn_reap(repo, &trash_entry);
    if delete_branch && let Err(error) = git::delete_branch(&repo.main_root, &meta.branch) {
        eprintln!("supertree: kept branch `{}`: {error}", meta.branch);
    }
    Ok(())
}

fn check_removable(wt: &Path, mount: &Path, name: &str, force: bool) -> Res<()> {
    if force {
        return Ok(());
    }
    if !image::is_mounted(mount) {
        return fail(format!(
            "clone `{name}` is not mounted; run `supertree mount {name}` first or pass --force"
        ));
    }
    let status = git::status_porcelain(wt)?;
    if !status.trim().is_empty() {
        return fail(format!(
            "clone `{name}` has uncommitted changes; commit them or pass --force"
        ));
    }
    Ok(())
}

fn move_out_of_the_way(
    repo: &Repo,
    name: &str,
    force: bool,
    state_clone: &Path,
    mount: &Path,
    admin_dir: &Path,
) -> Res<PathBuf> {
    let id = now_id();
    let trash_root = repo.trash_dir();
    let trash_entry = trash_root.join(&id);
    let hidden_mount = repo.clone_root.join(format!(".supertree-trash-{id}"));
    let _lock = repo.lock()?;
    fs::create_dir_all(&trash_root).map_err(|e| format!("create {}: {e}", trash_root.display()))?;
    fs::create_dir(&trash_entry).map_err(|e| format!("create {}: {e}", trash_entry.display()))?;
    let moved = move_entries(
        repo,
        name,
        force,
        state_clone,
        mount,
        admin_dir,
        &hidden_mount,
        &trash_entry,
    );
    if moved.is_err() {
        let _ = fs::remove_dir_all(&trash_entry);
    }
    moved?;
    Ok(trash_entry)
}

#[allow(clippy::too_many_arguments)]
fn move_entries(
    _repo: &Repo,
    name: &str,
    force: bool,
    state_clone: &Path,
    mount: &Path,
    admin_dir: &Path,
    hidden_mount: &Path,
    trash_entry: &Path,
) -> Res<()> {
    let moved_mount = if mount.exists() {
        fs::rename(mount, hidden_mount)
            .map_err(|e| format!("hide mount {}: {e}", mount.display()))?;
        true
    } else {
        false
    };
    let clone_target = trash_entry.join("clone");
    if let Err(e) = fs::rename(state_clone, &clone_target) {
        if moved_mount {
            let _ = fs::rename(hidden_mount, mount);
        }
        return fail(format!("move clone state to trash: {e}"));
    }
    let entry = TrashEntry {
        mount: hidden_mount.to_string_lossy().into_owned(),
        name: name.to_string(),
        force,
    };
    if let Err(e) = entry.save(&trash_entry.join("entry")) {
        let _ = fs::rename(&clone_target, state_clone);
        if moved_mount {
            let _ = fs::rename(hidden_mount, mount);
        }
        return Err(e);
    }
    if admin_dir.exists()
        && let Err(e) = fs::remove_dir_all(admin_dir)
    {
        eprintln!(
            "supertree: warning: could not remove registration {}: {e}",
            admin_dir.display()
        );
    }
    Ok(())
}

fn spawn_reap(repo: &Repo, trash_entry: &Path) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let logs = repo.logs_dir();
    let _ = fs::create_dir_all(&logs);
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(logs.join("reap.log"));
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let mut command = Command::new(exe);
    command
        .arg("__reap")
        .arg(trash_entry)
        .current_dir("/")
        .stdin(Stdio::null())
        .process_group(0);
    match log {
        Ok(file) => {
            let stderr = file.try_clone().ok();
            command.stdout(Stdio::from(file));
            command.stderr(stderr.map_or(Stdio::null(), Stdio::from));
        }
        Err(_) => {
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    let _ = command.spawn();
}

pub fn reap_entry(entry: &Path) -> Res<()> {
    assert!(entry.is_absolute());
    if !entry.is_dir() {
        return Ok(());
    }
    let Some(_lock) = FileLock::try_acquire(&entry.join("reap.lock"))? else {
        return Ok(());
    };
    let data = TrashEntry::load(&entry.join("entry"))?;
    let hidden = PathBuf::from(&data.mount);
    if image::is_mounted(&hidden) {
        image::detach(&hidden, data.force)?;
    }
    if hidden.exists() {
        fs::remove_dir_all(&hidden)
            .map_err(|e| format!("remove hidden mount {}: {e}", hidden.display()))?;
    }
    fs::remove_dir_all(entry).map_err(|e| format!("remove trash {}: {e}", entry.display()))
}

pub fn gc(repo: &Repo) -> Res<u32> {
    repo.ensure_state()?;
    let root = repo.trash_dir();
    let mut cleaned = 0;
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return fail(format!("read {}: {e}", root.display())),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        match reap_entry(&path) {
            Ok(()) => cleaned += 1,
            Err(error) => eprintln!("supertree: cannot reap {}: {error}", path.display()),
        }
    }
    Ok(cleaned)
}
