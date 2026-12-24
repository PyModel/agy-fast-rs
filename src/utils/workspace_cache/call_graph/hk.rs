//! Local heat-kernel diffusion (`hk-relax`) over the owned CSR `CallGraph`.
//!
//! Evaluates the truncated heat-kernel series `e^-t * sum((t^k / k!) * P^k * e_seed)`
//! with bounded active support (`max_support`), tolerance `epsilon`, and damping/non-expansion
//! for generic utility names and high-degree hubs.

use std::collections::{BTreeMap, HashMap};

use super::schema::CallGraph;

/// Default diffusion time `t`.
pub(crate) const DEFAULT_DIFFUSION_TIME: f64 = 2.0;
/// Default tail tolerance `epsilon`.
pub(crate) const DEFAULT_EPSILON: f64 = 1e-4;
/// Default cap on diffusion steps.
pub(crate) const DEFAULT_MAX_ITERATIONS: usize = 64;
/// Default cap on active support per step and returned scores.
pub(crate) const DEFAULT_MAX_SUPPORT: usize = 512;
/// Nodes with more neighbors than this are treated as hubs.
pub(crate) const DEFAULT_HUB_DEGREE: usize = 24;

const MIN_HUB_PENALTY: f64 = 0.005;
const GENERIC_HUB_PENALTY: f64 = 0.05;
const DEGREE_HUB_MIN_PENALTY: f64 = 0.02;

const GENERIC_HUB_NAMES: &[&str] = &[
    "log",
    "logger",
    "logging",
    "error",
    "err",
    "string",
    "str",
    "format",
    "fmt",
    "println",
    "print",
    "debug",
    "info",
    "warn",
    "warning",
    "trace",
    "clone",
    "default",
    "new",
    "len",
    "iter",
    "into",
    "from",
    "try_from",
    "try_into",
    "unwrap",
    "expect",
    "display",
    "write",
    "writeln",
    "read",
    "parse",
    "vec",
    "panic",
    "assert",
    "assert_eq",
    "drop",
    "eq",
    "cmp",
    "hash",
    "send",
    "recv",
    "lock",
    "await",
    "then",
    "catch",
    "map",
    "filter",
    "push",
    "pop",
    "get",
    "set",
    "insert",
    "remove",
    "contains",
    "is_empty",
    "to_string",
    "to_owned",
    "as_str",
    "as_ref",
    "as_mut",
    "deref",
    "borrow",
    "option",
    "result",
    "box",
    "arc",
    "rc",
    "some",
    "none",
    "ok",
    "object",
    "array",
    "number",
    "boolean",
    "console",
    "math",
    "json",
];

#[expect(
    clippy::cast_precision_loss,
    reason = "bounded graph degrees and iteration counts fit cleanly in f64 mantissa"
)]
const fn usize_to_f64(value: usize) -> f64 {
    value as f64
}

/// Direction of graph traversal used for diffusion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiffusionDirection {
    /// Follow reverse (`callers`) edges.
    #[cfg(test)]
    Callers,
    /// Follow forward (`callees`) edges.
    #[cfg(test)]
    Callees,
    /// Follow the union of callers and callees.
    Both,
}

/// Configuration for local heat-kernel diffusion.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DiffusionConfig {
    pub(crate) direction: DiffusionDirection,
    pub(crate) time: f64,
    pub(crate) epsilon: f64,
    pub(crate) max_iterations: usize,
    pub(crate) max_support: usize,
    pub(crate) hub_degree: usize,
}

impl DiffusionConfig {
    #[must_use]
    pub(crate) const fn new(direction: DiffusionDirection) -> Self {
        Self {
            direction,
            time: DEFAULT_DIFFUSION_TIME,
            epsilon: DEFAULT_EPSILON,
            max_iterations: DEFAULT_MAX_ITERATIONS,
            max_support: DEFAULT_MAX_SUPPORT,
            hub_degree: DEFAULT_HUB_DEGREE,
        }
    }

    #[must_use]
    pub(crate) const fn with_time(mut self, time: f64) -> Self {
        self.time = time;
        self
    }

    #[must_use]
    pub(crate) const fn with_epsilon(mut self, epsilon: f64) -> Self {
        self.epsilon = epsilon;
        self
    }

    /// Validate that numeric bounds are finite, positive, and usable.
    ///
    /// # Errors
    /// Returns an error if any bound is zero, negative, or non-finite.
    pub(crate) fn validate(&self) -> Result<(), String> {
        if !self.time.is_finite() || self.time <= 0.0 {
            return Err(format!(
                "diffusion time must be a positive finite number, got {}",
                self.time
            ));
        }
        if !self.epsilon.is_finite() || self.epsilon <= 0.0 {
            return Err(format!(
                "diffusion tolerance must be a positive finite number, got {}",
                self.epsilon
            ));
        }
        if self.max_iterations == 0 {
            return Err("diffusion max_iterations must be at least 1".to_owned());
        }
        if self.max_support == 0 {
            return Err("diffusion max_support must be at least 1".to_owned());
        }
        if self.hub_degree == 0 {
            return Err("diffusion hub_degree must be at least 1".to_owned());
        }
        Ok(())
    }
}

/// Ranked diffusion scores for non-seed symbols.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Diffusion {
    pub(crate) seed: u32,
    pub(crate) scores: Vec<(u32, f64)>,
    pub(crate) iterations: usize,
    pub(crate) visited: usize,
    pub(crate) truncated: bool,
}

impl Diffusion {
    /// Look up the diffusion score for `symbol_id`, or `0.0` when unreached.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn score(&self, symbol_id: u32) -> f64 {
        self.scores
            .iter()
            .find(|(id, _)| *id == symbol_id)
            .map_or(0.0, |(_, score)| *score)
    }
}

/// Run localized heat-kernel diffusion from `seed` over `graph`.
///
/// # Errors
/// Returns an error if `config` is invalid or `seed` is out of bounds.
pub(crate) fn diffuse(
    graph: &CallGraph,
    seed: u32,
    config: &DiffusionConfig,
) -> Result<Diffusion, String> {
    config.validate()?;
    let symbol_count = graph.symbols.len();
    if usize::try_from(seed).unwrap_or(usize::MAX) >= symbol_count {
        return Err(format!(
            "diffusion seed {seed} is out of bounds for {symbol_count} symbols"
        ));
    }

    let mut neighbor_cache: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut cur: BTreeMap<u32, f64> = BTreeMap::new();
    cur.insert(seed, 1.0);
    let mut scores_map: BTreeMap<u32, f64> = BTreeMap::new();
    let mut factor = (-config.time).exp();
    let mut iterations = 0usize;
    let mut truncated = false;
    let mut converged = false;

    while iterations < config.max_iterations {
        let mut next: BTreeMap<u32, f64> = BTreeMap::new();
        for (&node, &weight) in &cur {
            if weight <= 0.0 {
                continue;
            }
            let neighbors =
                neighbor_slice(graph, node, config.direction, &mut neighbor_cache).to_vec();
            let degree = neighbors.len();
            if degree == 0 {
                continue;
            }
            let generic = is_generic_symbol(graph, node);
            if node != seed && is_hub(degree, generic, config.hub_degree) {
                continue;
            }
            let base = weight / usize_to_f64(degree);
            for &neighbor in &neighbors {
                let neighbor_degree =
                    neighbor_slice(graph, neighbor, config.direction, &mut neighbor_cache).len();
                let neighbor_generic = is_generic_symbol(graph, neighbor);
                let penalty = if neighbor == seed {
                    1.0
                } else {
                    hub_penalty(neighbor_degree, neighbor_generic, config.hub_degree)
                };
                let contribution = base * penalty;
                if contribution < config.epsilon {
                    continue;
                }
                *next.entry(neighbor).or_insert(0.0) += contribution;
            }
        }

        iterations += 1;
        factor *= config.time / usize_to_f64(iterations);
        if next.is_empty() {
            converged = true;
            break;
        }
        next.retain(|_, weight| *weight >= config.epsilon);
        if next.is_empty() {
            converged = true;
            break;
        }
        if next.len() > config.max_support {
            next = keep_top_entries(next, config.max_support);
            truncated = true;
        }

        for (&node, &weight) in &next {
            if node != seed {
                *scores_map.entry(node).or_insert(0.0) += factor * weight;
            }
        }
        if scores_map.len() > config.max_support {
            scores_map = keep_top_entries(scores_map, config.max_support);
            truncated = true;
        }

        let next_term_factor = factor * config.time / usize_to_f64(iterations + 1);
        let tail_bound = if usize_to_f64(iterations + 2) > config.time {
            let ratio = config.time / usize_to_f64(iterations + 2);
            next_term_factor / (1.0 - ratio)
        } else {
            f64::INFINITY
        };

        cur = next;
        if tail_bound <= config.epsilon {
            converged = true;
            break;
        }
    }

    if !converged && iterations >= config.max_iterations {
        truncated = true;
    }

    let mut scores: Vec<(u32, f64)> = scores_map
        .into_iter()
        .filter(|(id, score)| *id != seed && *score > 0.0)
        .collect();
    scores.sort_by(|left, right| {
        right
            .1
            .total_cmp(&left.1)
            .then_with(|| left.0.cmp(&right.0))
    });
    Ok(Diffusion {
        seed,
        visited: scores.len(),
        scores,
        iterations,
        truncated,
    })
}

fn neighbor_slice<'a>(
    graph: &CallGraph,
    node: u32,
    direction: DiffusionDirection,
    cache: &'a mut HashMap<u32, Vec<u32>>,
) -> &'a [u32] {
    cache
        .entry(node)
        .or_insert_with(|| {
            let idx = usize::try_from(node).unwrap_or(usize::MAX);
            let mut neighbors = Vec::new();
            let include_incoming = match direction {
                DiffusionDirection::Both => true,
                #[cfg(test)]
                DiffusionDirection::Callers => true,
                #[cfg(test)]
                DiffusionDirection::Callees => false,
            };
            let include_outgoing = match direction {
                DiffusionDirection::Both => true,
                #[cfg(test)]
                DiffusionDirection::Callees => true,
                #[cfg(test)]
                DiffusionDirection::Callers => false,
            };
            if include_incoming && let Some(callers) = graph.callers(idx) {
                neighbors.extend_from_slice(callers);
            }
            if include_outgoing && let Some(callees) = graph.callees(idx) {
                neighbors.extend_from_slice(callees);
            }
            neighbors.sort_unstable();
            neighbors.dedup();
            neighbors
        })
        .as_slice()
}

fn is_generic_symbol(graph: &CallGraph, node: u32) -> bool {
    usize::try_from(node)
        .ok()
        .and_then(|idx| graph.symbols.get(idx))
        .is_some_and(|sym| is_generic_name(&sym.name))
}

/// True for generic utility names that should be dampened during diffusion.
#[must_use]
pub(crate) fn is_generic_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    GENERIC_HUB_NAMES.contains(&lower.as_str())
}

const fn is_hub(degree: usize, generic: bool, hub_degree: usize) -> bool {
    generic || degree > hub_degree
}

fn hub_penalty(degree: usize, generic: bool, hub_degree: usize) -> f64 {
    if degree == 0 {
        return 1.0;
    }
    let mut penalty = 1.0;
    if generic {
        penalty *= GENERIC_HUB_PENALTY;
    }
    if degree > hub_degree {
        penalty *= (usize_to_f64(hub_degree) / usize_to_f64(degree)).max(DEGREE_HUB_MIN_PENALTY);
    }
    penalty.clamp(MIN_HUB_PENALTY, 1.0)
}

fn keep_top_entries(entries: BTreeMap<u32, f64>, limit: usize) -> BTreeMap<u32, f64> {
    let mut ranked: Vec<(u32, f64)> = entries.into_iter().collect();
    ranked.sort_by(|left, right| {
        right
            .1
            .total_cmp(&left.1)
            .then_with(|| left.0.cmp(&right.0))
    });
    ranked.truncate(limit);
    ranked.into_iter().collect()
}
