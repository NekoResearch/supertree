use std::fs;
use std::path::{Path, PathBuf};

use crate::backend::Backend;
use crate::lock::FileLock;
use crate::model::{Config, GoldenMeta, PoolMeta};
use crate::repo::Repo;
use crate::util::{Res, fail};

struct Slot {
    dir: PathBuf,
    meta: PathBuf,
    mount: PathBuf,
}

fn slot_paths(repo: &Repo, slot: u32) -> Slot {
    assert!(slot >= 1);
    let dir = repo.pool_dir().join(format!("slot-{slot}"));
    Slot {
        meta: dir.join("meta"),
        dir,
        mount: repo.clone_root.join(format!(".supertree-pool-{slot}")),
    }
}

pub fn fill_blocking(
    repo: &Repo,
    backend: &dyn Backend,
    config: &Config,
    golden: &GoldenMeta,
) -> Res<()> {
    repo.ensure_state()?;
    fs::create_dir_all(repo.pool_dir())
        .map_err(|e| format!("create pool dir {}: {e}", repo.pool_dir().display()))?;
    let _lock = FileLock::acquire(&repo.pool_lock_path())?;
    fill_locked(repo, backend, config, golden)
}

pub fn refill_background(repo: &Repo, backend: &dyn Backend) -> Res<()> {
    if !repo.config_path().is_file() || !backend.volume_available(repo) {
        return Ok(());
    }
    let refresh_lock = repo.state_dir.join("refresh.lock");
    let Some(_guard) = FileLock::try_acquire_existing_wait(&refresh_lock, 1000)? else {
        return Ok(());
    };
    if !repo.config_path().is_file() || !backend.volume_available(repo) {
        return Ok(());
    }
    refill_try(repo, backend)
}

pub fn refill_try(repo: &Repo, backend: &dyn Backend) -> Res<()> {
    repo.ensure_state()?;
    fs::create_dir_all(repo.pool_dir())
        .map_err(|e| format!("create pool dir {}: {e}", repo.pool_dir().display()))?;
    let Some(_lock) = FileLock::try_acquire(&repo.pool_lock_path())? else {
        return Ok(());
    };
    let config = Config::load(&repo.config_path())?;
    let generation = repo.current_generation()?;
    let golden = GoldenMeta::load(&repo.golden_gen_dir(generation).join("meta"))?;
    fill_locked(repo, backend, &config, &golden)
}

fn fill_locked(
    repo: &Repo,
    backend: &dyn Backend,
    config: &Config,
    golden: &GoldenMeta,
) -> Res<()> {
    assert!(config.pool_depth >= 1);
    if !backend.volume_available(repo) {
        return fail("storage volume is not mounted");
    }
    fs::create_dir_all(&repo.clone_root)
        .map_err(|e| format!("create clone root {}: {e}", repo.clone_root.display()))?;
    for slot in 1..=config.pool_depth {
        if slot_valid(repo, backend, slot, golden) {
            continue;
        }
        let paths = slot_paths(repo, slot);
        if paths.dir.join("claiming").exists() {
            continue;
        }
        cleanup_slot(repo, backend, slot)?;
        create_slot(repo, backend, slot, golden)?;
    }
    Ok(())
}

fn slot_valid(repo: &Repo, backend: &dyn Backend, slot: u32, golden: &GoldenMeta) -> bool {
    let paths = slot_paths(repo, slot);
    let Ok(meta) = PoolMeta::load(&paths.meta) else {
        return false;
    };
    if meta.generation != golden.generation || meta.commit != golden.commit {
        return false;
    }
    backend.pool_slot_live(repo, slot, &paths.mount)
}

fn cleanup_slot(repo: &Repo, backend: &dyn Backend, slot: u32) -> Res<()> {
    let paths = slot_paths(repo, slot);
    backend.pool_cleanup(repo, slot, &paths.mount)?;
    if paths.dir.exists() {
        fs::remove_dir_all(&paths.dir)
            .map_err(|e| format!("remove pool slot {}: {e}", paths.dir.display()))?;
    }
    Ok(())
}

fn create_slot(repo: &Repo, backend: &dyn Backend, slot: u32, golden: &GoldenMeta) -> Res<()> {
    let paths = slot_paths(repo, slot);
    fs::create_dir_all(&paths.dir)
        .map_err(|e| format!("create pool slot {}: {e}", paths.dir.display()))?;
    if let Err(error) = backend.pool_create(repo, golden, slot, &paths.mount) {
        let _ = backend.pool_cleanup(repo, slot, &paths.mount);
        let _ = fs::remove_dir_all(&paths.dir);
        return Err(error);
    }
    let saved = PoolMeta {
        generation: golden.generation,
        commit: golden.commit.clone(),
    }
    .save(&paths.meta);
    if let Err(error) = saved {
        let _ = backend.pool_cleanup(repo, slot, &paths.mount);
        let _ = fs::remove_dir_all(&paths.dir);
        return Err(error);
    }
    Ok(())
}

pub fn try_claim(
    repo: &Repo,
    backend: &dyn Backend,
    config: &Config,
    golden: &GoldenMeta,
    name: &str,
    target_mount: &Path,
) -> Res<bool> {
    assert!(!name.is_empty());
    assert!(target_mount.is_absolute());
    for slot in 1..=config.pool_depth {
        let paths = slot_paths(repo, slot);
        if !slot_valid(repo, backend, slot, golden) {
            continue;
        }
        let marker = paths.dir.join("claiming");
        fs::write(&marker, b"1")
            .map_err(|e| format!("mark claiming slot {}: {e}", marker.display()))?;
        if let Err(e) = fs::remove_file(&paths.meta) {
            let _ = fs::remove_file(&marker);
            return fail(format!(
                "claim pool slot meta {}: {e}",
                paths.meta.display()
            ));
        }
        match backend.pool_claim(repo, slot, name, target_mount) {
            Ok(true) => {
                let _ = fs::remove_dir_all(&paths.dir);
                return Ok(true);
            }
            Ok(false) => {
                cleanup_slot(repo, backend, slot)?;
                return Ok(false);
            }
            Err(error) => {
                let _ = fs::remove_file(&marker);
                return Err(error);
            }
        }
    }
    Ok(false)
}

pub fn remove_all(repo: &Repo, backend: &dyn Backend) -> Res<()> {
    let mut slots: Vec<u32> = Vec::new();
    if let Ok(entries) = fs::read_dir(repo.pool_dir()) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(rest) = name.strip_prefix("slot-")
                && let Ok(slot) = rest.parse::<u32>()
                && slot >= 1
            {
                slots.push(slot);
            }
        }
    }
    slots.sort_unstable();
    slots.dedup();
    if slots.len() > 256 {
        return fail("too many pool slots; refusing to clean");
    }
    if !slots.is_empty() {
        let _lock = FileLock::acquire(&repo.pool_lock_path())?;
        for slot in slots {
            cleanup_slot(repo, backend, slot)?;
        }
    }
    backend.cleanup_pool_strays(repo)
}

const STALE_SLOT_SECS: u64 = 600;

fn entry_age_secs(path: &Path, now: std::time::SystemTime) -> u64 {
    let Ok(metadata) = fs::metadata(path) else {
        return 0;
    };
    let Ok(modified) = metadata.modified() else {
        return 0;
    };
    now.duration_since(modified)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn cleanup_stale(repo: &Repo, backend: &dyn Backend) -> Res<u32> {
    repo.ensure_state()?;
    let _repo_lock = repo.lock()?;
    let Some(_pool_lock) = FileLock::try_acquire(&repo.pool_lock_path())? else {
        return Ok(0);
    };
    let generation = match repo.current_generation() {
        Ok(generation) => generation,
        Err(_) => return Ok(0),
    };
    let golden = match GoldenMeta::load(&repo.golden_gen_dir(generation).join("meta")) {
        Ok(golden) => golden,
        Err(_) => return Ok(0),
    };
    let now = std::time::SystemTime::now();
    let entries = match fs::read_dir(repo.pool_dir()) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return fail(format!("read {}: {e}", repo.pool_dir().display())),
    };
    let mut slots = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(rest) = name.strip_prefix("slot-")
            && let Ok(slot) = rest.parse::<u32>()
            && slot >= 1
        {
            slots.push(slot);
        }
    }
    slots.sort_unstable();
    slots.dedup();
    if slots.len() > 256 {
        return fail("too many pool slots; refusing to clean");
    }
    let mut cleaned = 0;
    for slot in slots {
        let paths = slot_paths(repo, slot);
        let meta_exists = paths.meta.is_file();
        let claiming = paths.dir.join("claiming");
        let stale_claiming = claiming.exists() && entry_age_secs(&claiming, now) >= STALE_SLOT_SECS;
        let stale_incomplete = !meta_exists
            && !claiming.exists()
            && entry_age_secs(&paths.dir, now) >= STALE_SLOT_SECS;
        let invalid_meta = meta_exists && {
            let meta_ok = PoolMeta::load(&paths.meta).is_ok_and(|meta| {
                meta.generation == golden.generation && meta.commit == golden.commit
            });
            !meta_ok || !slot_valid(repo, backend, slot, &golden)
        };
        if invalid_meta || stale_claiming || stale_incomplete {
            cleanup_slot(repo, backend, slot)?;
            cleaned += 1;
        }
    }
    Ok(cleaned)
}
