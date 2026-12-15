use std::env;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::git;
use crate::image;
use crate::model::{Config, GoldenMeta, validate_pool_depth, validate_warm_steps};
use crate::pool;
use crate::repo::Repo;
use crate::util::{Res, fail, now_unix, short, validate_line};

#[derive(Default)]
pub struct BuildOptions {
    pub base: Option<String>,
    pub image_size: Option<String>,
    pub pool_depth: Option<u32>,
    pub warm_steps: Option<Vec<String>>,
}

pub fn init(repo: &Repo, opts: BuildOptions) -> Res<GoldenMeta> {
    repo.ensure_state()?;
    if repo.current_path().exists() {
        return fail(format!(
            "{} is already initialized; run `supertree refresh`",
            repo.main_root.display()
        ));
    }
    let _refresh_lock = repo.refresh_lock()?;
    let config = init_config(repo, opts)?;
    let meta = build_golden(repo, &config, 1)?;
    config.save(&repo.config_path())?;
    repo.write_generation(1)?;
    fill_pool_warn(repo, &config, &meta);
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
    let warm_steps = opts.warm_steps.unwrap_or_default();
    validate_warm_steps(&warm_steps)?;
    Ok(Config {
        base,
        image_size,
        pool_depth,
        warm_steps,
    })
}

pub fn refresh(repo: &Repo, opts: BuildOptions) -> Res<GoldenMeta> {
    repo.ensure_state()?;
    let _refresh_lock = repo.refresh_lock()?;
    let old_generation = repo.current_generation()?;
    let mut config = Config::load(&repo.config_path())?;
    apply_overrides(repo, &mut config, opts)?;
    let generation = old_generation
        .checked_add(1)
        .ok_or_else(|| "generation overflow".to_string())?;
    let meta = build_golden(repo, &config, generation)?;
    config.save(&repo.config_path())?;
    {
        let _lock = repo.lock()?;
        repo.write_generation(generation)?;
    }
    prune_golden(repo, generation);
    fill_pool_warn(repo, &config, &meta);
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
    Ok(())
}

fn fill_pool_warn(repo: &Repo, config: &Config, meta: &GoldenMeta) {
    if let Err(error) = pool::fill_blocking(repo, config, meta) {
        eprintln!("supertree: warning: pool fill failed: {error}");
    }
}

pub fn deinit(repo: &Repo) -> Res<()> {
    repo.ensure_state()?;
    let _refresh_lock = repo.refresh_lock()?;
    let _lock = repo.lock()?;
    let clones = crate::clone::list(repo)?;
    if !clones.is_empty() {
        return fail(format!(
            "{} clone(s) still exist; remove them first",
            clones.len()
        ));
    }
    pool::remove_all(repo)?;
    let _ = crate::trash::gc(repo)?;
    if let Ok(mut entries) = fs::read_dir(repo.trash_dir())
        && entries.next().is_some()
    {
        return fail("trash entries are still detaching; run `supertree gc` and retry");
    }
    let golden_wt = repo.golden_mount().join(&repo.repo_name);
    let _ = git::drop_registration_for(&repo.common_dir, &golden_wt);
    if repo.state_dir.exists() {
        fs::remove_dir_all(&repo.state_dir)
            .map_err(|e| format!("remove state dir {}: {e}", repo.state_dir.display()))?;
    }
    let _ = fs::remove_dir(&repo.clone_root);
    println!("supertree: deinitialized {}", repo.main_root.display());
    Ok(())
}

pub fn build_golden(repo: &Repo, config: &Config, generation: u32) -> Res<GoldenMeta> {
    assert!(generation >= 1);
    let gen_dir = repo.golden_gen_dir(generation);
    if gen_dir.exists() {
        fs::remove_dir_all(&gen_dir).map_err(|e| format!("remove {}: {e}", gen_dir.display()))?;
    }
    fs::create_dir_all(&gen_dir).map_err(|e| format!("create {}: {e}", gen_dir.display()))?;
    let mount = repo.golden_mount();
    if image::is_mounted(&mount) {
        image::detach(&mount, true)?;
    }
    if mount.exists() {
        fs::remove_dir_all(&mount).map_err(|e| format!("remove {}: {e}", mount.display()))?;
    }
    let image_path = repo.golden_image(generation);
    let wt = mount.join(&repo.repo_name);
    let result = build_inner(repo, config, generation, &gen_dir, &image_path, &mount, &wt);
    if result.is_err() {
        let _ = image::detach(&mount, true);
        let _ = git::drop_registration_for(&repo.common_dir, &wt);
        let _ = fs::remove_dir_all(&gen_dir);
        let _ = fs::remove_dir_all(&mount);
    }
    result
}

fn build_inner(
    repo: &Repo,
    config: &Config,
    generation: u32,
    gen_dir: &Path,
    image_path: &Path,
    mount: &Path,
    wt: &Path,
) -> Res<GoldenMeta> {
    image::create_sparse_image(image_path, &config.image_size)?;
    image::attach(image_path, mount)?;
    image::write_never_index(mount)?;
    git::worktree_add_detached(&repo.main_root, wt, &config.base)?;
    let outcome = run_warm_steps(&config.warm_steps, wt)
        .and_then(|()| snapshot_golden(wt, generation, gen_dir, config));
    let detach_result = image::detach(mount, false);
    let drop_result = git::drop_registration_for(&repo.common_dir, wt);
    let _ = fs::remove_dir(mount);
    let meta = outcome?;
    detach_result?;
    drop_result?;
    Ok(meta)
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

fn prune_golden(repo: &Repo, keep: u32) {
    assert!(keep >= 1);
    let root = repo.state_dir.join("golden");
    let Ok(entries) = fs::read_dir(&root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("gen-") && name != format!("gen-{keep}") && entry.path().is_dir() {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}
