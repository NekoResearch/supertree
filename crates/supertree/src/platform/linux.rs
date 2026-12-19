use std::{
    ffi::OsString,
    fs::{self, FileTimes, OpenOptions},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, symlink},
    },
    path::{Path, PathBuf},
    process::Command,
};
use supertree_core::{
    backend::{Backend, GoldenStart},
    ensure,
    model::{Config, GoldenMeta},
    repo::Repo,
    util::{
        Res, command_timeout, ensure_dir, fail, now_id, read_paths_opt, remove_dir_if,
        remove_file_if, remove_tree_if, run_command,
    },
};
type Reflink = fn(&fs::File, &fs::File) -> std::io::Result<()>;
unsafe extern "C" {
    fn ioctl(fd: i32, request: u64, ...) -> i32;
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Btrfs,
    Dir,
}
fn pick<T>(mode: Mode, btrfs: impl FnOnce() -> T, dir: impl FnOnce() -> T) -> T {
    match mode {
        Mode::Btrfs => btrfs(),
        Mode::Dir => dir(),
    }
}
pub struct LinuxBackend(std::cell::Cell<Option<Mode>>);
impl LinuxBackend {
    pub fn new() -> Self { Self(std::cell::Cell::new(None)) }
    fn mode(&self, repo: &Repo) -> Mode {
        self.0.get().unwrap_or_else(|| {
            let mode = match fs::read_to_string(mode_file(repo)) {
                Ok(text) if text.trim() == "dir" => Mode::Dir,
                _ => Mode::Btrfs,
            };
            self.0.set(Some(mode));
            mode
        })
    }
    fn set_mode(&self, r: &Repo, mode: Mode) -> Res<()> {
        r.ensure_state()?;
        let n = if mode == Mode::Dir { "dir" } else { "btrfs" };
        fs::write(mode_file(r), format!("{n}\n"))
            .map_err(|e| format!("write backend mode: {e}"))?;
        self.0.set(Some(mode));
        Ok(())
    }
    fn ensure_mounted(&self, repo: &Repo) -> Res<()> {
        if self.mode(repo) == Mode::Btrfs { ensure_btrfs_volume(repo) } else { Ok(()) }
    }
    fn del(&self, r: &Repo, p: &Path, need: bool) -> Res<()> {
        match self.mode(r) {
            Mode::Btrfs if self.volume_available(r) && (!need || p.exists()) => subvolume_delete(p),
            Mode::Btrfs => Ok(()),
            Mode::Dir => remove_tree_if(p),
        }
    }
}
fn mode_file(repo: &Repo) -> PathBuf { repo.state_dir.join("backend") }
fn backend_override() -> Res<Option<Mode>> {
    match std::env::var("SUPERTREE_BACKEND") {
        Ok(value) if value == "btrfs" => Ok(Some(Mode::Btrfs)),
        Ok(value) if value == "dir" => Ok(Some(Mode::Dir)),
        Ok(other) => fail(format!("unknown SUPERTREE_BACKEND `{other}`; use `btrfs` or `dir`")),
        Err(_) => Ok(None),
    }
}
fn io<T>(result: std::io::Result<T>, what: &str, path: &Path) -> Res<T> {
    result.map_err(|e| format!("{what} {}: {e}", path.display()))
}
fn try_reflink(source: &fs::File, target: &fs::File) -> std::io::Result<()> {
    let rc = unsafe { ioctl(target.as_raw_fd(), 0x4004_9409, source.as_raw_fd()) };
    if rc == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}
fn copy_file_cow_with(src: &Path, dst: &Path, reflink: Reflink) -> Res<()> {
    assert!(src.is_absolute() && dst.is_absolute());
    ensure!(dst.symlink_metadata().is_err(), "copy target exists: {}", dst.display());
    let source_meta = io(fs::metadata(src), "stat", src)?;
    ensure!(source_meta.is_file(), "copy source is not a file: {}", src.display());
    let source_file = io(fs::File::open(src), "open", src)?;
    let dest = io(OpenOptions::new().write(true).create_new(true).open(dst), "create", dst)?;
    if reflink(&source_file, &dest).is_ok() {
        if let Err(error) = dest.set_permissions(source_meta.permissions()) {
            let _ = (drop(dest), remove_file_if(dst));
            return fail(format!("set permissions {}: {error}", dst.display()));
        }
        if let (Ok(a), Ok(m)) = (source_meta.accessed(), source_meta.modified()) {
            let _ = dest.set_times(FileTimes::new().set_accessed(a).set_modified(m));
        }
        return Ok(());
    }
    let _ = (drop(dest), remove_file_if(dst));
    fs::copy(src, dst).map_err(|e| format!("copy {} -> {}: {e}", src.display(), dst.display()))?;
    Ok(())
}
fn copy_file_cow(src: &Path, dst: &Path) -> Res<()> { copy_file_cow_with(src, dst, try_reflink) }
fn copy_tree(src: &Path, dst: &Path) -> Res<()> {
    assert!(src.is_absolute() && dst.is_absolute());
    ensure!(src.is_dir(), "copy source missing: {}", src.display());
    ensure!(dst.symlink_metadata().is_err(), "copy target exists: {}", dst.display());
    ensure_dir(dst, "create")?;
    let (mut stack, mut visited) = (vec![(src.to_path_buf(), dst.to_path_buf())], 0u32);
    while let Some((from, to)) = stack.pop() {
        visited += 1;
        ensure!(visited <= 1_000_000, "directory copy exceeded entry bound");
        for entry in io(fs::read_dir(&from), "read", &from)? {
            let entry = io(entry, "entry in", &from)?;
            let p = entry.path();
            let kind = io(entry.file_type(), "type", &p)?;
            let destination = to.join(entry.file_name());
            if kind.is_dir() {
                ensure_dir(&destination, "create")?;
                stack.push((p, destination));
            } else if kind.is_file() {
                copy_file_cow(&p, &destination)?;
            } else if kind.is_symlink() {
                let link = io(fs::read_link(&p), "readlink", &p)?;
                io(symlink(link, &destination), "symlink", &destination)?;
            } else {
                return fail(format!("unsupported file type in directory clone: {}", p.display()));
            }
        }
    }
    Ok(())
}
fn find_tool(name: &str) -> Res<PathBuf> {
    assert!(!name.is_empty());
    let path = std::env::var_os("PATH");
    let mut dirs: Vec<PathBuf> = path.iter().flat_map(|p| std::env::split_paths(p)).collect();
    dirs.extend(
        ["/usr/sbin", "/sbin", "/usr/bin", "/bin", "/usr/local/sbin", "/usr/local/bin"]
            .map(PathBuf::from),
    );
    if let Some(found) = dirs.iter().map(|d| d.join(name)).find(|p| p.is_file()) {
        return Ok(found);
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
    fail(format!("{what}: {detail} (exit {})", output.status.code().unwrap_or(-1)))
}
fn image_path(repo: &Repo) -> PathBuf { repo.state_dir.join("pool.btrfs") }
fn golden_parent(repo: &Repo) -> PathBuf { repo.clone_root.join(".supertree-golden") }
fn golden_path(repo: &Repo, generation: u32) -> PathBuf {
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
fn matching_paths(dir: &Path, pre: &str) -> Res<Vec<PathBuf>> {
    let want = |p: &PathBuf| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(pre));
    Ok(read_paths_opt(dir)?.into_iter().filter(want).collect())
}
fn delete_all(p: Vec<PathBuf>) -> Res<()> { p.into_iter().try_for_each(|x| subvolume_delete(&x)) }
fn is_mountpoint(path: &Path) -> bool {
    assert!(path.is_absolute());
    let parent = path.parent().map(fs::metadata);
    let meta = fs::metadata(path);
    matches!((meta, parent), (Ok(m), Some(Ok(p))) if m.is_dir() && m.dev() != p.dev())
}
pub fn parse_size(text: &str) -> Res<u64> {
    let trimmed = text.trim();
    ensure!(!trimmed.is_empty(), "image size must not be empty");
    let split = trimmed.find(|c: char| !c.is_ascii_digit()).unwrap_or(trimmed.len());
    let (digits, suffix) = trimmed.split_at(split);
    ensure!(!digits.is_empty(), "bad image size `{text}`");
    let number: u64 = digits.parse().map_err(|_| format!("bad image size `{text}`"))?;
    let unit = suffix.to_ascii_uppercase();
    let shift: u32 = match unit.trim_end_matches('B').trim_end_matches('I') {
        "" => 0,
        "K" => 10,
        "M" => 20,
        "G" => 30,
        "T" => 40,
        _ => return fail(format!("bad image size `{text}`: use K, M, G or T")),
    };
    let too_large = || format!("image size `{text}` is too large");
    let bytes = number.checked_mul(1u64 << shift).ok_or_else(|| too_large())?;
    ensure!(bytes > 0, "image size must be greater than zero");
    ensure!(bytes <= (1u64 << 60), "{}", too_large());
    assert!(bytes > 0);
    Ok(bytes)
}
fn ensure_empty_mount_dir(path: &Path) -> Res<()> {
    assert!(path.is_absolute());
    if !path.exists() {
        return ensure_dir(path, "create mount point");
    }
    ensure!(path.is_dir(), "mount point is not a directory: {}", path.display());
    let mut entries = io(fs::read_dir(path), "read mount point", path)?;
    ensure!(entries.next().is_none(), "mount point is not empty: {}", path.display());
    Ok(())
}
fn mount_args(image: &Path, mount: &Path) -> Vec<OsString> {
    let mut a = ["-t", "btrfs", "-o", "loop,user_subvol_rm_allowed"].map(OsString::from).to_vec();
    a.extend([image.as_os_str().to_owned(), mount.as_os_str().to_owned()]);
    a
}
fn mount_image(image: &Path, mount: &Path) -> Res<()> {
    assert!(image.is_absolute() && mount.is_absolute());
    if is_mountpoint(mount) {
        return Ok(());
    }
    ensure!(image.is_file(), "btrfs image is missing: {}", image.display());
    ensure_empty_mount_dir(mount)?;
    let mut direct = Command::new("mount");
    direct.args(mount_args(image, mount));
    let direct_error = match run(direct, "mount btrfs image") {
        Ok(_) => return Ok(()),
        Err(_) if is_mountpoint(mount) => return Ok(()),
        Err(error) => error,
    };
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
    let mut unmount = Command::new("umount");
    unmount.arg(mount);
    let direct_error = match run(unmount, "unmount btrfs image") {
        Ok(_) => return Ok(()),
        Err(_) if !is_mountpoint(mount) => return Ok(()),
        Err(error) => error,
    };
    let mut sudo = Command::new("sudo");
    sudo.arg("-n").arg("umount").arg(mount);
    if run(sudo, "sudo -n unmount btrfs image").is_ok() || !is_mountpoint(mount) {
        return Ok(());
    }
    fail(format!("{direct_error}; run `sudo umount {}`, then retry", mount.display()))
}
fn btrfs_subvolume(verb: &str, paths: &[&Path]) -> Res<String> {
    let mut command = Command::new(find_tool("btrfs")?);
    command.args(["subvolume", verb]).args(paths.iter().map(|path| path.as_os_str()));
    run(command, &format!("btrfs subvolume {verb}"))
}
fn subvolume_create(path: &Path) -> Res<()> {
    assert!(path.is_absolute());
    btrfs_subvolume("create", &[path]).map(|_| ())
}
fn subvolume_snapshot(source: &Path, target: &Path) -> Res<()> {
    assert!(source.is_absolute() && target.is_absolute());
    ensure!(target.symlink_metadata().is_err(), "snapshot target exists: {}", target.display());
    btrfs_subvolume("snapshot", &[source, target]).map(|_| ())
}
fn subvolume_delete(p: &Path) -> Res<()> {
    assert!(p.is_absolute());
    if p.symlink_metadata().is_err() {
        return Ok(());
    }
    let btrfs = find_tool("btrfs")?;
    let Err(err) = btrfs_subvolume("delete", &[p]).map(|_| ()) else {
        return Ok(());
    };
    let mut writable = Command::new(&btrfs);
    writable.args(["property", "set", "-ts"]).arg(p).args(["ro", "false"]);
    let _ = run(writable, "btrfs property set ro false");
    fs::remove_dir_all(p)
        .map_err(|e| format!("delete {}: {e}; direct btrfs delete failed: {err}", p.display()))?;
    Ok(())
}
fn delete_subvolume_if(path: &Path) -> Res<()> {
    if path.exists() { subvolume_delete(path) } else { Ok(()) }
}
fn require_dir(path: &Path, what: &str) -> Res<()> {
    if path.is_dir() { Ok(()) } else { fail(format!("{what} is missing: {}", path.display())) }
}
fn create_btrfs_image(repo: &Repo, image: &Path, size: u64) -> Res<()> {
    assert!(size > 0);
    let mkfs = find_tool("mkfs.btrfs")?;
    let seed = repo.state_dir.join(".mkfs-root");
    let _ = remove_tree_if(&seed);
    let result = (|| -> Res<()> {
        ensure_dir(&seed, "create seed dir")?;
        let file = io(fs::File::create(image), "create image", image)?;
        file.set_len(size).map_err(|e| format!("size image {}: {e}", image.display()))?;
        drop(file);
        let mut command = Command::new(&mkfs);
        command.args(["-q", "-f", "-L", "supertree", "--rootdir"]).arg(&seed).arg(image);
        run(command, "mkfs.btrfs create image").map(|_| ())
    })();
    let _ = remove_tree_if(&seed);
    let _ = result.is_err().then(|| remove_file_if(image));
    result
}
fn tree_bytes(root: &Path) -> u64 {
    assert!(root.is_absolute());
    match fs::symlink_metadata(root) {
        Ok(meta) if meta.is_dir() => {}
        Ok(meta) => return meta.len(),
        Err(_) => return 0,
    }
    let (mut total, mut stack, mut visited) = (0u64, vec![root.to_path_buf()], 0u32);
    while let Some(path) = stack.pop() {
        visited += 1;
        if visited > 1_000_000 {
            break;
        }
        for entry in fs::read_dir(&path).into_iter().flatten().flatten() {
            visited += 1;
            if visited > 1_000_000 {
                break;
            }
            if let Ok(metadata) = entry.metadata() {
                if metadata.is_dir() {
                    stack.push(entry.path());
                } else {
                    total = total.saturating_add(metadata.len());
                }
            }
        }
    }
    total
}
impl Backend for LinuxBackend {
    fn name(&self) -> &'static str { "linux" }
    fn prepare_volume(&self, repo: &Repo, config: &Config) -> Res<()> {
        let forced = backend_override()?;
        if forced == Some(Mode::Dir) {
            self.set_mode(repo, Mode::Dir)?;
            return prepare_dir_volume(repo);
        }
        match prepare_btrfs_volume(repo, config) {
            Ok(()) => self.set_mode(repo, Mode::Btrfs),
            Err(error) if forced == Some(Mode::Btrfs) => Err(error),
            Err(error) => {
                let _ = (teardown_btrfs_volume(repo), remove_file_if(&image_path(repo)));
                let _ = remove_tree_if(&repo.state_dir.join(".mkfs-root"));
                let _ = remove_dir_if(&repo.clone_root);
                eprintln!(
                    "supertree: warning: btrfs backend unavailable ({error}); using directory copies"
                );
                self.set_mode(repo, Mode::Dir)?;
                prepare_dir_volume(repo)
            }
        }
    }
    fn ensure_volume(&self, repo: &Repo) -> Res<()> {
        pick(self.mode(repo), || ensure_btrfs_volume(repo), || dir_volume(repo))
    }
    fn volume_available(&self, repo: &Repo) -> bool {
        self.mode(repo) == Mode::Dir || is_mountpoint(&repo.clone_root)
    }
    fn teardown_volume(&self, repo: &Repo) -> Res<()> {
        if self.mode(repo) == Mode::Dir { Ok(()) } else { teardown_btrfs_volume(repo) }
    }
    fn golden_begin(&self, repo: &Repo, _cfg: &Config, g: u32, fresh: bool) -> Res<GoldenStart> {
        assert!(g >= 1);
        let mode = self.mode(repo);
        self.ensure_mounted(repo)?;
        ensure_dir(&golden_parent(repo), pick(mode, || "create golden dir", || "create"))?;
        let path = golden_path(repo, g);
        pick(mode, || delete_subvolume_if(&path), || remove_tree_if(&path))?;
        let derived = g > 1 && !fresh && golden_path(repo, g - 1).is_dir();
        match (derived, mode) {
            (true, Mode::Btrfs) => subvolume_snapshot(&golden_path(repo, g - 1), &path)?,
            (true, Mode::Dir) => copy_tree(&golden_path(repo, g - 1), &path)?,
            (false, Mode::Btrfs) => subvolume_create(&path)?,
            (false, Mode::Dir) => ensure_dir(&path, "create")?,
        }
        Ok(GoldenStart { root: path, derived })
    }
    fn golden_seal(&self, _repo: &Repo, _generation: u32) -> Res<()> { Ok(()) }
    fn golden_discard(&self, r: &Repo, g: u32) -> Res<()> { self.del(r, &golden_path(r, g), false) }
    fn golden_destroy(&self, r: &Repo, g: u32) -> Res<()> { self.golden_discard(r, g) }
    fn golden_cleanup_all(&self, repo: &Repo) -> Res<()> {
        if self.mode(repo) == Mode::Dir {
            return remove_tree_if(&golden_parent(repo));
        }
        if !self.volume_available(repo) {
            return Ok(());
        }
        let parent = golden_parent(repo);
        delete_all(read_paths_opt(&parent)?)?;
        remove_dir_if(&parent)
    }
    fn clone_create_cold(&self, repo: &Repo, g: u32, _name: &str, mount: &Path) -> Res<()> {
        let golden = golden_path(repo, g);
        if self.mode(repo) == Mode::Dir {
            return copy_tree(&golden, mount);
        }
        ensure_btrfs_volume(repo)?;
        require_dir(&golden, "golden storage")?;
        subvolume_snapshot(&golden, mount)
    }
    fn clone_activate(&self, _repo: &Repo, n: &str, m: &Path) -> Res<()> {
        m.is_dir().then_some(()).ok_or_else(|| format!("clone `{n}` storage is missing"))
    }
    fn clone_mount(&self, repo: &Repo, name: &str, target_mount: &Path) -> Res<()> {
        self.ensure_mounted(repo).and_then(|()| self.clone_activate(repo, name, target_mount))
    }
    fn clone_attached(&self, repo: &Repo, _name: &str, target_mount: &Path) -> bool {
        target_mount.is_dir() && (self.mode(repo) == Mode::Dir || self.volume_available(repo))
    }
    fn clone_abort(&self, r: &Repo, _: &str, m: &Path, _: bool) -> Res<()> { self.del(r, m, true) }
    fn clone_relocate(&self, r: &Repo, a: &Path, b: &Path) -> Res<()> {
        self.ensure_mounted(r)?;
        fs::rename(a, b).map_err(|e| format!("move {} to {}: {e}", a.display(), b.display()))
    }
    fn trash_settle(&self, _repo: &Repo, _hidden_mount: &Path, _force: bool) -> Res<()> { Ok(()) }
    fn trash_restore(&self, repo: &Repo, _: &str, mount: &Path, hidden: &Path, _: bool) -> Res<()> {
        self.ensure_mounted(repo)?;
        ensure!(hidden.exists(), "trashed clone storage is missing: {}", hidden.display());
        ensure!(!mount.exists(), "{} already exists", mount.display());
        fs::rename(hidden, mount).map_err(|e| format!("restore clone storage: {e}"))
    }
    fn trash_delete(&self, repo: &Repo, hidden_mount: &Path, _force: bool) -> Res<()> {
        ensure!(
            self.mode(repo) == Mode::Dir || self.volume_available(repo),
            "btrfs storage is not mounted; mount it, then run `supertree trash empty`"
        );
        self.del(repo, hidden_mount, true)
    }
    fn clone_fork(&self, repo: &Repo, n: &str, src: &Path, _t: &str, dst: &Path) -> Res<()> {
        let mode = self.mode(repo);
        self.ensure_mounted(repo)?;
        ensure!(src.is_dir(), "source clone `{n}` is not mounted");
        pick(mode, || subvolume_snapshot(src, dst), || copy_tree(src, dst))
    }
    fn pool_create(&self, repo: &Repo, golden: &GoldenMeta, _: u32, mount: &Path) -> Res<()> {
        let source = golden_path(repo, golden.generation);
        if self.mode(repo) == Mode::Dir {
            return copy_tree(&source, mount);
        }
        ensure!(self.volume_available(repo), "btrfs storage is not mounted");
        require_dir(&source, "golden storage")?;
        subvolume_snapshot(&source, mount)
    }
    fn pool_slot_live(&self, repo: &Repo, _slot: u32, slot_mount: &Path) -> bool {
        slot_mount.is_dir() && (self.mode(repo) == Mode::Dir || self.volume_available(repo))
    }
    fn pool_claim(&self, repo: &Repo, slot: u32, _name: &str, target_mount: &Path) -> Res<bool> {
        assert!(slot >= 1);
        let source = repo.clone_root.join(format!(".supertree-pool-{slot}"));
        if (self.mode(repo) == Mode::Btrfs && !self.volume_available(repo)) || !source.is_dir() {
            return Ok(false);
        }
        Ok(fs::rename(&source, target_mount).is_ok())
    }
    fn pool_cleanup(&self, r: &Repo, _: u32, m: &Path) -> Res<()> { self.del(r, m, true) }
    fn cleanup_pool_strays(&self, repo: &Repo) -> Res<()> {
        let mode = self.mode(repo);
        if mode == Mode::Btrfs && !self.volume_available(repo) {
            return Ok(());
        }
        let delete = if mode == Mode::Btrfs { subvolume_delete } else { remove_tree_if };
        let paths = matching_paths(&repo.clone_root, ".supertree-pool-")?;
        paths.into_iter().try_for_each(|path| delete(&path))
    }
    fn clone_bytes(&self, _repo: &Repo, _name: &str, mount: &Path) -> u64 { tree_bytes(mount) }
    fn checkpoint_create(&self, repo: &Repo, n: &str, m: &Path, d: &Path, id: &str) -> Res<()> {
        let mode = self.mode(repo);
        self.ensure_mounted(repo)?;
        ensure!(m.is_dir(), "clone `{n}` storage is missing");
        if mode == Mode::Dir {
            return copy_tree(m, &d.join("tree"));
        }
        let parent = checkpoint_parent(repo, n);
        ensure_dir(&parent, "create")?;
        let dest = checkpoint_subvolume(repo, n, id);
        delete_subvolume_if(&dest)?;
        subvolume_snapshot(m, &dest)
    }
    fn checkpoint_restore(
        &self,
        repo: &Repo,
        name: &str,
        clone_mount: &Path,
        checkpoint_dir: &Path,
        id: &str,
        _force: bool,
    ) -> Res<()> {
        let mode = self.mode(repo);
        self.ensure_mounted(repo)?;
        let (cp, saved) = (checkpoint_subvolume(repo, name, id), checkpoint_dir.join("tree"));
        if mode == Mode::Btrfs {
            require_dir(&cp, "checkpoint storage")?;
            ensure!(clone_mount.is_dir(), "clone `{name}` storage is missing");
        } else {
            require_dir(&saved, "checkpoint tree")?;
            ensure!(clone_mount.is_dir(), "clone storage is missing: {}", clone_mount.display());
        }
        let aside = match mode {
            Mode::Btrfs => repo.clone_root.join(format!(".supertree-rewind-{}", now_id())),
            Mode::Dir => repo.state_dir.join(format!(".rewind-{}", now_id())),
        };
        fs::rename(clone_mount, &aside).map_err(|e| format!("move clone aside: {e}"))?;
        let restored = match mode {
            Mode::Btrfs => subvolume_snapshot(&cp, clone_mount),
            Mode::Dir => copy_tree(&saved, clone_mount),
        };
        if let Err(error) = restored {
            let _ = (mode == Mode::Dir).then(|| remove_tree_if(clone_mount));
            let _ = fs::rename(&aside, clone_mount);
            return Err(error);
        }
        if mode == Mode::Btrfs {
            if let Err(e) = subvolume_delete(&aside) {
                eprintln!("supertree: warning: old clone state left at {}: {e}", aside.display());
            }
        }
        let _ = (mode == Mode::Dir).then(|| remove_tree_if(&aside));
        Ok(())
    }
    fn checkpoint_delete(&self, repo: &Repo, name: &str, dir: &Path, id: &str) -> Res<()> {
        match self.mode(repo) {
            Mode::Btrfs if self.volume_available(repo) => {
                delete_subvolume_if(&checkpoint_subvolume(repo, name, id))?;
                let _ = remove_dir_if(&checkpoint_parent(repo, name));
                let _ = remove_dir_if(&repo.clone_root.join(".supertree-checkpoints"));
                Ok(())
            }
            Mode::Btrfs => Ok(()),
            Mode::Dir => remove_tree_if(&dir.join("tree")),
        }
    }
    fn checkpoint_cleanup_clone(&self, repo: &Repo, name: &str) -> Res<()> {
        if self.mode(repo) != Mode::Btrfs || !self.volume_available(repo) {
            return Ok(());
        }
        let parent = checkpoint_parent(repo, name);
        delete_all(read_paths_opt(&parent).unwrap_or_default())?;
        remove_dir_if(&parent)?;
        let _ = remove_dir_if(&repo.clone_root.join(".supertree-checkpoints"));
        delete_all(matching_paths(&repo.clone_root, ".supertree-rewind-")?)
    }
    fn checkpoint_cleanup_all(&self, repo: &Repo) -> Res<()> {
        if self.mode(repo) != Mode::Btrfs || !self.volume_available(repo) {
            return Ok(());
        }
        let root = repo.clone_root.join(".supertree-checkpoints");
        let paths = read_paths_opt(&root).unwrap_or_default();
        for name in paths.iter().filter(|p| p.is_dir()).filter_map(|p| p.file_name()) {
            self.checkpoint_cleanup_clone(repo, &name.to_string_lossy())?;
        }
        let _ = remove_dir_if(&root);
        delete_all(matching_paths(&repo.clone_root, ".supertree-rewind-")?)
    }
}
fn dir_volume(repo: &Repo) -> Res<()> { ensure_dir(&repo.clone_root, "create clone root") }
fn prepare_dir_volume(r: &Repo) -> Res<()> { r.ensure_state().and_then(|()| dir_volume(r)) }
fn prepare_btrfs_volume(repo: &Repo, config: &Config) -> Res<()> {
    repo.ensure_state()?;
    if is_mountpoint(&repo.clone_root) {
        return Ok(());
    }
    ensure_empty_mount_dir(&repo.clone_root)?;
    let image = image_path(repo);
    if !image.is_file() {
        create_btrfs_image(repo, &image, parse_size(&config.image_size)?)?;
    }
    mount_image(&image, &repo.clone_root)
}
fn ensure_btrfs_volume(repo: &Repo) -> Res<()> {
    if is_mountpoint(&repo.clone_root) {
        return Ok(());
    }
    let img = image_path(repo);
    ensure!(img.is_file(), "btrfs storage is missing at {}; run `supertree init`", img.display());
    mount_image(&img, &repo.clone_root)
}
fn teardown_btrfs_volume(repo: &Repo) -> Res<()> {
    unmount_image(&repo.clone_root)?;
    ensure!(!is_mountpoint(&repo.clone_root), "still mounted at {}", repo.clone_root.display());
    Ok(())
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
        let path = std::env::temp_dir().join(format!("supertree-linux-{label}-{}", now_id()));
        fs::create_dir_all(&path).unwrap();
        path
    }
    #[test]
    fn copy_file_cow_preserves_content_and_fallback_property() {
        let (base, mut rng) = (temp_dir("cow"), Rng(0x1122_3344_5566_7788));
        for n in 0..40u32 {
            let (src, dst) = (base.join(format!("src-{n}")), base.join(format!("dst-{n}")));
            let len = (rng.below(4096) + 1) as usize;
            let content: Vec<u8> =
                (0..len).map(|i| u8::try_from((i + n as usize) % 256).unwrap_or(0)).collect();
            fs::write(&src, &content).unwrap();
            copy_file_cow(&src, &dst).unwrap();
            assert_eq!(fs::read(&dst).unwrap(), content);
            let _ = (fs::remove_file(&src).unwrap(), fs::remove_file(&dst).unwrap());
        }
        let (src, dst) = (base.join("src-fallback"), base.join("dst-fallback"));
        fs::write(&src, b"fallback-content").unwrap();
        copy_file_cow_with(&src, &dst, |_, _| Err(std::io::ErrorKind::Unsupported.into())).unwrap();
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
        let (src, dst) = (base.join("src"), base.join("dst"));
        fs::write(&src, b"reflink-probe").unwrap();
        let source = fs::File::open(&src).unwrap();
        let target = OpenOptions::new().write(true).create_new(true).open(&dst).unwrap();
        let r = try_reflink(&source, &target);
        drop(target);
        if std::env::var_os("SUPERTREE_REQUIRE_REFLINK").is_some() {
            assert!(r.is_ok(), "FICLONE must succeed when SUPERTREE_REQUIRE_REFLINK is set: {r:?}");
        }
        if r.is_ok() {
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
        let bad = ["", "   ", "G", "12X", "1.5G", "1 G", "-1G", "0G", "999999999999999999999999T"];
        for value in bad {
            assert!(parse_size(value).is_err(), "accepted bad size {value:?}");
        }
    }
}
