use std::fs;
use std::path::{Path, PathBuf};

use crate::backend::Backend;
use crate::git;
use crate::lock::FileLock;
use crate::model::{CloneMeta, TrashEntry};
use crate::repo::{Repo, validate_name};
use crate::task::Tasks;
use crate::util::{Res, fail, now_id, now_unix};

#[derive(Clone)]
pub struct TrashItem {
    pub id: String,
    pub entry: TrashEntry,
}

pub fn remove(
    repo: &Repo,
    backend: &dyn Backend,
    tasks: &dyn Tasks,
    name: &str,
    force: bool,
    delete_branch: bool,
) -> Res<()> {
    repo.ensure_state()?;
    let state_clone = repo.clone_dir(name);
    let meta = CloneMeta::load(&state_clone.join("meta"))
        .map_err(|_| format!("no clone named `{name}`"))?;
    let wt = PathBuf::from(&meta.path);
    let mount = PathBuf::from(&meta.mount);
    let checkpoint_count = crate::checkpoints::list(repo, name)?.len();
    if checkpoint_count > 0 && !force {
        return fail(format!(
            "clone `{name}` has {checkpoint_count} checkpoint(s); drop them with `supertree checkpoint-drop {name} <id>` or pass --force"
        ));
    }
    if checkpoint_count > 0 {
        crate::checkpoints::delete_all(repo, backend, name)?;
    }
    check_removable(repo, backend, &wt, &mount, name, force)?;
    let admin_name = repo.admin_name(name);
    let admin_dir = repo.admin_dir(&admin_name);
    if admin_dir.exists() && !git::admin_matches(&admin_dir, &wt) {
        return fail(format!(
            "worktree registration {} does not match clone `{name}`",
            admin_dir.display()
        ));
    }
    let head = removal_head(repo, &wt, &meta);
    let trash_entry = move_out_of_the_way(
        repo,
        backend,
        name,
        force,
        head,
        &meta,
        &state_clone,
        &mount,
        &admin_dir,
    )?;
    tasks.reap(repo, &trash_entry);
    if delete_branch && let Err(error) = git::delete_branch(&repo.main_root, &meta.branch) {
        eprintln!("supertree: kept branch `{}`: {error}", meta.branch);
    }
    Ok(())
}

fn removal_head(repo: &Repo, wt: &Path, meta: &CloneMeta) -> String {
    if let Ok(head) = git::head_commit(wt) {
        return head;
    }
    if let Some(head) = git::branch_head(&repo.main_root, &meta.branch) {
        return head;
    }
    assert!(!meta.commit.is_empty());
    meta.commit.clone()
}

fn check_removable(
    repo: &Repo,
    backend: &dyn Backend,
    wt: &Path,
    mount: &Path,
    name: &str,
    force: bool,
) -> Res<()> {
    if force {
        return Ok(());
    }
    if !backend.clone_attached(repo, name, mount) {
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

#[allow(clippy::too_many_arguments)]
fn move_out_of_the_way(
    repo: &Repo,
    backend: &dyn Backend,
    name: &str,
    force: bool,
    head: String,
    meta: &CloneMeta,
    state_clone: &Path,
    mount: &Path,
    admin_dir: &Path,
) -> Res<PathBuf> {
    let id = now_id();
    let trash_root = repo.trash_dir();
    let trash_entry = trash_root.join(&id);
    let hidden_mount = repo.clone_root.join(format!(".supertree-trash-{id}"));
    let _lock = repo.lock()?;
    backend.ensure_volume(repo)?;
    fs::create_dir_all(&trash_root).map_err(|e| format!("create {}: {e}", trash_root.display()))?;
    fs::create_dir(&trash_entry).map_err(|e| format!("create {}: {e}", trash_entry.display()))?;
    let data = TrashEntry {
        mount: mount.to_string_lossy().into_owned(),
        hidden: hidden_mount.to_string_lossy().into_owned(),
        name: name.to_string(),
        branch: meta.branch.clone(),
        head,
        admin: repo.admin_name(name),
        force,
        created_at: now_unix(),
    };
    let moved = move_entries(
        repo,
        backend,
        name,
        &data,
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
    repo: &Repo,
    backend: &dyn Backend,
    _name: &str,
    data: &TrashEntry,
    state_clone: &Path,
    mount: &Path,
    admin_dir: &Path,
    hidden_mount: &Path,
    trash_entry: &Path,
) -> Res<()> {
    let moved_mount = if mount.exists() {
        backend.clone_relocate(repo, mount, hidden_mount)?;
        true
    } else {
        false
    };
    let clone_target = trash_entry.join("clone");
    if let Err(e) = fs::rename(state_clone, &clone_target) {
        if moved_mount {
            let _ = backend.clone_relocate(repo, hidden_mount, mount);
        }
        return fail(format!("move clone state to trash: {e}"));
    }
    let admin_target = trash_entry.join("admin");
    let moved_admin = if admin_dir.exists() {
        if let Err(e) = fs::rename(admin_dir, &admin_target) {
            let _ = fs::rename(&clone_target, state_clone);
            if moved_mount {
                let _ = backend.clone_relocate(repo, hidden_mount, mount);
            }
            return fail(format!("move registration to trash: {e}"));
        }
        true
    } else {
        false
    };
    if let Err(e) = data.save(&trash_entry.join("entry")) {
        if moved_admin {
            let _ = fs::rename(&admin_target, admin_dir);
        }
        let _ = fs::rename(&clone_target, state_clone);
        if moved_mount {
            let _ = backend.clone_relocate(repo, hidden_mount, mount);
        }
        return Err(e);
    }
    Ok(())
}

pub fn list(repo: &Repo) -> Res<Vec<TrashItem>> {
    let root = repo.trash_dir();
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return fail(format!("read {}: {e}", root.display())),
    };
    let mut items = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() || !path.join("entry").is_file() {
            continue;
        }
        let data = TrashEntry::load(&path.join("entry"))?;
        items.push(TrashItem {
            id: entry.file_name().to_string_lossy().into_owned(),
            entry: data,
        });
    }
    items.sort_by(|a, b| {
        b.entry
            .created_at
            .cmp(&a.entry.created_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    Ok(items)
}

pub fn reap_background(repo: &Repo, backend: &dyn Backend, entry: &Path) -> Res<()> {
    if !repo.config_path().is_file() || !backend.volume_available(repo) {
        return Ok(());
    }
    let refresh_lock = repo.state_dir.join("refresh.lock");
    let Some(_guard) = FileLock::try_acquire_existing_wait(&refresh_lock, 1000)? else {
        return Ok(());
    };
    settle_entry(repo, backend, entry)
}

pub fn settle_entry(repo: &Repo, backend: &dyn Backend, entry: &Path) -> Res<()> {
    assert!(entry.is_absolute());
    if !entry.is_dir() {
        return Ok(());
    }
    let Some(_lock) = FileLock::try_acquire(&entry.join("reap.lock"))? else {
        return Ok(());
    };
    let data = TrashEntry::load(&entry.join("entry"))?;
    backend.trash_settle(repo, Path::new(&data.hidden), data.force)
}

pub fn maintain(repo: &Repo, backend: &dyn Backend, keep_days: u32) -> Res<(u32, u32)> {
    repo.ensure_state()?;
    backend.ensure_volume(repo)?;
    let root = repo.trash_dir();
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(e) => return fail(format!("read {}: {e}", root.display())),
    };
    let keep_secs = u64::from(keep_days).saturating_mul(86_400);
    let now = now_unix();
    let mut checked = 0;
    let mut purged = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        checked += 1;
        if let Err(error) = settle_entry(repo, backend, &path) {
            eprintln!("supertree: cannot settle {}: {error}", path.display());
        }
        let expired = match TrashEntry::load(&path.join("entry")) {
            Ok(data) => {
                keep_days > 0
                    && data.created_at > 0
                    && now.saturating_sub(data.created_at) >= keep_secs
            }
            Err(_) => false,
        };
        if expired {
            match purge_entry(repo, backend, &path) {
                Ok(()) => purged += 1,
                Err(error) => eprintln!(
                    "supertree: cannot purge expired trash {}: {error}",
                    path.display()
                ),
            }
        }
    }
    Ok((checked, purged))
}

fn purge_entry(repo: &Repo, backend: &dyn Backend, entry: &Path) -> Res<()> {
    assert!(entry.is_absolute());
    if !entry.is_dir() {
        return Ok(());
    }
    let _lock = FileLock::acquire(&entry.join("reap.lock"))?;
    let data = TrashEntry::load(&entry.join("entry"))?;
    backend.trash_delete(repo, Path::new(&data.hidden), true)?;
    fs::remove_dir_all(entry).map_err(|e| format!("remove trash {}: {e}", entry.display()))
}

pub fn empty(repo: &Repo, backend: &dyn Backend) -> Res<u32> {
    repo.ensure_state()?;
    backend.ensure_volume(repo)?;
    let _repo_lock = repo.lock()?;
    let items = list(repo)?;
    let mut purged = 0;
    let mut errors = Vec::new();
    for item in items {
        let path = repo.trash_dir().join(&item.id);
        match purge_entry(repo, backend, &path) {
            Ok(()) => purged += 1,
            Err(error) => errors.push(format!("{}: {error}", item.entry.name)),
        }
    }
    if !errors.is_empty() {
        return fail(format!(
            "could not empty all trash entries: {}",
            errors.join("; ")
        ));
    }
    Ok(purged)
}

pub fn restore(repo: &Repo, backend: &dyn Backend, target: &str) -> Res<PathBuf> {
    repo.ensure_state()?;
    if target.is_empty() {
        return fail("restore needs a clone name or trash id");
    }
    let all = list(repo)?;
    let by_id: Vec<TrashItem> = all
        .iter()
        .filter(|item| item.id == target)
        .cloned()
        .collect();
    let selected = if by_id.len() == 1 {
        by_id[0].clone()
    } else {
        let by_name: Vec<TrashItem> = all
            .iter()
            .filter(|item| item.entry.name == target)
            .cloned()
            .collect();
        match by_name.len() {
            0 => return fail(format!("no trashed clone named `{target}`")),
            1 => by_name[0].clone(),
            _ => {
                return fail(format!(
                    "multiple trashed clones named `{target}`; pass an id from `supertree trash`"
                ));
            }
        }
    };
    let entry_dir = repo.trash_dir().join(&selected.id);
    let _repo_lock = repo.lock()?;
    let _settle_lock = FileLock::acquire(&entry_dir.join("reap.lock"))?;
    if !entry_dir.is_dir() {
        return fail(format!("trash entry `{}` disappeared", selected.id));
    }
    let data = TrashEntry::load(&entry_dir.join("entry"))?;
    let name = data.name.clone();
    validate_name(&name)?;
    let mount = repo.clone_mount(&name);
    let hidden = PathBuf::from(&data.hidden);
    let state_clone = repo.clone_dir(&name);
    let wt = repo.clone_worktree(&name);
    let admin_dir = repo.admin_dir(&data.admin);
    backend.ensure_volume(repo)?;
    if state_clone.exists() {
        return fail(format!("clone `{name}` already exists"));
    }
    if mount.exists() {
        return fail(format!("{} already exists", mount.display()));
    }
    if admin_dir.exists() {
        return fail(format!(
            "worktree registration {} already exists",
            admin_dir.display()
        ));
    }
    let admin_source = entry_dir.join("admin");
    let clone_source = entry_dir.join("clone");
    if !admin_source.is_dir() || !clone_source.is_dir() {
        return fail(format!("trash entry `{}` is incomplete", selected.id));
    }
    let mut created_branch = false;
    match git::branch_head(&repo.main_root, &data.branch) {
        Some(existing) => {
            if !data.head.is_empty() && existing != data.head {
                return fail(format!(
                    "branch `{}` moved since removal; cannot restore",
                    data.branch
                ));
            }
        }
        None => {
            if data.head.is_empty() {
                return fail(format!(
                    "branch `{}` is gone and its head is unknown; cannot restore",
                    data.branch
                ));
            }
            git::create_branch(&repo.main_root, &data.branch, &data.head)?;
            created_branch = true;
        }
    }
    if let Err(e) = fs::rename(&admin_source, &admin_dir) {
        if created_branch {
            let _ = git::delete_created_branch(&repo.main_root, &data.branch, &data.head);
        }
        return fail(format!("restore registration: {e}"));
    }
    if let Err(e) = fs::rename(&clone_source, &state_clone) {
        let _ = fs::rename(&admin_dir, &admin_source);
        if created_branch {
            let _ = git::delete_created_branch(&repo.main_root, &data.branch, &data.head);
        }
        return fail(format!("restore clone state: {e}"));
    }
    if let Err(error) = backend.trash_restore(repo, &name, &mount, &hidden, data.force) {
        let _ = fs::rename(&state_clone, &clone_source);
        let _ = fs::rename(&admin_dir, &admin_source);
        if created_branch {
            let _ = git::delete_created_branch(&repo.main_root, &data.branch, &data.head);
        }
        return Err(error);
    }
    let _ = fs::remove_dir_all(&entry_dir);
    Ok(wt)
}
