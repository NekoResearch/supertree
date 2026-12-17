use crate::backend::Backend;
use crate::model::Config;
use crate::repo::Repo;
use crate::util::Res;

#[derive(Default)]
pub struct GcReport {
    pub trash_checked: u32,
    pub trash_purged: u32,
    pub stale_clones: u32,
    pub stale_pool_slots: u32,
}

pub fn run(repo: &Repo, backend: &dyn Backend) -> Res<GcReport> {
    repo.ensure_state()?;
    let config = Config::load(&repo.config_path())?;
    let (trash_checked, trash_purged) =
        crate::trash::maintain(repo, backend, config.trash_keep_days)?;
    let stale_clones = crate::clone::cleanup_stale(repo, backend)?;
    let stale_pool_slots = crate::pool::cleanup_stale(repo, backend)?;
    Ok(GcReport {
        trash_checked,
        trash_purged,
        stale_clones,
        stale_pool_slots,
    })
}
