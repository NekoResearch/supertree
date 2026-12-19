#[rustfmt::skip] use std::{env, fs, path::{Path, PathBuf}, process::Command};
#[rustfmt::skip] use crate::{backend::Backend, git, local, model::*, pool, repo::Repo, util::*};
#[rustfmt::skip]
#[derive(Default)]
pub struct BuildOptions {
    pub base: Option<String>, pub image_size: Option<String>, pub pool_depth: Option<u32>, pub warm_steps: Option<Vec<WarmStep>>,
    pub copy_paths: Option<Vec<String>>, pub trash_keep_days: Option<u32>, pub full: bool, pub no_detect: bool,
}
#[rustfmt::skip]
pub fn init(r: &Repo, b: &dyn Backend, o: BuildOptions) -> Res<GoldenMeta> {
    r.ensure_state()?;
    crate::ensure!(!r.current_path().exists(), "{} is already initialized; run `supertree refresh`", r.main_root.display());
    let _refresh_lock = r.refresh_lock()?;
    let result = init_inner(r, b, o);
    if result.is_err() { let _ = b.golden_cleanup_all(r); let _ = b.cleanup_pool_strays(r); let _ = b.teardown_volume(r); let _ = fs::remove_dir_all(&r.state_dir); let _ = fs::remove_dir(&r.clone_root); }
    result
}
#[rustfmt::skip]
fn init_inner(r: &Repo, b: &dyn Backend, o: BuildOptions) -> Res<GoldenMeta> {
    let c = init_config(r, o)?;
    b.prepare_volume(r, &c)?;
    let meta = build_golden(r, b, &c, 1, true)?;
    c.save(&r.config_path())?; r.write_generation(1)?;
    fill_pool_warn(r, b, &c, &meta);
    println!("golden gen 1 ready at {} ({})", short(&meta.commit), meta.base);
    Ok(meta)
}
#[rustfmt::skip]
fn init_config(r: &Repo, o: BuildOptions) -> Res<Config> {
    let base = o.base.map_or_else(|| git::default_base(&r.main_root), Ok)?;
    validate_line(&base, "base")?; git::verify_commit(&r.main_root, &base)?;
    let image_size = o.image_size.unwrap_or_else(|| "300G".to_string());
    validate_line(&image_size, "image size")?;
    let pool_depth = o.pool_depth.unwrap_or(1); validate_pool_depth(pool_depth)?;
    let warm_steps = o.warm_steps.unwrap_or_else(|| {
        let detected = if o.no_detect { Vec::new() } else { local::detect_warm_steps(r) };
        if !detected.is_empty() { let names: Vec<&str> = detected.iter().map(|step| step.command.as_str()).collect(); eprintln!("supertree: detected warm steps: {}", names.join("; ")); }
        detected
    });
    validate_warm_steps(&warm_steps)?;
    let copy_paths = o.copy_paths.unwrap_or_default(); validate_copy_paths(&copy_paths)?;
    let trash_keep_days = o.trash_keep_days.unwrap_or(TRASH_KEEP_DAYS_DEFAULT); validate_trash_keep_days(trash_keep_days)?;
    Ok(Config { base, image_size, pool_depth, warm_steps, copy_paths, trash_keep_days })
}
#[rustfmt::skip]
pub fn refresh(r: &Repo, b: &dyn Backend, o: BuildOptions) -> Res<GoldenMeta> {
    r.ensure_state()?;
    let _refresh_lock = r.refresh_lock()?;
    let old = r.current_generation()?; let fresh = o.full;
    let mut c = Config::load(&r.config_path())?;
    apply_overrides(r, &mut c, o)?;
    let generation = old.checked_add(1).ok_or_else(|| "generation overflow".to_string())?;
    b.ensure_volume(r)?;
    let meta = build_golden(r, b, &c, generation, fresh)?;
    c.save(&r.config_path())?;
    let lock = r.lock()?; r.write_generation(generation)?; drop(lock);
    prune_golden(r, b, generation)?;
    fill_pool_warn(r, b, &c, &meta);
    println!("golden gen {generation} ready at {} ({})", short(&meta.commit), meta.base);
    Ok(meta)
}
#[rustfmt::skip]
macro_rules! override_field {
    ($o:expr, $c:expr, $f:ident, |$v:ident| $check:expr) => { if let Some($v) = $o.$f { $check?; $c.$f = $v; } };
}
#[rustfmt::skip]
fn apply_overrides(r: &Repo, c: &mut Config, o: BuildOptions) -> Res<()> {
    override_field!(o, c, base, |v| { validate_line(&v, "base")?; git::verify_commit(&r.main_root, &v).map(|_| ()) });
    override_field!(o, c, image_size, |v| validate_line(&v, "image size"));
    override_field!(o, c, pool_depth, |v| validate_pool_depth(v));
    override_field!(o, c, warm_steps, |v| validate_warm_steps(&v));
    override_field!(o, c, copy_paths, |v| validate_copy_paths(&v));
    override_field!(o, c, trash_keep_days, |v| validate_trash_keep_days(v));
    Ok(())
}
#[rustfmt::skip]
fn fill_pool_warn(r: &Repo, b: &dyn Backend, c: &Config, m: &GoldenMeta) {
    if let Err(error) = pool::fill_blocking(r, b, c, m) { eprintln!("supertree: warning: pool fill failed: {error}"); }
}
#[rustfmt::skip]
pub fn deinit(r: &Repo, b: &dyn Backend) -> Res<()> {
    r.ensure_state()?;
    let _refresh_lock = r.refresh_lock()?;
    let _lock = r.lock()?;
    let has_trash = fs::read_dir(r.trash_dir()).is_ok_and(|mut e| e.next().is_some());
    crate::ensure!(!has_trash, "trash holds removed clones; run `supertree trash empty` first");
    let clones = crate::clone::list(r, b)?;
    crate::ensure!(clones.is_empty(), "{} clone(s) still exist; remove them first", clones.len());
    if b.volume_available(r) { b.ensure_volume(r)?; }
    pool::remove_all(r, b)?;
    b.golden_cleanup_all(r)?; b.checkpoint_cleanup_all(r)?;
    let roots = [r.state_dir.as_path(), r.clone_root.as_path()];
    git::drop_registrations_under(&r.common_dir, &roots)?;
    b.teardown_volume(r)?;
    if r.state_dir.exists() { fs::remove_dir_all(&r.state_dir).map_err(|e| format!("remove state dir {}: {e}", r.state_dir.display()))?; }
    if let Err(e) = fs::remove_dir(&r.clone_root) && e.kind() != std::io::ErrorKind::NotFound { return fail(format!("clone root {} is not empty: {e}", r.clone_root.display())); }
    println!("supertree: deinitialized {}", r.main_root.display());
    Ok(())
}
#[rustfmt::skip]
fn abort_golden(r: &Repo, b: &dyn Backend, generation: u32, dir: &Path) {
    let _ = b.golden_discard(r, generation); let _ = fs::remove_dir_all(dir);
}
#[rustfmt::skip]
pub fn build_golden(r: &Repo, b: &dyn Backend, c: &Config, g: u32, fresh: bool) -> Res<GoldenMeta> {
    assert!(g >= 1);
    let gen_dir = r.golden_gen_dir(g);
    remove_tree_if(&gen_dir)?; ensure_dir(&gen_dir, "create")?;
    let start = b.golden_begin(r, c, g, fresh).inspect_err(|_| abort_golden(r, b, g, &gen_dir))?;
    let wt = start.root.join(&r.repo_name);
    let previous = if start.derived {
        let loaded = g.checked_sub(1).and_then(|prev| GoldenMeta::load(&r.golden_gen_dir(prev).join("meta")).ok());
        let Some(meta) = loaded else { abort_golden(r, b, g, &gen_dir); return fail("previous golden metadata missing for derived refresh"); };
        Some(meta)
    } else { None };
    let outcome = (|| -> Res<GoldenMeta> {
        if start.derived {
            let prev = previous.as_ref().ok_or("derived golden refresh requires previous metadata")?;
            prepare_derived_worktree(r, c, g, &wt, prev)?;
        } else { git::worktree_add_detached(&r.main_root, &wt, &c.base)?; }
        local::copy_local_files(r, &c.copy_paths, &wt)?;
        let target = git::head_commit(&wt)?;
        let hashes = run_warm_steps(c, &wt, previous.as_ref(), &target)?;
        snapshot_golden(&wt, g, &gen_dir, c, hashes)
    })();
    let sealed = outcome.and_then(|meta| b.golden_seal(r, g).map(|()| meta)).inspect_err(|_| { let _ = b.golden_discard(r, g); });
    let dropped = git::drop_registration_for(&r.common_dir, &wt);
    sealed.and_then(|meta| dropped.map(|()| meta)).inspect_err(|_| abort_golden(r, b, g, &gen_dir))
}
#[rustfmt::skip]
fn prepare_derived_worktree(r: &Repo, c: &Config, g: u32, wt: &Path, prev: &GoldenMeta) -> Res<()> {
    assert!(g >= 2);
    let prev_dir = r.golden_gen_dir(g - 1);
    let head = fs::read_to_string(prev_dir.join("HEAD")).map_err(|e| format!("read previous golden HEAD: {e}"))?;
    crate::ensure!(head.ends_with('\n') && !head.trim().is_empty(), "previous golden HEAD snapshot is invalid");
    let admin = format!("supertree-golden-{g}");
    remove_tree_if(&r.admin_dir(&admin))?;
    git::register_worktree(&r.common_dir, &admin, wt, &head, &prev_dir.join("index"), "supertree golden image (temporary)")?;
    let base = git::verify_commit(&r.main_root, &c.base)?;
    (base != prev.commit).then(|| git::reset_hard(wt, &base)).transpose()?;
    Ok(())
}
#[rustfmt::skip]
fn run_warm_steps(c: &Config, wt: &Path, previous: Option<&GoldenMeta>, target: &str) -> Res<Vec<String>> {
    assert!(wt.is_absolute());
    let steps = &c.warm_steps;
    let mut hashes = Vec::with_capacity(steps.len());
    for (index, step) in steps.iter().enumerate() {
        assert!(!step.command.is_empty());
        let fingerprint = step.fingerprint();
        if let Some(prev) = previous && !step.watch.is_empty() && prev.step_hashes.get(index) == Some(&fingerprint) && git::diff_quiet(wt, &prev.commit, target, &step.watch)? {
            eprintln!("supertree: warm skipped {}/{} (inputs unchanged since gen {}): {}", index + 1, steps.len(), prev.generation, step.command);
            hashes.push(fingerprint); continue;
        }
        eprintln!("supertree: warm {}/{}: {}", index + 1, steps.len(), step.command);
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(&step.command).current_dir(wt);
        if env::var_os("GIT_CONFIG_COUNT").is_none() { command.env("GIT_CONFIG_COUNT", "1").env("GIT_CONFIG_KEY_0", "core.fsmonitor").env("GIT_CONFIG_VALUE_0", "false"); }
        let status = command.status().map_err(|e| format!("run warm step `{}`: {e}", step.command))?;
        crate::ensure!(status.success(), "warm step failed (exit {}): {}", status.code().unwrap_or(-1), step.command);
        hashes.push(fingerprint);
    }
    assert_eq!(hashes.len(), steps.len());
    Ok(hashes)
}
#[rustfmt::skip]
fn snapshot_golden(wt: &Path, g: u32, gen_dir: &Path, c: &Config, hashes: Vec<String>) -> Res<GoldenMeta> {
    git::refresh_index(wt)?; let commit = git::head_commit(wt)?; let admin = git::golden_admin_from_gitfile(wt)?;
    for name in ["HEAD", "index"] { let source = admin.join(name); fs::copy(&source, gen_dir.join(name)).map_err(|e| format!("snapshot {}: {e}", source.display()))?; }
    let meta = GoldenMeta { generation: g, commit, base: c.base.clone(), created_at: now_unix(), step_hashes: hashes };
    meta.save(&gen_dir.join("meta"))?; Ok(meta)
}
#[rustfmt::skip]
fn prune_golden(r: &Repo, b: &dyn Backend, keep: u32) -> Res<()> {
    assert!(keep >= 1);
    let olds: Vec<(u32, PathBuf)> = read_paths_opt(&r.state_dir.join("golden"))?.into_iter().filter_map(|path| {
        let name = path.file_name()?.to_string_lossy().strip_prefix("gen-")?.to_string();
        let generation = name.parse::<u32>().ok()?;
        (generation != keep && path.is_dir()).then_some((generation, path))
    }).collect();
    for (generation, path) in olds { b.golden_destroy(r, generation)?; remove_tree_if(&path)?; }
    Ok(())
}
