use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use supertree_core::repo::Repo;
use supertree_core::service::{self, ServiceSpec, validate_interval};
use supertree_core::util::{Res, command_timeout, fail, run_command, write_atomic};

fn spec(repo: &Repo, interval: u32, refresh: bool, executable: &Path) -> Res<ServiceSpec> {
    validate_interval(interval)?;
    let main_root = repo
        .main_root
        .to_str()
        .ok_or_else(|| "repository path is not valid UTF-8".to_string())?;
    let executable = executable
        .to_str()
        .ok_or_else(|| "supertree executable path is not valid UTF-8".to_string())?;
    let log = repo
        .logs_dir()
        .join("maintain.log")
        .to_str()
        .ok_or_else(|| "state log path is not valid UTF-8".to_string())?
        .to_string();
    let spec = ServiceSpec {
        repo_key: service::repo_key(&repo.main_root),
        executable: executable.to_string(),
        working_directory: main_root.to_string(),
        refresh,
        interval_minutes: interval,
        log_path: Some(log),
    };
    spec.validate()?;
    Ok(spec)
}

fn run_program(program: &str, args: &[OsString], what: &str) -> Res<()> {
    assert!(!program.is_empty());
    let mut command = Command::new(program);
    command.args(args);
    let result = run_command(command, what, command_timeout())?;
    if !result.status.success() {
        return fail(format!(
            "{what}: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        ));
    }
    Ok(())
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

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use supertree_core::service::{launchd_label, render_launchd_plist};

    unsafe extern "C" {
        fn getuid() -> u32;
    }

    fn paths(repo: &Repo) -> Res<(PathBuf, PathBuf)> {
        let key = service::repo_key(&repo.main_root);
        let plist_name = format!("{}.plist", launchd_label(&key));
        let dir = home_dir()?.join("Library").join("LaunchAgents");
        let plist = dir.join(plist_name);
        Ok((dir, plist))
    }

    pub fn install(
        repo: &Repo,
        interval: u32,
        refresh: bool,
        executable: &Path,
    ) -> Res<Vec<PathBuf>> {
        let spec = super::spec(repo, interval, refresh, executable)?;
        let (dir, plist) = paths(repo)?;
        fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        fs::create_dir_all(repo.logs_dir())
            .map_err(|e| format!("create {}: {e}", repo.logs_dir().display()))?;
        let rendered = render_launchd_plist(&spec)?;
        write_atomic(&plist, rendered.as_bytes())?;
        let domain = format!("gui/{}", unsafe { getuid() });
        let plist_arg = plist.as_os_str().to_owned();
        let _ = run_program(
            "launchctl",
            &[
                OsString::from("bootout"),
                OsString::from(&domain),
                plist_arg.clone(),
            ],
            "launchctl bootout",
        );
        run_program(
            "launchctl",
            &[
                OsString::from("bootstrap"),
                OsString::from(&domain),
                plist_arg,
            ],
            "launchctl bootstrap",
        )?;
        Ok(vec![plist])
    }

    pub fn uninstall(repo: &Repo) -> Res<Vec<PathBuf>> {
        let (_dir, plist) = paths(repo)?;
        let domain = format!("gui/{}", unsafe { getuid() });
        if plist.is_file() {
            let _ = run_program(
                "launchctl",
                &[
                    OsString::from("bootout"),
                    OsString::from(&domain),
                    plist.as_os_str().to_owned(),
                ],
                "launchctl bootout",
            );
            match fs::remove_file(&plist) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return fail(format!("remove {}: {e}", plist.display())),
            }
        }
        Ok(vec![plist])
    }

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

    fn config_home() -> Res<PathBuf> {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            let path = PathBuf::from(xdg);
            if !path.as_os_str().is_empty() {
                if !path.is_absolute() {
                    return fail("XDG_CONFIG_HOME must be an absolute path");
                }
                return Ok(path);
            }
        }
        Ok(home_dir()?.join(".config"))
    }

    fn paths(repo: &Repo) -> Res<(PathBuf, PathBuf, PathBuf)> {
        let key = service::repo_key(&repo.main_root);
        let (service_name, timer_name) = systemd_unit_names(&key);
        let dir = config_home()?.join("systemd").join("user");
        let service_path = dir.join(service_name);
        let timer_path = dir.join(timer_name);
        Ok((dir, service_path, timer_path))
    }

    pub fn install(
        repo: &Repo,
        interval: u32,
        refresh: bool,
        executable: &Path,
    ) -> Res<Vec<PathBuf>> {
        let spec = super::spec(repo, interval, refresh, executable)?;
        let (dir, service_path, timer_path) = paths(repo)?;
        fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        fs::create_dir_all(repo.logs_dir())
            .map_err(|e| format!("create {}: {e}", repo.logs_dir().display()))?;
        let service_unit = render_systemd_service(&spec)?;
        let timer_unit = render_systemd_timer(&spec)?;
        write_atomic(&service_path, service_unit.as_bytes())?;
        write_atomic(&timer_path, timer_unit.as_bytes())?;
        run_program(
            "systemctl",
            &[OsString::from("--user"), OsString::from("daemon-reload")],
            "systemctl daemon-reload",
        )?;
        let timer_name = timer_path
            .file_name()
            .ok_or_else(|| "timer path has no file name".to_string())?
            .to_os_string();
        run_program(
            "systemctl",
            &[
                OsString::from("--user"),
                OsString::from("enable"),
                OsString::from("--now"),
                timer_name,
            ],
            "systemctl enable --now",
        )?;
        Ok(vec![service_path, timer_path])
    }

    pub fn uninstall(repo: &Repo) -> Res<Vec<PathBuf>> {
        let (_dir, service_path, timer_path) = paths(repo)?;
        if timer_path.is_file() {
            let timer_name = timer_path
                .file_name()
                .ok_or_else(|| "timer path has no file name".to_string())?
                .to_os_string();
            let _ = run_program(
                "systemctl",
                &[
                    OsString::from("--user"),
                    OsString::from("disable"),
                    OsString::from("--now"),
                    timer_name,
                ],
                "systemctl disable --now",
            );
        }
        for path in [&service_path, &timer_path] {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return fail(format!("remove {}: {e}", path.display())),
            }
        }
        let _ = run_program(
            "systemctl",
            &[OsString::from("--user"), OsString::from("daemon-reload")],
            "systemctl daemon-reload",
        );
        Ok(vec![service_path, timer_path])
    }

    pub fn status(repo: &Repo) -> Res<(bool, Vec<PathBuf>)> {
        let (_dir, service_path, timer_path) = paths(repo)?;
        Ok((
            service_path.is_file() && timer_path.is_file(),
            vec![service_path, timer_path],
        ))
    }
}

pub use imp::{install, status, uninstall};
