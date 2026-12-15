use std::fs;
use std::path::{Path, PathBuf};

use crate::git;
use crate::image;
use crate::model::{CloneMeta, Config, GoldenMeta};
use crate::pool;
use crate::repo::{Repo, sanitize_name, validate_name};
use crate::util::{Res, fail, now_unix};

pub struct CloneInfo {
    pub meta: CloneMeta,
    pub mounted: bool,
}

struct PreparedClone {
    cold: bool,
    golden_generation: u32,
    golden_commit: String,
}

pub fn new_clone(repo: &Repo, branch: &str, name_arg: Option<&str>) -> Res<PathBuf> {
    repo.ensure_state()?;
    if branch.is_empty() {
        return fail("branch must not be empty");
    }
    let name = match name_arg {
        Some(name) => name.to_string(),
        None => sanitize_name(branch),
    };
    validate_name(&name)?;
    let wt = repo.clone_worktree(&name);
    let mount = repo.clone_mount(&name);
    let state_clone = repo.clone_dir(&name);
    let admin_name = repo.admin_name(&name);
    let setup = {
        let _lock = repo.lock()?;
        prepare_clone(repo, branch, &name, &admin_name, &state_clone, &mount)?
    };
    if let Err(error) = finish_clone(
        repo,
        &setup,
        branch,
        &name,
        &admin_name,
        &wt,
        &mount,
        &state_clone,
    ) {
        let _ = image::detach(&mount, true);
        let _ = fs::remove_dir_all(&mount);
        let _ = git::drop_admin(&repo.common_dir, &admin_name, &wt);
        let _ = fs::remove_dir_all(&state_clone);
        git::delete_created_branch(&repo.main_root, branch, &setup.golden_commit);
        return Err(error);
    }
    pool::spawn_refill(repo);
    Ok(wt)
}

fn prepare_clone(
    repo: &Repo,
    branch: &str,
    name: &str,
    admin_name: &str,
    state_clone: &Path,
    mount: &Path,
) -> Res<PreparedClone> {
    assert!(state_clone.is_absolute());
    assert!(mount.is_absolute());
    let config =
        Config::load(&repo.config_path()).map_err(|e| format!("{e}; run `supertree init`"))?;
    let generation = repo.current_generation()?;
    let golden = GoldenMeta::load(&repo.golden_gen_dir(generation).join("meta"))?;
    check_new_paths(repo, name, state_clone, mount, admin_name)?;
    fs::create_dir_all(repo.clones_dir())
        .map_err(|e| format!("create {}: {e}", repo.clones_dir().display()))?;
    fs::create_dir_all(&repo.clone_root)
        .map_err(|e| format!("create {}: {e}", repo.clone_root.display()))?;
    git::create_branch(&repo.main_root, branch, &golden.commit)?;
    let result = (|| -> Res<PreparedClone> {
        fs::create_dir(state_clone)
            .map_err(|e| format!("create {}: {e}", state_clone.display()))?;
        let snapshot = repo.golden_gen_dir(generation).join("index");
        fs::copy(&snapshot, state_clone.join("index"))
            .map_err(|e| format!("copy index snapshot: {e}"))?;
        let target_image = state_clone.join("image.sparseimage");
        let claimed = pool::try_claim(repo, &config, &golden, &target_image, mount)?;
        if !claimed {
            image::clone_image(&repo.golden_image(generation), &target_image)?;
        }
        Ok(PreparedClone {
            cold: !claimed,
            golden_generation: generation,
            golden_commit: golden.commit.clone(),
        })
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(state_clone);
        git::delete_created_branch(&repo.main_root, branch, &golden.commit);
    }
    result
}

fn check_new_paths(
    repo: &Repo,
    name: &str,
    state_clone: &Path,
    mount: &Path,
    admin_name: &str,
) -> Res<()> {
    if state_clone.exists() {
        return fail(format!("clone `{name}` already exists"));
    }
    if mount.exists() {
        return fail(format!("{} already exists", mount.display()));
    }
    let admin_dir = repo.admin_dir(admin_name);
    if admin_dir.exists() {
        return fail(format!(
            "worktree registration {} already exists",
            admin_dir.display()
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn finish_clone(
    repo: &Repo,
    setup: &PreparedClone,
    branch: &str,
    name: &str,
    admin_name: &str,
    wt: &Path,
    mount: &Path,
    state_clone: &Path,
) -> Res<()> {
    assert!(wt.is_absolute());
    if setup.cold {
        let image_path = state_clone.join("image.sparseimage");
        image::attach(&image_path, mount)?;
        image::write_never_index(mount)?;
    }
    let index_source = state_clone.join("index");
    let head = format!("ref: refs/heads/{branch}\n");
    let reason = format!("supertree clone: remove it with `supertree rm {name}`");
    git::register_worktree(
        &repo.common_dir,
        admin_name,
        wt,
        &head,
        &index_source,
        &reason,
    )?;
    let meta = CloneMeta {
        name: name.to_string(),
        branch: branch.to_string(),
        mount: mount.to_string_lossy().into_owned(),
        path: wt.to_string_lossy().into_owned(),
        commit: setup.golden_commit.clone(),
        generation: setup.golden_generation,
        created_at: now_unix(),
    };
    meta.save(&state_clone.join("meta"))
}

pub fn list(repo: &Repo) -> Res<Vec<CloneInfo>> {
    let dir = repo.clones_dir();
    let mut infos = Vec::new();
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(infos),
        Err(e) => return fail(format!("read {}: {e}", dir.display())),
    };
    for entry in entries.flatten() {
        let meta_path = entry.path().join("meta");
        if !meta_path.is_file() {
            continue;
        }
        let meta = CloneMeta::load(&meta_path)?;
        let mounted = image::is_mounted(Path::new(&meta.mount));
        infos.push(CloneInfo { meta, mounted });
    }
    infos.sort_by(|a, b| a.meta.name.cmp(&b.meta.name));
    Ok(infos)
}

pub fn print_list(infos: &[CloneInfo]) {
    let name_width = infos
        .iter()
        .map(|info| info.meta.name.len())
        .chain(std::iter::once(4))
        .max()
        .unwrap_or(4);
    let branch_width = infos
        .iter()
        .map(|info| info.meta.branch.len())
        .chain(std::iter::once(6))
        .max()
        .unwrap_or(6);
    println!(
        "{:name_width$}  {:branch_width$}  {:<8}  PATH",
        "NAME", "BRANCH", "STATE"
    );
    for info in infos {
        let state = if info.mounted { "mounted" } else { "detached" };
        println!(
            "{:name_width$}  {:branch_width$}  {:<8}  {}",
            info.meta.name, info.meta.branch, state, info.meta.path
        );
    }
}

pub fn mount(repo: &Repo, name: Option<&str>) -> Res<()> {
    let names: Vec<String> = match name {
        Some(name) => vec![name.to_string()],
        None => list(repo)?.into_iter().map(|info| info.meta.name).collect(),
    };
    for name in names {
        mount_one(repo, &name)?;
    }
    Ok(())
}

fn mount_one(repo: &Repo, name: &str) -> Res<()> {
    let state_clone = repo.clone_dir(name);
    let meta = CloneMeta::load(&state_clone.join("meta"))
        .map_err(|_| format!("no clone named `{name}`"))?;
    let mount_path = PathBuf::from(&meta.mount);
    if image::is_mounted(&mount_path) {
        return Ok(());
    }
    let image_path = state_clone.join("image.sparseimage");
    image::attach(&image_path, &mount_path)?;
    image::write_never_index(&mount_path)
}
