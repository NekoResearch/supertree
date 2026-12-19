#[rustfmt::skip]
use std::{fs, path::{Path, PathBuf}};
#[rustfmt::skip]
use crate::{backend::Backend, git, lock::FileLock, model::{CloneMeta, TrashEntry}, repo::{Repo, validate_name}, task::Tasks, util::{Res, ensure_dir, now_id, now_unix, read_paths_opt}};
#[rustfmt::skip]
#[derive(Clone)]
pub struct TrashItem { pub id: String, pub entry: TrashEntry }
#[rustfmt::skip]
pub fn remove(r: &Repo, b: &dyn Backend, t: &dyn Tasks, n: &str, f: bool, d: bool) -> Res<()> {
    r.ensure_state()?; let sc = r.clone_dir(n);
    let m = CloneMeta::load(&sc.join("meta")).map_err(|_| format!("no clone named `{n}`"))?;
    let wt = PathBuf::from(&m.path); let mount = PathBuf::from(&m.mount);
    let cc = crate::checkpoints::list(r, n)?.len();
    crate::ensure!(cc == 0 || f, "clone `{n}` has {cc} checkpoint(s); drop them with `supertree checkpoint-drop {n} <id>` or pass --force");
    if cc > 0 { crate::checkpoints::delete_all(r, b, n)?; }
    if !f {
        crate::ensure!(b.clone_attached(r, n, &mount), "clone `{n}` is not mounted; run `supertree mount {n}` first or pass --force");
        crate::ensure!(git::status_porcelain(&wt)?.trim().is_empty(), "clone `{n}` has uncommitted changes; commit them or pass --force");
    }
    let an = r.admin_name(n); let ad = r.admin_dir(&an);
    crate::ensure!(!ad.exists() || git::admin_matches(&ad, &wt), "worktree registration {} does not match clone `{n}`", ad.display());
    let head = removal_head(r, &wt, &m);
    let te = {
        let id = now_id(); let tr = r.trash_dir(); let te = tr.join(&id);
        let hm = r.clone_root.join(format!(".supertree-trash-{id}"));
        let _lock = r.lock()?; b.ensure_volume(r)?; ensure_dir(&tr, "create")?;
        fs::create_dir(&te).map_err(|e| format!("create {}: {e}", te.display()))?;
        let data = TrashEntry { mount: mount.to_string_lossy().into_owned(), hidden: hm.to_string_lossy().into_owned(), name: n.to_string(), branch: m.branch.clone(), head, admin: an, force: f, created_at: now_unix() };
        let ct = te.join("clone"); let at = te.join("admin"); let mut relocated = false;
        let result = (|| -> Res<()> {
            if mount.exists() { b.clone_relocate(r, &mount, &hm)?; relocated = true; }
            fs::rename(&sc, &ct).map_err(|e| format!("move clone state to trash: {e}"))?;
            if ad.exists() { fs::rename(&ad, &at).map_err(|e| format!("move registration to trash: {e}"))?; }
            data.save(&te.join("entry"))
        })();
        if let Err(error) = result {
            let _ = fs::rename(&at, &ad); let _ = fs::rename(&ct, &sc);
            if relocated { let _ = b.clone_relocate(r, &hm, &mount); }
            let _ = fs::remove_dir_all(&te); return Err(error);
        }
        te
    };
    t.reap(r, &te);
    if d && let Err(error) = git::delete_branch(&r.main_root, &m.branch) { eprintln!("supertree: kept branch `{}`: {error}", m.branch); }
    Ok(())
}
#[rustfmt::skip]
fn removal_head(r: &Repo, wt: &Path, m: &CloneMeta) -> String {
    if let Ok(head) = git::head_commit(wt) { return head; }
    if let Some(head) = git::branch_head(&r.main_root, &m.branch) { return head; }
    assert!(!m.commit.is_empty()); m.commit.clone()
}
#[rustfmt::skip]
pub fn list(r: &Repo) -> Res<Vec<TrashItem>> {
    let mut items = Vec::new();
    for path in read_paths_opt(&r.trash_dir())? {
        if !path.is_dir() || !path.join("entry").is_file() { continue; }
        let entry = TrashEntry::load(&path.join("entry"))?;
        let id = path.file_name().unwrap_or_default().to_string_lossy().into_owned(); items.push(TrashItem { id, entry });
    }
    items.sort_by(|a, b| b.entry.created_at.cmp(&a.entry.created_at).then_with(|| b.id.cmp(&a.id)));
    Ok(items)
}
#[rustfmt::skip]
pub fn reap_background(r: &Repo, b: &dyn Backend, entry: &Path) -> Res<()> {
    if !r.config_path().is_file() || !b.volume_available(r) { return Ok(()); }
    let refresh_lock = r.state_dir.join("refresh.lock");
    let Some(_guard) = FileLock::try_acquire_existing_wait(&refresh_lock, 1000)? else { return Ok(()); };
    settle_entry(r, b, entry)
}
#[rustfmt::skip]
pub fn settle_entry(r: &Repo, b: &dyn Backend, entry: &Path) -> Res<()> {
    assert!(entry.is_absolute());
    if !entry.is_dir() { return Ok(()); }
    let Some(_lock) = FileLock::try_acquire(&entry.join("reap.lock"))? else { return Ok(()); };
    let data = TrashEntry::load(&entry.join("entry"))?;
    b.trash_settle(r, Path::new(&data.hidden), data.force)
}
#[rustfmt::skip]
pub fn maintain(r: &Repo, b: &dyn Backend, keep_days: u32) -> Res<(u32, u32)> {
    r.ensure_state()?; b.ensure_volume(r)?;
    let entries = read_paths_opt(&r.trash_dir())?; let keep_secs = u64::from(keep_days).saturating_mul(86_400); let now = now_unix();
    let mut checked = 0; let mut purged = 0;
    for path in entries {
        if !path.is_dir() { continue; }
        checked += 1;
        if let Err(error) = settle_entry(r, b, &path) { eprintln!("supertree: cannot settle {}: {error}", path.display()); }
        let expired = TrashEntry::load(&path.join("entry")).is_ok_and(|data| { keep_days > 0 && data.created_at > 0 && now.saturating_sub(data.created_at) >= keep_secs });
        if expired {
            match purge_entry(r, b, &path) {
                Ok(()) => purged += 1,
                Err(error) => { eprintln!("supertree: cannot purge expired trash {}: {error}", path.display()) }
            }
        }
    }
    Ok((checked, purged))
}
#[rustfmt::skip]
fn purge_entry(r: &Repo, b: &dyn Backend, entry: &Path) -> Res<()> {
    assert!(entry.is_absolute());
    if !entry.is_dir() { return Ok(()); }
    let _lock = FileLock::acquire(&entry.join("reap.lock"))?;
    let data = TrashEntry::load(&entry.join("entry"))?;
    b.trash_delete(r, Path::new(&data.hidden), true)?;
    fs::remove_dir_all(entry).map_err(|e| format!("remove trash {}: {e}", entry.display()))
}
#[rustfmt::skip]
pub fn empty(r: &Repo, b: &dyn Backend) -> Res<u32> {
    r.ensure_state()?; b.ensure_volume(r)?; let _repo_lock = r.lock()?;
    let mut purged = 0; let mut errors = Vec::new();
    for item in list(r)? {
        let path = r.trash_dir().join(&item.id);
        match purge_entry(r, b, &path) { Ok(()) => purged += 1, Err(error) => errors.push(format!("{}: {error}", item.entry.name)) }
    }
    crate::ensure!(errors.is_empty(), "could not empty all trash entries: {}", errors.join("; "));
    Ok(purged)
}
#[rustfmt::skip]
pub fn restore(r: &Repo, b: &dyn Backend, target: &str) -> Res<PathBuf> {
    r.ensure_state()?; crate::ensure!(!target.is_empty(), "restore needs a clone name or trash id");
    let all = list(r)?;
    let by_id: Vec<&TrashItem> = all.iter().filter(|item| item.id == target).collect();
    let selected = match by_id.as_slice() {
        [item] => (*item).clone(),
        _ => {
            let by_name: Vec<&TrashItem> = all.iter().filter(|item| item.entry.name == target).collect();
            match by_name.as_slice() {
                [item] => (*item).clone(),
                [] => return Err(format!("no trashed clone named `{target}`")),
                _ => { return Err(format!("multiple trashed clones named `{target}`; pass an id from `supertree trash`")); }
            }
        }
    };
    let ed = r.trash_dir().join(&selected.id); let _repo_lock = r.lock()?; let _settle_lock = FileLock::acquire(&ed.join("reap.lock"))?;
    crate::ensure!(ed.is_dir(), "trash entry `{}` disappeared", selected.id);
    let data = TrashEntry::load(&ed.join("entry"))?; let name = data.name.clone(); validate_name(&name)?;
    let mount = r.clone_mount(&name); let hidden = PathBuf::from(&data.hidden); let sc = r.clone_dir(&name);
    let wt = r.clone_worktree(&name); let ad = r.admin_dir(&data.admin); b.ensure_volume(r)?;
    crate::ensure!(!sc.exists(), "clone `{name}` already exists");
    crate::ensure!(!mount.exists(), "{} already exists", mount.display());
    if ad.exists() { return Err(format!("worktree registration {} already exists", ad.display())); }
    let asrc = ed.join("admin"); let csrc = ed.join("clone");
    if !asrc.is_dir() || !csrc.is_dir() { return Err(format!("trash entry `{}` is incomplete", selected.id)); }
    let mut created_branch = false;
    match git::branch_head(&r.main_root, &data.branch) {
        Some(existing) => { crate::ensure!(data.head.is_empty() || existing == data.head, "branch `{}` moved since removal; cannot restore", data.branch); }
        None => {
            crate::ensure!(!data.head.is_empty(), "branch `{}` is gone and its head is unknown; cannot restore", data.branch);
            git::create_branch(&r.main_root, &data.branch, &data.head)?; created_branch = true;
        }
    }
    let drop_branch = || { if created_branch { let _ = git::delete_created_branch(&r.main_root, &data.branch, &data.head); } };
    if let Err(e) = fs::rename(&asrc, &ad) { drop_branch(); return Err(format!("restore registration: {e}")); }
    if let Err(e) = fs::rename(&csrc, &sc) { let _ = fs::rename(&ad, &asrc); drop_branch(); return Err(format!("restore clone state: {e}")); }
    if let Err(error) = b.trash_restore(r, &name, &mount, &hidden, data.force) {
        let _ = fs::rename(&sc, &csrc); let _ = fs::rename(&ad, &asrc); drop_branch(); return Err(error);
    }
    let _ = fs::remove_dir_all(&ed); Ok(wt)
}
