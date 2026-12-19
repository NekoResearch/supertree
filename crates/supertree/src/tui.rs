use std::{
    io::{self, IsTerminal, Read, Write},
    process::{Command, Stdio},
};
use supertree_core::{
    backend::Backend,
    clone,
    repo::Repo,
    task::Tasks,
    trash,
    tui::{TUI_INPUT_MAX_BYTES, TUI_STEPS_MAX, TuiAction, TuiClone, TuiState, decode_input},
    util::Res,
};
fn load_clones(repo: &Repo, backend: &dyn Backend) -> Res<Vec<TuiClone>> {
    Ok(clone::list(repo, backend)?.iter().map(TuiClone::from_info).collect())
}
#[rustfmt::skip]
fn reload_clones(repo: &Repo, backend: &dyn Backend, state: &mut TuiState) -> Res<usize> {
    let clones = load_clones(repo, backend)?; let count = clones.len(); state.replace_clones(clones)?; Ok(count)
}
#[rustfmt::skip]
fn reload_with(repo: &Repo, backend: &dyn Backend, state: &mut TuiState, message: impl FnOnce(usize) -> String) -> Res<()> {
    let count = reload_clones(repo, backend, state)?; state.set_message(message(count)); Ok(())
}
#[rustfmt::skip]
fn apply_action(repo: &Repo, backend: &dyn Backend, tasks: &dyn Tasks, state: &mut TuiState, action: TuiAction) -> Res<()> {
    match action {
        TuiAction::None | TuiAction::Quit => {}
        TuiAction::Refresh => { reload_with(repo, backend, state, |count| format!("refreshed: {count} clone(s)"))?; }
        TuiAction::Mount(name) => match clone::mount(repo, backend, Some(&name)) {
            Ok(()) => { reload_with(repo, backend, state, |count| format!("mounted `{name}` ({count} clone(s))"))?; }
            Err(error) => state.set_message(format!("mount failed: {error}")),
        },
        TuiAction::Remove(name) => match trash::remove(repo, backend, tasks, &name, false, false) {
            Ok(()) => { reload_with(repo, backend, state, |count| format!("removed `{name}` to trash ({count} clone(s))"))?; }
            Err(error) => state.set_message(format!("remove failed: {error}")),
        },
    }
    assert!(!state.message().is_empty()); Ok(())
}
#[rustfmt::skip]
fn run_scripted(repo: &Repo, backend: &dyn Backend, tasks: &dyn Tasks, state: &mut TuiState) -> Res<()> {
    let mut bytes = Vec::new();
    io::stdin().lock().take((TUI_INPUT_MAX_BYTES + 1) as u64).read_to_end(&mut bytes).map_err(|e| format!("read tui input: {e}"))?;
    crate::ensure!(bytes.len() <= TUI_INPUT_MAX_BYTES, "tui input exceeds {TUI_INPUT_MAX_BYTES} bytes");
    let keys = decode_input(&bytes)?; println!("{}", state.render()); let mut steps = 0u32;
    for key in keys {
        steps = steps.saturating_add(1); crate::ensure!(steps <= TUI_STEPS_MAX, "tui step limit exceeded");
        let action = state.handle(key); if matches!(action, TuiAction::Quit) { break; }
        apply_action(repo, backend, tasks, state, action)?; println!("\n{}", state.render()); if state.quit() { break; }
    }
    assert!(state.selected() <= state.clones().len()); Ok(())
}
#[rustfmt::skip]
fn stty_query() -> Res<String> {
    let output = Command::new("stty").arg("-g").stdin(Stdio::inherit()).output().map_err(|e| format!("stty -g: {e}"))?;
    crate::ensure!(output.status.success(), "stty -g failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    let saved = String::from_utf8_lossy(&output.stdout).trim().to_string();
    crate::ensure!(!saved.is_empty(), "stty -g returned empty terminal settings"); Ok(saved)
}
#[rustfmt::skip]
fn stty_set(settings: &str) -> Res<()> {
    crate::ensure!(!settings.is_empty(), "terminal settings must not be empty");
    let status = Command::new("stty").args(settings.split_whitespace()).stdin(Stdio::inherit()).stdout(Stdio::null()).stderr(Stdio::null()).status().map_err(|e| format!("stty: {e}"))?;
    crate::ensure!(status.success(), "stty failed to apply terminal settings"); Ok(())
}
struct TerminalGuard {
    saved: String,
}
#[rustfmt::skip]
impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = stty_set(&self.saved); let _ = io::stdout().write_all(b"\x1b[?25h"); let _ = io::stdout().flush();
    }
}
#[rustfmt::skip]
fn terminal_loop(repo: &Repo, backend: &dyn Backend, tasks: &dyn Tasks, state: &mut TuiState, out: &mut io::StdoutLock<'_>) -> Res<()> {
    let (mut steps, mut buffer) = (0u32, [0u8; 32]); let mut input = io::stdin().lock();
    loop {
        let frame = state.render().replace('\n', "\r\n");
        write!(out, "\x1b[2J\x1b[H{frame}\r\n").map_err(|e| format!("tui render: {e}"))?;
        out.flush().map_err(|e| format!("tui flush: {e}"))?;
        let read = input.read(&mut buffer).map_err(|e| format!("tui read: {e}"))?;
        if read == 0 { break; }
        let keys = decode_input(&buffer[..read])?; if keys.is_empty() { continue; }
        let mut done = false;
        for key in keys {
            steps = steps.saturating_add(1); crate::ensure!(steps <= TUI_STEPS_MAX, "tui step limit exceeded");
            let action = state.handle(key);
            if matches!(action, TuiAction::Quit) { done = true; break; }
            apply_action(repo, backend, tasks, state, action)?; if state.quit() { done = true; break; }
        }
        if done { break; }
    }
    assert!(steps <= TUI_STEPS_MAX); Ok(())
}
#[rustfmt::skip]
fn run_terminal(repo: &Repo, backend: &dyn Backend, tasks: &dyn Tasks, state: &mut TuiState) -> Res<()> {
    let saved = stty_query()?; stty_set("-echo -icanon -isig min 1 time 0")?; let guard = TerminalGuard { saved };
    let mut out = io::stdout().lock(); let _ = out.write_all(b"\x1b[?25l"); let _ = out.flush();
    let result = terminal_loop(repo, backend, tasks, state, &mut out); drop(out); drop(guard); result
}
#[rustfmt::skip]
pub fn run(repo: &Repo, backend: &dyn Backend, tasks: &dyn Tasks) -> Res<()> {
    let mut state = TuiState::new(load_clones(repo, backend)?)?;
    if io::stdin().is_terminal() && io::stdout().is_terminal() { run_terminal(repo, backend, tasks, &mut state) }
    else { run_scripted(repo, backend, tasks, &mut state) }
}
