use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use crate::backend::Backend;
use crate::git;
use crate::model::CloneMeta;
use crate::repo::{Repo, validate_name};
use crate::util::{
    Res, fail, kv_one, kv_read, kv_u64, kv_write, now_id, now_unix, validate_line, write_atomic,
};

pub const CHECKPOINTS_MAX: usize = 64;

#[derive(Clone, Debug)]
pub struct CheckpointMeta {
    pub id: String,
    pub label: String,
    pub created_at: u64,
    pub branch: String,
    pub head: String,
}

impl CheckpointMeta {
    pub fn load(path: &Path) -> Res<Self> {
        assert!(path.is_absolute());
        let pairs = kv_read(path)?;
        Ok(Self {
            id: kv_one(&pairs, "id")?,
            label: kv_one(&pairs, "label")?,
            created_at: kv_u64(&pairs, "created_at")?,
            branch: kv_one(&pairs, "branch")?,
            head: kv_one(&pairs, "head")?,
        })
    }

    pub fn save(&self, path: &Path) -> Res<()> {
        assert!(path.is_absolute());
        kv_write(
            path,
            &[
                ("id", self.id.clone()),
                ("label", self.label.clone()),
                ("created_at", self.created_at.to_string()),
                ("branch", self.branch.clone()),
                ("head", self.head.clone()),
            ],
        )
    }
}

fn checkpoints_root(repo: &Repo, name: &str) -> PathBuf {
    repo.clone_dir(name).join("checkpoints")
}

fn checkpoint_dir(repo: &Repo, name: &str, id: &str) -> PathBuf {
    checkpoints_root(repo, name).join(id)
}

fn load_clone_meta(repo: &Repo, name: &str) -> Res<CloneMeta> {
    CloneMeta::load(&repo.clone_dir(name).join("meta"))
        .map_err(|_| format!("no clone named `{name}`"))
}

pub fn list(repo: &Repo, name: &str) -> Res<Vec<CheckpointMeta>> {
    validate_name(name)?;
    let root = checkpoints_root(repo, name);
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return fail(format!("read {}: {e}", root.display())),
    };
    let mut metas = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() || !path.join("meta").is_file() {
            continue;
        }
        metas.push(CheckpointMeta::load(&path.join("meta"))?);
    }
    metas.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    Ok(metas)
}

fn find(repo: &Repo, name: &str, id: &str) -> Res<(CheckpointMeta, PathBuf)> {
    for meta in list(repo, name)? {
        if meta.id == id {
            let dir = checkpoint_dir(repo, name, &meta.id);
            return Ok((meta, dir));
        }
    }
    fail(format!("no checkpoint `{id}` for clone `{name}`"))
}

fn mark_index_racy(index_path: &Path) -> Res<()> {
    assert!(index_path.is_absolute());
    let file = fs::OpenOptions::new()
        .write(true)
        .open(index_path)
        .map_err(|e| format!("open {}: {e}", index_path.display()))?;
    let old = UNIX_EPOCH + Duration::from_secs(1);
    file.set_modified(old)
        .map_err(|e| format!("mark index racy {}: {e}", index_path.display()))
}

fn validate_label(label: &str) -> Res<String> {
    if label.is_empty() {
        return Ok("-".to_string());
    }
    validate_line(label, "checkpoint label")?;
    if label.len() > 256 {
        return fail("checkpoint label must be at most 256 bytes");
    }
    Ok(label.to_string())
}

pub fn create(
    repo: &Repo,
    backend: &dyn Backend,
    name: &str,
    label: Option<&str>,
) -> Res<CheckpointMeta> {
    repo.ensure_state()?;
    validate_name(name)?;
    let label = validate_label(label.unwrap_or("-"))?;
    let _lock = repo.lock()?;
    let clone_meta = load_clone_meta(repo, name)?;
    let mount = PathBuf::from(&clone_meta.mount);
    let wt = PathBuf::from(&clone_meta.path);
    backend.ensure_volume(repo)?;
    if !backend.clone_attached(repo, name, &mount) {
        return fail(format!(
            "clone `{name}` is not mounted; run `supertree mount {name}` first"
        ));
    }
    let admin = repo.admin_dir(&repo.admin_name(name));
    if !git::admin_matches(&admin, &wt) {
        return fail(format!(
            "worktree registration for clone `{name}` is missing or mismatched"
        ));
    }
    if !wt.is_dir() {
        return fail(format!("worktree for clone `{name}` is missing"));
    }
    let branch = git::current_branch(&wt).map_err(|_| {
        format!("clone `{name}` is on a detached HEAD; checkpoints require a branch")
    })?;
    let head = git::head_commit(&wt)?;
    if list(repo, name)?.len() >= CHECKPOINTS_MAX {
        return fail(format!(
            "clone `{name}` already has {CHECKPOINTS_MAX} checkpoints; drop one first"
        ));
    }
    let id = now_id();
    let dir = checkpoint_dir(repo, name, &id);
    fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let result = (|| -> Res<CheckpointMeta> {
        for file in ["HEAD", "index"] {
            let source = admin.join(file);
            let target = dir.join(file);
            fs::copy(&source, &target)
                .map_err(|e| format!("snapshot {}: {e}", source.display()))?;
        }
        let meta = CheckpointMeta {
            id: id.clone(),
            label: label.clone(),
            created_at: now_unix(),
            branch: branch.clone(),
            head: head.clone(),
        };
        meta.save(&dir.join("meta"))?;
        backend.checkpoint_create(repo, name, &mount, &dir, &id)?;
        Ok(meta)
    })();
    if result.is_err() {
        let _ = backend.checkpoint_delete(repo, name, &dir, &id);
        let _ = fs::remove_dir_all(&dir);
    }
    result
}

pub fn rewind(repo: &Repo, backend: &dyn Backend, name: &str, id: &str, force: bool) -> Res<()> {
    repo.ensure_state()?;
    validate_name(name)?;
    let _lock = repo.lock()?;
    let clone_meta = load_clone_meta(repo, name)?;
    let mount = PathBuf::from(&clone_meta.mount);
    let wt = PathBuf::from(&clone_meta.path);
    backend.ensure_volume(repo)?;
    if !backend.clone_attached(repo, name, &mount) {
        return fail(format!(
            "clone `{name}` is not mounted; run `supertree mount {name}` first"
        ));
    }
    let admin = repo.admin_dir(&repo.admin_name(name));
    if !git::admin_matches(&admin, &wt) {
        return fail(format!(
            "worktree registration for clone `{name}` is missing or mismatched"
        ));
    }
    let (checkpoint, dir) = find(repo, name, id)?;
    let current_branch = git::current_branch(&wt)
        .map_err(|_| format!("clone `{name}` is on a detached HEAD; cannot rewind"))?;
    if current_branch != checkpoint.branch {
        return fail(format!(
            "checkpoint `{id}` is on branch `{}`, clone `{name}` is on `{}`; switch back before rewinding",
            checkpoint.branch, current_branch
        ));
    }
    git::validate_commit(&checkpoint.head)?;
    let current_head = git::head_commit(&wt)?;
    let old_admin_head = fs::read(admin.join("HEAD"))
        .map_err(|e| format!("read {}: {e}", admin.join("HEAD").display()))?;
    let old_admin_index = fs::read(admin.join("index"))
        .map_err(|e| format!("read {}: {e}", admin.join("index").display()))?;
    let new_admin_head =
        fs::read(dir.join("HEAD")).map_err(|e| format!("checkpoint HEAD missing: {e}"))?;
    let new_admin_index =
        fs::read(dir.join("index")).map_err(|e| format!("checkpoint index missing: {e}"))?;
    if new_admin_head.is_empty() || new_admin_index.is_empty() {
        return fail(format!("checkpoint `{id}` admin snapshot is empty"));
    }
    write_atomic(&admin.join("HEAD"), &new_admin_head)?;
    if let Err(error) = write_atomic(&admin.join("index"), &new_admin_index) {
        let _ = write_atomic(&admin.join("HEAD"), &old_admin_head);
        return Err(error);
    }
    mark_index_racy(&admin.join("index"))?;
    let mut moved_ref = false;
    if checkpoint.head != current_head {
        if let Err(error) = git::update_branch_ref(
            &repo.main_root,
            &checkpoint.branch,
            &checkpoint.head,
            &current_head,
        ) {
            let _ = write_atomic(&admin.join("HEAD"), &old_admin_head);
            let _ = write_atomic(&admin.join("index"), &old_admin_index);
            let _ = mark_index_racy(&admin.join("index"));
            return Err(error);
        }
        moved_ref = true;
    }
    if let Err(error) = backend.checkpoint_restore(repo, name, &mount, &dir, &checkpoint.id, force)
    {
        if moved_ref {
            let _ = git::update_branch_ref(
                &repo.main_root,
                &checkpoint.branch,
                &current_head,
                &checkpoint.head,
            );
        }
        let _ = write_atomic(&admin.join("HEAD"), &old_admin_head);
        let _ = write_atomic(&admin.join("index"), &old_admin_index);
        let _ = mark_index_racy(&admin.join("index"));
        return Err(error);
    }
    Ok(())
}

pub fn drop_checkpoint(repo: &Repo, backend: &dyn Backend, name: &str, id: &str) -> Res<()> {
    repo.ensure_state()?;
    validate_name(name)?;
    let _lock = repo.lock()?;
    let _clone_meta = load_clone_meta(repo, name)?;
    backend.ensure_volume(repo)?;
    let (checkpoint, dir) = find(repo, name, id)?;
    backend.checkpoint_delete(repo, name, &dir, &checkpoint.id)?;
    fs::remove_dir_all(&dir).map_err(|e| format!("remove {}: {e}", dir.display()))?;
    let root = checkpoints_root(repo, name);
    let _ = fs::remove_dir(&root);
    Ok(())
}

pub fn delete_all(repo: &Repo, backend: &dyn Backend, name: &str) -> Res<u32> {
    repo.ensure_state()?;
    validate_name(name)?;
    let _lock = repo.lock()?;
    let mut count = 0u32;
    backend.ensure_volume(repo)?;
    for checkpoint in list(repo, name)? {
        let dir = checkpoint_dir(repo, name, &checkpoint.id);
        backend.checkpoint_delete(repo, name, &dir, &checkpoint.id)?;
        let _ = fs::remove_dir_all(&dir);
        count += 1;
    }
    backend.checkpoint_cleanup_clone(repo, name)?;
    let root = checkpoints_root(repo, name);
    match fs::remove_dir_all(&root) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return fail(format!("remove {}: {e}", root.display())),
    }
    Ok(count)
}
