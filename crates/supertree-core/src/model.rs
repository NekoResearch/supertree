use std::path::Path;

use crate::git;
use crate::util::{
    Res, fail, fingerprint_step, kv_one, kv_optional_u32, kv_read, kv_u32, kv_u64, kv_write,
    validate_line,
};

pub const POOL_DEPTH_MAX: u32 = 16;
pub const WARM_STEPS_MAX: usize = 64;
pub const WATCH_PATHS_MAX: usize = 64;
pub const COPY_PATHS_MAX: usize = 64;
pub const COPY_PATH_DEPTH_MAX: u32 = 64;
pub const TRASH_KEEP_DAYS_DEFAULT: u32 = 7;
pub const TRASH_KEEP_DAYS_MAX: u32 = 3650;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WarmStep {
    pub command: String,
    pub watch: Vec<String>,
}

impl WarmStep {
    pub fn command(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            watch: Vec::new(),
        }
    }

    pub fn with_watch(command: impl Into<String>, watch: &[&str]) -> Self {
        Self {
            command: command.into(),
            watch: watch.iter().map(|path| (*path).to_string()).collect(),
        }
    }

    pub fn fingerprint(&self) -> String {
        fingerprint_step(&self.command, &self.watch)
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub base: String,
    pub image_size: String,
    pub pool_depth: u32,
    pub warm_steps: Vec<WarmStep>,
    pub copy_paths: Vec<String>,
    pub trash_keep_days: u32,
}

impl Config {
    pub fn load(path: &Path) -> Res<Self> {
        assert!(path.is_absolute());
        let pairs = kv_read(path)?;
        let base = kv_one(&pairs, "base")?;
        let image_size = kv_one(&pairs, "image_size")?;
        let pool_depth = kv_u32(&pairs, "pool")?;
        validate_pool_depth(pool_depth)?;
        let mut warm_steps: Vec<WarmStep> = Vec::new();
        for (key, value) in &pairs {
            if key == "warm" {
                warm_steps.push(WarmStep::command(value.clone()));
            } else if key == "watch" {
                let Some(step) = warm_steps.last_mut() else {
                    return fail("watch entry appears before its warm step");
                };
                step.watch.push(value.clone());
            }
        }
        validate_warm_steps(&warm_steps)?;
        let copy_paths: Vec<String> = pairs
            .iter()
            .filter(|(key, _)| key == "copy")
            .map(|(_, value)| value.clone())
            .collect();
        validate_copy_paths(&copy_paths)?;
        let trash_keep_days = kv_optional_u32(&pairs, "trash_keep_days", TRASH_KEEP_DAYS_DEFAULT)?;
        validate_trash_keep_days(trash_keep_days)?;
        Ok(Self {
            base,
            image_size,
            pool_depth,
            warm_steps,
            copy_paths,
            trash_keep_days,
        })
    }

    pub fn save(&self, path: &Path) -> Res<()> {
        assert!(path.is_absolute());
        validate_pool_depth(self.pool_depth)?;
        validate_warm_steps(&self.warm_steps)?;
        validate_copy_paths(&self.copy_paths)?;
        validate_trash_keep_days(self.trash_keep_days)?;
        let mut pairs: Vec<(&str, String)> = vec![
            ("base", self.base.clone()),
            ("image_size", self.image_size.clone()),
            ("pool", self.pool_depth.to_string()),
            ("trash_keep_days", self.trash_keep_days.to_string()),
        ];
        for step in &self.warm_steps {
            pairs.push(("warm", step.command.clone()));
            for watch in &step.watch {
                pairs.push(("watch", watch.clone()));
            }
        }
        for path_value in &self.copy_paths {
            pairs.push(("copy", path_value.clone()));
        }
        kv_write(path, &pairs)
    }
}

pub fn validate_pool_depth(depth: u32) -> Res<()> {
    if depth == 0 || depth > POOL_DEPTH_MAX {
        return fail(format!("pool depth must be between 1 and {POOL_DEPTH_MAX}"));
    }
    Ok(())
}

pub fn validate_warm_steps(steps: &[WarmStep]) -> Res<()> {
    if steps.len() > WARM_STEPS_MAX {
        return fail(format!("at most {WARM_STEPS_MAX} warm steps are allowed"));
    }
    for step in steps {
        validate_line(&step.command, "warm step")?;
        if step.watch.len() > WATCH_PATHS_MAX {
            return fail(format!(
                "at most {WATCH_PATHS_MAX} watch paths are allowed per warm step"
            ));
        }
        for path in &step.watch {
            validate_line(path, "watch path")?;
        }
    }
    Ok(())
}

pub fn validate_trash_keep_days(days: u32) -> Res<()> {
    if days > TRASH_KEEP_DAYS_MAX {
        return fail(format!(
            "trash keep days must be between 0 and {TRASH_KEEP_DAYS_MAX}"
        ));
    }
    Ok(())
}

pub fn validate_copy_paths(paths: &[String]) -> Res<()> {
    if paths.len() > COPY_PATHS_MAX {
        return fail(format!("at most {COPY_PATHS_MAX} copy paths are allowed"));
    }
    for value in paths {
        validate_line(value, "copy path")?;
        let path = Path::new(value);
        if path.is_absolute() {
            return fail(format!("copy path must be relative: {value}"));
        }
        let mut count = 0u32;
        for segment in value.split('/') {
            count += 1;
            if segment.is_empty() || segment == "." || segment == ".." {
                return fail(format!(
                    "copy path must contain only normal components: {value}"
                ));
            }
            if segment == ".git" {
                return fail(format!("copy path must not reference .git: {value}"));
            }
            if count > COPY_PATH_DEPTH_MAX {
                return fail(format!(
                    "copy path must be at most {COPY_PATH_DEPTH_MAX} components: {value}"
                ));
            }
        }
        if count == 0 {
            return fail(format!("copy path must not be empty: {value}"));
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct GoldenMeta {
    pub generation: u32,
    pub commit: String,
    pub base: String,
    pub created_at: u64,
    pub step_hashes: Vec<String>,
}

impl GoldenMeta {
    pub fn load(path: &Path) -> Res<Self> {
        assert!(path.is_absolute());
        let pairs = kv_read(path)?;
        let generation = kv_u32(&pairs, "generation")?;
        if generation == 0 {
            return fail("golden generation must be >= 1");
        }
        Ok(Self {
            generation,
            commit: kv_one(&pairs, "commit")?,
            base: kv_one(&pairs, "base")?,
            created_at: kv_u64(&pairs, "created_at")?,
            step_hashes: pairs
                .iter()
                .filter(|(key, _)| key == "step_hash")
                .map(|(_, value)| value.clone())
                .collect(),
        })
    }

    pub fn save(&self, path: &Path) -> Res<()> {
        assert!(path.is_absolute());
        assert!(self.generation >= 1);
        let mut pairs: Vec<(&str, String)> = vec![
            ("generation", self.generation.to_string()),
            ("commit", self.commit.clone()),
            ("base", self.base.clone()),
            ("created_at", self.created_at.to_string()),
        ];
        for hash in &self.step_hashes {
            pairs.push(("step_hash", hash.clone()));
        }
        kv_write(path, &pairs)
    }
}

#[derive(Clone, Debug)]
pub struct PoolMeta {
    pub generation: u32,
    pub commit: String,
}

impl PoolMeta {
    pub fn load(path: &Path) -> Res<Self> {
        assert!(path.is_absolute());
        let pairs = kv_read(path)?;
        let generation = kv_u32(&pairs, "generation")?;
        if generation == 0 {
            return fail("pool generation must be >= 1");
        }
        Ok(Self {
            generation,
            commit: kv_one(&pairs, "commit")?,
        })
    }

    pub fn save(&self, path: &Path) -> Res<()> {
        assert!(path.is_absolute());
        assert!(self.generation >= 1);
        kv_write(
            path,
            &[
                ("generation", self.generation.to_string()),
                ("commit", self.commit.clone()),
            ],
        )
    }
}

#[derive(Clone, Debug)]
pub struct CloneMeta {
    pub name: String,
    pub branch: String,
    pub mount: String,
    pub path: String,
    pub commit: String,
    pub generation: u32,
    pub created_at: u64,
}

impl CloneMeta {
    pub fn load(path: &Path) -> Res<Self> {
        assert!(path.is_absolute());
        let pairs = kv_read(path)?;
        let generation = kv_u32(&pairs, "generation")?;
        if generation == 0 {
            return fail("clone generation must be >= 1");
        }
        Ok(Self {
            name: kv_one(&pairs, "name")?,
            branch: kv_one(&pairs, "branch")?,
            mount: kv_one(&pairs, "mount")?,
            path: kv_one(&pairs, "path")?,
            commit: kv_one(&pairs, "commit")?,
            generation,
            created_at: kv_u64(&pairs, "created_at")?,
        })
    }

    pub fn save(&self, path: &Path) -> Res<()> {
        assert!(path.is_absolute());
        assert!(self.generation >= 1);
        kv_write(
            path,
            &[
                ("name", self.name.clone()),
                ("branch", self.branch.clone()),
                ("mount", self.mount.clone()),
                ("path", self.path.clone()),
                ("commit", self.commit.clone()),
                ("generation", self.generation.to_string()),
                ("created_at", self.created_at.to_string()),
            ],
        )
    }
}

#[derive(Clone, Debug)]
pub struct CreatingMeta {
    pub branch: String,
    pub head: String,
}

impl CreatingMeta {
    pub fn load(path: &Path) -> Res<Self> {
        assert!(path.is_absolute());
        let pairs = kv_read(path)?;
        let branch = kv_one(&pairs, "branch")?;
        let head = kv_one(&pairs, "head")?;
        validate_line(&branch, "branch")?;
        if branch.starts_with('-') {
            return fail(format!("invalid branch name `{branch}`"));
        }
        git::validate_commit(&head)?;
        Ok(Self { branch, head })
    }

    pub fn save(&self, path: &Path) -> Res<()> {
        assert!(path.is_absolute());
        validate_line(&self.branch, "branch")?;
        if self.branch.starts_with('-') {
            return fail(format!("invalid branch name `{}`", self.branch));
        }
        git::validate_commit(&self.head)?;
        kv_write(
            path,
            &[("branch", self.branch.clone()), ("head", self.head.clone())],
        )
    }
}

#[derive(Clone, Debug)]
pub struct TrashEntry {
    pub mount: String,
    pub hidden: String,
    pub name: String,
    pub branch: String,
    pub head: String,
    pub admin: String,
    pub force: bool,
    pub created_at: u64,
}

impl TrashEntry {
    pub fn load(path: &Path) -> Res<Self> {
        assert!(path.is_absolute());
        let pairs = kv_read(path)?;
        let force = kv_one(&pairs, "force")? == "1";
        Ok(Self {
            mount: kv_one(&pairs, "mount")?,
            hidden: kv_one(&pairs, "hidden")?,
            name: kv_one(&pairs, "name")?,
            branch: kv_one(&pairs, "branch")?,
            head: kv_one(&pairs, "head")?,
            admin: kv_one(&pairs, "admin")?,
            force,
            created_at: kv_u64(&pairs, "created_at")?,
        })
    }

    pub fn save(&self, path: &Path) -> Res<()> {
        assert!(path.is_absolute());
        kv_write(
            path,
            &[
                ("mount", self.mount.clone()),
                ("hidden", self.hidden.clone()),
                ("name", self.name.clone()),
                ("branch", self.branch.clone()),
                ("head", self.head.clone()),
                ("admin", self.admin.clone()),
                ("force", if self.force { "1".into() } else { "0".into() }),
                ("created_at", self.created_at.to_string()),
            ],
        )
    }
}
