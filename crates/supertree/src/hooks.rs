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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    Claude,
    Opencode,
}

impl Target {
    fn label(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Opencode => "opencode",
        }
    }
}

struct Options {
    scope: Scope,
    target: Target,
}

struct HookFiles {
    primary: PathBuf,
    primary_label: &'static str,
    primary_mode: u32,
    settings: Option<PathBuf>,
}

fn parse_options(args: &[String]) -> Res<Options> {
    let mut scope = Scope::Project;
    let mut target = Target::Claude;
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
                    target = match value {
                        "claude" => Target::Claude,
                        "opencode" => Target::Opencode,
                        other => {
                            return fail(format!(
                                "unsupported hook target `{other}`; expected claude or opencode"
                            ));
                        }
                    };
                }
            }
            _ => {
                return fail(format!(
                    "unknown option `{arg}`; usage: supertree hooks <install|status|uninstall> [--target claude|opencode] [--scope project|user]"
                ));
            }
        }
        index += 1;
    }
    assert!(matches!(target, Target::Claude | Target::Opencode));
    assert!(matches!(scope, Scope::Project | Scope::User));
    Ok(Options { scope, target })
}

fn absolute_env_path(name: &str) -> Res<Option<PathBuf>> {
    assert!(!name.is_empty());
    let Some(value) = std::env::var_os(name) else {
        return Ok(None);
    };
    let path = PathBuf::from(value);
    if path.as_os_str().is_empty() {
        return Ok(None);
    }
    if !path.is_absolute() {
        return fail(format!("{name} must be an absolute path"));
    }
    Ok(Some(path))
}

fn home_dir() -> Res<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is not set".to_string())?;
    if !home.is_absolute() {
        return fail("HOME must be an absolute path");
    }
    Ok(home)
}

fn opencode_config_dir() -> Res<PathBuf> {
    if let Some(path) = absolute_env_path("OPENCODE_CONFIG_DIR")? {
        return Ok(path);
    }
    if let Some(path) = absolute_env_path("XDG_CONFIG_HOME")? {
        return Ok(path.join("opencode"));
    }
    Ok(home_dir()?.join(".config").join("opencode"))
}

fn target_files(scope: Scope, target: Target) -> Res<HookFiles> {
    match target {
        Target::Claude => {
            let base = match scope {
                Scope::Project => Repo::discover()?.main_root.join(".claude"),
                Scope::User => home_dir()?.join(".claude"),
            };
            let script = base.join("hooks").join("supertree-context.sh");
            let settings = match scope {
                Scope::Project => base.join("settings.local.json"),
                Scope::User => base.join("settings.json"),
            };
            assert!(script.is_absolute());
            assert!(settings.is_absolute());
            Ok(HookFiles {
                primary: script,
                primary_label: "script",
                primary_mode: 0o755,
                settings: Some(settings),
            })
        }
        Target::Opencode => {
            let base = match scope {
                Scope::Project => Repo::discover()?.main_root.join(".opencode"),
                Scope::User => opencode_config_dir()?,
            };
            let plugin = base.join("plugins").join("supertree.js");
            assert!(plugin.is_absolute());
            Ok(HookFiles {
                primary: plugin,
                primary_label: "plugin",
                primary_mode: 0o644,
                settings: None,
            })
        }
    }
}

fn expected_contents(target: Target, files: &HookFiles) -> Res<(String, Option<String>)> {
    assert!(files.primary.is_absolute());
    let exe = std::env::current_exe().map_err(|error| format!("current executable: {error}"))?;
    match target {
        Target::Claude => {
            let script = hooks::render_claude_hook_script(&exe)?;
            let settings = hooks::render_claude_settings(&files.primary)?;
            Ok((script, Some(settings)))
        }
        Target::Opencode => Ok((hooks::render_opencode_plugin(&exe)?, None)),
    }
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

fn print_paths(files: &HookFiles) {
    println!("  {}: {}", files.primary_label, files.primary.display());
    if let Some(settings) = &files.settings {
        println!("  settings: {}", settings.display());
    }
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
    let files = target_files(options.scope, options.target)?;
    let (primary_text, settings_text) = expected_contents(options.target, &files)?;
    let existing_primary = read_optional(&files.primary)?;
    let existing_settings = match &files.settings {
        Some(path) => read_optional(path)?,
        None => None,
    };
    let primary_same = matches(&existing_primary, &primary_text);
    let settings_same = match &settings_text {
        Some(text) => matches(&existing_settings, text),
        None => true,
    };
    if primary_same && settings_same {
        println!(
            "hook target {} ({}): already installed",
            options.target.label(),
            options.scope.label()
        );
        print_paths(&files);
        return Ok(());
    }
    if existing_primary.is_some() && !primary_same {
        return fail(format!(
            "refusing to overwrite existing {} hook {}; remove it or merge manually",
            options.target.label(),
            files.primary.display()
        ));
    }
    if let (Some(settings_path), Some(_)) = (&files.settings, &existing_settings)
        && !settings_same
    {
        return fail(format!(
            "refusing to overwrite existing Claude settings {}; remove it or merge the SessionStart hook manually",
            settings_path.display()
        ));
    }
    let primary_created = if !primary_same {
        write_atomic(&files.primary, primary_text.as_bytes())?;
        if let Err(error) = fs::set_permissions(
            &files.primary,
            fs::Permissions::from_mode(files.primary_mode),
        ) {
            let _ = fs::remove_file(&files.primary);
            return fail(format!("chmod {}: {error}", files.primary.display()));
        }
        true
    } else {
        false
    };
    if let (Some(settings_path), Some(text)) = (&files.settings, &settings_text)
        && !settings_same
        && let Err(error) = write_atomic(settings_path, text.as_bytes())
    {
        if primary_created {
            let _ = fs::remove_file(&files.primary);
        }
        return Err(error);
    }
    println!(
        "hook target {} ({}): installed",
        options.target.label(),
        options.scope.label()
    );
    print_paths(&files);
    Ok(())
}

pub fn status(args: &[String]) -> Res<()> {
    let options = parse_options(args)?;
    let files = target_files(options.scope, options.target)?;
    let (primary_text, settings_text) = expected_contents(options.target, &files)?;
    let existing_primary = read_optional(&files.primary)?;
    let existing_settings = match &files.settings {
        Some(path) => read_optional(path)?,
        None => None,
    };
    let primary_present = existing_primary.is_some();
    let settings_present = existing_settings.is_some();
    let primary_matches = matches(&existing_primary, &primary_text);
    let settings_matches = match &settings_text {
        Some(text) => matches(&existing_settings, text),
        None => true,
    };
    let installed = primary_present
        && primary_matches
        && (files.settings.is_none() || (settings_present && settings_matches));
    let all_absent = !primary_present && (files.settings.is_none() || !settings_present);
    let any_mismatch = (primary_present && !primary_matches)
        || (settings_present && files.settings.is_some() && !settings_matches);
    let state = if installed {
        "installed"
    } else if all_absent {
        "not installed"
    } else if any_mismatch {
        "modified"
    } else {
        "partial"
    };
    println!(
        "hook target {} ({}): {state}",
        options.target.label(),
        options.scope.label()
    );
    print_paths(&files);
    Ok(())
}

pub fn uninstall(args: &[String]) -> Res<()> {
    let options = parse_options(args)?;
    let files = target_files(options.scope, options.target)?;
    let (primary_text, settings_text) = expected_contents(options.target, &files)?;
    let existing_primary = read_optional(&files.primary)?;
    let existing_settings = match &files.settings {
        Some(path) => read_optional(path)?,
        None => None,
    };
    if existing_primary.is_none() && existing_settings.is_none() {
        println!(
            "hook target {} ({}): not installed",
            options.target.label(),
            options.scope.label()
        );
        return Ok(());
    }
    if let Some(existing) = &existing_primary
        && existing.as_slice() != primary_text.as_bytes()
    {
        return fail(format!(
            "refusing to remove modified {} hook {}",
            options.target.label(),
            files.primary.display()
        ));
    }
    if let (Some(settings_path), Some(text), Some(existing)) =
        (&files.settings, &settings_text, &existing_settings)
        && existing.as_slice() != text.as_bytes()
    {
        return fail(format!(
            "refusing to remove modified Claude settings {}",
            settings_path.display()
        ));
    }
    let mut paths = vec![files.primary.clone()];
    if let Some(settings) = &files.settings {
        paths.push(settings.clone());
    }
    for path in &paths {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return fail(format!("remove {}: {error}", path.display())),
        }
    }
    println!(
        "hook target {} ({}): removed",
        options.target.label(),
        options.scope.label()
    );
    print_paths(&files);
    Ok(())
}
