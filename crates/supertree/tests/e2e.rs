use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new(label: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "supertree-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        Self { root }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        detach_all(&self.root);
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn detach_all(root: &Path) {
    let mut mounts = Vec::new();
    collect_mounts(root, &mut mounts);
    for mount in mounts {
        #[cfg(target_os = "macos")]
        {
            let _ = Command::new("hdiutil")
                .args(["detach", "-force", "-quiet"])
                .arg(&mount)
                .status();
        }
        #[cfg(target_os = "linux")]
        {
            let _ = Command::new("umount").arg("-l").arg(&mount).status();
        }
    }
}

fn detach_clone_for_test(clone_root: &Path, clone_mount: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        let _ = clone_root;
        Command::new("hdiutil")
            .args(["detach", "-quiet"])
            .arg(clone_mount)
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
    #[cfg(target_os = "linux")]
    {
        let _ = clone_mount;
        Command::new("umount")
            .arg(clone_root)
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
}

fn collect_mounts(root: &Path, mounts: &mut Vec<PathBuf>) {
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0u32;
    while let Some(path) = stack.pop() {
        visited += 1;
        if visited > 10_000 {
            break;
        }
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        let parent = path.parent().unwrap_or(root);
        let Ok(parent_meta) = fs::metadata(parent) else {
            continue;
        };
        if meta.dev() != parent_meta.dev() {
            mounts.push(path);
            continue;
        }
        let Ok(entries) = fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() && !file_type.is_symlink() {
                stack.push(entry.path());
            }
        }
    }
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_supertree")
}

fn git(cwd: &Path, args: &[&str]) -> Output {
    let mut all = vec!["-C", cwd.to_str().unwrap()];
    all.extend_from_slice(args);
    Command::new("git").args(all).output().unwrap()
}

fn git_ok(cwd: &Path, args: &[&str]) -> String {
    let output = git(cwd, args);
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn supertree(cwd: &Path, args: &[&str]) -> Output {
    Command::new(bin())
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("spawn supertree {args:?}: {e}"))
}

fn supertree_ok(cwd: &Path, args: &[&str]) -> String {
    let output = supertree(cwd, args);
    assert!(
        output.status.success(),
        "supertree {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn wait_until(timeout: Duration, mut check: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    check()
}

fn make_repo(sandbox: &Sandbox) -> PathBuf {
    let repo = sandbox.root.join("demo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join(".gitignore"), "node_modules/\n").unwrap();
    fs::write(repo.join("src").join("a.txt"), "v1\n").unwrap();
    let init = Command::new("git")
        .args(["init", "-q", "-b", "main"])
        .arg(&repo)
        .output()
        .unwrap();
    assert!(init.status.success());
    assert!(
        git(&repo, &["config", "user.email", "test@example.com"])
            .status
            .success()
    );
    assert!(
        git(&repo, &["config", "user.name", "Test"])
            .status
            .success()
    );
    assert!(git(&repo, &["add", "-A"]).status.success());
    assert!(git(&repo, &["commit", "-qm", "c1"]).status.success());
    repo
}

fn trash_empty(repo: &Path) -> bool {
    match fs::read_dir(repo.join(".git/supertree/trash")) {
        Ok(mut entries) => entries.next().is_none(),
        Err(_) => true,
    }
}

const WARM: &str = "mkdir -p node_modules && echo installed > node_modules/x.js";

#[test]
fn worktree_lifecycle() {
    let sandbox = Sandbox::new("lifecycle");
    let repo = make_repo(&sandbox);
    let clone_root = sandbox.root.join("demo.supertree");
    let state = repo.join(".git/supertree");

    let init = supertree(
        &repo,
        &["init", "--size", "2g", "--pool", "2", "--warm", WARM],
    );
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    assert_eq!(
        fs::read_to_string(state.join("current")).unwrap().trim(),
        "1"
    );

    let c1 = git_ok(&repo, &["rev-parse", "HEAD"]);
    let alpha = supertree_ok(&repo, &["new", "alpha"]);
    let alpha_path = clone_root.join("alpha/demo");
    assert_eq!(PathBuf::from(&alpha), alpha_path);
    assert_eq!(git_ok(&alpha_path, &["branch", "--show-current"]), "alpha");
    assert_eq!(git_ok(&alpha_path, &["rev-parse", "HEAD"]), c1);
    assert_eq!(git_ok(&alpha_path, &["status", "--porcelain"]), "");
    assert_eq!(
        fs::read_to_string(alpha_path.join("node_modules/x.js")).unwrap(),
        "installed\n"
    );
    assert!(repo.join(".git/worktrees/supertree-alpha/locked").is_file());

    let beta = supertree_ok(&repo, &["new", "beta"]);
    assert_eq!(PathBuf::from(beta), clone_root.join("beta/demo"));
    let list = supertree_ok(&repo, &["ls"]);
    assert!(list.contains("alpha"));
    assert!(list.contains("beta"));
    assert!(list.contains("mounted"));
    let worktrees = git_ok(&repo, &["worktree", "list", "--porcelain"]);
    assert!(worktrees.contains("worktree "));
    assert!(worktrees.contains("alpha/demo"));
    assert!(worktrees.contains("beta/demo"));

    assert!(!supertree(&repo, &["new", "alpha"]).status.success());
    assert!(
        !supertree(&repo, &["new", "gamma", "--name", "alpha"])
            .status
            .success()
    );
    assert!(
        !supertree(&repo, &["new", "gamma", "--name", "bad/name"])
            .status
            .success()
    );
    assert!(!supertree(&repo, &["rm", "missing"]).status.success());
    assert!(!supertree(&repo, &["new", "bad..branch"]).status.success());
    assert!(!repo.join(".git/refs/heads/bad..branch").exists());

    fs::write(alpha_path.join("src/a.txt"), "dirty\n").unwrap();
    assert!(!supertree(&repo, &["rm", "alpha"]).status.success());
    assert!(alpha_path.join("src/a.txt").is_file());
    assert!(
        supertree(&repo, &["rm", "alpha", "--force"])
            .status
            .success()
    );
    assert!(!alpha_path.exists());
    assert!(!repo.join(".git/worktrees/supertree-alpha").exists());
    assert!(!clone_root.join("alpha").exists());
    assert_eq!(git_ok(&repo, &["branch", "--list", "alpha"]), "alpha");
    assert!(wait_until(Duration::from_secs(10), || trash_empty(&repo)));

    assert!(
        supertree(&repo, &["rm", "beta", "--delete-branch"])
            .status
            .success()
    );
    assert!(!clone_root.join("beta").exists());
    assert_eq!(git_ok(&repo, &["branch", "--list", "beta"]), "");
    assert!(wait_until(Duration::from_secs(10), || trash_empty(&repo)));

    let pre = supertree_ok(&repo, &["new", "pre"]);
    let pre_path = PathBuf::from(&pre);
    let pre_mount = clone_root.join("pre");
    assert!(detach_clone_for_test(&clone_root, &pre_mount));
    let detached = supertree_ok(&repo, &["ls"]);
    assert!(detached.contains("detached"));
    assert!(supertree(&repo, &["mount", "pre"]).status.success());
    assert_eq!(git_ok(&pre_path, &["status", "--porcelain"]), "");
    assert!(supertree_ok(&repo, &["ls"]).contains("mounted"));

    fs::write(repo.join("src/a.txt"), "v2\n").unwrap();
    assert!(git(&repo, &["add", "-A"]).status.success());
    assert!(git(&repo, &["commit", "-qm", "c2"]).status.success());
    let c2 = git_ok(&repo, &["rev-parse", "HEAD"]);
    let refresh = supertree(&repo, &["refresh"]);
    assert!(
        refresh.status.success(),
        "refresh failed: {}",
        String::from_utf8_lossy(&refresh.stderr)
    );
    assert_eq!(
        fs::read_to_string(state.join("current")).unwrap().trim(),
        "2"
    );
    assert!(!state.join("golden/gen-1").exists());
    #[cfg(target_os = "macos")]
    assert!(state.join("golden/gen-2/image.sparseimage").is_file());
    #[cfg(target_os = "linux")]
    assert!(clone_root.join(".supertree-golden/gen-2").is_dir());

    let post = supertree_ok(&repo, &["new", "post"]);
    let post_path = PathBuf::from(&post);
    assert_eq!(git_ok(&post_path, &["rev-parse", "HEAD"]), c2);
    assert_eq!(
        fs::read_to_string(post_path.join("src/a.txt")).unwrap(),
        "v2\n"
    );
    assert_eq!(git_ok(&pre_path, &["rev-parse", "HEAD"]), c1);
    assert_eq!(
        fs::read_to_string(pre_path.join("src/a.txt")).unwrap(),
        "v1\n"
    );
    assert_eq!(
        fs::read_to_string(post_path.join("node_modules/x.js")).unwrap(),
        "installed\n"
    );

    assert!(!supertree(&repo, &["deinit"]).status.success());
    assert!(
        supertree(&repo, &["rm", "pre", "--delete-branch"])
            .status
            .success()
    );
    assert!(
        supertree(&repo, &["rm", "post", "--delete-branch"])
            .status
            .success()
    );
    assert!(wait_until(Duration::from_secs(10), || trash_empty(&repo)));
    let deinit = supertree(&repo, &["deinit"]);
    assert!(
        deinit.status.success(),
        "deinit failed: {}",
        String::from_utf8_lossy(&deinit.stderr)
    );
    assert!(!state.exists());
    assert!(!clone_root.exists());
    let remaining = git_ok(&repo, &["worktree", "list", "--porcelain"]);
    assert!(!remaining.contains("alpha/demo"));
    assert_eq!(remaining.matches("worktree ").count(), 1);
}

#[test]
fn failed_warm_rolls_back() {
    let sandbox = Sandbox::new("warmfail");
    let repo = make_repo(&sandbox);
    let output = supertree(
        &repo,
        &["init", "--size", "2g", "--warm", "echo boom >&2; exit 7"],
    );
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("warm step failed"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!repo.join(".git/supertree/current").exists());
    let worktrees = git_ok(&repo, &["worktree", "list", "--porcelain"]);
    assert!(!worktrees.contains("golden"));
    let mut mounts = Vec::new();
    collect_mounts(&sandbox.root, &mut mounts);
    assert!(mounts.is_empty(), "left mounted: {mounts:?}");
    assert!(!sandbox.root.join("demo.supertree").exists());
    assert!(!supertree(&repo, &["new", "feature"]).status.success());
}
