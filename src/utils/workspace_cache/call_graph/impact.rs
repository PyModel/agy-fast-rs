//! Blast-radius, linked-test, and API/schema contract analysis over `CallGraph`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;

use super::extract::is_language_keyword;
use super::hk::{
    self, DEFAULT_DIFFUSION_TIME, DEFAULT_EPSILON, DiffusionConfig, DiffusionDirection,
};
use super::schema::{
    CallGraph, identifier_key, identifiers, is_public_symbol, is_type_declaration,
};

/// Default maximum BFS hop depth for impact traversal.
pub(crate) const DEFAULT_IMPACT_DEPTH: usize = 4;

/// Options controlling one impact analysis run.
#[derive(Debug, Clone)]
pub(crate) struct ImpactOptions {
    pub(crate) file: Option<String>,
    pub(crate) path_scope: Option<String>,
    pub(crate) depth: usize,
    pub(crate) time: f64,
    pub(crate) epsilon: f64,
}

impl Default for ImpactOptions {
    fn default() -> Self {
        Self {
            file: None,
            path_scope: None,
            depth: DEFAULT_IMPACT_DEPTH,
            time: DEFAULT_DIFFUSION_TIME,
            epsilon: DEFAULT_EPSILON,
        }
    }
}

/// Resolved target symbol metadata.
#[derive(Debug, Clone)]
pub(crate) struct ImpactTarget {
    pub(crate) id: u32,
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) path: String,
    pub(crate) line: u32,
    pub(crate) end_line: u32,
    pub(crate) public: bool,
}

/// One caller or callee in the blast radius.
#[derive(Debug, Clone)]
pub(crate) struct ImpactNode {
    pub(crate) id: u32,
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) path: String,
    pub(crate) line: u32,
    pub(crate) distance: usize,
    pub(crate) score: f64,
}

/// One test symbol linked to the target through the call graph.
#[derive(Debug, Clone)]
pub(crate) struct LinkedTestSymbol {
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) line: u32,
    pub(crate) distance: usize,
    pub(crate) direct: bool,
}

/// Linked test symbols grouped by test file.
#[derive(Debug, Clone)]
pub(crate) struct LinkedTest {
    pub(crate) path: String,
    pub(crate) symbols: Vec<LinkedTestSymbol>,
}

/// Category of an impacted API, schema, or import contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ContractKind {
    PublicApi,
    TypeDeclaration,
    Import,
}

impl ContractKind {
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::PublicApi => "public_api",
            Self::TypeDeclaration => "type_declaration",
            Self::Import => "import",
        }
    }
}

/// One API/schema contract impacted by changing the target.
#[derive(Debug, Clone)]
pub(crate) struct ImpactContract {
    pub(crate) kind: ContractKind,
    pub(crate) name: Option<String>,
    pub(crate) path: String,
    pub(crate) line: u32,
    pub(crate) signature: String,
}

/// Diffusion statistics reported alongside an impact analysis.
#[derive(Debug, Clone)]
pub(crate) struct DiffusionStats {
    pub(crate) iterations: usize,
    pub(crate) visited: usize,
    pub(crate) truncated: bool,
}

/// Complete impact report for one symbol.
#[derive(Debug, Clone)]
pub(crate) struct ImpactReport {
    pub(crate) target: ImpactTarget,
    pub(crate) direct_callers: Vec<ImpactNode>,
    pub(crate) transitive_callers: Vec<ImpactNode>,
    pub(crate) callees: Vec<ImpactNode>,
    pub(crate) transitive_callees: Vec<ImpactNode>,
    pub(crate) linked_tests: Vec<LinkedTest>,
    pub(crate) contracts: Vec<ImpactContract>,
    pub(crate) diffusion: DiffusionStats,
}

/// Resolve a symbol by name (with optional file filter) and compute its blast radius.
///
/// # Errors
/// Returns an error if options are invalid or the symbol cannot be uniquely resolved.
pub(crate) fn analyze_impact_named(
    graph: &CallGraph,
    symbol: &str,
    options: &ImpactOptions,
) -> Result<ImpactReport, String> {
    if options.depth == 0 {
        return Err("impact depth must be at least 1".to_owned());
    }
    let target_id = graph.resolve_symbol(
        symbol,
        options.file.as_deref(),
        options.path_scope.as_deref(),
    )?;
    let mut scope = ContractScope::default();
    let mut report = analyze_impact_id(graph, target_id, options, &mut scope)?;
    report.contracts = scope.collect(graph, true, &|| Ok(()))?;
    Ok(report)
}

/// Compute the impact of one target and extend the shared contract search.
///
/// # Errors
/// Returns an error if `depth == 0`, `target_id` is missing, or diffusion bounds are invalid.
pub(super) fn analyze_impact_id<'a>(
    graph: &'a CallGraph,
    target_id: u32,
    options: &ImpactOptions,
    scope: &mut ContractScope<'a>,
) -> Result<ImpactReport, String> {
    if options.depth == 0 {
        return Err("impact depth must be at least 1".to_owned());
    }
    let Some(target_meta) = graph.symbol_meta(target_id) else {
        return Err(format!(
            "Target symbol {target_id} is missing from call graph"
        ));
    };
    let target = ImpactTarget {
        id: target_meta.id,
        name: target_meta.name.clone(),
        kind: target_meta.kind.clone(),
        path: target_meta.path.clone(),
        line: target_meta.start_line,
        end_line: target_meta.end_line,
        public: is_public_symbol(&target_meta),
    };

    let incoming_distances = traverse(target_id, options.depth, |node| {
        usize::try_from(node)
            .ok()
            .and_then(|idx| graph.callers(idx))
            .unwrap_or(&[])
    });
    let outgoing_distances = traverse(target_id, options.depth, |node| {
        usize::try_from(node)
            .ok()
            .and_then(|idx| graph.callees(idx))
            .unwrap_or(&[])
    });

    let config = DiffusionConfig::new(DiffusionDirection::Both)
        .with_time(options.time)
        .with_epsilon(options.epsilon);
    let diffusion = hk::diffuse(graph, target_id, &config)?;
    let scores: HashMap<u32, f64> = diffusion.scores.iter().copied().collect();

    let (direct_callers, indirect_callers) = split_nodes(graph, &incoming_distances, &scores);
    let (callees, downstream_callees) = split_nodes(graph, &outgoing_distances, &scores);

    let mut test_groups: BTreeMap<String, Vec<LinkedTestSymbol>> = BTreeMap::new();
    for node in direct_callers.iter().chain(indirect_callers.iter()) {
        if !graph.is_test_symbol(node.id) {
            continue;
        }
        test_groups
            .entry(node.path.clone())
            .or_default()
            .push(LinkedTestSymbol {
                name: node.name.clone(),
                kind: node.kind.clone(),
                line: node.line,
                distance: node.distance,
                direct: node.distance == 1,
            });
    }
    let linked_tests: Vec<LinkedTest> = test_groups
        .into_iter()
        .map(|(path, mut symbols)| {
            symbols.sort_by(|a, b| {
                (a.distance, a.line, a.name.as_str(), a.kind.as_str()).cmp(&(
                    b.distance,
                    b.line,
                    b.name.as_str(),
                    b.kind.as_str(),
                ))
            });
            LinkedTest { path, symbols }
        })
        .collect();

    let symbol = &graph.symbols[usize::try_from(target_id).map_err(|e| e.to_string())?];
    let rust = target_meta.language == "rust";
    scope.names.insert(&symbol.name, rust);
    for token in contract_identifiers(&symbol.signature, rust) {
        scope.signature_tokens.insert(token, rust);
    }
    scope.blast_ids.insert(target_id);
    scope.blast_ids.extend(incoming_distances.keys().copied());
    scope.blast_ids.extend(outgoing_distances.keys().copied());

    Ok(ImpactReport {
        target,
        direct_callers,
        transitive_callers: indirect_callers,
        callees,
        transitive_callees: downstream_callees,
        linked_tests,
        contracts: Vec::new(),
        diffusion: DiffusionStats {
            iterations: diffusion.iterations,
            visited: diffusion.visited,
            truncated: diffusion.truncated,
        },
    })
}

/// Render a symbol impact report as concise human-readable lines capped at `limit` items per group.
#[must_use]
pub(crate) fn render_impact_human(report: &ImpactReport, limit: usize) -> String {
    let mut out = String::new();
    let pub_tag = if report.target.public { " public" } else { "" };
    let _ = writeln!(
        out,
        "impact: {} ({}) {}:{}-{}{pub_tag}",
        report.target.name,
        report.target.kind,
        report.target.path,
        report.target.line,
        report.target.end_line
    );
    let _ = writeln!(
        out,
        "diffusion: visited {}, iterations {}, truncated {}",
        report.diffusion.visited, report.diffusion.iterations, report.diffusion.truncated
    );
    push_node_section(&mut out, "direct callers", &report.direct_callers, limit);
    push_node_section(
        &mut out,
        "transitive callers",
        &report.transitive_callers,
        limit,
    );
    push_node_section(&mut out, "callees", &report.callees, limit);
    push_node_section(
        &mut out,
        "transitive callees",
        &report.transitive_callees,
        limit,
    );

    let _ = writeln!(out, "linked tests ({}):", report.linked_tests.len());
    for test in report.linked_tests.iter().take(limit) {
        let _ = writeln!(out, "  {}", test.path);
        for sym in test.symbols.iter().take(limit) {
            let direct = if sym.direct { "direct" } else { "indirect" };
            let _ = writeln!(
                out,
                "    {} ({}) L{} d={} {direct}",
                sym.name, sym.kind, sym.line, sym.distance
            );
        }
    }
    if report.linked_tests.len() > limit {
        let _ = writeln!(
            out,
            "  ... (+{} more linked test file(s))",
            report.linked_tests.len() - limit
        );
    }

    let _ = writeln!(out, "contracts ({}):", report.contracts.len());
    for contract in report.contracts.iter().take(limit) {
        let name = contract
            .name
            .as_deref()
            .map_or_else(String::new, |n| format!(" {n}"));
        let _ = writeln!(
            out,
            "  {} {}:{}{name} {}",
            contract.kind.as_str(),
            contract.path,
            contract.line,
            contract.signature
        );
    }
    if report.contracts.len() > limit {
        let _ = writeln!(
            out,
            "  ... (+{} more contract(s))",
            report.contracts.len() - limit
        );
    }
    out.trim_end().to_owned()
}

pub(super) fn push_node_section(out: &mut String, title: &str, nodes: &[ImpactNode], limit: usize) {
    let _ = writeln!(out, "{title} ({}):", nodes.len());
    for node in nodes.iter().take(limit) {
        let _ = writeln!(
            out,
            "  {} ({}) {}:{} d={} score={:.4}",
            node.name, node.kind, node.path, node.line, node.distance, node.score
        );
    }
    if nodes.len() > limit {
        let _ = writeln!(out, "  ... (+{} more)", nodes.len() - limit);
    }
}

pub(super) fn traverse<'a, F>(start: u32, depth: usize, mut neighbors: F) -> BTreeMap<u32, usize>
where
    F: FnMut(u32) -> &'a [u32],
{
    let mut distances = BTreeMap::new();
    let mut seen = BTreeSet::new();
    seen.insert(start);
    let mut queue = VecDeque::new();
    queue.push_back((start, 0usize));
    while let Some((node, distance)) = queue.pop_front() {
        if distance >= depth {
            continue;
        }
        for &next in neighbors(node) {
            if !seen.insert(next) {
                continue;
            }
            let next_distance = distance + 1;
            distances.insert(next, next_distance);
            queue.push_back((next, next_distance));
        }
    }
    distances
}

fn split_nodes(
    graph: &CallGraph,
    distances: &BTreeMap<u32, usize>,
    scores: &HashMap<u32, f64>,
) -> (Vec<ImpactNode>, Vec<ImpactNode>) {
    let mut direct = Vec::new();
    let mut transitive = Vec::new();
    for (&id, &distance) in distances {
        let Some(meta) = graph.symbol_meta(id) else {
            continue;
        };
        let node = ImpactNode {
            id,
            name: meta.name,
            kind: meta.kind,
            path: meta.path,
            line: meta.start_line,
            distance,
            score: round_score(scores.get(&id).copied().unwrap_or(0.0)),
        };
        if distance == 1 {
            direct.push(node);
        } else {
            transitive.push(node);
        }
    }
    sort_nodes(&mut direct);
    sort_nodes(&mut transitive);
    (direct, transitive)
}

pub(super) fn sort_nodes(nodes: &mut [ImpactNode]) {
    nodes.sort_by(|a, b| {
        a.distance
            .cmp(&b.distance)
            .then_with(|| b.score.total_cmp(&a.score))
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.id.cmp(&b.id))
    });
}

fn round_score(score: f64) -> f64 {
    (score * 1_000_000.0).round() / 1_000_000.0
}

fn contract_identifiers(text: &str, rust: bool) -> impl Iterator<Item = &str> {
    identifiers(text, rust).filter(move |word| !rust || !is_language_keyword(word, "rust"))
}

/// Cross-language matches require the original spelling. Aliases only apply
/// when both the declaration and the reference come from Rust.
#[derive(Default)]
struct ContractNames<'a> {
    exact: HashSet<&'a str>,
    rust_keys: HashSet<&'a str>,
}

impl<'a> ContractNames<'a> {
    fn insert(&mut self, name: &'a str, rust: bool) {
        self.exact.insert(name);
        if rust {
            self.rust_keys.insert(identifier_key(name, rust));
        }
    }

    fn contains(&self, name: &str, rust: bool) -> bool {
        self.exact.contains(name) || (rust && self.rust_keys.contains(identifier_key(name, rust)))
    }

    fn referenced_by(&self, signature: &str, rust: bool) -> bool {
        contract_identifiers(signature, rust).any(|word| self.contains(word, rust))
    }
}

/// Union the targets before scanning public signatures. A multi-symbol diff
/// needs the same contract only once, regardless of how many targets touch it.
#[derive(Default)]
pub(super) struct ContractScope<'a> {
    names: ContractNames<'a>,
    signature_tokens: ContractNames<'a>,
    blast_ids: HashSet<u32>,
}

impl ContractScope<'_> {
    pub(super) fn collect(
        &self,
        graph: &CallGraph,
        include_imports: bool,
        check_budget: &dyn Fn() -> Result<(), String>,
    ) -> Result<Vec<ImpactContract>, String> {
        if self.blast_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut contracts: BTreeMap<(ContractKind, String, u32, String), ImpactContract> =
            BTreeMap::new();
        for sym in &graph.symbols {
            check_budget()?;
            let Some(meta) = graph.symbol_meta(sym.id) else {
                continue;
            };
            let public = is_public_symbol(&meta);
            let type_decl = is_type_declaration(&meta.kind);
            if !public && !type_decl {
                continue;
            }
            let in_blast = self.blast_ids.contains(&meta.id);
            let rust = meta.language == "rust";
            let refs_target = self.names.referenced_by(&meta.signature, rust);
            let target_refs_type = type_decl && self.signature_tokens.contains(&meta.name, rust);
            if !in_blast && !refs_target && !target_refs_type {
                continue;
            }
            let kind = if type_decl {
                ContractKind::TypeDeclaration
            } else {
                ContractKind::PublicApi
            };
            let contract = ImpactContract {
                kind,
                name: Some(meta.name),
                path: meta.path,
                line: meta.start_line,
                signature: meta.signature,
            };
            contracts
                .entry((
                    contract.kind,
                    contract.path.clone(),
                    contract.line,
                    contract.signature.clone(),
                ))
                .or_insert(contract);
        }

        if include_imports {
            for import in &graph.imports {
                check_budget()?;
                let Some(file) = graph
                    .files
                    .get(usize::try_from(import.file_id).unwrap_or(usize::MAX))
                else {
                    continue;
                };
                if !self
                    .names
                    .referenced_by(&import.signature, file.language == "rust")
                {
                    continue;
                }
                let contract = ImpactContract {
                    kind: ContractKind::Import,
                    name: None,
                    path: file.path.clone(),
                    line: import.line,
                    signature: import.signature.clone(),
                };
                contracts
                    .entry((
                        contract.kind,
                        contract.path.clone(),
                        contract.line,
                        contract.signature.clone(),
                    ))
                    .or_insert(contract);
            }
        }
        Ok(contracts.into_values().collect())
    }
}
