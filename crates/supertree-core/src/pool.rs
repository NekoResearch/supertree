#[rustfmt::skip] use std::{fs, path::{Path, PathBuf}, time::SystemTime};
#[rustfmt::skip] use crate::{backend::Backend, lock::FileLock, model::*, repo::Repo, util::*};
#[rustfmt::skip] struct Slot { dir: PathBuf, meta: PathBuf, mount: PathBuf }
#[rustfmt::skip]
fn slot_paths(r: &Repo, slot: u32) -> Slot {
    assert!(slot >= 1);
    let dir = r.pool_dir().join(format!("slot-{slot}"));
    Slot { meta: dir.join("meta"), dir, mount: r.clone_root.join(format!(".supertree-pool-{slot}")) }
}
#[rustfmt::skip]
pub fn fill_blocking(r: &Repo, b: &dyn Backend, c: &Config, g: &GoldenMeta) -> Res<()> {
    r.ensure_state()?; ensure_dir(&r.pool_dir(), "create pool dir")?;
    let _lock = FileLock::acquire(&r.pool_lock_path())?;
    fill_locked(r, b, c, g)
}
#[rustfmt::skip]
pub fn refill_background(r: &Repo, b: &dyn Backend) -> Res<()> {
    let ready = || r.config_path().is_file() && b.volume_available(r);
    if !ready() { return Ok(()); }
    let path = r.state_dir.join("refresh.lock");
    let Some(_guard) = FileLock::try_acquire_existing_wait(&path, 1000)? else { return Ok(()); };
    if !ready() { Ok(()) } else { refill_try(r, b) }
}
#[rustfmt::skip]
pub fn refill_try(r: &Repo, b: &dyn Backend) -> Res<()> {
    r.ensure_state()?; ensure_dir(&r.pool_dir(), "create pool dir")?;
    let Some(_lock) = FileLock::try_acquire(&r.pool_lock_path())? else { return Ok(()); };
    let c = Config::load(&r.config_path())?;
    let g = GoldenMeta::load(&r.golden_gen_dir(r.current_generation()?).join("meta"))?;
    fill_locked(r, b, &c, &g)
}
#[rustfmt::skip]
fn fill_locked(r: &Repo, b: &dyn Backend, c: &Config, g: &GoldenMeta) -> Res<()> {
    assert!(c.pool_depth >= 1);
    crate::ensure!(b.volume_available(r), "storage volume is not mounted");
    ensure_dir(&r.clone_root, "create clone root")?;
    for slot in 1..=c.pool_depth {
        if !slot_valid(r, b, slot, g) && !slot_paths(r, slot).dir.join("claiming").exists() { cleanup_slot(r, b, slot)?; create_slot(r, b, slot, g)?; }
    }
    Ok(())
}
#[rustfmt::skip]
fn slot_valid(r: &Repo, b: &dyn Backend, slot: u32, g: &GoldenMeta) -> bool {
    let p = slot_paths(r, slot);
    let Ok(m) = PoolMeta::load(&p.meta) else { return false; };
    m.generation == g.generation && m.commit == g.commit && b.pool_slot_live(r, slot, &p.mount)
}
#[rustfmt::skip]
fn cleanup_slot(r: &Repo, b: &dyn Backend, slot: u32) -> Res<()> {
    let p = slot_paths(r, slot);
    b.pool_cleanup(r, slot, &p.mount)?;
    if p.dir.exists() { fs::remove_dir_all(&p.dir).map_err(|e| format!("remove pool slot {}: {e}", p.dir.display()))?; }
    Ok(())
}
#[rustfmt::skip]
fn cleanup_slot_quiet(r: &Repo, b: &dyn Backend, slot: u32, p: &Slot) {
    let _ = b.pool_cleanup(r, slot, &p.mount); let _ = fs::remove_dir_all(&p.dir);
}
#[rustfmt::skip]
fn create_slot(r: &Repo, b: &dyn Backend, slot: u32, g: &GoldenMeta) -> Res<()> {
    let p = slot_paths(r, slot);
    ensure_dir(&p.dir, "create pool slot")?;
    b.pool_create(r, g, slot, &p.mount).and_then(|()| PoolMeta { generation: g.generation, commit: g.commit.clone() }.save(&p.meta)).inspect_err(|_| cleanup_slot_quiet(r, b, slot, &p))
}
#[rustfmt::skip]
pub fn try_claim(r: &Repo, b: &dyn Backend, c: &Config, g: &GoldenMeta, n: &str, m: &Path) -> Res<bool> {
    assert!(!n.is_empty()); assert!(m.is_absolute());
    for slot in 1..=c.pool_depth {
        let p = slot_paths(r, slot);
        if !slot_valid(r, b, slot, g) { continue; }
        let marker = p.dir.join("claiming");
        fs::write(&marker, b"1").map_err(|e| format!("mark claiming slot {}: {e}", marker.display()))?;
        if let Err(e) = fs::remove_file(&p.meta) { let _ = fs::remove_file(&marker); return fail(format!("claim pool slot meta {}: {e}", p.meta.display())); }
        match b.pool_claim(r, slot, n, m) {
            Ok(true) => { let _ = fs::remove_dir_all(&p.dir); return Ok(true); }
            Ok(false) => { cleanup_slot(r, b, slot)?; return Ok(false); }
            Err(error) => { let _ = fs::remove_file(&marker); return Err(error); }
        }
    }
    Ok(false)
}
#[rustfmt::skip]
fn collect_slots(entries: fs::ReadDir) -> Res<Vec<u32>> {
    let mut slots: Vec<u32> = entries.flatten().filter_map(|entry| { let name = entry.file_name().to_string_lossy().into_owned(); name.strip_prefix("slot-")?.parse().ok().filter(|slot| *slot >= 1) }).collect();
    slots.sort_unstable(); slots.dedup();
    crate::ensure!(slots.len() <= 256, "too many pool slots; refusing to clean");
    Ok(slots)
}
#[rustfmt::skip]
pub fn remove_all(r: &Repo, b: &dyn Backend) -> Res<()> {
    let slots = fs::read_dir(r.pool_dir()).ok().map(collect_slots).transpose()?.unwrap_or_default();
    if !slots.is_empty() { let _lock = FileLock::acquire(&r.pool_lock_path())?; for slot in slots { cleanup_slot(r, b, slot)?; } }
    b.cleanup_pool_strays(r)
}
const STALE_SLOT_SECS: u64 = 600;
#[rustfmt::skip]
fn entry_age_secs(path: &Path, now: SystemTime) -> u64 {
    fs::metadata(path).and_then(|m| m.modified()).ok().and_then(|m| now.duration_since(m).ok()).map_or(0, |age| age.as_secs())
}
#[rustfmt::skip]
pub fn cleanup_stale(r: &Repo, b: &dyn Backend) -> Res<u32> {
    r.ensure_state()?;
    let _repo_lock = r.lock()?;
    let Some(_pool_lock) = FileLock::try_acquire(&r.pool_lock_path())? else { return Ok(0); };
    let golden = r.current_generation().ok().and_then(|g| GoldenMeta::load(&r.golden_gen_dir(g).join("meta")).ok());
    let Some(golden) = golden else { return Ok(0); };
    let now = SystemTime::now();
    let entries = match fs::read_dir(r.pool_dir()) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return fail(format!("read {}: {e}", r.pool_dir().display())),
    };
    let mut cleaned = 0;
    for slot in collect_slots(entries)? {
        let p = slot_paths(r, slot);
        let meta_exists = p.meta.is_file();
        let claiming = p.dir.join("claiming");
        let stale_claiming = claiming.exists() && entry_age_secs(&claiming, now) >= STALE_SLOT_SECS;
        let stale_incomplete = !meta_exists && !claiming.exists() && entry_age_secs(&p.dir, now) >= STALE_SLOT_SECS;
        let invalid_meta = meta_exists && !slot_valid(r, b, slot, &golden);
        if invalid_meta || stale_claiming || stale_incomplete { cleanup_slot(r, b, slot)?; cleaned += 1; }
    }
    Ok(cleaned)
}
