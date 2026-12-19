#[rustfmt::skip]
use crate::{backend::Backend, gc::{self, GcReport}, git, golden::{self, BuildOptions}, lock::FileLock, model::{Config, GoldenMeta}, repo::Repo, util::Res};
#[rustfmt::skip]
#[derive(Default)]
pub struct MaintainReport { pub gc: GcReport, pub skipped_lock: bool, pub up_to_date: bool, pub refreshed: Option<GoldenMeta> }
#[rustfmt::skip]
pub fn run(repo: &Repo, backend: &dyn Backend, refresh: bool) -> Res<MaintainReport> {
    repo.ensure_state()?;
    let Some(_lock) = FileLock::try_acquire(&repo.state_dir.join("maintain.lock"))? else { return Ok(MaintainReport { skipped_lock: true, ..Default::default() }); };
    let mut report = MaintainReport { gc: gc::run(repo, backend)?, skipped_lock: false, ..Default::default() };
    if !refresh { return Ok(report); }
    let config = Config::load(&repo.config_path())?;
    let generation = repo.current_generation()?;
    let current = GoldenMeta::load(&repo.golden_gen_dir(generation).join("meta"))?;
    let base_commit = git::verify_commit(&repo.main_root, &config.base)?;
    if base_commit == current.commit { report.up_to_date = true; return Ok(report); }
    let meta = golden::refresh(repo, backend, BuildOptions::default())?;
    assert!(meta.generation > generation);
    report.refreshed = Some(meta);
    Ok(report)
}
