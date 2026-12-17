use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use supertree_core::backend::Backend;
use supertree_core::model::{Config, GoldenMeta};
use supertree_core::repo::Repo;
use supertree_core::util::{Res, command_timeout, fail, run_command};

const IMAGE_FILE: &str = "pool.btrfs";
const GOLDEN_DIR: &str = ".supertree-golden";
const POOL_PREFIX: &str = ".supertree-pool-";
const SEED_DIR: &str = ".mkfs-root";

pub struct LinuxBackend;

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

impl Backend for LinuxBackend {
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
        if !is_mountpoint(&repo.clone_root) {
            return Ok(());
        }
        let mut command = Command::new("umount");
        command.arg(&repo.clone_root);
        run(command, "unmount btrfs image")?;
        if is_mountpoint(&repo.clone_root) {
            return fail(format!("still mounted at {}", repo.clone_root.display()));
        }
        Ok(())
    }

    fn golden_begin(&self, repo: &Repo, _config: &Config, generation: u32) -> Res<PathBuf> {
        assert!(generation >= 1);
        self.ensure_volume(repo)?;
        let parent = golden_parent(repo);
        fs::create_dir_all(&parent)
            .map_err(|e| format!("create golden dir {}: {e}", parent.display()))?;
        let path = golden_subvolume(repo, generation);
        if path.exists() {
            subvolume_delete(&path)?;
        }
        subvolume_create(&path)?;
        Ok(path)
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
