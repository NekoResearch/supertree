use std::cell::Cell;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

use supertree_core::backend::{Backend, GoldenStart};
use supertree_core::checkpoints;
use supertree_core::clone;
use supertree_core::gc;
use supertree_core::git;
use supertree_core::golden;
use supertree_core::golden::BuildOptions;
use supertree_core::hooks::{self, HookClone};
use supertree_core::local;
use supertree_core::lock::FileLock;
use supertree_core::macos_image::{self, MacosImageFormat};
use supertree_core::maintenance;
use supertree_core::model::{
    CloneMeta, Config, CreatingMeta, GoldenMeta, PoolMeta, TrashEntry, WarmStep,
    validate_copy_paths, validate_pool_depth, validate_trash_keep_days, validate_warm_steps,
};
use supertree_core::pool;
use supertree_core::repo::{Repo, sanitize_name, validate_name};
use supertree_core::service::{self, ServiceSpec};
use supertree_core::task::Tasks;
use supertree_core::trash;
use supertree_core::tui::{self, TuiClone, TuiKey, TuiState};
use supertree_core::util::{Res, fail, kv_one, kv_read, kv_u32, kv_u64, kv_write};

const WARM: &str = "mkdir -p node_modules && echo installed > node_modules/x.js";

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: u64) -> u64 {
        assert!(bound > 0);
        self.next() % bound
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        assert!(!items.is_empty());
        let index = self.below(items.len() as u64) as usize;
        &items[index]
    }
}

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "supertree-prop-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        let path = path.canonicalize().unwrap();
        Self { path }
    }

    fn at(&self, parts: &[&str]) -> PathBuf {
        let mut path = self.path.clone();
        for part in parts {
            path.push(part);
        }
        path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn git_in(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn make_repo(path: &Path) {
    fs::create_dir_all(path.join("src")).unwrap();
    fs::write(
        path.join(".gitignore"),
        "node_modules/\n.env.local\nsecrets/\n",
    )
    .unwrap();
    fs::write(path.join("src/a.txt"), "v1\n").unwrap();
    let init = Command::new("git")
        .args(["init", "-q", "-b", "main"])
        .arg(path)
        .output()
        .unwrap();
    assert!(init.status.success());
    assert!(git_in(path, &["config", "user.email", "prop@example.com"]).is_empty());
    assert!(git_in(path, &["config", "user.name", "Prop"]).is_empty());
    assert!(git_in(path, &["add", "-A"]).is_empty());
    assert!(git_in(path, &["commit", "-qm", "c1"]).is_empty());
}

fn copy_tree(source: &Path, target: &Path) -> Res<()> {
    assert!(source.is_dir());
    fs::create_dir_all(target).map_err(|e| format!("create {}: {e}", target.display()))?;
    let mut stack = vec![(source.to_path_buf(), target.to_path_buf())];
    let mut visited = 0u32;
    while let Some((from, to)) = stack.pop() {
        visited += 1;
        if visited > 10_000 {
            return fail("sim copy exceeded directory bound");
        }
        let entries = fs::read_dir(&from).map_err(|e| format!("read {}: {e}", from.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("entry in {}: {e}", from.display()))?;
            let kind = entry
                .file_type()
                .map_err(|e| format!("type {}: {e}", entry.path().display()))?;
            let destination = to.join(entry.file_name());
            if kind.is_dir() {
                fs::create_dir_all(&destination)
                    .map_err(|e| format!("create {}: {e}", destination.display()))?;
                stack.push((entry.path(), destination));
            } else if kind.is_file() {
                fs::copy(entry.path(), &destination).map_err(|e| {
                    format!(
                        "copy {} -> {}: {e}",
                        entry.path().display(),
                        destination.display()
                    )
                })?;
            } else if kind.is_symlink() {
                let target = fs::read_link(entry.path())
                    .map_err(|e| format!("readlink {}: {e}", entry.path().display()))?;
                symlink(target, &destination)
                    .map_err(|e| format!("symlink {}: {e}", destination.display()))?;
            } else {
                return fail(format!(
                    "unsupported file type in sim tree: {}",
                    entry.path().display()
                ));
            }
        }
    }
    Ok(())
}

struct SimBackend {
    fail_pool_claim: Cell<bool>,
    fail_relocate_calls: Cell<u32>,
    fail_activate: Cell<bool>,
    fail_golden_begin: Cell<bool>,
    volume_mounted: Cell<bool>,
    settle_calls: Cell<u32>,
    fail_checkpoint_restore: Cell<bool>,
}

impl SimBackend {
    fn new() -> Self {
        Self {
            fail_pool_claim: Cell::new(false),
            fail_relocate_calls: Cell::new(0),
            fail_activate: Cell::new(false),
            fail_golden_begin: Cell::new(false),
            volume_mounted: Cell::new(true),
            settle_calls: Cell::new(0),
            fail_checkpoint_restore: Cell::new(false),
        }
    }
}

impl SimBackend {
    fn golden_dir(repo: &Repo, generation: u32) -> PathBuf {
        assert!(generation >= 1);
        repo.clone_root
            .join(".sim-golden")
            .join(format!("gen-{generation}"))
    }
}

fn tree_bytes(root: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0u32;
    while let Some(path) = stack.pop() {
        visited += 1;
        if visited > 10_000 {
            break;
        }
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            if let Ok(entries) = fs::read_dir(&path) {
                for entry in entries.flatten() {
                    stack.push(entry.path());
                }
            }
        } else {
            total = total.saturating_add(metadata.len());
        }
    }
    total
}

fn remove_dir_if_exists(path: &Path) -> Res<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => fail(format!("remove {}: {e}", path.display())),
    }
}

impl Backend for SimBackend {
    fn name(&self) -> &'static str {
        "sim"
    }

    fn prepare_volume(&self, repo: &Repo, _config: &Config) -> Res<()> {
        fs::create_dir_all(&repo.clone_root)
            .map_err(|e| format!("create {}: {e}", repo.clone_root.display()))?;
        self.volume_mounted.set(true);
        Ok(())
    }

    fn ensure_volume(&self, repo: &Repo) -> Res<()> {
        fs::create_dir_all(&repo.clone_root)
            .map_err(|e| format!("create {}: {e}", repo.clone_root.display()))?;
        self.volume_mounted.set(true);
        Ok(())
    }

    fn volume_available(&self, _repo: &Repo) -> bool {
        self.volume_mounted.get()
    }

    fn teardown_volume(&self, _repo: &Repo) -> Res<()> {
        self.volume_mounted.set(false);
        Ok(())
    }

    fn golden_begin(
        &self,
        repo: &Repo,
        _config: &Config,
        generation: u32,
        fresh: bool,
    ) -> Res<GoldenStart> {
        if self.fail_golden_begin.replace(false) {
            return fail("simulated golden begin failure");
        }
        let parent = repo.clone_root.join(".sim-golden");
        fs::create_dir_all(&parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        let path = Self::golden_dir(repo, generation);
        remove_dir_if_exists(&path)?;
        let previous = generation > 1 && !fresh && Self::golden_dir(repo, generation - 1).is_dir();
        let derived = previous && generation > 1;
        if derived {
            copy_tree(&Self::golden_dir(repo, generation - 1), &path)?;
        } else {
            fs::create_dir_all(&path).map_err(|e| format!("create {}: {e}", path.display()))?;
        }
        Ok(GoldenStart {
            root: path,
            derived,
        })
    }

    fn golden_seal(&self, _repo: &Repo, _generation: u32) -> Res<()> {
        Ok(())
    }

    fn golden_discard(&self, repo: &Repo, generation: u32) -> Res<()> {
        remove_dir_if_exists(&Self::golden_dir(repo, generation))
    }

    fn golden_destroy(&self, repo: &Repo, generation: u32) -> Res<()> {
        remove_dir_if_exists(&Self::golden_dir(repo, generation))
    }

    fn golden_cleanup_all(&self, repo: &Repo) -> Res<()> {
        remove_dir_if_exists(&repo.clone_root.join(".sim-golden"))
    }

    fn clone_create_cold(
        &self,
        repo: &Repo,
        golden_generation: u32,
        _name: &str,
        target_mount: &Path,
    ) -> Res<()> {
        copy_tree(&Self::golden_dir(repo, golden_generation), target_mount)
    }

    fn clone_activate(&self, _repo: &Repo, _name: &str, target_mount: &Path) -> Res<()> {
        if self.fail_activate.replace(false) {
            return fail("simulated activate failure");
        }
        if !target_mount.is_dir() {
            return fail(format!(
                "sim clone mount missing: {}",
                target_mount.display()
            ));
        }
        Ok(())
    }

    fn clone_mount(&self, _repo: &Repo, _name: &str, target_mount: &Path) -> Res<()> {
        if !target_mount.is_dir() {
            return fail(format!(
                "sim clone mount missing: {}",
                target_mount.display()
            ));
        }
        Ok(())
    }

    fn clone_attached(&self, _repo: &Repo, _name: &str, target_mount: &Path) -> bool {
        self.volume_mounted.get() && target_mount.is_dir()
    }

    fn clone_abort(&self, _repo: &Repo, _name: &str, target_mount: &Path, _force: bool) -> Res<()> {
        remove_dir_if_exists(target_mount)
    }

    fn clone_relocate(&self, _repo: &Repo, from_mount: &Path, to_mount: &Path) -> Res<()> {
        let failures = self.fail_relocate_calls.get();
        if failures > 0 {
            self.fail_relocate_calls.set(failures - 1);
            return fail("simulated relocate failure");
        }
        fs::rename(from_mount, to_mount).map_err(|e| {
            format!(
                "move {} to {}: {e}",
                from_mount.display(),
                to_mount.display()
            )
        })
    }

    fn trash_settle(&self, _repo: &Repo, _hidden_mount: &Path, _force: bool) -> Res<()> {
        self.settle_calls.set(self.settle_calls.get() + 1);
        Ok(())
    }

    fn trash_restore(
        &self,
        _repo: &Repo,
        _name: &str,
        mount: &Path,
        hidden_mount: &Path,
        _force: bool,
    ) -> Res<()> {
        if !hidden_mount.exists() {
            return fail(format!(
                "sim trash storage missing: {}",
                hidden_mount.display()
            ));
        }
        if mount.exists() {
            return fail(format!("sim restore target exists: {}", mount.display()));
        }
        fs::rename(hidden_mount, mount).map_err(|e| format!("restore sim storage: {e}"))
    }

    fn trash_delete(&self, _repo: &Repo, hidden_mount: &Path, _force: bool) -> Res<()> {
        remove_dir_if_exists(hidden_mount)
    }

    fn clone_fork(
        &self,
        _repo: &Repo,
        _source_name: &str,
        source_mount: &Path,
        _target_name: &str,
        target_mount: &Path,
    ) -> Res<()> {
        copy_tree(source_mount, target_mount)
    }

    fn pool_create(
        &self,
        repo: &Repo,
        golden: &GoldenMeta,
        _slot: u32,
        slot_mount: &Path,
    ) -> Res<()> {
        copy_tree(&Self::golden_dir(repo, golden.generation), slot_mount)
    }

    fn pool_slot_live(&self, _repo: &Repo, _slot: u32, slot_mount: &Path) -> bool {
        slot_mount.is_dir()
    }

    fn pool_claim(&self, repo: &Repo, slot: u32, _name: &str, target_mount: &Path) -> Res<bool> {
        if self.fail_pool_claim.replace(false) {
            return Ok(false);
        }
        let source = repo.clone_root.join(format!(".supertree-pool-{slot}"));
        match fs::rename(&source, target_mount) {
            Ok(()) => Ok(true),
            Err(_) => Ok(false),
        }
    }

    fn pool_cleanup(&self, _repo: &Repo, _slot: u32, slot_mount: &Path) -> Res<()> {
        remove_dir_if_exists(slot_mount)
    }

    fn clone_bytes(&self, _repo: &Repo, _name: &str, mount: &Path) -> u64 {
        tree_bytes(mount)
    }

    fn checkpoint_create(
        &self,
        _repo: &Repo,
        _name: &str,
        clone_mount: &Path,
        checkpoint_dir: &Path,
        _id: &str,
    ) -> Res<()> {
        if !clone_mount.is_dir() {
            return fail("sim clone mount missing for checkpoint");
        }
        copy_tree(clone_mount, &checkpoint_dir.join("tree"))
    }

    fn checkpoint_restore(
        &self,
        repo: &Repo,
        _name: &str,
        clone_mount: &Path,
        checkpoint_dir: &Path,
        _id: &str,
        _force: bool,
    ) -> Res<()> {
        if self.fail_checkpoint_restore.replace(false) {
            return fail("simulated checkpoint restore failure");
        }
        let saved = checkpoint_dir.join("tree");
        if !saved.is_dir() {
            return fail("sim checkpoint tree missing");
        }
        if !clone_mount.is_dir() {
            return fail("sim clone mount missing");
        }
        let aside = repo
            .state_dir
            .join(format!(".sim-rewind-{}", supertree_core::util::now_id()));
        fs::rename(clone_mount, &aside).map_err(|e| format!("move clone aside: {e}"))?;
        match copy_tree(&saved, clone_mount) {
            Ok(()) => {
                let _ = remove_dir_if_exists(&aside);
                Ok(())
            }
            Err(error) => {
                let _ = remove_dir_if_exists(clone_mount);
                let _ = fs::rename(&aside, clone_mount);
                Err(error)
            }
        }
    }

    fn checkpoint_delete(
        &self,
        _repo: &Repo,
        _name: &str,
        checkpoint_dir: &Path,
        _id: &str,
    ) -> Res<()> {
        remove_dir_if_exists(&checkpoint_dir.join("tree"))
    }

    fn checkpoint_cleanup_clone(&self, _repo: &Repo, _name: &str) -> Res<()> {
        Ok(())
    }

    fn checkpoint_cleanup_all(&self, _repo: &Repo) -> Res<()> {
        Ok(())
    }

    fn cleanup_pool_strays(&self, repo: &Repo) -> Res<()> {
        let entries = match fs::read_dir(&repo.clone_root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return fail(format!("read {}: {e}", repo.clone_root.display())),
        };
        for entry in entries {
            let entry = entry.map_err(|e| format!("entry: {e}"))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(".supertree-pool-") {
                remove_dir_if_exists(&entry.path())?;
            }
        }
        Ok(())
    }
}

struct SimTasks;

impl Tasks for SimTasks {
    fn refill(&self, repo: &Repo) {
        pool::refill_try(repo, &SimBackend::new()).unwrap();
    }

    fn reap(&self, repo: &Repo, trash_entry: &Path) {
        trash::settle_entry(repo, &SimBackend::new(), trash_entry).unwrap();
    }
}

fn init_repo(root: &TempRoot) -> Repo {
    let path = root.at(&["demo"]);
    make_repo(&path);
    Repo::discover_in(&path).unwrap()
}

fn init_sim(repo: &Repo, pool_depth: u32) {
    let output = golden::init(
        repo,
        &SimBackend::new(),
        BuildOptions {
            base: None,
            image_size: None,
            pool_depth: Some(pool_depth),
            warm_steps: Some(vec![WarmStep::command(WARM)]),
            copy_paths: None,
            trash_keep_days: None,
            full: false,
            no_detect: false,
        },
    )
    .unwrap();
    assert_eq!(output.generation, 1);
}

fn assert_clean_worktree(repo: &Repo, name: &str) {
    let wt = repo.clone_worktree(name);
    assert!(wt.is_dir(), "worktree missing for {name}");
    assert_eq!(
        git::status_porcelain(&wt).unwrap(),
        "",
        "dirty clone {name}"
    );
    assert_eq!(
        fs::read_to_string(wt.join("node_modules/x.js")).unwrap(),
        "installed\n"
    );
}

fn assert_admin_matches(repo: &Repo, name: &str) {
    let wt = repo.clone_worktree(name);
    let admin = repo.admin_dir(&repo.admin_name(name));
    assert!(admin.is_dir(), "admin missing for {name}");
    assert_eq!(
        git::admin_gitdir(&admin).unwrap(),
        wt.join(".git"),
        "admin gitdir mismatch for {name}"
    );
    assert!(admin.join("locked").is_file());
}

fn assert_invariants(repo: &Repo, backend: &SimBackend) {
    let generation = repo.current_generation().unwrap();
    let golden = GoldenMeta::load(&repo.golden_gen_dir(generation).join("meta")).unwrap();
    let config = Config::load(&repo.config_path()).unwrap();
    let infos = clone::list(repo, backend).unwrap();
    let mut names: Vec<String> = infos.iter().map(|info| info.meta.name.clone()).collect();
    names.sort();
    let mut dedup = names.clone();
    dedup.dedup();
    assert_eq!(names, dedup, "duplicate clone names");
    for info in &infos {
        let name = &info.meta.name;
        assert!(info.mounted, "sim clone should be attached: {name}");
        let wt = repo.clone_worktree(name);
        assert!(wt.is_dir());
        assert_eq!(
            fs::read_to_string(wt.join("node_modules/x.js")).unwrap(),
            "installed\n"
        );
        assert_admin_matches(repo, name);
        let head = git::head_commit(&repo.clone_worktree(name)).unwrap();
        let branch = git::run(
            &repo.main_root,
            &[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{}", info.meta.branch),
            ],
        )
        .unwrap();
        assert_eq!(branch.trim(), head);
        assert!(info.meta.generation <= generation);
    }
    for slot in 1..=config.pool_depth {
        let slot_dir = repo.pool_slot_dir(slot);
        let mount = repo.clone_root.join(format!(".supertree-pool-{slot}"));
        assert!(
            !slot_dir.join("claiming").exists(),
            "claiming marker left in slot {slot}"
        );
        let meta_path = slot_dir.join("meta");
        assert!(meta_path.is_file(), "pool slot {slot} missing meta");
        let meta = PoolMeta::load(&meta_path).unwrap();
        assert_eq!(meta.generation, golden.generation);
        assert_eq!(meta.commit, golden.commit);
        assert!(backend.pool_slot_live(repo, slot, &mount));
    }
    for item in trash::list(repo).unwrap() {
        let entry_dir = repo.trash_dir().join(&item.id);
        assert!(entry_dir.join("clone").is_dir());
        assert!(entry_dir.join("admin").is_dir());
        assert!(!item.entry.name.is_empty());
        assert!(!item.entry.branch.is_empty());
        assert!(!item.entry.head.is_empty());
        assert_eq!(item.entry.admin, repo.admin_name(&item.entry.name));
    }
    if let Ok(entries) = fs::read_dir(&repo.clone_root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(".supertree-pool-") {
                let slot: u32 = name
                    .trim_start_matches(".supertree-pool-")
                    .parse()
                    .unwrap_or(0);
                assert!(slot >= 1 && slot <= config.pool_depth);
            }
        }
    }
}

#[test]
fn config_and_meta_roundtrip_property() {
    let root = TempRoot::new("roundtrip");
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for iteration in 0..80u32 {
        let base_values = [
            "main",
            "origin/main",
            "refs/heads/topic",
            "a=b",
            "0123456789",
        ];
        let base = rng.pick(&base_values).to_string();
        let size_values = ["300G", "2g", "64M", "1T", "100K", "9000"];
        let image_size = rng.pick(&size_values).to_string();
        let pool_depth = (rng.below(16) + 1) as u32;
        let warm_count = rng.below(6) as usize;
        let mut warm_steps = Vec::new();
        for index in 0..warm_count {
            let inner = rng.pick(&["echo hi", "a=b", "make -j8", "x"]);
            let mut step = WarmStep::command(format!("{inner} # {index}"));
            let watch_count = rng.below(4) as usize;
            for watch_index in 0..watch_count {
                let watch = rng.pick(&["package.json", "src/a.txt", "a=b.lock", "dir/*.js"]);
                step.watch.push(format!("{watch}.{watch_index}"));
            }
            warm_steps.push(step);
        }
        let copy_count = rng.below(4) as usize;
        let mut copy_paths = Vec::new();
        for index in 0..copy_count {
            let candidate = rng.pick(&[
                ".env",
                ".env.local",
                "secrets/token",
                "config/local=dev",
                "secrets/*.json",
                "config/**/*.conf",
            ]);
            copy_paths.push(format!("{candidate}.{index}"));
        }
        let trash_keep_days = if rng.below(4) == 0 {
            0
        } else {
            (rng.below(3650) + 1) as u32
        };
        let config = Config {
            base,
            image_size,
            pool_depth,
            warm_steps,
            copy_paths,
            trash_keep_days,
        };
        let config_path = root.at(&[&format!("config-{iteration}")]);
        config.save(&config_path).unwrap();
        let loaded = Config::load(&config_path).unwrap();
        assert_eq!(loaded.base, config.base);
        assert_eq!(loaded.image_size, config.image_size);
        assert_eq!(loaded.pool_depth, config.pool_depth);
        assert_eq!(loaded.warm_steps, config.warm_steps);
        assert_eq!(loaded.copy_paths, config.copy_paths);
        assert_eq!(loaded.trash_keep_days, config.trash_keep_days);

        let generation = (rng.below(1000) + 1) as u32;
        let commit = format!("{:040x}", rng.next());
        let step_hashes: Vec<String> = config
            .warm_steps
            .iter()
            .map(|step| step.fingerprint())
            .collect();
        let golden = GoldenMeta {
            generation,
            commit: commit.clone(),
            base: config.base.clone(),
            created_at: rng.next(),
            step_hashes: step_hashes.clone(),
        };
        let golden_path = root.at(&[&format!("golden-{iteration}")]);
        golden.save(&golden_path).unwrap();
        let golden_loaded = GoldenMeta::load(&golden_path).unwrap();
        assert_eq!(golden_loaded.generation, golden.generation);
        assert_eq!(golden_loaded.commit, golden.commit);
        assert_eq!(golden_loaded.base, golden.base);
        assert_eq!(golden_loaded.created_at, golden.created_at);
        assert_eq!(golden_loaded.step_hashes, step_hashes);

        let pool_meta = PoolMeta {
            generation,
            commit: commit.clone(),
        };
        let pool_path = root.at(&[&format!("pool-{iteration}")]);
        pool_meta.save(&pool_path).unwrap();
        let loaded_pool = PoolMeta::load(&pool_path).unwrap();
        assert_eq!(loaded_pool.generation, generation);
        assert_eq!(loaded_pool.commit, commit);

        let clone_meta = CloneMeta {
            name: format!("clone-{iteration}"),
            branch: format!("feature/{iteration}"),
            mount: format!("/tmp/mount with space/{iteration}"),
            path: format!("/tmp/path=value/{iteration}"),
            commit: commit.clone(),
            generation,
            created_at: rng.next(),
        };
        let clone_path = root.at(&[&format!("clone-{iteration}")]);
        clone_meta.save(&clone_path).unwrap();
        let loaded_clone = CloneMeta::load(&clone_path).unwrap();
        assert_eq!(loaded_clone.name, clone_meta.name);
        assert_eq!(loaded_clone.branch, clone_meta.branch);
        assert_eq!(loaded_clone.mount, clone_meta.mount);
        assert_eq!(loaded_clone.path, clone_meta.path);
        assert_eq!(loaded_clone.commit, clone_meta.commit);
        assert_eq!(loaded_clone.generation, generation);
        assert_eq!(loaded_clone.created_at, clone_meta.created_at);

        let trash = TrashEntry {
            mount: format!("/tmp/mount-{iteration}"),
            hidden: format!("/tmp/hidden-{iteration}"),
            name: format!("name-{iteration}"),
            branch: format!("branch-{iteration}"),
            head: commit.clone(),
            admin: format!("supertree-name-{iteration}"),
            force: rng.below(2) == 0,
            created_at: rng.next(),
        };
        let trash_path = root.at(&[&format!("trash-{iteration}")]);
        trash.save(&trash_path).unwrap();
        let loaded_trash = TrashEntry::load(&trash_path).unwrap();
        assert_eq!(loaded_trash.mount, trash.mount);
        assert_eq!(loaded_trash.hidden, trash.hidden);
        assert_eq!(loaded_trash.name, trash.name);
        assert_eq!(loaded_trash.branch, trash.branch);
        assert_eq!(loaded_trash.head, trash.head);
        assert_eq!(loaded_trash.admin, trash.admin);
        assert_eq!(loaded_trash.force, trash.force);
        assert_eq!(loaded_trash.created_at, trash.created_at);
    }
}

#[test]
fn kv_rejects_unsafe_values_and_roundtrips() {
    let root = TempRoot::new("kv");
    let path = root.at(&["kv"]);
    let mut rng = Rng(0x1234_5678_9abc_def0);
    for iteration in 0..60u32 {
        let value = format!("value={} with spaces {}", rng.next(), iteration);
        let other = format!("second-{}", iteration);
        kv_write(&path, &[("alpha", value.clone()), ("beta", other.clone())]).unwrap();
        let pairs = kv_read(&path).unwrap();
        assert_eq!(kv_one(&pairs, "alpha").unwrap(), value);
        assert_eq!(kv_one(&pairs, "beta").unwrap(), other);
        assert!(kv_u32(&pairs, "beta").is_err());
        assert!(kv_u64(&pairs, "alpha").is_err());
    }
    assert!(kv_write(&path, &[("key", "bad\nvalue".to_string())]).is_err());
    assert!(kv_write(&path, &[("key", "bad\rvalue".to_string())]).is_err());
    let too_long = "x".repeat(4097);
    assert!(kv_write(&path, &[("key", too_long)]).is_err());
    assert!(kv_write(&path, &[("key", String::new())]).is_err());
    assert!(validate_pool_depth(0).is_err());
    assert!(validate_pool_depth(17).is_err());
    assert!(validate_pool_depth(1).is_ok());
    let mut too_many = vec![WarmStep::command("echo x"); 65];
    assert!(validate_warm_steps(&too_many).is_err());
    too_many.clear();
    assert!(validate_warm_steps(&too_many).is_ok());
    assert!(validate_warm_steps(&[WarmStep::with_watch("echo x", &["a"])]).is_ok());
    let mut too_many_watch = WarmStep::command("echo x");
    too_many_watch.watch = vec!["a".to_string(); 65];
    assert!(validate_warm_steps(&[too_many_watch]).is_err());
    assert!(
        validate_copy_paths(&[
            ".env".to_string(),
            "config/local".to_string(),
            "secrets/*.json".to_string(),
            "secrets/**/*.env".to_string(),
            "config/file?.txt".to_string(),
        ])
        .is_ok()
    );
    assert!(validate_copy_paths(&[".git/config".to_string()]).is_err());
    assert!(validate_copy_paths(&[format!("{}/leaf", "a/".repeat(64))]).is_err());
    assert!(validate_copy_paths(&["secrets/[abc].txt".to_string()]).is_ok());
    assert!(validate_copy_paths(&["/etc/passwd".to_string()]).is_err());
    assert!(validate_copy_paths(&["../secret".to_string()]).is_err());
    assert!(validate_copy_paths(&["a/./b".to_string()]).is_err());
    assert!(validate_copy_paths(&["".to_string()]).is_err());
    assert!(validate_copy_paths(&vec![".env".to_string(); 65]).is_err());
    assert!(validate_trash_keep_days(0).is_ok());
    assert!(validate_trash_keep_days(3650).is_ok());
    assert!(validate_trash_keep_days(3651).is_err());
}

#[test]
fn name_sanitize_and_validate_property() {
    let mut rng = Rng(0x0bad_c0de_dead_beef);
    let alphabet: Vec<char> = "abcXYZ019/._-@# \t:é中".chars().collect();
    for _ in 0..200u32 {
        let length = rng.below(90) as usize;
        let mut input = String::new();
        for _ in 0..length {
            input.push(*rng.pick(&alphabet));
        }
        if input.is_empty() {
            continue;
        }
        let sanitized = sanitize_name(&input);
        assert_eq!(sanitize_name(&sanitized), sanitized);
        assert!(sanitized.len() <= input.len());
        assert!(
            sanitized
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-')
        );
        assert_eq!(validate_name(&sanitized).is_ok(), {
            !sanitized.is_empty() && sanitized.len() <= 64 && !sanitized.starts_with('.')
        });
    }
    assert!(validate_name(".hidden").is_err());
    assert!(validate_name("a/b").is_err());
    assert!(validate_name(&"a".repeat(65)).is_err());
    assert!(validate_name("a").is_ok());
}

#[test]
fn stateful_operations_preserve_invariants() {
    let root = TempRoot::new("stateful");
    let repo = init_repo(&root);
    let backend = SimBackend::new();
    let tasks = SimTasks;
    init_sim(&repo, 2);
    assert_invariants(&repo, &backend);
    for seed in [0x1111_2222_3333_4444u64, 0x5555_6666_7777_8888u64] {
        let mut rng = Rng(seed);
        let initial = clone::list(&repo, &backend).unwrap();
        assert!(initial.is_empty());
        let mut active: Vec<String> = Vec::new();
        let mut counter = 0u32;
        for step in 0..14u32 {
            let roll = rng.below(100);
            if roll < 38 {
                counter += 1;
                let branch = format!("feature/t{seed:x}-{counter}");
                let name = format!("clone{seed:x}-{counter}");
                let result = clone::new_clone(&repo, &backend, &tasks, &branch, Some(&name));
                assert!(result.is_ok(), "step {step} new failed: {result:?}");
                active.push(name);
            } else if roll < 66 {
                if !active.is_empty() {
                    let index = rng.below(active.len() as u64) as usize;
                    let name = active.remove(index);
                    let delete_branch = rng.below(2) == 0;
                    let result =
                        trash::remove(&repo, &backend, &tasks, &name, false, delete_branch);
                    assert!(result.is_ok(), "step {step} rm {name} failed: {result:?}");
                }
            } else if roll < 76 {
                if let Some(name) = active.first().cloned() {
                    let wt = repo.clone_worktree(&name);
                    let original = fs::read_to_string(wt.join("src/a.txt")).unwrap();
                    fs::write(wt.join("src/a.txt"), "dirty\n").unwrap();
                    let before = clone::list(&repo, &backend).unwrap().len();
                    let result = trash::remove(&repo, &backend, &tasks, &name, false, false);
                    assert!(result.is_err());
                    assert_eq!(clone::list(&repo, &backend).unwrap().len(), before);
                    assert_admin_matches(&repo, &name);
                    assert!(repo.clone_dir(&name).join("meta").is_file());
                    fs::write(wt.join("src/a.txt"), original).unwrap();
                }
            } else if roll < 88 {
                let content = format!("v{}\n", step + 2);
                fs::write(repo.main_root.join("src/a.txt"), content).unwrap();
                assert!(git::run(&repo.main_root, &["add", "-A"]).is_ok());
                assert!(git::run(&repo.main_root, &["commit", "-qm", "prop move"]).is_ok());
                golden::refresh(&repo, &backend, BuildOptions::default()).unwrap();
            } else {
                pool::refill_try(&repo, &backend).unwrap();
                let _ = gc::run(&repo, &backend).unwrap();
            }
            assert_invariants(&repo, &backend);
            let listed: Vec<String> = clone::list(&repo, &backend)
                .unwrap()
                .into_iter()
                .map(|info| info.meta.name)
                .collect();
            for name in &active {
                assert!(
                    listed.contains(name),
                    "active clone {name} missing after step {step}"
                );
            }
        }
        while let Some(name) = active.pop() {
            trash::remove(&repo, &backend, &tasks, &name, false, false).unwrap();
        }
        assert_invariants(&repo, &backend);
        trash::empty(&repo, &backend).unwrap();
        assert!(trash::list(&repo).unwrap().is_empty());
    }
    golden::deinit(&repo, &backend).unwrap();
    assert!(!repo.state_dir.exists());
    assert!(!repo.clone_root.exists());
    let worktrees = git::run(&repo.main_root, &["worktree", "list", "--porcelain"]).unwrap();
    assert_eq!(worktrees.matches("worktree ").count(), 1);
}

#[test]
fn pool_claim_failure_falls_back_and_leaves_no_stray() {
    let root = TempRoot::new("claimfail");
    let repo = init_repo(&root);
    let backend = SimBackend::new();
    let tasks = SimTasks;
    init_sim(&repo, 1);
    assert_invariants(&repo, &backend);
    backend.fail_pool_claim.set(true);
    let wt = clone::new_clone(&repo, &backend, &tasks, "b1", None).unwrap();
    assert!(wt.is_dir());
    assert_invariants(&repo, &backend);
    let meta = CloneMeta::load(&repo.clone_dir("b1").join("meta")).unwrap();
    assert_eq!(meta.branch, "b1");
    trash::remove(&repo, &backend, &tasks, "b1", false, false).unwrap();
    assert_invariants(&repo, &backend);
}

#[test]
fn trash_relocate_failure_keeps_clone_intact() {
    let root = TempRoot::new("relocatefail");
    let repo = init_repo(&root);
    let backend = SimBackend::new();
    let tasks = SimTasks;
    init_sim(&repo, 1);
    clone::new_clone(&repo, &backend, &tasks, "b1", None).unwrap();
    backend.fail_relocate_calls.set(1);
    let error = trash::remove(&repo, &backend, &tasks, "b1", false, false).unwrap_err();
    assert!(error.contains("relocate"));
    assert!(repo.clone_dir("b1").join("meta").is_file());
    assert!(repo.clone_mount("b1").is_dir());
    assert_admin_matches(&repo, "b1");
    assert_eq!(clone::list(&repo, &backend).unwrap().len(), 1);
    let trash_root = repo.trash_dir();
    if let Ok(mut entries) = fs::read_dir(&trash_root) {
        assert!(entries.next().is_none(), "failed rm left a trash entry");
    }
    assert_invariants(&repo, &backend);
    trash::remove(&repo, &backend, &tasks, "b1", false, false).unwrap();
    assert_invariants(&repo, &backend);
}

#[test]
fn activate_failure_rolls_back_new_completely() {
    let root = TempRoot::new("activatefail");
    let repo = init_repo(&root);
    let backend = SimBackend::new();
    let tasks = SimTasks;
    init_sim(&repo, 1);
    backend.fail_pool_claim.set(true);
    backend.fail_activate.set(true);
    let error = clone::new_clone(&repo, &backend, &tasks, "b1", None).unwrap_err();
    assert!(error.contains("activate"));
    assert!(clone::list(&repo, &backend).unwrap().is_empty());
    assert!(!repo.clone_dir("b1").exists());
    assert!(!repo.clone_mount("b1").exists());
    assert!(!repo.admin_dir(&repo.admin_name("b1")).exists());
    assert!(
        git::run(
            &repo.main_root,
            &["rev-parse", "--verify", "--quiet", "refs/heads/b1"]
        )
        .is_err()
    );
    let wt = clone::new_clone(&repo, &backend, &tasks, "b1", None).unwrap();
    assert!(wt.is_dir());
    clone::new_clone(&repo, &backend, &tasks, "b2", None).unwrap();
    assert_invariants(&repo, &backend);
}

#[test]
fn failed_init_rolls_back_and_allows_retry() {
    let root = TempRoot::new("initfail");
    let repo = init_repo(&root);
    let backend = SimBackend::new();
    let error = golden::init(
        &repo,
        &backend,
        BuildOptions {
            warm_steps: Some(vec![WarmStep::command("echo boom >&2; exit 7")]),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(error.contains("warm step failed"));
    assert!(!repo.state_dir.exists());
    assert!(!repo.clone_root.exists());
    assert!(!repo.current_path().exists());
    let worktrees = git::run(&repo.main_root, &["worktree", "list", "--porcelain"]).unwrap();
    assert_eq!(worktrees.matches("worktree ").count(), 1);
    golden::init(
        &repo,
        &backend,
        BuildOptions {
            pool_depth: Some(1),
            warm_steps: Some(vec![WarmStep::command(WARM)]),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(repo.current_generation().unwrap(), 1);
    assert_invariants(&repo, &backend);
}

#[test]
fn failed_refresh_keeps_old_generation_and_clones() {
    let root = TempRoot::new("refreshfail");
    let repo = init_repo(&root);
    let backend = SimBackend::new();
    let tasks = SimTasks;
    init_sim(&repo, 1);
    clone::new_clone(&repo, &backend, &tasks, "keepme", None).unwrap();
    let old_commit = GoldenMeta::load(&repo.golden_gen_dir(1).join("meta"))
        .unwrap()
        .commit;
    fs::write(repo.main_root.join("src/a.txt"), "v2\n").unwrap();
    assert!(git::run(&repo.main_root, &["add", "-A"]).is_ok());
    assert!(git::run(&repo.main_root, &["commit", "-qm", "c2"]).is_ok());
    backend.fail_golden_begin.set(true);
    assert!(golden::refresh(&repo, &backend, BuildOptions::default()).is_err());
    assert_eq!(repo.current_generation().unwrap(), 1);
    let golden = GoldenMeta::load(&repo.golden_gen_dir(1).join("meta")).unwrap();
    assert_eq!(golden.commit, old_commit);
    assert_invariants(&repo, &backend);
    let wt = repo.clone_worktree("keepme");
    assert_eq!(git::status_porcelain(&wt).unwrap(), "");
    let refreshed = golden::refresh(&repo, &backend, BuildOptions::default()).unwrap();
    assert_eq!(refreshed.generation, 2);
    assert_eq!(repo.current_generation().unwrap(), 2);
    assert_invariants(&repo, &backend);
}

struct NoopTasks;

impl Tasks for NoopTasks {
    fn refill(&self, _repo: &Repo) {}

    fn reap(&self, _repo: &Repo, _trash_entry: &Path) {}
}

#[test]
fn background_tasks_respect_locks_and_deletion() {
    let root = TempRoot::new("background");
    let repo = init_repo(&root);
    let backend = SimBackend::new();
    init_sim(&repo, 1);
    clone::new_clone(&repo, &backend, &NoopTasks, "b1", None).unwrap();
    assert!(!repo.pool_slot_dir(1).join("meta").exists());
    let guard = FileLock::acquire(&repo.state_dir.join("refresh.lock")).unwrap();
    backend.volume_mounted.set(true);
    pool::refill_background(&repo, &backend).unwrap();
    assert!(!repo.pool_slot_dir(1).join("meta").exists());
    drop(guard);
    pool::refill_background(&repo, &backend).unwrap();
    assert!(repo.pool_slot_dir(1).join("meta").is_file());
    assert_invariants(&repo, &backend);
    trash::remove(&repo, &backend, &NoopTasks, "b1", false, false).unwrap();
    let entries: Vec<PathBuf> = fs::read_dir(repo.trash_dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1);
    let before = backend.settle_calls.get();
    let guard = FileLock::acquire(&repo.state_dir.join("refresh.lock")).unwrap();
    trash::reap_background(&repo, &backend, &entries[0]).unwrap();
    assert_eq!(backend.settle_calls.get(), before);
    drop(guard);
    backend.volume_mounted.set(false);
    trash::reap_background(&repo, &backend, &entries[0]).unwrap();
    assert_eq!(backend.settle_calls.get(), before);
    backend.volume_mounted.set(true);
    trash::reap_background(&repo, &backend, &entries[0]).unwrap();
    assert_eq!(backend.settle_calls.get(), before + 1);
    assert!(entries[0].is_dir(), "settle must retain trash for restore");
    assert_invariants(&repo, &backend);
    assert!(trash::restore(&repo, &backend, "b1").is_ok());
    assert_invariants(&repo, &backend);
    trash::remove(&repo, &backend, &NoopTasks, "b1", false, false).unwrap();
    trash::empty(&repo, &backend).unwrap();
    assert!(trash::list(&repo).unwrap().is_empty());
    golden::deinit(&repo, &backend).unwrap();
    assert!(!repo.state_dir.exists());
    pool::refill_background(&repo, &backend).unwrap();
    let fake_entry = root.at(&["fake-trash-entry"]);
    fs::create_dir_all(&fake_entry).unwrap();
    trash::reap_background(&repo, &backend, &fake_entry).unwrap();
    assert!(fake_entry.is_dir());
    assert!(!repo.state_dir.exists());
    assert!(!repo.clone_root.exists());
}

#[test]
fn force_rm_and_mount_ensure_volume_when_detached() {
    let root = TempRoot::new("volumemount");
    let repo = init_repo(&root);
    let backend = SimBackend::new();
    let tasks = SimTasks;
    init_sim(&repo, 1);
    clone::new_clone(&repo, &backend, &tasks, "b1", None).unwrap();
    backend.volume_mounted.set(false);
    let infos = clone::list(&repo, &backend).unwrap();
    assert_eq!(infos.len(), 1);
    assert!(!infos[0].mounted);
    assert!(trash::remove(&repo, &backend, &tasks, "b1", false, false).is_err());
    assert!(trash::remove(&repo, &backend, &tasks, "b1", true, false).is_ok());
    assert_invariants(&repo, &backend);
    backend.volume_mounted.set(false);
    clone::mount(&repo, &backend, None).unwrap();
    assert!(backend.volume_mounted.get());
    assert_invariants(&repo, &backend);
}

#[test]
fn restore_roundtrip_and_conflicts() {
    let root = TempRoot::new("restore");
    let repo = init_repo(&root);
    let backend = SimBackend::new();
    let tasks = SimTasks;
    init_sim(&repo, 1);
    let wt = clone::new_clone(&repo, &backend, &tasks, "b1", None).unwrap();
    let head = git::head_commit(&wt).unwrap();
    trash::remove(&repo, &backend, &tasks, "b1", false, false).unwrap();
    assert!(clone::list(&repo, &backend).unwrap().is_empty());
    assert_eq!(trash::list(&repo).unwrap().len(), 1);
    let restored = trash::restore(&repo, &backend, "b1").unwrap();
    assert_eq!(restored, wt);
    assert_eq!(git::head_commit(&wt).unwrap(), head);
    assert_clean_worktree(&repo, "b1");
    assert_invariants(&repo, &backend);

    fs::write(wt.join("src/a.txt"), "dirty\n").unwrap();
    trash::remove(&repo, &backend, &tasks, "b1", true, false).unwrap();
    let restored = trash::restore(&repo, &backend, "b1").unwrap();
    assert_eq!(
        fs::read_to_string(restored.join("src/a.txt")).unwrap(),
        "dirty\n"
    );
    assert!(!git::status_porcelain(&restored).unwrap().is_empty());
    fs::write(restored.join("src/a.txt"), "v1\n").unwrap();
    assert!(git::status_porcelain(&restored).unwrap().is_empty());

    trash::remove(&repo, &backend, &tasks, "b1", false, true).unwrap();
    assert!(git::branch_head(&repo.main_root, "b1").is_none());
    trash::restore(&repo, &backend, "b1").unwrap();
    assert_eq!(git::branch_head(&repo.main_root, "b1").unwrap(), head);
    assert_clean_worktree(&repo, "b1");

    trash::remove(&repo, &backend, &tasks, "b1", false, false).unwrap();
    let item_id = trash::list(&repo).unwrap()[0].id.clone();
    clone::new_clone_with(
        &repo,
        &backend,
        &tasks,
        "other",
        &clone::NewOptions {
            name: Some("b1".to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    let error = trash::restore(&repo, &backend, &item_id).unwrap_err();
    assert!(error.contains("already exists"));
    trash::remove(&repo, &backend, &tasks, "b1", false, false).unwrap();
    let items = trash::list(&repo).unwrap();
    assert_eq!(items.len(), 2);
    let error = trash::restore(&repo, &backend, "b1").unwrap_err();
    assert!(error.contains("multiple"));
    let newest = items[0].id.clone();
    trash::restore(&repo, &backend, &newest).unwrap();
    trash::empty(&repo, &backend).unwrap();
    assert!(trash::list(&repo).unwrap().is_empty());
    assert_invariants(&repo, &backend);
}

#[test]
fn copy_paths_copy_fresh_from_main_checkout() {
    let root = TempRoot::new("copy");
    let repo = init_repo(&root);
    let backend = SimBackend::new();
    let tasks = SimTasks;
    fs::write(repo.main_root.join(".env.local"), "A=1\n").unwrap();
    assert!(
        golden::init(
            &repo,
            &backend,
            BuildOptions {
                pool_depth: Some(1),
                warm_steps: Some(vec![WarmStep::command(WARM)]),
                copy_paths: Some(vec![".env.local".to_string()]),
                ..Default::default()
            },
        )
        .is_ok()
    );
    let b1 = clone::new_clone(&repo, &backend, &tasks, "b1", None).unwrap();
    assert_eq!(fs::read_to_string(b1.join(".env.local")).unwrap(), "A=1\n");
    assert!(git::status_porcelain(&b1).unwrap().is_empty());
    fs::write(repo.main_root.join(".env.local"), "A=2\n").unwrap();
    let b2 = clone::new_clone(&repo, &backend, &tasks, "b2", None).unwrap();
    assert_eq!(fs::read_to_string(b2.join(".env.local")).unwrap(), "A=2\n");
    assert_eq!(fs::read_to_string(b1.join(".env.local")).unwrap(), "A=1\n");
    assert_invariants(&repo, &backend);
    let _ = tasks;
}

#[test]
fn hook_context_and_rendering_bounds_property() {
    let mut rng = Rng(0x40c0_ffee_2026_0013);
    for iteration in 0..50u32 {
        let count = rng.below(80) as usize;
        let mut clones = Vec::new();
        for index in 0..count {
            let suffix = "é".repeat((rng.below(220) + 1) as usize);
            clones.push(HookClone {
                name: format!("clone-{index:02}"),
                branch: format!("branch/{index:02}"),
                mounted: rng.below(2) == 0,
                path: format!("/tmp/supertree/{iteration}/{index}/{suffix}"),
            });
        }
        let current = if count == 0 {
            "main checkout".to_string()
        } else {
            "clone `clone-00` (branch `branch/00`)".to_string()
        };
        let text = hooks::render_context("demo", iteration + 1, &current, &clones);
        assert_eq!(
            text,
            hooks::render_context("demo", iteration + 1, &current, &clones)
        );
        assert!(text.len() <= hooks::HOOK_CONTEXT_MAX_BYTES);
        assert!(text.contains(&format!("golden generation {}", iteration + 1)));
        assert!(text.contains("rules:"));
        assert!(text.lines().count() <= hooks::HOOK_CONTEXT_CLONES_MAX + 7);
        assert!(
            text.lines()
                .all(|line| line.chars().count() <= hooks::HOOK_LINE_MAX_CHARS)
        );
        if count > hooks::HOOK_CONTEXT_CLONES_MAX {
            assert!(text.contains("more clone(s) omitted"));
        }
    }
    let small = vec![
        HookClone {
            name: "alpha".to_string(),
            branch: "feature/a".to_string(),
            mounted: true,
            path: "/tmp/repo/alpha".to_string(),
        },
        HookClone {
            name: "beta".to_string(),
            branch: "feature/b".to_string(),
            mounted: false,
            path: "/tmp/repo/beta".to_string(),
        },
    ];
    let text = hooks::render_context("demo", 3, "main checkout", &small);
    assert!(text.contains("repo `demo`, golden generation 3"));
    assert!(text.contains("current checkout: main checkout"));
    assert!(text.contains("- alpha [branch feature/a] mounted: /tmp/repo/alpha"));
    assert!(text.contains("- beta [branch feature/b] detached: /tmp/repo/beta"));
    assert!(text.contains("supertree new"));
    assert!(text.contains("git worktree remove"));
    assert!(text.contains("supertree rm"));
    assert!(text.contains("supertree checkpoint"));
    assert!(text.contains("supertree rewind"));
    assert!(!text.contains("omitted"));

    let binary = Path::new("/tmp/supertree 'bin' dir/supertree");
    let script = hooks::render_claude_hook_script(binary).unwrap();
    assert!(script.starts_with("#!/bin/sh\n"));
    assert!(script.contains(hooks::HOOK_SCRIPT_MARKER));
    assert!(script.contains(" hook context\n"));
    assert!(script.contains("supertree '\\''bin'\\'' dir"));
    assert!(script.len() <= hooks::HOOK_SCRIPT_MAX_BYTES);
    assert!(hooks::render_claude_hook_script(Path::new("/tmp/bad\npath")).is_err());
    assert!(
        hooks::render_claude_hook_script(&PathBuf::from(format!("/tmp/{}", "x".repeat(4096))))
            .is_err()
    );
    let script_path = Path::new("/tmp/repo \"q\" \\ hooks/context.sh");
    let settings = hooks::render_claude_settings(script_path).unwrap();
    assert!(settings.contains("\"SessionStart\""));
    assert!(settings.contains("startup|resume|clear|compact|fork"));
    assert!(settings.contains("\"command\": \"/bin/sh\""));
    assert!(settings.contains("\"args\""));
    assert!(settings.contains("\\\"q\\\""));
    assert!(settings.contains("\\\\ hooks"));
    assert!(settings.len() <= hooks::HOOK_SETTINGS_MAX_BYTES);
    assert!(hooks::render_claude_settings(Path::new("/tmp/bad\nsettings")).is_err());
    let plugin = hooks::render_opencode_plugin(binary).unwrap();
    assert!(plugin.contains(hooks::OPENCODE_PLUGIN_MARKER));
    assert!(plugin.contains("Plugin.define"));
    assert!(plugin.contains("id: \"supertree\""));
    assert!(plugin.contains("session.hook(\"context\""));
    assert!(plugin.contains("execFile(BINARY, [\"hook\", \"context\"]"));
    assert!(plugin.contains("\"/tmp/supertree 'bin' dir/supertree\""));
    assert!(plugin.len() <= hooks::OPENCODE_PLUGIN_MAX_BYTES);
    assert_eq!(plugin, hooks::render_opencode_plugin(binary).unwrap());
    assert!(hooks::render_opencode_plugin(Path::new("/tmp/bad\npath")).is_err());
    assert!(
        hooks::render_opencode_plugin(&PathBuf::from(format!("/tmp/{}", "x".repeat(4096))))
            .is_err()
    );
}

#[test]
fn macos_image_format_selection_and_probe_property() {
    let mut rng = Rng(0xa51f_2026_2600_0001);
    let requests: [Option<&str>; 8] = [
        None,
        Some("auto"),
        Some(""),
        Some("sparse"),
        Some("ASIF"),
        Some(" Sparse "),
        Some("asif"),
        Some("auto"),
    ];
    for _ in 0..120u32 {
        let request = *rng.pick(&requests);
        let parsed = macos_image::parse_image_request(request).unwrap();
        let expected_request = match request.map(|value| value.trim().to_ascii_lowercase()) {
            None => None,
            Some(value) if value.is_empty() || value == "auto" => None,
            Some(value) if value == "asif" => Some(MacosImageFormat::Asif),
            Some(value) if value == "sparse" => Some(MacosImageFormat::Sparse),
            Some(_) => unreachable!(),
        };
        assert_eq!(parsed, expected_request);
        let supported = rng.below(2) == 0;
        let selected = macos_image::select_image_format(parsed, supported);
        match (parsed, supported) {
            (Some(MacosImageFormat::Sparse), true) => {
                assert_eq!(selected, MacosImageFormat::Sparse)
            }
            (Some(MacosImageFormat::Sparse), false) => {
                assert_eq!(selected, MacosImageFormat::Sparse)
            }
            (Some(MacosImageFormat::Asif), true) => {
                assert_eq!(selected, MacosImageFormat::Asif)
            }
            (Some(MacosImageFormat::Asif), false) => {
                assert_eq!(selected, MacosImageFormat::Sparse)
            }
            (None, true) => assert_eq!(selected, MacosImageFormat::Asif),
            (None, false) => assert_eq!(selected, MacosImageFormat::Sparse),
        }
    }
    assert!(macos_image::parse_image_request(Some("bogus")).is_err());
    assert!(macos_image::parse_image_request(Some(&"x".repeat(4097))).is_err());
    assert!(
        macos_image::parse_image_request(Some("auto"))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        macos_image::parse_image_request(Some("ASIF")).unwrap(),
        Some(MacosImageFormat::Asif)
    );
    assert!(macos_image::help_mentions_asif(
        "  -f, --format <format>  one of [\"RAW\", \"ASIF\", \"UDSB\"]"
    ));
    assert!(macos_image::help_mentions_asif("format = asif"));
    assert!(!macos_image::help_mentions_asif(
        "  -f, --format <format>  one of [\"RAW\", \"UDSB\"]"
    ));
    assert!(!macos_image::help_mentions_asif("basif is not asiff"));
    assert_eq!(MacosImageFormat::Asif.label(), "asif");
    assert_eq!(MacosImageFormat::Sparse.label(), "sparseimage");
    assert_ne!(
        MacosImageFormat::Asif.file_name(),
        MacosImageFormat::Sparse.file_name()
    );
    assert!(MacosImageFormat::Asif.file_name().ends_with(".asif"));
    assert!(
        MacosImageFormat::Sparse
            .file_name()
            .ends_with(".sparseimage")
    );
    for supported in [false, true] {
        assert_eq!(
            macos_image::select_image_format(Some(MacosImageFormat::Sparse), supported),
            MacosImageFormat::Sparse
        );
    }
}

#[test]
fn tui_navigation_render_and_decode_property() {
    let mut clones = Vec::new();
    for index in 0..20u32 {
        clones.push(TuiClone {
            name: format!("alpha-{index:02}"),
            branch: format!("branch-{index:02}"),
            mounted: index % 2 == 0,
            path: format!("/tmp/supertree/alpha-{index:02}/demo"),
        });
    }
    let mut state = TuiState::new(clones.clone()).unwrap();
    assert_eq!(state.selected(), 0);
    let first = state.render();
    assert!(first.contains("alpha-00"));
    assert!(first.contains("alpha-11"));
    assert!(!first.contains("alpha-12"));
    assert!(first.lines().count() <= tui::TUI_ROWS_MAX + 4);
    assert!(
        first
            .lines()
            .all(|line| line.chars().count() <= tui::TUI_LINE_WIDTH)
    );
    for _ in 0..50 {
        assert_eq!(state.handle(TuiKey::Down), tui::TuiAction::None);
    }
    assert_eq!(state.selected(), 19);
    let last = state.render();
    assert!(last.contains("alpha-19"));
    assert!(last.lines().any(|line| line.starts_with("> alpha-19")));
    assert!(!last.contains("> alpha-11"));
    assert_eq!(
        state.handle(TuiKey::Mount),
        tui::TuiAction::Mount("alpha-19".to_string())
    );
    assert_eq!(state.handle(TuiKey::Remove), tui::TuiAction::None);
    assert!(state.message().contains("press y to confirm"));
    assert_eq!(state.handle(TuiKey::Down), tui::TuiAction::None);
    assert_eq!(state.selected(), 19);
    assert!(state.message().contains("cancelled"));
    assert_eq!(state.handle(TuiKey::Remove), tui::TuiAction::None);
    assert_eq!(
        state.handle(TuiKey::Confirm),
        tui::TuiAction::Remove("alpha-19".to_string())
    );
    assert_eq!(state.handle(TuiKey::Confirm), tui::TuiAction::None);
    assert!(state.message().contains("nothing to confirm"));
    assert_eq!(state.handle(TuiKey::Refresh), tui::TuiAction::Refresh);
    assert_eq!(state.handle(TuiKey::Up), tui::TuiAction::None);
    assert_eq!(state.selected(), 18);

    state
        .replace_clones(vec![TuiClone {
            name: "only".to_string(),
            branch: "main".to_string(),
            mounted: true,
            path: "/tmp/supertree/only/demo".to_string(),
        }])
        .unwrap();
    assert_eq!(state.selected(), 0);
    let single = state.render();
    assert!(single.contains("> only"));
    assert!(single.contains("mounted"));
    assert!(
        single
            .lines()
            .all(|line| line.chars().count() <= tui::TUI_LINE_WIDTH)
    );

    let mut empty = TuiState::new(Vec::new()).unwrap();
    assert_eq!(empty.handle(TuiKey::Down), tui::TuiAction::None);
    assert_eq!(empty.handle(TuiKey::Up), tui::TuiAction::None);
    assert_eq!(empty.handle(TuiKey::Mount), tui::TuiAction::None);
    assert_eq!(empty.handle(TuiKey::Remove), tui::TuiAction::None);
    assert!(empty.message().contains("no clone selected"));
    assert_eq!(empty.handle(TuiKey::Refresh), tui::TuiAction::Refresh);
    assert!(empty.render().contains("(no clones)"));
    assert_eq!(empty.handle(TuiKey::Quit), tui::TuiAction::Quit);
    assert!(empty.quit());
    assert_eq!(empty.handle(TuiKey::Mount), tui::TuiAction::Quit);

    let too_many = vec![clones[0].clone(); tui::TUI_CLONES_MAX + 1];
    assert!(TuiState::new(too_many.clone()).is_err());
    assert!(state.replace_clones(too_many).is_err());
    assert_eq!(
        tui::decode_input(b"jkmrdyqnq\x03\x1b[A\x1b[Bx z\n").unwrap(),
        vec![
            TuiKey::Down,
            TuiKey::Up,
            TuiKey::Mount,
            TuiKey::Refresh,
            TuiKey::Remove,
            TuiKey::Confirm,
            TuiKey::Quit,
            TuiKey::Cancel,
            TuiKey::Quit,
            TuiKey::Quit,
            TuiKey::Up,
            TuiKey::Down,
            TuiKey::Cancel,
            TuiKey::Cancel,
        ]
    );
    assert!(tui::decode_input(&vec![b'j'; tui::TUI_INPUT_MAX_BYTES + 1]).is_err());
}

#[test]
fn fast_repo_discovery_and_refs_match_git_property() {
    let root = TempRoot::new("fast-git");
    let repo = init_repo(&root);
    let main = repo.main_root.clone();
    let linked = root.at(&["linked"]);
    git::run(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "linked-branch",
            linked.to_str().unwrap(),
        ],
    )
    .unwrap();
    fs::create_dir_all(linked.join("src")).unwrap();
    let head = git::head_commit(&main).unwrap();
    git::create_branch(&main, "fast-loose", &head).unwrap();
    git::create_branch(&main, "fast-packed", &head).unwrap();
    git::run(&main, &["pack-refs", "--all"]).unwrap();
    for dir in [
        main.clone(),
        main.join("src"),
        linked.clone(),
        linked.join("src"),
    ] {
        let discovered = Repo::discover_in(&dir).unwrap();
        let common = git::run(
            &dir,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .unwrap();
        assert_eq!(discovered.common_dir, PathBuf::from(common.trim()));
        assert_eq!(discovered.main_root, main);
        assert_eq!(
            discovered.state_dir,
            discovered.common_dir.join("supertree")
        );
        assert_eq!(
            discovered.clone_root,
            discovered
                .main_root
                .parent()
                .unwrap()
                .join(format!("{}.supertree", discovered.repo_name))
        );
    }
    for branch in ["main", "fast-loose", "fast-packed", "linked-branch"] {
        let expected = git::run(
            &main,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ],
        )
        .unwrap();
        assert_eq!(
            git::branch_head(&main, branch).unwrap(),
            expected.trim(),
            "branch {branch}"
        );
    }
    assert!(git::branch_head(&main, "does-not-exist").is_none());
    assert_eq!(git::head_commit(&main).unwrap(), head);
    assert_eq!(git::head_commit(&linked).unwrap(), head);
    git::run(&linked, &["checkout", "--detach", "-q", &head]).unwrap();
    assert_eq!(git::head_commit(&linked).unwrap(), head);
    git::run(
        &main,
        &["worktree", "remove", "--force", linked.to_str().unwrap()],
    )
    .unwrap();
    let missing = main.join("does-not-exist");
    assert!(Repo::discover_in(&missing).is_err());
}

#[test]
fn copy_directories_and_globs_property() {
    let root = TempRoot::new("copyglob");
    let repo = init_repo(&root);
    let source = &repo.main_root;
    fs::write(source.join(".env.local"), "A=1\n").unwrap();
    fs::write(source.join(".env.staging"), "STAGE=1\n").unwrap();
    fs::create_dir_all(source.join("secrets/config/nested")).unwrap();
    fs::create_dir_all(source.join("secrets/config/empty")).unwrap();
    fs::create_dir_all(source.join("secrets/deep/one")).unwrap();
    fs::create_dir_all(source.join("secrets/deep/two")).unwrap();
    fs::write(source.join("secrets/config/app.toml"), "app=1\n").unwrap();
    fs::write(source.join("secrets/config/nested/n.conf"), "n=1\n").unwrap();
    fs::write(source.join("secrets/root.txt"), "root\n").unwrap();
    fs::write(source.join("secrets/root2.txt"), "root2\n").unwrap();
    fs::write(source.join("secrets/root.log"), "log\n").unwrap();
    fs::write(source.join("secrets/top.json"), "top\n").unwrap();
    fs::write(source.join("secrets/deep/one/a.json"), "a\n").unwrap();
    fs::write(source.join("secrets/deep/two/b.json"), "b\n").unwrap();
    fs::write(source.join("secrets/deep/two/c.txt"), "c\n").unwrap();
    symlink("../root.txt", source.join("secrets/config/link")).unwrap();

    let destination = root.at(&["dest"]);
    local::copy_local_files(
        &repo,
        &[
            ".env*".to_string(),
            "secrets/config".to_string(),
            "secrets/*.txt".to_string(),
            "secrets/**/*.json".to_string(),
            "missing/*.js".to_string(),
            "missing-literal".to_string(),
        ],
        &destination,
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(destination.join(".env.local")).unwrap(),
        "A=1\n"
    );
    assert_eq!(
        fs::read_to_string(destination.join(".env.staging")).unwrap(),
        "STAGE=1\n"
    );
    assert_eq!(
        fs::read_to_string(destination.join("secrets/config/app.toml")).unwrap(),
        "app=1\n"
    );
    assert_eq!(
        fs::read_to_string(destination.join("secrets/config/nested/n.conf")).unwrap(),
        "n=1\n"
    );
    assert!(destination.join("secrets/config/empty").is_dir());
    let link = destination.join("secrets/config/link");
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(&link).unwrap(), PathBuf::from("../root.txt"));
    assert_eq!(
        fs::read_to_string(destination.join("secrets/root.txt")).unwrap(),
        "root\n"
    );
    assert_eq!(
        fs::read_to_string(destination.join("secrets/root2.txt")).unwrap(),
        "root2\n"
    );
    assert!(!destination.join("secrets/root.log").exists());
    assert_eq!(
        fs::read_to_string(destination.join("secrets/top.json")).unwrap(),
        "top\n"
    );
    assert_eq!(
        fs::read_to_string(destination.join("secrets/deep/one/a.json")).unwrap(),
        "a\n"
    );
    assert_eq!(
        fs::read_to_string(destination.join("secrets/deep/two/b.json")).unwrap(),
        "b\n"
    );
    assert!(!destination.join("secrets/deep/two/c.txt").exists());
    assert!(!destination.join("missing").exists());

    fs::write(source.join(".env.local"), "A=2\n").unwrap();
    local::copy_local_files(&repo, &[".env*".to_string()], &destination).unwrap();
    assert_eq!(
        fs::read_to_string(destination.join(".env.local")).unwrap(),
        "A=2\n"
    );

    let starstar_dest = root.at(&["starstar"]);
    local::copy_local_files(&repo, &["secrets/config/**".to_string()], &starstar_dest).unwrap();
    assert_eq!(
        fs::read_to_string(starstar_dest.join("secrets/config/app.toml")).unwrap(),
        "app=1\n"
    );
    assert!(starstar_dest.join("secrets/config/empty").is_dir());

    let wildcard_dest = root.at(&["wildcard"]);
    local::copy_local_files(&repo, &["*".to_string()], &wildcard_dest).unwrap();
    assert!(!wildcard_dest.join(".git").exists());
    assert!(wildcard_dest.join("src/a.txt").is_file());
    assert!(wildcard_dest.join("secrets/config/app.toml").is_file());
}

#[test]
fn copy_bounds_are_enforced() {
    let root = TempRoot::new("copybounds");
    let repo = init_repo(&root);
    let destination = root.at(&["dest"]);
    let many = repo.main_root.join("many");
    fs::create_dir_all(&many).unwrap();
    for index in 0..(local::COPY_MATCHES_MAX + 1) {
        fs::write(many.join(format!("f-{index:04}.txt")), b"x").unwrap();
    }
    let error = local::copy_local_files(&repo, &["many/*.txt".to_string()], &destination)
        .expect_err("match bound expected");
    assert!(error.contains("matched more than"), "error was {error}");

    let bulk = repo.main_root.join("bulk");
    fs::create_dir_all(&bulk).unwrap();
    for index in 0..=local::COPY_ENTRIES_MAX {
        fs::write(bulk.join(format!("f-{index:04}.txt")), b"x").unwrap();
    }
    let error = local::copy_local_files(&repo, &["bulk".to_string()], &destination)
        .expect_err("entry bound expected");
    assert!(error.contains("bound"), "error was {error}");

    let mut deep = repo.main_root.join("deep");
    for _ in 0..65 {
        deep = deep.join("d");
    }
    fs::create_dir_all(&deep).unwrap();
    fs::write(deep.join("leaf.txt"), b"x").unwrap();
    let error = local::copy_local_files(&repo, &["deep".to_string()], &destination)
        .expect_err("depth bound expected");
    assert!(error.contains("depth bound"), "error was {error}");
}

#[test]
fn new_base_and_existing_branch_property() {
    let root = TempRoot::new("newmode");
    let repo = init_repo(&root);
    let backend = SimBackend::new();
    let tasks = SimTasks;
    init_sim(&repo, 1);
    let c1 = git::head_commit(&repo.main_root).unwrap();
    assert!(git::run(&repo.main_root, &["checkout", "-q", "-b", "side"]).is_ok());
    fs::write(repo.main_root.join("src/a.txt"), "side\n").unwrap();
    assert!(git::run(&repo.main_root, &["add", "-A"]).is_ok());
    assert!(git::run(&repo.main_root, &["commit", "-qm", "side"]).is_ok());
    assert!(git::run(&repo.main_root, &["checkout", "-q", "main"]).is_ok());
    fs::write(repo.main_root.join("src/a.txt"), "main2\n").unwrap();
    assert!(git::run(&repo.main_root, &["add", "-A"]).is_ok());
    assert!(git::run(&repo.main_root, &["commit", "-qm", "main2"]).is_ok());
    let c2 = git::head_commit(&repo.main_root).unwrap();
    let golden_commit = GoldenMeta::load(&repo.golden_gen_dir(1).join("meta"))
        .unwrap()
        .commit;
    assert_eq!(golden_commit, c1);

    let existing = clone::new_clone_with(
        &repo,
        &backend,
        &tasks,
        "side",
        &clone::NewOptions {
            existing: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        git::head_commit(&existing).unwrap(),
        git::branch_head(&repo.main_root, "side").unwrap()
    );
    assert_eq!(
        fs::read_to_string(existing.join("src/a.txt")).unwrap(),
        "side\n"
    );
    assert!(git::status_porcelain(&existing).unwrap().is_empty());
    assert_eq!(
        fs::read_to_string(existing.join("node_modules/x.js")).unwrap(),
        "installed\n"
    );
    let duplicate = clone::new_clone_with(
        &repo,
        &backend,
        &tasks,
        "side",
        &clone::NewOptions {
            name: Some("side2".to_string()),
            existing: true,
            ..Default::default()
        },
    );
    assert!(duplicate.is_err());
    let main_existing = clone::new_clone_with(
        &repo,
        &backend,
        &tasks,
        "main",
        &clone::NewOptions {
            name: Some("maincopy".to_string()),
            existing: true,
            ..Default::default()
        },
    );
    assert!(main_existing.is_err());
    let based = clone::new_clone_with(
        &repo,
        &backend,
        &tasks,
        "from-base",
        &clone::NewOptions {
            base: Some(c2.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(git::head_commit(&based).unwrap(), c2);
    assert_eq!(
        fs::read_to_string(based.join("src/a.txt")).unwrap(),
        "main2\n"
    );
    assert!(git::status_porcelain(&based).unwrap().is_empty());
    assert_eq!(
        fs::read_to_string(based.join("node_modules/x.js")).unwrap(),
        "installed\n"
    );
    assert!(
        clone::new_clone_with(
            &repo,
            &backend,
            &tasks,
            "bad",
            &clone::NewOptions {
                base: Some(c1),
                existing: true,
                ..Default::default()
            }
        )
        .is_err()
    );
    assert_invariants(&repo, &backend);
}

#[test]
fn fork_preserves_commits_and_uncommitted_changes() {
    let root = TempRoot::new("fork");
    let repo = init_repo(&root);
    let backend = SimBackend::new();
    let tasks = SimTasks;
    init_sim(&repo, 1);
    let source = clone::new_clone(&repo, &backend, &tasks, "src", None).unwrap();
    fs::write(source.join("src/a.txt"), "committed\n").unwrap();
    assert!(git::run(&source, &["add", "-A"]).is_ok());
    assert!(git::run(&source, &["commit", "-qm", "work"]).is_ok());
    let source_head = git::head_commit(&source).unwrap();
    fs::write(source.join("src/a.txt"), "dirty-fork\n").unwrap();
    let fork = clone::fork_clone(&repo, &backend, "src", "fork-branch", None).unwrap();
    assert_ne!(fork, source);
    assert_eq!(git::head_commit(&fork).unwrap(), source_head);
    assert_eq!(
        git::branch_head(&repo.main_root, "fork-branch").unwrap(),
        source_head
    );
    assert_eq!(
        fs::read_to_string(fork.join("src/a.txt")).unwrap(),
        "dirty-fork\n"
    );
    assert!(!git::status_porcelain(&fork).unwrap().is_empty());
    assert_eq!(
        fs::read_to_string(fork.join("node_modules/x.js")).unwrap(),
        "installed\n"
    );
    assert_eq!(git::head_commit(&source).unwrap(), source_head);
    assert_invariants(&repo, &backend);
    assert!(clone::fork_clone(&repo, &backend, "missing", "other-fork", None).is_err());
    assert!(clone::fork_clone(&repo, &backend, "src", "fork-branch", Some("fork-second")).is_err());
    assert_eq!(
        git::branch_head(&repo.main_root, "fork-branch").unwrap(),
        source_head
    );
    assert!(!repo.clone_dir("fork-second").exists());
    assert_invariants(&repo, &backend);
    trash::remove(&repo, &backend, &tasks, "src", true, false).unwrap();
    trash::remove(&repo, &backend, &tasks, "fork-branch", true, false).unwrap();
    trash::empty(&repo, &backend).unwrap();
    golden::deinit(&repo, &backend).unwrap();
}

#[test]
fn command_runner_enforces_timeout_and_captures_output() {
    use std::process::Command;
    use std::time::{Duration, Instant};
    let ok = {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf out; printf err >&2"]);
        supertree_core::util::run_command(command, "test command", Duration::from_secs(2)).unwrap()
    };
    assert!(ok.status.success());
    assert_eq!(String::from_utf8_lossy(&ok.stdout), "out");
    assert_eq!(String::from_utf8_lossy(&ok.stderr), "err");
    let failed = {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf problem >&2; exit 3"]);
        supertree_core::util::run_command(command, "failing command", Duration::from_secs(2))
            .unwrap()
    };
    assert!(!failed.status.success());
    assert_eq!(String::from_utf8_lossy(&failed.stderr), "problem");
    let started = Instant::now();
    let mut slow = Command::new("/bin/sh");
    slow.args(["-c", "(sleep 5) & wait"]);
    let error = supertree_core::util::run_command(slow, "slow command", Duration::from_millis(120))
        .err()
        .expect("timeout expected");
    assert!(error.contains("timed out"), "unexpected error: {error}");
    assert!(started.elapsed() < Duration::from_secs(2));
    let mut big = Command::new("/bin/sh");
    big.args(["-c", "yes x | head -c 1000000"]);
    let result =
        supertree_core::util::run_command(big, "large output", Duration::from_secs(2)).unwrap();
    assert!(result.status.success());
    assert_eq!(result.stdout.len(), 1_000_000);
}

#[test]
fn gc_purges_expired_trash_and_cleans_stale_clone_artifacts() {
    let root = TempRoot::new("gc");
    let repo = init_repo(&root);
    let backend = SimBackend::new();
    let tasks = SimTasks;
    init_sim(&repo, 1);
    clone::new_clone(&repo, &backend, &tasks, "recent", None).unwrap();
    trash::remove(&repo, &backend, &tasks, "recent", false, false).unwrap();
    clone::new_clone(&repo, &backend, &tasks, "old", None).unwrap();
    trash::remove(&repo, &backend, &tasks, "old", false, false).unwrap();
    let items = trash::list(&repo).unwrap();
    assert_eq!(items.len(), 2);
    let old_id = items
        .iter()
        .find(|item| item.entry.name == "old")
        .unwrap()
        .id
        .clone();
    let old_path = repo.trash_dir().join(&old_id).join("entry");
    let mut data = TrashEntry::load(&old_path).unwrap();
    data.created_at = 1;
    data.save(&old_path).unwrap();

    let golden_dir = repo.clone_root.join(".sim-golden/gen-1");
    let ghost_state = repo.clone_dir("ghost");
    fs::create_dir_all(&ghost_state).unwrap();
    fs::write(ghost_state.join("creating.lock"), b"").unwrap();
    copy_tree(&golden_dir, &repo.clone_mount("ghost")).unwrap();
    let ghost_wt = repo.clone_worktree("ghost");
    let golden_index = repo.golden_gen_dir(1).join("index");
    git::register_worktree(
        &repo.common_dir,
        &repo.admin_name("ghost"),
        &ghost_wt,
        "ref: refs/heads/ghost
",
        &golden_index,
        "test",
    )
    .unwrap();
    let active_state = repo.clone_dir("active");
    fs::create_dir_all(&active_state).unwrap();
    let active_lock = FileLock::acquire(&active_state.join("creating.lock")).unwrap();
    git::register_worktree(
        &repo.common_dir,
        &repo.admin_name("active"),
        &repo.clone_worktree("active"),
        "ref: refs/heads/active
",
        &golden_index,
        "test",
    )
    .unwrap();
    fs::create_dir_all(repo.pool_slot_dir(1)).unwrap();
    let marker = repo.pool_slot_dir(1).join("claiming");
    fs::write(&marker, b"1").unwrap();
    let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(1200);
    let marker_file = fs::OpenOptions::new().write(true).open(&marker).unwrap();
    marker_file.set_modified(old_time).unwrap();

    let report = gc::run(&repo, &backend).unwrap();
    assert_eq!(report.trash_checked, 2);
    assert_eq!(report.trash_purged, 1);
    assert_eq!(report.stale_clones, 1);
    assert_eq!(report.stale_pool_slots, 1);
    let remaining = trash::list(&repo).unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].entry.name, "recent");
    assert!(!ghost_state.exists());
    assert!(!repo.admin_dir(&repo.admin_name("ghost")).exists());
    assert!(!repo.clone_mount("ghost").exists());
    assert!(repo.admin_dir(&repo.admin_name("active")).exists());
    assert!(!repo.pool_slot_dir(1).exists());
    drop(active_lock);
    let report = gc::run(&repo, &backend).unwrap();
    assert_eq!(report.stale_clones, 1);
    assert!(!active_state.exists());
    assert!(trash::restore(&repo, &backend, "recent").is_ok());
    trash::empty(&repo, &backend).unwrap();
    assert!(trash::list(&repo).unwrap().is_empty());
}

#[test]
fn gc_cleans_orphan_branches_only_when_stale_unmoved_and_unused() {
    let root = TempRoot::new("orphan-branches");
    let repo = init_repo(&root);
    let backend = SimBackend::new();
    let tasks = SimTasks;
    init_sim(&repo, 1);
    let c1 = git::head_commit(&repo.main_root).unwrap();
    let golden_index = repo.golden_gen_dir(1).join("index");

    git::create_branch(&repo.main_root, "ghost", &c1).unwrap();
    let ghost_state = repo.clone_dir("ghost");
    fs::create_dir_all(&ghost_state).unwrap();
    CreatingMeta {
        branch: "ghost".to_string(),
        head: c1.clone(),
    }
    .save(&ghost_state.join("creating"))
    .unwrap();

    git::create_branch(&repo.main_root, "active", &c1).unwrap();
    let active_state = repo.clone_dir("active");
    fs::create_dir_all(&active_state).unwrap();
    CreatingMeta {
        branch: "active".to_string(),
        head: c1.clone(),
    }
    .save(&active_state.join("creating"))
    .unwrap();
    let active_lock = FileLock::acquire(&active_state.join("creating.lock")).unwrap();
    git::register_worktree(
        &repo.common_dir,
        &repo.admin_name("active"),
        &repo.clone_worktree("active"),
        "ref: refs/heads/active
",
        &golden_index,
        "test",
    )
    .unwrap();

    git::create_branch(&repo.main_root, "moved", &c1).unwrap();
    let moved_state = repo.clone_dir("moved");
    fs::create_dir_all(&moved_state).unwrap();
    CreatingMeta {
        branch: "moved".to_string(),
        head: c1.clone(),
    }
    .save(&moved_state.join("creating"))
    .unwrap();
    fs::write(repo.main_root.join("src/a.txt"), "c2\n").unwrap();
    assert!(git::run(&repo.main_root, &["add", "-A"]).is_ok());
    assert!(git::run(&repo.main_root, &["commit", "-qm", "c2"]).is_ok());
    let c2 = git::head_commit(&repo.main_root).unwrap();
    git::update_branch_ref(&repo.main_root, "moved", &c2, &c1).unwrap();

    let held_state = repo.clone_dir("held-main");
    fs::create_dir_all(&held_state).unwrap();
    let main_head = git::branch_head(&repo.main_root, "main").unwrap();
    CreatingMeta {
        branch: "main".to_string(),
        head: main_head.clone(),
    }
    .save(&held_state.join("creating"))
    .unwrap();

    git::create_branch(&repo.main_root, "corrupt", &c1).unwrap();
    let corrupt_state = repo.clone_dir("corrupt");
    fs::create_dir_all(&corrupt_state).unwrap();
    fs::write(corrupt_state.join("creating"), b"not a key value file\n").unwrap();

    let report = gc::run(&repo, &backend).unwrap();
    assert_eq!(report.stale_clones, 4);
    assert!(!ghost_state.exists());
    assert!(git::branch_head(&repo.main_root, "ghost").is_none());
    assert!(!moved_state.exists());
    assert_eq!(git::branch_head(&repo.main_root, "moved").unwrap(), c2);
    assert!(!held_state.exists());
    assert_eq!(
        git::branch_head(&repo.main_root, "main").unwrap(),
        main_head
    );
    assert!(!corrupt_state.exists());
    assert_eq!(git::branch_head(&repo.main_root, "corrupt").unwrap(), c1);
    assert!(active_state.exists());
    assert!(repo.admin_dir(&repo.admin_name("active")).exists());
    assert_eq!(git::branch_head(&repo.main_root, "active").unwrap(), c1);

    drop(active_lock);
    let report = gc::run(&repo, &backend).unwrap();
    assert_eq!(report.stale_clones, 1);
    assert!(!active_state.exists());
    assert!(!repo.admin_dir(&repo.admin_name("active")).exists());
    assert!(git::branch_head(&repo.main_root, "active").is_none());

    let before = git::branch_head(&repo.main_root, "main").unwrap();
    assert!(clone::new_clone(&repo, &backend, &tasks, "main", None).is_err());
    assert_eq!(git::branch_head(&repo.main_root, "main").unwrap(), before);
    assert!(!repo.clone_dir("main").exists());
    golden::deinit(&repo, &backend).unwrap();
}

#[test]
fn toolchain_detection_property() {
    let root = TempRoot::new("detect");
    let dir = root.at(&["repo"]);
    fs::create_dir_all(&dir).unwrap();
    let mut rng = Rng(0xfeed_face_cafe_beef);
    for iteration in 0..40u32 {
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let package = rng.below(2) == 0;
        let pnpm = rng.below(2) == 0;
        let yarn = rng.below(2) == 0;
        let npm = rng.below(2) == 0;
        let bun = rng.below(2) == 0;
        let uv = rng.below(2) == 0;
        let poetry = rng.below(2) == 0;
        let bundle = rng.below(2) == 0;
        let go = rng.below(2) == 0;
        let composer = rng.below(2) == 0;
        if package {
            fs::write(dir.join("package.json"), "{}\n").unwrap();
        }
        if pnpm {
            fs::write(dir.join("pnpm-lock.yaml"), "\n").unwrap();
        }
        if yarn {
            fs::write(dir.join("yarn.lock"), "\n").unwrap();
        }
        if npm {
            fs::write(dir.join("package-lock.json"), "{}\n").unwrap();
        }
        if bun {
            fs::write(dir.join("bun.lock"), "\n").unwrap();
        }
        if uv {
            fs::write(dir.join("uv.lock"), "\n").unwrap();
        }
        if poetry {
            fs::write(dir.join("poetry.lock"), "\n").unwrap();
        }
        if bundle {
            fs::write(dir.join("Gemfile.lock"), "\n").unwrap();
        }
        if go {
            fs::write(dir.join("go.mod"), "module x\n").unwrap();
            fs::write(dir.join("go.sum"), "\n").unwrap();
        }
        if composer {
            fs::write(dir.join("composer.lock"), "{}\n").unwrap();
        }
        let tool_on = |tool: &str| -> bool {
            match tool {
                "pnpm" => pnpm && iteration % 3 != 0,
                "yarn" => yarn && iteration % 2 == 0,
                "npm" => npm,
                "bun" => bun,
                "uv" => uv && iteration % 5 != 0,
                "poetry" => poetry,
                "bundle" => bundle,
                "go" => go,
                "composer" => composer,
                _ => false,
            }
        };
        let detected_steps = supertree_core::local::detect_warm_steps_with(&dir, &tool_on);
        let detected: Vec<String> = detected_steps
            .iter()
            .map(|step| step.command.clone())
            .collect();
        let js_detected = detected.iter().any(|cmd| {
            cmd.starts_with("pnpm ")
                || cmd.starts_with("yarn ")
                || cmd == "npm ci"
                || cmd.starts_with("bun ")
        });
        if js_detected {
            assert!(package && (pnpm || yarn || npm || bun));
        }
        if detected.iter().any(|cmd| cmd.starts_with("uv ")) {
            assert!(uv && iteration % 5 != 0);
        }
        if detected.iter().any(|cmd| cmd.starts_with("poetry ")) {
            assert!(poetry);
        }
        let pnpm_ok = package && pnpm && iteration % 3 != 0;
        let yarn_ok = package && yarn && iteration % 2 == 0;
        let npm_ok = package && npm;
        let bun_ok = package && bun;
        let expected_js = pnpm_ok || yarn_ok || npm_ok || bun_ok;
        assert_eq!(js_detected, expected_js, "iteration {iteration}");
        assert!(detected.len() <= 8);
        assert!(detected.iter().all(|cmd| !cmd.contains('\n')));
    }
}

#[test]
fn incremental_refresh_skips_only_unchanged_watched_steps() {
    let root = TempRoot::new("incremental");
    let repo = init_repo(&root);
    let backend = SimBackend::new();
    let tasks = SimTasks;
    fs::write(repo.main_root.join("src/b.txt"), "b1\n").unwrap();
    assert!(git::run(&repo.main_root, &["add", "-A"]).is_ok());
    assert!(git::run(&repo.main_root, &["commit", "-qm", "add b"]).is_ok());
    let steps = vec![
        WarmStep::with_watch(
            "mkdir -p node_modules && printf 1 >> node_modules/package-count && echo installed > node_modules/x.js",
            &["src/b.txt"],
        ),
        WarmStep::with_watch(
            "printf 1 >> node_modules/build-count && echo build > node_modules/build.txt",
            &["src/a.txt"],
        ),
    ];
    golden::init(
        &repo,
        &backend,
        BuildOptions {
            pool_depth: Some(1),
            warm_steps: Some(steps),
            ..Default::default()
        },
    )
    .unwrap();
    let first = GoldenMeta::load(&repo.golden_gen_dir(1).join("meta")).unwrap();
    assert_eq!(first.step_hashes.len(), 2);
    let initial = clone::new_clone(&repo, &backend, &tasks, "initial", None).unwrap();
    assert_eq!(
        fs::read_to_string(initial.join("node_modules/package-count")).unwrap(),
        "1"
    );
    assert_eq!(
        fs::read_to_string(initial.join("node_modules/build-count")).unwrap(),
        "1"
    );
    trash::remove(&repo, &backend, &tasks, "initial", false, true).unwrap();
    trash::empty(&repo, &backend).unwrap();

    fs::write(repo.main_root.join("src/a.txt"), "v2\n").unwrap();
    assert!(git::run(&repo.main_root, &["add", "-A"]).is_ok());
    assert!(git::run(&repo.main_root, &["commit", "-qm", "change watched a"]).is_ok());
    let refreshed = golden::refresh(&repo, &backend, BuildOptions::default()).unwrap();
    assert_eq!(refreshed.generation, 2);
    assert_eq!(refreshed.step_hashes, first.step_hashes);
    let after = clone::new_clone(&repo, &backend, &tasks, "after", None).unwrap();
    assert_eq!(
        fs::read_to_string(after.join("node_modules/package-count")).unwrap(),
        "1",
        "unchanged step output must be preserved by derived golden"
    );
    assert_eq!(
        fs::read_to_string(after.join("node_modules/build-count")).unwrap(),
        "11",
        "changed step must rerun once on top of derived state"
    );
    assert_eq!(
        fs::read_to_string(after.join("node_modules/build.txt")).unwrap(),
        "build\n"
    );
    assert_eq!(
        fs::read_to_string(after.join("node_modules/x.js")).unwrap(),
        "installed\n"
    );
    assert_eq!(git::status_porcelain(&after).unwrap(), "");
    assert_eq!(fs::read_to_string(after.join("src/a.txt")).unwrap(), "v2\n");
    assert_eq!(fs::read_to_string(after.join("src/b.txt")).unwrap(), "b1\n");
    trash::remove(&repo, &backend, &tasks, "after", false, true).unwrap();
    trash::empty(&repo, &backend).unwrap();

    let full = golden::refresh(
        &repo,
        &backend,
        BuildOptions {
            full: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(full.generation, 3);
    let clean = clone::new_clone(&repo, &backend, &tasks, "clean", None).unwrap();
    assert_eq!(
        fs::read_to_string(clean.join("node_modules/package-count")).unwrap(),
        "1"
    );
    assert_eq!(
        fs::read_to_string(clean.join("node_modules/build-count")).unwrap(),
        "1"
    );
    trash::remove(&repo, &backend, &tasks, "clean", false, true).unwrap();
    trash::empty(&repo, &backend).unwrap();
    golden::deinit(&repo, &backend).unwrap();
}

#[test]
fn checkpoint_rewind_roundtrip_and_rollback() {
    let root = TempRoot::new("checkpoint");
    let repo = init_repo(&root);
    let backend = SimBackend::new();
    let tasks = SimTasks;
    init_sim(&repo, 1);
    let wt = clone::new_clone(&repo, &backend, &tasks, "b1", None).unwrap();
    let c1 = git::head_commit(&wt).unwrap();
    fs::write(wt.join("src/a.txt"), "snap1\n").unwrap();
    fs::write(wt.join("node_modules/state.txt"), "one\n").unwrap();
    let cp1 = checkpoints::create(&repo, &backend, "b1", Some("first")).unwrap();
    assert_eq!(cp1.label, "first");
    assert_eq!(cp1.head, c1);
    assert_eq!(checkpoints::list(&repo, "b1").unwrap().len(), 1);

    assert!(git::run(&wt, &["add", "-A"]).is_ok());
    assert!(git::run(&wt, &["commit", "-qm", "c2"]).is_ok());
    let c2 = git::head_commit(&wt).unwrap();
    assert_ne!(c1, c2);
    fs::write(wt.join("src/a.txt"), "snap2\n").unwrap();
    fs::write(wt.join("node_modules/state.txt"), "two\n").unwrap();
    let cp2 = checkpoints::create(&repo, &backend, "b1", None).unwrap();
    assert_eq!(cp2.label, "-");
    assert_eq!(cp2.head, c2);

    fs::write(wt.join("src/a.txt"), "after\n").unwrap();
    fs::write(wt.join("node_modules/state.txt"), "after\n").unwrap();
    checkpoints::rewind(&repo, &backend, "b1", &cp1.id, false).unwrap();
    assert_eq!(git::head_commit(&wt).unwrap(), c1);
    assert_eq!(fs::read_to_string(wt.join("src/a.txt")).unwrap(), "snap1\n");
    assert_eq!(
        fs::read_to_string(wt.join("node_modules/state.txt")).unwrap(),
        "one\n"
    );
    let index_meta = fs::metadata(repo.admin_dir(&repo.admin_name("b1")).join("index")).unwrap();
    assert!(
        index_meta
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            <= 1,
        "rewind must mark the restored index racy for content recheck"
    );
    assert!(!git::status_porcelain(&wt).unwrap().trim().is_empty());
    assert_admin_matches(&repo, "b1");

    checkpoints::rewind(&repo, &backend, "b1", &cp2.id, false).unwrap();
    assert_eq!(git::head_commit(&wt).unwrap(), c2);
    assert_eq!(fs::read_to_string(wt.join("src/a.txt")).unwrap(), "snap2\n");
    assert_eq!(
        fs::read_to_string(wt.join("node_modules/state.txt")).unwrap(),
        "two\n"
    );
    assert!(!git::status_porcelain(&wt).unwrap().trim().is_empty());
    assert_admin_matches(&repo, "b1");

    fs::write(wt.join("src/a.txt"), "live-before-failure\n").unwrap();
    backend.fail_checkpoint_restore.set(true);
    let error = checkpoints::rewind(&repo, &backend, "b1", &cp1.id, false).unwrap_err();
    assert!(error.contains("simulated checkpoint restore failure"));
    assert_eq!(git::head_commit(&wt).unwrap(), c2);
    assert_eq!(
        fs::read_to_string(wt.join("src/a.txt")).unwrap(),
        "live-before-failure\n"
    );
    assert_admin_matches(&repo, "b1");

    checkpoints::rewind(&repo, &backend, "b1", &cp1.id, false).unwrap();
    assert_eq!(git::head_commit(&wt).unwrap(), c1);

    assert!(git::run(&wt, &["switch", "-q", "-c", "other-branch"]).is_ok());
    let mismatch = checkpoints::rewind(&repo, &backend, "b1", &cp2.id, false).unwrap_err();
    assert!(mismatch.contains("switch back"));
    assert_eq!(git::current_branch(&wt).unwrap(), "other-branch");
    assert!(git::run(&wt, &["switch", "-q", "b1"]).is_ok());
    checkpoints::rewind(&repo, &backend, "b1", &cp2.id, false).unwrap();

    checkpoints::drop_checkpoint(&repo, &backend, "b1", &cp1.id).unwrap();
    assert_eq!(checkpoints::list(&repo, "b1").unwrap().len(), 1);
    assert!(checkpoints::rewind(&repo, &backend, "b1", &cp1.id, false).is_err());

    let refused = trash::remove(&repo, &backend, &tasks, "b1", false, false).unwrap_err();
    assert!(refused.contains("checkpoint"));
    trash::remove(&repo, &backend, &tasks, "b1", true, true).unwrap();
    assert!(checkpoints::list(&repo, "b1").unwrap().is_empty());
    assert!(trash::restore(&repo, &backend, "b1").is_ok());
    assert!(checkpoints::list(&repo, "b1").unwrap().is_empty());
    trash::remove(&repo, &backend, &tasks, "b1", true, true).unwrap();
    trash::empty(&repo, &backend).unwrap();
    golden::deinit(&repo, &backend).unwrap();
}

#[test]
fn maintenance_runs_gc_and_refreshes_only_when_base_moves() {
    let root = TempRoot::new("maintain");
    let repo = init_repo(&root);
    let backend = SimBackend::new();
    let tasks = SimTasks;
    init_sim(&repo, 1);
    fs::write(repo.main_root.join("src/a.txt"), "v2\n").unwrap();
    assert!(git::run(&repo.main_root, &["add", "-A"]).is_ok());
    assert!(git::run(&repo.main_root, &["commit", "-qm", "c2"]).is_ok());

    let gc_only = maintenance::run(&repo, &backend, false).unwrap();
    assert!(!gc_only.skipped_lock);
    assert!(!gc_only.up_to_date);
    assert!(gc_only.refreshed.is_none());
    assert_eq!(repo.current_generation().unwrap(), 1);

    let refreshed = maintenance::run(&repo, &backend, true).unwrap();
    assert!(!refreshed.skipped_lock);
    assert!(!refreshed.up_to_date);
    let meta = refreshed.refreshed.expect("refresh expected");
    assert_eq!(meta.generation, 2);
    assert_eq!(repo.current_generation().unwrap(), 2);
    let clone = clone::new_clone(&repo, &backend, &tasks, "after", None).unwrap();
    assert_eq!(fs::read_to_string(clone.join("src/a.txt")).unwrap(), "v2\n");

    let again = maintenance::run(&repo, &backend, true).unwrap();
    assert!(again.up_to_date);
    assert!(again.refreshed.is_none());
    assert_eq!(repo.current_generation().unwrap(), 2);

    let lock = FileLock::acquire(&repo.state_dir.join("maintain.lock")).unwrap();
    let skipped = maintenance::run(&repo, &backend, true).unwrap();
    assert!(skipped.skipped_lock);
    assert!(skipped.refreshed.is_none());
    drop(lock);
    trash::remove(&repo, &backend, &tasks, "after", false, true).unwrap();
    trash::empty(&repo, &backend).unwrap();
    golden::deinit(&repo, &backend).unwrap();
}

#[test]
fn service_rendering_and_validation_property() {
    let mut rng = Rng(0x9988_7766_5544_3322);
    let keys = ["0123456789abcdef", "fedcba9876543210"];
    for iteration in 0..60u32 {
        let key = rng.pick(&keys).to_string();
        let minutes = (rng.below(10_076) + 5) as u32;
        let refresh = rng.below(2) == 0;
        let exe = format!("/opt/supertree & <bin {iteration}>");
        let cwd = format!("/tmp/work \"repo\" <{iteration}> & %h");
        let log = format!("/tmp/work/log-{iteration}.log");
        let spec = ServiceSpec {
            repo_key: key.clone(),
            executable: exe.clone(),
            working_directory: cwd.clone(),
            refresh,
            interval_minutes: minutes,
            log_path: Some(log.clone()),
        };
        let plist = service::render_launchd_plist(&spec).unwrap();
        assert!(plist.contains(&format!(
            "<string>{}</string>",
            service::launchd_label(&key)
        )));
        assert!(plist.contains(&format!("<integer>{}</integer>", minutes * 60)));
        assert!(!plist.contains("<bin"));
        assert!(plist.contains("&lt;"));
        assert!(plist.contains("&amp;"));
        assert_eq!(plist.contains("--refresh"), refresh);
        let unit = service::render_systemd_service(&spec).unwrap();
        assert!(unit.contains("Type=oneshot"));
        assert!(unit.contains("maintain"));
        assert_eq!(unit.contains("--refresh"), refresh);
        assert!(unit.contains("%%"));
        assert!(unit.contains("\\\""));
        let timer = service::render_systemd_timer(&spec).unwrap();
        assert!(timer.contains(&format!("OnUnitActiveSec={minutes}min")));
        assert!(timer.contains(&format!("Unit={}", service::systemd_unit_names(&key).0)));
        assert!(timer.contains("WantedBy=timers.target"));
        let _ = log;
    }
    assert!(service::validate_interval(5).is_ok());
    assert!(service::validate_interval(10_080).is_ok());
    assert!(service::validate_interval(4).is_err());
    assert!(service::validate_interval(10_081).is_err());
    let key = service::repo_key(std::path::Path::new("/tmp/repo"));
    assert_eq!(key.len(), 16);
    assert!(key.chars().all(|ch| ch.is_ascii_hexdigit()));
    assert_eq!(key, service::repo_key(std::path::Path::new("/tmp/repo")));
    assert_ne!(key, service::repo_key(std::path::Path::new("/tmp/repo2")));
    let invalid = ServiceSpec {
        repo_key: "not-a-key".to_string(),
        executable: "/bin/x".to_string(),
        working_directory: "/tmp".to_string(),
        refresh: false,
        interval_minutes: 60,
        log_path: None,
    };
    assert!(service::render_launchd_plist(&invalid).is_err());
    assert!(service::render_systemd_service(&invalid).is_err());
    assert!(service::render_systemd_timer(&invalid).is_err());
    let newline = ServiceSpec {
        repo_key: key,
        executable: "/bin/x\n".to_string(),
        working_directory: "/tmp".to_string(),
        refresh: false,
        interval_minutes: 60,
        log_path: None,
    };
    assert!(newline.validate().is_err());
}
