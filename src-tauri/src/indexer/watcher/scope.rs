//! What belongs in the index.

use std::path::Path;
use std::sync::Arc;

use crate::db::roots::{self, Root};
use crate::indexer::filters::{Exclusions, Formats};

/// The enabled roots plus the exclusion rules: decides whether a path belongs in the index.
pub struct Scope {
    roots: Vec<Root>,
    pub ex: Arc<Exclusions>,
    pub formats: Formats,
}

impl Scope {
    pub fn new(roots: Vec<Root>, ex: Exclusions, formats: Formats) -> Self {
        Self {
            roots: roots.into_iter().filter(|r| r.enabled).collect(),
            ex: Arc::new(ex),
            formats,
        }
    }

    /// The roots that can be read right now (an unplugged drive can't).
    pub fn online_roots(&self) -> impl Iterator<Item = &Root> {
        self.roots.iter().filter(|r| Path::new(&r.path).is_dir())
    }

    /// The deepest enabled root containing `path`.
    pub fn root_of(&self, path: &str) -> Option<&Root> {
        self.roots
            .iter()
            .filter(|r| roots::is_within(path, &r.path))
            .max_by_key(|r| r.path.len())
    }

    pub fn root_id(&self, path: &str) -> Option<i64> {
        self.root_of(path).map(|r| r.id)
    }

    /// Outside every root, or inside an excluded folder below its root.
    pub fn excluded(&self, path: &Path) -> bool {
        match self.root_of(&path.to_string_lossy()) {
            Some(root) => self.ex.is_excluded_below(&root.path, path),
            None => true,
        }
    }

    pub fn is_excluded_dir(&self, path: &Path) -> bool {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default();
        let path = path.to_string_lossy();
        // Outside every location nothing is indexed anyway; "" then matches no path rule.
        let location = self.root_of(&path).map_or("", |r| r.path.as_str());
        self.ex.is_excluded_dir_in(location, &path, &name)
    }
}
