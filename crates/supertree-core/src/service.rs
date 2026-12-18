use std::path::Path;

use crate::util::{Res, fail};

pub const INTERVAL_MIN_MINUTES: u32 = 5;
pub const INTERVAL_MAX_MINUTES: u32 = 10_080;
pub const REPO_KEY_LEN: usize = 16;

pub fn validate_interval(minutes: u32) -> Res<()> {
    if !(INTERVAL_MIN_MINUTES..=INTERVAL_MAX_MINUTES).contains(&minutes) {
        return fail(format!(
            "service interval must be between {INTERVAL_MIN_MINUTES} and {INTERVAL_MAX_MINUTES} minutes"
        ));
    }
    Ok(())
}

pub fn repo_key(main_root: &Path) -> String {
    assert!(!main_root.as_os_str().is_empty());
    let bytes = main_root.to_string_lossy();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let key = format!("{hash:016x}");
    assert_eq!(key.len(), REPO_KEY_LEN);
    key
}

#[derive(Clone, Debug)]
pub struct ServiceSpec {
    pub repo_key: String,
    pub executable: String,
    pub working_directory: String,
    pub refresh: bool,
    pub interval_minutes: u32,
    pub log_path: Option<String>,
}

impl ServiceSpec {
    pub fn validate(&self) -> Res<()> {
        if self.repo_key.len() != REPO_KEY_LEN
            || !self.repo_key.chars().all(|ch| ch.is_ascii_hexdigit())
        {
            return fail(format!("invalid service repo key `{}`", self.repo_key));
        }
        validate_interval(self.interval_minutes)?;
        if self.executable.is_empty() || self.working_directory.is_empty() {
            return fail("service executable and working directory must not be empty");
        }
        if self.executable.contains('\n') || self.working_directory.contains('\n') {
            return fail("service paths must not contain newlines");
        }
        if let Some(log) = &self.log_path
            && (log.is_empty() || log.contains('\n'))
        {
            return fail("service log path is invalid");
        }
        Ok(())
    }
}

pub fn launchd_label(key: &str) -> String {
    assert_eq!(key.len(), REPO_KEY_LEN);
    format!("com.supertree.maintain.{key}")
}

pub fn systemd_unit_names(key: &str) -> (String, String) {
    assert_eq!(key.len(), REPO_KEY_LEN);
    (
        format!("supertree-maintain-{key}.service"),
        format!("supertree-maintain-{key}.timer"),
    )
}

fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn systemd_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn program_args(spec: &ServiceSpec) -> Vec<&str> {
    let mut args = vec![spec.executable.as_str(), "maintain"];
    if spec.refresh {
        args.push("--refresh");
    }
    args
}

pub fn render_launchd_plist(spec: &ServiceSpec) -> Res<String> {
    spec.validate()?;
    let label = xml_escape(&launchd_label(&spec.repo_key));
    let cwd = xml_escape(&spec.working_directory);
    let mut out = String::new();
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    out.push_str("<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" ");
    out.push_str("\"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n");
    out.push_str("<plist version=\"1.0\">\n<dict>\n");
    out.push_str("  <key>Label</key>\n");
    out.push_str(&format!("  <string>{label}</string>\n"));
    out.push_str("  <key>ProgramArguments</key>\n  <array>\n");
    for arg in program_args(spec) {
        out.push_str(&format!("    <string>{}</string>\n", xml_escape(arg)));
    }
    out.push_str("  </array>\n");
    out.push_str("  <key>WorkingDirectory</key>\n");
    out.push_str(&format!("  <string>{cwd}</string>\n"));
    out.push_str("  <key>StartInterval</key>\n");
    let seconds = spec.interval_minutes * 60;
    assert!(seconds >= INTERVAL_MIN_MINUTES * 60);
    out.push_str(&format!("  <integer>{seconds}</integer>\n"));
    out.push_str("  <key>RunAtLoad</key>\n  <false/>\n");
    if let Some(log) = &spec.log_path {
        let escaped = xml_escape(log);
        out.push_str("  <key>StandardOutPath</key>\n");
        out.push_str(&format!("  <string>{escaped}</string>\n"));
        out.push_str("  <key>StandardErrorPath</key>\n");
        out.push_str(&format!("  <string>{escaped}</string>\n"));
    }
    out.push_str("</dict>\n</plist>\n");
    Ok(out)
}

pub fn render_systemd_service(spec: &ServiceSpec) -> Res<String> {
    spec.validate()?;
    let mut out = String::new();
    out.push_str("[Unit]\n");
    out.push_str(&format!(
        "Description=supertree maintenance for {}\n",
        systemd_quote(&spec.repo_key)
    ));
    out.push_str("\n[Service]\n");
    out.push_str("Type=oneshot\n");
    out.push_str(&format!(
        "WorkingDirectory={}\n",
        systemd_quote(&spec.working_directory)
    ));
    let args: Vec<String> = program_args(spec).into_iter().map(systemd_quote).collect();
    out.push_str(&format!("ExecStart={}\n", args.join(" ")));
    if let Some(log) = &spec.log_path {
        let target = format!("append:{log}");
        let quoted = systemd_quote(&target);
        out.push_str(&format!("StandardOutput={quoted}\n"));
        out.push_str(&format!("StandardError={quoted}\n"));
    }
    Ok(out)
}

pub fn render_systemd_timer(spec: &ServiceSpec) -> Res<String> {
    spec.validate()?;
    let (service, _) = systemd_unit_names(&spec.repo_key);
    let mut out = String::new();
    out.push_str("[Unit]\n");
    out.push_str(&format!(
        "Description=supertree maintenance timer for {}\n",
        systemd_quote(&spec.repo_key)
    ));
    out.push_str("\n[Timer]\n");
    out.push_str(&format!("OnBootSec={}min\n", spec.interval_minutes));
    out.push_str(&format!("OnUnitActiveSec={}min\n", spec.interval_minutes));
    out.push_str("Persistent=true\n");
    out.push_str(&format!("Unit={service}\n"));
    out.push_str("\n[Install]\n");
    out.push_str("WantedBy=timers.target\n");
    Ok(out)
}
