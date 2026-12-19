use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Command,
};
use supertree_core::{
    repo::Repo,
    service::{self, ServiceSpec, validate_interval},
    util::{Res, command_timeout, ensure_dir, path_str, remove_file_if, run_command, write_atomic},
};
#[rustfmt::skip]
fn spec(repo: &Repo, interval: u32, refresh: bool, executable: &Path) -> Res<ServiceSpec> {
    validate_interval(interval)?;
    let main_root = path_str(&repo.main_root, "repository path")?; let executable = path_str(executable, "supertree executable path")?;
    let log_path = repo.logs_dir().join("maintain.log"); let log = path_str(&log_path, "state log path")?;
    let spec = ServiceSpec { repo_key: service::repo_key(&repo.main_root), executable: executable.to_string(), working_directory: main_root.to_string(), refresh, interval_minutes: interval, log_path: Some(log.to_string()) };
    spec.validate()?; Ok(spec)
}
#[rustfmt::skip]
fn run_program(program: &str, args: &[&OsStr], what: &str) -> Res<()> {
    assert!(!program.is_empty());
    let mut command = Command::new(program); command.args(args);
    let result = run_command(command, what, command_timeout())?;
    crate::ensure!(result.status.success(), "{what}: {}", String::from_utf8_lossy(&result.stderr).trim()); Ok(())
}
#[rustfmt::skip]
fn home_dir() -> Res<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| "HOME is not set".to_string())?;
    crate::ensure!(home.is_absolute(), "HOME must be an absolute path"); Ok(home)
}
#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use supertree_core::service::{launchd_label, render_launchd_plist};
    #[rustfmt::skip]
    unsafe extern "C" { fn getuid() -> u32; }
    #[rustfmt::skip]
    fn paths(repo: &Repo) -> Res<(PathBuf, PathBuf)> {
        let key = service::repo_key(&repo.main_root); let dir = home_dir()?.join("Library").join("LaunchAgents");
        let plist = dir.join(format!("{}.plist", launchd_label(&key))); Ok((dir, plist))
    }
    fn domain() -> String { format!("gui/{}", unsafe { getuid() }) }
    #[rustfmt::skip]
    fn launchctl(action: &str, domain: &str, plist: &Path) -> Res<()> {
        let args = [OsStr::new(action), OsStr::new(domain), plist.as_os_str()];
        run_program("launchctl", &args, &format!("launchctl {action}"))
    }
    #[rustfmt::skip]
    pub fn install(repo: &Repo, interval: u32, refresh: bool, executable: &Path) -> Res<Vec<PathBuf>> {
        let spec = super::spec(repo, interval, refresh, executable)?; let (dir, plist) = paths(repo)?;
        ensure_dir(&dir, "create")?; ensure_dir(&repo.logs_dir(), "create")?;
        write_atomic(&plist, render_launchd_plist(&spec)?.as_bytes())?;
        let domain = domain(); let _ = launchctl("bootout", &domain, &plist); launchctl("bootstrap", &domain, &plist)?; Ok(vec![plist])
    }
    #[rustfmt::skip]
    pub fn uninstall(repo: &Repo) -> Res<Vec<PathBuf>> {
        let (_dir, plist) = paths(repo)?; let domain = domain();
        if plist.is_file() { let _ = launchctl("bootout", &domain, &plist); remove_file_if(&plist)?; }
        Ok(vec![plist])
    }
    #[rustfmt::skip]
    pub fn status(repo: &Repo) -> Res<(bool, Vec<PathBuf>)> {
        let (_dir, plist) = paths(repo)?;
        Ok((plist.is_file(), vec![plist]))
    }
}
#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use supertree_core::service::{
        render_systemd_service, render_systemd_timer, systemd_unit_names,
    };
    #[rustfmt::skip]
    fn config_home() -> Res<PathBuf> {
        let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) else { return Ok(home_dir()?.join(".config")); };
        let path = PathBuf::from(xdg); crate::ensure!(path.is_absolute(), "XDG_CONFIG_HOME must be an absolute path"); Ok(path)
    }
    #[rustfmt::skip]
    fn paths(repo: &Repo) -> Res<(PathBuf, PathBuf, PathBuf)> {
        let (service_name, timer_name) = systemd_unit_names(&service::repo_key(&repo.main_root));
        let dir = config_home()?.join("systemd").join("user");
        let service_path = dir.join(service_name); let timer_path = dir.join(timer_name); Ok((dir, service_path, timer_path))
    }
    fn timer_file_name(timer_path: &Path) -> Res<&OsStr> {
        timer_path.file_name().ok_or_else(|| "timer path has no file name".to_string())
    }
    #[rustfmt::skip]
    fn systemctl(args: &[&OsStr], what: &str) -> Res<()> {
        let mut full = vec![OsStr::new("--user")]; full.extend_from_slice(args); run_program("systemctl", &full, what)
    }
    #[rustfmt::skip]
    pub fn install(repo: &Repo, interval: u32, refresh: bool, executable: &Path) -> Res<Vec<PathBuf>> {
        let spec = super::spec(repo, interval, refresh, executable)?; let (dir, service_path, timer_path) = paths(repo)?;
        ensure_dir(&dir, "create")?; ensure_dir(&repo.logs_dir(), "create")?;
        let service_unit = render_systemd_service(&spec)?; let timer_unit = render_systemd_timer(&spec)?;
        write_atomic(&service_path, service_unit.as_bytes())?; write_atomic(&timer_path, timer_unit.as_bytes())?;
        systemctl(&[OsStr::new("daemon-reload")], "systemctl daemon-reload")?;
        let timer_name = timer_file_name(&timer_path)?;
        systemctl(&[OsStr::new("enable"), OsStr::new("--now"), timer_name], "systemctl enable --now")?;
        Ok(vec![service_path, timer_path])
    }
    #[rustfmt::skip]
    pub fn uninstall(repo: &Repo) -> Res<Vec<PathBuf>> {
        let (_dir, service_path, timer_path) = paths(repo)?;
        if timer_path.is_file() { let timer_name = timer_file_name(&timer_path)?; let _ = systemctl(&[OsStr::new("disable"), OsStr::new("--now"), timer_name], "systemctl disable --now"); }
        remove_file_if(&service_path)?; remove_file_if(&timer_path)?;
        let _ = systemctl(&[OsStr::new("daemon-reload")], "systemctl daemon-reload");
        Ok(vec![service_path, timer_path])
    }
    #[rustfmt::skip]
    pub fn status(repo: &Repo) -> Res<(bool, Vec<PathBuf>)> {
        let (_dir, service_path, timer_path) = paths(repo)?;
        Ok((service_path.is_file() && timer_path.is_file(), vec![service_path, timer_path]))
    }
}
pub use imp::{install, status, uninstall};
