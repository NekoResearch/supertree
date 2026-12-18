use std::path::{Path, PathBuf};

use crate::model::{Config, GoldenMeta};
use crate::repo::Repo;
use crate::util::Res;

pub struct GoldenStart {
    pub root: PathBuf,
    pub derived: bool,
}

pub trait Backend {
    fn name(&self) -> &'static str;

    fn prepare_volume(&self, repo: &Repo, config: &Config) -> Res<()>;
    fn ensure_volume(&self, repo: &Repo) -> Res<()>;
    fn volume_available(&self, repo: &Repo) -> bool;
    fn teardown_volume(&self, repo: &Repo) -> Res<()>;

    fn golden_begin(
        &self,
        repo: &Repo,
        config: &Config,
        generation: u32,
        fresh: bool,
    ) -> Res<GoldenStart>;
    fn golden_seal(&self, repo: &Repo, generation: u32) -> Res<()>;
    fn golden_discard(&self, repo: &Repo, generation: u32) -> Res<()>;
    fn golden_destroy(&self, repo: &Repo, generation: u32) -> Res<()>;
    fn golden_cleanup_all(&self, repo: &Repo) -> Res<()>;

    fn clone_create_cold(
        &self,
        repo: &Repo,
        golden_generation: u32,
        name: &str,
        target_mount: &Path,
    ) -> Res<()>;
    fn clone_activate(&self, repo: &Repo, name: &str, target_mount: &Path) -> Res<()>;
    fn clone_mount(&self, repo: &Repo, name: &str, target_mount: &Path) -> Res<()>;
    fn clone_attached(&self, repo: &Repo, name: &str, target_mount: &Path) -> bool;
    fn clone_abort(&self, repo: &Repo, name: &str, target_mount: &Path, force: bool) -> Res<()>;
    fn clone_relocate(&self, repo: &Repo, from_mount: &Path, to_mount: &Path) -> Res<()>;
    fn trash_settle(&self, repo: &Repo, hidden_mount: &Path, force: bool) -> Res<()>;
    fn trash_restore(
        &self,
        repo: &Repo,
        name: &str,
        mount: &Path,
        hidden_mount: &Path,
        force: bool,
    ) -> Res<()>;
    fn trash_delete(&self, repo: &Repo, hidden_mount: &Path, force: bool) -> Res<()>;
    fn clone_fork(
        &self,
        repo: &Repo,
        source_name: &str,
        source_mount: &Path,
        target_name: &str,
        target_mount: &Path,
    ) -> Res<()>;

    fn pool_create(
        &self,
        repo: &Repo,
        golden: &GoldenMeta,
        slot: u32,
        slot_mount: &Path,
    ) -> Res<()>;
    fn pool_slot_live(&self, repo: &Repo, slot: u32, slot_mount: &Path) -> bool;
    fn pool_claim(&self, repo: &Repo, slot: u32, name: &str, target_mount: &Path) -> Res<bool>;
    fn pool_cleanup(&self, repo: &Repo, slot: u32, slot_mount: &Path) -> Res<()>;
    fn cleanup_pool_strays(&self, repo: &Repo) -> Res<()>;
    fn clone_bytes(&self, repo: &Repo, name: &str, mount: &Path) -> u64;

    fn checkpoint_create(
        &self,
        repo: &Repo,
        name: &str,
        clone_mount: &Path,
        checkpoint_dir: &Path,
        id: &str,
    ) -> Res<()>;
    fn checkpoint_restore(
        &self,
        repo: &Repo,
        name: &str,
        clone_mount: &Path,
        checkpoint_dir: &Path,
        id: &str,
        force: bool,
    ) -> Res<()>;
    fn checkpoint_delete(
        &self,
        repo: &Repo,
        name: &str,
        checkpoint_dir: &Path,
        id: &str,
    ) -> Res<()>;
    fn checkpoint_cleanup_clone(&self, repo: &Repo, name: &str) -> Res<()>;
    fn checkpoint_cleanup_all(&self, repo: &Repo) -> Res<()>;
}
