use std::io::{self, IsTerminal, Read, Write};
use std::process::{Command, Stdio};

use supertree_core::backend::Backend;
use supertree_core::clone;
use supertree_core::repo::Repo;
use supertree_core::task::Tasks;
use supertree_core::trash;
use supertree_core::tui::{
    TUI_INPUT_MAX_BYTES, TUI_STEPS_MAX, TuiAction, TuiClone, TuiState, decode_input,
};
use supertree_core::util::{Res, fail};

fn load_clones(repo: &Repo, backend: &dyn Backend) -> Res<Vec<TuiClone>> {
    let infos = clone::list(repo, backend)?;
    Ok(infos.iter().map(TuiClone::from_info).collect())
}

fn reload_clones(repo: &Repo, backend: &dyn Backend, state: &mut TuiState) -> Res<usize> {
    let infos = clone::list(repo, backend)?;
    let count = infos.len();
    let clones: Vec<TuiClone> = infos.iter().map(TuiClone::from_info).collect();
    state.replace_clones(clones)?;
    Ok(count)
}

fn apply_action(
    repo: &Repo,
    backend: &dyn Backend,
    tasks: &dyn Tasks,
    state: &mut TuiState,
    action: TuiAction,
) -> Res<()> {
    match action {
        TuiAction::None | TuiAction::Quit => {}
        TuiAction::Refresh => {
            let count = reload_clones(repo, backend, state)?;
            state.set_message(format!("refreshed: {count} clone(s)"));
        }
        TuiAction::Mount(name) => match clone::mount(repo, backend, Some(&name)) {
            Ok(()) => {
                let count = reload_clones(repo, backend, state)?;
                state.set_message(format!("mounted `{name}` ({count} clone(s))"));
            }
            Err(error) => state.set_message(format!("mount failed: {error}")),
        },
        TuiAction::Remove(name) => match trash::remove(repo, backend, tasks, &name, false, false) {
            Ok(()) => {
                let count = reload_clones(repo, backend, state)?;
                state.set_message(format!("removed `{name}` to trash ({count} clone(s))"));
            }
            Err(error) => state.set_message(format!("remove failed: {error}")),
        },
    }
    assert!(!state.message().is_empty());
    Ok(())
}

fn run_scripted(
    repo: &Repo,
    backend: &dyn Backend,
    tasks: &dyn Tasks,
    state: &mut TuiState,
) -> Res<()> {
    let stdin = io::stdin();
    let mut bytes = Vec::new();
    stdin
        .lock()
        .take((TUI_INPUT_MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read tui input: {e}"))?;
    if bytes.len() > TUI_INPUT_MAX_BYTES {
        return fail(format!("tui input exceeds {TUI_INPUT_MAX_BYTES} bytes"));
    }
    let keys = decode_input(&bytes)?;
    println!("{}", state.render());
    let mut steps = 0u32;
    for key in keys {
        steps = steps.saturating_add(1);
        if steps > TUI_STEPS_MAX {
            return fail("tui step limit exceeded");
        }
        let action = state.handle(key);
        if matches!(action, TuiAction::Quit) {
            break;
        }
        apply_action(repo, backend, tasks, state, action)?;
        println!("\n{}", state.render());
        if state.quit() {
            break;
        }
    }
    assert!(state.selected() <= state.clones().len());
    Ok(())
}

fn stty_query() -> Res<String> {
    let output = Command::new("stty")
        .arg("-g")
        .stdin(Stdio::inherit())
        .output()
        .map_err(|e| format!("stty -g: {e}"))?;
    if !output.status.success() {
        return fail(format!(
            "stty -g failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let saved = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if saved.is_empty() {
        return fail("stty -g returned empty terminal settings");
    }
    Ok(saved)
}

fn stty_set(settings: &str) -> Res<()> {
    if settings.is_empty() {
        return fail("terminal settings must not be empty");
    }
    let status = Command::new("stty")
        .args(settings.split_whitespace())
        .stdin(Stdio::inherit())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("stty: {e}"))?;
    if !status.success() {
        return fail("stty failed to apply terminal settings");
    }
    Ok(())
}

struct TerminalGuard {
    saved: String,
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = stty_set(&self.saved);
        let mut out = io::stdout();
        let _ = out.write_all(b"\x1b[?25h");
        let _ = out.flush();
    }
}

fn terminal_loop(
    repo: &Repo,
    backend: &dyn Backend,
    tasks: &dyn Tasks,
    state: &mut TuiState,
    out: &mut io::StdoutLock<'_>,
) -> Res<()> {
    let mut steps = 0u32;
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let mut buffer = [0u8; 32];
    loop {
        let frame = state.render().replace('\n', "\r\n");
        write!(out, "\x1b[2J\x1b[H{frame}\r\n").map_err(|e| format!("tui render: {e}"))?;
        out.flush().map_err(|e| format!("tui flush: {e}"))?;
        let read = input
            .read(&mut buffer)
            .map_err(|e| format!("tui read: {e}"))?;
        if read == 0 {
            break;
        }
        let keys = decode_input(&buffer[..read])?;
        if keys.is_empty() {
            continue;
        }
        let mut done = false;
        for key in keys {
            steps = steps.saturating_add(1);
            if steps > TUI_STEPS_MAX {
                return fail("tui step limit exceeded");
            }
            let action = state.handle(key);
            if matches!(action, TuiAction::Quit) {
                done = true;
                break;
            }
            apply_action(repo, backend, tasks, state, action)?;
            if state.quit() {
                done = true;
                break;
            }
        }
        if done {
            break;
        }
    }
    assert!(steps <= TUI_STEPS_MAX);
    Ok(())
}

fn run_terminal(
    repo: &Repo,
    backend: &dyn Backend,
    tasks: &dyn Tasks,
    state: &mut TuiState,
) -> Res<()> {
    let saved = stty_query()?;
    stty_set("-echo -icanon -isig min 1 time 0")?;
    let guard = TerminalGuard { saved };
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let _ = out.write_all(b"\x1b[?25l");
    let _ = out.flush();
    let result = terminal_loop(repo, backend, tasks, state, &mut out);
    drop(out);
    drop(guard);
    result
}

pub fn run(repo: &Repo, backend: &dyn Backend, tasks: &dyn Tasks) -> Res<()> {
    let clones = load_clones(repo, backend)?;
    let mut state = TuiState::new(clones)?;
    if io::stdin().is_terminal() && io::stdout().is_terminal() {
        run_terminal(repo, backend, tasks, &mut state)
    } else {
        run_scripted(repo, backend, tasks, &mut state)
    }
}
