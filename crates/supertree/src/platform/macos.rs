use std::ffi::{CString, OsString, c_char};
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use supertree_core::backend::{Backend, GoldenStart};
use supertree_core::macos_image::{
    MACOS_IMAGE_ENV, MacosImageFormat, help_mentions_asif, parse_image_request, select_image_format,
};
use supertree_core::model::{Config, GoldenMeta};
use supertree_core::repo::Repo;
use supertree_core::util::{Res, command_timeout, fail, now_id, run_command};

const POOL_PREFIX: &str = ".supertree-pool-";

pub struct MacBackend;

unsafe extern "C" {
    fn clonefile(src: *const c_char, dst: *const c_char, flags: u32) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

const F_FULLFSYNC: i32 = 51;

fn os(text: &str) -> OsString {
    OsString::from(text)
}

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
    fail(format!(
        "{what}: {detail} (exit {})",
        output.status.code().unwrap_or(-1)
    ))
}

fn golden_mount(repo: &Repo) -> PathBuf {
    repo.state_dir.join("golden").join("mnt")
}

fn existing_image_in(dir: &Path) -> Option<PathBuf> {
    assert!(dir.is_absolute());
    for format in [MacosImageFormat::Asif, MacosImageFormat::Sparse] {
        let candidate = dir.join(format.file_name());
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn image_path(dir: &Path) -> PathBuf {
    assert!(dir.is_absolute());
    existing_image_in(dir).unwrap_or_else(|| dir.join(MacosImageFormat::Sparse.file_name()))
}

fn image_format_of(path: &Path) -> Res<MacosImageFormat> {
    assert!(path.is_absolute());
    match path.file_name().and_then(|name| name.to_str()) {
        Some(name) if name == MacosImageFormat::Asif.file_name() => Ok(MacosImageFormat::Asif),
        Some(name) if name == MacosImageFormat::Sparse.file_name() => Ok(MacosImageFormat::Sparse),
        _ => fail(format!(
            "unexpected mac image file name: {}",
            path.display()
        )),
    }
}

fn sibling_image_path(dir: &Path, source: &Path) -> PathBuf {
    assert!(dir.is_absolute());
    assert!(source.is_absolute());
    let name = source
        .file_name()
        .and_then(|name| name.to_str())
        .expect("image source has UTF-8 file name");
    assert!(
        name == MacosImageFormat::Asif.file_name() || name == MacosImageFormat::Sparse.file_name()
    );
    dir.join(name)
}

fn golden_image(repo: &Repo, generation: u32) -> PathBuf {
    image_path(&repo.golden_gen_dir(generation))
}

fn clone_image(repo: &Repo, name: &str) -> PathBuf {
    image_path(&repo.clone_dir(name))
}

fn pool_image(repo: &Repo, slot: u32) -> PathBuf {
    image_path(&repo.pool_slot_dir(slot))
}

fn probe_asif_support() -> bool {
    let mut command = Command::new("diskutil");
    command.args(["image", "create", "blank", "--help"]);
    command.env("LANG", "C").env("LC_ALL", "C");
    let Ok(output) = run_command(command, "probe diskutil ASIF support", command_timeout()) else {
        return false;
    };
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    help_mentions_asif(&text)
}

fn choose_image_format() -> Res<MacosImageFormat> {
    let requested = match std::env::var_os(MACOS_IMAGE_ENV) {
        Some(raw) => {
            let text = raw
                .to_str()
                .ok_or_else(|| format!("{MACOS_IMAGE_ENV} must be valid UTF-8"))?;
            parse_image_request(Some(text))?
        }
        None => None,
    };
    if requested == Some(MacosImageFormat::Sparse) {
        return Ok(MacosImageFormat::Sparse);
    }
    let supported = probe_asif_support();
    Ok(select_image_format(requested, supported))
}

fn create_sparse_image(path: &Path, size: &str) -> Res<()> {
    assert!(path.is_absolute());
    assert!(!size.is_empty());
    if path.exists() {
        return fail(format!("image already exists: {}", path.display()));
    }
    let args = vec![
        os("create"),
        os("-type"),
        os("SPARSE"),
        os("-fs"),
        os("APFS"),
        os("-size"),
        os(size),
        os("-volname"),
        os("supertree"),
        path.as_os_str().to_owned(),
    ];
    run("hdiutil", &args, "create golden image").map(|_| ())
}

fn asif_create_args(path: &Path, size: &str) -> Vec<OsString> {
    assert!(path.is_absolute());
    assert!(!size.is_empty());
    vec![
        os("image"),
        os("create"),
        os("blank"),
        os("--fs"),
        os("APFS"),
        os("--format"),
        os("ASIF"),
        os("--size"),
        os(size),
        os("--volumeName"),
        os("supertree"),
        path.as_os_str().to_owned(),
    ]
}

fn asif_attach_args(image: &Path, mount: &Path) -> Vec<OsString> {
    assert!(image.is_absolute());
    assert!(mount.is_absolute());
    vec![
        os("image"),
        os("attach"),
        os("--nobrowse"),
        os("--mountPoint"),
        mount.as_os_str().to_owned(),
        image.as_os_str().to_owned(),
    ]
}

fn eject_args(mount: &Path, force: bool) -> Vec<OsString> {
    assert!(mount.is_absolute());
    let mut args = vec![os("eject")];
    if force {
        args.push(os("force"));
    }
    args.push(mount.as_os_str().to_owned());
    args
}

fn create_asif_image(path: &Path, size: &str) -> Res<()> {
    assert!(path.is_absolute());
    assert!(!size.is_empty());
    if path.exists() {
        return fail(format!("image already exists: {}", path.display()));
    }
    let args = asif_create_args(path, size);
    run("diskutil", &args, "create golden ASIF image")?;
    if !path.is_file() {
        return fail(format!(
            "diskutil reported success but ASIF image is missing: {}",
            path.display()
        ));
    }
    Ok(())
}

fn clone_image_file(source: &Path, target: &Path) -> Res<()> {
    assert!(source.is_absolute());
    assert!(target.is_absolute());
    if target.symlink_metadata().is_ok() {
        return fail(format!("clone target exists: {}", target.display()));
    }
    if !source.is_file() {
        return fail(format!("image is missing: {}", source.display()));
    }
    let source_c = CString::new(source.as_os_str().as_bytes())
        .map_err(|_| format!("path contains NUL: {}", source.display()))?;
    let target_c = CString::new(target.as_os_str().as_bytes())
        .map_err(|_| format!("path contains NUL: {}", target.display()))?;
    let rc = unsafe { clonefile(source_c.as_ptr(), target_c.as_ptr(), 0) };
    if rc != 0 {
        return Err(format!(
            "clonefile {} -> {}: {}",
            source.display(),
            target.display(),
            io::Error::last_os_error()
        ));
    }
    Ok(())
}

fn attach(image: &Path, mount: &Path) -> Res<()> {
    assert!(image.is_absolute());
    assert!(mount.is_absolute());
    if is_mounted(mount) {
        return fail(format!("already mounted: {}", mount.display()));
    }
    prepare_mountpoint(mount)?;
    let output = match image_format_of(image)? {
        MacosImageFormat::Sparse => {
            let args = vec![
                os("attach"),
                os("-nobrowse"),
                os("-noautoopen"),
                os("-noverify"),
                os("-mountpoint"),
                mount.as_os_str().to_owned(),
                image.as_os_str().to_owned(),
            ];
            run("hdiutil", &args, "attach image")?
        }
        MacosImageFormat::Asif => {
            let args = asif_attach_args(image, mount);
            run("diskutil", &args, "attach ASIF image")?
        }
    };
    if !is_mounted(mount) {
        return fail(format!(
            "attached {} but nothing is mounted at {}: {}",
            image.display(),
            mount.display(),
            output.trim()
        ));
    }
    Ok(())
}

fn prepare_mountpoint(mount: &Path) -> Res<()> {
    assert!(mount.is_absolute());
    if mount.exists() {
        if !mount.is_dir() {
            return fail(format!(
                "mount point is not a directory: {}",
                mount.display()
            ));
        }
        let mut entries = fs::read_dir(mount)
            .map_err(|e| format!("read mount point {}: {e}", mount.display()))?;
        if entries.next().is_some() {
            return fail(format!("mount point is not empty: {}", mount.display()));
        }
        return Ok(());
    }
    fs::create_dir_all(mount).map_err(|e| format!("create mount point {}: {e}", mount.display()))
}

fn detach(mount: &Path, force: bool) -> Res<()> {
    assert!(mount.is_absolute());
    if !is_mounted(mount) {
        return Ok(());
    }
    let args = eject_args(mount, force);
    run("diskutil", &args, &format!("eject {}", mount.display()))?;
    if is_mounted(mount) {
        return fail(format!("still mounted after eject: {}", mount.display()));
    }
    Ok(())
}

fn is_mounted(path: &Path) -> bool {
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

fn flush_mount(mount: &Path) -> Res<()> {
    assert!(mount.is_absolute());
    let dir = fs::File::open(mount).map_err(|e| format!("open {}: {e}", mount.display()))?;
    let rc = unsafe { fcntl(dir.as_raw_fd(), F_FULLFSYNC, 0) };
    if rc != 0 {
        return Err(format!(
            "flush {}: {}",
            mount.display(),
            io::Error::last_os_error()
        ));
    }
    Ok(())
}

fn write_never_index(mount: &Path) -> Res<()> {
    assert!(mount.is_absolute());
    let path = mount.join(".metadata_never_index");
    fs::write(&path, b"").map_err(|e| format!("write {}: {e}", path.display()))
}

fn detach_and_clear(mount: &Path, force: bool) -> Res<()> {
    if is_mounted(mount) {
        detach(mount, force)?;
    }
    if is_mounted(mount) {
        return fail(format!("mount is still attached: {}", mount.display()));
    }
    if mount.exists() {
        fs::remove_dir_all(mount)
            .map_err(|e| format!("remove mount point {}: {e}", mount.display()))?;
    }
    Ok(())
}

impl Backend for MacBackend {
    fn name(&self) -> &'static str {
        "macos-apfs"
    }

    fn prepare_volume(&self, _repo: &Repo, _config: &Config) -> Res<()> {
        Ok(())
    }

    fn ensure_volume(&self, _repo: &Repo) -> Res<()> {
        Ok(())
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
        config: &Config,
        generation: u32,
        fresh: bool,
    ) -> Res<GoldenStart> {
        assert!(generation >= 1);
        let mount = golden_mount(repo);
        if is_mounted(&mount) {
            detach(&mount, true)?;
        }
        if mount.exists() {
            fs::remove_dir_all(&mount).map_err(|e| format!("remove {}: {e}", mount.display()))?;
        }
        let previous_image = if generation > 1 && !fresh {
            existing_image_in(&repo.golden_gen_dir(generation - 1))
        } else {
            None
        };
        let format = match &previous_image {
            Some(previous) => image_format_of(previous)?,
            None => choose_image_format()?,
        };
        let image = repo.golden_gen_dir(generation).join(format.file_name());
        if let Some(previous) = &previous_image {
            clone_image_file(previous, &image)?;
        } else if format == MacosImageFormat::Asif {
            create_asif_image(&image, &config.image_size)?;
        } else {
            create_sparse_image(&image, &config.image_size)?;
        }
        let derived = previous_image.is_some();
        attach(&image, &mount)?;
        write_never_index(&mount)?;
        Ok(GoldenStart {
            root: mount,
            derived,
        })
    }

    fn golden_seal(&self, repo: &Repo, _generation: u32) -> Res<()> {
        let mount = golden_mount(repo);
        detach(&mount, false)?;
        if mount.exists() {
            fs::remove_dir(&mount).map_err(|e| format!("remove {}: {e}", mount.display()))?;
        }
        Ok(())
    }

    fn golden_discard(&self, repo: &Repo, _generation: u32) -> Res<()> {
        let mount = golden_mount(repo);
        if is_mounted(&mount) {
            detach(&mount, true)?;
        }
        if !is_mounted(&mount) && mount.exists() {
            fs::remove_dir_all(&mount).map_err(|e| format!("remove {}: {e}", mount.display()))?;
        }
        Ok(())
    }

    fn golden_destroy(&self, _repo: &Repo, _generation: u32) -> Res<()> {
        Ok(())
    }

    fn golden_cleanup_all(&self, repo: &Repo) -> Res<()> {
        let mount = golden_mount(repo);
        if is_mounted(&mount) {
            detach(&mount, true)?;
        }
        if !is_mounted(&mount) && mount.exists() {
            fs::remove_dir_all(&mount).map_err(|e| format!("remove {}: {e}", mount.display()))?;
        }
        Ok(())
    }

    fn clone_create_cold(
        &self,
        repo: &Repo,
        golden_generation: u32,
        name: &str,
        _target_mount: &Path,
    ) -> Res<()> {
        let source = golden_image(repo, golden_generation);
        let target = sibling_image_path(&repo.clone_dir(name), &source);
        clone_image_file(&source, &target)
    }

    fn clone_activate(&self, repo: &Repo, name: &str, target_mount: &Path) -> Res<()> {
        attach(&clone_image(repo, name), target_mount)?;
        write_never_index(target_mount)
    }

    fn clone_mount(&self, repo: &Repo, name: &str, target_mount: &Path) -> Res<()> {
        if is_mounted(target_mount) {
            return Ok(());
        }
        attach(&clone_image(repo, name), target_mount)?;
        write_never_index(target_mount)
    }

    fn clone_attached(&self, _repo: &Repo, _name: &str, target_mount: &Path) -> bool {
        is_mounted(target_mount)
    }

    fn clone_abort(&self, _repo: &Repo, _name: &str, target_mount: &Path, force: bool) -> Res<()> {
        detach_and_clear(target_mount, force)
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

    fn trash_settle(&self, _repo: &Repo, hidden_mount: &Path, force: bool) -> Res<()> {
        detach_and_clear(hidden_mount, force)
    }

    fn trash_restore(
        &self,
        repo: &Repo,
        name: &str,
        mount: &Path,
        hidden_mount: &Path,
        _force: bool,
    ) -> Res<()> {
        if is_mounted(hidden_mount) {
            detach(hidden_mount, true)?;
        }
        if !is_mounted(hidden_mount) && hidden_mount.exists() {
            fs::remove_dir_all(hidden_mount)
                .map_err(|e| format!("remove {}: {e}", hidden_mount.display()))?;
        }
        Backend::clone_mount(self, repo, name, mount)
    }

    fn trash_delete(&self, _repo: &Repo, hidden_mount: &Path, force: bool) -> Res<()> {
        detach_and_clear(hidden_mount, force)
    }

    fn clone_fork(
        &self,
        repo: &Repo,
        source_name: &str,
        source_mount: &Path,
        target_name: &str,
        _target_mount: &Path,
    ) -> Res<()> {
        if !is_mounted(source_mount) {
            return fail(format!(
                "source clone `{source_name}` is not mounted; run `supertree mount {source_name}` first"
            ));
        }
        flush_mount(source_mount)?;
        let source_image = clone_image(repo, source_name);
        let target_image = sibling_image_path(&repo.clone_dir(target_name), &source_image);
        clone_image_file(&source_image, &target_image)
    }

    fn pool_create(
        &self,
        repo: &Repo,
        golden: &GoldenMeta,
        slot: u32,
        slot_mount: &Path,
    ) -> Res<()> {
        assert!(slot >= 1);
        let source = golden_image(repo, golden.generation);
        let image = sibling_image_path(&repo.pool_slot_dir(slot), &source);
        clone_image_file(&source, &image)?;
        attach(&image, slot_mount)?;
        write_never_index(slot_mount)
    }

    fn pool_slot_live(&self, repo: &Repo, slot: u32, slot_mount: &Path) -> bool {
        pool_image(repo, slot).is_file() && is_mounted(slot_mount)
    }

    fn pool_claim(&self, repo: &Repo, slot: u32, name: &str, target_mount: &Path) -> Res<bool> {
        let slot_image = pool_image(repo, slot);
        let target_image = sibling_image_path(&repo.clone_dir(name), &slot_image);
        if let Err(e) = fs::rename(&slot_image, &target_image) {
            return fail(format!("claim pool image: {e}"));
        }
        match fs::rename(
            repo.clone_root.join(format!("{POOL_PREFIX}{slot}")),
            target_mount,
        ) {
            Ok(()) => Ok(true),
            Err(_) => {
                let _ = fs::rename(&target_image, &slot_image);
                Ok(false)
            }
        }
    }

    fn pool_cleanup(&self, _repo: &Repo, _slot: u32, slot_mount: &Path) -> Res<()> {
        detach_and_clear(slot_mount, true)
    }

    fn checkpoint_create(
        &self,
        repo: &Repo,
        name: &str,
        clone_mount: &Path,
        checkpoint_dir: &Path,
        _id: &str,
    ) -> Res<()> {
        if !is_mounted(clone_mount) {
            return fail(format!("clone `{name}` is not mounted"));
        }
        flush_mount(clone_mount)?;
        let source = clone_image(repo, name);
        let target = sibling_image_path(checkpoint_dir, &source);
        clone_image_file(&source, &target)
    }

    fn checkpoint_restore(
        &self,
        repo: &Repo,
        name: &str,
        clone_mount: &Path,
        checkpoint_dir: &Path,
        _id: &str,
        force: bool,
    ) -> Res<()> {
        let saved = existing_image_in(checkpoint_dir)
            .ok_or_else(|| format!("checkpoint image is missing: {}", checkpoint_dir.display()))?;
        let live = sibling_image_path(&repo.clone_dir(name), &saved);
        if is_mounted(clone_mount) {
            detach(clone_mount, force)?;
        }
        let aside = live.with_file_name(format!("image.rewinding-{}", now_id()));
        fs::rename(&live, &aside).map_err(|e| format!("move current image aside: {e}"))?;
        let swapped = clone_image_file(&saved, &live).and_then(|()| attach(&live, clone_mount));
        if let Err(error) = swapped {
            if is_mounted(clone_mount) {
                let _ = detach(clone_mount, true);
            }
            let _ = fs::remove_file(&live);
            let _ = fs::rename(&aside, &live);
            let _ = attach(&live, clone_mount);
            return Err(error);
        }
        let _ = fs::remove_file(&aside);
        Ok(())
    }

    fn checkpoint_delete(
        &self,
        _repo: &Repo,
        _name: &str,
        checkpoint_dir: &Path,
        _id: &str,
    ) -> Res<()> {
        assert!(checkpoint_dir.is_absolute());
        for format in [MacosImageFormat::Asif, MacosImageFormat::Sparse] {
            let image = checkpoint_dir.join(format.file_name());
            match fs::remove_file(&image) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return fail(format!("remove {}: {e}", image.display())),
            }
        }
        Ok(())
    }

    fn checkpoint_cleanup_clone(&self, _repo: &Repo, _name: &str) -> Res<()> {
        Ok(())
    }

    fn checkpoint_cleanup_all(&self, _repo: &Repo) -> Res<()> {
        Ok(())
    }

    fn clone_bytes(&self, repo: &Repo, name: &str, _mount: &Path) -> u64 {
        fs::metadata(clone_image(repo, name))
            .map(|metadata| metadata.blocks().saturating_mul(512))
            .unwrap_or(0)
    }

    fn cleanup_pool_strays(&self, repo: &Repo) -> Res<()> {
        let entries = match fs::read_dir(&repo.clone_root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return fail(format!("read {}: {e}", repo.clone_root.display())),
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with(POOL_PREFIX) {
                continue;
            }
            let path = entry.path();
            if is_mounted(&path) {
                detach(&path, true)?;
            }
            if !is_mounted(&path) && path.exists() {
                fs::remove_dir_all(&path)
                    .map_err(|e| format!("remove pool mount {}: {e}", path.display()))?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[OsString]) -> Vec<String> {
        args.iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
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
        assert_eq!(
            strings(&eject_args(mount, false)),
            vec!["eject", "/tmp/repo/mnt"]
        );
        assert_eq!(
            strings(&eject_args(mount, true)),
            vec!["eject", "force", "/tmp/repo/mnt"]
        );
    }

    #[test]
    fn image_helpers_track_asif_and_sparse_names() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "supertree-macos-image-{}-{nanos}",
            std::process::id()
        ));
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
        assert_eq!(
            sibling_image_path(&empty_dir, &asif),
            empty_dir.join("image.asif")
        );
        fs::remove_dir_all(&root).unwrap();
    }
}
