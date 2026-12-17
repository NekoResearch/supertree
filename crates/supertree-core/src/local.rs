use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use crate::repo::Repo;
use crate::util::{Res, ensure_parent, fail};

pub fn copy_local_files(repo: &Repo, copy_paths: &[String], destination: &Path) -> Res<()> {
    assert!(repo.main_root.is_absolute());
    assert!(destination.is_absolute());
    for relative in copy_paths {
        let source = repo.main_root.join(relative);
        let target = destination.join(relative);
        let meta = match fs::symlink_metadata(&source) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return fail(format!("inspect {}: {e}", source.display())),
        };
        ensure_parent(&target)?;
        if meta.file_type().is_symlink() {
            let link = fs::read_link(&source)
                .map_err(|e| format!("readlink {}: {e}", source.display()))?;
            if target.symlink_metadata().is_ok() {
                fs::remove_file(&target)
                    .map_err(|e| format!("remove {}: {e}", target.display()))?;
            }
            symlink(link, &target).map_err(|e| format!("symlink {}: {e}", target.display()))?;
        } else if meta.is_file() {
            if target.symlink_metadata().is_ok() {
                fs::remove_file(&target)
                    .map_err(|e| format!("remove {}: {e}", target.display()))?;
            }
            fs::copy(&source, &target)
                .map_err(|e| format!("copy {} -> {}: {e}", source.display(), target.display()))?;
        } else {
            return fail(format!(
                "copy path must be a file or symlink: {}",
                source.display()
            ));
        }
    }
    Ok(())
}
