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
    link: Arc<Link>,
}

/// The rules that one directory adds. Each chain shares the rules of its parent, so a deep tree
/// holds every rule once.
#[derive(Debug)]
struct Link {
    parent: Option<Arc<Link>>,
    local: Arc<[GitignoreRule]>,
}

struct Registered {
    local: Arc<[GitignoreRule]>,
    chain: RuleChain,
}

#[derive(Default)]
struct Registry {
    by_place: HashMap<(u64, PathBuf), Vec<Registered>>,
    chains: usize,
    rules: usize,
    last_id: u64,
}

/// Each edit of an ignore file registers new chains. Dropping them all only costs recomputation.
const MAX_CHAINS: usize = 8_192;
/// A rule takes about 1.5 KB, so this bounds the registry near 50 MB.
const MAX_RULES: usize = 32_768;

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Mutex::default);

impl RuleChain {
    /// Starts a chain from the rules above a walk root. `base` is the directory that their
    /// patterns are relative to.
    pub(crate) fn root(base: &Path, rules: Vec<GitignoreRule>) -> Self {
        Self::register(None, base, rules)
    }

    /// Adds the rules that `dir` itself declares.
    pub(crate) fn child(&self, dir: &Path, local: Vec<GitignoreRule>) -> Self {
        if local.is_empty() {
            return self.clone();
        }
        Self::register(Some(self), dir, local)
    }

    pub(crate) const fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.parts().iter().all(|part| part.is_empty())
    }

    /// The rules in parts, outermost first.
    pub(crate) fn parts(&self) -> Vec<&[GitignoreRule]> {
        let mut parts = Vec::new();
        let mut link = Some(&self.link);
        while let Some(current) = link {
            parts.push(&*current.local);
            link = current.parent.as_ref();
        }
        parts.reverse();
        parts
    }

    fn register(parent: Option<&Self>, place: &Path, local: Vec<GitignoreRule>) -> Self {
        let mut registry = REGISTRY.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (parent.map_or(0, |p| p.id), place.to_path_buf());
        if let Some(hit) = registry
            .by_place
            .get(&key)
            .and_then(|known| known.iter().find(|r| *r.local == *local))
        {
            return hit.chain.clone();
        }
        if registry.chains >= MAX_CHAINS || registry.rules + local.len() > MAX_RULES {
            registry.by_place.clear();
            registry.chains = 0;
            registry.rules = 0;
        }
        // Ids are never reused, so a verdict stored under a dropped chain can only go unused.
        registry.last_id += 1;
        registry.chains += 1;
        registry.rules += local.len();
        let local: Arc<[GitignoreRule]> = local.into();
        let chain = Self {
            id: registry.last_id,
            link: Arc::new(Link {
                parent: parent.map(|p| Arc::clone(&p.link)),
                local: Arc::clone(&local),
            }),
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

    fn count(chain: &RuleChain) -> usize {
        chain.parts().iter().map(|part| part.len()).sum()
    }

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
        assert_eq!(count(&child), 2);
        assert_eq!(child.id(), root.child(Path::new("/w/a"), rules("b\n")).id());
        assert_ne!(child.id(), root.child(Path::new("/w/c"), rules("b\n")).id());
        assert_eq!(root.id(), root.child(Path::new("/w/a"), Vec::new()).id());
        assert!(RuleChain::root(base, Vec::new()).is_empty());
    }

    #[test]
    fn children_share_the_rules_of_their_parent() {
        let text = (0..500)
            .map(|n| format!("generated_{n}/"))
            .collect::<Vec<_>>()
            .join("\n");
        let root = RuleChain::root(Path::new("/shared"), parse_gitignore_rules(&text, "", 0));
        let children: Vec<RuleChain> = (0..200)
            .map(|n| {
                let dir = PathBuf::from(format!("/shared/d{n}"));
                root.child(&dir, parse_gitignore_rules("*.tmp\n", "", 0))
            })
            .collect();
        for child in &children {
            assert_eq!(count(child), 501);
            assert!(std::ptr::eq(child.parts()[0], root.parts()[0]));
        }
        let held = REGISTRY
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .rules;
        assert!(held <= MAX_RULES, "{held}");
    }
}
