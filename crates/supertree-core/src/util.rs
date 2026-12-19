use std::{
    fs,
    io::{Read, copy, sink},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub type Res<T> = Result<T, String>;

pub fn fail<T>(message: impl Into<String>) -> Res<T> { Err(message.into()) }

pub fn ensure_dir(path: &Path, what: &str) -> Res<()> {
    assert!(path.is_absolute());
    if path.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(path).map_err(|e| format!("{what} {}: {e}", path.display()))
}

pub fn ensure_parent(path: &Path) -> Res<()> {
    assert!(path.is_absolute());
    let parent = path.parent().ok_or_else(|| format!("path has no parent: {}", path.display()))?;
    ensure_dir(parent, "create")
}

pub fn remove_file_if(path: &Path) -> Res<()> {
    assert!(path.is_absolute());
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => fail(format!("remove {}: {e}", path.display())),
    }
}

pub fn remove_dir_if(path: &Path) -> Res<()> {
    assert!(path.is_absolute());
    match fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => fail(format!("remove {}: {e}", path.display())),
    }
}

pub fn remove_tree_if(path: &Path) -> Res<()> {
    assert!(path.is_absolute());
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => fail(format!("remove {}: {e}", path.display())),
    }
}

pub fn read_paths(dir: &Path) -> Res<Vec<PathBuf>> {
    assert!(dir.is_absolute());
    let entries = fs::read_dir(dir).map_err(|e| format!("read {}: {e}", dir.display()))?;
    Ok(entries.flatten().map(|entry| entry.path()).collect())
}

pub fn read_paths_opt(dir: &Path) -> Res<Vec<PathBuf>> {
    assert!(dir.is_absolute());
    match fs::read_dir(dir) {
        Ok(entries) => Ok(entries.flatten().map(|entry| entry.path()).collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => fail(format!("read {}: {e}", dir.display())),
    }
}

pub fn path_str<'a>(path: &'a Path, label: &str) -> Res<&'a str> {
    path.to_str().ok_or_else(|| format!("{label} is not valid UTF-8"))
}

pub fn now_nanos() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
}

pub fn now_unix() -> u64 { (now_nanos() / 1_000_000_000) as u64 }

pub fn now_id() -> String { format!("{}-{}", std::process::id(), now_nanos()) }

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
    crate::ensure!(!value.is_empty(), "{label} must not be empty");
    crate::ensure!(value.len() <= FIELD_LEN_MAX, "{label} must be at most {FIELD_LEN_MAX} bytes");
    crate::ensure!(!value.contains(['\n', '\r']), "{label} must not contain a newline");
    crate::ensure!(!value.contains('\0'), "{label} must not contain a NUL byte");
    Ok(())
}

pub fn kv_write(path: &Path, pairs: &[(&str, String)]) -> Res<()> {
    assert!(path.is_absolute());
    assert!(!pairs.is_empty());
    let mut out = String::new();
    for (key, value) in pairs {
        validate_line(key, "key")?;
        validate_line(value, key)?;
        out.push_str(&format!("{key}={value}\n"));
    }
    write_atomic(path, out.as_bytes())
}

pub fn kv_read(path: &Path) -> Res<Vec<(String, String)>> {
    assert!(path.is_absolute());
    let text = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut pairs = Vec::new();
    for line in text.lines().filter(|line| !line.is_empty()) {
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| format!("bad line in {}: {line}", path.display()))?;
        pairs.push((key.to_string(), value.to_string()));
    }
    Ok(pairs)
}

pub fn kv_one(pairs: &[(String, String)], key: &str) -> Res<String> {
    assert!(!key.is_empty());
    let mut found = pairs.iter().filter(|(candidate, _)| candidate == key);
    let Some((_, value)) = found.next() else { return fail(format!("missing key `{key}`")) };
    crate::ensure!(found.next().is_none(), "duplicate key `{key}`");
    Ok(value.clone())
}

pub fn kv_optional_u32(pairs: &[(String, String)], key: &str, default: u32) -> Res<u32> {
    assert!(!key.is_empty());
    let Some((_, raw)) = pairs.iter().find(|(candidate, _)| candidate == key) else {
        return Ok(default);
    };
    raw.parse().map_err(|_| format!("`{key}` is not a number: {raw}"))
}

fn kv_parse<T: std::str::FromStr>(pairs: &[(String, String)], key: &str) -> Res<T> {
    assert!(!key.is_empty());
    let raw = kv_one(pairs, key)?;
    raw.parse().map_err(|_| format!("`{key}` is not a number: {raw}"))
}

pub fn kv_u64(pairs: &[(String, String)], key: &str) -> Res<u64> { kv_parse(pairs, key) }

pub fn kv_u32(pairs: &[(String, String)], key: &str) -> Res<u32> { kv_parse(pairs, key) }

pub fn fingerprint_step(command: &str, watch: &[String]) -> String {
    assert!(!command.is_empty());
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &mut dyn Iterator<Item = u8>| {
        for byte in bytes {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    feed(&mut command.bytes().chain(std::iter::once(0xff)));
    for path in watch {
        feed(&mut path.bytes().chain(std::iter::once(0xfe)));
    }
    format!("{hash:016x}")
}

pub fn short(commit: &str) -> &str {
    assert!(commit.len() >= 8);
    &commit[..8]
}

unsafe extern "C" {
    fn kill(pid: i32, signal: i32) -> i32;
}

const SIGKILL: i32 = 9;

pub const COMMAND_TIMEOUT_SECS_DEFAULT: u64 = 120;
pub const COMMAND_TIMEOUT_SECS_MAX: u64 = 3600;
pub const COMMAND_OUTPUT_MAX_BYTES: usize = 8 * 1024 * 1024;

pub fn command_timeout() -> std::time::Duration {
    let seconds = std::env::var("SUPERTREE_COMMAND_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| (1..=COMMAND_TIMEOUT_SECS_MAX).contains(seconds))
        .unwrap_or(COMMAND_TIMEOUT_SECS_DEFAULT);
    assert!((1..=COMMAND_TIMEOUT_SECS_MAX).contains(&seconds));
    std::time::Duration::from_secs(seconds)
}

pub struct CommandResult {
    pub status: std::process::ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub fn run_command(
    mut command: std::process::Command,
    what: &str,
    timeout: std::time::Duration,
) -> Res<CommandResult> {
    use std::{os::unix::process::CommandExt, process::Stdio};
    assert!(!what.is_empty());
    assert!(!timeout.is_zero());
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
    let mut child = command.spawn().map_err(|e| format!("{what}: {e}"))?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let pid = i32::try_from(child.id()).ok().filter(|pid| *pid > 0);
    let (status_tx, status_rx) = std::sync::mpsc::sync_channel(1);
    let mut timed_out = false;
    let (status, stdout, stderr) = std::thread::scope(|scope| {
        let out_handle = scope.spawn(move || stdout_pipe.map_or_else(Vec::new, read_capped));
        let err_handle = scope.spawn(move || stderr_pipe.map_or_else(Vec::new, read_capped));
        let wait_handle = scope.spawn(move || {
            let status = child.wait().ok();
            let _ = status_tx.send(status);
        });
        let status = match status_rx.recv_timeout(timeout) {
            Ok(status) => status,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                timed_out = true;
                if let Some(pid) = pid {
                    let _ = unsafe { kill(-pid, SIGKILL) };
                    let _ = unsafe { kill(pid, SIGKILL) };
                }
                status_rx.recv().ok().flatten()
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => None,
        };
        let _ = wait_handle.join();
        (status, out_handle.join().unwrap_or_default(), err_handle.join().unwrap_or_default())
    });
    let Some(status) = status else { return fail(format!("{what}: lost child process status")) };
    crate::ensure!(!timed_out, "{what}: timed out after {}s", timeout.as_secs());
    Ok(CommandResult { status, stdout, stderr })
}

fn read_capped(mut pipe: impl Read) -> Vec<u8> {
    let mut output = Vec::new();
    let _ = pipe.by_ref().take(COMMAND_OUTPUT_MAX_BYTES as u64).read_to_end(&mut output);
    let _ = copy(&mut pipe, &mut sink());
    output
}
