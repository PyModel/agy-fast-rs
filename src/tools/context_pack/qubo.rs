//! Deterministic QUBO / Ising local-search solver (greedy fill + 2-opt swap +
//! negative-marginal removal) under a hard capacity budget.

/// Maximum 2-opt / removal moves before terminating local search.
pub(crate) const MAX_SWAPS: usize = 512;

/// Numerical tolerance for strict improvement and deterministic tie-breaking.
const MOVE_EPSILON: f64 = 1e-12;

/// Binary QUBO / Ising objective:
/// `sum_i unary[i] * x_i + sum_{i < j} pair[i][j] * x_i * x_j`
/// subject to `sum_i costs[i] * x_i <= budget`.
#[derive(Debug, Clone)]
pub(crate) struct QuboProblem {
    pub(crate) unary: Vec<f64>,
    pub(crate) pair: Vec<Vec<f64>>,
    pub(crate) costs: Vec<usize>,
}

impl QuboProblem {
    /// Validate matrix dimensions and finiteness of all weights.
    ///
    /// # Errors
    /// Returns an error if vector/matrix dimensions mismatch or any weight is non-finite.
    pub(crate) fn validate(&self) -> Result<(), String> {
        let k = self.unary.len();
        if self.costs.len() != k {
            return Err(format!(
                "QUBO cost vector length ({}) does not match unary length ({k})",
                self.costs.len()
            ));
        }
        if self.pair.len() != k {
            return Err(format!(
                "QUBO pair matrix row count ({}) does not match unary length ({k})",
                self.pair.len()
            ));
        }
        for (idx, &weight) in self.unary.iter().enumerate() {
            if !weight.is_finite() {
                return Err(format!("QUBO unary[{idx}] must be finite (got {weight})"));
            }
        }
        for (row_idx, row) in self.pair.iter().enumerate() {
            if row.len() != k {
                return Err(format!(
                    "QUBO pair row {row_idx} length ({}) does not match unary length ({k})",
                    row.len()
                ));
            }
            for (col_idx, &weight) in row.iter().enumerate() {
                if !weight.is_finite() {
                    return Err(format!(
                        "QUBO pair[{row_idx}][{col_idx}] must be finite (got {weight})"
                    ));
                }
            }
        }
        Ok(())
    }

    /// Evaluate the QUBO objective for a boolean selection vector.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn objective(&self, selected: &[bool]) -> f64 {
        let mut value = 0.0;
        for (i, &u_i) in self.unary.iter().enumerate() {
            if !selected.get(i).copied().unwrap_or(false) {
                continue;
            }
            value += u_i;
            if let Some(row) = self.pair.get(i) {
                for (j, &pair_weight) in row.iter().enumerate().skip(i + 1) {
                    if selected.get(j).copied().unwrap_or(false) {
                        value += pair_weight;
                    }
                }
            }
        }
        value
    }
}

/// Deterministic local-search solution to a [`QuboProblem`].
#[derive(Debug, Clone)]
pub(crate) struct QuboSolution {
    pub(crate) selected: Vec<usize>,
    #[cfg(test)]
    pub(crate) objective: f64,
    #[cfg(test)]
    pub(crate) used_budget: usize,
    pub(crate) swaps: usize,
}

/// Solve a [`QuboProblem`] via greedy positive-marginal filling followed by
/// improving 2-opt swaps and negative-marginal removals, enforcing
/// `sum(costs[i] * x_i) <= budget`.
///
/// # Errors
/// Returns an error if the input matrix dimensions mismatch or contain non-finite weights.
pub(crate) fn solve_qubo(problem: &QuboProblem, budget: usize) -> Result<QuboSolution, String> {
    problem.validate()?;
    let k = problem.unary.len();
    let mut selected = vec![false; k];
    let mut used = 0usize;
    let mut swaps = 0usize;

    loop {
        // Phase 1: Greedy fill — add highest positive-marginal candidate that fits.
        loop {
            let mut best: Option<(usize, f64)> = None;
            for j in 0..k {
                let is_sel = selected.get(j).copied().unwrap_or(true);
                let cost_j = problem.costs.get(j).copied().unwrap_or(usize::MAX);
                if is_sel || used.saturating_add(cost_j) > budget {
                    continue;
                }
                let gain = marginal_gain(problem, &selected, j, None);
                if gain <= MOVE_EPSILON {
                    continue;
                }
                if better_candidate(gain, j, best) {
                    best = Some((j, gain));
                }
            }
            let Some((j, _)) = best else {
                break;
            };
            if let Some(slot) = selected.get_mut(j) {
                *slot = true;
            }
            used = used.saturating_add(problem.costs.get(j).copied().unwrap_or(0));
        }

        // Phase 2: 2-opt exchange — flip one selected bit off and one unselected bit on.
        let mut best_swap: Option<(usize, usize, f64)> = None;
        for i in 0..k {
            if !selected.get(i).copied().unwrap_or(false) {
                continue;
            }
            let cost_i = problem.costs.get(i).copied().unwrap_or(0);
            let without_i = used.saturating_sub(cost_i);
            let remove_gain = marginal_gain(problem, &selected, i, None);
            for j in 0..k {
                let is_sel_j = selected.get(j).copied().unwrap_or(true);
                let cost_j = problem.costs.get(j).copied().unwrap_or(usize::MAX);
                if is_sel_j || without_i.saturating_add(cost_j) > budget {
                    continue;
                }
                let add_gain = marginal_gain(problem, &selected, j, Some(i));
                let delta = -remove_gain + add_gain;
                if delta <= MOVE_EPSILON {
                    continue;
                }
                let improves = match best_swap {
                    None => true,
                    Some((best_i, best_j, best_delta)) => {
                        delta > best_delta + MOVE_EPSILON
                            || ((delta - best_delta).abs() <= MOVE_EPSILON
                                && (i, j) < (best_i, best_j))
                    }
                };
                if improves {
                    best_swap = Some((i, j, delta));
                }
            }
        }
        if let Some((i, j, _)) = best_swap {
            if let Some(slot) = selected.get_mut(i) {
                *slot = false;
            }
            if let Some(slot) = selected.get_mut(j) {
                *slot = true;
            }
            let cost_i = problem.costs.get(i).copied().unwrap_or(0);
            let cost_j = problem.costs.get(j).copied().unwrap_or(0);
            used = used.saturating_sub(cost_i).saturating_add(cost_j);
            swaps += 1;
            if swaps >= MAX_SWAPS {
                break;
            }
            continue;
        }

        // Phase 3: Removal fallback if any selected item has negative marginal gain.
        let mut best_remove: Option<(usize, f64)> = None;
        for i in 0..k {
            if !selected.get(i).copied().unwrap_or(false) {
                continue;
            }
            let gain = marginal_gain(problem, &selected, i, None);
            if gain >= -MOVE_EPSILON {
                continue;
            }
            let improves = match best_remove {
                None => true,
                Some((best_i, best_gain)) => {
                    gain < best_gain - MOVE_EPSILON
                        || ((gain - best_gain).abs() <= MOVE_EPSILON && i < best_i)
                }
            };
            if improves {
                best_remove = Some((i, gain));
            }
        }
        if let Some((i, _)) = best_remove {
            if let Some(slot) = selected.get_mut(i) {
                *slot = false;
            }
            let cost_i = problem.costs.get(i).copied().unwrap_or(0);
            used = used.saturating_sub(cost_i);
            swaps += 1;
            if swaps >= MAX_SWAPS {
                break;
            }
            continue;
        }
        break;
    }

    let selected_indices: Vec<usize> = selected
        .iter()
        .enumerate()
        .filter_map(|(idx, &picked)| picked.then_some(idx))
        .collect();
    Ok(QuboSolution {
        selected: selected_indices,
        #[cfg(test)]
        objective: problem.objective(&selected),
        #[cfg(test)]
        used_budget: used,
        swaps,
    })
}

fn marginal_gain(
    problem: &QuboProblem,
    selected: &[bool],
    candidate: usize,
    excluded: Option<usize>,
) -> f64 {
    let mut gain = problem.unary.get(candidate).copied().unwrap_or(0.0);
    let Some(row) = problem.pair.get(candidate) else {
        return gain;
    };
    for (other, &is_selected) in selected.iter().enumerate() {
        if is_selected && other != candidate && excluded != Some(other) {
            gain += row.get(other).copied().unwrap_or(0.0);
        }
    }
    gain
}

fn better_candidate(score: f64, index: usize, best: Option<(usize, f64)>) -> bool {
    match best {
        None => true,
        Some((best_index, best_score)) => {
            score > best_score + MOVE_EPSILON
                || ((score - best_score).abs() <= MOVE_EPSILON && index < best_index)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qubo_2opt_beats_pure_greedy() -> Result<(), String> {
        // Greedy chooses 0 (1.0, cost 4), 1 (0.9, cost 4), 3 (0.5, cost 2) -> obj 2.4.
        // 2-opt swaps 0 out for 2 (cost 4, unary 0.85, pair[1][2] = 0.8) -> obj 3.05.
        let problem = QuboProblem {
            unary: vec![1.0, 0.9, 0.85, 0.5],
            pair: vec![
                vec![0.0, 0.0, 0.0, 0.0],
                vec![0.0, 0.0, 0.8, 0.0],
                vec![0.0, 0.8, 0.0, 0.0],
                vec![0.0, 0.0, 0.0, 0.0],
            ],
            costs: vec![4, 4, 4, 2],
        };
        let sol = solve_qubo(&problem, 10)?;
        assert_eq!(sol.selected, vec![1, 2, 3]);
        assert!(sol.swaps >= 1, "expected 2-opt swap, got {}", sol.swaps);
        assert!(sol.used_budget <= 10);
        assert!((sol.objective - 3.05).abs() < 1e-9);
        Ok(())
    }

    #[test]
    fn qubo_suppresses_clones_and_enforces_hard_budget() -> Result<(), String> {
        let problem = QuboProblem {
            unary: vec![1.0, 0.95, 0.7],
            pair: vec![
                vec![0.0, -1000.0, 0.18],
                vec![-1000.0, 0.0, 0.0],
                vec![0.18, 0.0, 0.0],
            ],
            costs: vec![40, 40, 50],
        };
        let sol = solve_qubo(&problem, 90)?;
        assert_eq!(sol.selected, vec![0, 2]);
        assert!(sol.used_budget <= 90);
        Ok(())
    }

    #[test]
    fn qubo_rejects_malformed_matrix_without_panicking() {
        let bad_costs = QuboProblem {
            unary: vec![1.0, 2.0],
            pair: vec![vec![0.0, 0.0], vec![0.0, 0.0]],
            costs: vec![10],
        };
        assert!(solve_qubo(&bad_costs, 100).is_err());

        let non_square = QuboProblem {
            unary: vec![1.0, 2.0],
            pair: vec![vec![0.0], vec![0.0, 0.0]],
            costs: vec![10, 10],
        };
        assert!(solve_qubo(&non_square, 100).is_err());

        let nan_weight = QuboProblem {
            unary: vec![f64::NAN],
            pair: vec![vec![0.0]],
            costs: vec![10],
        };
        assert!(solve_qubo(&nan_weight, 100).is_err());
    }

    #[test]
    fn qubo_tie_breaking_is_deterministic() -> Result<(), String> {
        let problem = QuboProblem {
            unary: vec![1.0, 1.0, 1.0],
            pair: vec![vec![0.0; 3]; 3],
            costs: vec![5, 5, 5],
        };
        let sol_a = solve_qubo(&problem, 10)?;
        let sol_b = solve_qubo(&problem, 10)?;
        assert_eq!(sol_a.selected, vec![0, 1]);
        assert_eq!(sol_a.selected, sol_b.selected);
        Ok(())
    }
}
