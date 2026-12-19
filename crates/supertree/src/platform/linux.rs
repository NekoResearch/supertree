use std::cell::Cell;
use std::ffi::OsString;
use std::fs::{self, FileTimes, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use supertree_core::backend::{Backend, GoldenStart};
use supertree_core::model::{Config, GoldenMeta};
use supertree_core::repo::Repo;
use supertree_core::util::{Res, command_timeout, fail, now_id, run_command};

const IMAGE_FILE: &str = "pool.btrfs";
const GOLDEN_DIR: &str = ".supertree-golden";
const POOL_PREFIX: &str = ".supertree-pool-";
const SEED_DIR: &str = ".mkfs-root";
const FICLONE: u64 = 0x4004_9409;

unsafe extern "C" {
    fn ioctl(fd: i32, request: u64, ...) -> i32;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Btrfs,
    Dir,
}

struct BtrfsBackend;

struct DirBackend;

pub struct LinuxBackend {
    cached: Cell<Option<Mode>>,
    btrfs: BtrfsBackend,
    dir: DirBackend,
}

impl LinuxBackend {
    pub fn new() -> Self {
        Self {
            cached: Cell::new(None),
            btrfs: BtrfsBackend,
            dir: DirBackend,
        }
    }

    fn mode(&self, repo: &Repo) -> Mode {
        if let Some(mode) = self.cached.get() {
            return mode;
        }
        let mode = match fs::read_to_string(backend_file(repo)) {
            Ok(text) if text.trim() == "dir" => Mode::Dir,
            _ => Mode::Btrfs,
        };
        self.cached.set(Some(mode));
        mode
    }

    fn set_mode(&self, repo: &Repo, mode: Mode) -> Res<()> {
        repo.ensure_state()?;
        let name = match mode {
            Mode::Btrfs => "btrfs",
            Mode::Dir => "dir",
        };
        fs::write(backend_file(repo), format!("{name}\n"))
            .map_err(|e| format!("write backend mode: {e}"))?;
        self.cached.set(Some(mode));
        Ok(())
    }
}

fn backend_file(repo: &Repo) -> PathBuf {
    repo.state_dir.join("backend")
}

fn backend_override() -> Res<Option<Mode>> {
    let Ok(value) = std::env::var("SUPERTREE_BACKEND") else {
        return Ok(None);
    };
    match value.as_str() {
        "btrfs" => Ok(Some(Mode::Btrfs)),
        "dir" => Ok(Some(Mode::Dir)),
        other => fail(format!(
            "unknown SUPERTREE_BACKEND `{other}`; use `btrfs` or `dir`"
        )),
    }
}

fn remove_dir_if_exists(path: &Path) -> Res<()> {
    assert!(path.is_absolute());
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => fail(format!("remove {}: {e}", path.display())),
    }
}

fn try_reflink(source: &fs::File, target: &fs::File) -> std::io::Result<()> {
    let rc = unsafe { ioctl(target.as_raw_fd(), FICLONE, source.as_raw_fd()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn copy_file_cow_with(
    source: &Path,
    target: &Path,
    reflink: impl Fn(&fs::File, &fs::File) -> std::io::Result<()>,
) -> Res<()> {
    assert!(source.is_absolute());
    assert!(target.is_absolute());
    if target.symlink_metadata().is_ok() {
        return fail(format!("copy target exists: {}", target.display()));
    }
    let source_meta =
        fs::metadata(source).map_err(|e| format!("stat {}: {e}", source.display()))?;
    if !source_meta.is_file() {
        return fail(format!("copy source is not a file: {}", source.display()));
    }
    let source_file =
        fs::File::open(source).map_err(|e| format!("open {}: {e}", source.display()))?;
    let target_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
        .map_err(|e| format!("create {}: {e}", target.display()))?;
    match reflink(&source_file, &target_file) {
        Ok(()) => {
            if let Err(error) = target_file.set_permissions(source_meta.permissions()) {
                drop(target_file);
                let _ = fs::remove_file(target);
                return fail(format!("set permissions {}: {error}", target.display()));
            }
            if let (Ok(accessed), Ok(modified)) = (source_meta.accessed(), source_meta.modified()) {
                let times = FileTimes::new()
                    .set_accessed(accessed)
                    .set_modified(modified);
                let _ = target_file.set_times(times);
            }
            Ok(())
        }
        Err(_) => {
            drop(target_file);
            let _ = fs::remove_file(target);
            fs::copy(source, target)
                .map_err(|e| format!("copy {} -> {}: {e}", source.display(), target.display()))?;
            Ok(())
        }
    }
}

fn copy_file_cow(source: &Path, target: &Path) -> Res<()> {
    copy_file_cow_with(source, target, try_reflink)
}

fn copy_tree(source: &Path, target: &Path) -> Res<()> {
    assert!(source.is_absolute());
    assert!(target.is_absolute());
    if !source.is_dir() {
        return fail(format!("copy source missing: {}", source.display()));
    }
    if target.symlink_metadata().is_ok() {
        return fail(format!("copy target exists: {}", target.display()));
    }
    fs::create_dir_all(target).map_err(|e| format!("create {}: {e}", target.display()))?;
    let mut stack = vec![(source.to_path_buf(), target.to_path_buf())];
    let mut visited = 0u32;
    while let Some((from, to)) = stack.pop() {
        visited += 1;
        if visited > 1_000_000 {
            return fail("directory copy exceeded entry bound");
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
                copy_file_cow(&entry.path(), &destination)?;
            } else if kind.is_symlink() {
                let link = fs::read_link(entry.path())
                    .map_err(|e| format!("readlink {}: {e}", entry.path().display()))?;
                symlink(link, &destination)
                    .map_err(|e| format!("symlink {}: {e}", destination.display()))?;
            } else {
                return fail(format!(
                    "unsupported file type in directory clone: {}",
                    entry.path().display()
                ));
            }
        }
    }
    Ok(())
}

fn find_tool(name: &str) -> Res<PathBuf> {
    assert!(!name.is_empty());
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    for extra in [
        "/usr/sbin",
        "/sbin",
        "/usr/bin",
        "/bin",
        "/usr/local/sbin",
        "/usr/local/bin",
    ] {
        dirs.push(PathBuf::from(extra));
    }
    for dir in dirs {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    fail(format!(
        "missing `{name}`; install btrfs-progs (for example `sudo apt install btrfs-progs`)"
    ))
}

fn run(command: Command, what: &str) -> Res<String> {
    let output = run_command(command, what, command_timeout())?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let detail = if stderr.is_empty() { stdout } else { stderr };
    fail(format!(
        "{what}: {detail} (exit {})",
        output.status.code().unwrap_or(-1)
    ))
}

fn image_path(repo: &Repo) -> PathBuf {
    repo.state_dir.join(IMAGE_FILE)
}

fn golden_parent(repo: &Repo) -> PathBuf {
    repo.clone_root.join(GOLDEN_DIR)
}

fn golden_subvolume(repo: &Repo, generation: u32) -> PathBuf {
    assert!(generation >= 1);
    golden_parent(repo).join(format!("gen-{generation}"))
}

fn checkpoint_parent(repo: &Repo, name: &str) -> PathBuf {
    assert!(!name.is_empty());
    repo.clone_root.join(".supertree-checkpoints").join(name)
}

fn checkpoint_subvolume(repo: &Repo, name: &str, id: &str) -> PathBuf {
    assert!(!id.is_empty());
    checkpoint_parent(repo, name).join(id)
}

fn cleanup_rewind_strays(repo: &Repo) -> Res<()> {
    let entries = match fs::read_dir(&repo.clone_root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return fail(format!("read {}: {e}", repo.clone_root.display())),
    };
    let mut paths = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(".supertree-rewind-") {
            paths.push(entry.path());
        }
    }
    for path in paths {
        subvolume_delete(&path)?;
    }
    Ok(())
}

fn pool_mount_path(repo: &Repo, slot: u32) -> PathBuf {
    assert!(slot >= 1);
    repo.clone_root.join(format!("{POOL_PREFIX}{slot}"))
}

fn is_mountpoint(path: &Path) -> bool {
    assert!(path.is_absolute());
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    let Some(parent) = path.parent() else {
        return false;
    };
    let Ok(parent_meta) = fs::metadata(parent) else {
        return false;
    };
    meta.is_dir() && meta.dev() != parent_meta.dev()
}

pub fn parse_size(text: &str) -> Res<u64> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return fail("image size must not be empty");
    }
    let split = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    let (digits, suffix) = trimmed.split_at(split);
    if digits.is_empty() {
        return fail(format!("bad image size `{text}`"));
    }
    let number: u64 = digits
        .parse()
        .map_err(|_| format!("bad image size `{text}`"))?;
    let unit = suffix.to_ascii_uppercase();
    let unit = unit.trim_end_matches('B');
    let unit = unit.trim_end_matches('I');
    let shift: u32 = match unit {
        "" => 0,
        "K" => 10,
        "M" => 20,
        "G" => 30,
        "T" => 40,
        _ => return fail(format!("bad image size `{text}`: use K, M, G or T")),
    };
    let bytes = number
        .checked_mul(1u64 << shift)
        .ok_or_else(|| format!("image size `{text}` is too large"))?;
    if bytes == 0 {
        return fail("image size must be greater than zero");
    }
    if bytes > (1u64 << 60) {
        return fail(format!("image size `{text}` is too large"));
    }
    assert!(bytes > 0);
    Ok(bytes)
}

fn ensure_empty_mount_dir(path: &Path) -> Res<()> {
    assert!(path.is_absolute());
    if path.exists() {
        if !path.is_dir() {
            return fail(format!(
                "mount point is not a directory: {}",
                path.display()
            ));
        }
        let mut entries =
            fs::read_dir(path).map_err(|e| format!("read mount point {}: {e}", path.display()))?;
        if entries.next().is_some() {
            return fail(format!("mount point is not empty: {}", path.display()));
        }
        return Ok(());
    }
    fs::create_dir_all(path).map_err(|e| format!("create mount point {}: {e}", path.display()))
}

fn mount_args(image: &Path, mount: &Path) -> Vec<OsString> {
    vec![
        OsString::from("-t"),
        OsString::from("btrfs"),
        OsString::from("-o"),
        OsString::from("loop,user_subvol_rm_allowed"),
        image.as_os_str().to_owned(),
        mount.as_os_str().to_owned(),
    ]
}

fn mount_image(image: &Path, mount: &Path) -> Res<()> {
    assert!(image.is_absolute());
    assert!(mount.is_absolute());
    if is_mountpoint(mount) {
        return Ok(());
    }
    if !image.is_file() {
        return fail(format!("btrfs image is missing: {}", image.display()));
    }
    ensure_empty_mount_dir(mount)?;
    let mut direct = Command::new("mount");
    direct.args(mount_args(image, mount));
    let direct_error = match run(direct, "mount btrfs image") {
        Ok(_) => return Ok(()),
        Err(error) => error,
    };
    if is_mountpoint(mount) {
        return Ok(());
    }
    let mut fstab = Command::new("mount");
    fstab.arg(mount);
    if run(fstab, "mount btrfs image via fstab").is_ok() || is_mountpoint(mount) {
        return Ok(());
    }
    let mut sudo = Command::new("sudo");
    sudo.arg("-n").arg("mount").args(mount_args(image, mount));
    if run(sudo, "sudo -n mount btrfs image").is_ok() || is_mountpoint(mount) {
        return Ok(());
    }
    fail(format!(
        "{direct_error}; run `sudo mount -t btrfs -o loop,user_subvol_rm_allowed {} {}` or add an /etc/fstab entry, then retry",
        image.display(),
        mount.display()
    ))
}

fn unmount_image(mount: &Path) -> Res<()> {
    assert!(mount.is_absolute());
    if !is_mountpoint(mount) {
        return Ok(());
    }
    let direct_error = match run(
        {
            let mut command = Command::new("umount");
            command.arg(mount);
            command
        },
        "unmount btrfs image",
    ) {
        Ok(_) => return Ok(()),
        Err(error) => error,
    };
    if !is_mountpoint(mount) {
        return Ok(());
    }
    let mut sudo = Command::new("sudo");
    sudo.arg("-n").arg("umount").arg(mount);
    if run(sudo, "sudo -n unmount btrfs image").is_ok() || !is_mountpoint(mount) {
        return Ok(());
    }
    fail(format!(
        "{direct_error}; run `sudo umount {}`, then retry",
        mount.display()
    ))
}

fn btrfs_tool() -> Res<PathBuf> {
    find_tool("btrfs")
}

fn subvolume_create(path: &Path) -> Res<()> {
    assert!(path.is_absolute());
    let mut command = Command::new(btrfs_tool()?);
    command.args(["subvolume", "create"]).arg(path);
    run(command, "btrfs subvolume create").map(|_| ())
}

fn subvolume_snapshot(source: &Path, target: &Path) -> Res<()> {
    assert!(source.is_absolute());
    assert!(target.is_absolute());
    if target.symlink_metadata().is_ok() {
        return fail(format!("snapshot target exists: {}", target.display()));
    }
    let mut command = Command::new(btrfs_tool()?);
    command
        .args(["subvolume", "snapshot"])
        .arg(source)
        .arg(target);
    run(command, "btrfs subvolume snapshot").map(|_| ())
}

fn subvolume_delete(path: &Path) -> Res<()> {
    assert!(path.is_absolute());
    if path.symlink_metadata().is_err() {
        return Ok(());
    }
    let mut command = Command::new(btrfs_tool()?);
    command.args(["subvolume", "delete"]).arg(path);
    match run(command, "btrfs subvolume delete") {
        Ok(_) => Ok(()),
        Err(delete_error) => {
            let mut writable = Command::new(btrfs_tool()?);
            writable
                .args(["property", "set", "-ts"])
                .arg(path)
                .args(["ro", "false"]);
            let _ = run(writable, "btrfs property set ro false");
            match fs::remove_dir_all(path) {
                Ok(()) => Ok(()),
                Err(remove_error) => fail(format!(
                    "delete {}: {remove_error}; direct btrfs delete failed: {delete_error}",
                    path.display()
                )),
            }
        }
    }
}

fn create_btrfs_image(repo: &Repo, image: &Path, size: u64) -> Res<()> {
    assert!(size > 0);
    let mkfs = find_tool("mkfs.btrfs")?;
    let seed = repo.state_dir.join(SEED_DIR);
    let _ = fs::remove_dir_all(&seed);
    let result = (|| -> Res<()> {
        fs::create_dir_all(&seed)
            .map_err(|e| format!("create seed dir {}: {e}", seed.display()))?;
        let file = fs::File::create(image)
            .map_err(|e| format!("create image {}: {e}", image.display()))?;
        file.set_len(size)
            .map_err(|e| format!("size image {}: {e}", image.display()))?;
        drop(file);
        let mut command = Command::new(&mkfs);
        command
            .args(["-q", "-f", "-L", "supertree", "--rootdir"])
            .arg(&seed)
            .arg(image);
        run(command, "mkfs.btrfs create image").map(|_| ())
    })();
    let _ = fs::remove_dir_all(&seed);
    if result.is_err() {
        let _ = fs::remove_file(image);
    }
    result
}

fn tree_bytes(root: &Path) -> u64 {
    assert!(root.is_absolute());
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0u32;
    while let Some(path) = stack.pop() {
        visited += 1;
        if visited > 1_000_000 {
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

impl Backend for BtrfsBackend {
    fn name(&self) -> &'static str {
        "linux-btrfs"
    }

    fn prepare_volume(&self, repo: &Repo, config: &Config) -> Res<()> {
        repo.ensure_state()?;
        if is_mountpoint(&repo.clone_root) {
            return Ok(());
        }
        ensure_empty_mount_dir(&repo.clone_root)?;
        let image = image_path(repo);
        if !image.is_file() {
            let size = parse_size(&config.image_size)?;
            create_btrfs_image(repo, &image, size)?;
        }
        mount_image(&image, &repo.clone_root)
    }

    fn ensure_volume(&self, repo: &Repo) -> Res<()> {
        if is_mountpoint(&repo.clone_root) {
            return Ok(());
        }
        let image = image_path(repo);
        if !image.is_file() {
            return fail(format!(
                "btrfs storage is missing at {}; run `supertree init`",
                image.display()
            ));
        }
        mount_image(&image, &repo.clone_root)
    }

    fn volume_available(&self, repo: &Repo) -> bool {
        is_mountpoint(&repo.clone_root)
    }

    fn teardown_volume(&self, repo: &Repo) -> Res<()> {
        unmount_image(&repo.clone_root)?;
        if is_mountpoint(&repo.clone_root) {
            return fail(format!("still mounted at {}", repo.clone_root.display()));
        }
        Ok(())
    }

    fn golden_begin(
        &self,
        repo: &Repo,
        _config: &Config,
        generation: u32,
        fresh: bool,
    ) -> Res<GoldenStart> {
        assert!(generation >= 1);
        self.ensure_volume(repo)?;
        let parent = golden_parent(repo);
        fs::create_dir_all(&parent)
            .map_err(|e| format!("create golden dir {}: {e}", parent.display()))?;
        let path = golden_subvolume(repo, generation);
        if path.exists() {
            subvolume_delete(&path)?;
        }
        let previous = generation > 1 && !fresh && golden_subvolume(repo, generation - 1).is_dir();
        let derived = previous && generation > 1;
        if derived {
            subvolume_snapshot(&golden_subvolume(repo, generation - 1), &path)?;
        } else {
            subvolume_create(&path)?;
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
        if self.volume_available(repo) {
            let path = golden_subvolume(repo, generation);
            subvolume_delete(&path)?;
        }
        Ok(())
    }

    fn golden_destroy(&self, repo: &Repo, generation: u32) -> Res<()> {
        if self.volume_available(repo) {
            let path = golden_subvolume(repo, generation);
            subvolume_delete(&path)?;
        }
        Ok(())
    }

    fn golden_cleanup_all(&self, repo: &Repo) -> Res<()> {
        if !self.volume_available(repo) {
            return Ok(());
        }
        let parent = golden_parent(repo);
        let entries = match fs::read_dir(&parent) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return fail(format!("read {}: {e}", parent.display())),
        };
        let mut paths = Vec::new();
        for entry in entries.flatten() {
            paths.push(entry.path());
        }
        for path in paths {
            subvolume_delete(&path)?;
        }
        match fs::remove_dir(&parent) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return fail(format!("remove {}: {e}", parent.display())),
        }
        Ok(())
    }

    fn clone_create_cold(
        &self,
        repo: &Repo,
        golden_generation: u32,
        _name: &str,
        target_mount: &Path,
    ) -> Res<()> {
        self.ensure_volume(repo)?;
        let golden = golden_subvolume(repo, golden_generation);
        if !golden.is_dir() {
            return fail(format!("golden storage is missing: {}", golden.display()));
        }
        subvolume_snapshot(&golden, target_mount)
    }

    fn clone_activate(&self, _repo: &Repo, name: &str, target_mount: &Path) -> Res<()> {
        if !target_mount.is_dir() {
            return fail(format!("clone `{name}` storage is missing"));
        }
        Ok(())
    }

    fn clone_mount(&self, repo: &Repo, name: &str, target_mount: &Path) -> Res<()> {
        self.ensure_volume(repo)?;
        if !target_mount.is_dir() {
            return fail(format!("clone `{name}` storage is missing"));
        }
        Ok(())
    }

    fn clone_attached(&self, repo: &Repo, _name: &str, target_mount: &Path) -> bool {
        self.volume_available(repo) && target_mount.is_dir()
    }

    fn clone_abort(&self, repo: &Repo, _name: &str, target_mount: &Path, _force: bool) -> Res<()> {
        if self.volume_available(repo) && target_mount.exists() {
            subvolume_delete(target_mount)?;
        }
        Ok(())
    }

    fn clone_relocate(&self, repo: &Repo, from_mount: &Path, to_mount: &Path) -> Res<()> {
        self.ensure_volume(repo)?;
        fs::rename(from_mount, to_mount).map_err(|e| {
            format!(
                "move {} to {}: {e}",
                from_mount.display(),
                to_mount.display()
            )
        })
    }

    fn trash_settle(&self, _repo: &Repo, _hidden_mount: &Path, _force: bool) -> Res<()> {
        Ok(())
    }

    fn trash_restore(
        &self,
        repo: &Repo,
        _name: &str,
        mount: &Path,
        hidden_mount: &Path,
        _force: bool,
    ) -> Res<()> {
        self.ensure_volume(repo)?;
        if !hidden_mount.exists() {
            return fail(format!(
                "trashed clone storage is missing: {}",
                hidden_mount.display()
            ));
        }
        if mount.exists() {
            return fail(format!("{} already exists", mount.display()));
        }
        fs::rename(hidden_mount, mount).map_err(|e| format!("restore clone storage: {e}"))
    }

    fn trash_delete(&self, repo: &Repo, hidden_mount: &Path, _force: bool) -> Res<()> {
        if !self.volume_available(repo) {
            return fail(
                "btrfs storage is not mounted; mount it, then run `supertree trash empty`",
            );
        }
        if hidden_mount.exists() {
            subvolume_delete(hidden_mount)?;
        }
        Ok(())
    }

    fn clone_fork(
        &self,
        repo: &Repo,
        source_name: &str,
        source_mount: &Path,
        _target_name: &str,
        target_mount: &Path,
    ) -> Res<()> {
        self.ensure_volume(repo)?;
        if !source_mount.is_dir() {
            return fail(format!("source clone `{source_name}` is not mounted"));
        }
        subvolume_snapshot(source_mount, target_mount)
    }

    fn pool_create(
        &self,
        repo: &Repo,
        golden: &GoldenMeta,
        _slot: u32,
        slot_mount: &Path,
    ) -> Res<()> {
        if !self.volume_available(repo) {
            return fail("btrfs storage is not mounted");
        }
        let golden_path = golden_subvolume(repo, golden.generation);
        if !golden_path.is_dir() {
            return fail(format!(
                "golden storage is missing: {}",
                golden_path.display()
            ));
        }
        subvolume_snapshot(&golden_path, slot_mount)
    }

    fn pool_slot_live(&self, repo: &Repo, _slot: u32, slot_mount: &Path) -> bool {
        self.volume_available(repo) && slot_mount.is_dir()
    }

    fn pool_claim(&self, repo: &Repo, slot: u32, _name: &str, target_mount: &Path) -> Res<bool> {
        if !self.volume_available(repo) {
            return Ok(false);
        }
        let source = pool_mount_path(repo, slot);
        if !source.is_dir() {
            return Ok(false);
        }
        match fs::rename(&source, target_mount) {
            Ok(()) => Ok(true),
            Err(_) => Ok(false),
        }
    }

    fn pool_cleanup(&self, repo: &Repo, _slot: u32, slot_mount: &Path) -> Res<()> {
        if self.volume_available(repo) && slot_mount.exists() {
            subvolume_delete(slot_mount)?;
        }
        Ok(())
    }

    fn clone_bytes(&self, _repo: &Repo, _name: &str, mount: &Path) -> u64 {
        tree_bytes(mount)
    }

    fn checkpoint_create(
        &self,
        repo: &Repo,
        name: &str,
        clone_mount: &Path,
        _checkpoint_dir: &Path,
        id: &str,
    ) -> Res<()> {
        self.ensure_volume(repo)?;
        if !clone_mount.is_dir() {
            return fail(format!("clone `{name}` storage is missing"));
        }
        let parent = checkpoint_parent(repo, name);
        fs::create_dir_all(&parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        let dest = checkpoint_subvolume(repo, name, id);
        if dest.exists() {
            subvolume_delete(&dest)?;
        }
        subvolume_snapshot(clone_mount, &dest)
    }

    fn checkpoint_restore(
        &self,
        repo: &Repo,
        name: &str,
        clone_mount: &Path,
        _checkpoint_dir: &Path,
        id: &str,
        _force: bool,
    ) -> Res<()> {
        self.ensure_volume(repo)?;
        let checkpoint = checkpoint_subvolume(repo, name, id);
        if !checkpoint.is_dir() {
            return fail(format!(
                "checkpoint storage is missing: {}",
                checkpoint.display()
            ));
        }
        if !clone_mount.is_dir() {
            return fail(format!("clone `{name}` storage is missing"));
        }
        let aside = repo
            .clone_root
            .join(format!(".supertree-rewind-{}", now_id()));
        fs::rename(clone_mount, &aside).map_err(|e| format!("move clone aside: {e}"))?;
        match subvolume_snapshot(&checkpoint, clone_mount) {
            Ok(()) => {
                if let Err(error) = subvolume_delete(&aside) {
                    eprintln!(
                        "supertree: warning: old clone state left at {}: {error}",
                        aside.display()
                    );
                }
                Ok(())
            }
            Err(error) => {
                let _ = fs::rename(&aside, clone_mount);
                Err(error)
            }
        }
    }

    fn checkpoint_delete(
        &self,
        repo: &Repo,
        name: &str,
        _checkpoint_dir: &Path,
        id: &str,
    ) -> Res<()> {
        if !self.volume_available(repo) {
            return Ok(());
        }
        let parent = checkpoint_parent(repo, name);
        let checkpoint = checkpoint_subvolume(repo, name, id);
        if checkpoint.exists() {
            subvolume_delete(&checkpoint)?;
        }
        let _ = fs::remove_dir(&parent);
        let _ = fs::remove_dir(repo.clone_root.join(".supertree-checkpoints"));
        Ok(())
    }

    fn checkpoint_cleanup_clone(&self, repo: &Repo, name: &str) -> Res<()> {
        if !self.volume_available(repo) {
            return Ok(());
        }
        let parent = checkpoint_parent(repo, name);
        if let Ok(entries) = fs::read_dir(&parent) {
            let mut paths = Vec::new();
            for entry in entries.flatten() {
                paths.push(entry.path());
            }
            for path in paths {
                subvolume_delete(&path)?;
            }
        }
        if parent.exists() {
            fs::remove_dir(&parent).map_err(|e| format!("remove {}: {e}", parent.display()))?;
        }
        let _ = fs::remove_dir(repo.clone_root.join(".supertree-checkpoints"));
        cleanup_rewind_strays(repo)
    }

    fn checkpoint_cleanup_all(&self, repo: &Repo) -> Res<()> {
        if !self.volume_available(repo) {
            return Ok(());
        }
        let root = repo.clone_root.join(".supertree-checkpoints");
        if let Ok(entries) = fs::read_dir(&root) {
            let mut names = Vec::new();
            for entry in entries.flatten() {
                if entry.path().is_dir() {
                    names.push(entry.file_name().to_string_lossy().into_owned());
                }
            }
            for name in names {
                self.checkpoint_cleanup_clone(repo, &name)?;
            }
        }
        let _ = fs::remove_dir(&root);
        cleanup_rewind_strays(repo)
    }

    fn cleanup_pool_strays(&self, repo: &Repo) -> Res<()> {
        if !self.volume_available(repo) {
            return Ok(());
        }
        let entries = match fs::read_dir(&repo.clone_root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return fail(format!("read {}: {e}", repo.clone_root.display())),
        };
        let mut paths = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(POOL_PREFIX) {
                paths.push(entry.path());
            }
        }
        for path in paths {
            subvolume_delete(&path)?;
        }
        Ok(())
    }
}

impl Backend for DirBackend {
    fn name(&self) -> &'static str {
        "linux-dir"
    }

    fn prepare_volume(&self, repo: &Repo, _config: &Config) -> Res<()> {
        repo.ensure_state()?;
        fs::create_dir_all(&repo.clone_root)
            .map_err(|e| format!("create clone root {}: {e}", repo.clone_root.display()))
    }

    fn ensure_volume(&self, repo: &Repo) -> Res<()> {
        fs::create_dir_all(&repo.clone_root)
            .map_err(|e| format!("create clone root {}: {e}", repo.clone_root.display()))
    }

    fn volume_available(&self, _repo: &Repo) -> bool {
        true
    }

    fn teardown_volume(&self, _repo: &Repo) -> Res<()> {
        Ok(())
    }

    fn golden_begin(
        &self,
        repo: &Repo,
        _config: &Config,
        generation: u32,
        fresh: bool,
    ) -> Res<GoldenStart> {
        assert!(generation >= 1);
        let parent = golden_parent(repo);
        fs::create_dir_all(&parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        let path = golden_subvolume(repo, generation);
        remove_dir_if_exists(&path)?;
        let previous = generation > 1 && !fresh && golden_subvolume(repo, generation - 1).is_dir();
        let derived = previous && generation > 1;
        if derived {
            copy_tree(&golden_subvolume(repo, generation - 1), &path)?;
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
        remove_dir_if_exists(&golden_subvolume(repo, generation))
    }

    fn golden_destroy(&self, repo: &Repo, generation: u32) -> Res<()> {
        remove_dir_if_exists(&golden_subvolume(repo, generation))
    }

    fn golden_cleanup_all(&self, repo: &Repo) -> Res<()> {
        remove_dir_if_exists(&golden_parent(repo))
    }

    fn clone_create_cold(
        &self,
        repo: &Repo,
        golden_generation: u32,
        _name: &str,
        target_mount: &Path,
    ) -> Res<()> {
        copy_tree(&golden_subvolume(repo, golden_generation), target_mount)
    }

    fn clone_activate(&self, _repo: &Repo, name: &str, target_mount: &Path) -> Res<()> {
        if !target_mount.is_dir() {
            return fail(format!("clone `{name}` storage is missing"));
        }
        Ok(())
    }

    fn clone_mount(&self, _repo: &Repo, name: &str, target_mount: &Path) -> Res<()> {
        if !target_mount.is_dir() {
            return fail(format!("clone `{name}` storage is missing"));
        }
        Ok(())
    }

    fn clone_attached(&self, _repo: &Repo, _name: &str, target_mount: &Path) -> bool {
        target_mount.is_dir()
    }

    fn clone_abort(&self, _repo: &Repo, _name: &str, target_mount: &Path, _force: bool) -> Res<()> {
        remove_dir_if_exists(target_mount)
    }

    fn clone_relocate(&self, _repo: &Repo, from_mount: &Path, to_mount: &Path) -> Res<()> {
        fs::rename(from_mount, to_mount).map_err(|e| {
            format!(
                "move {} to {}: {e}",
                from_mount.display(),
                to_mount.display()
            )
        })
    }

    fn trash_settle(&self, _repo: &Repo, _hidden_mount: &Path, _force: bool) -> Res<()> {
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
                "trashed clone storage is missing: {}",
                hidden_mount.display()
            ));
        }
        if mount.exists() {
            return fail(format!("{} already exists", mount.display()));
        }
        fs::rename(hidden_mount, mount).map_err(|e| format!("restore clone storage: {e}"))
    }

    fn trash_delete(&self, _repo: &Repo, hidden_mount: &Path, _force: bool) -> Res<()> {
        remove_dir_if_exists(hidden_mount)
    }

    fn clone_fork(
        &self,
        _repo: &Repo,
        source_name: &str,
        source_mount: &Path,
        _target_name: &str,
        target_mount: &Path,
    ) -> Res<()> {
        if !source_mount.is_dir() {
            return fail(format!("source clone `{source_name}` is not mounted"));
        }
        copy_tree(source_mount, target_mount)
    }

    fn pool_create(
        &self,
        repo: &Repo,
        golden: &GoldenMeta,
        _slot: u32,
        slot_mount: &Path,
    ) -> Res<()> {
        copy_tree(&golden_subvolume(repo, golden.generation), slot_mount)
    }

    fn pool_slot_live(&self, _repo: &Repo, _slot: u32, slot_mount: &Path) -> bool {
        slot_mount.is_dir()
    }

    fn pool_claim(&self, repo: &Repo, slot: u32, _name: &str, target_mount: &Path) -> Res<bool> {
        let source = pool_mount_path(repo, slot);
        if !source.is_dir() {
            return Ok(false);
        }
        match fs::rename(&source, target_mount) {
            Ok(()) => Ok(true),
            Err(_) => Ok(false),
        }
    }

    fn pool_cleanup(&self, _repo: &Repo, _slot: u32, slot_mount: &Path) -> Res<()> {
        remove_dir_if_exists(slot_mount)
    }

    fn cleanup_pool_strays(&self, repo: &Repo) -> Res<()> {
        let entries = match fs::read_dir(&repo.clone_root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return fail(format!("read {}: {e}", repo.clone_root.display())),
        };
        let mut paths = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(POOL_PREFIX) {
                paths.push(entry.path());
            }
        }
        for path in paths {
            remove_dir_if_exists(&path)?;
        }
        Ok(())
    }

    fn clone_bytes(&self, _repo: &Repo, _name: &str, mount: &Path) -> u64 {
        tree_bytes(mount)
    }

    fn checkpoint_create(
        &self,
        _repo: &Repo,
        name: &str,
        clone_mount: &Path,
        checkpoint_dir: &Path,
        _id: &str,
    ) -> Res<()> {
        if !clone_mount.is_dir() {
            return fail(format!("clone `{name}` storage is missing"));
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
        let saved = checkpoint_dir.join("tree");
        if !saved.is_dir() {
            return fail(format!("checkpoint tree is missing: {}", saved.display()));
        }
        if !clone_mount.is_dir() {
            return fail(format!(
                "clone storage is missing: {}",
                clone_mount.display()
            ));
        }
        let aside = repo.state_dir.join(format!(".rewind-{}", now_id()));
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
}

impl Backend for LinuxBackend {
    fn name(&self) -> &'static str {
        "linux"
    }

    fn prepare_volume(&self, repo: &Repo, config: &Config) -> Res<()> {
        let forced = backend_override()?;
        if forced == Some(Mode::Dir) {
            self.set_mode(repo, Mode::Dir)?;
            return self.dir.prepare_volume(repo, config);
        }
        match self.btrfs.prepare_volume(repo, config) {
            Ok(()) => self.set_mode(repo, Mode::Btrfs),
            Err(error) => {
                if forced == Some(Mode::Btrfs) {
                    return Err(error);
                }
                let _ = self.btrfs.teardown_volume(repo);
                let _ = fs::remove_file(repo.state_dir.join(IMAGE_FILE));
                let _ = fs::remove_dir_all(repo.state_dir.join(SEED_DIR));
                let _ = fs::remove_dir(&repo.clone_root);
                eprintln!(
                    "supertree: warning: btrfs backend unavailable ({error}); using directory copies"
                );
                self.set_mode(repo, Mode::Dir)?;
                self.dir.prepare_volume(repo, config)
            }
        }
    }

    fn ensure_volume(&self, repo: &Repo) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.ensure_volume(repo),
            Mode::Dir => self.dir.ensure_volume(repo),
        }
    }

    fn volume_available(&self, repo: &Repo) -> bool {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.volume_available(repo),
            Mode::Dir => self.dir.volume_available(repo),
        }
    }

    fn teardown_volume(&self, repo: &Repo) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.teardown_volume(repo),
            Mode::Dir => self.dir.teardown_volume(repo),
        }
    }

    fn golden_begin(
        &self,
        repo: &Repo,
        config: &Config,
        generation: u32,
        fresh: bool,
    ) -> Res<GoldenStart> {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.golden_begin(repo, config, generation, fresh),
            Mode::Dir => self.dir.golden_begin(repo, config, generation, fresh),
        }
    }

    fn golden_seal(&self, repo: &Repo, generation: u32) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.golden_seal(repo, generation),
            Mode::Dir => self.dir.golden_seal(repo, generation),
        }
    }

    fn golden_discard(&self, repo: &Repo, generation: u32) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.golden_discard(repo, generation),
            Mode::Dir => self.dir.golden_discard(repo, generation),
        }
    }

    fn golden_destroy(&self, repo: &Repo, generation: u32) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.golden_destroy(repo, generation),
            Mode::Dir => self.dir.golden_destroy(repo, generation),
        }
    }

    fn golden_cleanup_all(&self, repo: &Repo) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.golden_cleanup_all(repo),
            Mode::Dir => self.dir.golden_cleanup_all(repo),
        }
    }

    fn clone_create_cold(
        &self,
        repo: &Repo,
        golden_generation: u32,
        name: &str,
        target_mount: &Path,
    ) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs => {
                self.btrfs
                    .clone_create_cold(repo, golden_generation, name, target_mount)
            }
            Mode::Dir => self
                .dir
                .clone_create_cold(repo, golden_generation, name, target_mount),
        }
    }

    fn clone_activate(&self, repo: &Repo, name: &str, target_mount: &Path) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.clone_activate(repo, name, target_mount),
            Mode::Dir => self.dir.clone_activate(repo, name, target_mount),
        }
    }

    fn clone_mount(&self, repo: &Repo, name: &str, target_mount: &Path) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.clone_mount(repo, name, target_mount),
            Mode::Dir => self.dir.clone_mount(repo, name, target_mount),
        }
    }

    fn clone_attached(&self, repo: &Repo, name: &str, target_mount: &Path) -> bool {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.clone_attached(repo, name, target_mount),
            Mode::Dir => self.dir.clone_attached(repo, name, target_mount),
        }
    }

    fn clone_abort(&self, repo: &Repo, name: &str, target_mount: &Path, force: bool) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.clone_abort(repo, name, target_mount, force),
            Mode::Dir => self.dir.clone_abort(repo, name, target_mount, force),
        }
    }

    fn clone_relocate(&self, repo: &Repo, from_mount: &Path, to_mount: &Path) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.clone_relocate(repo, from_mount, to_mount),
            Mode::Dir => self.dir.clone_relocate(repo, from_mount, to_mount),
        }
    }

    fn trash_settle(&self, repo: &Repo, hidden_mount: &Path, force: bool) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.trash_settle(repo, hidden_mount, force),
            Mode::Dir => self.dir.trash_settle(repo, hidden_mount, force),
        }
    }

    fn trash_restore(
        &self,
        repo: &Repo,
        name: &str,
        mount: &Path,
        hidden_mount: &Path,
        force: bool,
    ) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs => self
                .btrfs
                .trash_restore(repo, name, mount, hidden_mount, force),
            Mode::Dir => self
                .dir
                .trash_restore(repo, name, mount, hidden_mount, force),
        }
    }

    fn trash_delete(&self, repo: &Repo, hidden_mount: &Path, force: bool) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.trash_delete(repo, hidden_mount, force),
            Mode::Dir => self.dir.trash_delete(repo, hidden_mount, force),
        }
    }

    fn clone_fork(
        &self,
        repo: &Repo,
        source_name: &str,
        source_mount: &Path,
        target_name: &str,
        target_mount: &Path,
    ) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs => {
                self.btrfs
                    .clone_fork(repo, source_name, source_mount, target_name, target_mount)
            }
            Mode::Dir => {
                self.dir
                    .clone_fork(repo, source_name, source_mount, target_name, target_mount)
            }
        }
    }

    fn pool_create(
        &self,
        repo: &Repo,
        golden: &GoldenMeta,
        slot: u32,
        slot_mount: &Path,
    ) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.pool_create(repo, golden, slot, slot_mount),
            Mode::Dir => self.dir.pool_create(repo, golden, slot, slot_mount),
        }
    }

    fn pool_slot_live(&self, repo: &Repo, slot: u32, slot_mount: &Path) -> bool {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.pool_slot_live(repo, slot, slot_mount),
            Mode::Dir => self.dir.pool_slot_live(repo, slot, slot_mount),
        }
    }

    fn pool_claim(&self, repo: &Repo, slot: u32, name: &str, target_mount: &Path) -> Res<bool> {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.pool_claim(repo, slot, name, target_mount),
            Mode::Dir => self.dir.pool_claim(repo, slot, name, target_mount),
        }
    }

    fn pool_cleanup(&self, repo: &Repo, slot: u32, slot_mount: &Path) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.pool_cleanup(repo, slot, slot_mount),
            Mode::Dir => self.dir.pool_cleanup(repo, slot, slot_mount),
        }
    }

    fn cleanup_pool_strays(&self, repo: &Repo) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.cleanup_pool_strays(repo),
            Mode::Dir => self.dir.cleanup_pool_strays(repo),
        }
    }

    fn clone_bytes(&self, repo: &Repo, name: &str, mount: &Path) -> u64 {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.clone_bytes(repo, name, mount),
            Mode::Dir => self.dir.clone_bytes(repo, name, mount),
        }
    }

    fn checkpoint_create(
        &self,
        repo: &Repo,
        name: &str,
        clone_mount: &Path,
        checkpoint_dir: &Path,
        id: &str,
    ) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs => {
                self.btrfs
                    .checkpoint_create(repo, name, clone_mount, checkpoint_dir, id)
            }
            Mode::Dir => self
                .dir
                .checkpoint_create(repo, name, clone_mount, checkpoint_dir, id),
        }
    }

    fn checkpoint_restore(
        &self,
        repo: &Repo,
        name: &str,
        clone_mount: &Path,
        checkpoint_dir: &Path,
        id: &str,
        force: bool,
    ) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs => {
                self.btrfs
                    .checkpoint_restore(repo, name, clone_mount, checkpoint_dir, id, force)
            }
            Mode::Dir => {
                self.dir
                    .checkpoint_restore(repo, name, clone_mount, checkpoint_dir, id, force)
            }
        }
    }

    fn checkpoint_delete(
        &self,
        repo: &Repo,
        name: &str,
        checkpoint_dir: &Path,
        id: &str,
    ) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.checkpoint_delete(repo, name, checkpoint_dir, id),
            Mode::Dir => self.dir.checkpoint_delete(repo, name, checkpoint_dir, id),
        }
    }

    fn checkpoint_cleanup_clone(&self, repo: &Repo, name: &str) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.checkpoint_cleanup_clone(repo, name),
            Mode::Dir => self.dir.checkpoint_cleanup_clone(repo, name),
        }
    }

    fn checkpoint_cleanup_all(&self, repo: &Repo) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs => self.btrfs.checkpoint_cleanup_all(repo),
            Mode::Dir => self.dir.checkpoint_cleanup_all(repo),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, bound: u64) -> u64 {
            assert!(bound > 7);
            self.next() % bound
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "supertree-linux-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn copy_file_cow_preserves_content_and_fallback_property() {
        let base = temp_dir("cow");
        let mut rng = Rng(0x1122_3344_5566_7788);
        for iteration in 0..40u32 {
            let src = base.join(format!("src-{iteration}"));
            let dst = base.join(format!("dst-{iteration}"));
            let len = (rng.below(4096) + 1) as usize;
            let content: Vec<u8> = (0..len)
                .map(|index| u8::try_from((index + iteration as usize) % 256).unwrap_or(0))
                .collect();
            fs::write(&src, &content).unwrap();
            copy_file_cow(&src, &dst).unwrap();
            assert_eq!(fs::read(&dst).unwrap(), content);
            fs::remove_file(&src).unwrap();
            fs::remove_file(&dst).unwrap();
        }
        let src = base.join("src-fallback");
        let dst = base.join("dst-fallback");
        fs::write(&src, b"fallback-content").unwrap();
        copy_file_cow_with(&src, &dst, |_, _| {
            Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
        })
        .unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"fallback-content");
        let existing = base.join("existing");
        fs::write(&existing, b"keep-me").unwrap();
        assert!(copy_file_cow(&src, &existing).is_err());
        assert_eq!(fs::read(&existing).unwrap(), b"keep-me");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn reflink_probe_respects_required_environment() {
        let base = temp_dir("probe");
        let src = base.join("src");
        let dst = base.join("dst");
        fs::write(&src, b"reflink-probe").unwrap();
        let source = fs::File::open(&src).unwrap();
        let target = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dst)
            .unwrap();
        let result = try_reflink(&source, &target);
        drop(target);
        if std::env::var_os("SUPERTREE_REQUIRE_REFLINK").is_some() {
            assert!(
                result.is_ok(),
                "FICLONE must succeed when SUPERTREE_REQUIRE_REFLINK is set: {result:?}"
            );
        }
        if result.is_ok() {
            assert_eq!(fs::read(&dst).unwrap(), b"reflink-probe");
        }
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn parse_size_matches_binary_units_property() {
        let mut rng = Rng(0x5eed_1234_abcd_0001);
        let units = [
            ("", 0u32, 1u64),
            ("B", 0, 1),
            ("K", 10, 1 << 10),
            ("KB", 10, 1 << 10),
            ("KiB", 10, 1 << 10),
            ("m", 20, 1 << 20),
            ("MB", 20, 1 << 20),
            ("g", 30, 1 << 30),
            ("GiB", 30, 1 << 30),
            ("T", 40, 1 << 40),
        ];
        for _ in 0..500u32 {
            let number = rng.below(100_000) + 1;
            let (unit, _, multiplier) = units[rng.below(units.len() as u64) as usize];
            let text = format!("{number}{unit}");
            let parsed = parse_size(&text).unwrap();
            assert_eq!(parsed, number * multiplier);
            assert_eq!(parse_size(&format!("  {text}  ")).unwrap(), parsed);
            assert_eq!(parse_size(&text.to_uppercase()).unwrap(), parsed);
        }
    }

    #[test]
    fn parse_size_rejects_malformed_property() {
        let bad = [
            "",
            "   ",
            "G",
            "12X",
            "1.5G",
            "1 G",
            "-1G",
            "0G",
            "999999999999999999999999T",
        ];
        for value in bad {
            assert!(parse_size(value).is_err(), "accepted bad size {value:?}");
        }
    }
}
