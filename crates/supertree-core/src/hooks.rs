use std::path::Path;

use crate::util::{Res, fail, validate_line};

pub const HOOK_CONTEXT_MAX_BYTES: usize = 2048;
pub const HOOK_CONTEXT_CLONES_MAX: usize = 32;
pub const HOOK_LINE_MAX_CHARS: usize = 180;
pub const HOOK_PATH_FIELD_MAX: usize = 4096;
pub const HOOK_SCRIPT_MAX_BYTES: usize = 8192;
pub const HOOK_SETTINGS_MAX_BYTES: usize = 8192;
pub const HOOK_SCRIPT_MARKER: &str = "# supertree session hook v1";
pub const OPENCODE_PLUGIN_MARKER: &str =
    "// Managed by supertree (`supertree hooks uninstall --target opencode` removes it).";
pub const OPENCODE_PLUGIN_MAX_BYTES: usize = 8192;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookClone {
    pub name: String,
    pub branch: String,
    pub mounted: bool,
    pub path: String,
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

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> String {
    assert!(max_bytes > 0);
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let keep = max_bytes.saturating_sub(1);
    let mut end = keep;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = text[..end].to_string();
    out.push('~');
    assert!(out.len() <= max_bytes);
    out
}

fn line(text: String) -> String {
    truncate_chars(&text, HOOK_LINE_MAX_CHARS)
}

pub fn render_context(
    repo_name: &str,
    generation: u32,
    current: &str,
    clones: &[HookClone],
) -> String {
    assert!(!repo_name.is_empty());
    assert!(generation >= 1);
    assert!(!current.is_empty());
    let mut lines = vec![
        line(format!(
            "supertree: repo `{repo_name}`, golden generation {generation}"
        )),
        line(format!("current checkout: {current}")),
        line(
            "rules: use `supertree new` for isolated worktrees, never `git worktree remove`, remove with `supertree rm`, and use `supertree checkpoint` and `supertree rewind` for risky work."
                .to_string(),
        ),
        line(format!("clones: {}", clones.len())),
    ];
    let mut used = lines.iter().map(|line| line.len() + 1).sum::<usize>();
    let mut shown = 0usize;
    for clone in clones.iter().take(HOOK_CONTEXT_CLONES_MAX) {
        let state = if clone.mounted { "mounted" } else { "detached" };
        let candidate = line(format!(
            "- {} [branch {}] {state}: {}",
            clone.name, clone.branch, clone.path
        ));
        let more_after = clones.len().saturating_sub(shown + 1);
        let reserve = if more_after > 0 {
            line(format!("- ... {more_after} more clone(s) omitted")).len() + 1
        } else {
            0
        };
        if used
            .saturating_add(candidate.len() + 1)
            .saturating_add(reserve)
            > HOOK_CONTEXT_MAX_BYTES
        {
            break;
        }
        used += candidate.len() + 1;
        lines.push(candidate);
        shown += 1;
    }
    if shown < clones.len() {
        lines.push(line(format!(
            "- ... {} more clone(s) omitted",
            clones.len() - shown
        )));
    }
    let joined = lines.join("\n");
    truncate_utf8_bytes(&joined, HOOK_CONTEXT_MAX_BYTES)
}

fn sh_quote(value: &str) -> String {
    assert!(!value.is_empty());
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    assert!(out.starts_with('\''));
    out
}

pub fn render_claude_hook_script(binary: &Path) -> Res<String> {
    assert!(binary.is_absolute());
    let raw = binary
        .to_str()
        .ok_or_else(|| "supertree executable path is not valid UTF-8".to_string())?;
    validate_line(raw, "supertree executable path")?;
    if raw.len() > HOOK_PATH_FIELD_MAX {
        return fail(format!(
            "supertree executable path is too long: at most {HOOK_PATH_FIELD_MAX} bytes"
        ));
    }
    let quoted = sh_quote(raw);
    let script = format!("#!/bin/sh\n{HOOK_SCRIPT_MARKER}\nexec {quoted} hook context\n");
    if script.len() > HOOK_SCRIPT_MAX_BYTES {
        return fail(format!("hook script exceeds {HOOK_SCRIPT_MAX_BYTES} bytes"));
    }
    assert!(script.starts_with("#!/bin/sh\n"));
    assert!(script.ends_with(" hook context\n"));
    Ok(script)
}

fn json_escape(value: &str) -> String {
    assert!(!value.is_empty());
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch.is_control() => out.push_str(&format!("\\u{:04x}", u32::from(ch))),
            other => out.push(other),
        }
    }
    out
}

pub fn render_claude_settings(script_path: &Path) -> Res<String> {
    assert!(script_path.is_absolute());
    let raw = script_path
        .to_str()
        .ok_or_else(|| "hook script path is not valid UTF-8".to_string())?;
    validate_line(raw, "hook script path")?;
    if raw.len() > HOOK_PATH_FIELD_MAX {
        return fail(format!(
            "hook script path is too long: at most {HOOK_PATH_FIELD_MAX} bytes"
        ));
    }
    let escaped = json_escape(raw);
    let settings = format!(
        "{{\n  \"hooks\": {{\n    \"SessionStart\": [\n      {{\n        \"matcher\": \"startup|resume|clear|compact|fork\",\n        \"hooks\": [\n          {{\n            \"type\": \"command\",\n            \"command\": \"/bin/sh\",\n            \"args\": [\n              \"{escaped}\"\n            ]\n          }}\n        ]\n      }}\n    ]\n  }}\n}}\n"
    );
    if settings.len() > HOOK_SETTINGS_MAX_BYTES {
        return fail(format!(
            "hook settings exceed {HOOK_SETTINGS_MAX_BYTES} bytes"
        ));
    }
    assert!(settings.contains("\"SessionStart\""));
    assert!(settings.ends_with("}\n"));
    Ok(settings)
}

pub fn render_opencode_plugin(binary: &Path) -> Res<String> {
    assert!(binary.is_absolute());
    let raw = binary
        .to_str()
        .ok_or_else(|| "supertree executable path is not valid UTF-8".to_string())?;
    validate_line(raw, "supertree executable path")?;
    if raw.len() > HOOK_PATH_FIELD_MAX {
        return fail(format!(
            "supertree executable path is too long: at most {HOOK_PATH_FIELD_MAX} bytes"
        ));
    }
    let escaped = json_escape(raw);
    let plugin = format!(
        "{OPENCODE_PLUGIN_MARKER}\nimport {{ Plugin }} from \"@opencode/plugin\";\nimport {{ execFile }} from \"node:child_process\";\n\nconst BINARY = \"{escaped}\";\nconst TIMEOUT_MS = 2000;\nconst MAX_BUFFER = 8192;\n\nfunction readContext(cwd) {{\n  return new Promise((resolve) => {{\n    execFile(BINARY, [\"hook\", \"context\"], {{ cwd, timeout: TIMEOUT_MS, maxBuffer: MAX_BUFFER, encoding: \"utf8\" }}, (error, stdout) => {{\n      resolve(error ? \"\" : String(stdout || \"\").trim());\n    }});\n  }});\n}}\n\nexport default Plugin.define({{\n  id: \"supertree\",\n  async setup(ctx) {{\n    const directory = ctx.location?.project?.canonical ?? ctx.location?.directory ?? process.cwd();\n    await ctx.session.hook(\"context\", async (event) => {{\n      const text = await readContext(directory);\n      if (text) event.system.push({{ type: \"text\", text: text.slice(0, MAX_BUFFER) }});\n    }});\n  }},\n}});\n"
    );
    if plugin.len() > OPENCODE_PLUGIN_MAX_BYTES {
        return fail(format!(
            "OpenCode plugin exceeds {OPENCODE_PLUGIN_MAX_BYTES} bytes"
        ));
    }
    assert!(plugin.contains("Plugin.define"));
    assert!(plugin.contains("session.hook(\"context\""));
    Ok(plugin)
}
