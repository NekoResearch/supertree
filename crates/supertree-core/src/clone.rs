use std::fs;
use std::path::{Path, PathBuf};

use crate::backend::Backend;
use crate::git;
use crate::local;
use crate::model::{CloneMeta, Config, GoldenMeta};
use crate::pool;
use crate::repo::{Repo, sanitize_name, validate_name};
use crate::task::Tasks;
use crate::util::{Res, fail, now_unix};

pub struct CloneInfo {
    pub meta: CloneMeta,
    pub mounted: bool,
}

#[derive(Default)]
pub struct NewOptions {
    pub name: Option<String>,
    pub base: Option<String>,
    pub existing: bool,
}

struct PreparedClone {
    cold: bool,
    golden_generation: u32,
    golden_commit: String,
    branch_created_head: Option<String>,
    target_commit: String,
    needs_reset: bool,
    copy_paths: Vec<String>,
}

struct PreparedFork {
    name: String,
    branch: String,
    branch_head: String,
    source_commit: String,
    source_generation: u32,
}

pub fn new_clone(
    repo: &Repo,
    backend: &dyn Backend,
    tasks: &dyn Tasks,
    branch: &str,
    name_arg: Option<&str>,
) -> Res<PathBuf> {
    let options = NewOptions {
        name: name_arg.map(str::to_string),
        ..Default::default()
    };
    new_clone_with(repo, backend, tasks, branch, &options)
}

pub fn new_clone_with(
    repo: &Repo,
    backend: &dyn Backend,
    tasks: &dyn Tasks,
    branch: &str,
    options: &NewOptions,
) -> Res<PathBuf> {
    repo.ensure_state()?;
    if branch.is_empty() {
        return fail("branch must not be empty");
    }
    let name = match options.name.as_deref() {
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
        prepare_clone(
            repo,
            backend,
            branch,
            &name,
            &admin_name,
            &state_clone,
            &mount,
            options,
        )?
    };
    if let Err(error) = finish_clone(
        repo,
        backend,
        &setup,
        branch,
        &name,
        &admin_name,
        &wt,
        &mount,
        &state_clone,
    ) {
        cleanup_prepared(
            repo,
            backend,
            &name,
            branch,
            &admin_name,
            &wt,
            &mount,
            &state_clone,
            setup.branch_created_head.as_deref(),
        );
        return Err(error);
    }
    tasks.refill(repo);
    Ok(wt)
}

#[allow(clippy::too_many_arguments)]
fn cleanup_prepared(
    repo: &Repo,
    backend: &dyn Backend,
    name: &str,
    branch: &str,
    admin_name: &str,
    wt: &Path,
    mount: &Path,
    state_clone: &Path,
    branch_created_head: Option<&str>,
) {
    let _ = backend.clone_abort(repo, name, mount, true);
    let _ = git::drop_admin(&repo.common_dir, admin_name, wt);
    let _ = fs::remove_dir_all(state_clone);
    if let Some(head) = branch_created_head {
        git::delete_created_branch(&repo.main_root, branch, head);
    }
}

#[allow(clippy::too_many_arguments)]
fn prepare_clone(
    repo: &Repo,
    backend: &dyn Backend,
    branch: &str,
    name: &str,
    admin_name: &str,
    state_clone: &Path,
    mount: &Path,
    options: &NewOptions,
) -> Res<PreparedClone> {
    assert!(state_clone.is_absolute());
    assert!(mount.is_absolute());
    let config =
        Config::load(&repo.config_path()).map_err(|e| format!("{e}; run `supertree init`"))?;
    let generation = repo.current_generation()?;
    let golden = GoldenMeta::load(&repo.golden_gen_dir(generation).join("meta"))?;
    backend.ensure_volume(repo)?;
    check_new_paths(repo, name, state_clone, mount, admin_name)?;
    let (target_commit, branch_created_head) =
        resolve_target(repo, branch, &golden.commit, options)?;
    fs::create_dir_all(repo.clones_dir())
        .map_err(|e| format!("create {}: {e}", repo.clones_dir().display()))?;
    fs::create_dir_all(&repo.clone_root)
        .map_err(|e| format!("create {}: {e}", repo.clone_root.display()))?;
    let result = (|| -> Res<PreparedClone> {
        fs::create_dir(state_clone)
            .map_err(|e| format!("create {}: {e}", state_clone.display()))?;
        let snapshot = repo.golden_gen_dir(generation).join("index");
        fs::copy(&snapshot, state_clone.join("index"))
            .map_err(|e| format!("copy index snapshot: {e}"))?;
        let claimed = pool::try_claim(repo, backend, &config, &golden, name, mount)?;
        if !claimed {
            backend.clone_create_cold(repo, generation, name, mount)?;
        }
        Ok(PreparedClone {
            cold: !claimed,
            golden_generation: generation,
            golden_commit: golden.commit.clone(),
            branch_created_head: branch_created_head.clone(),
            needs_reset: target_commit != golden.commit,
            target_commit,
            copy_paths: config.copy_paths.clone(),
        })
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(state_clone);
        if let Some(head) = branch_created_head {
            git::delete_created_branch(&repo.main_root, branch, &head);
        }
    }
    result
}

fn resolve_target(
    repo: &Repo,
    branch: &str,
    golden_commit: &str,
    options: &NewOptions,
) -> Res<(String, Option<String>)> {
    if options.existing {
        if options.base.is_some() {
            return fail("--base cannot be combined with --existing");
        }
        let Some(commit) = git::branch_head(&repo.main_root, branch) else {
            return fail(format!(
                "branch `{branch}` does not exist; omit --existing to create it"
            ));
        };
        let branches = git::worktree_branches(&repo.main_root)?;
        if branches.iter().any(|checked_out| checked_out == branch) {
            return fail(format!(
                "branch `{branch}` is already checked out in another worktree"
            ));
        }
        Ok((commit, None))
    } else {
        let target = match options.base.as_deref() {
            Some(base) => git::verify_commit(&repo.main_root, base)?,
            None => golden_commit.to_string(),
        };
        git::create_branch(&repo.main_root, branch, &target)?;
        Ok((target.clone(), Some(target)))
    }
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
    backend: &dyn Backend,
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
        backend.clone_activate(repo, name, mount)?;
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
    if setup.needs_reset {
        git::reset_hard(wt, &setup.target_commit)?;
    }
    local::copy_local_files(repo, &setup.copy_paths, wt)?;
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

pub fn fork_clone(
    repo: &Repo,
    backend: &dyn Backend,
    source_name: &str,
    branch: &str,
    name_arg: Option<&str>,
) -> Res<PathBuf> {
    repo.ensure_state()?;
    if branch.is_empty() {
        return fail("branch must not be empty");
    }
    let name = match name_arg {
        Some(name) => name.to_string(),
        None => sanitize_name(branch),
    };
    validate_name(&name)?;
    if source_name == name {
        return fail("fork target name must differ from the source clone");
    }
    let wt = repo.clone_worktree(&name);
    let mount = repo.clone_mount(&name);
    let state_clone = repo.clone_dir(&name);
    let admin_name = repo.admin_name(&name);
    let setup = {
        let _lock = repo.lock()?;
        prepare_fork(
            repo,
            backend,
            source_name,
            branch,
            &name,
            &admin_name,
            &state_clone,
            &mount,
        )?
    };
    if let Err(error) = finish_fork(
        repo,
        backend,
        &setup,
        &name,
        &admin_name,
        &wt,
        &mount,
        &state_clone,
    ) {
        cleanup_prepared(
            repo,
            backend,
            &name,
            branch,
            &admin_name,
            &wt,
            &mount,
            &state_clone,
            Some(&setup.branch_head),
        );
        return Err(error);
    }
    Ok(wt)
}

#[allow(clippy::too_many_arguments)]
fn prepare_fork(
    repo: &Repo,
    backend: &dyn Backend,
    source_name: &str,
    branch: &str,
    name: &str,
    admin_name: &str,
    state_clone: &Path,
    mount: &Path,
) -> Res<PreparedFork> {
    assert!(state_clone.is_absolute());
    assert!(mount.is_absolute());
    let source_state = repo.clone_dir(source_name);
    let source_meta = CloneMeta::load(&source_state.join("meta"))
        .map_err(|_| format!("no clone named `{source_name}`"))?;
    let source_mount = PathBuf::from(&source_meta.mount);
    let source_wt = PathBuf::from(&source_meta.path);
    backend.ensure_volume(repo)?;
    if !backend.clone_attached(repo, source_name, &source_mount) {
        return fail(format!(
            "source clone `{source_name}` is not mounted; run `supertree mount {source_name}` first"
        ));
    }
    check_new_paths(repo, name, state_clone, mount, admin_name)?;
    let source_admin = repo.admin_dir(&repo.admin_name(source_name));
    if !git::admin_matches(&source_admin, &source_wt) {
        return fail(format!(
            "source worktree registration {} does not match clone `{source_name}`",
            source_admin.display()
        ));
    }
    let source_index = source_admin.join("index");
    if !source_index.is_file() {
        return fail(format!(
            "source clone `{source_name}` has no Git index to fork"
        ));
    }
    let branch_head = git::head_commit(&source_wt)?;
    git::create_branch(&repo.main_root, branch, &branch_head)?;
    fs::create_dir_all(repo.clones_dir())
        .map_err(|e| format!("create {}: {e}", repo.clones_dir().display()))?;
    fs::create_dir_all(&repo.clone_root)
        .map_err(|e| format!("create {}: {e}", repo.clone_root.display()))?;
    let result = (|| -> Res<PreparedFork> {
        fs::create_dir(state_clone)
            .map_err(|e| format!("create {}: {e}", state_clone.display()))?;
        fs::copy(&source_index, state_clone.join("index"))
            .map_err(|e| format!("copy source index: {e}"))?;
        backend.clone_fork(repo, source_name, &source_mount, name, mount)?;
        Ok(PreparedFork {
            name: name.to_string(),
            branch: branch.to_string(),
            branch_head: branch_head.clone(),
            source_commit: source_meta.commit.clone(),
            source_generation: source_meta.generation,
        })
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(state_clone);
        git::delete_created_branch(&repo.main_root, branch, &branch_head);
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn finish_fork(
    repo: &Repo,
    backend: &dyn Backend,
    setup: &PreparedFork,
    name: &str,
    admin_name: &str,
    wt: &Path,
    mount: &Path,
    state_clone: &Path,
) -> Res<()> {
    assert!(wt.is_absolute());
    backend.clone_activate(repo, name, mount)?;
    let index_source = state_clone.join("index");
    let head = format!("ref: refs/heads/{}\n", setup.branch);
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
        name: setup.name.clone(),
        branch: setup.branch.clone(),
        mount: mount.to_string_lossy().into_owned(),
        path: wt.to_string_lossy().into_owned(),
        commit: setup.source_commit.clone(),
        generation: setup.source_generation,
        created_at: now_unix(),
    };
    meta.save(&state_clone.join("meta"))
}

pub fn list(repo: &Repo, backend: &dyn Backend) -> Res<Vec<CloneInfo>> {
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
        let mount = Path::new(&meta.mount);
        let mounted = backend.clone_attached(repo, &meta.name, mount);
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

pub fn mount(repo: &Repo, backend: &dyn Backend, name: Option<&str>) -> Res<()> {
    backend.ensure_volume(repo)?;
    let names: Vec<String> = match name {
        Some(name) => vec![name.to_string()],
        None => list(repo, backend)?
            .into_iter()
            .map(|info| info.meta.name)
            .collect(),
    };
    for name in names {
        mount_one(repo, backend, &name)?;
    }
    Ok(())
}

fn mount_one(repo: &Repo, backend: &dyn Backend, name: &str) -> Res<()> {
    let state_clone = repo.clone_dir(name);
    let meta = CloneMeta::load(&state_clone.join("meta"))
        .map_err(|_| format!("no clone named `{name}`"))?;
    let mount_path = PathBuf::from(&meta.mount);
    backend.clone_mount(repo, name, &mount_path)
}
