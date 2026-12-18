use crate::clone::CloneInfo;
use crate::util::{Res, fail};

pub const TUI_CLONES_MAX: usize = 256;
pub const TUI_ROWS_MAX: usize = 12;
pub const TUI_LINE_WIDTH: usize = 80;
pub const TUI_INPUT_MAX_BYTES: usize = 512;
pub const TUI_STEPS_MAX: u32 = 10_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TuiClone {
    pub name: String,
    pub branch: String,
    pub mounted: bool,
    pub path: String,
}

impl TuiClone {
    pub fn from_info(info: &CloneInfo) -> Self {
        assert!(!info.meta.name.is_empty());
        assert!(!info.meta.branch.is_empty());
        Self {
            name: info.meta.name.clone(),
            branch: info.meta.branch.clone(),
            mounted: info.mounted,
            path: info.meta.path.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TuiKey {
    Up,
    Down,
    Mount,
    Refresh,
    Remove,
    Confirm,
    Cancel,
    Quit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TuiAction {
    None,
    Refresh,
    Mount(String),
    Remove(String),
    Quit,
}

pub struct TuiState {
    clones: Vec<TuiClone>,
    selected: usize,
    confirm_remove: Option<String>,
    message: String,
    quit: bool,
}

impl TuiState {
    pub fn new(clones: Vec<TuiClone>) -> Res<Self> {
        if clones.len() > TUI_CLONES_MAX {
            return fail(format!(
                "too many clones for tui: {} exceeds {TUI_CLONES_MAX}",
                clones.len()
            ));
        }
        let count = clones.len();
        let message = if count == 0 {
            "no clones; press r to refresh".to_string()
        } else {
            format!("{count} clone(s)")
        };
        Ok(Self {
            clones,
            selected: 0,
            confirm_remove: None,
            message,
            quit: false,
        })
    }

    pub fn clones(&self) -> &[TuiClone] {
        &self.clones
    }

    pub fn selected(&self) -> usize {
        assert!(self.selected <= self.clones.len());
        self.selected
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn quit(&self) -> bool {
        self.quit
    }

    pub fn set_message(&mut self, message: impl Into<String>) {
        self.message = message.into();
    }

    pub fn replace_clones(&mut self, clones: Vec<TuiClone>) -> Res<()> {
        if clones.len() > TUI_CLONES_MAX {
            return fail(format!(
                "too many clones for tui: {} exceeds {TUI_CLONES_MAX}",
                clones.len()
            ));
        }
        let count = clones.len();
        self.clones = clones;
        self.selected = self.selected.min(count.saturating_sub(1));
        self.confirm_remove = None;
        assert!(self.selected <= self.clones.len());
        assert!(self.clones.len() <= TUI_CLONES_MAX);
        Ok(())
    }

    pub fn handle(&mut self, key: TuiKey) -> TuiAction {
        assert!(self.selected <= self.clones.len());
        if self.quit {
            return TuiAction::Quit;
        }
        if let Some(name) = self.confirm_remove.clone() {
            match key {
                TuiKey::Quit => {
                    self.confirm_remove = None;
                    self.quit = true;
                    return TuiAction::Quit;
                }
                TuiKey::Confirm => {
                    self.confirm_remove = None;
                    self.message = format!("removing `{name}`");
                    return TuiAction::Remove(name);
                }
                _ => {
                    self.confirm_remove = None;
                    self.message = "remove cancelled".to_string();
                    return TuiAction::None;
                }
            }
        }
        let action = match key {
            TuiKey::Up => {
                if self.selected > 0 {
                    self.selected -= 1;
                }
                TuiAction::None
            }
            TuiKey::Down => {
                if self.selected + 1 < self.clones.len() {
                    self.selected += 1;
                }
                TuiAction::None
            }
            TuiKey::Refresh => {
                self.message = "refreshing".to_string();
                TuiAction::Refresh
            }
            TuiKey::Mount => match self.clones.get(self.selected) {
                Some(clone) => {
                    self.message = format!("mounting `{}`", clone.name);
                    TuiAction::Mount(clone.name.clone())
                }
                None => {
                    self.message = "no clone selected".to_string();
                    TuiAction::None
                }
            },
            TuiKey::Remove => match self.clones.get(self.selected) {
                Some(clone) => {
                    self.confirm_remove = Some(clone.name.clone());
                    self.message = format!(
                        "remove `{}`? press y to confirm, any other key cancels",
                        clone.name
                    );
                    TuiAction::None
                }
                None => {
                    self.message = "no clone selected".to_string();
                    TuiAction::None
                }
            },
            TuiKey::Confirm => {
                self.message = "nothing to confirm".to_string();
                TuiAction::None
            }
            TuiKey::Cancel => {
                self.message = "cancelled".to_string();
                TuiAction::None
            }
            TuiKey::Quit => {
                self.quit = true;
                TuiAction::Quit
            }
        };
        assert!(self.selected <= self.clones.len());
        action
    }

    pub fn render(&self) -> String {
        assert!(self.clones.len() <= TUI_CLONES_MAX);
        let mut lines = Vec::new();
        lines.push(format!(
            "supertree tui: {} clone(s)  j/k move  m mount  r refresh  d remove  q quit",
            self.clones.len()
        ));
        lines.push("  NAME             BRANCH           STATE     PATH".to_string());
        if self.clones.is_empty() {
            lines.push("  (no clones)".to_string());
        } else {
            let page = (self.selected / TUI_ROWS_MAX) * TUI_ROWS_MAX;
            let end = (page + TUI_ROWS_MAX).min(self.clones.len());
            for (index, clone) in self.clones.iter().enumerate().take(end).skip(page) {
                let marker = if index == self.selected { ">" } else { " " };
                let state = if clone.mounted { "mounted" } else { "detached" };
                lines.push(format!(
                    "{marker} {:<16} {:<16} {:<8} {}",
                    clone.name, clone.branch, state, clone.path
                ));
            }
            if self.clones.len() > TUI_ROWS_MAX {
                lines.push(format!(
                    "rows {}-{} of {}",
                    page + 1,
                    end,
                    self.clones.len()
                ));
            }
        }
        lines.push(format!("status: {}", self.message));
        assert!(lines.len() <= TUI_ROWS_MAX + 4);
        lines
            .into_iter()
            .map(|line| truncate_chars(&line, TUI_LINE_WIDTH))
            .collect::<Vec<String>>()
            .join("\n")
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    assert!(max_chars > 0);
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('~');
    assert_eq!(out.chars().count(), max_chars);
    out
}

pub fn decode_input(bytes: &[u8]) -> Res<Vec<TuiKey>> {
    if bytes.len() > TUI_INPUT_MAX_BYTES {
        return fail(format!("tui input exceeds {TUI_INPUT_MAX_BYTES} bytes"));
    }
    let mut keys = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        match byte {
            b'k' | b'K' => keys.push(TuiKey::Up),
            b'j' | b'J' => keys.push(TuiKey::Down),
            b'm' | b'M' => keys.push(TuiKey::Mount),
            b'r' | b'R' => keys.push(TuiKey::Refresh),
            b'd' | b'D' => keys.push(TuiKey::Remove),
            b'y' | b'Y' => keys.push(TuiKey::Confirm),
            b'n' | b'N' => keys.push(TuiKey::Cancel),
            b'q' | b'Q' | 0x03 => keys.push(TuiKey::Quit),
            0x1b => {
                if index + 2 < bytes.len() && bytes[index + 1] == b'[' {
                    match bytes[index + 2] {
                        b'A' => keys.push(TuiKey::Up),
                        b'B' => keys.push(TuiKey::Down),
                        _ => {}
                    }
                    index += 3;
                    continue;
                }
                index += 1;
                continue;
            }
            b'\n' | b'\r' | b' ' | b'\t' => {
                index += 1;
                continue;
            }
            _ => keys.push(TuiKey::Cancel),
        }
        index += 1;
    }
    assert!(keys.len() <= TUI_INPUT_MAX_BYTES);
    Ok(keys)
}
