use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

const BIN: &str = env!("CARGO_BIN_EXE_supertree");
const WARM: &str = "mkdir -p node_modules && echo installed > node_modules/x.js";

macro_rules! git { ($c:expr, $a:expr $(, $d:tt)* $(,)?) => {{ $(let _ = $d;)* let mut all = vec!["-C", $c.to_str().unwrap()]; all.extend_from_slice($a); Command::new("git").args(all).output().unwrap() }}; }
macro_rules! gt { ($c:expr, $a:expr $(, $d:tt)* $(,)?) => {{ $(let _ = $d;)* let o = expect_ok(git!($c, $a)); String::from_utf8_lossy(&o.stdout).trim().to_string() }}; }
macro_rules! supertree { ($c:expr, $a:expr $(, $d:tt)* $(,)?) => {{ $(let _ = $d;)* supertree_env!($c, $a, &[]) }}; }
macro_rules! st { ($c:expr, $a:expr $(, $d:tt)* $(,)?) => {{ $(let _ = $d;)* let o = expect_ok(supertree!($c, $a)); String::from_utf8_lossy(&o.stdout).trim().to_string() }}; }
macro_rules! ste { ($c:expr, $a:expr, $e:expr $(, $d:tt)* $(,)?) => {{ $(let _ = $d;)* let o = expect_ok(supertree_env!($c, $a, $e)); String::from_utf8_lossy(&o.stdout).trim().to_string() }}; }
macro_rules! rd { ($p:expr $(, $d:tt)* $(,)?) => {{ $(let _ = $d;)* fs::read_to_string($p).unwrap() }}; }
macro_rules! wr { ($p:expr, $t:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* fs::write($p, $t).unwrap(); }; }
macro_rules! run_hook { ($c:expr, $s:expr $(, $d:tt)* $(,)?) => {{ $(let _ = $d;)* let o = Command::new($s).current_dir($c).output().expect("run hook script"); assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr)); String::from_utf8_lossy(&o.stdout).into_owned() }}; }
macro_rules! trash_empty { ($r:expr $(, $d:tt)* $(,)?) => {{ $(let _ = $d;)* fs::read_dir($r.join(".git/supertree/trash")).map_or(true, |mut e| e.next().is_none()) }}; }
macro_rules! supertree_env { ($c:expr, $a:expr, $e:expr $(, $d:tt)* $(,)?) => {{ $(let _ = $d;)* let mut cmd = Command::new(BIN); cmd.current_dir($c).args($a); let envs: &[(&str, &str)] = $e; for (k, v) in envs { cmd.env(k, v); } cmd.output().unwrap_or_else(|e| panic!("spawn supertree {:?}: {e}", $a)) }}; }
macro_rules! init_ok { ($r:expr, $p:expr, $w:expr, $e:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* let mut args = vec!["init", "--size", "2g", "--pool", $p, "--warm", $w]; args.extend_from_slice($e); ok!($r, args.as_slice()); }; }
macro_rules! ok { ($c:expr, $($a:expr),+ $(,)?) => { $(let _ = st!($c, $a);)+ }; }
macro_rules! fail { ($c:expr, $($a:expr),+ $(,)?) => { $(assert!(!supertree!($c, $a).status.success());)+ }; }
macro_rules! check { ($($c:expr),+ $(,)?) => { $(assert!($c);)+ }; }
macro_rules! has { ($t:expr, $($n:expr),+ $(,)?) => {{ let v = &$t; $(assert!(v.contains($n), "missing {:?} in {:?}", $n, v);)+ }}; }
macro_rules! files { ($r:expr, $($p:expr => $b:expr),+ $(,)?) => { $(assert_eq!(rd!($r.join($p)), $b);)+ }; }
macro_rules! wr_files { ($r:expr, $($p:expr => $b:expr),+ $(,)?) => { $(wr!($r.join($p), $b);)+ }; }
macro_rules! mkdirs { ($r:expr, $($p:expr),+ $(,)?) => { $(fs::create_dir_all($r.join($p)).unwrap();)+ }; }
macro_rules! clean { ($c:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* gt!($c, &["status", "--porcelain"]).is_empty() }; }
macro_rules! status_is { ($c:expr, $e:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* gt!($c, &["status", "--porcelain"]) == $e }; }
macro_rules! at_head { ($c:expr, $e:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* gt!($c, &["rev-parse", "HEAD"]) == $e.as_str() }; }
macro_rules! on_branch { ($c:expr, $e:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* gt!($c, &["branch", "--show-current"]) == $e }; }
macro_rules! same { ($r:expr, $p:expr, $e:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* rd!($r.join($p)) == $e }; }
macro_rules! isf { ($r:expr, $p:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* $r.join($p).is_file() }; }
macro_rules! isd { ($r:expr, $p:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* $r.join($p).is_dir() }; }
macro_rules! gone { ($p:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* !(($p).exists()) }; }
macro_rules! setup { ($l:expr $(, $d:tt)* $(,)?) => {{ $(let _ = $d;)* let sandbox = Sandbox::new($l); let repo = make_repo(&sandbox); (sandbox, repo) }}; }
macro_rules! pb { ($s:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* PathBuf::from($s) }; }
macro_rules! ok_env { ($c:expr, $a:expr, $e:expr $(, $d:tt)* $(,)?) => {{ $(let _ = $d;)* let _ = ste!($c, $a, $e); }}; }
macro_rules! ok_empty_stdout { ($c:expr, $a:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* let o = expect_ok(supertree!($c, $a)); assert!(o.stdout.is_empty()); }; }
macro_rules! err { ($c:expr, $a:expr $(, $d:tt)* $(,)?) => {{ $(let _ = $d;)* let o = supertree!($c, $a); assert!(!o.status.success(), "supertree {:?} unexpectedly succeeded", $a); String::from_utf8_lossy(&o.stderr).into_owned() }}; }
macro_rules! hook_err { ($r:expr, $a:expr, $t:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* err!($r, &["hooks", $a, "--target", $t]) }; }
macro_rules! tui_ok { ($c:expr, $k:expr $(, $d:tt)* $(,)?) => {{ $(let _ = $d;)* let o = supertree_with_input($c, &["tui"], $k); assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr)); String::from_utf8_lossy(&o.stdout).into_owned() }}; }
macro_rules! commit { ($c:expr, $m:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* assert!(git!($c, &["add", "-A"]).status.success()); assert!(git!($c, &["commit", "-qm", $m]).status.success()); }; }
macro_rules! commit_file { ($c:expr, $r:expr, $b:expr, $m:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* wr!($c.join($r), $b); commit!($c, $m); }; }
macro_rules! rm_del { ($c:expr, $n:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* for name in $n.iter().copied() { ok!($c, &["rm", name, "--force", "--delete-branch"]); } }; }
macro_rules! rm_plain { ($c:expr, $n:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* for name in $n.iter().copied() { ok!($c, &["rm", name, "--delete-branch"]); } }; }
macro_rules! discard { ($r:expr, $n:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* rm_plain!($r, $n); ok!($r, &["trash", "empty"]); }; }
macro_rules! teardown { ($r:expr, $n:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* rm_del!($r, $n); ok!($r, &["trash", "empty"]); ok!($r, &["deinit"]); }; }
macro_rules! trash_id { ($o:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* $o.lines().nth(1).and_then(|l| l.split_whitespace().next()).expect("trash row").to_string() }; }
macro_rules! hook { ($r:expr, $a:expr, $t:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* st!($r, &["hooks", $a, "--target", $t]) }; }
macro_rules! hook_u { ($r:expr, $e:expr, $a:expr, $t:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* ste!($r, &["hooks", $a, "--scope", "user", "--target", $t], $e) }; }
macro_rules! hook_u_eq { ($r:expr, $e:expr $(, $d:tt)* $(,)?) => {{ $(let _ = $d;)* ste!($r, &["hooks", "uninstall", "--scope=user", "--target=claude"], $e) }}; }
macro_rules! restore_eq { ($r:expr, $n:expr, $p:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* assert_eq!(pb!(st!($r, &["restore", $n])), $p.as_path()); }; }
macro_rules! clean_clone { ($c:expr, $h:expr, $b:expr $(, $d:tt)* $(,)?) => { $(let _ = $d;)* assert!(on_branch!($c, $b)); assert!(at_head!($c, $h)); assert!(clean!($c)); }; }
macro_rules! branches { ($c:expr, $n:expr $(, $d:tt)* $(,)?) => {{ $(let _ = $d;)* gt!($c, &["branch", "--list", $n]) }}; }
macro_rules! rev_is { ($c:expr, $n:expr, $e:expr $(, $d:tt)* $(,)?) => {{ $(let _ = $d;)* gt!($c, &["rev-parse", $n]) == $e.as_str() }}; }

struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let root = std::env::temp_dir()
            .join(format!("supertree-test-{label}-{}-{nanos}", std::process::id()));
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

fn status_ok(cmd: &mut Command) -> bool {
    cmd.status().map(|status| status.success()).unwrap_or(false)
}

fn detach_all(root: &Path) {
    let mut mounts = Vec::new();
    collect_mounts(root, &mut mounts);
    for mount in mounts {
        if cfg!(target_os = "macos") {
            let _ =
                Command::new("hdiutil").args(["detach", "-force", "-quiet"]).arg(&mount).status();
        } else if !status_ok(Command::new("umount").arg("-l").arg(&mount)) {
            let _ = Command::new("sudo").args(["-n", "umount", "-l"]).arg(&mount).status();
        }
    }
}

fn detach_clone_for_test(clone_root: &Path, clone_mount: &Path) -> bool {
    if cfg!(target_os = "macos") {
        return status_ok(Command::new("hdiutil").args(["detach", "-quiet"]).arg(clone_mount));
    }
    for attempt in 0..40u32 {
        if status_ok(Command::new("umount").arg(clone_root))
            || status_ok(Command::new("sudo").args(["-n", "umount"]).arg(clone_root))
        {
            return true;
        }
        if attempt < 39 {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }
    false
}

fn collect_mounts(root: &Path, mounts: &mut Vec<PathBuf>) {
    let mut stack = vec![root.to_path_buf()];
    for _ in 0..10_000 {
        let Some(path) = stack.pop() else {
            break;
        };
        let (Ok(meta), Ok(parent_meta)) =
            (fs::metadata(&path), fs::metadata(path.parent().unwrap_or(root)))
        else {
            continue;
        };
        if meta.dev() != parent_meta.dev() {
            mounts.push(path);
            continue;
        }
        let Ok(entries) = fs::read_dir(&path) else {
            continue;
        };
        stack.extend(entries.flatten().filter_map(|entry| {
            let ft = entry.file_type().ok()?;
            (ft.is_dir() && !ft.is_symlink()).then(|| entry.path())
        }));
    }
}

fn expect_ok(output: Output) -> Output {
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    output
}

fn supertree_with_input(cwd: &Path, args: &[&str], input: &[u8]) -> Output {
    use std::{io::Write, process::Stdio};
    let mut child = Command::new(BIN)
        .current_dir(cwd)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn supertree {args:?}: {e}"));
    child.stdin.take().expect("piped stdin").write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

fn make_repo(sandbox: &Sandbox) -> PathBuf {
    let repo = sandbox.root.join("demo");
    fs::create_dir_all(repo.join("src")).unwrap();
    wr_files!(&repo, ".gitignore" => "node_modules/\n.env.local\n", "src/a.txt" => "v1\n");
    let init = Command::new("git").args(["init", "-q", "-b", "main"]).arg(&repo).output().unwrap();
    assert!(init.status.success());
    let _ = gt!(&repo, &["config", "user.email", "test@example.com"]);
    let _ = gt!(&repo, &["config", "user.name", "Test"]);
    commit!(&repo, "c1");
    repo
}

#[test]
fn worktree_lifecycle() {
    let (sandbox, repo) = setup!("lifecycle");
    let clone_root = sandbox.root.join("demo.supertree");
    let state = repo.join(".git/supertree");
    init_ok!(&repo, "2", WARM, &[]);
    assert_eq!(rd!(state.join("current")).trim(), "1");

    let c1 = gt!(&repo, &["rev-parse", "HEAD"]);
    let alpha_path = clone_root.join("alpha/demo");
    assert_eq!(PathBuf::from(st!(&repo, &["new", "alpha"])), alpha_path);
    clean_clone!(&alpha_path, &c1, "alpha");
    assert!(same!(&alpha_path, "node_modules/x.js", "installed\n"));
    assert!(isf!(&repo, ".git/worktrees/supertree-alpha/locked"));

    assert_eq!(pb!(st!(&repo, &["new", "beta"])), clone_root.join("beta/demo"));
    has!(st!(&repo, &["ls"]), "alpha", "beta", "mounted");
    let wl = gt!(&repo, &["worktree", "list", "--porcelain"]);
    has!(wl, "worktree ", "alpha/demo", "beta/demo");

    fail!(&repo, &["new", "alpha"], &["new", "gamma", "--name", "alpha"]);
    fail!(&repo, &["new", "gamma", "--name", "bad/name"], &["rm", "missing"]);
    fail!(&repo, &["new", "bad..branch"]);
    assert!(gone!(repo.join(".git/refs/heads/bad..branch")));

    wr!(alpha_path.join("src/a.txt"), "dirty\n");
    fail!(&repo, &["rm", "alpha"]);
    assert!(isf!(&alpha_path, "src/a.txt"));
    ok!(&repo, &["rm", "alpha", "--force"]);
    check!(gone!(&alpha_path), gone!(repo.join(".git/worktrees/supertree-alpha")));
    assert!(gone!(clone_root.join("alpha")));
    check!(branches!(&repo, "alpha") == "alpha", st!(&repo, &["trash"]).contains("alpha"));
    restore_eq!(&repo, "alpha", &alpha_path);
    assert_eq!(rd!(alpha_path.join("src/a.txt")), "dirty\n");
    wr!(alpha_path.join("src/a.txt"), "v1\n");
    assert!(clean!(&alpha_path));

    ok!(&repo, &["rm", "alpha", "--delete-branch"]);
    assert!(gt!(&repo, &["branch", "--list", "alpha"]).is_empty());
    restore_eq!(&repo, "alpha", &alpha_path);
    check!(on_branch!(&alpha_path, "alpha"), clean!(&alpha_path));

    ok!(&repo, &["rm", "beta", "--delete-branch"]);
    check!(gone!(clone_root.join("beta")), branches!(&repo, "beta").is_empty());
    restore_eq!(&repo, "beta", &clone_root.join("beta/demo"));
    assert!(gt!(&repo, &["branch", "--list", "beta"]).contains("beta"));
    assert!(gt!(&repo, &["rev-parse", "--verify", "refs/heads/beta"]).len() >= 40);

    let pre_path = pb!(st!(&repo, &["new", "pre"]));
    assert!(detach_clone_for_test(&clone_root, &clone_root.join("pre")));
    assert!(st!(&repo, &["ls"]).contains("detached"));
    ok!(&repo, &["mount", "pre"]);
    check!(clean!(&pre_path), st!(&repo, &["ls"]).contains("mounted"));

    commit_file!(&repo, "src/a.txt", "v2\n", "c2");
    let c2 = gt!(&repo, &["rev-parse", "HEAD"]);
    ok!(&repo, &["refresh"]);
    assert_eq!(rd!(state.join("current")).trim(), "2");
    assert!(gone!(state.join("golden/gen-1")));
    #[cfg(target_os = "macos")]
    assert!(isf!(&state, "golden/gen-2/image.sparseimage"));
    #[cfg(target_os = "linux")]
    assert!(isd!(&clone_root, ".supertree-golden/gen-2"));

    let post_path = pb!(st!(&repo, &["new", "post"]));
    check!(at_head!(&post_path, &c2), clean!(&post_path));
    files!(&post_path, "src/a.txt" => "v2\n", "node_modules/x.js" => "installed\n");
    check!(at_head!(&pre_path, &c1), same!(&pre_path, "src/a.txt", "v1\n"));

    fail!(&repo, &["deinit"]);
    rm_plain!(&repo, &["pre", "post", "alpha", "beta"]);
    has!(st!(&repo, &["trash"]), "post");
    fail!(&repo, &["deinit"]);
    ok!(&repo, &["trash", "empty"]);
    assert!(trash_empty!(&repo));
    ok!(&repo, &["deinit"]);
    check!(gone!(&state), gone!(&clone_root));
    let remaining = gt!(&repo, &["worktree", "list", "--porcelain"]);
    check!(!remaining.contains("alpha/demo"), remaining.matches("worktree ").count() == 1);
}

#[test]
fn failed_warm_rolls_back() {
    let (sandbox, repo) = setup!("warmfail");
    let stderr = err!(&repo, &["init", "--size", "2g", "--warm", "echo boom >&2; exit 7"]);
    has!(stderr, "warm step failed");
    assert!(gone!(repo.join(".git/supertree/current")));
    assert!(!gt!(&repo, &["worktree", "list", "--porcelain"]).contains("golden"));
    let mut mounts = Vec::new();
    collect_mounts(&sandbox.root, &mut mounts);
    assert!(mounts.is_empty(), "left mounted: {mounts:?}");
    assert!(gone!(sandbox.root.join("demo.supertree")));
    fail!(&repo, &["new", "feature"]);
}

#[test]
fn copy_existing_base_fork_and_trash_restore_by_id() {
    let (sandbox, repo) = setup!("features");
    let clone_root = sandbox.root.join("demo.supertree");
    wr!(repo.join(".env.local"), "A=1\n");
    init_ok!(&repo, "1", WARM, &["--copy", ".env.local"]);
    let c1 = gt!(&repo, &["rev-parse", "HEAD"]);
    assert!(git!(&repo, &["branch", "side", &c1]).status.success());
    commit_file!(&repo, "src/a.txt", "v2\n", "c2");
    let c2 = gt!(&repo, &["rev-parse", "HEAD"]);

    let alpha = pb!(st!(&repo, &["new", "alpha"]));
    assert!(same!(&alpha, ".env.local", "A=1\n"));
    wr!(repo.join(".env.local"), "A=2\n");
    let beta = pb!(st!(&repo, &["new", "beta"]));
    check!(same!(&beta, ".env.local", "A=2\n"), same!(&alpha, ".env.local", "A=1\n"));

    let side = pb!(st!(&repo, &["new", "side", "--existing"]));
    assert_eq!(side, clone_root.join("side/demo"));
    check!(on_branch!(&side, "side"), at_head!(&side, &c1), clean!(&side));
    files!(&side, ".env.local" => "A=2\n", "node_modules/x.js" => "installed\n");
    fail!(&repo, &["new", "side", "--existing", "--name", "side2"]);
    fail!(&repo, &["new", "main", "--existing", "--name", "main2"]);

    let based = pb!(st!(&repo, &["new", "from-base", "--base", &c2]));
    check!(at_head!(&based, &c2), clean!(&based));
    files!(&based, "src/a.txt" => "v2\n", ".env.local" => "A=2\n");

    commit_file!(&beta, "src/b.txt", "from-beta\n", "beta work");
    let beta_head = gt!(&beta, &["rev-parse", "HEAD"]);
    wr!(beta.join("src/a.txt"), "dirty-fork\n");
    let fork = pb!(st!(&repo, &["fork", "beta", "fork-branch", "--name", "fork1"]));
    assert_eq!(fork, clone_root.join("fork1/demo"));
    check!(at_head!(&fork, &beta_head), on_branch!(&fork, "fork-branch"));
    assert!(status_is!(&fork, "M src/a.txt"));
    files!(&fork, "src/b.txt" => "from-beta\n", "src/a.txt" => "dirty-fork\n");
    assert!(same!(&fork, "node_modules/x.js", "installed\n"));

    ok!(&repo, &["rm", "fork1", "--force"]);
    assert!(gone!(&fork));
    let id = trash_id!(st!(&repo, &["trash"]));
    restore_eq!(&repo, id.as_str(), &fork);
    check!(same!(&fork, "src/a.txt", "dirty-fork\n"), status_is!(&fork, "M src/a.txt"));
    has!(st!(&repo, &["du"]), "fork1", "total:");
    assert!(st!(&repo, &["gc"]).contains("checked"));

    teardown!(&repo, &["alpha", "beta", "side", "from-base", "fork1"]);
}

#[test]
fn incremental_refresh_and_full_refresh_cli() {
    let (_sandbox, repo) = setup!("incremental");
    commit_file!(&repo, "src/b.txt", "b1\n", "add b");
    let warm_pkg = "mkdir -p node_modules && printf 1 >> node_modules/package-count && echo installed > node_modules/x.js";
    let warm_build = "printf 1 >> node_modules/build-count && echo build > node_modules/build.txt";
    let extra = ["--watch", "src/b.txt", "--warm", warm_build, "--watch", "src/a.txt"];
    init_ok!(&repo, "1", warm_pkg, &extra);
    let first = pb!(st!(&repo, &["new", "first"]));
    files!(&first, "node_modules/package-count" => "1", "node_modules/build-count" => "1");
    discard!(&repo, &["first"]);

    commit_file!(&repo, "src/a.txt", "v2\n", "change a");
    ok!(&repo, &["refresh"]);
    let after = pb!(st!(&repo, &["new", "after"]));
    files!(&after, "node_modules/package-count" => "1", "node_modules/build-count" => "11");
    files!(&after, "node_modules/build.txt" => "build\n", "src/a.txt" => "v2\n");
    assert!(clean!(&after));
    discard!(&repo, &["after"]);

    ok!(&repo, &["refresh", "--full"]);
    let clean = pb!(st!(&repo, &["new", "clean"]));
    files!(&clean, "node_modules/package-count" => "1", "node_modules/build-count" => "1");
    assert!(same!(&clean, "node_modules/build.txt", "build\n"));
    teardown!(&repo, &["clean"]);
}

#[cfg(target_os = "linux")]
#[test]
fn directory_fallback_backend_lifecycle() {
    let (sandbox, repo) = setup!("dirbackend");
    let envs = [("SUPERTREE_BACKEND", "dir")];
    let clone_root = sandbox.root.join("demo.supertree");
    let run = |args: &[&str]| ok_env!(&repo, args, &envs);
    let get = |args: &[&str]| ste!(&repo, args, &envs);
    run(&["init", "--size", "2g", "--pool", "1", "--warm", WARM]);
    assert_eq!(rd!(repo.join(".git/supertree/backend")).trim(), "dir");
    let first = pb!(get(&["new", "first"]));
    assert_eq!(first, clone_root.join("first/demo"));
    check!(clean!(&first), same!(&first, "node_modules/x.js", "installed\n"));
    assert!(get(&["du"]).contains("first"));
    wr!(first.join("src/a.txt"), "dir-snap\n");
    let cp = get(&["checkpoint", "first"]);
    assert!(get(&["checkpoints", "first"]).contains(&cp));
    wr!(first.join("src/a.txt"), "dir-after\n");
    run(&["rewind", "first", &cp]);
    assert_eq!(rd!(first.join("src/a.txt")), "dir-snap\n");
    run(&["checkpoint-drop", "first", &cp]);
    run(&["rm", "first", "--force", "--delete-branch"]);
    run(&["trash", "empty"]);
    commit_file!(&repo, "src/a.txt", "v2\n", "c2");
    run(&["refresh"]);
    let second = pb!(get(&["new", "second"]));
    assert_eq!(rd!(second.join("src/a.txt")), "v2\n");
    let fork = pb!(get(&["fork", "second", "fork-branch", "--name", "fork1"]));
    assert_eq!(rd!(fork.join("src/a.txt")), "v2\n");
    run(&["rm", "fork1", "--force"]);
    assert_eq!(pb!(get(&["restore", "fork1"])), fork);
    run(&["rm", "second", "--force", "--delete-branch"]);
    run(&["rm", "fork1", "--force", "--delete-branch"]);
    run(&["trash", "empty"]);
    run(&["deinit"]);
    assert!(gone!(repo.join(".git/supertree")));
}

#[test]
fn checkpoint_and_rewind_cli() {
    let (_sandbox, repo) = setup!("checkpoint");
    init_ok!(&repo, "1", WARM, &[]);
    let wt = pb!(st!(&repo, &["new", "b1"]));
    let c1 = gt!(&wt, &["rev-parse", "HEAD"]);
    wr!(wt.join("src/a.txt"), "snap1\n");
    let id1 = st!(&repo, &["checkpoint", "b1", "--label", "first"]);
    assert!(id1.len() >= 8);
    has!(st!(&repo, &["checkpoints", "b1"]), id1.as_str(), "first");

    commit!(&wt, "c2");
    let c2 = gt!(&wt, &["rev-parse", "HEAD"]);
    assert_ne!(c1, c2);
    wr!(wt.join("src/a.txt"), "snap2\n");
    let id2 = st!(&repo, &["checkpoint", "b1"]);
    assert_ne!(id1, id2);

    wr!(wt.join("src/a.txt"), "after\n");
    ok!(&repo, &["rewind", "b1", &id1]);
    check!(at_head!(&wt, &c1), gt!(&wt, &["status", "--porcelain"]).contains("src/a.txt"));
    files!(&wt, "src/a.txt" => "snap1\n", "node_modules/x.js" => "installed\n");

    ok!(&repo, &["rewind", "b1", &id2]);
    check!(at_head!(&wt, &c2), gt!(&wt, &["log", "-1", "--format=%s"]) == "c2");
    assert!(same!(&wt, "src/a.txt", "snap2\n"));
    let st_out = gt!(&wt, &["status", "--porcelain"]);
    assert!(st_out.contains("src/a.txt"));

    ok!(&repo, &["rewind", "b1", &id1]);
    assert!(at_head!(&wt, &c1));
    ok!(&repo, &["checkpoint-drop", "b1", &id1]);
    fail!(&repo, &["rewind", "b1", &id1]);
    teardown!(&repo, &["b1"]);
}

#[test]
fn hooks_setup_and_context_cli() {
    let (sandbox, repo) = setup!("hooks");
    ok_empty_stdout!(&repo, &["hook", "context"]);
    init_ok!(&repo, "1", WARM, &[]);
    let alpha = pb!(st!(&repo, &["new", "alpha"]));
    let ctx = st!(&repo, &["hook", "context"]);
    has!(ctx, "repo `demo`, golden generation 1", "current checkout: main checkout");
    has!(ctx, "clones: 1", "- alpha [branch alpha] mounted:");
    has!(ctx, "rules:", "supertree new", "supertree checkpoint", "supertree rewind");
    has!(st!(&alpha, &["hook", "context"]), "current checkout: clone `alpha` (branch `alpha`)");
    ok_empty_stdout!(&sandbox.root, &["hook", "context"]);

    has!(hook!(&repo, "install", "claude"), "hook target claude (project): installed");
    let script = repo.join(".claude/hooks/supertree-context.sh");
    let settings = repo.join(".claude/settings.local.json");
    check!(script.is_file(), settings.is_file());
    assert_ne!(fs::metadata(&script).unwrap().permissions().mode() & 0o111, 0);
    has!(rd!(&script), "# supertree session hook v1", "hook context");
    let settings_text = rd!(&settings);
    assert_eq!(settings_text, supertree_core::hooks::render_claude_settings(&script).unwrap());
    has!(hook!(&repo, "status", "claude"), "hook target claude (project): installed");
    has!(run_hook!(&repo, &script), "repo `demo`", "current checkout: main checkout");
    assert!(run_hook!(&alpha, &script).contains("clone `alpha`"));

    has!(hook!(&repo, "install", "claude"), "already installed");
    wr!(&settings, "{}\n");
    has!(hook_err!(&repo, "install", "claude"), "refusing to overwrite existing Claude settings");
    assert_eq!(rd!(&settings), "{}\n");
    has!(err!(&repo, &["hooks", "uninstall"]), "refusing to remove modified Claude settings");
    check!(script.is_file(), settings.is_file());
    wr!(&settings, &settings_text);
    has!(st!(&repo, &["hooks", "uninstall"]), "hook target claude (project): removed");
    check!(gone!(&script), gone!(&settings));
    has!(st!(&repo, &["hooks", "status"]), "not installed");

    let home = sandbox.root.join("home");
    fs::create_dir_all(&home).unwrap();
    let envs = [("HOME", home.to_str().unwrap())];
    has!(hook_u!(&repo, &envs, "install", "claude"), "hook target claude (user): installed");
    let uscript = home.join(".claude/hooks/supertree-context.sh");
    let usettings = home.join(".claude/settings.json");
    check!(uscript.is_file(), usettings.is_file());
    assert!(run_hook!(&repo, &uscript).contains("repo `demo`"));
    has!(hook_u_eq!(&repo, &envs), "hook target claude (user): removed");
    check!(gone!(&uscript), gone!(&usettings));
    fail!(&repo, &["hooks", "install", "--target", "other"]);

    has!(hook!(&repo, "install", "opencode"), "hook target opencode (project): installed");
    let plugin = repo.join(".opencode/plugins/supertree.js");
    assert!(plugin.is_file());
    let ptext = rd!(&plugin);
    has!(ptext, "// Managed by supertree", "Plugin.define");
    has!(ptext, "session.hook(\"context\"", "\"hook\", \"context\"");
    has!(hook!(&repo, "status", "opencode"), "installed");
    has!(hook!(&repo, "install", "opencode"), "already installed");
    wr!(&plugin, "// user edit\n");
    has!(hook_err!(&repo, "uninstall", "opencode"), "refusing to remove modified opencode hook");
    assert_eq!(rd!(&plugin), "// user edit\n");
    fs::remove_file(&plugin).unwrap();
    ok!(&repo, &["hooks", "uninstall", "--target", "opencode"]);

    let uplugin = home.join(".config/opencode/plugins/supertree.js");
    has!(hook_u!(&repo, &envs, "install", "opencode"), "hook target opencode (user): installed");
    assert!(uplugin.is_file());
    has!(hook_u!(&repo, &envs, "uninstall", "opencode"), "hook target opencode (user): removed");
    assert!(gone!(&uplugin));

    teardown!(&repo, &["alpha"]);
}

#[test]
fn tui_scripted_mount_refresh_remove_cli() {
    let (sandbox, repo) = setup!("tui");
    let clone_root = sandbox.root.join("demo.supertree");
    init_ok!(&repo, "1", WARM, &[]);
    let alpha = pb!(st!(&repo, &["new", "alpha"]));
    let beta = pb!(st!(&repo, &["new", "beta"]));
    assert!(detach_clone_for_test(&clone_root, &clone_root.join("alpha")));
    assert!(st!(&repo, &["ls"]).contains("detached"));

    let mounted_text = tui_ok!(&repo, b"mrq");
    has!(mounted_text, "supertree tui: 2 clone(s)", "mounted `alpha`", "refreshed: 2 clone(s)");
    let list = st!(&repo, &["ls"]);
    assert!(list.lines().any(|line| line.starts_with("alpha") && line.contains("mounted")));

    let removed_text = tui_ok!(&repo, b"jdyq");
    has!(removed_text, "remove `beta`? press y to confirm", "removed `beta` to trash");
    check!(gone!(&beta), !st!(&repo, &["ls"]).contains("beta"));
    has!(st!(&repo, &["trash"]), "beta");

    wr!(alpha.join("src/a.txt"), "dirty\n");
    let refused_text = tui_ok!(&repo, b"dyq");
    has!(refused_text, "remove failed:", "uncommitted changes");
    assert!(isf!(&alpha, "src/a.txt"));
    wr!(alpha.join("src/a.txt"), "v1\n");

    teardown!(&repo, &["alpha"]);
}

#[test]
fn copy_directories_and_glob_patterns_cli() {
    let (_sandbox, repo) = setup!("copyglob");
    wr!(repo.join(".gitignore"), "node_modules/\n.env*\nsecrets/\n");
    assert!(git!(&repo, &["add", ".gitignore"]).status.success());
    assert!(git!(&repo, &["commit", "-qm", "ignore local copy sources"]).status.success());
    mkdirs!(&repo, "secrets/config/nested", "secrets/config/empty", "secrets/deep/one");
    mkdirs!(&repo, "secrets/deep/two");
    wr_files!(&repo, ".env.local" => "A=1\n", ".env.staging" => "STAGE=1\n");
    wr_files!(&repo, "secrets/config/app.toml" => "app=1\n", "secrets/config/nested/n.conf" => "n=1\n");
    wr_files!(&repo, "secrets/root.txt" => "root\n", "secrets/root2.txt" => "root2\n");
    wr_files!(&repo, "secrets/root.log" => "log\n", "secrets/top.json" => "top\n");
    wr_files!(&repo, "secrets/deep/one/a.json" => "a\n", "secrets/deep/two/b.json" => "b\n");
    wr_files!(&repo, "secrets/deep/two/c.txt" => "c\n");
    std::os::unix::fs::symlink("../root.txt", repo.join("secrets/config/link")).unwrap();
    let pats =
        [".env*", "secrets/config", "secrets/*.txt", "secrets/**/*.json", "secrets/missing/*.txt"];
    let extra: Vec<&str> = pats.iter().flat_map(|p| ["--copy", *p]).collect();
    init_ok!(&repo, "1", WARM, &extra);
    let first = pb!(st!(&repo, &["new", "glob1"]));
    files!(&first, ".env.local" => "A=1\n", ".env.staging" => "STAGE=1\n");
    files!(&first, "secrets/config/app.toml" => "app=1\n", "secrets/config/nested/n.conf" => "n=1\n");
    assert!(isd!(&first, "secrets/config/empty"));
    let link = first.join("secrets/config/link");
    assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    assert_eq!(fs::read_link(&link).unwrap(), PathBuf::from("../root.txt"));
    files!(&first, "secrets/root.txt" => "root\n", "secrets/root2.txt" => "root2\n");
    assert!(!first.join("secrets/root.log").exists());
    files!(&first, "secrets/top.json" => "top\n", "secrets/deep/one/a.json" => "a\n");
    check!(same!(&first, "secrets/deep/two/b.json", "b\n"), clean!(&first));
    assert!(gone!(first.join("secrets/deep/two/c.txt")));

    wr_files!(&repo, ".env.local" => "A=2\n", "secrets/config/app.toml" => "app=2\n");
    let second = pb!(st!(&repo, &["new", "glob2"]));
    files!(&second, ".env.local" => "A=2\n", "secrets/config/app.toml" => "app=2\n");
    files!(&first, ".env.local" => "A=1\n", "secrets/config/app.toml" => "app=1\n");
    teardown!(&repo, &["glob1", "glob2"]);
}

#[test]
fn gc_cleans_interrupted_create_branches_cli() {
    use supertree_core::model::CreatingMeta;

    let (_sandbox, repo) = setup!("orphan");
    let state = repo.join(".git/supertree");
    init_ok!(&repo, "1", WARM, &[]);
    let c1 = gt!(&repo, &["rev-parse", "HEAD"]);
    let keeper = pb!(st!(&repo, &["new", "keeper"]));
    let keeper_marker = CreatingMeta::load(&state.join("clones/keeper/creating")).unwrap();
    check!(keeper_marker.branch == "keeper", keeper_marker.head == c1);

    commit_file!(&repo, "src/a.txt", "v2\n", "c2");
    let c2 = gt!(&repo, &["rev-parse", "HEAD"]);
    assert!(git!(&repo, &["branch", "orphan", &c1]).status.success());
    assert!(git!(&repo, &["branch", "moved", &c1]).status.success());
    for (name, branch, head) in [
        ("orphan", "orphan", c1.as_str()),
        ("moved", "moved", c1.as_str()),
        ("held-main", "main", c2.as_str()),
    ] {
        let stale = state.join("clones").join(name);
        fs::create_dir_all(&stale).unwrap();
        let m = CreatingMeta { branch: branch.into(), head: head.into() };
        m.save(&stale.join("creating")).unwrap();
    }
    assert!(git!(&repo, &["update-ref", "refs/heads/moved", &c2, &c1]).status.success());
    assert!(git!(&repo, &["branch", "corrupt", &c1]).status.success());
    mkdirs!(&state, "clones/corrupt");
    wr!(state.join("clones/corrupt/creating"), "corrupt marker\n");

    has!(st!(&repo, &["gc"]), "checked");
    check!(branches!(&repo, "orphan").is_empty(), rev_is!(&repo, "moved", &c2));
    check!(rev_is!(&repo, "main", &c2), rev_is!(&repo, "corrupt", &c1));
    for name in ["orphan", "moved", "held-main", "corrupt"] {
        assert!(gone!(state.join("clones").join(name)), "stale state {name} was not removed");
    }
    check!(on_branch!(&keeper, "keeper"), clean!(&keeper), isf!(&state, "clones/keeper/meta"));

    teardown!(&repo, &["keeper"]);
}

#[test]
fn service_install_status_uninstall_and_maintain_cli() {
    let (sandbox, repo) = setup!("service");
    init_ok!(&repo, "1", WARM, &[]);
    let fakebin = sandbox.root.join("fakebin");
    let home = sandbox.root.join("home");
    check!(fs::create_dir_all(&fakebin).is_ok(), fs::create_dir_all(&home).is_ok());
    let command_log = sandbox.root.join("service-commands.log");
    let tool = if cfg!(target_os = "macos") { "launchctl" } else { "systemctl" };
    let script = fakebin.join(tool);
    wr!(&script, &format!("#!/bin/sh\necho \"$@\" >> \"{}\"\nexit 0\n", command_log.display()));
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let path_value = format!("{}:{}", fakebin.display(), std::env::var("PATH").unwrap_or_default());
    let xdg = home.join(".config");
    let envs = [
        ("HOME", home.to_str().unwrap()),
        ("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
        ("PATH", path_value.as_str()),
    ];
    ok_env!(&repo, &["service", "install", "--interval", "15"], &envs);
    let key = supertree_core::service::repo_key(&repo.canonicalize().unwrap());
    #[cfg(target_os = "macos")]
    {
        let plist =
            home.join("Library/LaunchAgents").join(format!("com.supertree.maintain.{key}.plist"));
        has!(rd!(&plist), "--refresh", "<integer>900</integer>", "maintain");
        let lint = Command::new("plutil").arg("-lint").arg(&plist).output().unwrap();
        assert!(lint.status.success());
        has!(rd!(&command_log), "bootstrap", plist.to_string_lossy().as_ref());
    }
    #[cfg(target_os = "linux")]
    {
        let dir = home.join(".config/systemd/user");
        let unit = dir.join(format!("supertree-maintain-{key}.service"));
        let timer = dir.join(format!("supertree-maintain-{key}.timer"));
        has!(rd!(&unit), "--refresh", "maintain", "StandardOutput=\"append:", "maintain.log");
        assert!(rd!(&timer).contains("OnUnitActiveSec=15min"));
        let timer_name = format!("supertree-maintain-{key}.timer");
        has!(rd!(&command_log), "daemon-reload", "enable --now", timer_name.as_str());
    }
    has!(ste!(&repo, &["service", "status"], &envs), "service installed");
    ok_env!(&repo, &["service", "uninstall"], &envs);
    has!(ste!(&repo, &["service", "status"], &envs), "service not installed");
    let expected = if cfg!(target_os = "macos") { "bootout" } else { "disable --now" };
    assert!(rd!(&command_log).contains(expected));

    has!(st!(&repo, &["maintain", "--refresh"]), "golden up to date");
    commit_file!(&repo, "src/a.txt", "v2\n", "c2");
    has!(st!(&repo, &["maintain", "--refresh"]), "refreshed golden gen 2");
    ok!(&repo, &["deinit"]);
}

#[test]
fn packed_repo_background_refill_cli() {
    let (_sandbox, repo) = setup!("packed-refill");
    assert!(git!(&repo, &["repack", "-ad"]).status.success());
    init_ok!(&repo, "1", WARM, &[]);
    let wt = pb!(st!(&repo, &["new", "packed"]));
    let meta = repo.join(".git/supertree/pool/slot-1/meta");
    for _ in 0..200 {
        if meta.is_file() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(meta.is_file(), "background refill did not republish pool slot");
    check!(clean!(&wt));
    teardown!(&repo, &["packed"]);
}
