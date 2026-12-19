use std::path::Path;

use crate::{
    git,
    util::{
        Res, fail, fingerprint_step, kv_one, kv_optional_u32, kv_read, kv_u32, kv_u64, kv_write,
        validate_line,
    },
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
        Self { command: command.into(), watch: Vec::new() }
    }

    pub fn with_watch(command: impl Into<String>, watch: &[&str]) -> Self {
        Self {
            command: command.into(),
            watch: watch.iter().map(|path| (*path).to_string()).collect(),
        }
    }

    pub fn fingerprint(&self) -> String { fingerprint_step(&self.command, &self.watch) }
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
        let copy_paths: Vec<String> =
            pairs.iter().filter(|(key, _)| key == "copy").map(|(_, value)| value.clone()).collect();
        let pool_depth = kv_u32(&pairs, "pool")?;
        let trash_keep_days = kv_optional_u32(&pairs, "trash_keep_days", TRASH_KEEP_DAYS_DEFAULT)?;
        validate_pool_depth(pool_depth)?;
        validate_warm_steps(&warm_steps)?;
        validate_copy_paths(&copy_paths)?;
        validate_trash_keep_days(trash_keep_days)?;
        Ok(Self {
            base: kv_one(&pairs, "base")?,
            image_size: kv_one(&pairs, "image_size")?,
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
        let mut pairs = vec![
            ("base", self.base.clone()),
            ("image_size", self.image_size.clone()),
            ("pool", self.pool_depth.to_string()),
            ("trash_keep_days", self.trash_keep_days.to_string()),
        ];
        for step in &self.warm_steps {
            pairs.push(("warm", step.command.clone()));
            pairs.extend(step.watch.iter().map(|watch| ("watch", watch.clone())));
        }
        pairs.extend(self.copy_paths.iter().map(|path| ("copy", path.clone())));
        kv_write(path, &pairs)
    }
}

pub fn validate_pool_depth(depth: u32) -> Res<()> {
    crate::ensure!(
        (1..=POOL_DEPTH_MAX).contains(&depth),
        "pool depth must be between 1 and {POOL_DEPTH_MAX}"
    );
    Ok(())
}

pub fn validate_warm_steps(steps: &[WarmStep]) -> Res<()> {
    crate::ensure!(
        steps.len() <= WARM_STEPS_MAX,
        "at most {WARM_STEPS_MAX} warm steps are allowed"
    );
    for step in steps {
        validate_line(&step.command, "warm step")?;
        crate::ensure!(
            step.watch.len() <= WATCH_PATHS_MAX,
            "at most {WATCH_PATHS_MAX} watch paths are allowed per warm step"
        );
        for path in &step.watch {
            validate_line(path, "watch path")?;
        }
    }
    Ok(())
}

pub fn validate_trash_keep_days(days: u32) -> Res<()> {
    crate::ensure!(
        days <= TRASH_KEEP_DAYS_MAX,
        "trash keep days must be between 0 and {TRASH_KEEP_DAYS_MAX}"
    );
    Ok(())
}

pub fn validate_copy_paths(paths: &[String]) -> Res<()> {
    crate::ensure!(
        paths.len() <= COPY_PATHS_MAX,
        "at most {COPY_PATHS_MAX} copy paths are allowed"
    );
    for value in paths {
        validate_line(value, "copy path")?;
        crate::ensure!(!Path::new(value).is_absolute(), "copy path must be relative: {value}");
        for (index, segment) in value.split('/').enumerate() {
            crate::ensure!(
                !segment.is_empty() && segment != "." && segment != "..",
                "copy path must contain only normal components: {value}"
            );
            crate::ensure!(segment != ".git", "copy path must not reference .git: {value}");
            crate::ensure!(
                index < COPY_PATH_DEPTH_MAX as usize,
                "copy path must be at most {COPY_PATH_DEPTH_MAX} components: {value}"
            );
        }
    }
    Ok(())
}

fn generation_field(pairs: &[(String, String)], key: &str, label: &str) -> Res<u32> {
    let generation = kv_u32(pairs, key)?;
    crate::ensure!(generation >= 1, "{label} generation must be >= 1");
    Ok(generation)
}

fn golden_generation(pairs: &[(String, String)], key: &str) -> Res<u32> {
    generation_field(pairs, key, "golden")
}

fn pool_generation(pairs: &[(String, String)], key: &str) -> Res<u32> {
    generation_field(pairs, key, "pool")
}

fn clone_generation(pairs: &[(String, String)], key: &str) -> Res<u32> {
    generation_field(pairs, key, "clone")
}

fn creating_branch(pairs: &[(String, String)], key: &str) -> Res<String> {
    let branch = kv_one(pairs, key)?;
    validate_line(&branch, "branch")?;
    crate::ensure!(!branch.starts_with('-'), "invalid branch name `{branch}`");
    Ok(branch)
}

fn creating_head(pairs: &[(String, String)], key: &str) -> Res<String> {
    let head = kv_one(pairs, key)?;
    git::validate_commit(&head)?;
    Ok(head)
}

fn force_field(pairs: &[(String, String)], key: &str) -> Res<bool> {
    Ok(kv_one(pairs, key)? == "1")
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
        let generation = golden_generation(&pairs, "generation")?;
        let meta = Self {
            generation,
            commit: kv_one(&pairs, "commit")?,
            base: kv_one(&pairs, "base")?,
            created_at: kv_u64(&pairs, "created_at")?,
            step_hashes: pairs
                .iter()
                .filter(|(key, _)| key == "step_hash")
                .map(|(_, value)| value.clone())
                .collect(),
        };
        Ok(meta)
    }

    pub fn save(&self, path: &Path) -> Res<()> {
        assert!(self.generation >= 1);
        let mut pairs = vec![
            ("generation", self.generation.to_string()),
            ("commit", self.commit.clone()),
            ("base", self.base.clone()),
            ("created_at", self.created_at.to_string()),
        ];
        pairs.extend(self.step_hashes.iter().map(|hash| ("step_hash", hash.clone())));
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
        kv_load_self!(path; generation: pool_generation, commit: kv_one)
    }

    pub fn save(&self, path: &Path) -> Res<()> {
        assert!(self.generation >= 1);
        kv_save!(path; "generation" => self.generation, "commit" => self.commit)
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
        kv_load_self!(
            path;
            name: kv_one,
            branch: kv_one,
            mount: kv_one,
            path: kv_one,
            commit: kv_one,
            generation: clone_generation,
            created_at: kv_u64
        )
    }

    pub fn save(&self, path: &Path) -> Res<()> {
        assert!(self.generation >= 1);
        kv_save!(
            path;
            "name" => self.name,
            "branch" => self.branch,
            "mount" => self.mount,
            "path" => self.path,
            "commit" => self.commit,
            "generation" => self.generation,
            "created_at" => self.created_at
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
        kv_load_self!(path; branch: creating_branch, head: creating_head)
    }

    pub fn save(&self, path: &Path) -> Res<()> {
        validate_line(&self.branch, "branch")?;
        crate::ensure!(!self.branch.starts_with('-'), "invalid branch name `{}`", self.branch);
        git::validate_commit(&self.head)?;
        kv_save!(path; "branch" => self.branch, "head" => self.head)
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
        kv_load_self!(
            path;
            mount: kv_one,
            hidden: kv_one,
            name: kv_one,
            branch: kv_one,
            head: kv_one,
            admin: kv_one,
            force: force_field,
            created_at: kv_u64
        )
    }

    pub fn save(&self, path: &Path) -> Res<()> {
        kv_save!(
            path;
            "mount" => self.mount,
            "hidden" => self.hidden,
            "name" => self.name,
            "branch" => self.branch,
            "head" => self.head,
            "admin" => self.admin,
            "force" => if self.force { "1" } else { "0" },
            "created_at" => self.created_at
        )
    }
}
