use std::ffi::{CString, OsString, c_char};
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use supertree_core::backend::{Backend, GoldenStart};
use supertree_core::model::{Config, GoldenMeta};
use supertree_core::repo::Repo;
use supertree_core::util::{Res, command_timeout, fail, now_id, run_command};

const IMAGE_FILE: &str = "image.sparseimage";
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

fn golden_image(repo: &Repo, generation: u32) -> PathBuf {
    repo.golden_gen_dir(generation).join(IMAGE_FILE)
}

fn clone_image(repo: &Repo, name: &str) -> PathBuf {
    repo.clone_dir(name).join(IMAGE_FILE)
}

fn pool_image(repo: &Repo, slot: u32) -> PathBuf {
    repo.pool_slot_dir(slot).join(IMAGE_FILE)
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
    let args = vec![
        os("attach"),
        os("-nobrowse"),
        os("-noautoopen"),
        os("-noverify"),
        os("-mountpoint"),
        mount.as_os_str().to_owned(),
        image.as_os_str().to_owned(),
    ];
    let output = run("hdiutil", &args, "attach image")?;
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
    let mut args = vec![os("detach")];
    if force {
        args.push(os("-force"));
    }
    args.push(mount.as_os_str().to_owned());
    run("hdiutil", &args, &format!("detach {}", mount.display()))?;
    if is_mounted(mount) {
        return fail(format!("still mounted after detach: {}", mount.display()));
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
        let image = golden_image(repo, generation);
        let previous = generation > 1 && !fresh && golden_image(repo, generation - 1).is_file();
        let derived = previous && generation > 1;
        if derived {
            clone_image_file(&golden_image(repo, generation - 1), &image)?;
        } else {
            create_sparse_image(&image, &config.image_size)?;
        }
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
        clone_image_file(
            &golden_image(repo, golden_generation),
            &clone_image(repo, name),
        )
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
        clone_image_file(
            &clone_image(repo, source_name),
            &clone_image(repo, target_name),
        )
    }

    fn pool_create(
        &self,
        repo: &Repo,
        golden: &GoldenMeta,
        slot: u32,
        slot_mount: &Path,
    ) -> Res<()> {
        assert!(slot >= 1);
        let image = pool_image(repo, slot);
        clone_image_file(&golden_image(repo, golden.generation), &image)?;
        attach(&image, slot_mount)?;
        write_never_index(slot_mount)
    }

    fn pool_slot_live(&self, repo: &Repo, slot: u32, slot_mount: &Path) -> bool {
        pool_image(repo, slot).is_file() && is_mounted(slot_mount)
    }

    fn pool_claim(&self, repo: &Repo, slot: u32, name: &str, target_mount: &Path) -> Res<bool> {
        let slot_image = pool_image(repo, slot);
        let target_image = clone_image(repo, name);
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
        clone_image_file(&clone_image(repo, name), &checkpoint_dir.join(IMAGE_FILE))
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
        let live = clone_image(repo, name);
        let saved = checkpoint_dir.join(IMAGE_FILE);
        if !saved.is_file() {
            return fail(format!("checkpoint image is missing: {}", saved.display()));
        }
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
        let image = checkpoint_dir.join(IMAGE_FILE);
        match fs::remove_file(&image) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => fail(format!("remove {}: {e}", image.display())),
        }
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
