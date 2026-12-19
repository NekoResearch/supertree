use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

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
            let ok = Command::new("umount")
                .arg("-l")
                .arg(&mount)
                .status()
                .map(|status| status.success())
                .unwrap_or(false);
            if !ok {
                let _ = Command::new("sudo")
                    .args(["-n", "umount", "-l"])
                    .arg(&mount)
                    .status();
            }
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
        for attempt in 0..40u32 {
            let ok = Command::new("umount")
                .arg(clone_root)
                .status()
                .map(|status| status.success())
                .unwrap_or(false);
            if ok {
                return true;
            }
            let ok = Command::new("sudo")
                .args(["-n", "umount"])
                .arg(clone_root)
                .status()
                .map(|status| status.success())
                .unwrap_or(false);
            if ok {
                return true;
            }
            if attempt < 39 {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        }
        false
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

fn supertree_with_env(cwd: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(bin());
    command.current_dir(cwd).args(args);
    for (key, value) in envs {
        command.env(key, value);
    }
    command
        .output()
        .unwrap_or_else(|e| panic!("spawn supertree {args:?}: {e}"))
}

fn supertree_ok_with_env(cwd: &Path, args: &[&str], envs: &[(&str, &str)]) -> String {
    let output = supertree_with_env(cwd, args, envs);
    assert!(
        output.status.success(),
        "supertree {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn supertree_with_input(cwd: &Path, args: &[&str], input: &[u8]) -> Output {
    use std::io::Write;
    use std::process::Stdio;

    let mut child = Command::new(bin())
        .current_dir(cwd)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn supertree {args:?}: {e}"));
    {
        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin.write_all(input).unwrap();
    }
    child.wait_with_output().unwrap()
}

fn make_repo(sandbox: &Sandbox) -> PathBuf {
    let repo = sandbox.root.join("demo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join(".gitignore"), "node_modules/\n.env.local\n").unwrap();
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
    assert!(supertree_ok(&repo, &["trash"]).contains("alpha"));
    let restored = supertree_ok(&repo, &["restore", "alpha"]);
    assert_eq!(PathBuf::from(restored), alpha_path);
    assert_eq!(
        fs::read_to_string(alpha_path.join("src/a.txt")).unwrap(),
        "dirty\n"
    );
    fs::write(alpha_path.join("src/a.txt"), "v1\n").unwrap();
    assert_eq!(git_ok(&alpha_path, &["status", "--porcelain"]), "");

    assert!(
        supertree(&repo, &["rm", "alpha", "--delete-branch"])
            .status
            .success()
    );
    assert_eq!(git_ok(&repo, &["branch", "--list", "alpha"]), "");
    let restored = supertree_ok(&repo, &["restore", "alpha"]);
    assert_eq!(PathBuf::from(restored), alpha_path);
    assert_eq!(git_ok(&alpha_path, &["branch", "--show-current"]), "alpha");
    assert_eq!(git_ok(&alpha_path, &["status", "--porcelain"]), "");

    assert!(
        supertree(&repo, &["rm", "beta", "--delete-branch"])
            .status
            .success()
    );
    assert!(!clone_root.join("beta").exists());
    assert_eq!(git_ok(&repo, &["branch", "--list", "beta"]), "");
    let restored = supertree_ok(&repo, &["restore", "beta"]);
    assert_eq!(PathBuf::from(restored), clone_root.join("beta/demo"));
    assert!(git_ok(&repo, &["branch", "--list", "beta"]).contains("beta"));
    assert!(git_ok(&repo, &["rev-parse", "--verify", "refs/heads/beta"]).len() >= 40);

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
    assert!(
        supertree(&repo, &["rm", "alpha", "--delete-branch"])
            .status
            .success()
    );
    assert!(
        supertree(&repo, &["rm", "beta", "--delete-branch"])
            .status
            .success()
    );
    assert!(supertree_ok(&repo, &["trash"]).contains("post"));
    assert!(!supertree(&repo, &["deinit"]).status.success());
    assert!(supertree(&repo, &["trash", "empty"]).status.success());
    assert!(trash_empty(&repo));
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

#[test]
fn copy_existing_base_fork_and_trash_restore_by_id() {
    let sandbox = Sandbox::new("features");
    let repo = make_repo(&sandbox);
    let clone_root = sandbox.root.join("demo.supertree");
    fs::write(repo.join(".env.local"), "A=1\n").unwrap();
    let init = supertree(
        &repo,
        &[
            "init",
            "--size",
            "2g",
            "--pool",
            "1",
            "--warm",
            WARM,
            "--copy",
            ".env.local",
        ],
    );
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let c1 = git_ok(&repo, &["rev-parse", "HEAD"]);
    assert!(git(&repo, &["branch", "side", &c1]).status.success());
    fs::write(repo.join("src/a.txt"), "v2\n").unwrap();
    assert!(git(&repo, &["add", "-A"]).status.success());
    assert!(git(&repo, &["commit", "-qm", "c2"]).status.success());
    let c2 = git_ok(&repo, &["rev-parse", "HEAD"]);

    let alpha = PathBuf::from(supertree_ok(&repo, &["new", "alpha"]));
    assert_eq!(
        fs::read_to_string(alpha.join(".env.local")).unwrap(),
        "A=1\n"
    );

    fs::write(repo.join(".env.local"), "A=2\n").unwrap();
    let beta = PathBuf::from(supertree_ok(&repo, &["new", "beta"]));
    assert_eq!(
        fs::read_to_string(beta.join(".env.local")).unwrap(),
        "A=2\n"
    );
    assert_eq!(
        fs::read_to_string(alpha.join(".env.local")).unwrap(),
        "A=1\n"
    );

    let side = PathBuf::from(supertree_ok(&repo, &["new", "side", "--existing"]));
    assert_eq!(side, clone_root.join("side/demo"));
    assert_eq!(git_ok(&side, &["branch", "--show-current"]), "side");
    assert_eq!(git_ok(&side, &["rev-parse", "HEAD"]), c1);
    assert_eq!(git_ok(&side, &["status", "--porcelain"]), "");
    assert_eq!(
        fs::read_to_string(side.join(".env.local")).unwrap(),
        "A=2\n"
    );
    assert_eq!(
        fs::read_to_string(side.join("node_modules/x.js")).unwrap(),
        "installed\n"
    );
    assert!(
        !supertree(&repo, &["new", "side", "--existing", "--name", "side2"])
            .status
            .success()
    );
    assert!(
        !supertree(&repo, &["new", "main", "--existing", "--name", "main2"])
            .status
            .success()
    );

    let based = PathBuf::from(supertree_ok(&repo, &["new", "from-base", "--base", &c2]));
    assert_eq!(git_ok(&based, &["rev-parse", "HEAD"]), c2);
    assert_eq!(fs::read_to_string(based.join("src/a.txt")).unwrap(), "v2\n");
    assert_eq!(git_ok(&based, &["status", "--porcelain"]), "");
    assert_eq!(
        fs::read_to_string(based.join(".env.local")).unwrap(),
        "A=2\n"
    );

    fs::write(beta.join("src/b.txt"), "from-beta\n").unwrap();
    assert!(git(&beta, &["add", "-A"]).status.success());
    assert!(git(&beta, &["commit", "-qm", "beta work"]).status.success());
    let beta_head = git_ok(&beta, &["rev-parse", "HEAD"]);
    fs::write(beta.join("src/a.txt"), "dirty-fork\n").unwrap();
    let fork = PathBuf::from(supertree_ok(
        &repo,
        &["fork", "beta", "fork-branch", "--name", "fork1"],
    ));
    assert_eq!(fork, clone_root.join("fork1/demo"));
    assert_eq!(git_ok(&fork, &["rev-parse", "HEAD"]), beta_head);
    assert_eq!(git_ok(&fork, &["branch", "--show-current"]), "fork-branch");
    assert_eq!(
        fs::read_to_string(fork.join("src/b.txt")).unwrap(),
        "from-beta\n"
    );
    assert_eq!(
        fs::read_to_string(fork.join("src/a.txt")).unwrap(),
        "dirty-fork\n"
    );
    assert_eq!(git_ok(&fork, &["status", "--porcelain"]), "M src/a.txt");
    assert_eq!(
        fs::read_to_string(fork.join("node_modules/x.js")).unwrap(),
        "installed\n"
    );

    assert!(
        supertree(&repo, &["rm", "fork1", "--force"])
            .status
            .success()
    );
    assert!(!fork.exists());
    let trash = supertree_ok(&repo, &["trash"]);
    let id = trash
        .lines()
        .nth(1)
        .and_then(|line| line.split_whitespace().next())
        .expect("trash row")
        .to_string();
    let restored = PathBuf::from(supertree_ok(&repo, &["restore", &id]));
    assert_eq!(restored, fork);
    assert_eq!(
        fs::read_to_string(restored.join("src/a.txt")).unwrap(),
        "dirty-fork\n"
    );
    assert_eq!(git_ok(&restored, &["status", "--porcelain"]), "M src/a.txt");

    let du = supertree_ok(&repo, &["du"]);
    assert!(du.contains("fork1"));
    assert!(du.contains("total:"));
    let gc = supertree_ok(&repo, &["gc"]);
    assert!(gc.contains("checked"));

    for name in ["alpha", "beta", "side", "from-base", "fork1"] {
        assert!(
            supertree(&repo, &["rm", name, "--force", "--delete-branch"])
                .status
                .success(),
            "rm {name}"
        );
    }
    assert!(supertree(&repo, &["trash", "empty"]).status.success());
    assert!(supertree(&repo, &["deinit"]).status.success());
}

#[test]
fn incremental_refresh_and_full_refresh_cli() {
    let sandbox = Sandbox::new("incremental");
    let repo = make_repo(&sandbox);
    fs::write(repo.join("src/b.txt"), "b1\n").unwrap();
    assert!(git(&repo, &["add", "-A"]).status.success());
    assert!(git(&repo, &["commit", "-qm", "add b"]).status.success());
    let init = supertree(
        &repo,
        &[
            "init",
            "--size",
            "2g",
            "--pool",
            "1",
            "--warm",
            "mkdir -p node_modules && printf 1 >> node_modules/package-count && echo installed > node_modules/x.js",
            "--watch",
            "src/b.txt",
            "--warm",
            "printf 1 >> node_modules/build-count && echo build > node_modules/build.txt",
            "--watch",
            "src/a.txt",
        ],
    );
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let first = PathBuf::from(supertree_ok(&repo, &["new", "first"]));
    assert_eq!(
        fs::read_to_string(first.join("node_modules/package-count")).unwrap(),
        "1"
    );
    assert_eq!(
        fs::read_to_string(first.join("node_modules/build-count")).unwrap(),
        "1"
    );
    assert!(
        supertree(&repo, &["rm", "first", "--delete-branch"])
            .status
            .success()
    );
    assert!(supertree(&repo, &["trash", "empty"]).status.success());

    fs::write(repo.join("src/a.txt"), "v2\n").unwrap();
    assert!(git(&repo, &["add", "-A"]).status.success());
    assert!(git(&repo, &["commit", "-qm", "change a"]).status.success());
    let refresh = supertree(&repo, &["refresh"]);
    assert!(
        refresh.status.success(),
        "refresh failed: {}",
        String::from_utf8_lossy(&refresh.stderr)
    );
    let after = PathBuf::from(supertree_ok(&repo, &["new", "after"]));
    assert_eq!(
        fs::read_to_string(after.join("node_modules/package-count")).unwrap(),
        "1"
    );
    assert_eq!(
        fs::read_to_string(after.join("node_modules/build-count")).unwrap(),
        "11"
    );
    assert_eq!(
        fs::read_to_string(after.join("node_modules/build.txt")).unwrap(),
        "build\n"
    );
    assert_eq!(fs::read_to_string(after.join("src/a.txt")).unwrap(), "v2\n");
    assert_eq!(git_ok(&after, &["status", "--porcelain"]), "");
    assert!(
        supertree(&repo, &["rm", "after", "--delete-branch"])
            .status
            .success()
    );
    assert!(supertree(&repo, &["trash", "empty"]).status.success());

    let full = supertree(&repo, &["refresh", "--full"]);
    assert!(
        full.status.success(),
        "full refresh failed: {}",
        String::from_utf8_lossy(&full.stderr)
    );
    let clean = PathBuf::from(supertree_ok(&repo, &["new", "clean"]));
    assert_eq!(
        fs::read_to_string(clean.join("node_modules/package-count")).unwrap(),
        "1"
    );
    assert_eq!(
        fs::read_to_string(clean.join("node_modules/build-count")).unwrap(),
        "1"
    );
    assert_eq!(
        fs::read_to_string(clean.join("node_modules/build.txt")).unwrap(),
        "build\n"
    );
    assert!(
        supertree(&repo, &["rm", "clean", "--delete-branch"])
            .status
            .success()
    );
    assert!(supertree(&repo, &["trash", "empty"]).status.success());
    let deinit = supertree(&repo, &["deinit"]);
    assert!(
        deinit.status.success(),
        "deinit failed: {}",
        String::from_utf8_lossy(&deinit.stderr)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn directory_fallback_backend_lifecycle() {
    let sandbox = Sandbox::new("dirbackend");
    let repo = make_repo(&sandbox);
    let envs = [("SUPERTREE_BACKEND", "dir")];
    let clone_root = sandbox.root.join("demo.supertree");
    assert!(
        supertree_with_env(
            &repo,
            &["init", "--size", "2g", "--pool", "1", "--warm", WARM],
            &envs
        )
        .status
        .success()
    );
    assert_eq!(
        fs::read_to_string(repo.join(".git/supertree/backend"))
            .unwrap()
            .trim(),
        "dir"
    );
    let first = PathBuf::from(supertree_ok_with_env(&repo, &["new", "first"], &envs));
    assert_eq!(first, clone_root.join("first/demo"));
    assert_eq!(git_ok(&first, &["status", "--porcelain"]), "");
    assert_eq!(
        fs::read_to_string(first.join("node_modules/x.js")).unwrap(),
        "installed\n"
    );
    let du = supertree_ok_with_env(&repo, &["du"], &envs);
    assert!(du.contains("first"));
    fs::write(first.join("src/a.txt"), "dir-snap\n").unwrap();
    let cp = supertree_ok_with_env(&repo, &["checkpoint", "first"], &envs);
    assert!(supertree_ok_with_env(&repo, &["checkpoints", "first"], &envs).contains(&cp));
    fs::write(first.join("src/a.txt"), "dir-after\n").unwrap();
    assert!(
        supertree_with_env(&repo, &["rewind", "first", &cp], &envs)
            .status
            .success()
    );
    assert_eq!(
        fs::read_to_string(first.join("src/a.txt")).unwrap(),
        "dir-snap\n"
    );
    assert!(
        supertree_with_env(&repo, &["checkpoint-drop", "first", &cp], &envs)
            .status
            .success()
    );
    assert!(
        supertree_with_env(&repo, &["rm", "first", "--force", "--delete-branch"], &envs)
            .status
            .success()
    );
    assert!(
        supertree_with_env(&repo, &["trash", "empty"], &envs)
            .status
            .success()
    );
    fs::write(repo.join("src/a.txt"), "v2\n").unwrap();
    assert!(git(&repo, &["add", "-A"]).status.success());
    assert!(git(&repo, &["commit", "-qm", "c2"]).status.success());
    assert!(
        supertree_with_env(&repo, &["refresh"], &envs)
            .status
            .success()
    );
    let second = PathBuf::from(supertree_ok_with_env(&repo, &["new", "second"], &envs));
    assert_eq!(
        fs::read_to_string(second.join("src/a.txt")).unwrap(),
        "v2\n"
    );
    let fork = PathBuf::from(supertree_ok_with_env(
        &repo,
        &["fork", "second", "fork-branch", "--name", "fork1"],
        &envs,
    ));
    assert_eq!(fs::read_to_string(fork.join("src/a.txt")).unwrap(), "v2\n");
    assert!(
        supertree_with_env(&repo, &["rm", "fork1", "--force"], &envs)
            .status
            .success()
    );
    let restored = PathBuf::from(supertree_ok_with_env(&repo, &["restore", "fork1"], &envs));
    assert_eq!(restored, fork);
    for name in ["second", "fork1"] {
        assert!(
            supertree_with_env(&repo, &["rm", name, "--force", "--delete-branch"], &envs)
                .status
                .success()
        );
    }
    assert!(
        supertree_with_env(&repo, &["trash", "empty"], &envs)
            .status
            .success()
    );
    assert!(
        supertree_with_env(&repo, &["deinit"], &envs)
            .status
            .success()
    );
    assert!(!repo.join(".git/supertree").exists());
}

#[test]
fn checkpoint_and_rewind_cli() {
    let sandbox = Sandbox::new("checkpoint");
    let repo = make_repo(&sandbox);
    let init = supertree(
        &repo,
        &["init", "--size", "2g", "--pool", "1", "--warm", WARM],
    );
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let wt = PathBuf::from(supertree_ok(&repo, &["new", "b1"]));
    let c1 = git_ok(&wt, &["rev-parse", "HEAD"]);
    fs::write(wt.join("src/a.txt"), "snap1\n").unwrap();
    let id1 = supertree_ok(&repo, &["checkpoint", "b1", "--label", "first"]);
    assert!(id1.len() >= 8);
    let listed = supertree_ok(&repo, &["checkpoints", "b1"]);
    assert!(listed.contains(&id1));
    assert!(listed.contains("first"));

    assert!(git(&wt, &["add", "-A"]).status.success());
    assert!(git(&wt, &["commit", "-qm", "c2"]).status.success());
    let c2 = git_ok(&wt, &["rev-parse", "HEAD"]);
    assert_ne!(c1, c2);
    fs::write(wt.join("src/a.txt"), "snap2\n").unwrap();
    let id2 = supertree_ok(&repo, &["checkpoint", "b1"]);
    assert_ne!(id1, id2);

    fs::write(wt.join("src/a.txt"), "after\n").unwrap();
    let rewind1 = supertree(&repo, &["rewind", "b1", &id1]);
    assert!(
        rewind1.status.success(),
        "rewind1 failed: {}",
        String::from_utf8_lossy(&rewind1.stderr)
    );
    assert_eq!(git_ok(&wt, &["rev-parse", "HEAD"]), c1);
    assert_eq!(fs::read_to_string(wt.join("src/a.txt")).unwrap(), "snap1\n");
    assert!(git_ok(&wt, &["status", "--porcelain"]).contains("src/a.txt"));
    assert_eq!(
        fs::read_to_string(wt.join("node_modules/x.js")).unwrap(),
        "installed\n"
    );

    assert!(supertree(&repo, &["rewind", "b1", &id2]).status.success());
    assert_eq!(git_ok(&wt, &["rev-parse", "HEAD"]), c2);
    assert_eq!(git_ok(&wt, &["log", "-1", "--format=%s"]), "c2");
    assert_eq!(fs::read_to_string(wt.join("src/a.txt")).unwrap(), "snap2\n");
    let st = git_ok(&wt, &["status", "--porcelain"]);
    let head_content = git_ok(&wt, &["show", "HEAD:src/a.txt"]);
    assert!(
        st.contains("src/a.txt"),
        "status was {st:?}; head={head_content:?}"
    );

    assert!(supertree(&repo, &["rewind", "b1", &id1]).status.success());
    assert_eq!(git_ok(&wt, &["rev-parse", "HEAD"]), c1);
    assert!(
        supertree(&repo, &["checkpoint-drop", "b1", &id1])
            .status
            .success()
    );
    assert!(!supertree(&repo, &["rewind", "b1", &id1]).status.success());

    let removed = supertree(&repo, &["rm", "b1", "--force", "--delete-branch"]);
    assert!(removed.status.success());
    assert!(supertree(&repo, &["trash", "empty"]).status.success());
    assert!(supertree(&repo, &["deinit"]).status.success());
}

#[test]
fn hooks_setup_and_context_cli() {
    let sandbox = Sandbox::new("hooks");
    let repo = make_repo(&sandbox);
    let before = supertree(&repo, &["hook", "context"]);
    assert!(
        before.status.success(),
        "hook context failed: {}",
        String::from_utf8_lossy(&before.stderr)
    );
    assert!(before.stdout.is_empty());
    let init = supertree(
        &repo,
        &["init", "--size", "2g", "--pool", "1", "--warm", WARM],
    );
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let alpha = PathBuf::from(supertree_ok(&repo, &["new", "alpha"]));
    let context = supertree_ok(&repo, &["hook", "context"]);
    assert!(context.contains("repo `demo`, golden generation 1"));
    assert!(context.contains("current checkout: main checkout"));
    assert!(context.contains("clones: 1"));
    assert!(context.contains("- alpha [branch alpha] mounted:"));
    assert!(context.contains("rules:"));
    assert!(context.contains("supertree new"));
    assert!(context.contains("supertree checkpoint"));
    assert!(context.contains("supertree rewind"));
    let clone_context = supertree_ok(&alpha, &["hook", "context"]);
    assert!(clone_context.contains("current checkout: clone `alpha` (branch `alpha`)"));
    let outside = supertree(&sandbox.root, &["hook", "context"]);
    assert!(
        outside.status.success(),
        "hook context outside failed: {}",
        String::from_utf8_lossy(&outside.stderr)
    );
    assert!(outside.stdout.is_empty());

    let installed = supertree_ok(&repo, &["hooks", "install", "--target", "claude"]);
    assert!(installed.contains("hook target claude (project): installed"));
    let script = repo.join(".claude/hooks/supertree-context.sh");
    let settings = repo.join(".claude/settings.local.json");
    assert!(script.is_file());
    assert!(settings.is_file());
    assert_ne!(
        fs::metadata(&script).unwrap().permissions().mode() & 0o111,
        0
    );
    let script_text = fs::read_to_string(&script).unwrap();
    assert!(script_text.contains("# supertree session hook v1"));
    assert!(script_text.contains("hook context"));
    let settings_text = fs::read_to_string(&settings).unwrap();
    assert_eq!(
        settings_text,
        supertree_core::hooks::render_claude_settings(&script).unwrap()
    );
    let status = supertree_ok(&repo, &["hooks", "status", "--target", "claude"]);
    assert!(status.contains("hook target claude (project): installed"));
    let hook = Command::new(&script)
        .current_dir(&repo)
        .output()
        .expect("run hook script");
    assert!(
        hook.status.success(),
        "hook script failed: {}",
        String::from_utf8_lossy(&hook.stderr)
    );
    let hook_text = String::from_utf8_lossy(&hook.stdout);
    assert!(hook_text.contains("repo `demo`"));
    assert!(hook_text.contains("current checkout: main checkout"));
    let hook_clone = Command::new(&script)
        .current_dir(&alpha)
        .output()
        .expect("run hook script in clone");
    assert!(hook_clone.status.success());
    assert!(String::from_utf8_lossy(&hook_clone.stdout).contains("clone `alpha`"));

    let again = supertree_ok(&repo, &["hooks", "install", "--target", "claude"]);
    assert!(again.contains("already installed"));
    fs::write(&settings, "{}\n").unwrap();
    let refused = supertree(&repo, &["hooks", "install", "--target", "claude"]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr)
            .contains("refusing to overwrite existing Claude settings")
    );
    assert_eq!(fs::read_to_string(&settings).unwrap(), "{}\n");
    let uninstall_refused = supertree(&repo, &["hooks", "uninstall"]);
    assert!(!uninstall_refused.status.success());
    assert!(
        String::from_utf8_lossy(&uninstall_refused.stderr)
            .contains("refusing to remove modified Claude settings")
    );
    assert!(script.is_file());
    assert!(settings.is_file());
    fs::write(&settings, &settings_text).unwrap();
    let uninstalled = supertree_ok(&repo, &["hooks", "uninstall"]);
    assert!(uninstalled.contains("hook target claude (project): removed"));
    assert!(!script.exists());
    assert!(!settings.exists());
    assert!(supertree_ok(&repo, &["hooks", "status"]).contains("not installed"));

    let home = sandbox.root.join("home");
    fs::create_dir_all(&home).unwrap();
    let envs = [("HOME", home.to_str().unwrap())];
    let user_install = supertree_ok_with_env(
        &repo,
        &["hooks", "install", "--scope", "user", "--target", "claude"],
        &envs,
    );
    assert!(user_install.contains("hook target claude (user): installed"));
    let user_script = home.join(".claude/hooks/supertree-context.sh");
    let user_settings = home.join(".claude/settings.json");
    assert!(user_script.is_file());
    assert!(user_settings.is_file());
    let user_hook = Command::new(&user_script)
        .current_dir(&repo)
        .output()
        .expect("run user hook script");
    assert!(user_hook.status.success());
    assert!(String::from_utf8_lossy(&user_hook.stdout).contains("repo `demo`"));
    let user_uninstall = supertree_ok_with_env(
        &repo,
        &["hooks", "uninstall", "--scope=user", "--target=claude"],
        &envs,
    );
    assert!(user_uninstall.contains("hook target claude (user): removed"));
    assert!(!user_script.exists());
    assert!(!user_settings.exists());
    assert!(
        !supertree(&repo, &["hooks", "install", "--target", "other"])
            .status
            .success()
    );

    let opencode = supertree_ok(&repo, &["hooks", "install", "--target", "opencode"]);
    assert!(opencode.contains("hook target opencode (project): installed"));
    let plugin = repo.join(".opencode/plugins/supertree.js");
    assert!(plugin.is_file());
    let plugin_text = fs::read_to_string(&plugin).unwrap();
    assert!(plugin_text.contains("// Managed by supertree"));
    assert!(plugin_text.contains("Plugin.define"));
    assert!(plugin_text.contains("session.hook(\"context\""));
    assert!(plugin_text.contains("\"hook\", \"context\""));
    assert!(
        supertree_ok(&repo, &["hooks", "status", "--target", "opencode"]).contains("installed")
    );
    assert!(
        supertree_ok(&repo, &["hooks", "install", "--target", "opencode"])
            .contains("already installed")
    );
    fs::write(&plugin, "// user edit\n").unwrap();
    let refused_plugin = supertree(&repo, &["hooks", "uninstall", "--target", "opencode"]);
    assert!(!refused_plugin.status.success());
    assert!(
        String::from_utf8_lossy(&refused_plugin.stderr)
            .contains("refusing to remove modified opencode hook")
    );
    assert_eq!(fs::read_to_string(&plugin).unwrap(), "// user edit\n");
    fs::remove_file(&plugin).unwrap();
    assert!(
        supertree(&repo, &["hooks", "uninstall", "--target", "opencode"])
            .status
            .success()
    );

    let user_opencode = supertree_ok_with_env(
        &repo,
        &[
            "hooks", "install", "--scope", "user", "--target", "opencode",
        ],
        &envs,
    );
    assert!(user_opencode.contains("hook target opencode (user): installed"));
    let user_plugin = home.join(".config/opencode/plugins/supertree.js");
    assert!(user_plugin.is_file());
    assert!(
        supertree_ok_with_env(
            &repo,
            &[
                "hooks",
                "uninstall",
                "--scope",
                "user",
                "--target",
                "opencode"
            ],
            &envs
        )
        .contains("hook target opencode (user): removed")
    );
    assert!(!user_plugin.exists());

    assert!(
        supertree(&repo, &["rm", "alpha", "--force", "--delete-branch"])
            .status
            .success()
    );
    assert!(supertree(&repo, &["trash", "empty"]).status.success());
    assert!(supertree(&repo, &["deinit"]).status.success());
}

#[test]
fn tui_scripted_mount_refresh_remove_cli() {
    let sandbox = Sandbox::new("tui");
    let repo = make_repo(&sandbox);
    let clone_root = sandbox.root.join("demo.supertree");
    let init = supertree(
        &repo,
        &["init", "--size", "2g", "--pool", "1", "--warm", WARM],
    );
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let alpha = PathBuf::from(supertree_ok(&repo, &["new", "alpha"]));
    let beta = PathBuf::from(supertree_ok(&repo, &["new", "beta"]));
    assert!(detach_clone_for_test(
        &clone_root,
        &clone_root.join("alpha")
    ));
    assert!(supertree_ok(&repo, &["ls"]).contains("detached"));

    let mounted = supertree_with_input(&repo, &["tui"], b"mrq");
    assert!(
        mounted.status.success(),
        "tui mount failed: {}",
        String::from_utf8_lossy(&mounted.stderr)
    );
    let mounted_text = String::from_utf8_lossy(&mounted.stdout);
    assert!(mounted_text.contains("supertree tui: 2 clone(s)"));
    assert!(mounted_text.contains("mounted `alpha`"));
    assert!(mounted_text.contains("refreshed: 2 clone(s)"));
    let list = supertree_ok(&repo, &["ls"]);
    assert!(
        list.lines()
            .any(|line| line.starts_with("alpha") && line.contains("mounted")),
        "list was {list:?}"
    );

    let removed = supertree_with_input(&repo, &["tui"], b"jdyq");
    assert!(
        removed.status.success(),
        "tui remove failed: {}",
        String::from_utf8_lossy(&removed.stderr)
    );
    let removed_text = String::from_utf8_lossy(&removed.stdout);
    assert!(removed_text.contains("remove `beta`? press y to confirm"));
    assert!(removed_text.contains("removed `beta` to trash"));
    assert!(!beta.exists());
    assert!(!supertree_ok(&repo, &["ls"]).contains("beta"));
    assert!(supertree_ok(&repo, &["trash"]).contains("beta"));

    fs::write(alpha.join("src/a.txt"), "dirty\n").unwrap();
    let refused = supertree_with_input(&repo, &["tui"], b"dyq");
    assert!(
        refused.status.success(),
        "tui dirty remove failed: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
    let refused_text = String::from_utf8_lossy(&refused.stdout);
    assert!(refused_text.contains("remove failed:"));
    assert!(refused_text.contains("uncommitted changes"));
    assert!(alpha.join("src/a.txt").is_file());
    fs::write(alpha.join("src/a.txt"), "v1\n").unwrap();

    assert!(
        supertree(&repo, &["rm", "alpha", "--force", "--delete-branch"])
            .status
            .success()
    );
    assert!(supertree(&repo, &["trash", "empty"]).status.success());
    assert!(supertree(&repo, &["deinit"]).status.success());
}

#[test]
fn copy_directories_and_glob_patterns_cli() {
    let sandbox = Sandbox::new("copyglob");
    let repo = make_repo(&sandbox);
    fs::write(repo.join(".gitignore"), "node_modules/\n.env*\nsecrets/\n").unwrap();
    assert!(git(&repo, &["add", ".gitignore"]).status.success());
    assert!(
        git(&repo, &["commit", "-qm", "ignore local copy sources"])
            .status
            .success()
    );
    fs::write(repo.join(".env.local"), "A=1\n").unwrap();
    fs::write(repo.join(".env.staging"), "STAGE=1\n").unwrap();
    fs::create_dir_all(repo.join("secrets/config/nested")).unwrap();
    fs::create_dir_all(repo.join("secrets/config/empty")).unwrap();
    fs::create_dir_all(repo.join("secrets/deep/one")).unwrap();
    fs::create_dir_all(repo.join("secrets/deep/two")).unwrap();
    fs::write(repo.join("secrets/config/app.toml"), "app=1\n").unwrap();
    fs::write(repo.join("secrets/config/nested/n.conf"), "n=1\n").unwrap();
    fs::write(repo.join("secrets/root.txt"), "root\n").unwrap();
    fs::write(repo.join("secrets/root2.txt"), "root2\n").unwrap();
    fs::write(repo.join("secrets/root.log"), "log\n").unwrap();
    fs::write(repo.join("secrets/top.json"), "top\n").unwrap();
    fs::write(repo.join("secrets/deep/one/a.json"), "a\n").unwrap();
    fs::write(repo.join("secrets/deep/two/b.json"), "b\n").unwrap();
    fs::write(repo.join("secrets/deep/two/c.txt"), "c\n").unwrap();
    std::os::unix::fs::symlink("../root.txt", repo.join("secrets/config/link")).unwrap();
    let init = supertree(
        &repo,
        &[
            "init",
            "--size",
            "2g",
            "--pool",
            "1",
            "--warm",
            WARM,
            "--copy",
            ".env*",
            "--copy",
            "secrets/config",
            "--copy",
            "secrets/*.txt",
            "--copy",
            "secrets/**/*.json",
            "--copy",
            "secrets/missing/*.txt",
        ],
    );
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let first = PathBuf::from(supertree_ok(&repo, &["new", "glob1"]));
    assert_eq!(
        fs::read_to_string(first.join(".env.local")).unwrap(),
        "A=1\n"
    );
    assert_eq!(
        fs::read_to_string(first.join(".env.staging")).unwrap(),
        "STAGE=1\n"
    );
    assert_eq!(
        fs::read_to_string(first.join("secrets/config/app.toml")).unwrap(),
        "app=1\n"
    );
    assert_eq!(
        fs::read_to_string(first.join("secrets/config/nested/n.conf")).unwrap(),
        "n=1\n"
    );
    assert!(first.join("secrets/config/empty").is_dir());
    let link = first.join("secrets/config/link");
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(&link).unwrap(), PathBuf::from("../root.txt"));
    assert_eq!(
        fs::read_to_string(first.join("secrets/root.txt")).unwrap(),
        "root\n"
    );
    assert_eq!(
        fs::read_to_string(first.join("secrets/root2.txt")).unwrap(),
        "root2\n"
    );
    assert!(!first.join("secrets/root.log").exists());
    assert_eq!(
        fs::read_to_string(first.join("secrets/top.json")).unwrap(),
        "top\n"
    );
    assert_eq!(
        fs::read_to_string(first.join("secrets/deep/one/a.json")).unwrap(),
        "a\n"
    );
    assert_eq!(
        fs::read_to_string(first.join("secrets/deep/two/b.json")).unwrap(),
        "b\n"
    );
    assert!(!first.join("secrets/deep/two/c.txt").exists());
    assert_eq!(git_ok(&first, &["status", "--porcelain"]), "");

    fs::write(repo.join(".env.local"), "A=2\n").unwrap();
    fs::write(repo.join("secrets/config/app.toml"), "app=2\n").unwrap();
    let second = PathBuf::from(supertree_ok(&repo, &["new", "glob2"]));
    assert_eq!(
        fs::read_to_string(second.join(".env.local")).unwrap(),
        "A=2\n"
    );
    assert_eq!(
        fs::read_to_string(second.join("secrets/config/app.toml")).unwrap(),
        "app=2\n"
    );
    assert_eq!(
        fs::read_to_string(first.join(".env.local")).unwrap(),
        "A=1\n"
    );
    assert_eq!(
        fs::read_to_string(first.join("secrets/config/app.toml")).unwrap(),
        "app=1\n"
    );
    for name in ["glob1", "glob2"] {
        assert!(
            supertree(&repo, &["rm", name, "--force", "--delete-branch"])
                .status
                .success(),
            "rm {name}"
        );
    }
    assert!(supertree(&repo, &["trash", "empty"]).status.success());
    assert!(supertree(&repo, &["deinit"]).status.success());
}

#[test]
fn gc_cleans_interrupted_create_branches_cli() {
    use supertree_core::model::CreatingMeta;

    let sandbox = Sandbox::new("orphan");
    let repo = make_repo(&sandbox);
    let state = repo.join(".git/supertree");
    let init = supertree(
        &repo,
        &["init", "--size", "2g", "--pool", "1", "--warm", WARM],
    );
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let c1 = git_ok(&repo, &["rev-parse", "HEAD"]);
    let keeper = PathBuf::from(supertree_ok(&repo, &["new", "keeper"]));
    let keeper_marker =
        CreatingMeta::load(&state.join("clones/keeper/creating")).expect("creating marker");
    assert_eq!(keeper_marker.branch, "keeper");
    assert_eq!(keeper_marker.head, c1);

    fs::write(repo.join("src/a.txt"), "v2\n").unwrap();
    assert!(git(&repo, &["add", "-A"]).status.success());
    assert!(git(&repo, &["commit", "-qm", "c2"]).status.success());
    let c2 = git_ok(&repo, &["rev-parse", "HEAD"]);
    assert!(git(&repo, &["branch", "orphan", &c1]).status.success());
    assert!(git(&repo, &["branch", "moved", &c1]).status.success());
    for (name, branch, head) in [
        ("orphan", "orphan", c1.as_str()),
        ("moved", "moved", c1.as_str()),
        ("held-main", "main", c2.as_str()),
    ] {
        let stale = state.join("clones").join(name);
        fs::create_dir_all(&stale).unwrap();
        CreatingMeta {
            branch: branch.to_string(),
            head: head.to_string(),
        }
        .save(&stale.join("creating"))
        .unwrap();
    }
    assert!(
        git(&repo, &["update-ref", "refs/heads/moved", &c2, &c1])
            .status
            .success()
    );
    assert!(git(&repo, &["branch", "corrupt", &c1]).status.success());
    let corrupt_state = state.join("clones/corrupt");
    fs::create_dir_all(&corrupt_state).unwrap();
    fs::write(corrupt_state.join("creating"), b"corrupt marker\n").unwrap();

    let gc = supertree_ok(&repo, &["gc"]);
    assert!(gc.contains("checked"), "gc output: {gc}");
    assert_eq!(git_ok(&repo, &["branch", "--list", "orphan"]), "");
    assert_eq!(git_ok(&repo, &["rev-parse", "moved"]), c2);
    assert_eq!(git_ok(&repo, &["rev-parse", "main"]), c2);
    assert_eq!(git_ok(&repo, &["rev-parse", "corrupt"]), c1);
    for name in ["orphan", "moved", "held-main", "corrupt"] {
        assert!(
            !state.join("clones").join(name).exists(),
            "stale state {name} was not removed"
        );
    }
    assert_eq!(git_ok(&keeper, &["branch", "--show-current"]), "keeper");
    assert_eq!(git_ok(&keeper, &["status", "--porcelain"]), "");
    assert!(state.join("clones/keeper/meta").is_file());

    assert!(
        supertree(&repo, &["rm", "keeper", "--force", "--delete-branch"])
            .status
            .success()
    );
    assert!(supertree(&repo, &["trash", "empty"]).status.success());
    assert!(supertree(&repo, &["deinit"]).status.success());
}

#[test]
fn service_install_status_uninstall_and_maintain_cli() {
    let sandbox = Sandbox::new("service");
    let repo = make_repo(&sandbox);
    let init = supertree(
        &repo,
        &["init", "--size", "2g", "--pool", "1", "--warm", WARM],
    );
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let fakebin = sandbox.root.join("fakebin");
    fs::create_dir_all(&fakebin).unwrap();
    let home = sandbox.root.join("home");
    fs::create_dir_all(&home).unwrap();
    let command_log = sandbox.root.join("service-commands.log");
    let tool = if cfg!(target_os = "macos") {
        "launchctl"
    } else {
        "systemctl"
    };
    let script = fakebin.join(tool);
    fs::write(
        &script,
        format!(
            "#!/bin/sh\necho \"$@\" >> \"{}\"\nexit 0\n",
            command_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let path_value = format!(
        "{}:{}",
        fakebin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let xdg = home.join(".config");
    let envs = [
        ("HOME", home.to_str().unwrap()),
        ("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
        ("PATH", path_value.as_str()),
    ];
    let installed = supertree_with_env(&repo, &["service", "install", "--interval", "15"], &envs);
    assert!(
        installed.status.success(),
        "install failed: {}",
        String::from_utf8_lossy(&installed.stderr)
    );
    let canonical_repo = repo.canonicalize().unwrap();
    let key = supertree_core::service::repo_key(&canonical_repo);
    #[cfg(target_os = "macos")]
    {
        let plist = home
            .join("Library/LaunchAgents")
            .join(format!("com.supertree.maintain.{key}.plist"));
        let text = fs::read_to_string(&plist).unwrap();
        assert!(text.contains("--refresh"));
        assert!(text.contains("<integer>900</integer>"));
        assert!(text.contains("maintain"));
        let lint = Command::new("plutil")
            .arg("-lint")
            .arg(&plist)
            .output()
            .unwrap();
        assert!(
            lint.status.success(),
            "plist lint failed: {}",
            String::from_utf8_lossy(&lint.stdout)
        );
        let log = fs::read_to_string(&command_log).unwrap();
        assert!(log.contains("bootstrap"));
        assert!(log.contains(&plist.to_string_lossy().to_string()));
    }
    #[cfg(target_os = "linux")]
    {
        let unit = home
            .join(".config/systemd/user")
            .join(format!("supertree-maintain-{key}.service"));
        let timer = home
            .join(".config/systemd/user")
            .join(format!("supertree-maintain-{key}.timer"));
        let service_text = fs::read_to_string(&unit).unwrap();
        let timer_text = fs::read_to_string(&timer).unwrap();
        assert!(service_text.contains("--refresh"));
        assert!(service_text.contains("maintain"));
        assert!(service_text.contains("StandardOutput=\"append:"));
        assert!(service_text.contains("maintain.log"));
        assert!(timer_text.contains("OnUnitActiveSec=15min"));
        let log = fs::read_to_string(&command_log).unwrap();
        assert!(log.contains("daemon-reload"));
        assert!(log.contains("enable --now"));
        assert!(log.contains(&format!("supertree-maintain-{key}.timer")));
    }
    let status = supertree_ok_with_env(&repo, &["service", "status"], &envs);
    assert!(
        status.contains("service installed"),
        "status was {status:?}"
    );
    let uninstalled = supertree_with_env(&repo, &["service", "uninstall"], &envs);
    assert!(
        uninstalled.status.success(),
        "uninstall failed: {}",
        String::from_utf8_lossy(&uninstalled.stderr)
    );
    let status = supertree_ok_with_env(&repo, &["service", "status"], &envs);
    assert!(
        status.contains("service not installed"),
        "status was {status:?}"
    );
    let log = fs::read_to_string(&command_log).unwrap();
    if cfg!(target_os = "macos") {
        assert!(log.contains("bootout"));
    } else {
        assert!(log.contains("disable --now"));
    }

    let maintain = supertree(&repo, &["maintain", "--refresh"]);
    assert!(
        maintain.status.success(),
        "maintain failed: {}",
        String::from_utf8_lossy(&maintain.stderr)
    );
    assert!(String::from_utf8_lossy(&maintain.stdout).contains("golden up to date"));
    fs::write(repo.join("src/a.txt"), "v2\n").unwrap();
    assert!(git(&repo, &["add", "-A"]).status.success());
    assert!(git(&repo, &["commit", "-qm", "c2"]).status.success());
    let maintain = supertree(&repo, &["maintain", "--refresh"]);
    assert!(
        maintain.status.success(),
        "maintain refresh failed: {}",
        String::from_utf8_lossy(&maintain.stderr)
    );
    assert!(String::from_utf8_lossy(&maintain.stdout).contains("refreshed golden gen 2"));
    assert!(supertree(&repo, &["deinit"]).status.success());
}
