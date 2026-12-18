use crate::backend::Backend;
use crate::gc::{self, GcReport};
use crate::git;
use crate::golden::{self, BuildOptions};
use crate::lock::FileLock;
use crate::model::{Config, GoldenMeta};
use crate::repo::Repo;
use crate::util::Res;

pub struct MaintainReport {
    pub gc: GcReport,
    pub skipped_lock: bool,
    pub up_to_date: bool,
    pub refreshed: Option<GoldenMeta>,
}

pub fn run(repo: &Repo, backend: &dyn Backend, refresh: bool) -> Res<MaintainReport> {
    repo.ensure_state()?;
    let lock_path = repo.state_dir.join("maintain.lock");
    let Some(_lock) = FileLock::try_acquire(&lock_path)? else {
        return Ok(MaintainReport {
            gc: GcReport::default(),
            skipped_lock: true,
            up_to_date: false,
            refreshed: None,
        });
    };
    let gc_report = gc::run(repo, backend)?;
    if !refresh {
        return Ok(MaintainReport {
            gc: gc_report,
            skipped_lock: false,
            up_to_date: false,
            refreshed: None,
        });
    }
    let config = Config::load(&repo.config_path())?;
    let generation = repo.current_generation()?;
    let current = GoldenMeta::load(&repo.golden_gen_dir(generation).join("meta"))?;
    let base_commit = git::verify_commit(&repo.main_root, &config.base)?;
    if base_commit == current.commit {
        return Ok(MaintainReport {
            gc: gc_report,
            skipped_lock: false,
            up_to_date: true,
            refreshed: None,
        });
    }
    let meta = golden::refresh(repo, backend, BuildOptions::default())?;
    assert!(meta.generation > generation);
    Ok(MaintainReport {
        gc: gc_report,
        skipped_lock: false,
        up_to_date: false,
        refreshed: Some(meta),
    })
}
