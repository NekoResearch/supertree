use std::{
    cell::Cell,
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};
use supertree_core::{
    backend::{Backend, GoldenStart},
    checkpoints, clone, gc, git, golden,
    golden::BuildOptions,
    hooks::{self, HookClone},
    local,
    lock::FileLock,
    macos_image::{self, MacosImageFormat},
    maintenance,
    model::{
        CloneMeta, Config, CreatingMeta, GoldenMeta, PoolMeta, TrashEntry, WarmStep,
        validate_copy_paths, validate_pool_depth, validate_trash_keep_days, validate_warm_steps,
    },
    pool,
    repo::{Repo, sanitize_name, validate_name},
    service::{self, ServiceSpec},
    task::Tasks,
    trash,
    tui::{self, TuiAction, TuiClone, TuiKey, TuiState},
    util::{Res, fail, kv_one, kv_read, kv_u32, kv_u64, kv_write, run_command},
};
const WARM: &str = "mkdir -p node_modules && echo installed > node_modules/x.js";
macro_rules! check {
    ($($cond:expr);+ $(;)?) => { $(assert!($cond);)+ };
}
macro_rules! eqs {
    ($($left:expr => $right:expr);+ $(;)?) => { $(assert_eq!($left, $right);)+ };
}
macro_rules! contains {
    ($haystack:expr; $($needle:expr);+ $(;)?) => { $(assert!($haystack.contains($needle));)+ };
}
macro_rules! lacks {
    ($haystack:expr; $($needle:expr);+ $(;)?) => {
        $(assert!(!$haystack.contains($needle));)+
    };
}
macro_rules! fields_eq {
    ($left:expr, $right:expr, $($field:ident),+ $(,)?) => {
        $(assert_eq!($left.$field, $right.$field);)+
    };
}
macro_rules! tui_keys {
    ($($key:ident)+) => { vec![$(tui::TuiKey::$key),+] };
}
macro_rules! seq {
    ($($tokens:tt)*) => { $($tokens)* };
}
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
        let path = std::env::temp_dir()
            .join(format!("supertree-prop-{label}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        let path = path.canonicalize().unwrap();
        Self { path }
    }
    fn at(&self, parts: &[&str]) -> PathBuf {
        parts.iter().fold(self.path.clone(), |mut path, part| {
            path.push(part);
            path
        })
    }
}
impl Drop for TempRoot {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.path); }
}
fn git_in(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}
fn make_repo(path: &Path) {
    fs::create_dir_all(path.join("src")).unwrap();
    fs::write(path.join(".gitignore"), "node_modules/\n.env.local\nsecrets/\n").unwrap();
    fs::write(path.join("src/a.txt"), "v1\n").unwrap();
    let init = Command::new("git").args(["init", "-q", "-b", "main"]).arg(path).output().unwrap();
    assert!(init.status.success());
    assert!(git_in(path, &["config", "user.email", "prop@example.com"]).is_empty());
    assert!(git_in(path, &["config", "user.name", "Prop"]).is_empty());
    assert!(git_in(path, &["add", "-A"]).is_empty());
    assert!(git_in(path, &["commit", "-qm", "c1"]).is_empty());
}
fn read_str(path: impl AsRef<Path>) -> String { fs::read_to_string(path.as_ref()).unwrap() }
fn write_str(path: impl AsRef<Path>, content: impl AsRef<[u8]>) {
    fs::write(path.as_ref(), content).unwrap();
}
fn assert_file(path: impl AsRef<Path>, expected: &str) {
    assert_eq!(read_str(path), expected);
}
fn git_ok(dir: &Path, args: &[&str]) {
    assert!(git::run(dir, args).is_ok(), "git {args:?} failed");
}
fn commit_all(dir: &Path, message: &str) {
    git_ok(dir, &["add", "-A"]);
    git_ok(dir, &["commit", "-qm", message]);
}
fn commit_file(dir: &Path, relative: &str, content: &str, message: &str) {
    write_str(dir.join(relative), content);
    commit_all(dir, message);
}
fn assert_branch(repo: &Repo, branch: &str, expected: &str) {
    assert_eq!(git::branch_head(&repo.main_root, branch).unwrap(), expected);
}
fn assert_no_branch(repo: &Repo, branch: &str) {
    assert!(git::branch_head(&repo.main_root, branch).is_none());
}
fn new_opts(name: Option<&str>, existing: bool, base: Option<String>) -> clone::NewOptions {
    clone::NewOptions { name: name.map(str::to_string), base, existing }
}
fn clone_ok(r: &Repo, b: &SimBackend, branch: &str, name: Option<&str>) -> PathBuf {
    clone::new_clone(r, b, &SimTasks, branch, name).unwrap()
}
fn clone_opts(r: &Repo, b: &SimBackend, branch: &str, opts: &clone::NewOptions) -> PathBuf {
    clone::new_clone_with(r, b, &SimTasks, branch, opts).unwrap()
}
fn rm(r: &Repo, b: &SimBackend, name: &str, force: bool, delete_branch: bool) -> Res<()> {
    trash::remove(r, b, &SimTasks, name, force, delete_branch)
}
fn rm_ok(r: &Repo, b: &SimBackend, name: &str) { rm(r, b, name, false, false).unwrap(); }
fn restore_ok(r: &Repo, b: &SimBackend, target: &str) -> PathBuf {
    trash::restore(r, b, target).unwrap()
}
fn empty_trash(r: &Repo, b: &SimBackend) { trash::empty(r, b).unwrap(); }
fn deinit(r: &Repo, b: &SimBackend) { golden::deinit(r, b).unwrap(); }
fn golden_meta(r: &Repo, generation: u32) -> GoldenMeta {
    GoldenMeta::load(&r.golden_gen_dir(generation).join("meta")).unwrap()
}
fn head(dir: &Path) -> String { git::head_commit(dir).unwrap() }
fn gen_of(r: &Repo) -> u32 { r.current_generation().unwrap() }
fn clone_count(r: &Repo, b: &SimBackend) -> usize { clone::list(r, b).unwrap().len() }
fn clean(dir: &Path) -> bool { git::status_porcelain(dir).unwrap().is_empty() }
fn admin_path(r: &Repo, name: &str) -> PathBuf { r.admin_dir(&r.admin_name(name)) }
fn branch_of(r: &Repo, branch: &str) -> String { git::branch_head(&r.main_root, branch).unwrap() }
fn mkdir(path: impl AsRef<Path>) { fs::create_dir_all(path.as_ref()).unwrap(); }
fn hook_clone(name: &str, branch: &str, mounted: bool, path: &str) -> HookClone {
    HookClone {
        name: name.to_string(),
        branch: branch.to_string(),
        mounted,
        path: path.to_string(),
    }
}
fn tui_clone(name: String, branch: String, mounted: bool, path: String) -> TuiClone {
    TuiClone { name, branch, mounted, path }
}
fn overlong_path() -> PathBuf { PathBuf::from(format!("/tmp/{}", "x".repeat(4096))) }
fn create_dir(path: &Path) -> Res<()> {
    fs::create_dir_all(path).map_err(|e| format!("create {}: {e}", path.display()))
}
fn copy_tree(source: &Path, target: &Path) -> Res<()> {
    assert!(source.is_dir());
    create_dir(target)?;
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
            let kind =
                entry.file_type().map_err(|e| format!("type {}: {e}", entry.path().display()))?;
            let destination = to.join(entry.file_name());
            if kind.is_dir() {
                create_dir(&destination)?;
                stack.push((entry.path(), destination));
            } else if kind.is_file() {
                fs::copy(entry.path(), &destination).map_err(|e| {
                    format!("copy {} -> {}: {e}", entry.path().display(), destination.display())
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    EnsureVolume,
    TeardownVolume,
    GoldenBegin,
    GoldenSeal,
    GoldenDiscard,
    GoldenDestroy,
    GoldenCleanupAll,
    CloneCreateCold,
    CloneActivate,
    CloneMount,
    CloneAbort,
    CloneRelocate,
    TrashSettle,
    TrashRestore,
    TrashDelete,
    CloneFork,
    PoolCreate,
    PoolClaim,
    PoolCleanup,
    CleanupPoolStrays,
    CheckpointCreate,
    CheckpointRestore,
    CheckpointDelete,
    CheckpointCleanupClone,
    CheckpointCleanupAll,
}
struct SimBackend {
    fail_pool_claim: Cell<bool>,
    fail_relocate_calls: Cell<u32>,
    fail_activate: Cell<bool>,
    fail_golden_begin: Cell<bool>,
    volume_mounted: Cell<bool>,
    settle_calls: Cell<u32>,
    fail_checkpoint_restore: Cell<bool>,
    fault: Cell<Option<Fault>>,
    fault_after: Cell<bool>,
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
            fault: Cell::new(None),
            fault_after: Cell::new(false),
        }
    }
    fn arm(&self, fault: Fault, after: bool) {
        assert!(self.fault.get().is_none());
        self.fault.set(Some(fault));
        self.fault_after.set(after);
    }
    fn take_fault(&self, fault: Fault) -> Option<bool> {
        if self.fault.get() != Some(fault) {
            return None;
        }
        let after = self.fault_after.replace(false);
        self.fault.set(None);
        Some(after)
    }
    fn begin_fault(&self, fault: Fault) -> Res<Option<bool>> {
        let after = self.take_fault(fault);
        if after == Some(false) {
            return fail(format!("simulated {fault:?} failure"));
        }
        Ok(after)
    }
    fn finish_fault(&self, fault: Fault, after: Option<bool>) -> Res<()> {
        if after == Some(true) {
            return fail(format!("simulated {fault:?} failure after mutation"));
        }
        Ok(())
    }
}
impl SimBackend {
    fn golden_dir(repo: &Repo, generation: u32) -> PathBuf {
        assert!(generation >= 1);
        repo.clone_root.join(".sim-golden").join(format!("g-{generation}"))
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
    fn name(&self) -> &'static str { "sim" }
    fn prepare_volume(&self, repo: &Repo, _config: &Config) -> Res<()> { self.ensure_volume(repo) }
    fn ensure_volume(&self, repo: &Repo) -> Res<()> {
        let after = self.begin_fault(Fault::EnsureVolume)?;
        create_dir(&repo.clone_root)?;
        self.volume_mounted.set(true);
        self.finish_fault(Fault::EnsureVolume, after)
    }
    fn volume_available(&self, _repo: &Repo) -> bool { self.volume_mounted.get() }
    fn teardown_volume(&self, _repo: &Repo) -> Res<()> {
        let after = self.begin_fault(Fault::TeardownVolume)?;
        self.volume_mounted.set(false);
        self.finish_fault(Fault::TeardownVolume, after)
    }
    fn golden_begin(&self, repo: &Repo, _: &Config, g: u32, fresh: bool) -> Res<GoldenStart> {
        if self.fail_golden_begin.replace(false) {
            return fail("simulated golden begin failure");
        }
        let after = self.begin_fault(Fault::GoldenBegin)?;
        let parent = repo.clone_root.join(".sim-golden");
        create_dir(&parent)?;
        let path = Self::golden_dir(repo, g);
        remove_dir_if_exists(&path)?;
        let derived = g > 1 && !fresh && Self::golden_dir(repo, g - 1).is_dir();
        if derived {
            copy_tree(&Self::golden_dir(repo, g - 1), &path)?;
        } else {
            create_dir(&path)?;
        }
        self.finish_fault(Fault::GoldenBegin, after)?;
        Ok(GoldenStart { root: path, derived })
    }
    fn golden_seal(&self, _repo: &Repo, _generation: u32) -> Res<()> {
        let after = self.begin_fault(Fault::GoldenSeal)?;
        self.finish_fault(Fault::GoldenSeal, after)
    }
    fn golden_discard(&self, repo: &Repo, generation: u32) -> Res<()> {
        let after = self.begin_fault(Fault::GoldenDiscard)?;
        remove_dir_if_exists(&Self::golden_dir(repo, generation))?;
        self.finish_fault(Fault::GoldenDiscard, after)
    }
    fn golden_destroy(&self, repo: &Repo, generation: u32) -> Res<()> {
        let after = self.begin_fault(Fault::GoldenDestroy)?;
        remove_dir_if_exists(&Self::golden_dir(repo, generation))?;
        self.finish_fault(Fault::GoldenDestroy, after)
    }
    fn golden_cleanup_all(&self, repo: &Repo) -> Res<()> {
        let after = self.begin_fault(Fault::GoldenCleanupAll)?;
        remove_dir_if_exists(&repo.clone_root.join(".sim-golden"))?;
        self.finish_fault(Fault::GoldenCleanupAll, after)
    }
    fn clone_create_cold(&self, repo: &Repo, g: u32, _: &str, target: &Path) -> Res<()> {
        let after = self.begin_fault(Fault::CloneCreateCold)?;
        copy_tree(&Self::golden_dir(repo, g), target)?;
        self.finish_fault(Fault::CloneCreateCold, after)
    }
    fn clone_activate(&self, _repo: &Repo, _name: &str, target_mount: &Path) -> Res<()> {
        if self.fail_activate.replace(false) {
            return fail("simulated activate failure");
        }
        let after = self.begin_fault(Fault::CloneActivate)?;
        if !target_mount.is_dir() {
            return fail(format!("sim clone mount missing: {}", target_mount.display()));
        }
        self.finish_fault(Fault::CloneActivate, after)
    }
    fn clone_mount(&self, _repo: &Repo, _name: &str, target_mount: &Path) -> Res<()> {
        let after = self.begin_fault(Fault::CloneMount)?;
        if !target_mount.is_dir() {
            return fail(format!("sim clone mount missing: {}", target_mount.display()));
        }
        self.finish_fault(Fault::CloneMount, after)
    }
    fn clone_attached(&self, _repo: &Repo, _name: &str, target_mount: &Path) -> bool {
        self.volume_mounted.get() && target_mount.is_dir()
    }
    fn clone_abort(&self, _repo: &Repo, _name: &str, target_mount: &Path, _force: bool) -> Res<()> {
        let after = self.begin_fault(Fault::CloneAbort)?;
        remove_dir_if_exists(target_mount)?;
        self.finish_fault(Fault::CloneAbort, after)
    }
    fn clone_relocate(&self, _repo: &Repo, from_mount: &Path, to_mount: &Path) -> Res<()> {
        let failures = self.fail_relocate_calls.get();
        if failures > 0 {
            self.fail_relocate_calls.set(failures - 1);
            return fail("simulated relocate failure");
        }
        let after = self.begin_fault(Fault::CloneRelocate)?;
        fs::rename(from_mount, to_mount)
            .map_err(|e| format!("move {} to {}: {e}", from_mount.display(), to_mount.display()))?;
        self.finish_fault(Fault::CloneRelocate, after)
    }
    fn trash_settle(&self, _repo: &Repo, _hidden_mount: &Path, _force: bool) -> Res<()> {
        let after = self.begin_fault(Fault::TrashSettle)?;
        self.settle_calls.set(self.settle_calls.get() + 1);
        self.finish_fault(Fault::TrashSettle, after)
    }
    fn trash_restore(&self, _: &Repo, _: &str, mount: &Path, hidden: &Path, _: bool) -> Res<()> {
        let after = self.begin_fault(Fault::TrashRestore)?;
        if !hidden.exists() {
            return fail(format!("sim trash storage missing: {}", hidden.display()));
        }
        if mount.exists() {
            return fail(format!("sim restore target exists: {}", mount.display()));
        }
        fs::rename(hidden, mount).map_err(|e| format!("restore sim storage: {e}"))?;
        self.finish_fault(Fault::TrashRestore, after)
    }
    fn trash_delete(&self, _repo: &Repo, hidden_mount: &Path, _force: bool) -> Res<()> {
        let after = self.begin_fault(Fault::TrashDelete)?;
        remove_dir_if_exists(hidden_mount)?;
        self.finish_fault(Fault::TrashDelete, after)
    }
    fn clone_fork(&self, _: &Repo, _: &str, source: &Path, _: &str, target: &Path) -> Res<()> {
        let after = self.begin_fault(Fault::CloneFork)?;
        copy_tree(source, target)?;
        self.finish_fault(Fault::CloneFork, after)
    }
    fn pool_create(&self, repo: &Repo, golden: &GoldenMeta, _: u32, slot: &Path) -> Res<()> {
        let after = self.begin_fault(Fault::PoolCreate)?;
        copy_tree(&Self::golden_dir(repo, golden.generation), slot)?;
        self.finish_fault(Fault::PoolCreate, after)
    }
    fn pool_slot_live(&self, _repo: &Repo, _slot: u32, slot_mount: &Path) -> bool {
        slot_mount.is_dir()
    }
    fn pool_claim(&self, repo: &Repo, slot: u32, _name: &str, target_mount: &Path) -> Res<bool> {
        if self.fail_pool_claim.replace(false) {
            return Ok(false);
        }
        let after = self.begin_fault(Fault::PoolClaim)?;
        let source = repo.clone_root.join(format!(".supertree-pool-{slot}"));
        let claimed = fs::rename(&source, target_mount).is_ok();
        self.finish_fault(Fault::PoolClaim, after)?;
        Ok(claimed)
    }
    fn pool_cleanup(&self, _repo: &Repo, _slot: u32, slot_mount: &Path) -> Res<()> {
        let after = self.begin_fault(Fault::PoolCleanup)?;
        remove_dir_if_exists(slot_mount)?;
        self.finish_fault(Fault::PoolCleanup, after)
    }
    fn clone_bytes(&self, _repo: &Repo, _name: &str, mount: &Path) -> u64 { tree_bytes(mount) }
    fn checkpoint_create(&self, _: &Repo, _: &str, mount: &Path, dir: &Path, _: &str) -> Res<()> {
        let after = self.begin_fault(Fault::CheckpointCreate)?;
        if !mount.is_dir() {
            return fail("sim clone mount missing for checkpoint");
        }
        copy_tree(mount, &dir.join("tree"))?;
        self.finish_fault(Fault::CheckpointCreate, after)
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
        let after = self.begin_fault(Fault::CheckpointRestore)?;
        self.finish_fault(Fault::CheckpointRestore, after)?;
        let saved = checkpoint_dir.join("tree");
        if !saved.is_dir() {
            return fail("sim checkpoint tree missing");
        }
        if !clone_mount.is_dir() {
            return fail("sim clone mount missing");
        }
        let aside = repo.state_dir.join(format!(".sim-rewind-{}", supertree_core::util::now_id()));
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
    fn checkpoint_delete(&self, _: &Repo, _: &str, dir: &Path, _: &str) -> Res<()> {
        let after = self.begin_fault(Fault::CheckpointDelete)?;
        remove_dir_if_exists(&dir.join("tree"))?;
        self.finish_fault(Fault::CheckpointDelete, after)
    }
    fn checkpoint_cleanup_clone(&self, _repo: &Repo, _name: &str) -> Res<()> {
        let after = self.begin_fault(Fault::CheckpointCleanupClone)?;
        self.finish_fault(Fault::CheckpointCleanupClone, after)
    }
    fn checkpoint_cleanup_all(&self, _repo: &Repo) -> Res<()> {
        let after = self.begin_fault(Fault::CheckpointCleanupAll)?;
        self.finish_fault(Fault::CheckpointCleanupAll, after)
    }
    fn cleanup_pool_strays(&self, repo: &Repo) -> Res<()> {
        let after = self.begin_fault(Fault::CleanupPoolStrays)?;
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
        self.finish_fault(Fault::CleanupPoolStrays, after)
    }
}
struct SimTasks;
impl Tasks for SimTasks {
    fn refill(&self, repo: &Repo) { pool::refill_try(repo, &SimBackend::new()).unwrap(); }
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
    let warm_steps = Some(vec![WarmStep::command(WARM)]);
    let opts = BuildOptions { pool_depth: Some(pool_depth), warm_steps, ..Default::default() };
    let output = golden::init(repo, &SimBackend::new(), opts).unwrap();
    assert_eq!(output.generation, 1);
}
fn sim_setup(label: &str, pool_depth: u32) -> (TempRoot, Repo, SimBackend) {
    let root = TempRoot::new(label);
    let repo = init_repo(&root);
    let backend = SimBackend::new();
    init_sim(&repo, pool_depth);
    (root, repo, backend)
}
fn assert_clean_worktree(repo: &Repo, name: &str) {
    let wt = repo.clone_worktree(name);
    assert!(wt.is_dir(), "worktree missing for {name}");
    assert_eq!(git::status_porcelain(&wt).unwrap(), "", "dirty clone {name}");
    assert_file(wt.join("node_modules/x.js"), "installed\n");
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
        assert_file(wt.join("node_modules/x.js"), "installed\n");
        assert_admin_matches(repo, name);
        let head = git::head_commit(&wt).unwrap();
        let branch = git::run(
            &repo.main_root,
            &["rev-parse", "--verify", &format!("refs/heads/{}", info.meta.branch)],
        )
        .unwrap();
        assert_eq!(branch.trim(), head);
        assert!(info.meta.generation <= generation);
    }
    for slot in 1..=config.pool_depth {
        let slot_dir = repo.pool_slot_dir(slot);
        let mount = repo.clone_root.join(format!(".supertree-pool-{slot}"));
        assert!(!slot_dir.join("claiming").exists(), "claiming marker left in slot {slot}");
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
                let slot: u32 = name.trim_start_matches(".supertree-pool-").parse().unwrap_or(0);
                assert!(slot >= 1 && slot <= config.pool_depth);
            }
        }
    }
}
#[test]
fn config_and_meta_roundtrip_property() {
    seq!(
        let root = TempRoot::new("roundtrip"); let mut rng = Rng(0x9e37_79b9_7f4a_7c15); for
        iteration in 0..80u32 { let bv = ["main", "origin/main", "refs/heads/topic", "a=b",
            "0123456789"]; let base = rng.pick(&bv).to_string(); let sv = ["300G", "2g", "64M",
            "1T", "100K", "9000"]; let image_size = rng.pick(&sv).to_string(); let pool_depth =
            (rng.below(16) + 1) as u32; let warm_count = rng.below(6) as usize; let mut warm_steps
            = Vec::new(); for index in 0..warm_count { let inner = rng.pick(&["echo hi", "a=b",
                "make -j8", "x"]); let mut step = WarmStep::command(format!("{inner} # {index}"));
                let watch_count = rng.below(4) as usize; for watch_index in 0..watch_count { let
                    watch = rng.pick(&["package.json", "src/a.txt", "a=b.lock", "dir/*.js"]);
                    step.watch.push(format!("{watch}.{watch_index}")); }; warm_steps.push(step); };
            let mut copy_paths = Vec::new(); for index in 0..(rng.below(4) as usize) { let c =
                rng.pick(&[".env", ".env.local", "secrets/token", "config/local=dev",
                "secrets/*.json", "config/**/*.conf"]); copy_paths.push(format!("{c}.{index}")); };
            let keep = if rng.below(4) == 0 { 0 } else { (rng.below(3650) + 1) as u32 }; let config
            = Config { base, image_size, pool_depth, warm_steps, copy_paths, trash_keep_days: keep
            }; let config_path = root.at(&[&format!("config-{iteration}")]);
            config.save(&config_path).unwrap(); let loaded = Config::load(&config_path).unwrap();
            fields_eq!(loaded, config, base, image_size, pool_depth); fields_eq!(loaded, config,
            warm_steps, copy_paths, trash_keep_days); let generation = (rng.below(1000) + 1) as
            u32; let commit = format!("{:040x}", rng.next()); let golden = GoldenMeta { generation,
                commit: commit.clone(), base: config.base.clone(), created_at: rng.next(),
                step_hashes: config.warm_steps.iter().map(|step| step.fingerprint()).collect() };
            let golden_path = root.at(&[&format!("golden-{iteration}")]);
            golden.save(&golden_path).unwrap(); let loaded =
            GoldenMeta::load(&golden_path).unwrap(); fields_eq!(loaded, golden, generation, commit,
            base, created_at, step_hashes); let pool_meta = PoolMeta { generation, commit:
                commit.clone() }; let pool_path = root.at(&[&format!("pool-{iteration}")]);
            pool_meta.save(&pool_path).unwrap(); let loaded = PoolMeta::load(&pool_path).unwrap();
            fields_eq!(loaded, pool_meta, generation, commit); let clone_meta = CloneMeta { name:
                format!("clone-{iteration}"), branch: format!("feature/{iteration}"), mount:
                format!("/tmp/mount with space/{iteration}"), path:
                format!("/tmp/path=value/{iteration}"), commit: commit.clone(), generation,
                created_at: rng.next() }; let clone_path =
            root.at(&[&format!("clone-{iteration}")]); clone_meta.save(&clone_path).unwrap(); let
            loaded = CloneMeta::load(&clone_path).unwrap(); fields_eq!(loaded, clone_meta, name,
            branch, mount, path, commit, generation, created_at); let trash = TrashEntry { mount:
                format!("/tmp/mount-{iteration}"), hidden: format!("/tmp/hidden-{iteration}"),
                name: format!("name-{iteration}"), branch: format!("branch-{iteration}"), head:
                commit.clone(), admin: format!("supertree-name-{iteration}"), force: rng.below(2)
                == 0, created_at: rng.next() }; let trash_path =
            root.at(&[&format!("trash-{iteration}")]); trash.save(&trash_path).unwrap(); let loaded
            = TrashEntry::load(&trash_path).unwrap(); fields_eq!(loaded, trash, mount, hidden,
            name, branch, head, admin, force, created_at); };
    );
}
#[test]
fn kv_rejects_unsafe_values_and_roundtrips() {
    seq!(
        let root = TempRoot::new("kv"); let path = root.at(&["kv"]); let mut rng =
        Rng(0x1234_5678_9abc_def0); for iteration in 0..60u32 { let value =
            format!("value={} with spaces {}", rng.next(), iteration); let other =
            format!("second-{}", iteration); kv_write(&path, &[("alpha", value.clone()), ("beta",
            other.clone())]).unwrap(); let pairs = kv_read(&path).unwrap();
            assert_eq!(kv_one(&pairs, "alpha").unwrap(), value); assert_eq!(kv_one(&pairs,
            "beta").unwrap(), other); check!(kv_u32(&pairs, "beta").is_err(); kv_u64(&pairs,
            "alpha").is_err()); }; let kv_bad = |value: String| assert!(kv_write(&path, &[("key",
        value)]).is_err()); kv_bad("bad\nvalue".to_string()); kv_bad("bad\rvalue".to_string());
        kv_bad("x".repeat(4097)); kv_bad(String::new()); check!(validate_pool_depth(0).is_err();
        validate_pool_depth(17).is_err()); assert!(validate_pool_depth(1).is_ok()); let mut steps =
        vec![WarmStep::command("echo x"); 65]; assert!(validate_warm_steps(&steps).is_err());
        steps.clear(); assert!(validate_warm_steps(&steps).is_ok());
        assert!(validate_warm_steps(&[WarmStep::with_watch("echo x", &["a"])]).is_ok()); let mut
        watch = WarmStep::command("echo x"); watch.watch = vec!["a".to_string(); 65];
        assert!(validate_warm_steps(&[watch]).is_err()); let ok: [&str; 5] = [".env",
        "config/local", "secrets/*.json", "secrets/**/*.env", "config/file?.txt"];
        assert!(validate_copy_paths(&ok.map(String::from)).is_ok()); let copy_bad = |path: String|
        assert!(validate_copy_paths(&[path]).is_err()); let copy_ok = |path: String|
        assert!(validate_copy_paths(&[path]).is_ok()); copy_bad(".git/config".to_string());
        copy_bad(format!("{}/leaf", "a/".repeat(64))); copy_ok("secrets/[abc].txt".to_string());
        copy_bad("/etc/passwd".to_string()); copy_bad("../secret".to_string());
        copy_bad("a/./b".to_string()); copy_bad(String::new());
        assert!(validate_copy_paths(&vec![".env".to_string(); 65]).is_err());
        check!(validate_trash_keep_days(0).is_ok(); validate_trash_keep_days(3650).is_ok());
        assert!(validate_trash_keep_days(3651).is_err());
    );
}
#[test]
fn name_sanitize_and_validate_property() {
    seq!(
        let mut rng = Rng(0x0bad_c0de_dead_beef); let alphabet: Vec<char> =
        "abcXYZ019/._-@# \t:é中".chars().collect(); let simple = |t: &str| t.chars().all(|c|
        c.is_ascii_alphanumeric() || "._-".contains(c)); for _ in 0..200u32 { let length =
            rng.below(90) as usize; let mut input = String::new(); for _ in 0..length {
                input.push(*rng.pick(&alphabet)); } if input.is_empty() { continue; } let sanitized
            = sanitize_name(&input); assert_eq!(sanitize_name(&sanitized), sanitized);
            check!(sanitized.len() <= input.len(); simple(&sanitized)); let ok =
            !sanitized.is_empty() && sanitized.len() <= 64 && !sanitized.starts_with('.');
            assert_eq!(validate_name(&sanitized).is_ok(), ok); };
        check!(validate_name(".hidden").is_err(); validate_name("a/b").is_err());
        check!(validate_name(&"a".repeat(65)).is_err(); validate_name("a").is_ok());
    );
}
#[test]
fn stateful_operations_preserve_invariants() {
    seq!(
        let (_root, repo, backend) = sim_setup("stateful", 2); assert_invariants(&repo, &backend);
        for seed in [0x1111_2222_3333_4444u64, 0x5555_6666_7777_8888u64] { let mut rng = Rng(seed);
            let initial = clone::list(&repo, &backend).unwrap(); assert!(initial.is_empty()); let
            mut active: Vec<String> = Vec::new(); let mut counter = 0u32; for step in 0..14u32 {
                let roll = rng.below(100); if roll < 38 { counter += 1; let branch =
                    format!("feature/t{seed:x}-{counter}"); let name =
                    format!("clone{seed:x}-{counter}"); let result = clone::new_clone(&repo,
                    &backend, &SimTasks, &branch, Some(&name)); assert!(result.is_ok(),
                    "step {step} new failed: {result:?}"); active.push(name); } else if roll < 66 {
                    if !active.is_empty() { let index = rng.below(active.len() as u64) as usize;
                    let name = active.remove(index); let del = rng.below(2) == 0; let result =
                    trash::remove(&repo, &backend, &SimTasks, &name, false, del);
                    assert!(result.is_ok(), "step {step} rm {name} failed: {result:?}"); }
                } else if roll < 76 { if let Some(name) = active.first().cloned() { let wt =
                    repo.clone_worktree(&name); let original = read_str(wt.join("src/a.txt"));
                    write_str(wt.join("src/a.txt"), "dirty\n"); let before = clone_count(&repo,
                    &backend); let result = trash::remove(&repo, &backend, &SimTasks, &name, false,
                    false); assert!(result.is_err()); assert_eq!(clone_count(&repo, &backend),
                    before); assert_admin_matches(&repo, &name);
                    assert!(repo.clone_dir(&name).join("meta").is_file());
                    write_str(wt.join("src/a.txt"), original); } } else if roll < 88 { let content
                    = format!("v{}\n", step + 2); commit_file(&repo.main_root, "src/a.txt",
                    &content, "prop move"); golden::refresh(&repo, &backend,
                    BuildOptions::default()).unwrap(); } else { pool::refill_try(&repo,
                    &backend).unwrap(); let _ = gc::run(&repo, &backend).unwrap(); }
                assert_invariants(&repo, &backend); let listed: Vec<String> = clone::list(&repo,
                &backend) .unwrap().into_iter().map(|i| i.meta.name).collect(); for name in &active
                { assert!(listed.contains(name), "active clone {name} missing after step {step}");
                } } while let Some(name) = active.pop() { trash::remove(&repo, &backend, &SimTasks,
                &name, false, false).unwrap(); } assert_invariants(&repo, &backend);
            trash::empty(&repo, &backend).unwrap();
            assert!(trash::list(&repo).unwrap().is_empty()); }; golden::deinit(&repo,
        &backend).unwrap(); check!(!repo.state_dir.exists(); !repo.clone_root.exists()); let
        worktrees = git::run(&repo.main_root, &["worktree", "list", "--porcelain"]).unwrap();
        assert_eq!(worktrees.matches("worktree ").count(), 1);
    );
}
#[test]
fn pool_claim_failure_falls_back_and_leaves_no_stray() {
    seq!(
        let (_root, repo, backend) = sim_setup("claimfail", 1); assert_invariants(&repo, &backend);
        backend.fail_pool_claim.set(true); let wt = clone_ok(&repo, &backend, "b1", None);
        assert!(wt.is_dir()); assert_invariants(&repo, &backend);
        assert_eq!(CloneMeta::load(&repo.clone_dir("b1").join("meta")).unwrap().branch, "b1");
        rm_ok(&repo, &backend, "b1"); assert_invariants(&repo, &backend);
    );
}
#[test]
fn trash_relocate_failure_keeps_clone_intact() {
    seq!(
        let (_root, repo, backend) = sim_setup("relocatefail", 1); clone_ok(&repo, &backend, "b1",
        None); backend.fail_relocate_calls.set(1); let error = rm(&repo, &backend, "b1", false,
        false).unwrap_err(); assert!(error.contains("relocate"));
        check!(repo.clone_dir("b1").join("meta").is_file(); repo.clone_mount("b1").is_dir());
        assert_admin_matches(&repo, "b1"); assert_eq!(clone_count(&repo, &backend), 1); if let
        Ok(mut entries) = fs::read_dir(repo.trash_dir()) { assert!(entries.next().is_none(),
            "failed rm left a trash entry"); }; assert_invariants(&repo, &backend); rm_ok(&repo,
        &backend, "b1"); assert_invariants(&repo, &backend);
    );
}
#[test]
fn activate_failure_rolls_back_new_completely() {
    seq!(
        let (_root, repo, backend) = sim_setup("activatefail", 1);
        backend.fail_pool_claim.set(true); backend.fail_activate.set(true); let error =
        clone::new_clone(&repo, &backend, &SimTasks, "b1", None).unwrap_err();
        assert!(error.contains("activate")); check!(clone_count(&repo, &backend) == 0;
        !repo.clone_dir("b1").exists()); check!(!repo.clone_mount("b1").exists();
        !repo.admin_dir(&repo.admin_name("b1")).exists()); let refs = git::run(&repo.main_root,
        &["rev-parse", "--verify", "--quiet", "refs/heads/b1"]); assert!(refs.is_err()); let wt =
        clone_ok(&repo, &backend, "b1", None); assert!(wt.is_dir()); clone_ok(&repo, &backend,
        "b2", None); assert_invariants(&repo, &backend);
    );
}
#[test]
fn failed_init_rolls_back_and_allows_retry() {
    seq!(
        let root = TempRoot::new("initfail"); let repo = init_repo(&root); let backend =
        SimBackend::new(); let warm = Some(vec![WarmStep::command("echo boom >&2; exit 7")]); let
        opts = BuildOptions { warm_steps: warm, ..Default::default() }; let error =
        golden::init(&repo, &backend, opts).unwrap_err();
        assert!(error.contains("warm step failed")); check!(!repo.state_dir.exists();
        !repo.clone_root.exists(); !repo.current_path().exists()); let worktrees =
        git::run(&repo.main_root, &["worktree", "list", "--porcelain"]).unwrap();
        assert_eq!(worktrees.matches("worktree ").count(), 1); let warm =
        Some(vec![WarmStep::command(WARM)]); let opts = BuildOptions { pool_depth: Some(1),
            warm_steps: warm, ..Default::default() }; golden::init(&repo, &backend, opts).unwrap();
        assert_eq!(gen_of(&repo), 1); assert_invariants(&repo, &backend);
    );
}
#[test]
fn failed_refresh_keeps_old_generation_and_clones() {
    seq!(
        let (_root, repo, backend) = sim_setup("refreshfail", 1); clone_ok(&repo, &backend,
        "keepme", None); let old_commit = golden_meta(&repo, 1).commit;
        commit_file(&repo.main_root, "src/a.txt", "v2\n", "c2");
        backend.fail_golden_begin.set(true); assert!(golden::refresh(&repo, &backend,
        BuildOptions::default()).is_err()); assert_eq!(gen_of(&repo), 1);
        assert_eq!(golden_meta(&repo, 1).commit, old_commit); assert_invariants(&repo, &backend);
        assert_eq!(git::status_porcelain(&repo.clone_worktree("keepme")).unwrap(), ""); let
        refreshed = golden::refresh(&repo, &backend, BuildOptions::default()).unwrap();
        eqs!(refreshed.generation => 2; gen_of(&repo) => 2); assert_invariants(&repo, &backend);
    );
}
struct NoopTasks;
impl Tasks for NoopTasks {
    fn refill(&self, _repo: &Repo) {}
    fn reap(&self, _repo: &Repo, _trash_entry: &Path) {}
}
#[test]
fn background_tasks_respect_locks_and_deletion() {
    seq!(
        let (root, repo, backend) = sim_setup("background", 1); clone::new_clone(&repo, &backend,
        &NoopTasks, "b1", None).unwrap(); assert!(!repo.pool_slot_dir(1).join("meta").exists());
        let guard = FileLock::acquire(&repo.state_dir.join("refresh.lock")).unwrap();
        backend.volume_mounted.set(true); pool::refill_background(&repo, &backend).unwrap();
        assert!(!repo.pool_slot_dir(1).join("meta").exists()); drop(guard);
        pool::refill_background(&repo, &backend).unwrap();
        assert!(repo.pool_slot_dir(1).join("meta").is_file()); assert_invariants(&repo, &backend);
        trash::remove(&repo, &backend, &NoopTasks, "b1", false, false).unwrap(); let entries:
        Vec<PathBuf> = fs::read_dir(repo.trash_dir()).unwrap().map(|e|
        e.unwrap().path()).collect(); assert_eq!(entries.len(), 1); let before =
        backend.settle_calls.get(); let guard =
        FileLock::acquire(&repo.state_dir.join("refresh.lock")).unwrap();
        trash::reap_background(&repo, &backend, &entries[0]).unwrap();
        assert_eq!(backend.settle_calls.get(), before); drop(guard);
        backend.volume_mounted.set(false); trash::reap_background(&repo, &backend,
        &entries[0]).unwrap(); assert_eq!(backend.settle_calls.get(), before);
        backend.volume_mounted.set(true); trash::reap_background(&repo, &backend,
        &entries[0]).unwrap(); assert_eq!(backend.settle_calls.get(), before + 1);
        assert!(entries[0].is_dir(), "settle must retain trash for restore");
        assert_invariants(&repo, &backend); assert!(trash::restore(&repo, &backend, "b1").is_ok());
        assert_invariants(&repo, &backend); trash::remove(&repo, &backend, &NoopTasks, "b1", false,
        false).unwrap(); trash::empty(&repo, &backend).unwrap();
        assert!(trash::list(&repo).unwrap().is_empty()); golden::deinit(&repo, &backend).unwrap();
        assert!(!repo.state_dir.exists()); pool::refill_background(&repo, &backend).unwrap(); let
        fake_entry = root.at(&["fake-trash-entry"]); fs::create_dir_all(&fake_entry).unwrap();
        trash::reap_background(&repo, &backend, &fake_entry).unwrap();
        assert!(fake_entry.is_dir()); check!(!repo.state_dir.exists(); !repo.clone_root.exists());
    );
}
#[test]
fn force_rm_and_mount_ensure_volume_when_detached() {
    seq!(
        let (_root, repo, backend) = sim_setup("volumemount", 1); clone_ok(&repo, &backend, "b1",
        None); backend.volume_mounted.set(false); let infos = clone::list(&repo,
        &backend).unwrap(); assert_eq!(infos.len(), 1); assert!(!infos[0].mounted);
        assert!(rm(&repo, &backend, "b1", false, false).is_err()); assert!(rm(&repo, &backend,
        "b1", true, false).is_ok()); assert_invariants(&repo, &backend);
        backend.volume_mounted.set(false); clone::mount(&repo, &backend, None).unwrap();
        assert!(backend.volume_mounted.get()); assert_invariants(&repo, &backend);
    );
}
#[test]
fn restore_roundtrip_and_conflicts() {
    seq!(
        let (_root, repo, backend) = sim_setup("restore", 1); let wt = clone_ok(&repo, &backend,
        "b1", None); let h = head(&wt); rm_ok(&repo, &backend, "b1"); assert!(clone::list(&repo,
        &backend).unwrap().is_empty()); assert_eq!(trash::list(&repo).unwrap().len(), 1); let
        restored = restore_ok(&repo, &backend, "b1"); assert_eq!(restored, wt);
        assert_eq!(head(&wt), h); assert_clean_worktree(&repo, "b1"); assert_invariants(&repo,
        &backend); write_str(wt.join("src/a.txt"), "dirty\n"); rm(&repo, &backend, "b1", true,
        false).unwrap(); let restored = restore_ok(&repo, &backend, "b1");
        assert_file(restored.join("src/a.txt"), "dirty\n");
        assert!(!git::status_porcelain(&restored).unwrap().is_empty());
        write_str(restored.join("src/a.txt"), "v1\n");
        assert!(git::status_porcelain(&restored).unwrap().is_empty()); rm(&repo, &backend, "b1",
        false, true).unwrap(); assert_no_branch(&repo, "b1"); restore_ok(&repo, &backend, "b1");
        assert_branch(&repo, "b1", &h); assert_clean_worktree(&repo, "b1"); rm_ok(&repo,
        &backend, "b1"); let item_id = trash::list(&repo).unwrap()[0].id.clone(); clone_opts(&repo,
        &backend, "other", &new_opts(Some("b1"), false, None)); let error = trash::restore(&repo,
        &backend, &item_id).unwrap_err(); assert!(error.contains("already exists")); rm_ok(&repo,
        &backend, "b1"); let items = trash::list(&repo).unwrap(); assert_eq!(items.len(), 2); let
        error = trash::restore(&repo, &backend, "b1").unwrap_err();
        assert!(error.contains("multiple")); let newest = items[0].id.clone(); restore_ok(&repo,
        &backend, &newest); trash::empty(&repo, &backend).unwrap();
        assert!(trash::list(&repo).unwrap().is_empty()); assert_invariants(&repo, &backend);
    );
}
#[test]
fn copy_paths_copy_fresh_from_main_checkout() {
    seq!(
        let root = TempRoot::new("copy"); let repo = init_repo(&root); let backend =
        SimBackend::new(); write_str(repo.main_root.join(".env.local"), "A=1\n"); let opts =
        BuildOptions { pool_depth: Some(1), warm_steps: Some(vec![WarmStep::command(WARM)]),
            copy_paths: Some(vec![".env.local".to_string()]), ..Default::default() };
        assert!(golden::init(&repo, &backend, opts).is_ok()); let b1 = clone_ok(&repo, &backend,
        "b1", None); assert_file(b1.join(".env.local"), "A=1\n");
        assert!(git::status_porcelain(&b1).unwrap().is_empty());
        write_str(repo.main_root.join(".env.local"), "A=2\n"); let b2 = clone_ok(&repo, &backend,
        "b2", None); assert_file(b2.join(".env.local"), "A=2\n");
        assert_file(b1.join(".env.local"), "A=1\n"); assert_invariants(&repo, &backend);
    );
}
#[test]
fn hook_context_and_rendering_bounds_property() {
    seq!(
        let mut rng = Rng(0x40c0_ffee_2026_0013); for iteration in 0..50u32 { let count =
            rng.below(80) as usize; let mut clones = Vec::new(); for index in 0..count { let suffix
                = "é".repeat((rng.below(220) + 1) as usize);
                clones.push(hook_clone(&format!("clone-{index:02}"), &format!("branch/{index:02}"),
                rng.below(2) == 0, &format!("/tmp/supertree/{iteration}/{index}/{suffix}"))); } let
            current = if count == 0 { "main checkout".to_string() } else {
                "clone `clone-00` (branch `branch/00`)".to_string() }; let text =
            hooks::render_context("demo", iteration + 1, &current, &clones); assert_eq!(text,
            hooks::render_context("demo", iteration + 1, &current, &clones)); assert!(text.len() <=
            hooks::HOOK_CONTEXT_MAX_BYTES); assert!(text.contains(&format!("golden generation {}",
            iteration + 1))); assert!(text.contains("rules:")); assert!(text.lines().count() <=
            hooks::HOOK_CONTEXT_CLONES_MAX + 7); assert!(text.lines().all(|line|
            line.chars().count() <= hooks::HOOK_LINE_MAX_CHARS)); if count >
            hooks::HOOK_CONTEXT_CLONES_MAX { assert!(text.contains("more clone(s) omitted")); } };
        let small = vec![hook_clone("alpha", "feature/a", true, "/tmp/repo/alpha"),
        hook_clone("beta", "feature/b", false, "/tmp/repo/beta")]; let text =
        hooks::render_context("demo", 3, "main checkout", &small); contains!(text;
        "repo `demo`, golden generation 3"; "current checkout: main checkout"); contains!(text;
        "- alpha [branch feature/a] mounted: /tmp/repo/alpha"); contains!(text;
        "- beta [branch feature/b] detached: /tmp/repo/beta"); contains!(text; "supertree new";
        "git worktree remove"; "supertree rm"); contains!(text; "supertree checkpoint";
        "supertree rewind"); lacks!(text; "omitted"); let binary =
        Path::new("/tmp/supertree 'bin' dir/supertree"); let script =
        hooks::render_claude_hook_script(binary).unwrap();
        check!(script.starts_with("#!/bin/sh\n"); script.contains(hooks::HOOK_SCRIPT_MARKER));
        contains!(script; " hook context\n"; "supertree '\\''bin'\\'' dir"); assert!(script.len()
        <= hooks::HOOK_SCRIPT_MAX_BYTES);
        assert!(hooks::render_claude_hook_script(Path::new("/tmp/bad\npath")).is_err());
        assert!(hooks::render_claude_hook_script(&overlong_path()).is_err()); let script_path =
        Path::new("/tmp/repo \"q\" \\ hooks/context.sh"); let settings =
        hooks::render_claude_settings(script_path).unwrap(); contains!(settings;
        "\"SessionStart\""; "startup|resume|clear|compact|fork"); contains!(settings;
        "\"command\": \"/bin/sh\""; "\"args\""; "\\\"q\\\""; "\\\\ hooks"); assert!(settings.len()
        <= hooks::HOOK_SETTINGS_MAX_BYTES);
        assert!(hooks::render_claude_settings(Path::new("/tmp/bad\nsettings")).is_err()); let
        plugin = hooks::render_opencode_plugin(binary).unwrap(); contains!(plugin;
        hooks::OPENCODE_PLUGIN_MARKER; "Plugin.define"; "id: \"supertree\""); contains!(plugin;
        "session.hook(\"context\""; "execFile(BINARY, [\"hook\", \"context\"]"); contains!(plugin;
        "\"/tmp/supertree 'bin' dir/supertree\""); assert!(plugin.len() <=
        hooks::OPENCODE_PLUGIN_MAX_BYTES); assert_eq!(plugin,
        hooks::render_opencode_plugin(binary).unwrap());
        assert!(hooks::render_opencode_plugin(Path::new("/tmp/bad\npath")).is_err());
        assert!(hooks::render_opencode_plugin(&overlong_path()).is_err());
    );
}
#[test]
fn macos_image_format_selection_and_probe_property() {
    seq!(
        let mut rng = Rng(0xa51f_2026_2600_0001); let requests: [Option<&str>; 8] = [None,
        Some("auto"), Some(""), Some("sparse"), Some("ASIF"), Some(" Sparse "), Some("asif"),
        Some("auto")]; let parse = |request: Option<&str>|
        macos_image::parse_image_request(request); for _ in 0..120u32 { let request =
            *rng.pick(&requests); let parsed = parse(request).unwrap(); let expected_request =
            match request.map(|value| value.trim().to_ascii_lowercase()).as_deref() { None |
                Some("") | Some("auto") => None, Some("asif") => Some(MacosImageFormat::Asif),
                Some("sparse") => Some(MacosImageFormat::Sparse), Some(_) => unreachable!(), };
            assert_eq!(parsed, expected_request); let supported = rng.below(2) == 0; let selected =
            macos_image::select_image_format(parsed, supported); let expected_format = match
            (parsed, supported) { (Some(MacosImageFormat::Sparse), _) => MacosImageFormat::Sparse,
                (Some(MacosImageFormat::Asif), true) => MacosImageFormat::Asif,
                (Some(MacosImageFormat::Asif), false) => MacosImageFormat::Sparse, (None, true) =>
                MacosImageFormat::Asif, (None, false) => MacosImageFormat::Sparse, };
            assert_eq!(selected, expected_format); }; check!(parse(Some("bogus")).is_err();
        parse(Some(&"x".repeat(4097))).is_err()); assert!(parse(Some("auto")).unwrap().is_none());
        assert_eq!(parse(Some("ASIF")).unwrap(), Some(MacosImageFormat::Asif)); let help = |text:
        &str| macos_image::help_mentions_asif(text); let raw =
        "  -f, --format <format>  one of [\"RAW\", \"ASIF\", \"UDSB\"]"; let no_asif =
        "  -f, --format <format>  one of [\"RAW\", \"UDSB\"]"; check!(help(raw);
        help("format = asif"); !help(no_asif); !help("basif is not asiff"));
        assert_eq!(MacosImageFormat::Asif.label(), "asif");
        assert_eq!(MacosImageFormat::Sparse.label(), "sparseimage");
        assert_ne!(MacosImageFormat::Asif.file_name(), MacosImageFormat::Sparse.file_name());
        assert!(MacosImageFormat::Asif.file_name().ends_with(".asif"));
        assert!(MacosImageFormat::Sparse.file_name().ends_with(".sparseimage")); for supported in
        [false, true] { let selected =
            macos_image::select_image_format(Some(MacosImageFormat::Sparse), supported);
            assert_eq!(selected, MacosImageFormat::Sparse); }
    );
}
#[test]
fn tui_navigation_render_and_decode_property() {
    seq!(
        let clones: Vec<TuiClone> = (0..20u32).map(|index| { let name =
            format!("alpha-{index:02}"); tui_clone(name.clone(), format!("branch-{index:02}"),
            index % 2 == 0, format!("/tmp/supertree/{name}/demo")) }).collect(); let mut state =
        TuiState::new(clones.clone()).unwrap(); assert_eq!(state.selected(), 0); let first =
        state.render(); contains!(first; "alpha-00"; "alpha-11"); lacks!(first; "alpha-12");
        assert!(first.lines().count() <= tui::TUI_ROWS_MAX + 4); assert!(first.lines().all(|line|
        line.chars().count() <= tui::TUI_LINE_WIDTH)); for _ in 0..50 {
            assert_eq!(state.handle(TuiKey::Down), TuiAction::None); }; assert_eq!(state.selected(),
        19); let last = state.render(); contains!(last; "alpha-19");
        assert!(last.lines().any(|line| line.starts_with("> alpha-19"))); lacks!(last;
        "> alpha-11"); assert_eq!(state.handle(TuiKey::Mount),
        TuiAction::Mount("alpha-19".to_string())); assert_eq!(state.handle(TuiKey::Remove),
        TuiAction::None); assert!(state.message().contains("press y to confirm"));
        assert_eq!(state.handle(TuiKey::Down), TuiAction::None); assert_eq!(state.selected(), 19);
        assert!(state.message().contains("cancelled")); assert_eq!(state.handle(TuiKey::Remove),
        TuiAction::None); eqs!(state.handle(TuiKey::Confirm) =>
        TuiAction::Remove("alpha-19".to_string()); state.handle(TuiKey::Confirm) =>
        TuiAction::None); assert!(state.message().contains("nothing to confirm"));
        eqs!(state.handle(TuiKey::Refresh) => TuiAction::Refresh; state.handle(TuiKey::Up) =>
        TuiAction::None); assert_eq!(state.selected(), 18); let only =
        tui_clone("only".to_string(), "main".to_string(), true,
        "/tmp/supertree/only/demo".to_string()); state.replace_clones(vec![only]).unwrap();
        assert_eq!(state.selected(), 0); let single = state.render(); contains!(single; "> only";
        "mounted"); assert!(single.lines().all(|line| line.chars().count() <=
        tui::TUI_LINE_WIDTH)); let mut empty = TuiState::new(Vec::new()).unwrap();
        eqs!(empty.handle(TuiKey::Down) => TuiAction::None; empty.handle(TuiKey::Up) =>
        TuiAction::None; empty.handle(TuiKey::Mount) => TuiAction::None;
        empty.handle(TuiKey::Remove) => TuiAction::None);
        assert!(empty.message().contains("no clone selected")); eqs!(empty.handle(TuiKey::Refresh)
        => TuiAction::Refresh); assert!(empty.render().contains("(no clones)"));
        eqs!(empty.handle(TuiKey::Quit) => TuiAction::Quit); assert!(empty.quit());
        eqs!(empty.handle(TuiKey::Mount) => TuiAction::Quit); let too_many =
        vec![clones[0].clone(); tui::TUI_CLONES_MAX + 1];
        assert!(TuiState::new(too_many.clone()).is_err());
        assert!(state.replace_clones(too_many).is_err());
        assert_eq!(tui::decode_input(b"jkmrdyqnq\x03\x1b[A\x1b[Bx z\n").unwrap(), tui_keys!( Down
        Up Mount Refresh Remove Confirm Quit Cancel Quit Quit Up Down Cancel Cancel ));
        assert!(tui::decode_input(&vec![b'j'; tui::TUI_INPUT_MAX_BYTES + 1]).is_err());
    );
}
#[test]
fn fast_repo_discovery_and_refs_match_git_property() {
    seq!(
        let root = TempRoot::new("fast-git"); let repo = init_repo(&root); let main =
        repo.main_root.clone(); let linked = root.at(&["linked"]); git_ok(&main, &["worktree",
        "add", "-q", "-b", "linked-branch", linked.to_str().unwrap()]); mkdir(linked.join("src"));
        let h = head(&main); git::create_branch(&main, "fast-loose", &h).unwrap();
        git::create_branch(&main, "fast-packed", &h).unwrap(); let reflog =
        repo.common_dir.join("logs/refs/heads/fast-loose"); let fields: Vec<String> =
        read_str(&reflog).split_whitespace() .map(str::to_string).collect(); eqs!(fields.len() =>
        6; fields[0] => "0".repeat(h.len()); fields[1] => h); check!(fields[2] == "Prop"; fields[3]
        == "<prop@example.com>"; fields[4].parse::<u64>().is_ok());
        assert!(fields[5].starts_with(['+', '-']) && fields[5].len() == 5);
        assert!(git::create_branch(&main, "fast-loose", &h).unwrap_err()
        .contains("already exists")); git::create_branch(&main, "direct/nested", &h).unwrap(); for
        branch in ["direct-drop", "packed-drop", "merged-drop"] { git::create_branch(&main, branch,
            &h).unwrap(); }; git::delete_branch(&main, "merged-drop").unwrap();
        assert_no_branch(&repo, "merged-drop");
        check!(!repo.common_dir.join("refs/heads/merged-drop").exists();
        !repo.common_dir.join("logs/refs/heads/merged-drop").exists());
        git::delete_created_branch(&main, "direct-drop", &h).unwrap(); assert_no_branch(&repo,
        "direct-drop"); assert!(!repo.common_dir.join("logs/refs/heads/direct-drop").exists());
        git_ok(&main, &["pack-refs", "--all"]); git::delete_created_branch(&main, "packed-drop",
        &h).unwrap(); assert_no_branch(&repo, "packed-drop"); for dir in [main.clone(),
        main.join("src"), linked.clone(), linked.join("src")] { let discovered =
            Repo::discover_in(&dir).unwrap(); let common = git::run(&dir, &["rev-parse",
            "--path-format=absolute", "--git-common-dir"]).unwrap();
            assert_eq!(discovered.common_dir, PathBuf::from(common.trim()));
            assert_eq!(discovered.main_root, main); assert_eq!(discovered.state_dir,
            discovered.common_dir.join("supertree")); assert_eq!(discovered.clone_root,
            discovered.main_root.parent().unwrap() .join(format!("{}.supertree",
            discovered.repo_name))); }; for branch in ["main", "fast-loose", "fast-packed",
        "linked-branch"] { let expected = git::run(&main, &["rev-parse", "--verify", "--quiet",
            &format!("refs/heads/{branch}")]).unwrap(); assert_eq!(git::branch_head(&main,
            branch).unwrap(), expected.trim(), "branch {branch}"); }; assert_no_branch(&repo,
        "does-not-exist"); eqs!(head(&main) => h; head(&linked) => h); git_ok(&linked,
        &["checkout", "--detach", "-q", &h]); assert_eq!(head(&linked), h); git_ok(&main,
        &["worktree", "remove", "--force", linked.to_str().unwrap()]);
        assert!(Repo::discover_in(&main.join("does-not-exist")).is_err());
    );
}
#[test]
fn copy_directories_and_globs_property() {
    seq!(
        let root = TempRoot::new("copyglob"); let repo = init_repo(&root); let source =
        &repo.main_root; let w = |path: &str, content: &str| write_str(source.join(path), content);
        w(".env.local", "A=1\n"); w(".env.staging", "STAGE=1\n"); for dir in
        ["secrets/config/nested", "secrets/config/empty", "secrets/deep/one", "secrets/deep/two"] {
            mkdir(source.join(dir)); }; for (path, content) in [("secrets/config/app.toml",
        "app=1\n"), ("secrets/config/nested/n.conf", "n=1\n"), ("secrets/root.txt", "root\n"),
        ("secrets/root2.txt", "root2\n"), ("secrets/root.log", "log\n"), ("secrets/top.json",
        "top\n"), ("secrets/deep/one/a.json", "a\n"), ("secrets/deep/two/b.json", "b\n"),
        ("secrets/deep/two/c.txt", "c\n")] { w(path, content); }; symlink("../root.txt",
        source.join("secrets/config/link")).unwrap(); let destination = root.at(&["dest"]); let
        patterns = [".env*", "secrets/config", "secrets/*.txt", "secrets/**/*.json",
        "missing/*.js", "missing-literal"]; local::copy_local_files(&repo,
        &patterns.map(str::to_string), &destination).unwrap(); let dst = |path: &str|
        destination.join(path); assert_file(dst(".env.local"), "A=1\n");
        assert_file(dst(".env.staging"), "STAGE=1\n"); assert_file(dst("secrets/config/app.toml"),
        "app=1\n"); assert_file(dst("secrets/config/nested/n.conf"), "n=1\n");
        assert!(dst("secrets/config/empty").is_dir()); let link = dst("secrets/config/link");
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(&link).unwrap(), PathBuf::from("../root.txt"));
        assert_file(dst("secrets/root.txt"), "root\n"); assert_file(dst("secrets/root2.txt"),
        "root2\n"); assert!(!dst("secrets/root.log").exists());
        assert_file(dst("secrets/top.json"), "top\n"); assert_file(dst("secrets/deep/one/a.json"),
        "a\n"); assert_file(dst("secrets/deep/two/b.json"), "b\n");
        assert!(!dst("secrets/deep/two/c.txt").exists());
        assert!(!destination.join("missing").exists()); w(".env.local", "A=2\n");
        local::copy_local_files(&repo, &[".env*".to_string()], &destination).unwrap();
        assert_file(dst(".env.local"), "A=2\n"); let starstar_dest = root.at(&["starstar"]);
        local::copy_local_files(&repo, &["secrets/config/**".to_string()],
        &starstar_dest).unwrap(); assert_file(starstar_dest.join("secrets/config/app.toml"),
        "app=1\n"); assert!(starstar_dest.join("secrets/config/empty").is_dir()); let wildcard_dest
        = root.at(&["wildcard"]); local::copy_local_files(&repo, &["*".to_string()],
        &wildcard_dest).unwrap(); assert!(!wildcard_dest.join(".git").exists());
        assert!(wildcard_dest.join("src/a.txt").is_file());
        assert!(wildcard_dest.join("secrets/config/app.toml").is_file());
    );
}
#[test]
fn copy_bounds_are_enforced() {
    seq!(
        let root = TempRoot::new("copybounds"); let repo = init_repo(&root); let destination =
        root.at(&["dest"]); let fail = |patterns: &[&str], needle: &str, want: &str| { let patterns:
            Vec<String> = patterns.iter().map(|path| path.to_string()).collect(); let error =
            local::copy_local_files(&repo, &patterns, &destination)
            .expect_err(want); assert!(error.contains(needle),
            "error was {error}"); }; let many = repo.main_root.join("many"); mkdir(&many); for
        index in 0..(local::COPY_MATCHES_MAX + 1) {
            write_str(many.join(format!("f-{index:04}.txt")), "x"); };
        fail(&["many/*.txt"], "matched more than", "match bound expected");
        let bulk = repo.main_root.join("bulk"); mkdir(&bulk); for index in
        0..=local::COPY_ENTRIES_MAX { write_str(bulk.join(format!("f-{index:04}.txt")), "x"); };
        fail(&["bulk"], "bound", "entry bound expected"); let mut deep = repo.main_root.join("deep");
        for _ in 0..65 { deep = deep.join("d"); }; mkdir(&deep); write_str(deep.join("leaf.txt"), "x");
        fail(&["deep"], "depth bound", "depth bound expected");
    );
}
#[test]
fn new_base_and_existing_branch_property() {
    seq!(
        let (_root, repo, backend) = sim_setup("newmode", 1); let c1 = head(&repo.main_root);
        git_ok(&repo.main_root, &["checkout", "-q", "-b", "side"]); commit_file(&repo.main_root,
        "src/a.txt", "side\n", "side"); git_ok(&repo.main_root, &["checkout", "-q", "main"]);
        commit_file(&repo.main_root, "src/a.txt", "main2\n", "main2"); let c2 =
        head(&repo.main_root); assert_eq!(golden_meta(&repo, 1).commit, c1); let existing =
        clone_opts(&repo, &backend, "side", &new_opts(None, true, None));
        assert_eq!(head(&existing), branch_of(&repo, "side"));
        assert_file(existing.join("src/a.txt"), "side\n"); assert!(clean(&existing));
        assert_file(existing.join("node_modules/x.js"), "installed\n"); let opts =
        new_opts(Some("side2"), true, None); assert!(clone::new_clone_with(&repo, &backend,
        &SimTasks, "side", &opts).is_err()); let opts = new_opts(Some("maincopy"), true, None);
        assert!(clone::new_clone_with(&repo, &backend, &SimTasks, "main", &opts).is_err()); let
        based = clone_opts(&repo, &backend, "from-base", &new_opts(None, false, Some(c2.clone())));
        assert_eq!(head(&based), c2); assert_file(based.join("src/a.txt"), "main2\n");
        assert!(clean(&based)); assert_file(based.join("node_modules/x.js"), "installed\n"); let
        opts = new_opts(None, true, Some(c1)); assert!(clone::new_clone_with(&repo, &backend,
        &SimTasks, "bad", &opts).is_err()); assert_invariants(&repo, &backend);
    );
}
#[test]
fn fork_preserves_commits_and_uncommitted_changes() {
    seq!(
        let (_root, repo, backend) = sim_setup("fork", 1); let source = clone_ok(&repo, &backend,
        "src", None); commit_file(&source, "src/a.txt", "committed\n", "work"); let source_head =
        head(&source); write_str(source.join("src/a.txt"), "dirty-fork\n"); let fork =
        clone::fork_clone(&repo, &backend, "src", "fork-branch", None).unwrap(); assert_ne!(fork,
        source); eqs!(head(&fork) => source_head; branch_of(&repo, "fork-branch") => source_head);
        assert_file(fork.join("src/a.txt"), "dirty-fork\n"); assert!(!clean(&fork));
        assert_file(fork.join("node_modules/x.js"), "installed\n"); assert_eq!(head(&source),
        source_head); assert_invariants(&repo, &backend); assert!(clone::fork_clone(&repo,
        &backend, "missing", "other-fork", None).is_err()); assert!(clone::fork_clone(&repo,
        &backend, "src", "fork-branch", Some("fork-second")).is_err()); assert_eq!(branch_of(&repo,
        "fork-branch"), source_head); assert!(!repo.clone_dir("fork-second").exists());
        assert_invariants(&repo, &backend); rm(&repo, &backend, "src", true, false).unwrap();
        rm(&repo, &backend, "fork-branch", true, false).unwrap(); empty_trash(&repo, &backend);
        deinit(&repo, &backend);
    );
}
#[test]
fn command_runner_enforces_timeout_and_captures_output() {
    seq!(
        let sh = |script: &str, label: &str, timeout: Duration| { let mut command =
            Command::new("/bin/sh"); command.args(["-c", script]); run_command(command, label,
            timeout) }; let two = Duration::from_secs(2); let ok = sh("printf out; printf err >&2",
        "test command", two).unwrap(); assert!(ok.status.success());
        assert_eq!(String::from_utf8_lossy(&ok.stdout), "out");
        assert_eq!(String::from_utf8_lossy(&ok.stderr), "err"); let failed =
        sh("printf problem >&2; exit 3", "failing command", two).unwrap();
        assert!(!failed.status.success()); assert_eq!(String::from_utf8_lossy(&failed.stderr),
        "problem"); let started = Instant::now(); let error = sh("(sleep 5) & wait",
        "slow command", Duration::from_millis(120)) .err().expect("timeout expected");
        assert!(error.contains("timed out"), "unexpected error: {error}");
        assert!(started.elapsed() < two); let result = sh("yes x | head -c 1000000",
        "large output", two).unwrap(); assert!(result.status.success());
        assert_eq!(result.stdout.len(), 1_000_000);
    );
}
#[test]
fn gc_purges_expired_trash_and_cleans_stale_clone_artifacts() {
    seq!(
        let (_root, repo, backend) = sim_setup("gc", 1); clone_ok(&repo, &backend, "recent", None);
        rm_ok(&repo, &backend, "recent"); clone_ok(&repo, &backend, "old", None); rm_ok(&repo,
        &backend, "old"); let items = trash::list(&repo).unwrap(); assert_eq!(items.len(), 2); let
        old_id = items.iter().find(|item| item.entry.name == "old").unwrap().id.clone(); let
        old_path = repo.trash_dir().join(&old_id).join("entry"); let mut data =
        TrashEntry::load(&old_path).unwrap(); data.created_at = 1; data.save(&old_path).unwrap();
        let golden_dir = repo.clone_root.join(".sim-golden/g-1"); let ghost_state =
        repo.clone_dir("ghost"); mkdir(&ghost_state); write_str(ghost_state.join("creating.lock"),
        ""); copy_tree(&golden_dir, &repo.clone_mount("ghost")).unwrap(); let golden_index =
        repo.golden_gen_dir(1).join("index"); let register = |name: &str| { let branch =
            format!("ref: refs/heads/{name}\n"); git::register_worktree(&repo.common_dir,
            &repo.admin_name(name), &repo.clone_worktree(name), &branch, &golden_index,
            "test").unwrap(); }; register("ghost"); let active_state = repo.clone_dir("active");
        mkdir(&active_state); let active_lock =
        FileLock::acquire(&active_state.join("creating.lock")).unwrap(); register("active");
        mkdir(repo.pool_slot_dir(1)); let marker = repo.pool_slot_dir(1).join("claiming");
        write_str(&marker, "1"); let old_time = std::time::SystemTime::now() -
        std::time::Duration::from_secs(1200); let marker_file =
        fs::OpenOptions::new().write(true).open(&marker).unwrap();
        marker_file.set_modified(old_time).unwrap(); let report = gc::run(&repo,
        &backend).unwrap(); eqs!(report.trash_checked => 2; report.trash_purged => 1;
        report.stale_clones => 1); assert_eq!(report.stale_pool_slots, 1); let remaining =
        trash::list(&repo).unwrap(); assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].entry.name, "recent"); check!(!ghost_state.exists();
        !admin_path(&repo, "ghost").exists()); check!(!repo.clone_mount("ghost").exists();
        admin_path(&repo, "active").exists()); assert!(!repo.pool_slot_dir(1).exists());
        drop(active_lock); let report = gc::run(&repo, &backend).unwrap();
        assert_eq!(report.stale_clones, 1); assert!(!active_state.exists());
        assert!(trash::restore(&repo, &backend, "recent").is_ok()); empty_trash(&repo, &backend);
        assert!(trash::list(&repo).unwrap().is_empty());
    );
}
#[test]
fn gc_cleans_orphan_branches_only_when_stale_unmoved_and_unused() {
    seq!(
        let (_root, repo, backend) = sim_setup("orphan-branches", 1); let c1 =
        head(&repo.main_root); let golden_index = repo.golden_gen_dir(1).join("index"); let stale =
        |branch: &str, state: &Path| { git::create_branch(&repo.main_root, branch, &c1).unwrap();
            mkdir(state); CreatingMeta { branch: branch.to_string(), head: c1.clone() }
            .save(&state.join("creating")).unwrap(); }; let ghost_state = repo.clone_dir("ghost");
        stale("ghost", &ghost_state); let active_state = repo.clone_dir("active"); stale("active",
        &active_state); let active_lock =
        FileLock::acquire(&active_state.join("creating.lock")).unwrap();
        git::register_worktree(&repo.common_dir, &repo.admin_name("active"),
        &repo.clone_worktree("active"), "ref: refs/heads/active\n", &golden_index,
        "test").unwrap(); let moved_state = repo.clone_dir("moved"); stale("moved", &moved_state);
        commit_file(&repo.main_root, "src/a.txt", "c2\n", "c2"); let c2 = head(&repo.main_root);
        git::update_branch_ref(&repo.main_root, "moved", &c2, &c1).unwrap(); let held_state =
        repo.clone_dir("held-main"); mkdir(&held_state); let main_head = branch_of(&repo, "main");
        CreatingMeta { branch: "main".to_string(), head: main_head.clone() }
        .save(&held_state.join("creating")).unwrap(); git::create_branch(&repo.main_root,
        "corrupt", &c1).unwrap(); let corrupt_state = repo.clone_dir("corrupt");
        mkdir(&corrupt_state); write_str(corrupt_state.join("creating"), "not a key value file\n");
        let report = gc::run(&repo, &backend).unwrap(); assert_eq!(report.stale_clones, 4);
        check!(!ghost_state.exists(); !moved_state.exists(); !held_state.exists();
        !corrupt_state.exists()); assert_no_branch(&repo, "ghost"); assert_branch(&repo, "moved",
        &c2); assert_branch(&repo, "main", &main_head); assert_branch(&repo, "corrupt", &c1);
        assert!(active_state.exists()); assert!(admin_path(&repo, "active").exists());
        assert_branch(&repo, "active", &c1); drop(active_lock); let report = gc::run(&repo,
        &backend).unwrap(); assert_eq!(report.stale_clones, 1); assert!(!active_state.exists());
        assert!(!admin_path(&repo, "active").exists()); assert_no_branch(&repo, "active"); let
        before = branch_of(&repo, "main"); assert!(clone::new_clone(&repo, &backend, &SimTasks,
        "main", None).is_err()); assert_eq!(branch_of(&repo, "main"), before);
        assert!(!repo.clone_dir("main").exists()); deinit(&repo, &backend);
    );
}
#[test]
fn toolchain_detection_property() {
    seq!(
        let root = TempRoot::new("detect"); let dir = root.at(&["repo"]); mkdir(&dir); let mut rng
        = Rng(0xfeed_face_cafe_beef); for iteration in 0..40u32 { let _ = fs::remove_dir_all(&dir);
            mkdir(&dir); let flags: [bool; 10] = std::array::from_fn(|_| rng.below(2) == 0); let
            [package, pnpm, yarn, npm, bun, uv, poetry, bundle, go, composer] = flags; for
            (present, name, content) in [ (package, "package.json", "{}\n"), (pnpm,
            "pnpm-lock.yaml", "\n"), (yarn, "yarn.lock", "\n"), (npm, "package-lock.json", "{}\n"),
            (bun, "bun.lock", "\n"), (uv, "uv.lock", "\n"), (poetry, "poetry.lock", "\n"), (bundle,
            "Gemfile.lock", "\n"), (go, "go.mod", "module x\n"), (go, "go.sum", "\n"), (composer,
            "composer.lock", "{}\n"), ] { if present { write_str(dir.join(name), content); } }; let
            tool_on = |tool: &str| -> bool { match tool { "pnpm" => pnpm && iteration % 3 != 0,
                    "yarn" => yarn && iteration % 2 == 0, "npm" => npm, "bun" => bun, "uv" => uv &&
                    iteration % 5 != 0, "poetry" => poetry, "bundle" => bundle, "go" => go,
                    "composer" => composer, _ => false, } }; let detected_steps =
            supertree_core::local::detect_warm_steps_with(&dir, &tool_on); let detected:
            Vec<String> = detected_steps.iter().map(|step| step.command.clone()).collect(); let
            js_detected = detected.iter().any(|cmd| { cmd.starts_with("pnpm ") ||
                cmd.starts_with("yarn ") || cmd == "npm ci" || cmd.starts_with("bun ") }); if
            js_detected { assert!(package && (pnpm || yarn || npm || bun)); }
            if detected.iter().any(|cmd| cmd.starts_with("uv ")) { assert!(uv && iteration % 5 != 0); }
            if detected.iter().any(|cmd| cmd.starts_with("poetry ")) { assert!(poetry); } let
            expected_js = package && (pnpm && iteration % 3 != 0 || yarn && iteration % 2 == 0 ||
            npm || bun); assert_eq!(js_detected, expected_js, "iteration {iteration}");
            check!(detected.len() <= 8; detected.iter().all(|cmd| !cmd.contains('\n'))); };
    );
}
#[test]
fn incremental_refresh_skips_only_unchanged_watched_steps() {
    seq!(
        let root = TempRoot::new("incremental"); let repo = init_repo(&root); let backend =
        SimBackend::new(); commit_file(&repo.main_root, "src/b.txt", "b1\n", "add b"); let
        package_cmd = concat!("mkdir -p node_modules && printf 1 >> ",
        "node_modules/package-count && echo installed > node_modules/x.js"); let build_cmd =
        concat!("printf 1 >> node_modules/build-count ", "&& echo build > node_modules/build.txt");
        let steps = vec![WarmStep::with_watch(package_cmd, &["src/b.txt"]),
        WarmStep::with_watch(build_cmd, &["src/a.txt"])]; let opts = BuildOptions { pool_depth:
            Some(1), warm_steps: Some(steps), ..Default::default() }; golden::init(&repo, &backend,
        opts).unwrap(); let first = golden_meta(&repo, 1); assert_eq!(first.step_hashes.len(), 2);
        let initial = clone_ok(&repo, &backend, "initial", None);
        assert_file(initial.join("node_modules/package-count"), "1");
        assert_file(initial.join("node_modules/build-count"), "1"); rm(&repo, &backend, "initial",
        false, true).unwrap(); empty_trash(&repo, &backend); commit_file(&repo.main_root,
        "src/a.txt", "v2\n", "change watched a"); let refreshed = golden::refresh(&repo, &backend,
        BuildOptions::default()).unwrap(); eqs!(refreshed.generation => 2; refreshed.step_hashes =>
        first.step_hashes); let after = clone_ok(&repo, &backend, "after", None);
        assert_eq!(read_str(after.join("node_modules/package-count")), "1",
        "unchanged step output must be preserved by derived golden");
        assert_eq!(read_str(after.join("node_modules/build-count")), "11",
        "changed step must rerun once on top of derived state");
        assert_file(after.join("node_modules/build.txt"), "build\n");
        assert_file(after.join("node_modules/x.js"), "installed\n"); assert!(clean(&after));
        assert_file(after.join("src/a.txt"), "v2\n"); assert_file(after.join("src/b.txt"), "b1\n");
        rm(&repo, &backend, "after", false, true).unwrap(); empty_trash(&repo, &backend); let full
        = golden::refresh(&repo, &backend, BuildOptions { full: true, ..Default::default()
        }).unwrap(); assert_eq!(full.generation, 3); let clean_clone = clone_ok(&repo, &backend,
        "clean", None); assert_file(clean_clone.join("node_modules/package-count"), "1");
        assert_file(clean_clone.join("node_modules/build-count"), "1"); rm(&repo, &backend,
        "clean", false, true).unwrap(); empty_trash(&repo, &backend); deinit(&repo, &backend);
    );
}
#[test]
fn checkpoint_rewind_roundtrip_and_rollback() {
    seq!(
        let (_root, repo, backend) = sim_setup("checkpoint", 1); let wt = clone_ok(&repo, &backend,
        "b1", None); let c1 = head(&wt); write_str(wt.join("src/a.txt"), "snap1\n");
        write_str(wt.join("node_modules/state.txt"), "one\n"); let cp1 = checkpoints::create(&repo,
        &backend, "b1", Some("first")).unwrap(); eqs!(cp1.label => "first".to_string(); cp1.head =>
        c1); assert_eq!(checkpoints::list(&repo, "b1").unwrap().len(), 1); git_ok(&wt, &["add",
        "-A"]); git_ok(&wt, &["commit", "-qm", "c2"]); let c2 = head(&wt); assert_ne!(c1, c2);
        write_str(wt.join("src/a.txt"), "snap2\n"); write_str(wt.join("node_modules/state.txt"),
        "two\n"); let cp2 = checkpoints::create(&repo, &backend, "b1", None).unwrap();
        eqs!(cp2.label => "-".to_string(); cp2.head => c2); let rewind = |id: &str|
        checkpoints::rewind(&repo, &backend, "b1", id, false).unwrap();
        write_str(wt.join("src/a.txt"), "after\n"); write_str(wt.join("node_modules/state.txt"),
        "after\n"); rewind(&cp1.id); assert_eq!(head(&wt), c1); assert_file(wt.join("src/a.txt"),
        "snap1\n"); assert_file(wt.join("node_modules/state.txt"), "one\n"); let index_meta =
        fs::metadata(admin_path(&repo, "b1").join("index")).unwrap(); assert!(
        index_meta.modified().unwrap().duration_since(std::time::UNIX_EPOCH).unwrap() .as_secs() <=
        1, "rewind must mark the restored index racy for content recheck" ); assert!(!clean(&wt));
        assert_admin_matches(&repo, "b1"); rewind(&cp2.id); assert_eq!(head(&wt), c2);
        assert_file(wt.join("src/a.txt"), "snap2\n");
        assert_file(wt.join("node_modules/state.txt"), "two\n"); assert!(!clean(&wt));
        assert_admin_matches(&repo, "b1"); write_str(wt.join("src/a.txt"),
        "live-before-failure\n"); backend.fail_checkpoint_restore.set(true); let error =
        checkpoints::rewind(&repo, &backend, "b1", &cp1.id, false).unwrap_err();
        assert!(error.contains("simulated checkpoint restore failure")); assert_eq!(head(&wt), c2);
        assert_file(wt.join("src/a.txt"), "live-before-failure\n"); assert_admin_matches(&repo,
        "b1"); rewind(&cp1.id); assert_eq!(head(&wt), c1); git_ok(&wt, &["switch", "-q", "-c",
        "other-branch"]); let mismatch = checkpoints::rewind(&repo, &backend, "b1", &cp2.id,
        false).unwrap_err(); assert!(mismatch.contains("switch back"));
        assert_eq!(git::current_branch(&wt).unwrap(), "other-branch"); git_ok(&wt, &["switch",
        "-q", "b1"]); rewind(&cp2.id); checkpoints::drop_checkpoint(&repo, &backend, "b1",
        &cp1.id).unwrap(); assert_eq!(checkpoints::list(&repo, "b1").unwrap().len(), 1);
        assert!(checkpoints::rewind(&repo, &backend, "b1", &cp1.id, false).is_err()); let refused =
        rm(&repo, &backend, "b1", false, false).unwrap_err();
        assert!(refused.contains("checkpoint")); rm(&repo, &backend, "b1", true, true).unwrap();
        assert!(checkpoints::list(&repo, "b1").unwrap().is_empty()); assert!(trash::restore(&repo,
        &backend, "b1").is_ok()); assert!(checkpoints::list(&repo, "b1").unwrap().is_empty());
        rm(&repo, &backend, "b1", true, true).unwrap(); empty_trash(&repo, &backend); deinit(&repo,
        &backend);
    );
}
#[test]
fn maintenance_runs_gc_and_refreshes_only_when_base_moves() {
    seq!(
        let (_root, repo, backend) = sim_setup("maintain", 1); commit_file(&repo.main_root,
        "src/a.txt", "v2\n", "c2"); let gc_only = maintenance::run(&repo, &backend,
        false).unwrap(); check!(!gc_only.skipped_lock; !gc_only.up_to_date;
        gc_only.refreshed.is_none()); assert_eq!(gen_of(&repo), 1); let refreshed =
        maintenance::run(&repo, &backend, true).unwrap(); check!(!refreshed.skipped_lock;
        !refreshed.up_to_date); let meta = refreshed.refreshed.expect("refresh expected");
        eqs!(meta.generation => 2; gen_of(&repo) => 2); let clone = clone_ok(&repo, &backend,
        "after", None); assert_file(clone.join("src/a.txt"), "v2\n"); let again =
        maintenance::run(&repo, &backend, true).unwrap(); check!(again.up_to_date;
        again.refreshed.is_none()); assert_eq!(gen_of(&repo), 2); let lock =
        FileLock::acquire(&repo.state_dir.join("maintain.lock")).unwrap(); let skipped =
        maintenance::run(&repo, &backend, true).unwrap(); check!(skipped.skipped_lock;
        skipped.refreshed.is_none()); drop(lock); rm(&repo, &backend, "after", false,
        true).unwrap(); empty_trash(&repo, &backend); deinit(&repo, &backend);
    );
}
#[test]
fn service_rendering_and_validation_property() {
    seq!(
        let mut rng = Rng(0x9988_7766_5544_3322); let keys = ["0123456789abcdef",
        "fedcba9876543210"]; let spec = |k: &str, e: &str, w: &str, r: bool, m: u32, l:
        Option<&str>| { ServiceSpec { repo_key: k.to_string(), executable: e.to_string(),
                working_directory: w.to_string(), refresh: r, interval_minutes: m, log_path:
                l.map(str::to_string) } }; for iteration in 0..60u32 { let key =
            rng.pick(&keys).to_string(); let minutes = (rng.below(10_076) + 5) as u32; let refresh
            = rng.below(2) == 0; let exe = format!("/opt/supertree & <bin {iteration}>"); let cwd =
            format!("/tmp/work \"repo\" <{iteration}> & %h"); let log =
            format!("/tmp/work/log-{iteration}.log"); let spec = spec(&key, &exe, &cwd, refresh,
            minutes, Some(&log)); let plist = service::render_launchd_plist(&spec).unwrap();
            contains!(plist; &format!("<string>{}</string>", service::launchd_label(&key)));
            contains!(plist; &format!("<integer>{}</integer>", minutes * 60)); lacks!(plist;
            "<bin"); contains!(plist; "&lt;"; "&amp;"); assert_eq!(plist.contains("--refresh"),
            refresh); let unit = service::render_systemd_service(&spec).unwrap(); contains!(unit;
            "Type=oneshot"; "maintain"; "%%"; "\\\""); assert_eq!(unit.contains("--refresh"),
            refresh); let timer = service::render_systemd_timer(&spec).unwrap(); contains!(timer;
            &format!("OnUnitActiveSec={minutes}min")); contains!(timer; &format!("Unit={}",
            service::systemd_unit_names(&key).0)); contains!(timer; "WantedBy=timers.target"); };
        check!(service::validate_interval(5).is_ok(); service::validate_interval(10_080).is_ok());
        check!(service::validate_interval(4).is_err();
        service::validate_interval(10_081).is_err()); let key =
        service::repo_key(Path::new("/tmp/repo")); check!(key.len() == 16; key.chars().all(|ch|
        ch.is_ascii_hexdigit())); assert_eq!(key, service::repo_key(Path::new("/tmp/repo")));
        assert_ne!(key, service::repo_key(Path::new("/tmp/repo2"))); let invalid =
        spec("not-a-key", "/bin/x", "/tmp", false, 60, None);
        assert!(service::render_launchd_plist(&invalid).is_err());
        assert!(service::render_systemd_service(&invalid).is_err());
        assert!(service::render_systemd_timer(&invalid).is_err()); let newline = spec(&key,
        "/bin/x\n", "/tmp", false, 60, None); assert!(newline.validate().is_err());
    );
}

#[test]
#[rustfmt::skip]
fn dst_fault_injection_all_backend_ops_property() {
    fn fault_err(error: &str) { assert!(error.contains("simulated"), "unexpected error: {error}"); }
    let cases: &[(Fault, bool)] = &[
        (Fault::EnsureVolume, false), (Fault::EnsureVolume, true), (Fault::TeardownVolume, false), (Fault::TeardownVolume, true),
        (Fault::GoldenBegin, false), (Fault::GoldenBegin, true), (Fault::GoldenSeal, false), (Fault::GoldenSeal, true),
        (Fault::GoldenDiscard, false), (Fault::GoldenDiscard, true), (Fault::GoldenDestroy, false), (Fault::GoldenDestroy, true),
        (Fault::GoldenCleanupAll, false), (Fault::GoldenCleanupAll, true), (Fault::CloneCreateCold, false),
        (Fault::CloneCreateCold, true), (Fault::CloneActivate, false), (Fault::CloneMount, false), (Fault::CloneAbort, false),
        (Fault::CloneAbort, true), (Fault::CloneRelocate, false), (Fault::TrashSettle, false), (Fault::TrashSettle, true),
        (Fault::TrashRestore, false), (Fault::TrashDelete, false), (Fault::TrashDelete, true), (Fault::CloneFork, false),
        (Fault::CloneFork, true), (Fault::PoolCreate, false), (Fault::PoolCreate, true), (Fault::PoolClaim, false),
        (Fault::PoolCleanup, false), (Fault::PoolCleanup, true), (Fault::CleanupPoolStrays, false),
        (Fault::CleanupPoolStrays, true), (Fault::CheckpointCreate, false), (Fault::CheckpointCreate, true),
        (Fault::CheckpointRestore, false), (Fault::CheckpointDelete, false), (Fault::CheckpointDelete, true),
        (Fault::CheckpointCleanupClone, false), (Fault::CheckpointCleanupClone, true), (Fault::CheckpointCleanupAll, false),
        (Fault::CheckpointCleanupAll, true), ];
    let opts = |pool: Option<u32>, warm: Vec<WarmStep>| BuildOptions { pool_depth: pool, warm_steps: Some(warm), ..Default::default() };
    for &(fault, after) in cases {
        let label = format!("dst-fault-{fault:?}-{after}"); let armed = |b: &SimBackend| b.arm(fault, after);
        match fault { Fault::EnsureVolume => {
                let (_root, repo, backend) = sim_setup(&label, 1); armed(&backend);
                let err = clone::new_clone(&repo, &backend, &SimTasks, "ev", None).unwrap_err(); fault_err(&err);
                assert!(backend.fault.get().is_none()); assert_invariants(&repo, &backend); }
            Fault::TeardownVolume => {
                let (_root, repo, backend) = sim_setup(&label, 1); armed(&backend);
                let err = golden::deinit(&repo, &backend).unwrap_err(); fault_err(&err); assert!(backend.fault.get().is_none());
                golden::deinit(&repo, &backend).unwrap(); check!(!repo.state_dir.exists(); !repo.clone_root.exists());
            } Fault::GoldenBegin | Fault::GoldenDiscard | Fault::GoldenSeal => {
                let root = TempRoot::new(&label); let repo = init_repo(&root); let backend = SimBackend::new();
                if fault == Fault::GoldenSeal {
                    init_sim(&repo, 1); clone_ok(&repo, &backend, "keep", None);
                    commit_file(&repo.main_root, "src/a.txt", "v2\n", "c2"); armed(&backend);
                    fault_err(&golden::refresh(&repo, &backend, BuildOptions::default()).unwrap_err());
                    assert!(backend.fault.get().is_none()); assert_eq!(gen_of(&repo), 1); assert_invariants(&repo, &backend);
                    golden::refresh(&repo, &backend, BuildOptions::default()).unwrap(); assert_invariants(&repo, &backend);
                } else { armed(&backend);
                    let warm = if fault == Fault::GoldenDiscard { vec![WarmStep::command("exit 7")] } else { vec![WarmStep::command(WARM)] };
                    let err = golden::init(&repo, &backend, opts(Some(1), warm)).unwrap_err();
                    if fault == Fault::GoldenDiscard { assert!(err.contains("warm step failed")); } else { fault_err(&err); }
                    assert!(backend.fault.get().is_none()); check!(!repo.state_dir.exists(); !repo.clone_root.exists());
                    golden::init(&repo, &backend, opts(Some(1), vec![WarmStep::command(WARM)])).unwrap();
                    assert_invariants(&repo, &backend); } } Fault::GoldenDestroy => {
                let (_root, repo, backend) = sim_setup(&label, 1); clone_ok(&repo, &backend, "keep", None);
                commit_file(&repo.main_root, "src/a.txt", "v2\n", "c2"); armed(&backend);
                fault_err(&golden::refresh(&repo, &backend, BuildOptions::default()).unwrap_err());
                assert!(backend.fault.get().is_none()); assert_eq!(gen_of(&repo), 2);
                let next = clone_ok(&repo, &backend, "after", None); assert!(next.is_dir()); assert_invariants(&repo, &backend);
            } Fault::GoldenCleanupAll | Fault::CleanupPoolStrays | Fault::CheckpointCleanupAll => {
                let (_root, repo, backend) = sim_setup(&label, 1); armed(&backend);
                fault_err(&golden::deinit(&repo, &backend).unwrap_err());
                assert!(backend.fault.get().is_none()); assert!(repo.state_dir.exists());
                golden::deinit(&repo, &backend).unwrap(); check!(!repo.state_dir.exists(); !repo.clone_root.exists());
            } Fault::CloneCreateCold | Fault::CloneActivate | Fault::CloneAbort => {
                let (_root, repo, backend) = sim_setup(&label, 1);
                if matches!(fault, Fault::CloneCreateCold | Fault::CloneActivate | Fault::CloneAbort) { backend.fail_pool_claim.set(true); }
                if fault == Fault::CloneAbort { backend.fail_activate.set(true); } armed(&backend);
                let err = clone::new_clone(&repo, &backend, &SimTasks, "cold", None).unwrap_err();
                if fault == Fault::CloneAbort { assert!(err.contains("activate")); } else { fault_err(&err); }
                assert!(backend.fault.get().is_none()); if fault == Fault::CloneAbort {
                    assert!(repo.clone_dir("cold").exists()); assert!(!repo.admin_dir(&repo.admin_name("cold")).exists());
                    let report = gc::run(&repo, &backend).unwrap(); assert_eq!(report.stale_clones, 1);
                    check!(!repo.clone_dir("cold").exists(); !repo.clone_mount("cold").exists()); assert_no_branch(&repo, "cold");
                    pool::refill_try(&repo, &backend).unwrap(); } else {
                    check!(!repo.clone_dir("cold").exists(); !repo.clone_mount("cold").exists());
                    check!(!repo.admin_dir(&repo.admin_name("cold")).exists()); assert_no_branch(&repo, "cold");
                }
                let wt = clone_ok(&repo, &backend, "cold", None); assert!(wt.is_dir()); assert_invariants(&repo, &backend);
            } Fault::CloneMount => {
                let (_root, repo, backend) = sim_setup(&label, 1); clone_ok(&repo, &backend, "m", None); armed(&backend);
                fault_err(&clone::mount(&repo, &backend, None).unwrap_err());
                assert!(backend.fault.get().is_none()); assert_invariants(&repo, &backend);
                clone::mount(&repo, &backend, None).unwrap(); assert_invariants(&repo, &backend); }
            Fault::CloneRelocate => {
                let (_root, repo, backend) = sim_setup(&label, 1); clone_ok(&repo, &backend, "rel", None); armed(&backend);
                fault_err(&rm(&repo, &backend, "rel", false, false).unwrap_err());
                assert!(backend.fault.get().is_none()); assert!(repo.clone_dir("rel").join("meta").is_file());
                check!(repo.clone_mount("rel").is_dir(); admin_path(&repo, "rel").is_dir());
                assert!(trash::list(&repo).unwrap().is_empty()); assert_invariants(&repo, &backend);
                rm_ok(&repo, &backend, "rel"); assert_invariants(&repo, &backend); }
            Fault::TrashSettle => {
                let (_root, repo, backend) = sim_setup(&label, 1); clone_ok(&repo, &backend, "settle", None);
                trash::remove(&repo, &backend, &NoopTasks, "settle", false, false).unwrap();
                let entry = repo.trash_dir().join(&trash::list(&repo).unwrap()[0].id); armed(&backend);
                fault_err(&trash::settle_entry(&repo, &backend, &entry).unwrap_err());
                assert!(backend.fault.get().is_none()); assert!(entry.is_dir()); assert_invariants(&repo, &backend);
                trash::settle_entry(&repo, &backend, &entry).unwrap(); restore_ok(&repo, &backend, "settle");
                assert_invariants(&repo, &backend); } Fault::TrashRestore => {
                let (_root, repo, backend) = sim_setup(&label, 1); clone_ok(&repo, &backend, "tr", None);
                trash::remove(&repo, &backend, &NoopTasks, "tr", false, false).unwrap(); armed(&backend);
                fault_err(&trash::restore(&repo, &backend, "tr").unwrap_err());
                assert!(backend.fault.get().is_none()); assert_eq!(trash::list(&repo).unwrap().len(), 1);
                assert_invariants(&repo, &backend); restore_ok(&repo, &backend, "tr"); assert_invariants(&repo, &backend);
            } Fault::TrashDelete => {
                let (_root, repo, backend) = sim_setup(&label, 1); clone_ok(&repo, &backend, "td", None);
                trash::remove(&repo, &backend, &NoopTasks, "td", false, false).unwrap(); armed(&backend);
                fault_err(&trash::empty(&repo, &backend).unwrap_err());
                assert!(backend.fault.get().is_none()); assert_eq!(trash::list(&repo).unwrap().len(), 1);
                empty_trash(&repo, &backend); assert!(trash::list(&repo).unwrap().is_empty()); assert_invariants(&repo, &backend);
            } Fault::CloneFork => {
                let (_root, repo, backend) = sim_setup(&label, 1); let source = clone_ok(&repo, &backend, "src", None);
                assert!(source.is_dir()); armed(&backend);
                fault_err(&clone::fork_clone(&repo, &backend, "src", "forked", Some("fc")).unwrap_err());
                assert!(backend.fault.get().is_none());
                check!(!repo.clone_dir("fc").exists(); !repo.clone_mount("fc").exists());
                check!(!admin_path(&repo, "fc").exists()); assert_no_branch(&repo, "forked");
                let wt = clone::fork_clone(&repo, &backend, "src", "forked", Some("fc")).unwrap();
                assert!(wt.is_dir()); assert_invariants(&repo, &backend); } Fault::PoolCreate => {
                let (_root, repo, backend) = sim_setup(&label, 1);
                let config = Config::load(&repo.config_path()).unwrap(); let golden = golden_meta(&repo, 1);
                pool::remove_all(&repo, &backend).unwrap(); armed(&backend);
                fault_err(&pool::fill_blocking(&repo, &backend, &config, &golden).unwrap_err());
                assert!(backend.fault.get().is_none());
                check!(!repo.pool_slot_dir(1).exists(); !repo.clone_root.join(".supertree-pool-1").exists());
                pool::fill_blocking(&repo, &backend, &config, &golden).unwrap(); assert_invariants(&repo, &backend);
            } Fault::PoolClaim => {
                let (_root, repo, backend) = sim_setup(&label, 1); armed(&backend);
                fault_err(&clone::new_clone(&repo, &backend, &SimTasks, "claim", None).unwrap_err());
                assert!(backend.fault.get().is_none());
                check!(!repo.clone_dir("claim").exists(); !repo.clone_mount("claim").exists());
                check!(!admin_path(&repo, "claim").exists()); assert_no_branch(&repo, "claim");
                let wt = clone_ok(&repo, &backend, "claim", None); assert!(wt.is_dir()); assert_invariants(&repo, &backend);
            } Fault::PoolCleanup => { let (_root, repo, backend) = sim_setup(&label, 1);
                let config = Config::load(&repo.config_path()).unwrap(); let golden = golden_meta(&repo, 1);
                pool::remove_all(&repo, &backend).unwrap(); armed(&backend);
                fault_err(&pool::fill_blocking(&repo, &backend, &config, &golden).unwrap_err());
                assert!(backend.fault.get().is_none());
                pool::fill_blocking(&repo, &backend, &config, &golden).unwrap(); assert_invariants(&repo, &backend);
            } Fault::CheckpointCreate => {
                let (_root, repo, backend) = sim_setup(&label, 1); clone_ok(&repo, &backend, "cp", None); armed(&backend);
                fault_err(&checkpoints::create(&repo, &backend, "cp", Some("one")).unwrap_err());
                assert!(backend.fault.get().is_none()); assert!(checkpoints::list(&repo, "cp").unwrap().is_empty());
                assert_eq!(checkpoints::create(&repo, &backend, "cp", Some("one")).unwrap().label, "one");
                assert_eq!(checkpoints::list(&repo, "cp").unwrap().len(), 1); assert_invariants(&repo, &backend);
            } Fault::CheckpointDelete | Fault::CheckpointCleanupClone => {
                let (_root, repo, backend) = sim_setup(&label, 1); clone_ok(&repo, &backend, "cp", None);
                let cp = checkpoints::create(&repo, &backend, "cp", Some("one")).unwrap(); armed(&backend);
                if fault == Fault::CheckpointDelete {
                    fault_err(&checkpoints::drop_checkpoint(&repo, &backend, "cp", &cp.id).unwrap_err());
                    assert!(backend.fault.get().is_none());
                    checkpoints::drop_checkpoint(&repo, &backend, "cp", &cp.id).unwrap();
                    assert!(checkpoints::list(&repo, "cp").unwrap().is_empty()); } else {
                    fault_err(&checkpoints::delete_all(&repo, &backend, "cp").unwrap_err());
                    assert!(backend.fault.get().is_none()); assert!(checkpoints::list(&repo, "cp").unwrap().is_empty());
                    checkpoints::delete_all(&repo, &backend, "cp").unwrap(); }
                assert!(checkpoints::list(&repo, "cp").unwrap().is_empty()); assert_invariants(&repo, &backend);
            } Fault::CheckpointRestore => {
                let (_root, repo, backend) = sim_setup(&label, 1); let wt = clone_ok(&repo, &backend, "rw", None);
                write_str(wt.join("src/a.txt"), "before\n");
                let cp = checkpoints::create(&repo, &backend, "rw", None).unwrap();
                write_str(wt.join("src/a.txt"), "after\n"); armed(&backend);
                fault_err(&checkpoints::rewind(&repo, &backend, "rw", &cp.id, false).unwrap_err());
                assert!(backend.fault.get().is_none()); assert_file(wt.join("src/a.txt"), "after\n");
                assert_admin_matches(&repo, "rw"); checkpoints::rewind(&repo, &backend, "rw", &cp.id, false).unwrap();
                assert_file(wt.join("src/a.txt"), "before\n"); assert_invariants(&repo, &backend); }
        } }
}

#[test]
#[rustfmt::skip]
fn dst_swarm_faults_recover_and_are_deterministic_property() {
    fn after_ok(f: Fault) -> bool { matches!(f, Fault::EnsureVolume | Fault::TeardownVolume | Fault::GoldenBegin | Fault::GoldenSeal | Fault::GoldenDiscard | Fault::GoldenDestroy | Fault::GoldenCleanupAll | Fault::CloneCreateCold | Fault::CloneActivate | Fault::CloneAbort | Fault::TrashSettle | Fault::TrashDelete | Fault::CloneFork | Fault::PoolCreate | Fault::PoolCleanup | Fault::CleanupPoolStrays | Fault::CheckpointCreate | Fault::CheckpointDelete | Fault::CheckpointCleanupClone | Fault::CheckpointCleanupAll) }
    fn trace_state(repo: &Repo, backend: &SimBackend) -> String {
        let clones: Vec<String> = clone::list(repo, backend).unwrap().into_iter().map(|i| format!("{}:{}:{}", i.meta.name, i.meta.branch, i.mounted)).collect();
        let trash: Vec<String> = { let mut v: Vec<String> = trash::list(repo).unwrap().into_iter().map(|i| i.entry.name).collect(); v.sort(); v };
        let branches = git::run(&repo.main_root, &["for-each-ref", "--format=%(refname:short)", "refs/heads"]).unwrap();
        let branches: Vec<String> = { let mut v: Vec<String> = branches.lines().map(str::to_string).collect(); v.sort(); v };
        format!("g={};s={:?};c={:?};t={:?};b={:?}", gen_of(repo), clones, trash, branches, repo.clone_root.join(".sim-golden").exists())
    } let run = |seed: u64| -> Vec<String> {
        let _root = TempRoot::new(&format!("dst-swarm-{seed:x}")); let repo = init_repo(&_root); let backend = SimBackend::new();
        init_sim(&repo, 2); assert_invariants(&repo, &backend);
        let mut rng = Rng(seed); let mut trace = vec![format!("seed={seed}"), trace_state(&repo, &backend)]; let mut counter = 0u32;
        for step in 0..20u32 { let op = rng.below(10); let inject = rng.below(100) < 65;
            let faults: &[Fault] = match op { 0 => &[Fault::EnsureVolume, Fault::PoolClaim, Fault::CloneCreateCold, Fault::CloneActivate, Fault::CloneAbort], 1 => &[Fault::EnsureVolume, Fault::CloneRelocate], 2 => &[Fault::EnsureVolume, Fault::TrashRestore], 3 => &[Fault::EnsureVolume, Fault::CheckpointCreate], 4 => &[Fault::EnsureVolume, Fault::CheckpointRestore], 5 => &[Fault::EnsureVolume, Fault::CheckpointDelete], 6 => &[Fault::EnsureVolume, Fault::GoldenBegin, Fault::GoldenSeal, Fault::GoldenDestroy], 7 => &[Fault::EnsureVolume, Fault::TrashDelete], 8 => &[Fault::EnsureVolume, Fault::TrashSettle, Fault::PoolCleanup], _ => &[Fault::PoolCreate, Fault::PoolCleanup] };
            let (injected, after) = if inject { let f = *rng.pick(faults); let a = after_ok(f) && rng.below(2) == 0; backend.arm(f, a); (format!("{f:?}:{a}"), a) } else { ("none".to_string(), false) }; let _ = after;
            let mut skipped = false; let clones = clone::list(&repo, &backend).unwrap(); let result: Res<()> = match op {
                0 => { counter += 1; clone::new_clone(&repo, &backend, &SimTasks, &format!("b{seed:x}-{counter}"), Some(&format!("c{seed:x}-{counter}"))).map(|_| ()) }
                1 => if let Some(i) = clones.get(rng.below(clones.len().max(1) as u64) as usize) { let del = rng.below(2) == 0; trash::remove(&repo, &backend, &NoopTasks, &i.meta.name, true, del) } else { skipped = true; Ok(()) },
                2 => if let Some(item) = trash::list(&repo).unwrap().first() { trash::restore(&repo, &backend, &item.id).map(|_| ()) } else { skipped = true; Ok(()) },
                3 => if let Some(i) = clones.get(rng.below(clones.len().max(1) as u64) as usize) { checkpoints::create(&repo, &backend, &i.meta.name, None).map(|_| ()) } else { skipped = true; Ok(()) },
                4 => if let Some(i) = clones.get(rng.below(clones.len().max(1) as u64) as usize) { let cps = checkpoints::list(&repo, &i.meta.name).unwrap(); if let Some(cp) = cps.first() { checkpoints::rewind(&repo, &backend, &i.meta.name, &cp.id, false) } else { skipped = true; Ok(()) } } else { skipped = true; Ok(()) },
                5 => if let Some(i) = clones.get(rng.below(clones.len().max(1) as u64) as usize) { let cps = checkpoints::list(&repo, &i.meta.name).unwrap(); if let Some(cp) = cps.first() { checkpoints::drop_checkpoint(&repo, &backend, &i.meta.name, &cp.id) } else { skipped = true; Ok(()) } } else { skipped = true; Ok(()) },
                6 => { commit_file(&repo.main_root, "src/a.txt", &format!("v{step}-{seed}\n"), "dst"); golden::refresh(&repo, &backend, BuildOptions::default()).map(|_| ()) }
                7 => trash::empty(&repo, &backend).map(|_| ()),
                8 => gc::run(&repo, &backend).map(|_| ()), _ => pool::refill_try(&repo, &backend),
            };
            let consumed = backend.fault.get().is_none(); backend.fault.set(None); backend.fault_after.set(false);
            trace.push(format!("{step}:op={op}:f={injected}:skip={skipped}:ok={}:used={consumed}", result.is_ok()));
            if let Err(e) = pool::refill_try(&repo, &backend) { panic!("seed={seed} step={step} refill recovery failed: {e}") }
            if let Err(e) = gc::run(&repo, &backend) { panic!("seed={seed} step={step} gc recovery failed: {e}") }
            assert_invariants(&repo, &backend); trace.push(trace_state(&repo, &backend)); }
        for i in clone::list(&repo, &backend).unwrap() { trash::remove(&repo, &backend, &NoopTasks, &i.meta.name, true, true).unwrap(); }
        trash::empty(&repo, &backend).unwrap(); golden::deinit(&repo, &backend).unwrap();
        check!(!repo.state_dir.exists(); !repo.clone_root.exists()); trace.push("deinitialized".to_string()); trace
    };
    for seed in [0x0000_0000_0000_0001u64, 0x1234_5678_9abc_def0u64, 0xdead_beef_cafe_babeu64, 0xffff_ffff_ffff_ffffu64] {
        let first = run(seed); let second = run(seed); assert_eq!(first, second, "non-deterministic DST trace for seed={seed:#x}");
        assert!(first.len() > 40, "missing trace steps for seed={seed:#x}"); }
}
