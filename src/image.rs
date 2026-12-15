use std::ffi::{CString, OsString, c_char};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;

use crate::util::{Res, fail};

unsafe extern "C" {
    fn clonefile(src: *const c_char, dst: *const c_char, flags: u32) -> i32;
}

fn os(text: &str) -> OsString {
    OsString::from(text)
}

fn run(program: &str, args: &[OsString], what: &str) -> Res<String> {
    assert!(!program.is_empty());
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("{what}: {e}"))?;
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

pub fn create_sparse_image(path: &Path, size: &str) -> Res<()> {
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

pub fn clone_image(source: &Path, target: &Path) -> Res<()> {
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

pub fn attach(image: &Path, mount: &Path) -> Res<()> {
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

pub fn detach(mount: &Path, force: bool) -> Res<()> {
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

pub fn is_mounted(path: &Path) -> bool {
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

pub fn write_never_index(mount: &Path) -> Res<()> {
    assert!(mount.is_absolute());
    let path = mount.join(".metadata_never_index");
    fs::write(&path, b"").map_err(|e| format!("write {}: {e}", path.display()))
}
