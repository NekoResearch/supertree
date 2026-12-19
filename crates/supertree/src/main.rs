mod hooks;
mod platform;
mod service;
mod tui;

use std::fs;
use std::path::Path;

use supertree_core::checkpoints;
use supertree_core::clone;
use supertree_core::gc;
use supertree_core::golden;
use supertree_core::golden::BuildOptions;
use supertree_core::maintenance;
use supertree_core::model::WarmStep;
use supertree_core::pool;
use supertree_core::repo::Repo;
use supertree_core::task::Tasks;
use supertree_core::trash;
use supertree_core::util::{Res, fail};

struct ProcessTasks;

unsafe extern "C" {
    fn fork() -> i32;
    fn _exit(status: i32) -> !;
    fn setpgid(pid: i32, pgid: i32) -> i32;
    fn dup2(oldfd: i32, newfd: i32) -> i32;
}

impl Tasks for ProcessTasks {
    fn refill(&self, repo: &Repo) {
        background_child(repo, "refill.log", || {
            let backend = platform::backend();
            pool::refill_background(repo, backend.as_ref())
        });
    }

    fn reap(&self, repo: &Repo, trash_entry: &Path) {
        background_child(repo, "reap.log", || {
            let backend = platform::backend();
            trash::reap_background(repo, backend.as_ref(), trash_entry)
        });
    }
}

fn redirect_background(repo: &Repo, log_name: &str) {
    use std::os::fd::AsRawFd;
    assert!(repo.main_root.is_absolute());
    assert!(!log_name.is_empty());
    let null = fs::File::open("/dev/null");
    if let Ok(file) = &null {
        let _ = unsafe { dup2(file.as_raw_fd(), 0) };
    }
    let logs = repo.logs_dir();
    let _ = fs::create_dir_all(&logs);
    let log = fs::OpenOptions::new().create(true).append(true).open(logs.join(log_name));
    let target = match log {
        Ok(file) => file,
        Err(_) => match fs::File::open("/dev/null") {
            Ok(file) => file,
            Err(_) => return,
        },
    };
    let _ = unsafe { dup2(target.as_raw_fd(), 1) };
    let _ = unsafe { dup2(target.as_raw_fd(), 2) };
}

fn background_child(repo: &Repo, log_name: &str, action: impl FnOnce() -> Res<()>) {
    assert!(repo.main_root.is_absolute());
    assert!(!log_name.is_empty());
    let pid = unsafe { fork() };
    if pid != 0 {
        return;
    }
    let _ = unsafe { setpgid(0, 0) };
    let _ = std::env::set_current_dir(&repo.main_root);
    redirect_background(repo, log_name);
    let result = action();
    let code = match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("supertree: {error}");
            1
        }
    };
    unsafe { _exit(code) }
}

fn usage() -> String {
    let mut out = String::new();
    out.push_str("supertree 0.14.0: instant copy-on-write git worktrees\n\n");
    out.push_str("USAGE\n");
    out.push_str("  supertree init [--base <ref>] [--size <size>] [--pool <n>]\n");
    out.push_str("                 [--warm <cmd>]... [--watch <path>]... [--copy <path>]...\n");
    out.push_str("                 [--trash-keep-days <n>] [--no-detect]\n");
    out.push_str("  supertree new <branch> [--name <name>] [--base <ref>] [--existing]\n");
    out.push_str("  supertree fork <source> <branch> [--name <name>]\n");
    out.push_str("  supertree ls\n");
    out.push_str("  supertree tui\n");
    out.push_str("  supertree du\n");
    out.push_str("  supertree hook context\n");
    out.push_str("  supertree hooks install [--target claude|opencode] [--scope project|user]\n");
    out.push_str("  supertree hooks status [--target claude|opencode] [--scope project|user]\n");
    out.push_str("  supertree hooks uninstall [--target claude|opencode] [--scope project|user]\n");
    out.push_str("  supertree maintain [--refresh]\n");
    out.push_str("  supertree service install [--interval <minutes>] [--no-refresh]\n");
    out.push_str("  supertree service uninstall\n");
    out.push_str("  supertree service status\n");
    out.push_str("  supertree rm <name> [--force] [--delete-branch]\n");
    out.push_str("  supertree trash [empty]\n");
    out.push_str("  supertree restore <name|id>\n");
    out.push_str("  supertree checkpoint <clone> [--label <text>]\n");
    out.push_str("  supertree checkpoints <clone>\n");
    out.push_str("  supertree rewind <clone> <id> [--force]\n");
    out.push_str("  supertree checkpoint-drop <clone> <id>\n");
    out.push_str("  supertree mount [name]\n");
    out.push_str("  supertree refresh [--base <ref>] [--size <size>] [--pool <n>]\n");
    out.push_str("                    [--warm <cmd>]... [--watch <path>]... [--copy <path>]...\n");
    out.push_str("                    [--trash-keep-days <n>] [--full]\n");
    out.push_str("  supertree gc\n");
    out.push_str("  supertree deinit\n");
    out.push_str("  supertree help | version\n");
    out
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = dispatch(&args);
    if let Err(error) = result {
        eprintln!("supertree: {error}");
        std::process::exit(1);
    }
}

fn dispatch(args: &[String]) -> Res<()> {
    let Some(command) = args.first().map(String::as_str) else {
        print!("{}", usage());
        return Ok(());
    };
    let rest = &args[1..];
    match command {
        "help" | "--help" | "-h" => {
            reject_extra(rest)?;
            print!("{}", usage());
            Ok(())
        }
        "version" | "--version" => {
            reject_extra(rest)?;
            println!("supertree {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "init" => cmd_init(rest),
        "refresh" => cmd_refresh(rest),
        "new" => cmd_new(rest),
        "fork" => cmd_fork(rest),
        "hook" => {
            if rest.len() != 1 || rest[0] != "context" {
                return fail("usage: supertree hook context");
            }
            hooks::context()
        }
        "hooks" => {
            let Some(action) = rest.first().map(String::as_str) else {
                return fail(
                    "usage: supertree hooks <install|status|uninstall> [--target claude|opencode] [--scope project|user]",
                );
            };
            let action_args = &rest[1..];
            match action {
                "install" => hooks::install(action_args),
                "status" => hooks::status(action_args),
                "uninstall" => hooks::uninstall(action_args),
                other => fail(format!(
                    "unknown hooks action `{other}`; usage: supertree hooks <install|status|uninstall>"
                )),
            }
        }
        "maintain" => cmd_maintain(rest),
        "service" => cmd_service(rest),
        "du" => {
            reject_extra(rest)?;
            let repo = Repo::discover()?;
            let backend = platform::backend();
            let usage = clone::usage(&repo, backend.as_ref())?;
            clone::print_usage(&usage);
            Ok(())
        }
        "tui" => {
            reject_extra(rest)?;
            let repo = Repo::discover()?;
            let backend = platform::backend();
            let tasks = ProcessTasks;
            tui::run(&repo, backend.as_ref(), &tasks)
        }
        "ls" | "list" => {
            reject_extra(rest)?;
            let repo = Repo::discover()?;
            let backend = platform::backend();
            let infos = clone::list(&repo, backend.as_ref())?;
            clone::print_list(&infos);
            Ok(())
        }
        "rm" | "remove" => cmd_rm(rest),
        "mount" => cmd_mount(rest),
        "gc" => {
            reject_extra(rest)?;
            let repo = Repo::discover()?;
            let backend = platform::backend();
            let report = gc::run(&repo, backend.as_ref())?;
            println!(
                "supertree: checked {} trash entries, purged {}, cleaned {} stale clones, {} stale pool slots",
                report.trash_checked,
                report.trash_purged,
                report.stale_clones,
                report.stale_pool_slots
            );
            Ok(())
        }
        "trash" => cmd_trash(rest),
        "restore" => cmd_restore(rest),
        "checkpoint" => cmd_checkpoint(rest),
        "checkpoints" => cmd_checkpoints(rest),
        "rewind" => cmd_rewind(rest),
        "checkpoint-drop" => cmd_checkpoint_drop(rest),
        "deinit" => {
            reject_extra(rest)?;
            let repo = Repo::discover()?;
            let backend = platform::backend();
            golden::deinit(&repo, backend.as_ref())
        }
        "__refill" => {
            reject_extra(rest)?;
            let repo = Repo::discover()?;
            let backend = platform::backend();
            pool::refill_background(&repo, backend.as_ref())
        }
        "__reap" => {
            if rest.len() != 1 {
                return fail("usage: supertree __reap <trash-entry>");
            }
            let repo = Repo::discover()?;
            let backend = platform::backend();
            trash::reap_background(&repo, backend.as_ref(), Path::new(&rest[0]))
        }
        other => fail(format!("unknown command `{other}`; run `supertree help`")),
    }
}

fn cmd_init(args: &[String]) -> Res<()> {
    let opts = parse_build_options(args)?;
    let repo = Repo::discover()?;
    let backend = platform::backend();
    golden::init(&repo, backend.as_ref(), opts).map(|_| ())
}

fn cmd_refresh(args: &[String]) -> Res<()> {
    let opts = parse_build_options(args)?;
    let repo = Repo::discover()?;
    let backend = platform::backend();
    golden::refresh(&repo, backend.as_ref(), opts).map(|_| ())
}

fn cmd_new(args: &[String]) -> Res<()> {
    let mut branch: Option<String> = None;
    let mut options = clone::NewOptions::default();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let flag = arg.split('=').next().unwrap_or(arg);
        match flag {
            "--name" => {
                options.name = Some(take_value(args, &mut index, flag)?.to_string());
            }
            "--base" => {
                options.base = Some(take_value(args, &mut index, flag)?.to_string());
            }
            "--existing" => options.existing = true,
            _ if arg.starts_with('-') => return fail(format!("unknown option `{arg}`")),
            _ if branch.is_none() => branch = Some(arg.clone()),
            _ => return fail(format!("unexpected argument `{arg}`")),
        }
        index += 1;
    }
    let Some(branch) = branch else {
        return fail("usage: supertree new <branch> [--name <name>] [--base <ref>] [--existing]");
    };
    let repo = Repo::discover()?;
    let backend = platform::backend();
    let tasks = ProcessTasks;
    let wt = clone::new_clone_with(&repo, backend.as_ref(), &tasks, &branch, &options)?;
    println!("{}", wt.display());
    Ok(())
}

fn cmd_fork(args: &[String]) -> Res<()> {
    let mut positional: Vec<String> = Vec::new();
    let mut name: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let flag = arg.split('=').next().unwrap_or(arg);
        match flag {
            "--name" => name = Some(take_value(args, &mut index, flag)?.to_string()),
            _ if arg.starts_with('-') => return fail(format!("unknown option `{arg}`")),
            _ => positional.push(arg.clone()),
        }
        index += 1;
    }
    if positional.len() != 2 {
        return fail("usage: supertree fork <source> <branch> [--name <name>]");
    }
    let repo = Repo::discover()?;
    let backend = platform::backend();
    let wt = clone::fork_clone(
        &repo,
        backend.as_ref(),
        &positional[0],
        &positional[1],
        name.as_deref(),
    )?;
    println!("{}", wt.display());
    Ok(())
}

fn cmd_rm(args: &[String]) -> Res<()> {
    let mut name: Option<String> = None;
    let mut force = false;
    let mut delete_branch = false;
    for arg in args {
        match arg.as_str() {
            "--force" => force = true,
            "--delete-branch" => delete_branch = true,
            _ if arg.starts_with('-') => return fail(format!("unknown option `{arg}`")),
            _ if name.is_none() => name = Some(arg.clone()),
            _ => return fail(format!("unexpected argument `{arg}`")),
        }
    }
    let Some(name) = name else {
        return fail("usage: supertree rm <name> [--force] [--delete-branch]");
    };
    let repo = Repo::discover()?;
    let backend = platform::backend();
    let tasks = ProcessTasks;
    trash::remove(&repo, backend.as_ref(), &tasks, &name, force, delete_branch)
}

fn cmd_trash(args: &[String]) -> Res<()> {
    let repo = Repo::discover()?;
    let backend = platform::backend();
    match args.first().map(String::as_str) {
        None => {
            if args.len() > 1 {
                return fail("usage: supertree trash [empty]");
            }
            let items = trash::list(&repo)?;
            println!("{:<24}  {:<16}  PATH", "ID", "NAME");
            for item in items {
                let path = repo.clone_root.join(&item.entry.name).join(&repo.repo_name);
                println!("{:<24}  {:<16}  {}", item.id, item.entry.name, path.display());
            }
            Ok(())
        }
        Some("empty") => {
            if args.len() > 1 {
                return fail("usage: supertree trash empty");
            }
            let count = trash::empty(&repo, backend.as_ref())?;
            println!("supertree: purged {count} trash entries");
            Ok(())
        }
        Some(other) => {
            fail(format!("unknown trash subcommand `{other}`; usage: supertree trash [empty]"))
        }
    }
}

fn cmd_restore(args: &[String]) -> Res<()> {
    if args.len() != 1 || args[0].starts_with('-') {
        return fail("usage: supertree restore <name|id>");
    }
    let repo = Repo::discover()?;
    let backend = platform::backend();
    let path = trash::restore(&repo, backend.as_ref(), &args[0])?;
    println!("{}", path.display());
    Ok(())
}

fn cmd_checkpoint(args: &[String]) -> Res<()> {
    let mut name: Option<String> = None;
    let mut label: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let flag = arg.split('=').next().unwrap_or(arg);
        match flag {
            "--label" => label = Some(take_value(args, &mut index, flag)?.to_string()),
            _ if arg.starts_with('-') => return fail(format!("unknown option `{arg}`")),
            _ if name.is_none() => name = Some(arg.clone()),
            _ => return fail(format!("unexpected argument `{arg}`")),
        }
        index += 1;
    }
    let Some(name) = name else {
        return fail("usage: supertree checkpoint <clone> [--label <text>]");
    };
    let repo = Repo::discover()?;
    let backend = platform::backend();
    let meta = checkpoints::create(&repo, backend.as_ref(), &name, label.as_deref())?;
    println!("{}", meta.id);
    Ok(())
}

fn cmd_checkpoints(args: &[String]) -> Res<()> {
    if args.len() != 1 || args[0].starts_with('-') {
        return fail("usage: supertree checkpoints <clone>");
    }
    let repo = Repo::discover()?;
    let items = checkpoints::list(&repo, &args[0])?;
    println!("{:<24}  {:<12}  LABEL", "ID", "CREATED");
    for meta in items {
        println!("{:<24}  {:<12}  {}", meta.id, meta.created_at, meta.label);
    }
    Ok(())
}

fn cmd_rewind(args: &[String]) -> Res<()> {
    let mut positional: Vec<String> = Vec::new();
    let mut force = false;
    for arg in args {
        match arg.as_str() {
            "--force" => force = true,
            _ if arg.starts_with('-') => return fail(format!("unknown option `{arg}`")),
            _ => positional.push(arg.clone()),
        }
    }
    if positional.len() != 2 {
        return fail("usage: supertree rewind <clone> <id> [--force]");
    }
    let repo = Repo::discover()?;
    let backend = platform::backend();
    checkpoints::rewind(&repo, backend.as_ref(), &positional[0], &positional[1], force)
}

fn cmd_checkpoint_drop(args: &[String]) -> Res<()> {
    if args.len() != 2 || args[0].starts_with('-') || args[1].starts_with('-') {
        return fail("usage: supertree checkpoint-drop <clone> <id>");
    }
    let repo = Repo::discover()?;
    let backend = platform::backend();
    checkpoints::drop_checkpoint(&repo, backend.as_ref(), &args[0], &args[1])
}

fn cmd_maintain(args: &[String]) -> Res<()> {
    let mut refresh = false;
    for arg in args {
        match arg.as_str() {
            "--refresh" => refresh = true,
            _ => {
                return fail(format!(
                    "unknown option `{arg}`; usage: supertree maintain [--refresh]"
                ));
            }
        }
    }
    let repo = Repo::discover()?;
    let backend = platform::backend();
    let report = maintenance::run(&repo, backend.as_ref(), refresh)?;
    if report.skipped_lock {
        println!("supertree: maintenance already running");
        return Ok(());
    }
    println!(
        "supertree: gc checked {} trash entries (purged {}), cleaned {} stale clones and {} stale pool slots",
        report.gc.trash_checked,
        report.gc.trash_purged,
        report.gc.stale_clones,
        report.gc.stale_pool_slots
    );
    if let Some(meta) = report.refreshed {
        println!(
            "supertree: refreshed golden gen {} at {}",
            meta.generation,
            supertree_core::util::short(&meta.commit)
        );
    } else if refresh && report.up_to_date {
        println!("supertree: golden up to date");
    }
    Ok(())
}

fn cmd_service(args: &[String]) -> Res<()> {
    let Some(action) = args.first().map(String::as_str) else {
        return fail("usage: supertree service <install|uninstall|status>");
    };
    let rest = &args[1..];
    match action {
        "install" => {
            let mut interval = 60u32;
            let mut refresh = true;
            let mut index = 0;
            while index < rest.len() {
                let arg = &rest[index];
                let flag = arg.split('=').next().unwrap_or(arg);
                match flag {
                    "--interval" => {
                        let raw = take_value(rest, &mut index, flag)?;
                        interval = raw
                            .parse()
                            .map_err(|_| format!("--interval must be a number: {raw}"))?;
                    }
                    "--no-refresh" => refresh = false,
                    _ => return fail(format!("unknown option `{arg}`")),
                }
                index += 1;
            }
            supertree_core::service::validate_interval(interval)?;
            let repo = Repo::discover()?;
            if !repo.config_path().is_file() {
                return fail("repository is not initialized; run `supertree init` first");
            }
            let exe = std::env::current_exe().map_err(|e| format!("current executable: {e}"))?;
            let paths = service::install(&repo, interval, refresh, &exe)?;
            for path in paths {
                println!("installed {}", path.display());
            }
            Ok(())
        }
        "uninstall" => {
            reject_extra(rest)?;
            let repo = Repo::discover()?;
            let paths = service::uninstall(&repo)?;
            for path in paths {
                println!("removed {}", path.display());
            }
            Ok(())
        }
        "status" => {
            reject_extra(rest)?;
            let repo = Repo::discover()?;
            let (installed, paths) = service::status(&repo)?;
            println!("service {}", if installed { "installed" } else { "not installed" });
            for path in paths {
                println!("{}", path.display());
            }
            Ok(())
        }
        other => fail(format!(
            "unknown service action `{other}`; usage: supertree service <install|uninstall|status>"
        )),
    }
}

fn cmd_mount(args: &[String]) -> Res<()> {
    let mut name: Option<String> = None;
    for arg in args {
        if arg.starts_with('-') {
            return fail(format!("unknown option `{arg}`"));
        }
        if name.is_some() {
            return fail(format!("unexpected argument `{arg}`"));
        }
        name = Some(arg.clone());
    }
    let repo = Repo::discover()?;
    let backend = platform::backend();
    clone::mount(&repo, backend.as_ref(), name.as_deref())
}

fn parse_build_options(args: &[String]) -> Res<BuildOptions> {
    let mut opts = BuildOptions::default();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let flag = arg.split('=').next().unwrap_or(arg);
        match flag {
            "--base" => opts.base = Some(take_value(args, &mut index, flag)?.to_string()),
            "--size" => opts.image_size = Some(take_value(args, &mut index, flag)?.to_string()),
            "--pool" => {
                let raw = take_value(args, &mut index, flag)?;
                let depth: u32 =
                    raw.parse().map_err(|_| format!("--pool must be a number: {raw}"))?;
                opts.pool_depth = Some(depth);
            }
            "--warm" => {
                let value = take_value(args, &mut index, flag)?.to_string();
                opts.warm_steps.get_or_insert_with(Vec::new).push(WarmStep::command(value));
            }
            "--watch" => {
                let value = take_value(args, &mut index, flag)?.to_string();
                let Some(step) = opts.warm_steps.as_mut().and_then(|steps| steps.last_mut()) else {
                    return fail("--watch must follow a --warm step");
                };
                step.watch.push(value);
            }
            "--full" => opts.full = true,
            "--copy" => {
                let value = take_value(args, &mut index, flag)?.to_string();
                opts.copy_paths.get_or_insert_with(Vec::new).push(value);
            }
            "--no-detect" => opts.no_detect = true,
            "--trash-keep-days" => {
                let raw = take_value(args, &mut index, flag)?;
                let days: u32 = raw
                    .parse()
                    .map_err(|_| format!("--trash-keep-days must be a number: {raw}"))?;
                opts.trash_keep_days = Some(days);
            }
            _ => return fail(format!("unknown option `{arg}`")),
        }
        index += 1;
    }
    Ok(opts)
}

fn take_value<'a>(args: &'a [String], index: &mut usize, flag: &str) -> Res<&'a str> {
    assert!(!flag.is_empty());
    let arg = &args[*index];
    if let Some((_, value)) = arg.split_once('=') {
        if value.is_empty() {
            return fail(format!("{flag} needs a value"));
        }
        return Ok(value);
    }
    *index += 1;
    let Some(value) = args.get(*index) else {
        return fail(format!("{flag} needs a value"));
    };
    Ok(value.as_str())
}

fn reject_extra(args: &[String]) -> Res<()> {
    if let Some(extra) = args.first() {
        return fail(format!("unexpected argument `{extra}`"));
    }
    Ok(())
}
