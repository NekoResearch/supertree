#[rustfmt::skip] use crate::{model::*, repo::Repo, util::*};
#[rustfmt::skip] use std::{collections::BTreeSet, ffi::{OsStr, OsString}, fs::{self, FileType}, os::unix::fs::{PermissionsExt, symlink}, path::{Path, PathBuf}};
pub const COPY_ENTRIES_MAX: u32 = 4096;
pub const COPY_MATCHES_MAX: usize = 1024;
const COPY_EXPANSION_MAX: u32 = 65_536;
const GIT_DIR: &str = ".git";
#[rustfmt::skip]
fn has_wildcard(segment: &str) -> bool {
    assert!(!segment.is_empty());
    segment.contains('*') || segment.contains('?')
}
#[rustfmt::skip]
fn glob_match(pattern: &str, name: &str) -> bool {
    assert!(!pattern.is_empty()); assert!(!name.is_empty());
    let (pat, text): (Vec<char>, Vec<char>) = (pattern.chars().collect(), name.chars().collect());
    let (mut p, mut n, mut star, mut retry) = (0usize, 0usize, None::<usize>, 0usize);
    while n < text.len() {
        if p < pat.len() && (pat[p] == '?' || pat[p] == text[n]) { (p, n) = (p + 1, n + 1); }
        else if p < pat.len() && pat[p] == '*' { (star, p, retry) = (Some(p), p + 1, n); }
        else if let Some(pos) = star { retry += 1; assert!(retry <= text.len()); (n, p) = (retry, pos + 1); }
        else { return false; }
    }
    while p < pat.len() && pat[p] == '*' { p += 1; }
    p == pat.len()
}
#[rustfmt::skip]
fn read_sorted_entries(dir: &Path, cap: usize) -> Res<Vec<(OsString, FileType)>> {
    assert!(dir.is_absolute()); assert!(cap > 0);
    let entries = fs::read_dir(dir).map_err(|e| format!("read dir {}: {e}", dir.display()))?;
    let mut children: Vec<_> = entries.enumerate().map(|(index, entry)| -> Res<_> {
        let entry = entry.map_err(|e| format!("entry in {}: {e}", dir.display()))?;
        crate::ensure!(index < cap, "directory {} exceeds bound of {cap} entries", dir.display());
        let kind = entry.file_type().map_err(|e| format!("type {}: {e}", entry.path().display()))?;
        Ok((entry.file_name(), kind))
    }).collect::<Res<Vec<_>>>()?;
    children.sort_by(|a, b| a.0.cmp(&b.0));
    assert!(children.len() <= cap);
    Ok(children)
}
#[rustfmt::skip]
fn bounded_entries(dir: &Path, scanned: &mut u32) -> Res<Vec<(OsString, FileType)>> {
    let children = read_sorted_entries(dir, COPY_EXPANSION_MAX as usize)?;
    *scanned = scanned.saturating_add(children.len() as u32);
    crate::ensure!(*scanned <= COPY_EXPANSION_MAX, "copy pattern expansion exceeded bound of {COPY_EXPANSION_MAX} entries");
    Ok(children)
}
#[rustfmt::skip]
fn insert_match(matches: &mut BTreeSet<PathBuf>, candidate: PathBuf) -> Res<()> {
    assert!(candidate.is_absolute()); assert!(matches.len() <= COPY_MATCHES_MAX);
    if matches.insert(candidate) && matches.len() > COPY_MATCHES_MAX { return fail(format!("copy pattern matched more than {COPY_MATCHES_MAX} paths")); }
    Ok(())
}
#[rustfmt::skip]
fn expand_glob(root: &Path, segments: &[&str]) -> Res<Vec<PathBuf>> {
    assert!(root.is_absolute() && !segments.is_empty() && segments.iter().any(|s| has_wildcard(s)));
    let mut matches = BTreeSet::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)]; let mut scanned = 0u32; let mut states = 0u32;
    while let Some((base, index)) = stack.pop() {
        states = states.saturating_add(1);
        crate::ensure!(states <= COPY_EXPANSION_MAX, "copy pattern expansion exceeded bound of {COPY_EXPANSION_MAX} states");
        if index >= segments.len() { insert_match(&mut matches, base)?; continue; }
        let segment = segments[index]; assert!(!segment.is_empty());
        let last = index + 1 == segments.len();
        if segment == "**" {
            if last { insert_match(&mut matches, base)?; continue; }
            stack.push((base.clone(), index + 1));
            for (name, kind) in bounded_entries(&base, &mut scanned)? {
                if kind.is_dir() && name != OsStr::new(GIT_DIR) { stack.push((base.join(name), index)); }
            }
        } else if has_wildcard(segment) {
            for (name, kind) in bounded_entries(&base, &mut scanned)? {
                if name != OsStr::new(GIT_DIR) && let Some(text) = name.to_str() && glob_match(segment, text) {
                    let candidate = base.join(name);
                    if last { insert_match(&mut matches, candidate)?; } else if kind.is_dir() { stack.push((candidate, index + 1)); }
                }
            }
        } else {
            let candidate = base.join(segment);
            match fs::symlink_metadata(&candidate) {
                Ok(_) if last => insert_match(&mut matches, candidate)?,
                Ok(meta) if meta.is_dir() => stack.push((candidate, index + 1)),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return fail(format!("inspect {}: {e}", candidate.display())),
            }
        }
    }
    assert!(matches.len() <= COPY_MATCHES_MAX);
    Ok(matches.into_iter().collect())
}
#[rustfmt::skip]
fn resolve_sources(root: &Path, pattern: &str) -> Res<Vec<PathBuf>> {
    assert!(root.is_absolute()); assert!(!pattern.is_empty());
    let segments: Vec<&str> = pattern.split('/').collect(); assert!(!segments.is_empty());
    if segments.iter().any(|s| has_wildcard(s)) { return expand_glob(root, &segments); }
    let source = root.join(pattern);
    match fs::symlink_metadata(&source) {
        Ok(_) => Ok(vec![source]),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => fail(format!("inspect {}: {e}", source.display())),
    }
}
#[rustfmt::skip]
fn copy_source_tree(source: &Path, target: &Path, copied: &mut u32) -> Res<()> {
    assert!(source.is_absolute()); assert!(target.is_absolute()); assert!(*copied <= COPY_ENTRIES_MAX);
    let mut stack = vec![(source.to_path_buf(), target.to_path_buf(), 0u32)];
    while let Some((s, t, d)) = stack.pop() {
        crate::ensure!(d <= COPY_PATH_DEPTH_MAX, "copy path exceeds depth bound of {COPY_PATH_DEPTH_MAX}: {}", s.display());
        crate::ensure!(*copied < COPY_ENTRIES_MAX, "copy exceeded bound of {COPY_ENTRIES_MAX} entries");
        *copied += 1;
        let meta = match fs::symlink_metadata(&s) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return fail(format!("inspect {}: {e}", s.display())),
        };
        if meta.is_symlink() {
            ensure_parent(&t)?;
            let link = fs::read_link(&s).map_err(|e| format!("readlink {}: {e}", s.display()))?;
            remove_file_if(&t)?;
            symlink(link, &t).map_err(|e| format!("symlink {}: {e}", t.display()))?;
        } else if meta.is_file() {
            ensure_parent(&t)?; remove_file_if(&t)?;
            fs::copy(&s, &t).map_err(|e| format!("copy {} -> {}: {e}", s.display(), t.display()))?;
        } else if meta.is_dir() {
            ensure_parent(&t)?;
            match fs::symlink_metadata(&t) {
                Ok(existing) if existing.is_dir() => {}
                Ok(_) => return fail(format!("copy target is not a directory: {}", t.display())),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => { fs::create_dir(&t).map_err(|e| format!("create {}: {e}", t.display()))?; }
                Err(e) => return fail(format!("inspect {}: {e}", t.display())),
            }
            let children: Vec<_> = read_sorted_entries(&s, COPY_ENTRIES_MAX as usize)?.into_iter().filter(|(name, _)| name != OsStr::new(GIT_DIR)).collect();
            let known = (*copied as usize) + stack.len() + children.len();
            crate::ensure!(known <= COPY_ENTRIES_MAX as usize, "copy exceeded bound of {COPY_ENTRIES_MAX} entries");
            for (name, _) in children.into_iter().rev() { stack.push((s.join(&name), t.join(&name), d + 1)); }
        } else {
            return fail(format!("copy path must be a file, symlink, or directory: {}", s.display()));
        }
    }
    assert!(*copied <= COPY_ENTRIES_MAX);
    Ok(())
}
#[rustfmt::skip]
pub fn copy_local_files(r: &Repo, paths: &[String], dest: &Path) -> Res<()> {
    assert!(r.main_root.is_absolute()); assert!(dest.is_absolute());
    let mut copied = 0u32;
    for rel in paths {
        let mut dirs: Vec<PathBuf> = Vec::new();
        for src in resolve_sources(&r.main_root, rel)? {
            if dirs.iter().any(|d| src.starts_with(d)) { continue; }
            let relative = src.strip_prefix(&r.main_root).map_err(|e| format!("copy source {} outside repository: {e}", src.display()))?;
            let target = dest.join(relative); assert!(target.is_absolute());
            copy_source_tree(&src, &target, &mut copied)?;
            let _ = fs::symlink_metadata(&src).is_ok_and(|m| m.is_dir()).then(|| dirs.push(src));
        }
    }
    assert!(copied <= COPY_ENTRIES_MAX);
    Ok(())
}
#[rustfmt::skip]
fn tool_available(n: &str) -> bool {
    assert!(!n.is_empty());
    std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|d| fs::metadata(d.join(n)).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)))
}
#[rustfmt::skip] pub fn detect_warm_steps(repo: &Repo) -> Vec<WarmStep> { detect_warm_steps_with(&repo.main_root, &tool_available) }
#[rustfmt::skip]
pub fn detect_warm_steps_with(root: &Path, available: &dyn Fn(&str) -> bool) -> Vec<WarmStep> {
    assert!(root.is_absolute());
    let has = |name: &str| root.join(name).is_file();
    let package = has("package.json");
    let mut steps = Vec::new();
    let mut add = |c: &str, w: &[&str]| steps.push(WarmStep::with_watch(c, w));
    if package && has("pnpm-lock.yaml") && available("pnpm") { add("pnpm install --frozen-lockfile", &["package.json", "pnpm-lock.yaml"]); }
    else if package && has("yarn.lock") && available("yarn") { add("yarn install --frozen-lockfile", &["package.json", "yarn.lock"]); }
    else if package && has("package-lock.json") && available("npm") { add("npm ci", &["package.json", "package-lock.json"]); }
    else if package && (has("bun.lock") || has("bun.lockb")) && available("bun") { add("bun install --frozen-lockfile", &["package.json", "bun.lock"]); }
    if has("uv.lock") && available("uv") { add("uv sync --frozen", &["pyproject.toml", "uv.lock"]); }
    else if has("poetry.lock") && available("poetry") { add("poetry install", &["pyproject.toml", "poetry.lock"]); }
    if has("Gemfile.lock") && available("bundle") { add("bundle install", &["Gemfile", "Gemfile.lock"]); }
    if has("go.mod") && has("go.sum") && available("go") { add("go mod download", &["go.mod", "go.sum"]); }
    if has("composer.lock") && available("composer") { add("composer install --no-interaction", &["composer.json", "composer.lock"]); }
    drop(add);
    assert!(steps.len() <= 8);
    steps
}
