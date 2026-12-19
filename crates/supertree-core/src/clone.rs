use std::{
    fs,
    path::{Path, PathBuf},
};

use crate::{
    backend::Backend,
    git, local,
    lock::FileLock,
    model::{CloneMeta, Config, CreatingMeta, GoldenMeta},
    pool,
    repo::{Repo, sanitize_name, validate_name},
    task::Tasks,
    util::{Res, ensure_dir, fail, now_unix, read_paths_opt},
};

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

struct Placement {
    name: String,
    branch: String,
    wt: PathBuf,
    mount: PathBuf,
    state: PathBuf,
    admin: String,
}

impl Placement {
    fn new(repo: &Repo, name: String, branch: &str) -> Self {
        let admin = repo.admin_name(&name);
        let wt = repo.clone_worktree(&name);
        let mount = repo.clone_mount(&name);
        let state = repo.clone_dir(&name);
        Self { name, branch: branch.to_string(), wt, mount, state, admin }
    }
}

struct PreparedClone {
    cold: bool,
    golden_generation: u32,
    golden_commit: String,
    branch_created_head: Option<String>,
    target_commit: String,
    needs_reset: bool,
    copy_paths: Vec<String>,
    _creating_lock: FileLock,
}

struct PreparedFork {
    branch_head: String,
    source_commit: String,
    source_generation: u32,
    _creating_lock: FileLock,
}

fn rollback_branch(repo: &Repo, p: &Placement, branch_created_head: Option<&str>) -> bool {
    let cleaned = match branch_created_head {
        Some(head) => git::delete_created_branch(&repo.main_root, &p.branch, head).is_ok(),
        None => true,
    };
    if cleaned {
        let _ = fs::remove_dir_all(&p.state);
    }
    cleaned
}

fn cleanup_prepared(
    repo: &Repo,
    backend: &dyn Backend,
    p: &Placement,
    branch_created_head: Option<&str>,
) {
    let _ = backend.clone_abort(repo, &p.name, &p.mount, true);
    let _ = git::drop_admin(&repo.common_dir, &p.admin, &p.wt);
    rollback_branch(repo, p, branch_created_head);
}

pub fn new_clone(
    repo: &Repo,
    backend: &dyn Backend,
    tasks: &dyn Tasks,
    branch: &str,
    name_arg: Option<&str>,
) -> Res<PathBuf> {
    let options = NewOptions { name: name_arg.map(str::to_string), ..Default::default() };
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
    crate::ensure!(!branch.is_empty(), "branch must not be empty");
    let name = options.name.clone().unwrap_or_else(|| sanitize_name(branch));
    validate_name(&name)?;
    let p = Placement::new(repo, name, branch);
    let setup = {
        let _lock = repo.lock()?;
        prepare_clone(repo, backend, &p, options)?
    };
    if let Err(error) = finish_clone(repo, backend, &setup, &p) {
        cleanup_prepared(repo, backend, &p, setup.branch_created_head.as_deref());
        return Err(error);
    }
    drop(setup);
    tasks.refill(repo);
    Ok(p.wt)
}

fn prepare_clone(
    repo: &Repo,
    backend: &dyn Backend,
    p: &Placement,
    options: &NewOptions,
) -> Res<PreparedClone> {
    assert!(p.state.is_absolute());
    assert!(p.mount.is_absolute());
    let config =
        Config::load(&repo.config_path()).map_err(|e| format!("{e}; run `supertree init`"))?;
    let generation = repo.current_generation()?;
    let golden = GoldenMeta::load(&repo.golden_gen_dir(generation).join("meta"))?;
    backend.ensure_volume(repo)?;
    check_new_paths(repo, &p.name, &p.state, &p.mount, &p.admin)?;
    let (target_commit, branch_create_head) =
        resolve_target(repo, &p.branch, &golden.commit, options)?;
    ensure_dir(&repo.clones_dir(), "create")?;
    ensure_dir(&repo.clone_root, "create")?;
    let mut branch_created_head: Option<String> = None;
    let result = (|| -> Res<PreparedClone> {
        fs::create_dir(&p.state).map_err(|e| format!("create {}: {e}", p.state.display()))?;
        let creating_lock = FileLock::acquire(&p.state.join("creating.lock"))?;
        if let Some(head) = branch_create_head.as_deref() {
            CreatingMeta { branch: p.branch.clone(), head: head.to_string() }
                .save(&p.state.join("creating"))?;
            git::create_branch(&repo.main_root, &p.branch, head)?;
            branch_created_head = Some(head.to_string());
        }
        fs::copy(repo.golden_gen_dir(generation).join("index"), p.state.join("index"))
            .map_err(|e| format!("copy index snapshot: {e}"))?;
        let claimed = pool::try_claim(repo, backend, &config, &golden, &p.name, &p.mount)?;
        if !claimed {
            backend.clone_create_cold(repo, generation, &p.name, &p.mount)?;
        }
        Ok(PreparedClone {
            cold: !claimed,
            golden_generation: generation,
            golden_commit: golden.commit.clone(),
            branch_created_head: branch_created_head.clone(),
            needs_reset: target_commit != golden.commit,
            target_commit,
            copy_paths: config.copy_paths.clone(),
            _creating_lock: creating_lock,
        })
    })();
    if result.is_err() {
        rollback_branch(repo, p, branch_created_head.as_deref());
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
        crate::ensure!(options.base.is_none(), "--base cannot be combined with --existing");
        let Some(commit) = git::branch_head(&repo.main_root, branch) else {
            return fail(format!("branch `{branch}` does not exist; omit --existing to create it"));
        };
        crate::ensure!(
            !git::worktree_branches(&repo.main_root)?
                .iter()
                .any(|checked_out| checked_out == branch),
            "branch `{branch}` is already checked out in another worktree"
        );
        return Ok((commit, None));
    }
    let target = match options.base.as_deref() {
        Some(base) => git::verify_commit(&repo.main_root, base)?,
        None => golden_commit.to_string(),
    };
    crate::ensure!(
        git::branch_head(&repo.main_root, branch).is_none(),
        "branch `{branch}` already exists"
    );
    Ok((target.clone(), Some(target)))
}

fn check_new_paths(
    repo: &Repo,
    name: &str,
    state: &Path,
    mount: &Path,
    admin_name: &str,
) -> Res<()> {
    crate::ensure!(!state.exists(), "clone `{name}` already exists");
    crate::ensure!(!mount.exists(), "{} already exists", mount.display());
    let admin_dir = repo.admin_dir(admin_name);
    crate::ensure!(
        !admin_dir.exists(),
        "worktree registration {} already exists",
        admin_dir.display()
    );
    Ok(())
}

fn finish_clone(
    repo: &Repo,
    backend: &dyn Backend,
    setup: &PreparedClone,
    p: &Placement,
) -> Res<()> {
    assert!(p.wt.is_absolute());
    if setup.cold {
        backend.clone_activate(repo, &p.name, &p.mount)?;
    }
    let head = format!("ref: refs/heads/{}\n", p.branch);
    let reason = format!("supertree clone: remove it with `supertree rm {}`", p.name);
    git::register_worktree(
        &repo.common_dir,
        &p.admin,
        &p.wt,
        &head,
        &p.state.join("index"),
        &reason,
    )?;
    if setup.needs_reset {
        git::reset_hard(&p.wt, &setup.target_commit)?;
    }
    local::copy_local_files(repo, &setup.copy_paths, &p.wt)?;
    CloneMeta {
        name: p.name.clone(),
        branch: p.branch.clone(),
        mount: p.mount.to_string_lossy().into_owned(),
        path: p.wt.to_string_lossy().into_owned(),
        commit: setup.golden_commit.clone(),
        generation: setup.golden_generation,
        created_at: now_unix(),
    }
    .save(&p.state.join("meta"))
}

pub fn fork_clone(
    repo: &Repo,
    backend: &dyn Backend,
    source_name: &str,
    branch: &str,
    name_arg: Option<&str>,
) -> Res<PathBuf> {
    repo.ensure_state()?;
    crate::ensure!(!branch.is_empty(), "branch must not be empty");
    let name = name_arg.map(str::to_string).unwrap_or_else(|| sanitize_name(branch));
    validate_name(&name)?;
    crate::ensure!(source_name != name, "fork target name must differ from the source clone");
    let p = Placement::new(repo, name, branch);
    let setup = {
        let _lock = repo.lock()?;
        prepare_fork(repo, backend, source_name, &p)?
    };
    if let Err(error) = finish_fork(repo, backend, &setup, &p) {
        cleanup_prepared(repo, backend, &p, Some(&setup.branch_head));
        return Err(error);
    }
    Ok(p.wt)
}

fn prepare_fork(
    repo: &Repo,
    backend: &dyn Backend,
    source_name: &str,
    p: &Placement,
) -> Res<PreparedFork> {
    assert!(p.state.is_absolute());
    assert!(p.mount.is_absolute());
    let source_state = repo.clone_dir(source_name);
    let source_meta = CloneMeta::load(&source_state.join("meta"))
        .map_err(|_| format!("no clone named `{source_name}`"))?;
    let source_mount = PathBuf::from(&source_meta.mount);
    let source_wt = PathBuf::from(&source_meta.path);
    backend.ensure_volume(repo)?;
    crate::ensure!(
        backend.clone_attached(repo, source_name, &source_mount),
        "source clone `{source_name}` is not mounted; run `supertree mount {source_name}` first"
    );
    check_new_paths(repo, &p.name, &p.state, &p.mount, &p.admin)?;
    let source_admin = repo.admin_dir(&repo.admin_name(source_name));
    crate::ensure!(
        git::admin_matches(&source_admin, &source_wt),
        "source worktree registration {} does not match clone `{source_name}`",
        source_admin.display()
    );
    let source_index = source_admin.join("index");
    crate::ensure!(source_index.is_file(), "source clone `{source_name}` has no Git index to fork");
    let branch_head = git::head_commit(&source_wt)?;
    crate::ensure!(
        git::branch_head(&repo.main_root, &p.branch).is_none(),
        "branch `{}` already exists",
        p.branch
    );
    ensure_dir(&repo.clones_dir(), "create")?;
    ensure_dir(&repo.clone_root, "create")?;
    let mut branch_created_head: Option<String> = None;
    let result = (|| -> Res<PreparedFork> {
        fs::create_dir(&p.state).map_err(|e| format!("create {}: {e}", p.state.display()))?;
        let creating_lock = FileLock::acquire(&p.state.join("creating.lock"))?;
        CreatingMeta { branch: p.branch.clone(), head: branch_head.clone() }
            .save(&p.state.join("creating"))?;
        git::create_branch(&repo.main_root, &p.branch, &branch_head)?;
        branch_created_head = Some(branch_head.clone());
        fs::copy(&source_index, p.state.join("index"))
            .map_err(|e| format!("copy source index: {e}"))?;
        backend.clone_fork(repo, source_name, &source_mount, &p.name, &p.mount)?;
        Ok(PreparedFork {
            branch_head: branch_head.clone(),
            source_commit: source_meta.commit.clone(),
            source_generation: source_meta.generation,
            _creating_lock: creating_lock,
        })
    })();
    if result.is_err() {
        rollback_branch(repo, p, branch_created_head.as_deref());
    }
    result
}

fn finish_fork(repo: &Repo, backend: &dyn Backend, setup: &PreparedFork, p: &Placement) -> Res<()> {
    assert!(p.wt.is_absolute());
    backend.clone_activate(repo, &p.name, &p.mount)?;
    let head = format!("ref: refs/heads/{}\n", p.branch);
    let reason = format!("supertree clone: remove it with `supertree rm {}`", p.name);
    git::register_worktree(
        &repo.common_dir,
        &p.admin,
        &p.wt,
        &head,
        &p.state.join("index"),
        &reason,
    )?;
    CloneMeta {
        name: p.name.clone(),
        branch: p.branch.clone(),
        mount: p.mount.to_string_lossy().into_owned(),
        path: p.wt.to_string_lossy().into_owned(),
        commit: setup.source_commit.clone(),
        generation: setup.source_generation,
        created_at: now_unix(),
    }
    .save(&p.state.join("meta"))
}

pub fn list(repo: &Repo, backend: &dyn Backend) -> Res<Vec<CloneInfo>> {
    let mut infos = Vec::new();
    for path in read_paths_opt(&repo.clones_dir())? {
        let meta_path = path.join("meta");
        if !meta_path.is_file() {
            continue;
        }
        let meta = CloneMeta::load(&meta_path)?;
        let mounted = backend.clone_attached(repo, &meta.name, Path::new(&meta.mount));
        infos.push(CloneInfo { meta, mounted });
    }
    infos.sort_by(|a, b| a.meta.name.cmp(&b.meta.name));
    Ok(infos)
}

fn max_width(items: impl Iterator<Item = usize>, min: usize) -> usize {
    items.chain(std::iter::once(min)).max().unwrap_or(min)
}

pub fn print_list(infos: &[CloneInfo]) {
    let name_width = max_width(infos.iter().map(|info| info.meta.name.len()), 4);
    let branch_width = max_width(infos.iter().map(|info| info.meta.branch.len()), 6);
    println!("{:name_width$}  {:branch_width$}  {:<8}  PATH", "NAME", "BRANCH", "STATE");
    for info in infos {
        let state = if info.mounted { "mounted" } else { "detached" };
        println!(
            "{:name_width$}  {:branch_width$}  {:<8}  {}",
            info.meta.name, info.meta.branch, state, info.meta.path
        );
    }
}

pub struct UsageInfo {
    pub name: String,
    pub branch: String,
    pub bytes: u64,
    pub mounted: bool,
    pub path: String,
}

pub fn usage(repo: &Repo, backend: &dyn Backend) -> Res<Vec<UsageInfo>> {
    Ok(list(repo, backend)?
        .into_iter()
        .map(|info| UsageInfo {
            bytes: backend.clone_bytes(repo, &info.meta.name, Path::new(&info.meta.mount)),
            name: info.meta.name.clone(),
            branch: info.meta.branch.clone(),
            mounted: info.mounted,
            path: info.meta.path.clone(),
        })
        .collect())
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes;
    let mut unit = 0u8;
    while value >= 1024 && unit < 4 {
        value /= 1024;
        unit += 1;
    }
    format!("{value} {}", UNITS[usize::from(unit)])
}

pub fn print_usage(usage: &[UsageInfo]) {
    let name_width = max_width(usage.iter().map(|item| item.name.len()), 4);
    let branch_width = max_width(usage.iter().map(|item| item.branch.len()), 6);
    let size_width = max_width(usage.iter().map(|item| human_bytes(item.bytes).len()), 7);
    println!(
        "{:name_width$}  {:branch_width$}  {:size_width$}  {:<8}  PATH",
        "NAME", "BRANCH", "STORAGE", "STATE"
    );
    let mut total = 0u64;
    for item in usage {
        total = total.saturating_add(item.bytes);
        let state = if item.mounted { "mounted" } else { "detached" };
        println!(
            "{:name_width$}  {:branch_width$}  {:size_width$}  {:<8}  {}",
            item.name,
            item.branch,
            human_bytes(item.bytes),
            state,
            item.path
        );
    }
    println!("total: {}", human_bytes(total));
}

pub fn mount(repo: &Repo, backend: &dyn Backend, name: Option<&str>) -> Res<()> {
    backend.ensure_volume(repo)?;
    let names: Vec<String> = match name {
        Some(name) => vec![name.to_string()],
        None => list(repo, backend)?.into_iter().map(|info| info.meta.name).collect(),
    };
    for name in names {
        let state_clone = repo.clone_dir(&name);
        let meta = CloneMeta::load(&state_clone.join("meta"))
            .map_err(|_| format!("no clone named `{name}`"))?;
        backend.clone_mount(repo, &name, Path::new(&meta.mount))?;
    }
    Ok(())
}

fn creating_in_progress(state_clone: &Path) -> Res<bool> {
    let lock_path = state_clone.join("creating.lock");
    if !lock_path.exists() {
        return Ok(false);
    }
    Ok(FileLock::try_acquire_existing_wait(&lock_path, 0)?.is_none())
}

pub fn cleanup_stale(repo: &Repo, backend: &dyn Backend) -> Res<u32> {
    repo.ensure_state()?;
    let _repo_lock = repo.lock()?;
    backend.ensure_volume(repo)?;
    let mut cleaned = 0;
    let mut names = Vec::new();
    for path in read_paths_opt(&repo.clones_dir()).unwrap_or_default() {
        if !path.is_dir() || path.join("meta").is_file() {
            continue;
        }
        let name =
            path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        if validate_name(&name).is_ok() {
            names.push(name);
        }
    }
    for name in names {
        let state_clone = repo.clone_dir(&name);
        if !state_clone.is_dir() || creating_in_progress(&state_clone)? {
            continue;
        }
        let wt = repo.clone_worktree(&name);
        let mount = repo.clone_mount(&name);
        let creating = CreatingMeta::load(&state_clone.join("creating")).ok();
        let _ = git::drop_admin(&repo.common_dir, &repo.admin_name(&name), &wt);
        let _ = backend.clone_abort(repo, &name, &mount, true);
        let _ = backend.checkpoint_cleanup_clone(repo, &name);
        if let Some(meta) = creating
            && git::delete_created_branch(&repo.main_root, &meta.branch, &meta.head).is_err()
        {
            continue;
        }
        let _ = fs::remove_dir_all(&state_clone);
        cleaned += 1;
    }
    let worktrees = repo.common_dir.join("worktrees");
    let mut admin_paths = read_paths_opt(&worktrees).unwrap_or_default();
    admin_paths.sort();
    for admin in admin_paths {
        if !admin.is_dir() {
            continue;
        }
        let admin_name =
            admin.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        let Some(clone_name) = admin_name.strip_prefix("supertree-") else { continue };
        if validate_name(clone_name).is_err() {
            continue;
        }
        let state_clone = repo.clone_dir(clone_name);
        if state_clone.join("meta").is_file()
            || (state_clone.is_dir() && creating_in_progress(&state_clone)?)
        {
            continue;
        }
        let wt = repo.clone_worktree(clone_name);
        if !git::admin_matches(&admin, &wt) {
            continue;
        }
        let ours =
            git::admin_gitdir(&admin).is_some_and(|gitdir| gitdir.starts_with(&repo.clone_root));
        if ours {
            fs::remove_dir_all(&admin).map_err(|e| format!("remove {}: {e}", admin.display()))?;
            let _ = backend.checkpoint_cleanup_clone(repo, clone_name);
            cleaned += 1;
        }
    }
    Ok(cleaned)
}
