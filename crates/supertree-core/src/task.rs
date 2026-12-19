#![cfg_attr(rustfmt, rustfmt::skip)]
use std::path::Path; use crate::repo::Repo;

pub trait Tasks { fn refill(&self, repo: &Repo);
    fn reap(&self, repo: &Repo, trash_entry: &Path); }
