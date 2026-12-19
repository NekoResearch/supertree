#![cfg_attr(rustfmt, rustfmt::skip)]
use crate::util::Res;
use std::path::Path;
pub const INTERVAL_MIN_MINUTES: u32 = 5;
pub const INTERVAL_MAX_MINUTES: u32 = 10_080;
pub const REPO_KEY_LEN: usize = 16;
pub fn validate_interval(minutes: u32) -> Res<()> {
    crate::ensure!((INTERVAL_MIN_MINUTES..=INTERVAL_MAX_MINUTES).contains(&minutes), "service interval must be between {INTERVAL_MIN_MINUTES} and {INTERVAL_MAX_MINUTES} minutes");
    Ok(())
}
pub fn repo_key(main_root: &Path) -> String {
    assert!(!main_root.as_os_str().is_empty());
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in main_root.to_string_lossy().bytes() { hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3); }
    let key = format!("{hash:016x}");
    assert_eq!(key.len(), REPO_KEY_LEN);
    key
}
#[derive(Clone, Debug)]
pub struct ServiceSpec { pub repo_key: String, pub executable: String, pub working_directory: String, pub refresh: bool, pub interval_minutes: u32, pub log_path: Option<String> }
impl ServiceSpec {
    pub fn validate(&self) -> Res<()> {
        crate::ensure!(self.repo_key.len() == REPO_KEY_LEN && self.repo_key.chars().all(|ch| ch.is_ascii_hexdigit()), "invalid service repo key `{}`", self.repo_key);
        validate_interval(self.interval_minutes)?;
        crate::ensure!(!self.executable.is_empty() && !self.working_directory.is_empty(), "service executable and working directory must not be empty");
        crate::ensure!(!self.executable.contains('\n') && !self.working_directory.contains('\n'), "service paths must not contain newlines");
        if let Some(log) = &self.log_path { crate::ensure!(!log.is_empty() && !log.contains('\n'), "service log path is invalid"); }
        Ok(())
    }
}
pub fn launchd_label(key: &str) -> String {
    assert_eq!(key.len(), REPO_KEY_LEN);
    format!("com.supertree.maintain.{key}")
}
pub fn systemd_unit_names(key: &str) -> (String, String) {
    assert_eq!(key.len(), REPO_KEY_LEN);
    (format!("supertree-maintain-{key}.service"), format!("supertree-maintain-{key}.timer"))
}
fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}
fn systemd_quote(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%"))
}
fn program_args(spec: &ServiceSpec) -> Vec<&str> {
    let refresh = spec.refresh.then_some("--refresh");
    vec![spec.executable.as_str(), "maintain"].into_iter().chain(refresh).collect()
}
pub fn render_launchd_plist(spec: &ServiceSpec) -> Res<String> {
    spec.validate()?;
    let label = xml_escape(&launchd_label(&spec.repo_key));
    let cwd = xml_escape(&spec.working_directory);
    let seconds = spec.interval_minutes * 60;
    assert!(seconds >= INTERVAL_MIN_MINUTES * 60);
    let mut out = format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n  <key>Label</key>\n  <string>{label}</string>\n  <key>ProgramArguments</key>\n  <array>\n");
    for arg in program_args(spec) { out.push_str(&format!("    <string>{}</string>\n", xml_escape(arg))); }
    out.push_str(&format!("  </array>\n  <key>WorkingDirectory</key>\n  <string>{cwd}</string>\n  <key>StartInterval</key>\n  <integer>{seconds}</integer>\n  <key>RunAtLoad</key>\n  <false/>\n"));
    if let Some(log) = &spec.log_path { let escaped = xml_escape(log); out.push_str(&format!("  <key>StandardOutPath</key>\n  <string>{escaped}</string>\n  <key>StandardErrorPath</key>\n  <string>{escaped}</string>\n")); }
    out.push_str("</dict>\n</plist>\n");
    Ok(out)
}
pub fn render_systemd_service(spec: &ServiceSpec) -> Res<String> {
    spec.validate()?;
    let args: Vec<String> = program_args(spec).into_iter().map(systemd_quote).collect();
    let key = systemd_quote(&spec.repo_key);
    let cwd = systemd_quote(&spec.working_directory);
    let exec = args.join(" ");
    let mut out = format!("[Unit]\nDescription=supertree maintenance for {key}\n\n[Service]\nType=oneshot\nWorkingDirectory={cwd}\nExecStart={exec}\n");
    if let Some(log) = &spec.log_path { let quoted = systemd_quote(&format!("append:{log}")); out.push_str(&format!("StandardOutput={quoted}\nStandardError={quoted}\n")); }
    Ok(out)
}
pub fn render_systemd_timer(spec: &ServiceSpec) -> Res<String> {
    spec.validate()?;
    let (service, _) = systemd_unit_names(&spec.repo_key);
    let minutes = spec.interval_minutes;
    let key = systemd_quote(&spec.repo_key);
    Ok(format!("[Unit]\nDescription=supertree maintenance timer for {key}\n\n[Timer]\nOnBootSec={minutes}min\nOnUnitActiveSec={minutes}min\nPersistent=true\nUnit={service}\n\n[Install]\nWantedBy=timers.target\n"))
}
