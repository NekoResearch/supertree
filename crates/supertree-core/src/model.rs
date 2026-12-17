use std::path::Path;

use crate::util::{Res, fail, kv_one, kv_read, kv_u32, kv_u64, kv_write, validate_line};

pub const POOL_DEPTH_MAX: u32 = 16;
pub const WARM_STEPS_MAX: usize = 64;

#[derive(Clone, Debug)]
pub struct Config {
    pub base: String,
    pub image_size: String,
    pub pool_depth: u32,
    pub warm_steps: Vec<String>,
}

impl Config {
    pub fn load(path: &Path) -> Res<Self> {
        assert!(path.is_absolute());
        let pairs = kv_read(path)?;
        let base = kv_one(&pairs, "base")?;
        let image_size = kv_one(&pairs, "image_size")?;
        let pool_depth = kv_u32(&pairs, "pool")?;
        validate_pool_depth(pool_depth)?;
        let warm_steps: Vec<String> = pairs
            .iter()
            .filter(|(key, _)| key == "warm")
            .map(|(_, value)| value.clone())
            .collect();
        validate_warm_steps(&warm_steps)?;
        Ok(Self {
            base,
            image_size,
            pool_depth,
            warm_steps,
        })
    }

    pub fn save(&self, path: &Path) -> Res<()> {
        assert!(path.is_absolute());
        validate_pool_depth(self.pool_depth)?;
        validate_warm_steps(&self.warm_steps)?;
        let mut pairs: Vec<(&str, String)> = vec![
            ("base", self.base.clone()),
            ("image_size", self.image_size.clone()),
            ("pool", self.pool_depth.to_string()),
        ];
        for step in &self.warm_steps {
            pairs.push(("warm", step.clone()));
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

pub fn validate_warm_steps(steps: &[String]) -> Res<()> {
    if steps.len() > WARM_STEPS_MAX {
        return fail(format!("at most {WARM_STEPS_MAX} warm steps are allowed"));
    }
    for step in steps {
        validate_line(step, "warm step")?;
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct GoldenMeta {
    pub generation: u32,
    pub commit: String,
    pub base: String,
    pub created_at: u64,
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
                ("base", self.base.clone()),
                ("created_at", self.created_at.to_string()),
            ],
        )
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
pub struct TrashEntry {
    pub mount: String,
    pub name: String,
    pub force: bool,
}

impl TrashEntry {
    pub fn load(path: &Path) -> Res<Self> {
        assert!(path.is_absolute());
        let pairs = kv_read(path)?;
        let force = kv_one(&pairs, "force")? == "1";
        Ok(Self {
            mount: kv_one(&pairs, "mount")?,
            name: kv_one(&pairs, "name")?,
            force,
        })
    }

    pub fn save(&self, path: &Path) -> Res<()> {
        assert!(path.is_absolute());
        kv_write(
            path,
            &[
                ("mount", self.mount.clone()),
                ("name", self.name.clone()),
                ("force", if self.force { "1".into() } else { "0".into() }),
            ],
        )
    }
}
