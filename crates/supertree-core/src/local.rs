use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, FileType};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use crate::model::{COPY_PATH_DEPTH_MAX, WarmStep};
use crate::repo::Repo;
use crate::util::{Res, ensure_parent, fail};

pub const COPY_ENTRIES_MAX: u32 = 4096;
pub const COPY_MATCHES_MAX: usize = 1024;
const COPY_EXPANSION_MAX: u32 = 65_536;
const GIT_DIR: &str = ".git";

fn has_wildcard(segment: &str) -> bool {
    assert!(!segment.is_empty());
    segment.contains('*') || segment.contains('?')
}

fn glob_match(pattern: &str, name: &str) -> bool {
    assert!(!pattern.is_empty());
    assert!(!name.is_empty());
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let mut p = 0usize;
    let mut n = 0usize;
    let mut star: Option<usize> = None;
    let mut retry = 0usize;
    while n < name.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == name[n]) {
            p += 1;
            n += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            p += 1;
            retry = n;
        } else if let Some(star_pos) = star {
            retry += 1;
            assert!(retry <= name.len());
            n = retry;
            p = star_pos + 1;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

fn read_sorted_entries(dir: &Path, cap: usize) -> Res<Vec<(OsString, FileType)>> {
    assert!(dir.is_absolute());
    assert!(cap > 0);
    let entries = fs::read_dir(dir).map_err(|e| format!("read dir {}: {e}", dir.display()))?;
    let mut children = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("entry in {}: {e}", dir.display()))?;
        if children.len() >= cap {
            return fail(format!(
                "directory {} exceeds bound of {cap} entries",
                dir.display()
            ));
        }
        let file_type = entry
            .file_type()
            .map_err(|e| format!("type {}: {e}", entry.path().display()))?;
        children.push((entry.file_name(), file_type));
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));
    assert!(children.len() <= cap);
    Ok(children)
}

fn insert_match(matches: &mut BTreeSet<PathBuf>, candidate: PathBuf) -> Res<()> {
    assert!(candidate.is_absolute());
    assert!(matches.len() <= COPY_MATCHES_MAX);
    if matches.insert(candidate) && matches.len() > COPY_MATCHES_MAX {
        return fail(format!(
            "copy pattern matched more than {COPY_MATCHES_MAX} paths"
        ));
    }
    Ok(())
}

fn expand_glob(root: &Path, segments: &[&str]) -> Res<Vec<PathBuf>> {
    assert!(root.is_absolute());
    assert!(!segments.is_empty());
    assert!(segments.iter().any(|segment| has_wildcard(segment)));
    let mut matches = BTreeSet::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut scanned = 0u32;
    let mut states = 0u32;
    while let Some((base, index)) = stack.pop() {
        states = states.saturating_add(1);
        if states > COPY_EXPANSION_MAX {
            return fail(format!(
                "copy pattern expansion exceeded bound of {COPY_EXPANSION_MAX} states"
            ));
        }
        if index >= segments.len() {
            insert_match(&mut matches, base)?;
            continue;
        }
        let segment = segments[index];
        assert!(!segment.is_empty());
        if segment == "**" {
            if index + 1 == segments.len() {
                insert_match(&mut matches, base)?;
                continue;
            }
            stack.push((base.clone(), index + 1));
            let children = read_sorted_entries(&base, COPY_EXPANSION_MAX as usize)?;
            scanned = scanned.saturating_add(children.len() as u32);
            if scanned > COPY_EXPANSION_MAX {
                return fail(format!(
                    "copy pattern expansion exceeded bound of {COPY_EXPANSION_MAX} entries"
                ));
            }
            for (name, kind) in children {
                if name == OsStr::new(GIT_DIR) {
                    continue;
                }
                if kind.is_dir() {
                    stack.push((base.join(name), index));
                }
            }
        } else if has_wildcard(segment) {
            let children = read_sorted_entries(&base, COPY_EXPANSION_MAX as usize)?;
            scanned = scanned.saturating_add(children.len() as u32);
            if scanned > COPY_EXPANSION_MAX {
                return fail(format!(
                    "copy pattern expansion exceeded bound of {COPY_EXPANSION_MAX} entries"
                ));
            }
            for (name, kind) in children {
                if name == OsStr::new(GIT_DIR) {
                    continue;
                }
                let Some(name_text) = name.to_str() else {
                    continue;
                };
                if !glob_match(segment, name_text) {
                    continue;
                }
                let candidate = base.join(name);
                if index + 1 == segments.len() {
                    insert_match(&mut matches, candidate)?;
                } else if kind.is_dir() {
                    stack.push((candidate, index + 1));
                }
            }
        } else {
            let candidate = base.join(segment);
            match fs::symlink_metadata(&candidate) {
                Ok(meta) => {
                    if index + 1 == segments.len() {
                        insert_match(&mut matches, candidate)?;
                    } else if meta.is_dir() {
                        stack.push((candidate, index + 1));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return fail(format!("inspect {}: {e}", candidate.display())),
            }
        }
    }
    assert!(matches.len() <= COPY_MATCHES_MAX);
    Ok(matches.into_iter().collect())
}

fn resolve_sources(root: &Path, pattern: &str) -> Res<Vec<PathBuf>> {
    assert!(root.is_absolute());
    assert!(!pattern.is_empty());
    let segments: Vec<&str> = pattern.split('/').collect();
    assert!(!segments.is_empty());
    if segments.iter().any(|segment| has_wildcard(segment)) {
        return expand_glob(root, &segments);
    }
    let source = root.join(pattern);
    match fs::symlink_metadata(&source) {
        Ok(_) => Ok(vec![source]),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => fail(format!("inspect {}: {e}", source.display())),
    }
}

fn copy_source_tree(source: &Path, target: &Path, copied: &mut u32) -> Res<()> {
    assert!(source.is_absolute());
    assert!(target.is_absolute());
    assert!(*copied <= COPY_ENTRIES_MAX);
    let mut stack = vec![(source.to_path_buf(), target.to_path_buf(), 0u32)];
    while let Some((from, to, depth)) = stack.pop() {
        if depth > COPY_PATH_DEPTH_MAX {
            return fail(format!(
                "copy path exceeds depth bound of {COPY_PATH_DEPTH_MAX}: {}",
                from.display()
            ));
        }
        if *copied >= COPY_ENTRIES_MAX {
            return fail(format!("copy exceeded bound of {COPY_ENTRIES_MAX} entries"));
        }
        *copied += 1;
        let meta = match fs::symlink_metadata(&from) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return fail(format!("inspect {}: {e}", from.display())),
        };
        if meta.file_type().is_symlink() {
            ensure_parent(&to)?;
            let link =
                fs::read_link(&from).map_err(|e| format!("readlink {}: {e}", from.display()))?;
            if to.symlink_metadata().is_ok() {
                fs::remove_file(&to).map_err(|e| format!("remove {}: {e}", to.display()))?;
            }
            symlink(link, &to).map_err(|e| format!("symlink {}: {e}", to.display()))?;
        } else if meta.is_file() {
            ensure_parent(&to)?;
            if to.symlink_metadata().is_ok() {
                fs::remove_file(&to).map_err(|e| format!("remove {}: {e}", to.display()))?;
            }
            fs::copy(&from, &to)
                .map_err(|e| format!("copy {} -> {}: {e}", from.display(), to.display()))?;
        } else if meta.is_dir() {
            ensure_parent(&to)?;
            match fs::symlink_metadata(&to) {
                Ok(existing) if existing.is_dir() => {}
                Ok(_) => return fail(format!("copy target is not a directory: {}", to.display())),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    fs::create_dir(&to).map_err(|e| format!("create {}: {e}", to.display()))?;
                }
                Err(e) => return fail(format!("inspect {}: {e}", to.display())),
            }
            let children: Vec<(OsString, FileType)> =
                read_sorted_entries(&from, COPY_ENTRIES_MAX as usize)?
                    .into_iter()
                    .filter(|(name, _)| name != OsStr::new(GIT_DIR))
                    .collect();
            let known = (*copied as usize) + stack.len() + children.len();
            if known > COPY_ENTRIES_MAX as usize {
                return fail(format!("copy exceeded bound of {COPY_ENTRIES_MAX} entries"));
            }
            for (name, _) in children.into_iter().rev() {
                stack.push((from.join(&name), to.join(&name), depth + 1));
            }
        } else {
            return fail(format!(
                "copy path must be a file, symlink, or directory: {}",
                from.display()
            ));
        }
    }
    assert!(*copied <= COPY_ENTRIES_MAX);
    Ok(())
}

pub fn copy_local_files(repo: &Repo, copy_paths: &[String], destination: &Path) -> Res<()> {
    assert!(repo.main_root.is_absolute());
    assert!(destination.is_absolute());
    let mut copied = 0u32;
    for relative in copy_paths {
        let sources = resolve_sources(&repo.main_root, relative)?;
        let mut copied_dirs: Vec<PathBuf> = Vec::new();
        for source in sources {
            if copied_dirs
                .iter()
                .any(|directory| source.starts_with(directory))
            {
                continue;
            }
            let relative_source = source
                .strip_prefix(&repo.main_root)
                .map_err(|e| format!("copy source {} outside repository: {e}", source.display()))?;
            let target = destination.join(relative_source);
            assert!(target.is_absolute());
            copy_source_tree(&source, &target, &mut copied)?;
            if fs::symlink_metadata(&source).is_ok_and(|meta| meta.is_dir()) {
                copied_dirs.push(source);
            }
        }
    }
    assert!(copied <= COPY_ENTRIES_MAX);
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
