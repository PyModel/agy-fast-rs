//! Deterministic QUBO / Ising local-search solver (greedy fill + 2-opt swap +
//! negative-marginal removal) under a hard capacity budget.

/// Maximum 2-opt / removal moves before terminating local search.
pub(crate) const MAX_SWAPS: usize = 512;

/// Numerical tolerance for strict improvement and deterministic tie-breaking.
const MOVE_EPSILON: f64 = 1e-12;
/// Threshold above which incremental removal recomputes an entry directly to avoid cancellation.
const LARGE_WEIGHT_RECOMPUTE_THRESHOLD: f64 = 16.0;

#[expect(
    clippy::cast_precision_loss,
    reason = "QUBO candidate counts (<= 200) fit exactly in f64 mantissa"
)]
const fn usize_to_f64(value: usize) -> f64 {
    value as f64
}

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
/// The incremental marginals only rule candidates out. A candidate that could still win gets its
/// exact score, so every score that is kept or compared is exact, and rounding in the increments
/// cannot change the selection. Candidates are visited in ascending order, so a later one wins only
/// when it is better by more than the tolerance, never on a tie.
///
/// # Errors
/// Returns an error if the input matrix dimensions mismatch or contain non-finite weights.
pub(crate) fn solve_qubo(problem: &QuboProblem, budget: usize) -> Result<QuboSolution, String> {
    problem.validate()?;
    let k = problem.unary.len();
    let mut selected = vec![false; k];
    let mut marginal = problem.unary.clone();
    let mut marginal_abs: Vec<f64> = problem.unary.iter().map(|w| w.abs()).collect();
    let mut marginal_ops: Vec<usize> = vec![1; k];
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
                let approx = marginal.get(j).copied().unwrap_or(0.0);
                let err = marginal_error_bound(
                    marginal_abs.get(j).copied().unwrap_or(0.0),
                    marginal_ops.get(j).copied().unwrap_or(1),
                );
                let threshold =
                    best.map_or(MOVE_EPSILON, |(_, best_score)| best_score + MOVE_EPSILON);
                if approx + err <= threshold {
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
            apply_add(
                problem,
                &mut marginal,
                &mut marginal_abs,
                &mut marginal_ops,
                j,
            );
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
            let mut remove_gain = marginal.get(i).copied().unwrap_or(0.0);
            let mut remove_err = marginal_error_bound(
                marginal_abs.get(i).copied().unwrap_or(0.0),
                marginal_ops.get(i).copied().unwrap_or(1),
            );
            for j in 0..k {
                let is_sel_j = selected.get(j).copied().unwrap_or(true);
                let cost_j = problem.costs.get(j).copied().unwrap_or(usize::MAX);
                if is_sel_j || without_i.saturating_add(cost_j) > budget {
                    continue;
                }
                let pair_ji = problem
                    .pair
                    .get(j)
                    .and_then(|row| row.get(i))
                    .copied()
                    .unwrap_or(0.0);
                let approx_add = marginal.get(j).copied().unwrap_or(0.0) - pair_ji;
                let approx_delta = -remove_gain + approx_add;
                let add_err = marginal_error_bound(
                    marginal_abs.get(j).copied().unwrap_or(0.0) + pair_ji.abs(),
                    marginal_ops.get(j).copied().unwrap_or(1).saturating_add(1),
                );
                // The subtraction rounds too, in this estimate and in the exact value.
                let total_err = remove_err + add_err + approx_delta.abs() * 4.0 * f64::EPSILON;
                let threshold = best_swap.map_or(MOVE_EPSILON, |(_, _, bd)| bd + MOVE_EPSILON);
                if approx_delta + total_err <= threshold {
                    continue;
                }
                if remove_err > 0.0 {
                    remove_gain = marginal_gain(problem, &selected, i, None);
                    remove_err = 0.0;
                }
                let delta = -remove_gain + marginal_gain(problem, &selected, j, Some(i));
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
            apply_remove(
                problem,
                &selected,
                &mut marginal,
                &mut marginal_abs,
                &mut marginal_ops,
                i,
            );
            if let Some(slot) = selected.get_mut(j) {
                *slot = true;
            }
            apply_add(
                problem,
                &mut marginal,
                &mut marginal_abs,
                &mut marginal_ops,
                j,
            );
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
            let approx = marginal.get(i).copied().unwrap_or(0.0);
            let err = marginal_error_bound(
                marginal_abs.get(i).copied().unwrap_or(0.0),
                marginal_ops.get(i).copied().unwrap_or(1),
            );
            let threshold = best_remove.map_or(-MOVE_EPSILON, |(_, bg)| bg - MOVE_EPSILON);
            if approx - err >= threshold {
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
            apply_remove(
                problem,
                &selected,
                &mut marginal,
                &mut marginal_abs,
                &mut marginal_ops,
                i,
            );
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

/// Upper bound for the distance between an incremental marginal and its exact recomputation.
fn marginal_error_bound(abs_sum: f64, op_count: usize) -> f64 {
    abs_sum * (usize_to_f64(op_count) + 1.0) * f64::EPSILON
}

fn error_exceeds_tolerance(err: f64) -> bool {
    err > MOVE_EPSILON * 0.1
}

fn apply_add(
    problem: &QuboProblem,
    marginal: &mut [f64],
    marginal_abs: &mut [f64],
    marginal_ops: &mut [usize],
    added: usize,
) {
    for (c, ((m, m_abs), ops)) in marginal
        .iter_mut()
        .zip(marginal_abs.iter_mut())
        .zip(marginal_ops.iter_mut())
        .enumerate()
    {
        if c == added {
            continue;
        }
        let w = problem
            .pair
            .get(c)
            .and_then(|row| row.get(added))
            .copied()
            .unwrap_or(0.0);
        *m += w;
        *m_abs += w.abs();
        *ops = ops.saturating_add(1);
    }
}

fn apply_remove(
    problem: &QuboProblem,
    selected: &[bool],
    marginal: &mut [f64],
    marginal_abs: &mut [f64],
    marginal_ops: &mut [usize],
    removed: usize,
) {
    for (c, ((m, m_abs), ops)) in marginal
        .iter_mut()
        .zip(marginal_abs.iter_mut())
        .zip(marginal_ops.iter_mut())
        .enumerate()
    {
        if c == removed {
            continue;
        }
        let w = problem
            .pair
            .get(c)
            .and_then(|row| row.get(removed))
            .copied()
            .unwrap_or(0.0);
        let next_abs = *m_abs + w.abs();
        let next_ops = ops.saturating_add(1);
        if w.abs() > LARGE_WEIGHT_RECOMPUTE_THRESHOLD
            || error_exceeds_tolerance(marginal_error_bound(next_abs, next_ops))
        {
            let (exact, exact_abs, exact_ops) = recompute_marginal(problem, selected, c);
            *m = exact;
            *m_abs = exact_abs;
            *ops = exact_ops;
        } else {
            *m -= w;
            *m_abs = next_abs;
            *ops = next_ops;
        }
    }
}

fn recompute_marginal(
    problem: &QuboProblem,
    selected: &[bool],
    candidate: usize,
) -> (f64, f64, usize) {
    let unary = problem.unary.get(candidate).copied().unwrap_or(0.0);
    let mut gain = unary;
    let mut abs_sum = unary.abs();
    let mut ops = 1usize;
    let Some(row) = problem.pair.get(candidate) else {
        return (gain, abs_sum, ops);
    };
    for (other, &is_selected) in selected.iter().enumerate() {
        if is_selected && other != candidate {
            let w = row.get(other).copied().unwrap_or(0.0);
            gain += w;
            abs_sum += w.abs();
            ops = ops.saturating_add(1);
        }
    }
    (gain, abs_sum, ops)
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

    fn solve_qubo_reference(problem: &QuboProblem, budget: usize) -> Result<QuboSolution, String> {
        problem.validate()?;
        let k = problem.unary.len();
        let mut selected = vec![false; k];
        let mut used = 0usize;
        let mut swaps = 0usize;

        loop {
            loop {
                let mut best: Option<(usize, f64)> = None;
                for j in 0..k {
                    if selected[j] || used.saturating_add(problem.costs[j]) > budget {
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
                selected[j] = true;
                used = used.saturating_add(problem.costs[j]);
            }

            let mut best_swap: Option<(usize, usize, f64)> = None;
            for i in 0..k {
                if !selected[i] {
                    continue;
                }
                let without_i = used.saturating_sub(problem.costs[i]);
                let remove_gain = marginal_gain(problem, &selected, i, None);
                for j in 0..k {
                    if selected[j] || without_i.saturating_add(problem.costs[j]) > budget {
                        continue;
                    }
                    let add_gain = marginal_gain(problem, &selected, j, Some(i));
                    let delta = -remove_gain + add_gain;
                    if delta <= MOVE_EPSILON {
                        continue;
                    }
                    let improves = match best_swap {
                        None => true,
                        Some((bi, bj, bd)) => {
                            delta > bd + MOVE_EPSILON
                                || ((delta - bd).abs() <= MOVE_EPSILON && (i, j) < (bi, bj))
                        }
                    };
                    if improves {
                        best_swap = Some((i, j, delta));
                    }
                }
            }
            if let Some((i, j, _)) = best_swap {
                selected[i] = false;
                selected[j] = true;
                used = used
                    .saturating_sub(problem.costs[i])
                    .saturating_add(problem.costs[j]);
                swaps += 1;
                if swaps >= MAX_SWAPS {
                    break;
                }
                continue;
            }

            let mut best_remove: Option<(usize, f64)> = None;
            for i in 0..k {
                if !selected[i] {
                    continue;
                }
                let gain = marginal_gain(problem, &selected, i, None);
                if gain >= -MOVE_EPSILON {
                    continue;
                }
                let improves = match best_remove {
                    None => true,
                    Some((bi, bg)) => {
                        gain < bg - MOVE_EPSILON || ((gain - bg).abs() <= MOVE_EPSILON && i < bi)
                    }
                };
                if improves {
                    best_remove = Some((i, gain));
                }
            }
            if let Some((i, _)) = best_remove {
                selected[i] = false;
                used = used.saturating_sub(problem.costs[i]);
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
            objective: problem.objective(&selected),
            used_budget: used,
            swaps,
        })
    }

    #[test]
    fn incremental_solver_matches_reference_on_edge_cases_and_random_instances()
    -> Result<(), String> {
        // K = 0
        let empty = QuboProblem {
            unary: vec![],
            pair: vec![],
            costs: vec![],
        };
        assert_eq!(solve_qubo(&empty, 100)?.selected, Vec::<usize>::new());

        // K = 1, budget = 0 and budget >= cost
        let single = QuboProblem {
            unary: vec![1.5],
            pair: vec![vec![0.0]],
            costs: vec![5],
        };
        assert_eq!(solve_qubo(&single, 0)?.selected, Vec::<usize>::new());
        assert_eq!(solve_qubo(&single, 5)?.selected, vec![0]);

        // Huge duplicate penalties competing for the same slot (tests cancellation immunity)
        let clone_swap = QuboProblem {
            unary: vec![1.0, 1.0, 0.4, 0.4],
            pair: vec![
                vec![0.0, -1e9, 0.0, 0.0],
                vec![-1e9, 0.0, 0.8, 0.8],
                vec![0.0, 0.8, 0.0, 0.0],
                vec![0.0, 0.8, 0.0, 0.0],
            ],
            costs: vec![4, 4, 3, 3],
        };
        let fast = solve_qubo(&clone_swap, 10)?;
        let ref_sol = solve_qubo_reference(&clone_swap, 10)?;
        assert_eq!(fast.selected, ref_sol.selected);
        assert_eq!(fast.swaps, ref_sol.swaps);
        assert!((fast.objective - ref_sol.objective).abs() <= 1e-12);

        // Deterministic seeded pseudo-random suite covering greedy, 2-opt, clones, and removals.
        let mut seed = 0x5EED_CAFE_1234_5678_u64;
        let mut next_u64 = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            seed
        };

        for case_idx in 0..60usize {
            let k = 2 + usize::try_from(next_u64() % 35).unwrap_or(0);
            let mut unary = Vec::with_capacity(k);
            let mut costs = Vec::with_capacity(k);
            for _ in 0..k {
                let raw = i32::try_from(next_u64() % 25).unwrap_or(0) - 5;
                unary.push(f64::from(raw) * 0.25);
                costs.push(usize::try_from(next_u64() % 12).unwrap_or(0));
            }
            let mut pair = vec![vec![0.0; k]; k];
            for i in 0..k {
                for j in (i + 1)..k {
                    let roll = next_u64() % 20;
                    let w = match roll {
                        0 => -1000.0,
                        1..=3 => 0.18,
                        4..=5 => 0.35,
                        6 => -0.75,
                        _ => 0.0,
                    };
                    pair[i][j] = w;
                    pair[j][i] = w;
                }
            }
            let total_cost: usize = costs.iter().sum();
            let budget = (total_cost / 2).max(1);
            let problem = QuboProblem { unary, pair, costs };
            let got = solve_qubo(&problem, budget)?;
            let want = solve_qubo_reference(&problem, budget)?;
            assert_eq!(got.selected, want.selected, "case {case_idx} selected");
            assert_eq!(got.swaps, want.swaps, "case {case_idx} swaps");
            assert_eq!(got.used_budget, want.used_budget, "case {case_idx} budget");
            assert!(
                (got.objective - want.objective).abs() <= 1e-12,
                "case {case_idx} obj: {} vs {}",
                got.objective,
                want.objective
            );
        }
        // Regression: cancellation after removing a boundary-weight item (`-16.0`) must not
        // underestimate error or prune a tiny positive-marginal item (`1.00001e-12`).
        let cancellation_case = QuboProblem {
            unary: vec![1.00001e-12, 2.0, 1.9, 1.5],
            pair: vec![
                vec![0.0, -16.0, 0.0, 0.0],
                vec![-16.0, 0.0, 0.0, 0.0],
                vec![0.0, 0.0, 0.0, 0.8],
                vec![0.0, 0.0, 0.8, 0.0],
            ],
            costs: vec![2, 4, 4, 4],
        };
        let fast_cancel = solve_qubo(&cancellation_case, 10)?;
        let ref_cancel = solve_qubo_reference(&cancellation_case, 10)?;
        assert_eq!(fast_cancel.selected, ref_cancel.selected);
        assert_eq!(fast_cancel.swaps, ref_cancel.swaps);
        assert!((fast_cancel.objective - ref_cancel.objective).abs() <= 1e-12);

        Ok(())
    }

    #[test]
    fn incremental_solver_matches_reference_near_the_tie_tolerance() -> Result<(), String> {
        // The winner's score must be exact: an incremental score that is off by one rounding step
        // moves a later candidate across the tie tolerance.
        let mut seed = 0x0BAD_5EED_1234_5678_u64;
        // The high bits, because the low bits of this generator repeat after a few steps.
        let mut roll = |n: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            usize::try_from(seed >> 33).unwrap_or(0) % n
        };
        let mut diverged = Vec::new();
        for case_idx in 0..20_000usize {
            let k = 3 + roll(8);
            // Half of the cases have only the small weights that add up to equal scores.
            let weights = [5, 8][roll(2)];
            // Large magnitudes, where one rounding step is wider than the tolerance.
            let scale = [1.0, 1.0, 1.0, 1e4, 1e9][roll(5)];
            let unary: Vec<f64> = (0..k)
                .map(|_| {
                    let base = [1.5, 1.5, 1.5, 1.68, 1.85, -0.35][roll(6)];
                    base * scale + (usize_to_f64(roll(5)) - 2.0) * MOVE_EPSILON
                })
                .collect();
            let mut pair = vec![vec![0.0; k]; k];
            for i in 0..k {
                for j in (i + 1)..k {
                    let w =
                        [0.18, 0.18, 0.35, 0.35, 0.53, 0.0, -0.75, -1000.0][roll(weights)] * scale;
                    pair[i][j] = w;
                    pair[j][i] = w;
                }
            }
            let costs: Vec<usize> = (0..k).map(|_| 1 + roll(3)).collect();
            let budget = (costs.iter().sum::<usize>() / 2).max(1);
            let problem = QuboProblem { unary, pair, costs };
            let got = solve_qubo(&problem, budget)?;
            let want = solve_qubo_reference(&problem, budget)?;
            if got.selected != want.selected || got.swaps != want.swaps {
                diverged.push(case_idx);
            }
        }
        assert!(
            diverged.is_empty(),
            "{} of 20000 cases differ from the reference, first {:?}",
            diverged.len(),
            diverged.first()
        );
        Ok(())
    }
}
