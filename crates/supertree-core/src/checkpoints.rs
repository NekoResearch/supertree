#[rustfmt::skip] use std::{fs, path::{Path, PathBuf}, time::{Duration, UNIX_EPOCH}};
#[rustfmt::skip] use crate::{backend::Backend, git, model::*, repo::{Repo, validate_name}, util::*};
pub const CHECKPOINTS_MAX: usize = 64;
#[rustfmt::skip] #[derive(Clone, Debug)] pub struct CheckpointMeta { pub id: String, pub label: String, pub created_at: u64, pub branch: String, pub head: String }
#[rustfmt::skip]
impl CheckpointMeta {
    pub fn load(p: &Path) -> Res<Self> { kv_load_self!(p; id: kv_one, label: kv_one, created_at: kv_u64, branch: kv_one, head: kv_one) }
    pub fn save(&self, p: &Path) -> Res<()> { kv_save!(p; "id" => self.id, "label" => self.label, "created_at" => self.created_at, "branch" => self.branch, "head" => self.head) }
}
#[rustfmt::skip] fn checkpoints_root(r: &Repo, n: &str) -> PathBuf { r.clone_dir(n).join("checkpoints") }
#[rustfmt::skip] fn checkpoint_dir(r: &Repo, n: &str, id: &str) -> PathBuf { checkpoints_root(r, n).join(id) }
#[rustfmt::skip]
fn load_clone_meta(r: &Repo, n: &str) -> Res<CloneMeta> {
    CloneMeta::load(&r.clone_dir(n).join("meta")).map_err(|_| format!("no clone named `{n}`"))
}
#[rustfmt::skip]
pub fn list(r: &Repo, n: &str) -> Res<Vec<CheckpointMeta>> {
    validate_name(n)?;
    let mut metas = read_paths_opt(&checkpoints_root(r, n))?.into_iter().filter(|p| p.is_dir() && p.join("meta").is_file()).map(|p| CheckpointMeta::load(&p.join("meta"))).collect::<Res<Vec<_>>>()?;
    metas.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| b.id.cmp(&a.id)));
    Ok(metas)
}
#[rustfmt::skip]
fn find(r: &Repo, n: &str, id: &str) -> Res<(CheckpointMeta, PathBuf)> {
    let meta = list(r, n)?.into_iter().find(|m| m.id == id).ok_or_else(|| format!("no checkpoint `{id}` for clone `{n}`"))?;
    let dir = checkpoint_dir(r, n, &meta.id);
    Ok((meta, dir))
}
#[rustfmt::skip]
fn mark_index_racy(p: &Path) -> Res<()> {
    assert!(p.is_absolute());
    let file = fs::OpenOptions::new().write(true).open(p).map_err(|e| format!("open {}: {e}", p.display()))?;
    let old = UNIX_EPOCH + Duration::from_secs(1);
    file.set_modified(old).map_err(|e| format!("mark index racy {}: {e}", p.display()))
}
#[rustfmt::skip]
fn validate_label(l: &str) -> Res<String> {
    let l = if l.is_empty() { "-" } else { l };
    validate_line(l, "checkpoint label")?;
    crate::ensure!(l.len() <= 256, "checkpoint label must be at most 256 bytes");
    Ok(l.to_string())
}
#[rustfmt::skip]
fn attach(r: &Repo, b: &dyn Backend, n: &str) -> Res<(PathBuf, PathBuf, PathBuf)> {
    let meta = load_clone_meta(r, n)?;
    let mount = PathBuf::from(&meta.mount); let wt = PathBuf::from(&meta.path);
    b.ensure_volume(r)?;
    crate::ensure!(b.clone_attached(r, n, &mount), "clone `{n}` is not mounted; run `supertree mount {n}` first");
    let admin = r.admin_dir(&r.admin_name(n));
    crate::ensure!(git::admin_matches(&admin, &wt), "worktree registration for clone `{n}` is missing or mismatched");
    Ok((mount, wt, admin))
}
#[rustfmt::skip]
fn restore_admin(admin: &Path, head: &[u8], index: &[u8]) {
    let _ = write_atomic(&admin.join("HEAD"), head); let _ = write_atomic(&admin.join("index"), index); let _ = mark_index_racy(&admin.join("index"));
}
#[rustfmt::skip]
fn restore_on_err(result: Res<()>, admin: &Path, head: &[u8], index: &[u8]) -> Res<()> {
    if result.is_err() { restore_admin(admin, head, index); }
    result
}
#[rustfmt::skip]
pub fn create(r: &Repo, b: &dyn Backend, n: &str, l: Option<&str>) -> Res<CheckpointMeta> {
    r.ensure_state()?; validate_name(n)?;
    let label = validate_label(l.unwrap_or("-"))?;
    let _lock = r.lock()?;
    let (mount, wt, admin) = attach(r, b, n)?;
    crate::ensure!(wt.is_dir(), "worktree for clone `{n}` is missing");
    let branch = git::current_branch(&wt).map_err(|_| format!("clone `{n}` is on a detached HEAD; checkpoints require a branch"))?;
    let head = git::head_commit(&wt)?;
    crate::ensure!(list(r, n)?.len() < CHECKPOINTS_MAX, "clone `{n}` already has {CHECKPOINTS_MAX} checkpoints; drop one first");
    let id = now_id(); let dir = checkpoint_dir(r, n, &id);
    ensure_dir(&dir, "create")?;
    let result = (|| -> Res<CheckpointMeta> {
        for file in ["HEAD", "index"] { let source = admin.join(file); fs::copy(&source, dir.join(file)).map_err(|e| format!("snapshot {}: {e}", source.display()))?; }
        let meta = CheckpointMeta { id: id.clone(), label, created_at: now_unix(), branch, head };
        meta.save(&dir.join("meta"))?;
        b.checkpoint_create(r, n, &mount, &dir, &id)?;
        Ok(meta)
    })();
    if result.is_err() { let _ = b.checkpoint_delete(r, n, &dir, &id); let _ = fs::remove_dir_all(&dir); }
    result
}
#[rustfmt::skip]
pub fn rewind(r: &Repo, b: &dyn Backend, n: &str, id: &str, force: bool) -> Res<()> {
    r.ensure_state()?; validate_name(n)?;
    let _lock = r.lock()?;
    let (mount, wt, admin) = attach(r, b, n)?;
    let (cp, dir) = find(r, n, id)?;
    let branch = git::current_branch(&wt).map_err(|_| format!("clone `{n}` is on a detached HEAD; cannot rewind"))?;
    crate::ensure!(branch == cp.branch, "checkpoint `{id}` is on branch `{}`, clone `{n}` is on `{}`; switch back before rewinding", cp.branch, branch);
    git::validate_commit(&cp.head)?;
    let current = git::head_commit(&wt)?;
    let admin_head = admin.join("HEAD"); let admin_index = admin.join("index");
    let old_head = fs::read(&admin_head).map_err(|e| format!("read {}: {e}", admin_head.display()))?;
    let old_index = fs::read(&admin_index).map_err(|e| format!("read {}: {e}", admin_index.display()))?;
    let new_head = fs::read(dir.join("HEAD")).map_err(|e| format!("checkpoint HEAD missing: {e}"))?;
    let new_index = fs::read(dir.join("index")).map_err(|e| format!("checkpoint index missing: {e}"))?;
    crate::ensure!(!new_head.is_empty() && !new_index.is_empty(), "checkpoint `{id}` admin snapshot is empty");
    write_atomic(&admin_head, &new_head)?;
    if let Err(e) = write_atomic(&admin_index, &new_index) { let _ = write_atomic(&admin_head, &old_head); return Err(e); }
    mark_index_racy(&admin_index)?;
    if cp.head != current { let moved = git::update_branch_ref(&r.main_root, &cp.branch, &cp.head, &current); restore_on_err(moved, &admin, &old_head, &old_index)?; }
    if let Err(e) = b.checkpoint_restore(r, n, &mount, &dir, &cp.id, force) {
        if cp.head != current { let _ = git::update_branch_ref(&r.main_root, &cp.branch, &current, &cp.head); }
        restore_admin(&admin, &old_head, &old_index);
        return Err(e);
    }
    Ok(())
}
#[rustfmt::skip]
pub fn drop_checkpoint(r: &Repo, b: &dyn Backend, n: &str, id: &str) -> Res<()> {
    r.ensure_state()?; validate_name(n)?;
    let _lock = r.lock()?;
    load_clone_meta(r, n)?; b.ensure_volume(r)?;
    let (cp, dir) = find(r, n, id)?;
    b.checkpoint_delete(r, n, &dir, &cp.id)?;
    remove_tree_if(&dir)?;
    let _ = fs::remove_dir(checkpoints_root(r, n));
    Ok(())
}
#[rustfmt::skip]
pub fn delete_all(r: &Repo, b: &dyn Backend, n: &str) -> Res<u32> {
    r.ensure_state()?; validate_name(n)?;
    let _lock = r.lock()?; let mut count = 0u32;
    b.ensure_volume(r)?;
    for cp in list(r, n)? {
        let dir = checkpoint_dir(r, n, &cp.id);
        b.checkpoint_delete(r, n, &dir, &cp.id)?;
        let _ = fs::remove_dir_all(&dir); count += 1;
    }
    b.checkpoint_cleanup_clone(r, n)?;
    remove_tree_if(&checkpoints_root(r, n))?;
    Ok(count)
}
