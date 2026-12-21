use std::{
    ffi::{CString, OsString, c_char},
    fs, io,
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Path, PathBuf},
    process::Command,
};

use supertree_core::{
    backend::{Backend, GoldenStart},
    ensure,
    macos_image::{
        MACOS_IMAGE_ENV, MacosImageFormat, help_mentions_asif, parse_image_request,
        select_image_format,
    },
    model::{Config, GoldenMeta},
    repo::Repo,
    util::{
        Res, command_timeout, fail, now_id, read_paths_opt, remove_file_if, remove_tree_if,
        run_command,
    },
};
const POOL_PREFIX: &str = ".supertree-pool-";
const FORMATS: [MacosImageFormat; 2] = [MacosImageFormat::Asif, MacosImageFormat::Sparse];
pub struct MacBackend;
unsafe extern "C" {
    fn clonefile(src: *const c_char, dst: *const c_char, flags: u32) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}
const F_FULLFSYNC: i32 = 51;
fn os(text: &str) -> OsString { OsString::from(text) }
fn os_args(text: &str) -> Vec<OsString> { text.split_ascii_whitespace().map(os).collect() }
fn run(program: &str, args: &[OsString], what: &str) -> Res<String> {
    assert!(!program.is_empty());
    let mut command = Command::new(program);
    command.args(args);
    let output = run_command(command, what, command_timeout())?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let detail = if stderr.is_empty() { stdout } else { stderr };
    fail(format!("{what}: {detail} (exit {})", output.status.code().unwrap_or(-1)))
}
fn golden_mount(repo: &Repo) -> PathBuf { repo.state_dir.join("golden").join("mnt") }
fn existing_image_in(dir: &Path) -> Option<PathBuf> {
    assert!(dir.is_absolute());
    let paths = FORMATS.map(|format| dir.join(format.file_name()));
    paths.into_iter().find(|candidate| candidate.is_file())
}
fn image_path(dir: &Path) -> PathBuf {
    assert!(dir.is_absolute());
    existing_image_in(dir).unwrap_or_else(|| dir.join(MacosImageFormat::Sparse.file_name()))
}
fn image_format_of(path: &Path) -> Res<MacosImageFormat> {
    assert!(path.is_absolute());
    let name = path.file_name().and_then(|name| name.to_str());
    let found = FORMATS.into_iter().find(|f| Some(f.file_name()) == name);
    found.ok_or_else(|| format!("unexpected mac image file name: {}", path.display()))
}
fn sibling_image_path(dir: &Path, source: &Path) -> PathBuf {
    assert!(dir.is_absolute());
    assert!(source.is_absolute());
    let name = source
        .file_name()
        .and_then(|name| name.to_str())
        .expect("image source has UTF-8 file name");
    assert!(FORMATS.into_iter().any(|f| f.file_name() == name));
    dir.join(name)
}
fn golden_image(repo: &Repo, generation: u32) -> PathBuf {
    image_path(&repo.golden_gen_dir(generation))
}
fn clone_image(repo: &Repo, name: &str) -> PathBuf { image_path(&repo.clone_dir(name)) }
fn pool_image(repo: &Repo, slot: u32) -> PathBuf { image_path(&repo.pool_slot_dir(slot)) }
fn probe_asif_support() -> bool {
    let mut command = Command::new("diskutil");
    command.args(["image", "create", "blank", "--help"]).env("LANG", "C").env("LC_ALL", "C");
    let Ok(out) = run_command(command, "probe diskutil ASIF support", command_timeout()) else {
        return false;
    };
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    help_mentions_asif(&text)
}
fn choose_image_format() -> Res<MacosImageFormat> {
    let Some(raw) = std::env::var_os(MACOS_IMAGE_ENV) else {
        return Ok(select_image_format(None, probe_asif_support()));
    };
    let text = raw.to_str().ok_or_else(|| format!("{MACOS_IMAGE_ENV} must be valid UTF-8"))?;
    let requested = parse_image_request(Some(text))?;
    if requested == Some(MacosImageFormat::Sparse) {
        return Ok(MacosImageFormat::Sparse);
    }
    Ok(select_image_format(requested, probe_asif_support()))
}
fn create_image(path: &Path, format: MacosImageFormat, size: &str) -> Res<()> {
    assert!(path.is_absolute());
    assert!(!size.is_empty());
    ensure!(!path.exists(), "image already exists: {}", path.display());
    match format {
        MacosImageFormat::Asif => {
            run("diskutil", &asif_create_args(path, size), "create golden ASIF image")?;
            let d = path.display();
            ensure!(path.is_file(), "diskutil reported success but ASIF image is missing: {d}");
        }
        MacosImageFormat::Sparse => {
            let mut args = os_args("create -type SPARSE -fs APFS -size");
            args.extend([os(size), os("-volname"), os("supertree"), path.as_os_str().to_owned()]);
            run("hdiutil", &args, "create golden image")?;
        }
    }
    Ok(())
}
fn asif_create_args(path: &Path, size: &str) -> Vec<OsString> {
    assert!(path.is_absolute());
    assert!(!size.is_empty());
    let mut args = os_args("image create blank --fs APFS --format ASIF --size");
    args.extend([os(size), os("--volumeName"), os("supertree"), path.as_os_str().to_owned()]);
    args
}
fn asif_attach_args(image: &Path, mount: &Path) -> Vec<OsString> {
    assert!(image.is_absolute());
    assert!(mount.is_absolute());
    let mut args = os_args("image attach --nobrowse --mountPoint");
    args.extend([mount.as_os_str().to_owned(), image.as_os_str().to_owned()]);
    args
}
fn detach_args(mount: &Path, force: bool) -> Vec<OsString> {
    assert!(mount.is_absolute());
    let mut args = os_args("detach");
    args.extend(force.then(|| os("-force")));
    args.push(mount.as_os_str().to_owned());
    args
}
fn clone_image_file(source: &Path, target: &Path) -> Res<()> {
    assert!(source.is_absolute());
    assert!(target.is_absolute());
    ensure!(target.symlink_metadata().is_err(), "clone target exists: {}", target.display());
    ensure!(source.is_file(), "image is missing: {}", source.display());
    let source_c = CString::new(source.as_os_str().as_bytes())
        .map_err(|_| format!("path contains NUL: {}", source.display()))?;
    let target_c = CString::new(target.as_os_str().as_bytes())
        .map_err(|_| format!("path contains NUL: {}", target.display()))?;
    let (from, to) = (source.display(), target.display());
    let rc = unsafe { clonefile(source_c.as_ptr(), target_c.as_ptr(), 0) };
    ensure!(rc == 0, "clonefile {from} -> {to}: {}", io::Error::last_os_error());
    Ok(())
}
fn managed_mount_root() -> PathBuf { std::env::temp_dir().join("supertree-mounts") }

fn managed_mount_target(m: &Path) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    m.hash(&mut hasher);
    managed_mount_root().join(format!("{}-{:016x}", now_id(), hasher.finish()))
}

fn mounted_link_target(m: &Path) -> Option<PathBuf> {
    let meta = fs::symlink_metadata(m).ok()?;
    if !meta.file_type().is_symlink() {
        return None;
    }
    let target = fs::read_link(m).ok()?;
    let absolute = if target.is_absolute() { target } else { m.parent()?.join(target) };
    let root = fs::canonicalize(managed_mount_root()).ok()?;
    let resolved = fs::canonicalize(&absolute).ok()?;
    (resolved.parent() == Some(root.as_path())).then_some(resolved)
}

fn remove_mount_path(m: &Path) -> Res<()> {
    assert!(m.is_absolute());
    if is_mounted(m) {
        return fail(format!("refusing to remove mounted path: {}", m.display()));
    }
    let path = m.to_path_buf();
    let Ok(meta) = path.symlink_metadata() else { return Ok(()) };
    if meta.file_type().is_symlink() {
        if let Some(target) = mounted_link_target(&path)
            && target.exists()
        {
            ensure!(
                !is_mounted(&target),
                "refusing to remove mounted target: {}",
                target.display()
            );
            fs::remove_dir_all(&target)
                .map_err(|e| format!("remove mount target {}: {e}", target.display()))?;
        }
        return remove_file_if(&path);
    }
    if meta.is_dir() { remove_tree_if(&path) } else { remove_file_if(&path) }
}

fn attach_sparse_with_symlink_mount(img: &Path, m: &Path) -> Res<String> {
    assert!(img.is_absolute());
    assert!(m.is_absolute());
    let target = managed_mount_target(m);
    if let Some(parent) = m.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create mount parent {}: {e}", parent.display()))?;
    }
    if let Ok(meta) = m.symlink_metadata() {
        if meta.file_type().is_symlink() {
            remove_mount_path(m)?;
        } else {
            fs::remove_dir(m).map_err(|e| format!("replace mount point {}: {e}", m.display()))?;
        }
    }
    if target.exists() {
        fs::remove_dir_all(&target)
            .map_err(|e| format!("clear mount target {}: {e}", target.display()))?;
    }
    fs::create_dir_all(&target)
        .map_err(|e| format!("create mount target {}: {e}", target.display()))?;
    if let Err(error) = std::os::unix::fs::symlink(&target, m) {
        let _ = fs::remove_dir_all(&target);
        return fail(format!("link mount point {}: {error}", m.display()));
    }
    let mut args = os_args("attach -nobrowse -noautoopen -noverify -mountpoint");
    args.extend([m.as_os_str().to_owned(), img.as_os_str().to_owned()]);
    match run("hdiutil", &args, "attach image") {
        Ok(output) => Ok(output),
        Err(error) => {
            let _ = remove_mount_path(m);
            Err(error)
        }
    }
}

const ATTACH_ATTEMPTS_MAX: u32 = 6;
fn attach(img: &Path, m: &Path) -> Res<()> {
    assert!(img.is_absolute());
    assert!(m.is_absolute());
    ensure!(!is_mounted(m), "already mounted: {}", m.display());
    prepare_mountpoint(m)?;
    let format = image_format_of(img)?;
    for attempt in 1..=ATTACH_ATTEMPTS_MAX {
        let result = match format {
            MacosImageFormat::Sparse => {
                let mut args = os_args("attach -nobrowse -noautoopen -noverify -mountpoint");
                args.extend([m.as_os_str().to_owned(), img.as_os_str().to_owned()]);
                match run("hdiutil", &args, "attach image") {
                    Ok(output) => Ok(output),
                    Err(_) if !is_mounted(m) => attach_sparse_with_symlink_mount(img, m),
                    Err(error) => Err(error),
                }
            }
            MacosImageFormat::Asif => {
                run("diskutil", &asif_attach_args(img, m), "attach ASIF image")
            }
        };
        let error = match result {
            Ok(output) => {
                let (id, md) = (img.display(), m.display());
                ensure!(
                    is_mounted(m),
                    "attached {id} but nothing is mounted at {md}: {}",
                    output.trim()
                );
                return Ok(());
            }
            Err(error) => error,
        };
        if is_mounted(m) {
            return Ok(());
        }
        if attempt == ATTACH_ATTEMPTS_MAX {
            return Err(error);
        }
        std::thread::sleep(std::time::Duration::from_millis(50 * u64::from(attempt)));
    }
    fail("attach image failed")
}
fn prepare_mountpoint(m: &Path) -> Res<()> {
    assert!(m.is_absolute());
    if fs::symlink_metadata(m).is_ok_and(|meta| meta.file_type().is_symlink()) {
        remove_mount_path(m)?;
    }
    if !m.exists() {
        return fs::create_dir_all(m)
            .map_err(|e| format!("create mount point {}: {e}", m.display()));
    }
    ensure!(m.is_dir(), "mount point is not a directory: {}", m.display());
    let mut it = fs::read_dir(m).map_err(|e| format!("read mount point {}: {e}", m.display()))?;
    ensure!(it.next().is_none(), "mount point is not empty: {}", m.display());
    Ok(())
}
fn detach(mount: &Path, force: bool) -> Res<()> {
    assert!(mount.is_absolute());
    if !is_mounted(mount) {
        return Ok(());
    }
    let result = run("hdiutil", &detach_args(mount, force), &format!("detach {}", mount.display()));
    if let Err(error) = result {
        if is_mounted(mount) {
            return Err(error);
        }
        return Ok(());
    }
    ensure!(!is_mounted(mount), "still mounted after detach: {}", mount.display());
    Ok(())
}
fn is_mounted(path: &Path) -> bool {
    assert!(path.is_absolute());
    let Ok(resolved) = fs::canonicalize(path) else { return false };
    let Ok(meta) = fs::metadata(&resolved) else { return false };
    let Some(parent) = resolved.parent() else { return false };
    let Ok(parent_meta) = fs::metadata(parent) else { return false };
    meta.is_dir() && meta.dev() != parent_meta.dev()
}
fn flush_mount(mount: &Path) -> Res<()> {
    assert!(mount.is_absolute());
    let dir = fs::File::open(mount).map_err(|e| format!("open {}: {e}", mount.display()))?;
    let rc = unsafe { fcntl(dir.as_raw_fd(), F_FULLFSYNC, 0) };
    ensure!(rc == 0, "flush {}: {}", mount.display(), io::Error::last_os_error());
    Ok(())
}
fn write_never_index(mount: &Path) -> Res<()> {
    assert!(mount.is_absolute());
    let path = mount.join(".metadata_never_index");
    fs::write(&path, b"").map_err(|e| format!("write {}: {e}", path.display()))
}
fn activate(a: &Path, m: &Path) -> Res<()> { attach(a, m).and_then(|()| write_never_index(m)) }
fn release_mount(m: &Path, f: bool) -> Res<()> {
    if is_mounted(m) {
        detach(m, f)?;
    }
    if !is_mounted(m) && m.symlink_metadata().is_ok() {
        remove_mount_path(m)?;
    }
    Ok(())
}
fn detach_and_clear(m: &Path, f: bool) -> Res<()> {
    if is_mounted(m) {
        detach(m, f)?;
    }
    ensure!(!is_mounted(m), "mount is still attached: {}", m.display());
    remove_mount_path(m)
}

impl Backend for MacBackend {
    fn name(&self) -> &'static str { "macos-apfs" }
    fn prepare_volume(&self, _repo: &Repo, _config: &Config) -> Res<()> { Ok(()) }
    fn ensure_volume(&self, _repo: &Repo) -> Res<()> { Ok(()) }
    fn volume_available(&self, _repo: &Repo) -> bool { true }
    fn teardown_volume(&self, _repo: &Repo) -> Res<()> { Ok(()) }
    fn golden_begin(&self, repo: &Repo, cfg: &Config, g: u32, fresh: bool) -> Res<GoldenStart> {
        assert!(g >= 1);
        let mount = golden_mount(repo);
        release_mount(&mount, true)?;
        let previous_image =
            (g > 1 && !fresh).then(|| existing_image_in(&repo.golden_gen_dir(g - 1))).flatten();
        let format = match &previous_image {
            Some(previous) => image_format_of(previous)?,
            None => choose_image_format()?,
        };
        let image = repo.golden_gen_dir(g).join(format.file_name());
        if let Some(previous) = &previous_image {
            clone_image_file(previous, &image)?;
        } else {
            create_image(&image, format, &cfg.image_size)?;
        }
        let derived = previous_image.is_some();
        activate(&image, &mount)?;
        Ok(GoldenStart { root: mount, derived })
    }
    fn golden_seal(&self, r: &Repo, _g: u32) -> Res<()> {
        detach_and_clear(&golden_mount(r), false)
    }
    fn golden_discard(&self, r: &Repo, _g: u32) -> Res<()> { release_mount(&golden_mount(r), true) }
    fn golden_destroy(&self, _repo: &Repo, _generation: u32) -> Res<()> { Ok(()) }
    fn golden_cleanup_all(&self, r: &Repo) -> Res<()> { release_mount(&golden_mount(r), true) }
    fn clone_create_cold(&self, repo: &Repo, g: u32, name: &str, _target: &Path) -> Res<()> {
        let source = golden_image(repo, g);
        let target = sibling_image_path(&repo.clone_dir(name), &source);
        clone_image_file(&source, &target)
    }
    fn clone_activate(&self, r: &Repo, n: &str, m: &Path) -> Res<()> {
        activate(&clone_image(r, n), m)
    }
    fn clone_mount(&self, r: &Repo, n: &str, m: &Path) -> Res<()> {
        let _ = (!is_mounted(m)).then(|| activate(&clone_image(r, n), m)).transpose()?;
        Ok(())
    }
    fn clone_attached(&self, _r: &Repo, _n: &str, m: &Path) -> bool { is_mounted(m) }
    fn clone_abort(&self, _r: &Repo, _n: &str, m: &Path, f: bool) -> Res<()> {
        detach_and_clear(m, f)
    }
    fn clone_relocate(&self, _repo: &Repo, f: &Path, t: &Path) -> Res<()> {
        fs::rename(f, t).map_err(|e| format!("move {} to {}: {e}", f.display(), t.display()))
    }
    fn trash_settle(&self, _r: &Repo, h: &Path, f: bool) -> Res<()> { detach_and_clear(h, f) }
    fn trash_restore(&self, r: &Repo, n: &str, mount: &Path, hidden: &Path, _f: bool) -> Res<()> {
        release_mount(hidden, true)?;
        Backend::clone_mount(self, r, n, mount)
    }
    fn trash_delete(&self, _r: &Repo, h: &Path, f: bool) -> Res<()> { detach_and_clear(h, f) }
    fn clone_fork(&self, r: &Repo, source: &str, sm: &Path, target: &str, _tm: &Path) -> Res<()> {
        ensure!(
            is_mounted(sm),
            "source clone `{source}` is not mounted; run `supertree mount {source}` first"
        );
        flush_mount(sm)?;
        let source_image = clone_image(r, source);
        let target_image = sibling_image_path(&r.clone_dir(target), &source_image);
        clone_image_file(&source_image, &target_image)
    }
    fn pool_create(&self, r: &Repo, golden: &GoldenMeta, slot: u32, m: &Path) -> Res<()> {
        assert!(slot >= 1);
        let source = golden_image(r, golden.generation);
        let image = sibling_image_path(&r.pool_slot_dir(slot), &source);
        clone_image_file(&source, &image)?;
        activate(&image, m)
    }
    fn pool_slot_live(&self, r: &Repo, s: u32, m: &Path) -> bool {
        pool_image(r, s).is_file() && is_mounted(m)
    }
    fn pool_claim(&self, r: &Repo, s: u32, n: &str, m: &Path) -> Res<bool> {
        let slot_image = pool_image(r, s);
        let target_image = sibling_image_path(&r.clone_dir(n), &slot_image);
        fs::rename(&slot_image, &target_image).map_err(|e| format!("claim pool image: {e}"))?;
        let ok = fs::rename(r.clone_root.join(format!("{POOL_PREFIX}{s}")), m).is_ok();
        let _ = (!ok).then(|| fs::rename(&target_image, &slot_image));
        Ok(ok)
    }
    fn pool_cleanup(&self, _r: &Repo, _s: u32, m: &Path) -> Res<()> { detach_and_clear(m, true) }
    fn checkpoint_create(&self, r: &Repo, name: &str, m: &Path, dir: &Path, _id: &str) -> Res<()> {
        ensure!(is_mounted(m), "clone `{name}` is not mounted");
        flush_mount(m)?;
        let source = clone_image(r, name);
        let target = sibling_image_path(dir, &source);
        clone_image_file(&source, &target)
    }
    fn checkpoint_restore(
        &self,
        r: &Repo,
        n: &str,
        m: &Path,
        d: &Path,
        _: &str,
        f: bool,
    ) -> Res<()> {
        let saved = existing_image_in(d)
            .ok_or_else(|| format!("checkpoint image is missing: {}", d.display()))?;
        let live = sibling_image_path(&r.clone_dir(n), &saved);
        let _ = is_mounted(m).then(|| detach(m, f)).transpose()?;
        let aside = live.with_file_name(format!("image.rewinding-{}", now_id()));
        fs::rename(&live, &aside).map_err(|e| format!("move current image aside: {e}"))?;
        let swapped = clone_image_file(&saved, &live).and_then(|()| attach(&live, m));
        if let Err(error) = swapped {
            let _ = is_mounted(m).then(|| detach(m, true));
            let _ = fs::remove_file(&live);
            let _ = fs::rename(&aside, &live);
            let _ = attach(&live, m);
            return Err(error);
        }
        let _ = fs::remove_file(&aside);
        Ok(())
    }
    fn checkpoint_delete(&self, _r: &Repo, _n: &str, d: &Path, _id: &str) -> Res<()> {
        assert!(d.is_absolute());
        FORMATS.into_iter().try_for_each(|f| remove_file_if(&d.join(f.file_name())))?;
        Ok(())
    }
    fn checkpoint_cleanup_clone(&self, _repo: &Repo, _name: &str) -> Res<()> { Ok(()) }
    fn checkpoint_cleanup_all(&self, _repo: &Repo) -> Res<()> { Ok(()) }
    fn clone_bytes(&self, r: &Repo, n: &str, _m: &Path) -> u64 {
        fs::metadata(clone_image(r, n)).map_or(0, |m| m.blocks().saturating_mul(512))
    }
    fn cleanup_pool_strays(&self, r: &Repo) -> Res<()> {
        for path in read_paths_opt(&r.clone_root)? {
            if !path.file_name().is_some_and(|n| n.to_string_lossy().starts_with(POOL_PREFIX)) {
                continue;
            }
            if is_mounted(&path) {
                detach(&path, true)?;
            }
            if !is_mounted(&path) && path.symlink_metadata().is_ok() {
                remove_mount_path(&path)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[OsString]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn managed_mount_paths_round_trip_through_a_symlink() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let link =
            std::env::temp_dir().join(format!("supertree-link-{}-{nanos}", std::process::id()));
        let target = managed_mount_target(&link);
        fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let resolved = fs::canonicalize(&target).unwrap();
        assert_eq!(mounted_link_target(&link).as_deref(), Some(resolved.as_path()));
        remove_mount_path(&link).unwrap();
        assert!(link.symlink_metadata().is_err());
        assert!(!target.exists());
        assert_eq!(mounted_link_target(Path::new("/tmp/not-a-link")), None);
    }

    #[test]
    fn managed_mount_links_reject_paths_outside_the_root() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let root = managed_mount_root();
        fs::create_dir_all(&root).unwrap();
        let victim =
            std::env::temp_dir().join(format!("supertree-victim-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&victim).unwrap();
        let link =
            std::env::temp_dir().join(format!("supertree-escape-{}-{nanos}", std::process::id()));
        let escaped = root.join("..").join(victim.file_name().unwrap());
        std::os::unix::fs::symlink(&escaped, &link).unwrap();
        assert_eq!(mounted_link_target(&link), None);
        remove_mount_path(&link).unwrap();
        assert!(link.symlink_metadata().is_err());
        assert!(victim.is_dir());
        fs::remove_dir_all(&victim).unwrap();
    }

    #[test]
    fn prepare_mountpoint_clears_stale_managed_links() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let link =
            std::env::temp_dir().join(format!("supertree-stale-{}-{nanos}", std::process::id()));
        let target = managed_mount_target(&link);
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join(".metadata_never_index"), b"").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        prepare_mountpoint(&link).unwrap();
        assert!(link.symlink_metadata().unwrap().file_type().is_dir());
        assert!(!target.exists());
        fs::remove_dir(&link).unwrap();
        let dangling =
            std::env::temp_dir().join(format!("supertree-dangling-{}-{nanos}", std::process::id()));
        let missing = managed_mount_root().join(format!("missing-{}-{nanos}", std::process::id()));
        std::os::unix::fs::symlink(&missing, &dangling).unwrap();
        prepare_mountpoint(&dangling).unwrap();
        assert!(dangling.symlink_metadata().unwrap().file_type().is_dir());
        fs::remove_dir(&dangling).unwrap();
    }

    #[test]
    fn macos_image_command_arguments_are_stable() {
        let image = Path::new("/tmp/repo/image.asif");
        let mount = Path::new("/tmp/repo/mnt");
        assert_eq!(
            strings(&asif_create_args(image, "300G")),
            vec![
                "image",
                "create",
                "blank",
                "--fs",
                "APFS",
                "--format",
                "ASIF",
                "--size",
                "300G",
                "--volumeName",
                "supertree",
                "/tmp/repo/image.asif",
            ]
        );
        assert_eq!(
            strings(&asif_attach_args(image, mount)),
            vec![
                "image",
                "attach",
                "--nobrowse",
                "--mountPoint",
                "/tmp/repo/mnt",
                "/tmp/repo/image.asif",
            ]
        );
        assert_eq!(strings(&detach_args(mount, false)), vec!["detach", "/tmp/repo/mnt"]);
        assert_eq!(strings(&detach_args(mount, true)), vec!["detach", "-force", "/tmp/repo/mnt"]);
    }

    #[test]
    fn image_helpers_track_asif_and_sparse_names() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir()
            .join(format!("supertree-macos-image-{}-{nanos}", std::process::id()));
        let asif_dir = root.join("asif");
        let sparse_dir = root.join("sparse");
        let empty_dir = root.join("empty");
        fs::create_dir_all(&asif_dir).unwrap();
        fs::create_dir_all(&sparse_dir).unwrap();
        fs::create_dir_all(&empty_dir).unwrap();
        let asif = asif_dir.join("image.asif");
        let sparse = sparse_dir.join("image.sparseimage");
        fs::write(&asif, b"asif").unwrap();
        fs::write(&sparse, b"sparse").unwrap();
        assert_eq!(existing_image_in(&asif_dir), Some(asif.clone()));
        assert_eq!(existing_image_in(&sparse_dir), Some(sparse.clone()));
        assert_eq!(existing_image_in(&empty_dir), None);
        assert_eq!(image_path(&empty_dir), empty_dir.join("image.sparseimage"));
        assert_eq!(image_format_of(&asif).unwrap(), MacosImageFormat::Asif);
        assert_eq!(image_format_of(&sparse).unwrap(), MacosImageFormat::Sparse);
        assert_eq!(sibling_image_path(&empty_dir, &asif), empty_dir.join("image.asif"));
        fs::remove_dir_all(&root).unwrap();
    }
}
