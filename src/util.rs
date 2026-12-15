use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub type Res<T> = Result<T, String>;

pub fn fail<T>(message: impl Into<String>) -> Res<T> {
    Err(message.into())
}

pub fn ensure_parent(path: &Path) -> Res<()> {
    assert!(path.is_absolute());
    let parent = path
        .parent()
        .ok_or_else(|| format!("path has no parent: {}", path.display()))?;
    fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))
}

pub fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

pub fn now_unix() -> u64 {
    (now_nanos() / 1_000_000_000) as u64
}

pub fn now_id() -> String {
    format!("{}-{}", std::process::id(), now_nanos())
}

pub fn write_atomic(path: &Path, data: &[u8]) -> Res<()> {
    assert!(path.is_absolute());
    assert!(!data.is_empty());
    ensure_parent(path)?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("bad file name: {}", path.display()))?;
    let tmp = path.with_file_name(format!(".{name}.tmp.{}", now_id()));
    fs::write(&tmp, data).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return fail(format!("rename {}: {e}", path.display()));
    }
    Ok(())
}

pub const FIELD_LEN_MAX: usize = 4096;

pub fn validate_line(value: &str, label: &str) -> Res<()> {
    assert!(!label.is_empty());
    if value.is_empty() {
        return fail(format!("{label} must not be empty"));
    }
    if value.len() > FIELD_LEN_MAX {
        return fail(format!("{label} must be at most {FIELD_LEN_MAX} bytes"));
    }
    if value.contains('\n') || value.contains('\r') {
        return fail(format!("{label} must not contain a newline"));
    }
    Ok(())
}

pub fn kv_write(path: &Path, pairs: &[(&str, String)]) -> Res<()> {
    assert!(path.is_absolute());
    assert!(!pairs.is_empty());
    let mut out = String::new();
    for (key, value) in pairs {
        validate_line(key, "key")?;
        validate_line(value, key)?;
        out.push_str(key);
        out.push('=');
        out.push_str(value);
        out.push('\n');
    }
    write_atomic(path, out.as_bytes())
}

pub fn kv_read(path: &Path) -> Res<Vec<(String, String)>> {
    assert!(path.is_absolute());
    let text = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut pairs = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| format!("bad line in {}: {line}", path.display()))?;
        pairs.push((key.to_string(), value.to_string()));
    }
    Ok(pairs)
}

pub fn kv_one(pairs: &[(String, String)], key: &str) -> Res<String> {
    assert!(!key.is_empty());
    let mut found: Option<&str> = None;
    for (k, v) in pairs {
        if k == key {
            if found.is_some() {
                return fail(format!("duplicate key `{key}`"));
            }
            found = Some(v.as_str());
        }
    }
    match found {
        Some(value) => Ok(value.to_string()),
        None => fail(format!("missing key `{key}`")),
    }
}

pub fn kv_u64(pairs: &[(String, String)], key: &str) -> Res<u64> {
    assert!(!key.is_empty());
    let raw = kv_one(pairs, key)?;
    let value: u64 = raw
        .parse()
        .map_err(|_| format!("`{key}` is not a number: {raw}"))?;
    Ok(value)
}

pub fn kv_u32(pairs: &[(String, String)], key: &str) -> Res<u32> {
    assert!(!key.is_empty());
    let raw = kv_one(pairs, key)?;
    let value: u32 = raw
        .parse()
        .map_err(|_| format!("`{key}` is not a number: {raw}"))?;
    Ok(value)
}

pub fn short(commit: &str) -> &str {
    assert!(commit.len() >= 8);
    &commit[..8]
}
