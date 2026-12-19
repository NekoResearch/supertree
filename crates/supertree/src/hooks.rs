#![cfg_attr(rustfmt, rustfmt::skip)]
use std::{fs, os::unix::fs::PermissionsExt, path::{Path, PathBuf}};
use supertree_core::{clone, ensure, hooks::{self, HookClone}, repo::Repo, util::{Res, fail, remove_file_if, write_atomic}};
const USAGE: &str = "usage: supertree hooks <install|status|uninstall> [--target claude|opencode] [--scope project|user]";
#[derive(Clone, Copy, Debug, PartialEq, Eq)] enum Scope { Project, User }
impl Scope {
    fn label(self) -> &'static str { if self == Self::Project { "project" } else { "user" } }
    fn parse(value: &str) -> Res<Self> { match value { "project" => Ok(Self::Project), "user" => Ok(Self::User), other => fail(format!("invalid hook scope `{other}`; expected project or user")) } }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)] enum Target { Claude, Opencode }
impl Target {
    fn label(self) -> &'static str { if self == Self::Claude { "claude" } else { "opencode" } }
    fn file_label(self) -> &'static str { if self == Self::Claude { "script" } else { "plugin" } }
    fn file_mode(self) -> u32 { if self == Self::Claude { 0o755 } else { 0o644 } }
    fn parse(value: &str) -> Res<Self> { match value { "claude" => Ok(Self::Claude), "opencode" => Ok(Self::Opencode), other => fail(format!("unsupported hook target `{other}`; expected claude or opencode")) } }
}
struct Options { scope: Scope, target: Target }
struct HookFiles { primary: PathBuf, settings: Option<PathBuf> }
fn parse_options(args: &[String]) -> Res<Options> {
    let mut options = Options { scope: Scope::Project, target: Target::Claude };
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let (flag, inline) = arg.split_once('=').map_or((arg.as_str(), None), |(f, v)| (f, Some(v)));
        let value = inline.or_else(|| iter.next().map(String::as_str));
        match flag {
            "--scope" | "--target" => {
                let value = value.ok_or_else(|| format!("{flag} needs a value"))?;
                ensure!(!value.is_empty(), "{flag} needs a value");
                if flag == "--scope" { options.scope = Scope::parse(value)?; } else { options.target = Target::parse(value)?; }
            }
            _ => return fail(format!("unknown option `{arg}`; {USAGE}")),
        }
    }
    assert!(matches!(options.target, Target::Claude | Target::Opencode)); assert!(matches!(options.scope, Scope::Project | Scope::User));
    Ok(options)
}
fn absolute_env_path(name: &str) -> Res<Option<PathBuf>> {
    assert!(!name.is_empty());
    let Some(value) = std::env::var_os(name) else { return Ok(None); };
    let path = PathBuf::from(value);
    if path.as_os_str().is_empty() { return Ok(None); }
    ensure!(path.is_absolute(), "{name} must be an absolute path");
    Ok(Some(path))
}
fn home_dir() -> Res<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?);
    ensure!(home.is_absolute(), "HOME must be an absolute path");
    Ok(home)
}
fn opencode_config_dir() -> Res<PathBuf> {
    if let Some(path) = absolute_env_path("OPENCODE_CONFIG_DIR")? { return Ok(path); }
    if let Some(path) = absolute_env_path("XDG_CONFIG_HOME")? { return Ok(path.join("opencode")); }
    Ok(home_dir()?.join(".config").join("opencode"))
}
fn target_files(scope: Scope, target: Target) -> Res<HookFiles> {
    match target {
        Target::Claude => {
            let base = match scope { Scope::Project => Repo::discover()?.main_root.join(".claude"), Scope::User => home_dir()?.join(".claude") };
            let script = base.join("hooks").join("supertree-context.sh");
            let settings = base.join(if scope == Scope::Project { "settings.local.json" } else { "settings.json" });
            assert!(script.is_absolute() && settings.is_absolute());
            Ok(HookFiles { primary: script, settings: Some(settings) })
        }
        Target::Opencode => {
            let base = match scope { Scope::Project => Repo::discover()?.main_root.join(".opencode"), Scope::User => opencode_config_dir()? };
            let plugin = base.join("plugins").join("supertree.js");
            assert!(plugin.is_absolute());
            Ok(HookFiles { primary: plugin, settings: None })
        }
    }
}
fn expected_contents(target: Target, files: &HookFiles) -> Res<(String, Option<String>)> {
    assert!(files.primary.is_absolute());
    let exe = std::env::current_exe().map_err(|error| format!("current executable: {error}"))?;
    match target {
        Target::Claude => Ok((hooks::render_claude_hook_script(&exe)?, Some(hooks::render_claude_settings(&files.primary)?))),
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
fn matches(existing: &Option<Vec<u8>>, expected: &str) -> bool { existing.as_deref() == Some(expected.as_bytes()) }
pub fn context() -> Res<()> {
    let Ok(cwd) = std::env::current_dir() else { return Ok(()) };
    let Ok(repo) = Repo::discover_in(&cwd) else { return Ok(()) };
    if !repo.current_path().is_file() || !repo.config_path().is_file() { return Ok(()); }
    let Ok(generation) = repo.current_generation() else { return Ok(()) };
    let backend = crate::platform::backend();
    let Ok(infos) = clone::list(&repo, backend.as_ref()) else { return Ok(()) };
    let cwd_canonical = cwd.canonicalize().unwrap_or_else(|_| cwd.clone());
    let main_canonical = repo.main_root.canonicalize().unwrap_or_else(|_| repo.main_root.clone());
    let mut current = if cwd_canonical.starts_with(&main_canonical) { "main checkout".to_string() } else { "outside repository".to_string() };
    for info in &infos {
        let path = PathBuf::from(&info.meta.path);
        if cwd_canonical.starts_with(path.canonicalize().unwrap_or(path)) { current = format!("clone `{}` (branch `{}`)", info.meta.name, info.meta.branch); break; }
    }
    let clones: Vec<HookClone> = infos.iter().map(|info| HookClone { name: info.meta.name.clone(), branch: info.meta.branch.clone(), mounted: info.mounted, path: info.meta.path.clone() }).collect();
    let text = hooks::render_context(&repo.repo_name, generation, &current, &clones);
    if !text.is_empty() { println!("{text}"); }
    Ok(())
}
struct State { options: Options, files: HookFiles, primary_text: String, settings_text: Option<String>, existing_primary: Option<Vec<u8>>, existing_settings: Option<Vec<u8>> }
impl State {
    fn load(args: &[String]) -> Res<Self> {
        let options = parse_options(args)?;
        let files = target_files(options.scope, options.target)?;
        let (primary_text, settings_text) = expected_contents(options.target, &files)?;
        let existing_primary = read_optional(&files.primary)?;
        let existing_settings = match &files.settings { Some(path) => read_optional(path)?, None => None };
        Ok(Self { options, files, primary_text, settings_text, existing_primary, existing_settings })
    }
    fn primary_same(&self) -> bool { matches(&self.existing_primary, &self.primary_text) }
    fn settings_same(&self) -> bool { self.settings_text.as_deref().is_none_or(|text| matches(&self.existing_settings, text)) }
    fn print(&self, state: &str) {
        println!("hook target {} ({}): {state}", self.options.target.label(), self.options.scope.label());
        println!("  {}: {}", self.options.target.file_label(), self.files.primary.display());
        if let Some(settings) = &self.files.settings { println!("  settings: {}", settings.display()); }
    }
}
pub fn install(args: &[String]) -> Res<()> {
    let state = State::load(args)?;
    let primary_same = state.primary_same();
    let settings_same = state.settings_same();
    if primary_same && settings_same { state.print("already installed"); return Ok(()); }
    ensure!(!(state.existing_primary.is_some() && !primary_same), "refusing to overwrite existing {} hook {}; remove it or merge manually", state.options.target.label(), state.files.primary.display());
    if let (Some(settings_path), Some(_)) = (&state.files.settings, &state.existing_settings) && !settings_same {
        return fail(format!("refusing to overwrite existing Claude settings {}; remove it or merge the SessionStart hook manually", settings_path.display()));
    }
    let primary_created = !primary_same;
    if primary_created {
        write_atomic(&state.files.primary, state.primary_text.as_bytes())?;
        if let Err(error) = fs::set_permissions(&state.files.primary, fs::Permissions::from_mode(state.options.target.file_mode())) {
            let _ = fs::remove_file(&state.files.primary);
            return fail(format!("chmod {}: {error}", state.files.primary.display()));
        }
    }
    if let (Some(settings_path), Some(text)) = (&state.files.settings, &state.settings_text) && !settings_same && let Err(error) = write_atomic(settings_path, text.as_bytes()) {
        if primary_created { let _ = fs::remove_file(&state.files.primary); }
        return Err(error);
    }
    state.print("installed");
    Ok(())
}
pub fn status(args: &[String]) -> Res<()> {
    let state = State::load(args)?;
    let p = state.existing_primary.is_some(); let s = state.existing_settings.is_some();
    let pm = state.primary_same(); let sm = state.settings_same();
    let file = state.files.settings.is_some();
    let installed = p && pm && (!file || (s && sm));
    let all_absent = !p && (!file || !s);
    let any_mismatch = (p && !pm) || (s && file && !sm);
    let result = match (installed, all_absent, any_mismatch) { (true, _, _) => "installed", (false, true, _) => "not installed", (false, false, true) => "modified", _ => "partial" };
    state.print(result);
    Ok(())
}
pub fn uninstall(args: &[String]) -> Res<()> {
    let state = State::load(args)?;
    if state.existing_primary.is_none() && state.existing_settings.is_none() { println!("hook target {} ({}): not installed", state.options.target.label(), state.options.scope.label()); return Ok(()); }
    ensure!(state.existing_primary.is_none() || state.primary_same(), "refusing to remove modified {} hook {}", state.options.target.label(), state.files.primary.display());
    if let (Some(settings_path), Some(text), Some(existing)) = (&state.files.settings, &state.settings_text, &state.existing_settings) && existing.as_slice() != text.as_bytes() {
        return fail(format!("refusing to remove modified Claude settings {}", settings_path.display()));
    }
    remove_file_if(&state.files.primary)?;
    if let Some(settings) = &state.files.settings { remove_file_if(settings)?; }
    state.print("removed");
    Ok(())
}
