//! Ignore-rule chains with an identity, so verdicts can outlive the walk that computed them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use super::GitignoreRule;

/// Every rule in force at one directory, outermost first. Two chains share an id only when they
/// hold equal rules at equal places, so a verdict reached under an id stays correct under it.
#[derive(Debug, Clone)]
pub(crate) struct RuleChain {
    id: u64,
    rules: Arc<[GitignoreRule]>,
}

struct Registered {
    local: Vec<GitignoreRule>,
    chain: RuleChain,
}

#[derive(Default)]
struct Registry {
    by_place: HashMap<(u64, PathBuf), Vec<Registered>>,
    len: usize,
    last_id: u64,
}

/// Each edit of an ignore file registers a new chain. Dropping them all only costs recomputation.
const MAX_CHAINS: usize = 8_192;

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Mutex::default);

impl RuleChain {
    /// Starts a chain from the rules above a walk root. `base` is the directory that their
    /// patterns are relative to.
    pub(crate) fn root(base: &Path, rules: Vec<GitignoreRule>) -> Self {
        Self::register(0, &[], base, rules)
    }

    /// Adds the rules that `dir` itself declares.
    pub(crate) fn child(&self, dir: &Path, local: Vec<GitignoreRule>) -> Self {
        if local.is_empty() {
            return self.clone();
        }
        Self::register(self.id, &self.rules, dir, local)
    }

    pub(crate) const fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn rules(&self) -> &[GitignoreRule] {
        &self.rules
    }

    fn register(
        parent: u64,
        inherited: &[GitignoreRule],
        place: &Path,
        local: Vec<GitignoreRule>,
    ) -> Self {
        let mut registry = REGISTRY.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (parent, place.to_path_buf());
        if let Some(hit) = registry
            .by_place
            .get(&key)
            .and_then(|known| known.iter().find(|r| r.local == local))
        {
            return hit.chain.clone();
        }
        if registry.len >= MAX_CHAINS {
            registry.by_place.clear();
            registry.len = 0;
        }
        // Ids are never reused, so a verdict stored under a dropped chain can only go unused.
        registry.last_id += 1;
        registry.len += 1;
        let chain = Self {
            id: registry.last_id,
            rules: inherited.iter().chain(&local).cloned().collect(),
        };
        registry.by_place.entry(key).or_default().push(Registered {
            local,
            chain: chain.clone(),
        });
        chain
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::gitignore::parse_gitignore_rules;

    #[test]
    fn equal_ids_mean_equal_rules_at_equal_places() {
        let rules = |text: &str| parse_gitignore_rules(text, "", 0);
        let base = Path::new("/w");
        let root = RuleChain::root(base, rules("*.log\n"));
        assert_eq!(root.id(), RuleChain::root(base, rules("*.log\n")).id());
        assert_ne!(root.id(), RuleChain::root(base, rules("*.tmp\n")).id());
        assert_ne!(
            root.id(),
            RuleChain::root(Path::new("/x"), rules("*.log\n")).id()
        );

        let child = root.child(Path::new("/w/a"), rules("b\n"));
        assert_eq!(child.rules().len(), 2);
        assert_eq!(child.id(), root.child(Path::new("/w/a"), rules("b\n")).id());
        assert_ne!(child.id(), root.child(Path::new("/w/c"), rules("b\n")).id());
        assert_eq!(root.id(), root.child(Path::new("/w/a"), Vec::new()).id());
    }
}
