use std::fs;
use std::path::{Path, PathBuf};

use crate::image;
use crate::lock::FileLock;
use crate::model::{Config, GoldenMeta, PoolMeta};
use crate::repo::Repo;
use crate::util::{Res, fail};

struct Slot {
    dir: PathBuf,
    image: PathBuf,
    meta: PathBuf,
    mount: PathBuf,
}

fn slot_paths(repo: &Repo, slot: u32) -> Slot {
    assert!(slot >= 1);
    let dir = repo.pool_dir().join(format!("slot-{slot}"));
    Slot {
        image: dir.join("image.sparseimage"),
        meta: dir.join("meta"),
        dir,
        mount: repo.clone_root.join(format!(".supertree-pool-{slot}")),
    }
}

pub fn fill_blocking(repo: &Repo, config: &Config, golden: &GoldenMeta) -> Res<()> {
    repo.ensure_state()?;
    fs::create_dir_all(repo.pool_dir())
        .map_err(|e| format!("create pool dir {}: {e}", repo.pool_dir().display()))?;
    let _lock = FileLock::acquire(&repo.pool_lock_path())?;
    fill_locked(repo, config, golden)
}

pub fn refill_try(repo: &Repo) -> Res<()> {
    repo.ensure_state()?;
    fs::create_dir_all(repo.pool_dir())
        .map_err(|e| format!("create pool dir {}: {e}", repo.pool_dir().display()))?;
    let Some(_lock) = FileLock::try_acquire(&repo.pool_lock_path())? else {
        return Ok(());
    };
    let config = Config::load(&repo.config_path())?;
    let generation = repo.current_generation()?;
    let golden = GoldenMeta::load(&repo.golden_gen_dir(generation).join("meta"))?;
    fill_locked(repo, &config, &golden)
}

fn fill_locked(repo: &Repo, config: &Config, golden: &GoldenMeta) -> Res<()> {
    assert!(config.pool_depth >= 1);
    fs::create_dir_all(&repo.clone_root)
        .map_err(|e| format!("create clone root {}: {e}", repo.clone_root.display()))?;
    for slot in 1..=config.pool_depth {
        if slot_valid(repo, slot, golden) {
            continue;
        }
        let paths = slot_paths(repo, slot);
        if paths.dir.join("claiming").exists() {
            continue;
        }
        cleanup_slot(repo, slot)?;
        create_slot(repo, slot, golden)?;
    }
    Ok(())
}

fn slot_valid(repo: &Repo, slot: u32, golden: &GoldenMeta) -> bool {
    let paths = slot_paths(repo, slot);
    let Ok(meta) = PoolMeta::load(&paths.meta) else {
        return false;
    };
    if meta.generation != golden.generation || meta.commit != golden.commit {
        return false;
    }
    paths.image.is_file() && image::is_mounted(&paths.mount)
}

fn cleanup_slot(repo: &Repo, slot: u32) -> Res<()> {
    let paths = slot_paths(repo, slot);
    if image::is_mounted(&paths.mount) {
        image::detach(&paths.mount, true)?;
    }
    if paths.mount.exists() {
        fs::remove_dir_all(&paths.mount)
            .map_err(|e| format!("remove pool mount {}: {e}", paths.mount.display()))?;
    }
    if paths.dir.exists() {
        fs::remove_dir_all(&paths.dir)
            .map_err(|e| format!("remove pool slot {}: {e}", paths.dir.display()))?;
    }
    Ok(())
}

fn create_slot(repo: &Repo, slot: u32, golden: &GoldenMeta) -> Res<()> {
    let paths = slot_paths(repo, slot);
    fs::create_dir_all(&paths.dir)
        .map_err(|e| format!("create pool slot {}: {e}", paths.dir.display()))?;
    image::clone_image(&repo.golden_image(golden.generation), &paths.image)?;
    let result = (|| -> Res<()> {
        image::attach(&paths.image, &paths.mount)?;
        image::write_never_index(&paths.mount)?;
        PoolMeta {
            generation: golden.generation,
            commit: golden.commit.clone(),
        }
        .save(&paths.meta)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = image::detach(&paths.mount, true);
        let _ = fs::remove_dir_all(&paths.dir);
        let _ = fs::remove_dir_all(&paths.mount);
    }
    result
}

pub fn try_claim(
    repo: &Repo,
    config: &Config,
    golden: &GoldenMeta,
    target_image: &Path,
    target_mount: &Path,
) -> Res<bool> {
    assert!(target_image.is_absolute());
    assert!(target_mount.is_absolute());
    for slot in 1..=config.pool_depth {
        let paths = slot_paths(repo, slot);
        if !slot_valid(repo, slot, golden) {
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
        if let Err(e) = fs::rename(&paths.image, target_image) {
            let _ = fs::remove_file(&marker);
            return fail(format!("claim pool image: {e}"));
        }
        match fs::rename(&paths.mount, target_mount) {
            Ok(()) => {
                let _ = fs::remove_dir_all(&paths.dir);
                return Ok(true);
            }
            Err(_) => {
                let _ = fs::rename(target_image, &paths.image);
                cleanup_slot(repo, slot)?;
                return Ok(false);
            }
        }
    }
    Ok(false)
}

pub fn remove_all(repo: &Repo) -> Res<()> {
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
            cleanup_slot(repo, slot)?;
        }
    }
    cleanup_pool_mounts(repo)
}

fn cleanup_pool_mounts(repo: &Repo) -> Res<()> {
    let entries = match fs::read_dir(&repo.clone_root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return fail(format!("read {}: {e}", repo.clone_root.display())),
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(".supertree-pool-") {
            continue;
        }
        let path = entry.path();
        if image::is_mounted(&path) {
            image::detach(&path, true)?;
        }
        if path.exists() {
            fs::remove_dir_all(&path)
                .map_err(|e| format!("remove pool mount {}: {e}", path.display()))?;
        }
    }
    Ok(())
}

pub fn spawn_refill(repo: &Repo) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let logs = repo.logs_dir();
    let _ = fs::create_dir_all(&logs);
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(logs.join("refill.log"));
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let mut command = Command::new(exe);
    command
        .arg("__refill")
        .current_dir(&repo.main_root)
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
