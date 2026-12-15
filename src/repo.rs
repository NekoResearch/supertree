use std::fs;
use std::path::{Path, PathBuf};

use crate::git;
use crate::lock::FileLock;
use crate::util::{Res, fail, write_atomic};

pub const NAME_MAX: usize = 64;

pub struct Repo {
    pub main_root: PathBuf,
    pub common_dir: PathBuf,
    pub state_dir: PathBuf,
    pub repo_name: String,
    pub clone_root: PathBuf,
}

impl Repo {
    pub fn discover() -> Res<Self> {
        let cwd = std::env::current_dir().map_err(|e| format!("current dir: {e}"))?;
        Self::discover_in(&cwd)
    }

    pub fn discover_in(cwd: &Path) -> Res<Self> {
        assert!(cwd.is_absolute());
        let output = git::run(
            cwd,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        let common_dir = PathBuf::from(output.trim());
        if !common_dir.is_absolute() {
            return fail(format!(
                "git returned a relative common dir: {}",
                common_dir.display()
            ));
        }
        let main_root = if common_dir.file_name().is_some_and(|name| name == ".git") {
            common_dir
                .parent()
                .ok_or_else(|| "git common dir has no parent".to_string())?
                .to_path_buf()
        } else {
            let top = git::run(
                cwd,
                &["rev-parse", "--path-format=absolute", "--show-toplevel"],
            )?;
            PathBuf::from(top.trim())
        };
        let repo_name = main_root
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| format!("cannot derive repo name from {}", main_root.display()))?
            .to_string();
        let parent = main_root
            .parent()
            .ok_or_else(|| format!("repo has no parent: {}", main_root.display()))?;
        let clone_root = parent.join(format!("{repo_name}.supertree"));
        let state_dir = common_dir.join("supertree");
        assert!(state_dir.starts_with(&common_dir));
        Ok(Self {
            main_root,
            common_dir,
            state_dir,
            repo_name,
            clone_root,
        })
    }

    pub fn ensure_state(&self) -> Res<()> {
        assert!(self.state_dir.is_absolute());
        fs::create_dir_all(&self.state_dir)
            .map_err(|e| format!("create state dir {}: {e}", self.state_dir.display()))
    }

    pub fn lock(&self) -> Res<FileLock> {
        self.ensure_state()?;
        FileLock::acquire(&self.state_dir.join("lock"))
    }

    pub fn refresh_lock(&self) -> Res<FileLock> {
        self.ensure_state()?;
        FileLock::acquire(&self.state_dir.join("refresh.lock"))
    }

    pub fn config_path(&self) -> PathBuf {
        self.state_dir.join("config")
    }

    pub fn golden_gen_dir(&self, generation: u32) -> PathBuf {
        assert!(generation >= 1);
        self.state_dir
            .join("golden")
            .join(format!("gen-{generation}"))
    }

    pub fn golden_image(&self, generation: u32) -> PathBuf {
        self.golden_gen_dir(generation).join("image.sparseimage")
    }

    pub fn golden_mount(&self) -> PathBuf {
        self.state_dir.join("golden").join("mnt")
    }

    pub fn current_path(&self) -> PathBuf {
        self.state_dir.join("current")
    }

    pub fn clones_dir(&self) -> PathBuf {
        self.state_dir.join("clones")
    }

    pub fn clone_dir(&self, name: &str) -> PathBuf {
        self.clones_dir().join(name)
    }

    pub fn clone_mount(&self, name: &str) -> PathBuf {
        self.clone_root.join(name)
    }

    pub fn clone_worktree(&self, name: &str) -> PathBuf {
        self.clone_mount(name).join(&self.repo_name)
    }

    pub fn pool_dir(&self) -> PathBuf {
        self.state_dir.join("pool")
    }

    pub fn pool_lock_path(&self) -> PathBuf {
        self.pool_dir().join("lock")
    }

    pub fn trash_dir(&self) -> PathBuf {
        self.state_dir.join("trash")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.state_dir.join("logs")
    }

    pub fn admin_name(&self, name: &str) -> String {
        assert!(!name.is_empty());
        format!("supertree-{name}")
    }

    pub fn admin_dir(&self, admin: &str) -> PathBuf {
        self.common_dir.join("worktrees").join(admin)
    }

    pub fn current_generation(&self) -> Res<u32> {
        let path = self.current_path();
        let text = fs::read_to_string(&path)
            .map_err(|e| format!("read {}: {e}; run `supertree init`", path.display()))?;
        let generation: u32 = text
            .trim()
            .parse()
            .map_err(|_| format!("bad generation in {}: {text:?}", path.display()))?;
        if generation == 0 {
            return fail("golden generation 0 is invalid");
        }
        assert!(generation >= 1);
        Ok(generation)
    }

    pub fn write_generation(&self, generation: u32) -> Res<()> {
        assert!(generation >= 1);
        write_atomic(&self.current_path(), format!("{generation}\n").as_bytes())
    }
}

pub fn sanitize_name(input: &str) -> String {
    assert!(!input.is_empty());
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    out
}

pub fn validate_name(name: &str) -> Res<()> {
    if name.is_empty() || name.len() > NAME_MAX {
        return fail(format!("clone name must be 1 to {NAME_MAX} characters"));
    }
    if name.starts_with('.') {
        return fail("clone name must not start with '.'");
    }
    if !name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-')
    {
        return fail("clone name may only contain letters, digits, '.', '_' and '-'");
    }
    assert!(!name.is_empty());
    Ok(())
}
