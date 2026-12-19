mod hooks;
mod platform;
mod service;
mod tui;
use std::{fs, path::Path};
pub(crate) use supertree_core::ensure;
use supertree_core::{
    backend::Backend,
    checkpoints, clone, gc, golden,
    golden::BuildOptions,
    maintenance,
    model::WarmStep,
    pool,
    repo::Repo,
    task::Tasks,
    trash,
    util::{Res, fail},
};
const USAGE: &str = "supertree 0.14.0: instant copy-on-write git worktrees\n\nUSAGE\n  supertree init [--base <ref>] [--size <size>] [--pool <n>]\n                 [--warm <cmd>]... [--watch <path>]... [--copy <path>]...\n                 [--trash-keep-days <n>] [--no-detect]\n  supertree new <branch> [--name <name>] [--base <ref>] [--existing]\n  supertree fork <source> <branch> [--name <name>]\n  supertree ls\n  supertree tui\n  supertree du\n  supertree hook context\n  supertree hooks install [--target claude|opencode] [--scope project|user]\n  supertree hooks status [--target claude|opencode] [--scope project|user]\n  supertree hooks uninstall [--target claude|opencode] [--scope project|user]\n  supertree maintain [--refresh]\n  supertree service install [--interval <minutes>] [--no-refresh]\n  supertree service uninstall\n  supertree service status\n  supertree rm <name> [--force] [--delete-branch]\n  supertree trash [empty]\n  supertree restore <name|id>\n  supertree checkpoint <clone> [--label <text>]\n  supertree checkpoints <clone>\n  supertree rewind <clone> <id> [--force]\n  supertree checkpoint-drop <clone> <id>\n  supertree mount [name]\n  supertree refresh [--base <ref>] [--size <size>] [--pool <n>]\n                    [--warm <cmd>]... [--watch <path>]... [--copy <path>]...\n                    [--trash-keep-days <n>] [--full]\n  supertree gc\n  supertree deinit\n  supertree help | version\n";
struct ProcessTasks;
#[rustfmt::skip]
unsafe extern "C" {
    fn fork() -> i32; fn _exit(status: i32) -> !;
    fn setpgid(pid: i32, pgid: i32) -> i32; fn dup2(oldfd: i32, newfd: i32) -> i32;
}
#[rustfmt::skip]
impl Tasks for ProcessTasks {
    fn refill(&self, repo: &Repo) { background_child(repo, "refill.log", || pool::refill_background(repo, platform::backend().as_ref())); }
    fn reap(&self, repo: &Repo, trash_entry: &Path) { background_child(repo, "reap.log", || trash::reap_background(repo, platform::backend().as_ref(), trash_entry)); }
}
fn context() -> Res<(Repo, Box<dyn Backend>)> { Ok((Repo::discover()?, platform::backend())) }
#[rustfmt::skip]
fn redirect_background(repo: &Repo, log_name: &str) {
    use std::os::fd::AsRawFd;
    assert!(repo.main_root.is_absolute()); assert!(!log_name.is_empty());
    let null = fs::File::open("/dev/null");
    if let Ok(file) = &null { let _ = unsafe { dup2(file.as_raw_fd(), 0) }; }
    let logs = repo.logs_dir(); let _ = fs::create_dir_all(&logs);
    let target = fs::OpenOptions::new().create(true).append(true).open(logs.join(log_name)).or_else(|_| fs::File::open("/dev/null"));
    let Ok(target) = target else { return };
    let _ = unsafe { dup2(target.as_raw_fd(), 1) }; let _ = unsafe { dup2(target.as_raw_fd(), 2) };
}
#[rustfmt::skip]
fn background_child(repo: &Repo, log_name: &str, action: impl FnOnce() -> Res<()>) {
    assert!(repo.main_root.is_absolute()); assert!(!log_name.is_empty());
    let 0 = (unsafe { fork() }) else { return };
    let _ = unsafe { setpgid(0, 0) }; let _ = std::env::set_current_dir(&repo.main_root); redirect_background(repo, log_name);
    let Err(error) = action() else { unsafe { _exit(0) } };
    eprintln!("supertree: {error}"); unsafe { _exit(1) }
}
#[rustfmt::skip]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Err(error) = dispatch(&args) else { return };
    eprintln!("supertree: {error}"); std::process::exit(1);
}
#[rustfmt::skip]
fn dispatch(args: &[String]) -> Res<()> {
    let Some(command) = args.first().map(String::as_str) else { print!("{USAGE}"); return Ok(()); };
    let rest = &args[1..];
    match command {
        "help" | "--help" | "-h" => { reject_extra(rest)?; print!("{USAGE}"); Ok(()) }
        "version" | "--version" => { reject_extra(rest)?; println!("supertree {}", env!("CARGO_PKG_VERSION")); Ok(()) }
        "init" => cmd_init(rest),
        "refresh" => cmd_refresh(rest),
        "new" => cmd_new(rest),
        "fork" => cmd_fork(rest),
        "hook" => { crate::ensure!(rest.len() == 1 && rest[0] == "context", "usage: supertree hook context"); hooks::context() }
        "hooks" => {
            let Some(action) = rest.first().map(String::as_str) else { return fail("usage: supertree hooks <install|status|uninstall> [--target claude|opencode] [--scope project|user]"); };
            let action_args = &rest[1..];
            match action {
                "install" => hooks::install(action_args), "status" => hooks::status(action_args), "uninstall" => hooks::uninstall(action_args),
                other => fail(format!("unknown hooks action `{other}`; usage: supertree hooks <install|status|uninstall>")),
            }
        }
        "maintain" => cmd_maintain(rest),
        "service" => cmd_service(rest),
        "du" => { reject_extra(rest)?; let (repo, backend) = context()?; clone::print_usage(&clone::usage(&repo, backend.as_ref())?); Ok(()) }
        "tui" => { reject_extra(rest)?; let (repo, backend) = context()?; tui::run(&repo, backend.as_ref(), &ProcessTasks) }
        "ls" | "list" => { reject_extra(rest)?; let (repo, backend) = context()?; clone::print_list(&clone::list(&repo, backend.as_ref())?); Ok(()) }
        "rm" | "remove" => cmd_rm(rest),
        "mount" => cmd_mount(rest),
        "gc" => {
            reject_extra(rest)?; let (repo, backend) = context()?; let report = gc::run(&repo, backend.as_ref())?;
            println!("supertree: checked {} trash entries, purged {}, cleaned {} stale clones, {} stale pool slots", report.trash_checked, report.trash_purged, report.stale_clones, report.stale_pool_slots); Ok(())
        }
        "trash" => cmd_trash(rest),
        "restore" => cmd_restore(rest),
        "checkpoint" => cmd_checkpoint(rest),
        "checkpoints" => cmd_checkpoints(rest),
        "rewind" => cmd_rewind(rest),
        "checkpoint-drop" => cmd_checkpoint_drop(rest),
        "deinit" => { reject_extra(rest)?; let (repo, backend) = context()?; golden::deinit(&repo, backend.as_ref()) }
        "__refill" => { reject_extra(rest)?; let (repo, backend) = context()?; pool::refill_background(&repo, backend.as_ref()) }
        "__reap" => {
            crate::ensure!(rest.len() == 1, "usage: supertree __reap <trash-entry>"); let (repo, backend) = context()?;
            trash::reap_background(&repo, backend.as_ref(), Path::new(&rest[0]))
        }
        other => fail(format!("unknown command `{other}`; run `supertree help`")),
    }
}
#[rustfmt::skip]
fn cmd_init(args: &[String]) -> Res<()> {
    let opts = parse_build_options(args)?; let (repo, backend) = context()?;
    golden::init(&repo, backend.as_ref(), opts).map(|_| ())
}
#[rustfmt::skip]
fn cmd_refresh(args: &[String]) -> Res<()> {
    let opts = parse_build_options(args)?; let (repo, backend) = context()?;
    golden::refresh(&repo, backend.as_ref(), opts).map(|_| ())
}
#[rustfmt::skip]
fn cmd_new(args: &[String]) -> Res<()> {
    let (mut branch, mut options, mut index) = (None, clone::NewOptions::default(), 0);
    while index < args.len() {
        let arg = &args[index]; let flag = arg.split('=').next().unwrap_or(arg);
        match flag {
            "--name" => options.name = Some(take_value(args, &mut index, flag)?.to_string()),
            "--base" => options.base = Some(take_value(args, &mut index, flag)?.to_string()),
            "--existing" => options.existing = true,
            _ if arg.starts_with('-') => return fail(format!("unknown option `{arg}`")),
            _ if branch.is_none() => branch = Some(arg.clone()),
            _ => return fail(format!("unexpected argument `{arg}`")),
        }
        index += 1;
    }
    let Some(branch) = branch else { return fail("usage: supertree new <branch> [--name <name>] [--base <ref>] [--existing]"); };
    let (repo, backend) = context()?; let wt = clone::new_clone_with(&repo, backend.as_ref(), &ProcessTasks, &branch, &options)?;
    println!("{}", wt.display()); Ok(())
}
#[rustfmt::skip]
fn cmd_fork(args: &[String]) -> Res<()> {
    let (mut positional, mut name, mut index) = (Vec::new(), None, 0);
    while index < args.len() {
        let arg = &args[index]; let flag = arg.split('=').next().unwrap_or(arg);
        match flag {
            "--name" => name = Some(take_value(args, &mut index, flag)?.to_string()),
            _ if arg.starts_with('-') => return fail(format!("unknown option `{arg}`")),
            _ => positional.push(arg.clone()),
        }
        index += 1;
    }
    crate::ensure!(positional.len() == 2, "usage: supertree fork <source> <branch> [--name <name>]");
    let (repo, backend) = context()?; let wt = clone::fork_clone(&repo, backend.as_ref(), &positional[0], &positional[1], name.as_deref())?;
    println!("{}", wt.display()); Ok(())
}
#[rustfmt::skip]
fn cmd_rm(args: &[String]) -> Res<()> {
    let (mut name, mut force, mut delete_branch) = (None, false, false);
    for arg in args {
        match arg.as_str() {
            "--force" => force = true, "--delete-branch" => delete_branch = true,
            _ if arg.starts_with('-') => return fail(format!("unknown option `{arg}`")),
            _ if name.is_none() => name = Some(arg.clone()),
            _ => return fail(format!("unexpected argument `{arg}`")),
        }
    }
    let Some(name) = name else { return fail("usage: supertree rm <name> [--force] [--delete-branch]"); };
    let (repo, backend) = context()?;
    trash::remove(&repo, backend.as_ref(), &ProcessTasks, &name, force, delete_branch)
}
#[rustfmt::skip]
fn cmd_trash(args: &[String]) -> Res<()> {
    let (repo, backend) = context()?;
    match args.first().map(String::as_str) {
        None => {
            let items = trash::list(&repo)?; println!("{:<24}  {:<16}  PATH", "ID", "NAME");
            for item in items { let path = repo.clone_root.join(&item.entry.name).join(&repo.repo_name); println!("{:<24}  {:<16}  {}", item.id, item.entry.name, path.display()); }
            Ok(())
        }
        Some("empty") => { crate::ensure!(args.len() == 1, "usage: supertree trash empty"); println!("supertree: purged {} trash entries", trash::empty(&repo, backend.as_ref())?); Ok(()) }
        Some(other) => fail(format!("unknown trash subcommand `{other}`; usage: supertree trash [empty]")),
    }
}
#[rustfmt::skip]
fn cmd_restore(args: &[String]) -> Res<()> {
    crate::ensure!(args.len() == 1 && !args[0].starts_with('-'), "usage: supertree restore <name|id>");
    let (repo, backend) = context()?; let path = trash::restore(&repo, backend.as_ref(), &args[0])?;
    println!("{}", path.display()); Ok(())
}
#[rustfmt::skip]
fn cmd_checkpoint(args: &[String]) -> Res<()> {
    let (mut name, mut label, mut index) = (None, None, 0);
    while index < args.len() {
        let arg = &args[index]; let flag = arg.split('=').next().unwrap_or(arg);
        match flag {
            "--label" => label = Some(take_value(args, &mut index, flag)?.to_string()),
            _ if arg.starts_with('-') => return fail(format!("unknown option `{arg}`")),
            _ if name.is_none() => name = Some(arg.clone()),
            _ => return fail(format!("unexpected argument `{arg}`")),
        }
        index += 1;
    }
    let Some(name) = name else { return fail("usage: supertree checkpoint <clone> [--label <text>]"); };
    let (repo, backend) = context()?; let meta = checkpoints::create(&repo, backend.as_ref(), &name, label.as_deref())?;
    println!("{}", meta.id); Ok(())
}
#[rustfmt::skip]
fn cmd_checkpoints(args: &[String]) -> Res<()> {
    crate::ensure!(args.len() == 1 && !args[0].starts_with('-'), "usage: supertree checkpoints <clone>");
    let repo = Repo::discover()?; let items = checkpoints::list(&repo, &args[0])?;
    println!("{:<24}  {:<12}  LABEL", "ID", "CREATED");
    for meta in items { println!("{:<24}  {:<12}  {}", meta.id, meta.created_at, meta.label); }
    Ok(())
}
#[rustfmt::skip]
fn cmd_rewind(args: &[String]) -> Res<()> {
    let (mut positional, mut force) = (Vec::new(), false);
    for arg in args {
        match arg.as_str() {
            "--force" => force = true,
            _ if arg.starts_with('-') => return fail(format!("unknown option `{arg}`")),
            _ => positional.push(arg.clone()),
        }
    }
    crate::ensure!(positional.len() == 2, "usage: supertree rewind <clone> <id> [--force]");
    let (repo, backend) = context()?;
    checkpoints::rewind(&repo, backend.as_ref(), &positional[0], &positional[1], force)
}
#[rustfmt::skip]
fn cmd_checkpoint_drop(args: &[String]) -> Res<()> {
    crate::ensure!(args.len() == 2 && !args[0].starts_with('-') && !args[1].starts_with('-'), "usage: supertree checkpoint-drop <clone> <id>");
    let (repo, backend) = context()?;
    checkpoints::drop_checkpoint(&repo, backend.as_ref(), &args[0], &args[1])
}
#[rustfmt::skip]
fn cmd_maintain(args: &[String]) -> Res<()> {
    let mut refresh = false;
    for arg in args { match arg.as_str() { "--refresh" => refresh = true, _ => return fail(format!("unknown option `{arg}`; usage: supertree maintain [--refresh]")) } }
    let (repo, backend) = context()?; let report = maintenance::run(&repo, backend.as_ref(), refresh)?;
    if report.skipped_lock { println!("supertree: maintenance already running"); return Ok(()); }
    println!("supertree: gc checked {} trash entries (purged {}), cleaned {} stale clones and {} stale pool slots", report.gc.trash_checked, report.gc.trash_purged, report.gc.stale_clones, report.gc.stale_pool_slots);
    if let Some(meta) = report.refreshed { println!("supertree: refreshed golden gen {} at {}", meta.generation, supertree_core::util::short(&meta.commit)); }
    else if refresh && report.up_to_date { println!("supertree: golden up to date"); }
    Ok(())
}
#[rustfmt::skip]
fn cmd_service(args: &[String]) -> Res<()> {
    let Some(action) = args.first().map(String::as_str) else { return fail("usage: supertree service <install|uninstall|status>"); };
    let rest = &args[1..];
    match action {
        "install" => {
            let (mut interval, mut refresh, mut index) = (60u32, true, 0);
            while index < rest.len() {
                let arg = &rest[index]; let flag = arg.split('=').next().unwrap_or(arg);
                match flag {
                    "--interval" => { let raw = take_value(rest, &mut index, flag)?; interval = raw.parse().map_err(|_| format!("--interval must be a number: {raw}"))?; }
                    "--no-refresh" => refresh = false,
                    _ => return fail(format!("unknown option `{arg}`")),
                }
                index += 1;
            }
            supertree_core::service::validate_interval(interval)?; let repo = Repo::discover()?;
            crate::ensure!(repo.config_path().is_file(), "repository is not initialized; run `supertree init` first");
            let exe = std::env::current_exe().map_err(|e| format!("current executable: {e}"))?;
            for path in service::install(&repo, interval, refresh, &exe)? { println!("installed {}", path.display()); }
            Ok(())
        }
        "uninstall" => { reject_extra(rest)?; let repo = Repo::discover()?; for path in service::uninstall(&repo)? { println!("removed {}", path.display()); } Ok(()) }
        "status" => {
            reject_extra(rest)?; let repo = Repo::discover()?; let (installed, paths) = service::status(&repo)?;
            println!("service {}", if installed { "installed" } else { "not installed" });
            for path in paths { println!("{}", path.display()); } Ok(())
        }
        other => fail(format!("unknown service action `{other}`; usage: supertree service <install|uninstall|status>")),
    }
}
#[rustfmt::skip]
fn cmd_mount(args: &[String]) -> Res<()> {
    let mut name: Option<String> = None;
    for arg in args { crate::ensure!(!arg.starts_with('-'), "unknown option `{arg}`"); crate::ensure!(name.is_none(), "unexpected argument `{arg}`"); name = Some(arg.clone()); }
    let (repo, backend) = context()?; clone::mount(&repo, backend.as_ref(), name.as_deref())
}
#[rustfmt::skip]
fn parse_build_options(args: &[String]) -> Res<BuildOptions> {
    let (mut opts, mut index) = (BuildOptions::default(), 0);
    while index < args.len() {
        let arg = &args[index]; let flag = arg.split('=').next().unwrap_or(arg);
        match flag {
            "--base" => opts.base = Some(take_value(args, &mut index, flag)?.to_string()),
            "--size" => opts.image_size = Some(take_value(args, &mut index, flag)?.to_string()),
            "--pool" => { let raw = take_value(args, &mut index, flag)?; opts.pool_depth = Some(raw.parse().map_err(|_| format!("--pool must be a number: {raw}"))?); }
            "--warm" => { let value = take_value(args, &mut index, flag)?.to_string(); opts.warm_steps.get_or_insert_with(Vec::new).push(WarmStep::command(value)); }
            "--watch" => { let value = take_value(args, &mut index, flag)?.to_string(); let Some(step) = opts.warm_steps.as_mut().and_then(|steps| steps.last_mut()) else { return fail("--watch must follow a --warm step"); }; step.watch.push(value); }
            "--full" => opts.full = true,
            "--copy" => { let value = take_value(args, &mut index, flag)?.to_string(); opts.copy_paths.get_or_insert_with(Vec::new).push(value); }
            "--no-detect" => opts.no_detect = true,
            "--trash-keep-days" => { let raw = take_value(args, &mut index, flag)?; let days: u32 = raw.parse().map_err(|_| format!("--trash-keep-days must be a number: {raw}"))?; opts.trash_keep_days = Some(days); }
            _ => return fail(format!("unknown option `{arg}`")),
        }
        index += 1;
    }
    Ok(opts)
}
#[rustfmt::skip]
fn take_value<'a>(args: &'a [String], index: &mut usize, flag: &str) -> Res<&'a str> {
    assert!(!flag.is_empty()); let arg = &args[*index];
    if let Some((_, value)) = arg.split_once('=') { crate::ensure!(!value.is_empty(), "{flag} needs a value"); return Ok(value); }
    *index += 1; let Some(value) = args.get(*index) else { return fail(format!("{flag} needs a value")) };
    Ok(value.as_str())
}
#[rustfmt::skip]
fn reject_extra(args: &[String]) -> Res<()> {
    crate::ensure!(args.is_empty(), "unexpected argument `{}`", args[0]); Ok(())
}
