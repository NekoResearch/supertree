use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::fs::symlink;
use std::path::Path;

use crate::model::WarmStep;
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

fn tool_available(name: &str) -> bool {
    assert!(!name.is_empty());
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        let Ok(metadata) = fs::metadata(&candidate) else {
            continue;
        };
        if metadata.is_file() && metadata.permissions().mode() & 0o111 != 0 {
            return true;
        }
    }
    false
}

pub fn detect_warm_steps(repo: &Repo) -> Vec<WarmStep> {
    detect_warm_steps_with(&repo.main_root, &tool_available)
}

pub fn detect_warm_steps_with(root: &Path, available: &dyn Fn(&str) -> bool) -> Vec<WarmStep> {
    assert!(root.is_absolute());
    let has = |name: &str| root.join(name).is_file();
    let package = has("package.json");
    let mut steps = Vec::new();
    if package && has("pnpm-lock.yaml") && available("pnpm") {
        steps.push(WarmStep::with_watch(
            "pnpm install --frozen-lockfile",
            &["package.json", "pnpm-lock.yaml"],
        ));
    } else if package && has("yarn.lock") && available("yarn") {
        steps.push(WarmStep::with_watch(
            "yarn install --frozen-lockfile",
            &["package.json", "yarn.lock"],
        ));
    } else if package && has("package-lock.json") && available("npm") {
        steps.push(WarmStep::with_watch(
            "npm ci",
            &["package.json", "package-lock.json"],
        ));
    } else if package && (has("bun.lock") || has("bun.lockb")) && available("bun") {
        steps.push(WarmStep::with_watch(
            "bun install --frozen-lockfile",
            &["package.json", "bun.lock"],
        ));
    }
    if has("uv.lock") && available("uv") {
        steps.push(WarmStep::with_watch(
            "uv sync --frozen",
            &["pyproject.toml", "uv.lock"],
        ));
    } else if has("poetry.lock") && available("poetry") {
        steps.push(WarmStep::with_watch(
            "poetry install",
            &["pyproject.toml", "poetry.lock"],
        ));
    }
    if has("Gemfile.lock") && available("bundle") {
        steps.push(WarmStep::with_watch(
            "bundle install",
            &["Gemfile", "Gemfile.lock"],
        ));
    }
    if has("go.mod") && has("go.sum") && available("go") {
        steps.push(WarmStep::with_watch(
            "go mod download",
            &["go.mod", "go.sum"],
        ));
    }
    if has("composer.lock") && available("composer") {
        steps.push(WarmStep::with_watch(
            "composer install --no-interaction",
            &["composer.json", "composer.lock"],
        ));
    }
    assert!(steps.len() <= 8);
    steps
}
