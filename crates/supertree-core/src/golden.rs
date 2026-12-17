use std::env;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::backend::Backend;
use crate::git;
use crate::local;
use crate::model::{
    Config, GoldenMeta, TRASH_KEEP_DAYS_DEFAULT, validate_copy_paths, validate_pool_depth,
    validate_trash_keep_days, validate_warm_steps,
};
use crate::pool;
use crate::repo::Repo;
use crate::util::{Res, fail, now_unix, short, validate_line};

#[derive(Default)]
pub struct BuildOptions {
    pub base: Option<String>,
    pub image_size: Option<String>,
    pub pool_depth: Option<u32>,
    pub warm_steps: Option<Vec<String>>,
    pub copy_paths: Option<Vec<String>>,
    pub trash_keep_days: Option<u32>,
    pub no_detect: bool,
}

pub fn init(repo: &Repo, backend: &dyn Backend, opts: BuildOptions) -> Res<GoldenMeta> {
    repo.ensure_state()?;
    if repo.current_path().exists() {
        return fail(format!(
            "{} is already initialized; run `supertree refresh`",
            repo.main_root.display()
        ));
    }
    let _refresh_lock = repo.refresh_lock()?;
    let result = init_inner(repo, backend, opts);
    if result.is_err() {
        let _ = backend.golden_cleanup_all(repo);
        let _ = backend.cleanup_pool_strays(repo);
        let _ = backend.teardown_volume(repo);
        let _ = fs::remove_dir_all(&repo.state_dir);
        let _ = fs::remove_dir(&repo.clone_root);
    }
    result
}

fn init_inner(repo: &Repo, backend: &dyn Backend, opts: BuildOptions) -> Res<GoldenMeta> {
    let config = init_config(repo, opts)?;
    backend.prepare_volume(repo, &config)?;
    let meta = build_golden(repo, backend, &config, 1)?;
    config.save(&repo.config_path())?;
    repo.write_generation(1)?;
    fill_pool_warn(repo, backend, &config, &meta);
    println!(
        "golden gen 1 ready at {} ({})",
        short(&meta.commit),
        meta.base
    );
    Ok(meta)
}

fn init_config(repo: &Repo, opts: BuildOptions) -> Res<Config> {
    let base = match opts.base {
        Some(base) => base,
        None => git::default_base(&repo.main_root)?,
    };
    validate_line(&base, "base")?;
    git::verify_commit(&repo.main_root, &base)?;
    let image_size = opts.image_size.unwrap_or_else(|| "300G".to_string());
    validate_line(&image_size, "image size")?;
    let pool_depth = opts.pool_depth.unwrap_or(1);
    validate_pool_depth(pool_depth)?;
    let warm_steps = match opts.warm_steps {
        Some(steps) => steps,
        None => {
            if opts.no_detect {
                Vec::new()
            } else {
                let detected = local::detect_warm_steps(repo);
                if !detected.is_empty() {
                    eprintln!("supertree: detected warm steps: {}", detected.join("; "));
                }
                detected
            }
        }
    };
    validate_warm_steps(&warm_steps)?;
    let copy_paths = opts.copy_paths.unwrap_or_default();
    validate_copy_paths(&copy_paths)?;
    let trash_keep_days = opts.trash_keep_days.unwrap_or(TRASH_KEEP_DAYS_DEFAULT);
    validate_trash_keep_days(trash_keep_days)?;
    Ok(Config {
        base,
        image_size,
        pool_depth,
        warm_steps,
        copy_paths,
        trash_keep_days,
    })
}

pub fn refresh(repo: &Repo, backend: &dyn Backend, opts: BuildOptions) -> Res<GoldenMeta> {
    repo.ensure_state()?;
    let _refresh_lock = repo.refresh_lock()?;
    let old_generation = repo.current_generation()?;
    let mut config = Config::load(&repo.config_path())?;
    apply_overrides(repo, &mut config, opts)?;
    let generation = old_generation
        .checked_add(1)
        .ok_or_else(|| "generation overflow".to_string())?;
    backend.ensure_volume(repo)?;
    let meta = build_golden(repo, backend, &config, generation)?;
    config.save(&repo.config_path())?;
    {
        let _lock = repo.lock()?;
        repo.write_generation(generation)?;
    }
    prune_golden(repo, backend, generation)?;
    fill_pool_warn(repo, backend, &config, &meta);
    println!(
        "golden gen {generation} ready at {} ({})",
        short(&meta.commit),
        meta.base
    );
    Ok(meta)
}

fn apply_overrides(repo: &Repo, config: &mut Config, opts: BuildOptions) -> Res<()> {
    if let Some(base) = opts.base {
        validate_line(&base, "base")?;
        git::verify_commit(&repo.main_root, &base)?;
        config.base = base;
    }
    if let Some(image_size) = opts.image_size {
        validate_line(&image_size, "image size")?;
        config.image_size = image_size;
    }
    if let Some(pool_depth) = opts.pool_depth {
        validate_pool_depth(pool_depth)?;
        config.pool_depth = pool_depth;
    }
    if let Some(warm_steps) = opts.warm_steps {
        validate_warm_steps(&warm_steps)?;
        config.warm_steps = warm_steps;
    }
    if let Some(copy_paths) = opts.copy_paths {
        validate_copy_paths(&copy_paths)?;
        config.copy_paths = copy_paths;
    }
    if let Some(days) = opts.trash_keep_days {
        validate_trash_keep_days(days)?;
        config.trash_keep_days = days;
    }
    Ok(())
}

fn fill_pool_warn(repo: &Repo, backend: &dyn Backend, config: &Config, meta: &GoldenMeta) {
    if let Err(error) = pool::fill_blocking(repo, backend, config, meta) {
        eprintln!("supertree: warning: pool fill failed: {error}");
    }
}

pub fn deinit(repo: &Repo, backend: &dyn Backend) -> Res<()> {
    repo.ensure_state()?;
    let _refresh_lock = repo.refresh_lock()?;
    let _lock = repo.lock()?;
    if let Ok(mut entries) = fs::read_dir(repo.trash_dir())
        && entries.next().is_some()
    {
        return fail("trash holds removed clones; run `supertree trash empty` first");
    }
    let clones = crate::clone::list(repo, backend)?;
    if !clones.is_empty() {
        return fail(format!(
            "{} clone(s) still exist; remove them first",
            clones.len()
        ));
    }
    let available = backend.volume_available(repo);
    if available {
        backend.ensure_volume(repo)?;
    }
    pool::remove_all(repo, backend)?;
    backend.golden_cleanup_all(repo)?;
    let roots = [repo.state_dir.as_path(), repo.clone_root.as_path()];
    git::drop_registrations_under(&repo.common_dir, &roots)?;
    backend.teardown_volume(repo)?;
    if repo.state_dir.exists() {
        fs::remove_dir_all(&repo.state_dir)
            .map_err(|e| format!("remove state dir {}: {e}", repo.state_dir.display()))?;
    }
    match fs::remove_dir(&repo.clone_root) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return fail(format!(
                "clone root {} is not empty: {e}",
                repo.clone_root.display()
            ));
        }
    }
    println!("supertree: deinitialized {}", repo.main_root.display());
    Ok(())
}

pub fn build_golden(
    repo: &Repo,
    backend: &dyn Backend,
    config: &Config,
    generation: u32,
) -> Res<GoldenMeta> {
    assert!(generation >= 1);
    let gen_dir = repo.golden_gen_dir(generation);
    if gen_dir.exists() {
        fs::remove_dir_all(&gen_dir).map_err(|e| format!("remove {}: {e}", gen_dir.display()))?;
    }
    fs::create_dir_all(&gen_dir).map_err(|e| format!("create {}: {e}", gen_dir.display()))?;
    let golden_root = match backend.golden_begin(repo, config, generation) {
        Ok(root) => root,
        Err(error) => {
            let _ = fs::remove_dir_all(&gen_dir);
            return Err(error);
        }
    };
    let wt = golden_root.join(&repo.repo_name);
    let outcome = (|| -> Res<GoldenMeta> {
        git::worktree_add_detached(&repo.main_root, &wt, &config.base)?;
        local::copy_local_files(repo, &config.copy_paths, &wt)?;
        run_warm_steps(&config.warm_steps, &wt)?;
        snapshot_golden(&wt, generation, &gen_dir, config)
    })();
    let sealed = match outcome {
        Ok(meta) => match backend.golden_seal(repo, generation) {
            Ok(()) => Ok(meta),
            Err(error) => {
                let _ = backend.golden_discard(repo, generation);
                Err(error)
            }
        },
        Err(error) => {
            let _ = backend.golden_discard(repo, generation);
            Err(error)
        }
    };
    let drop_result = git::drop_registration_for(&repo.common_dir, &wt);
    if sealed.is_err() {
        let _ = backend.golden_discard(repo, generation);
        let _ = fs::remove_dir_all(&gen_dir);
        return sealed;
    }
    if let Err(error) = drop_result {
        let _ = backend.golden_discard(repo, generation);
        let _ = fs::remove_dir_all(&gen_dir);
        return Err(error);
    }
    sealed
}

fn run_warm_steps(steps: &[String], wt: &Path) -> Res<()> {
    assert!(wt.is_absolute());
    for (index, step) in steps.iter().enumerate() {
        assert!(!step.is_empty());
        eprintln!("supertree: warm {}/{}: {step}", index + 1, steps.len());
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(step).current_dir(wt);
        if env::var_os("GIT_CONFIG_COUNT").is_none() {
            command
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "core.fsmonitor")
                .env("GIT_CONFIG_VALUE_0", "false");
        }
        let status = command
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .map_err(|e| format!("run warm step `{step}`: {e}"))?;
        if !status.success() {
            return fail(format!(
                "warm step failed (exit {}): {step}",
                status.code().unwrap_or(-1)
            ));
        }
    }
    Ok(())
}

fn snapshot_golden(wt: &Path, generation: u32, gen_dir: &Path, config: &Config) -> Res<GoldenMeta> {
    git::refresh_index(wt)?;
    let commit = git::head_commit(wt)?;
    let admin = git::golden_admin_from_gitfile(wt)?;
    for name in ["HEAD", "index"] {
        let source = admin.join(name);
        let target = gen_dir.join(name);
        fs::copy(&source, &target).map_err(|e| format!("snapshot {}: {e}", source.display()))?;
    }
    let meta = GoldenMeta {
        generation,
        commit,
        base: config.base.clone(),
        created_at: now_unix(),
    };
    meta.save(&gen_dir.join("meta"))?;
    Ok(meta)
}

fn prune_golden(repo: &Repo, backend: &dyn Backend, keep: u32) -> Res<()> {
    assert!(keep >= 1);
    let root = repo.state_dir.join("golden");
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return fail(format!("read {}: {e}", root.display())),
    };
    let mut olds = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(rest) = name.strip_prefix("gen-")
            && let Ok(generation) = rest.parse::<u32>()
            && generation != keep
            && entry.path().is_dir()
        {
            olds.push((generation, entry.path()));
        }
    }
    for (generation, path) in olds {
        backend.golden_destroy(repo, generation)?;
        fs::remove_dir_all(&path).map_err(|e| format!("remove {}: {e}", path.display()))?;
    }
    Ok(())
}
