use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use supertree_core::clone;
use supertree_core::hooks::{self, HookClone};
use supertree_core::repo::Repo;
use supertree_core::util::{Res, fail, write_atomic};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    Project,
    User,
}

impl Scope {
    fn label(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::User => "user",
        }
    }
}

struct Options {
    scope: Scope,
    target: String,
}

fn parse_options(args: &[String]) -> Res<Options> {
    let mut scope = Scope::Project;
    let mut target = "claude".to_string();
    let mut index = 0usize;
    while index < args.len() {
        let arg = &args[index];
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (arg.as_str(), None),
        };
        match flag {
            "--scope" | "--target" => {
                let value = match inline {
                    Some(value) => value,
                    None => {
                        index += 1;
                        args.get(index)
                            .map(String::as_str)
                            .ok_or_else(|| format!("{flag} needs a value"))?
                    }
                };
                if value.is_empty() {
                    return fail(format!("{flag} needs a value"));
                }
                if flag == "--scope" {
                    scope = match value {
                        "project" => Scope::Project,
                        "user" => Scope::User,
                        other => {
                            return fail(format!(
                                "invalid hook scope `{other}`; expected project or user"
                            ));
                        }
                    };
                } else {
                    if value != "claude" {
                        return fail(format!(
                            "unsupported hook target `{value}`; only `claude` is supported"
                        ));
                    }
                    target = value.to_string();
                }
            }
            _ => {
                return fail(format!(
                    "unknown option `{arg}`; usage: supertree hooks <install|status|uninstall> [--target claude] [--scope project|user]"
                ));
            }
        }
        index += 1;
    }
    assert!(target == "claude");
    assert!(matches!(scope, Scope::Project | Scope::User));
    Ok(Options { scope, target })
}

fn target_paths(scope: Scope) -> Res<(PathBuf, PathBuf)> {
    let base = match scope {
        Scope::Project => {
            let repo = Repo::discover()?;
            repo.main_root.join(".claude")
        }
        Scope::User => {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .ok_or_else(|| "HOME is not set".to_string())?;
            if !home.is_absolute() {
                return fail("HOME must be an absolute path");
            }
            home.join(".claude")
        }
    };
    let script = base.join("hooks").join("supertree-context.sh");
    let settings = match scope {
        Scope::Project => base.join("settings.local.json"),
        Scope::User => base.join("settings.json"),
    };
    assert!(script.is_absolute());
    assert!(settings.is_absolute());
    Ok((script, settings))
}

fn expected_contents(script_path: &Path) -> Res<(String, String)> {
    assert!(script_path.is_absolute());
    let exe = std::env::current_exe().map_err(|error| format!("current executable: {error}"))?;
    let script = hooks::render_claude_hook_script(&exe)?;
    let settings = hooks::render_claude_settings(script_path)?;
    Ok((script, settings))
}

fn read_optional(path: &Path) -> Res<Option<Vec<u8>>> {
    assert!(path.is_absolute());
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => fail(format!("read {}: {error}", path.display())),
    }
}

fn matches(existing: &Option<Vec<u8>>, expected: &str) -> bool {
    existing
        .as_deref()
        .is_some_and(|bytes| bytes == expected.as_bytes())
}

pub fn context() -> Res<()> {
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(_) => return Ok(()),
    };
    let repo = match Repo::discover_in(&cwd) {
        Ok(repo) => repo,
        Err(_) => return Ok(()),
    };
    if !repo.current_path().is_file() || !repo.config_path().is_file() {
        return Ok(());
    }
    let generation = match repo.current_generation() {
        Ok(generation) => generation,
        Err(_) => return Ok(()),
    };
    let backend = crate::platform::backend();
    let infos = match clone::list(&repo, backend.as_ref()) {
        Ok(infos) => infos,
        Err(_) => return Ok(()),
    };
    let cwd_canonical = cwd.canonicalize().unwrap_or_else(|_| cwd.clone());
    let main_canonical = repo
        .main_root
        .canonicalize()
        .unwrap_or_else(|_| repo.main_root.clone());
    let mut current = if cwd_canonical.starts_with(&main_canonical) {
        "main checkout".to_string()
    } else {
        "outside repository".to_string()
    };
    for info in &infos {
        let path = PathBuf::from(&info.meta.path);
        let canonical = path.canonicalize().unwrap_or(path);
        if cwd_canonical.starts_with(&canonical) {
            current = format!("clone `{}` (branch `{}`)", info.meta.name, info.meta.branch);
            break;
        }
    }
    let clones: Vec<HookClone> = infos
        .iter()
        .map(|info| HookClone {
            name: info.meta.name.clone(),
            branch: info.meta.branch.clone(),
            mounted: info.mounted,
            path: info.meta.path.clone(),
        })
        .collect();
    let text = hooks::render_context(&repo.repo_name, generation, &current, &clones);
    if !text.is_empty() {
        println!("{text}");
    }
    Ok(())
}

pub fn install(args: &[String]) -> Res<()> {
    let options = parse_options(args)?;
    let (script_path, settings_path) = target_paths(options.scope)?;
    let (script_text, settings_text) = expected_contents(&script_path)?;
    let existing_script = read_optional(&script_path)?;
    let existing_settings = read_optional(&settings_path)?;
    let script_same = matches(&existing_script, &script_text);
    let settings_same = matches(&existing_settings, &settings_text);
    if script_same && settings_same {
        println!(
            "hook target {} ({}): already installed",
            options.target,
            options.scope.label()
        );
        println!("  script: {}", script_path.display());
        println!("  settings: {}", settings_path.display());
        return Ok(());
    }
    if existing_script.is_some() && !script_same {
        return fail(format!(
            "refusing to overwrite existing hook script {}; remove it or merge manually",
            script_path.display()
        ));
    }
    if existing_settings.is_some() && !settings_same {
        return fail(format!(
            "refusing to overwrite existing Claude settings {}; remove it or merge the SessionStart hook manually",
            settings_path.display()
        ));
    }
    let script_created = if !script_same {
        write_atomic(&script_path, script_text.as_bytes())?;
        if let Err(error) = fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)) {
            let _ = fs::remove_file(&script_path);
            return fail(format!("chmod {}: {error}", script_path.display()));
        }
        true
    } else {
        false
    };
    if !settings_same && let Err(error) = write_atomic(&settings_path, settings_text.as_bytes()) {
        if script_created {
            let _ = fs::remove_file(&script_path);
        }
        return Err(error);
    }
    println!(
        "hook target {} ({}): installed",
        options.target,
        options.scope.label()
    );
    println!("  script: {}", script_path.display());
    println!("  settings: {}", settings_path.display());
    Ok(())
}

pub fn status(args: &[String]) -> Res<()> {
    let options = parse_options(args)?;
    let (script_path, settings_path) = target_paths(options.scope)?;
    let (script_text, settings_text) = expected_contents(&script_path)?;
    let existing_script = read_optional(&script_path)?;
    let existing_settings = read_optional(&settings_path)?;
    let script_matches = existing_script
        .as_deref()
        .is_some_and(|bytes| bytes == script_text.as_bytes());
    let settings_matches = existing_settings
        .as_deref()
        .is_some_and(|bytes| bytes == settings_text.as_bytes());
    let state = match (
        existing_script.as_ref(),
        existing_settings.as_ref(),
        script_matches,
        settings_matches,
    ) {
        (None, None, _, _) => "not installed",
        (Some(_), Some(_), true, true) => "installed",
        (Some(_), None, true, _)
        | (None, Some(_), _, true)
        | (Some(_), Some(_), true, _)
        | (Some(_), Some(_), _, true) => "partial",
        _ => "modified",
    };
    println!(
        "hook target {} ({}): {state}",
        options.target,
        options.scope.label()
    );
    println!("  script: {}", script_path.display());
    println!("  settings: {}", settings_path.display());
    Ok(())
}

pub fn uninstall(args: &[String]) -> Res<()> {
    let options = parse_options(args)?;
    let (script_path, settings_path) = target_paths(options.scope)?;
    let (script_text, settings_text) = expected_contents(&script_path)?;
    let existing_script = read_optional(&script_path)?;
    let existing_settings = read_optional(&settings_path)?;
    if existing_script.is_none() && existing_settings.is_none() {
        println!(
            "hook target {} ({}): not installed",
            options.target,
            options.scope.label()
        );
        return Ok(());
    }
    if let Some(existing) = &existing_script
        && existing.as_slice() != script_text.as_bytes()
    {
        return fail(format!(
            "refusing to remove modified hook script {}",
            script_path.display()
        ));
    }
    if let Some(existing) = &existing_settings
        && existing.as_slice() != settings_text.as_bytes()
    {
        return fail(format!(
            "refusing to remove modified Claude settings {}",
            settings_path.display()
        ));
    }
    for path in [&script_path, &settings_path] {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return fail(format!("remove {}: {error}", path.display())),
        }
    }
    println!(
        "hook target {} ({}): removed",
        options.target,
        options.scope.label()
    );
    println!("  script: {}", script_path.display());
    println!("  settings: {}", settings_path.display());
    Ok(())
}
