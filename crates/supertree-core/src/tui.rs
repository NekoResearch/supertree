use crate::{clone::CloneInfo, util::Res};
pub const TUI_CLONES_MAX: usize = 256;
pub const TUI_ROWS_MAX: usize = 12;
pub const TUI_LINE_WIDTH: usize = 80;
pub const TUI_INPUT_MAX_BYTES: usize = 512;
pub const TUI_STEPS_MAX: u32 = 10_000;
#[rustfmt::skip]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TuiClone { pub name: String, pub branch: String, pub mounted: bool, pub path: String }
#[rustfmt::skip]
impl TuiClone {
    pub fn from_info(info: &CloneInfo) -> Self {
        let crate::model::CloneMeta { name: n, branch: b, path: p, .. } = &info.meta;
        assert!(!n.is_empty()); assert!(!b.is_empty());
        Self { name: n.clone(), branch: b.clone(), mounted: info.mounted, path: p.clone() }
    }
}
#[rustfmt::skip]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TuiKey { Up, Down, Mount, Refresh, Remove, Confirm, Cancel, Quit }
#[rustfmt::skip]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TuiAction { None, Refresh, Mount(String), Remove(String), Quit }
#[rustfmt::skip]
pub struct TuiState { clones: Vec<TuiClone>, selected: usize, confirm_remove: Option<String>, message: String, quit: bool }
#[rustfmt::skip]
impl TuiState {
    pub fn new(clones: Vec<TuiClone>) -> Res<Self> {
        let count = check_count(clones.len())?;
        let message = if count == 0 { "no clones; press r to refresh".to_string() } else { format!("{count} clone(s)") };
        Ok(Self { clones, selected: 0, confirm_remove: None, message, quit: false })
    }
    pub fn clones(&self) -> &[TuiClone] { &self.clones }
    pub fn selected(&self) -> usize { assert!(self.selected <= self.clones.len()); self.selected }
    pub fn message(&self) -> &str { &self.message }
    pub fn quit(&self) -> bool { self.quit }
    pub fn set_message(&mut self, message: impl Into<String>) { self.message = message.into(); }
    pub fn replace_clones(&mut self, clones: Vec<TuiClone>) -> Res<()> {
        check_count(clones.len())?; self.clones = clones;
        self.selected = self.selected.min(self.clones.len().saturating_sub(1)); self.confirm_remove = None;
        assert!(self.selected <= self.clones.len()); assert!(self.clones.len() <= TUI_CLONES_MAX);
        Ok(())
    }
    pub fn handle(&mut self, key: TuiKey) -> TuiAction {
        assert!(self.selected <= self.clones.len());
        if self.quit { return TuiAction::Quit; }
        if let Some(n) = self.confirm_remove.take() {
            return match key {
                TuiKey::Quit => self.quit_action(),
                TuiKey::Confirm => self.respond(format!("removing `{n}`"), TuiAction::Remove(n)),
                _ => self.respond("remove cancelled", TuiAction::None),
            };
        }
        let max = self.clones.len().saturating_sub(1);
        let action = match key {
            TuiKey::Up => (self.selected = self.selected.saturating_sub(1), TuiAction::None).1,
            TuiKey::Down => (self.selected = (self.selected + 1).min(max).max(self.selected), TuiAction::None).1,
            TuiKey::Refresh => self.respond("refreshing", TuiAction::Refresh),
            TuiKey::Mount => match self.clones.get(self.selected).map(|c| c.name.clone()) {
                Some(n) => self.respond(format!("mounting `{n}`"), TuiAction::Mount(n)),
                None => self.respond("no clone selected", TuiAction::None),
            },
            TuiKey::Remove => match self.clones.get(self.selected) {
                Some(clone) => self.confirm(clone.name.clone()),
                None => self.respond("no clone selected", TuiAction::None),
            },
            TuiKey::Confirm => self.respond("nothing to confirm", TuiAction::None),
            TuiKey::Cancel => self.respond("cancelled", TuiAction::None),
            TuiKey::Quit => self.quit_action(),
        };
        assert!(self.selected <= self.clones.len());
        action
    }
    fn respond(&mut self, message: impl Into<String>, action: TuiAction) -> TuiAction { self.set_message(message); action }
    fn quit_action(&mut self) -> TuiAction { self.quit = true; TuiAction::Quit }
    fn confirm(&mut self, n: String) -> TuiAction {
        self.confirm_remove = Some(n.clone());
        self.message = format!("remove `{n}`? press y to confirm, any other key cancels");
        TuiAction::None
    }
    pub fn render(&self) -> String {
        assert!(self.clones.len() <= TUI_CLONES_MAX);
        let mut lines = vec![format!("supertree tui: {} clone(s)  j/k move  m mount  r refresh  d remove  q quit", self.clones.len()), "  NAME             BRANCH           STATE     PATH".to_string()];
        if self.clones.is_empty() { lines.push("  (no clones)".to_string()); } else {
            let page = (self.selected / TUI_ROWS_MAX) * TUI_ROWS_MAX; let end = (page + TUI_ROWS_MAX).min(self.clones.len());
            for (index, clone) in self.clones.iter().enumerate().take(end).skip(page) {
                let marker = if index == self.selected { ">" } else { " " }; let state = if clone.mounted { "mounted" } else { "detached" };
                lines.push(format!("{marker} {:<16} {:<16} {:<8} {}", clone.name, clone.branch, state, clone.path));
            }
            if self.clones.len() > TUI_ROWS_MAX { lines.push(format!("rows {}-{} of {}", page + 1, end, self.clones.len())); }
        }
        lines.push(format!("status: {}", self.message)); assert!(lines.len() <= TUI_ROWS_MAX + 4);
        lines.iter().map(|line| truncate_chars(line, TUI_LINE_WIDTH)).collect::<Vec<String>>().join("\n")
    }
}
#[rustfmt::skip]
fn check_count(count: usize) -> Res<usize> {
    if count > TUI_CLONES_MAX { return Err(format!("too many clones for tui: {count} exceeds {TUI_CLONES_MAX}")); }
    Ok(count)
}
#[rustfmt::skip]
fn truncate_chars(text: &str, max_chars: usize) -> String {
    assert!(max_chars > 0);
    if text.chars().count() <= max_chars { return text.to_string(); }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect(); out.push('~');
    assert_eq!(out.chars().count(), max_chars); out
}
#[rustfmt::skip]
pub fn decode_input(bytes: &[u8]) -> Res<Vec<TuiKey>> {
    if bytes.len() > TUI_INPUT_MAX_BYTES { return Err(format!("tui input exceeds {TUI_INPUT_MAX_BYTES} bytes")); }
    let mut keys = Vec::new(); let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index]; index += 1;
        match byte {
            0x1b => {
                if index + 1 < bytes.len() && bytes[index] == b'[' {
                    match bytes[index + 1] { b'A' => keys.push(TuiKey::Up), b'B' => keys.push(TuiKey::Down), _ => {} }
                    index += 2;
                }
            }
            b'\n' | b'\r' | b' ' | b'\t' => {}
            _ => match byte.to_ascii_lowercase() {
                b'k' => keys.push(TuiKey::Up), b'j' => keys.push(TuiKey::Down), b'm' => keys.push(TuiKey::Mount), b'r' => keys.push(TuiKey::Refresh),
                b'd' => keys.push(TuiKey::Remove), b'y' => keys.push(TuiKey::Confirm), b'n' => keys.push(TuiKey::Cancel),
                b'q' | 0x03 => keys.push(TuiKey::Quit), _ => keys.push(TuiKey::Cancel),
            },
        }
    }
    assert!(keys.len() <= TUI_INPUT_MAX_BYTES); Ok(keys)
}
