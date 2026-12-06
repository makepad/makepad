//! The sparse side of the constraint solve: the split of a sketch into independent coupled
//! components, each component's normal matrix `A = J W⁻¹ Jᵀ` in compressed columns, and the
//! solve of `(A + λI) y = r` (dense Cholesky for a small component, a reverse Cuthill-McKee
//! ordered simplicial `LDLᵀ` for a large one).

use super::Jac;

/// One Jacobian row: its unknowns and derivatives.
pub(crate) type RowSlice<'a> = &'a [(usize, f64)];

/// Up to this many rows a component is factored densely.
const DENSE_ROWS: usize = 32;
/// A pivot at or below this fails the factorisation (the caller raises its damping).
const PIVOT_FLOOR: f64 = 1e-14;
const NONE: usize = usize::MAX;

/// Symmetric sparse upper-triangle matrix in CSC form for `A = J W⁻¹ Jᵀ`. Every diagonal entry is
/// stored, and each column's rows ascend.
pub(crate) struct SymCsc {
    pub n: usize,
    pub col_ptr: Vec<usize>,
    pub row_idx: Vec<usize>,
    pub values: Vec<f64>,
}

impl SymCsc {
    pub(crate) fn max_diag(&self) -> f64 {
        (0..self.n).fold(0.0, |m: f64, j| m.max(self.values[self.col_ptr[j + 1] - 1]))
    }

    /// FNV-1a over the sparsity pattern.
    fn pattern_hash(&self) -> u64 {
        let mut h: u64 = 0xcbf29ce484222325;
        for &v in self.col_ptr.iter().chain(&self.row_idx) {
            h = (h ^ v as u64).wrapping_mul(0x100000001b3);
        }
        h
    }
}

/// Connected-component partition of free variables and active rows.
pub(crate) struct Component {
    pub vars: Vec<usize>,
    pub rows: Vec<usize>,
}

/// Partitions the free variables and the rows into independent coupled components, in the order
/// of each component's first row. Fixed variables join nothing: two groups that share only fixed
/// variables stay apart, and a component's `vars` lists only its free variables. A row with fixed
/// variables only is a component of its own, with those variables.
pub(crate) fn split_components(n_vars: usize, jac: &Jac, fixed_var: &[bool]) -> Vec<Component> {
    fn root(parents: &mut [usize], mut node: usize) -> usize {
        while parents[node] != node {
            parents[node] = parents[parents[node]];
            node = parents[node];
        }
        node
    }
    let mut parents: Vec<usize> = (0..n_vars).collect();
    let m = jac.rows();
    for i in 0..m {
        let mut free = jac.row(i).iter().map(|&(var, _)| var).filter(|&var| !fixed_var[var]);
        if let Some(first) = free.next() {
            let a = root(&mut parents, first);
            for var in free {
                let b = root(&mut parents, var);
                parents[b] = a;
            }
        }
    }
    let mut slot = vec![NONE; n_vars];
    let mut out: Vec<Component> = Vec::new();
    for i in 0..m {
        match jac.row(i).iter().map(|&(var, _)| var).find(|&var| !fixed_var[var]) {
            Some(var) => {
                let r = root(&mut parents, var);
                if slot[r] == NONE {
                    slot[r] = out.len();
                    out.push(Component { vars: Vec::new(), rows: Vec::new() });
                }
                out[slot[r]].rows.push(i);
            }
            None => out.push(Component { vars: jac.row(i).iter().map(|&(var, _)| var).collect(), rows: vec![i] }),
        }
    }
    for var in 0..n_vars {
        if !fixed_var[var] {
            let r = root(&mut parents, var);
            if slot[r] != NONE {
                out[slot[r]].vars.push(var);
            }
        }
    }
    out
}

/// Forms the upper triangle of `A = J W⁻¹ Jᵀ` for the `m` rows given, by the outer products of
/// each variable's column: O(Σ dⱼ²) products for column degrees dⱼ. A variable with a zero
/// inverse weight is held and adds nothing.
pub(crate) fn form_normal_matrix(m: usize, n_vars: usize, rows: &[RowSlice], inv_w: &[f64]) -> SymCsc {
    debug_assert!(rows.len() == m && inv_w.len() == n_vars);
    // Jᵀ as (variable, row, value), grouped by variable.
    let mut by_var: Vec<(usize, usize, f64)> = Vec::with_capacity(rows.iter().map(|row| row.len()).sum());
    for (i, row) in rows.iter().enumerate() {
        for &(var, value) in row.iter() {
            if value != 0.0 && inv_w[var] != 0.0 {
                by_var.push((var, i, value));
            }
        }
    }
    by_var.sort_unstable_by_key(|&(var, i, _)| (var, i));
    let mut entries: Vec<(usize, usize, f64)> = (0..m).map(|i| (i, i, 0.0)).collect();
    let mut start = 0;
    while start < by_var.len() {
        let var = by_var[start].0;
        let mut end = start;
        while end < by_var.len() && by_var[end].0 == var {
            end += 1;
        }
        let w = inv_w[var];
        for a in start..end {
            let (_, ia, va) = by_var[a];
            for &(_, ib, vb) in &by_var[a..end] {
                entries.push((ib, ia, va * w * vb));
            }
        }
        start = end;
    }
    // Stable, so equal cells sum in the order they were made.
    entries.sort_by_key(|&(col, row, _)| (col, row));
    let mut a = SymCsc { n: m, col_ptr: vec![0; m + 1], row_idx: Vec::new(), values: Vec::new() };
    let mut last = (NONE, NONE);
    for (col, row, value) in entries {
        if (col, row) == last {
            *a.values.last_mut().unwrap() += value;
        } else {
            a.row_idx.push(row);
            a.values.push(value);
            a.col_ptr[col + 1] += 1;
            last = (col, row);
        }
    }
    for j in 0..m {
        a.col_ptr[j + 1] += a.col_ptr[j];
    }
    a
}

/// Reverse Cuthill-McKee ordering of the matrix's graph: `perm[new] = old`. Each piece of the
/// graph starts at a node of least degree and is walked breadth first, neighbours by degree.
pub(crate) fn rcm_order(a: &SymCsc) -> Vec<usize> {
    let n = a.n;
    let mut degree = vec![0usize; n];
    for j in 0..n {
        for p in a.col_ptr[j]..a.col_ptr[j + 1] {
            let i = a.row_idx[p];
            if i != j {
                degree[i] += 1;
                degree[j] += 1;
            }
        }
    }
    let mut start = vec![0usize; n + 1];
    for j in 0..n {
        start[j + 1] = start[j] + degree[j];
    }
    let mut fill = start.clone();
    let mut adjacent = vec![0usize; start[n]];
    for j in 0..n {
        for p in a.col_ptr[j]..a.col_ptr[j + 1] {
            let i = a.row_idx[p];
            if i != j {
                adjacent[fill[i]] = j;
                fill[i] += 1;
                adjacent[fill[j]] = i;
                fill[j] += 1;
            }
        }
    }
    let mut by_degree: Vec<usize> = (0..n).collect();
    by_degree.sort_by_key(|&j| degree[j]);
    let mut seen = vec![false; n];
    let mut order = Vec::with_capacity(n);
    for &seed in &by_degree {
        if seen[seed] {
            continue;
        }
        seen[seed] = true;
        let mut head = order.len();
        order.push(seed);
        while head < order.len() {
            let node = order[head];
            head += 1;
            let first = order.len();
            for &next in &adjacent[start[node]..start[node + 1]] {
                if !seen[next] {
                    seen[next] = true;
                    order.push(next);
                }
            }
            order[first..].sort_by_key(|&j| degree[j]);
        }
    }
    order.reverse();
    order
}

/// Orderings kept across the Newton iterations of one solve, by row count and sparsity hash. An
/// ordering only steers fill, so one reused for another pattern of the same size is still exact.
#[derive(Default)]
pub(crate) struct RcmCache {
    orders: Vec<(usize, u64, Vec<usize>)>,
}

impl RcmCache {
    fn order(&mut self, a: &SymCsc) -> &[usize] {
        let key = (a.n, a.pattern_hash());
        let slot = match self.orders.iter().position(|(n, hash, _)| (*n, *hash) == key) {
            Some(slot) => slot,
            None => {
                self.orders.push((key.0, key.1, rcm_order(a)));
                self.orders.len() - 1
            }
        };
        &self.orders[slot].2
    }
}

/// Solves `(A + lambda I) x = rhs` into `out`: dense Cholesky up to 32 rows, above that a
/// simplicial `LDLᵀ` of the reverse Cuthill-McKee ordered matrix, its ordering taken from
/// `cache`. Returns false on a pivot at or below 1e-14, for the caller to raise its damping.
pub(crate) fn solve_spd_shifted(a: &SymCsc, lambda: f64, rhs: &[f64], out: &mut [f64], cache: &mut RcmCache) -> bool {
    if a.n <= DENSE_ROWS {
        dense_cholesky(a, lambda, rhs, out)
    } else {
        sparse_ldl(a, cache.order(a), lambda, rhs, out)
    }
}

fn dense_cholesky(a: &SymCsc, lambda: f64, rhs: &[f64], out: &mut [f64]) -> bool {
    let m = a.n;
    // Row-major lower triangle: the entry (j, i) of the upper triangle is l[j][i] for i <= j.
    let mut l = vec![0.0; m * m];
    for j in 0..m {
        for p in a.col_ptr[j]..a.col_ptr[j + 1] {
            l[j * m + a.row_idx[p]] = a.values[p];
        }
        l[j * m + j] += lambda;
    }
    for j in 0..m {
        let mut d = l[j * m + j];
        for k in 0..j {
            d -= l[j * m + k] * l[j * m + k];
        }
        if !(d > PIVOT_FLOOR) {
            return false;
        }
        let d = d.sqrt();
        l[j * m + j] = d;
        for i in j + 1..m {
            let mut s = l[i * m + j];
            for k in 0..j {
                s -= l[i * m + k] * l[j * m + k];
            }
            l[i * m + j] = s / d;
        }
    }
    out[..m].copy_from_slice(&rhs[..m]);
    for i in 0..m {
        for k in 0..i {
            out[i] -= l[i * m + k] * out[k];
        }
        out[i] /= l[i * m + i];
    }
    for i in (0..m).rev() {
        for k in i + 1..m {
            out[i] -= l[k * m + i] * out[k];
        }
        out[i] /= l[i * m + i];
    }
    true
}

/// Up-looking simplicial `LDLᵀ` of `P A Pᵀ + lambda I` with its elimination tree: column k of the
/// factor's pattern is the tree reach of the upper triangle's column k.
fn sparse_ldl(a: &SymCsc, perm: &[usize], lambda: f64, rhs: &[f64], out: &mut [f64]) -> bool {
    let n = a.n;
    let mut inverse = vec![0usize; n];
    for (new, &old) in perm.iter().enumerate() {
        inverse[old] = new;
    }
    // The upper triangle of the permuted matrix.
    let mut cp = vec![0usize; n + 1];
    for j in 0..n {
        for p in a.col_ptr[j]..a.col_ptr[j + 1] {
            cp[inverse[j].max(inverse[a.row_idx[p]]) + 1] += 1;
        }
    }
    for j in 0..n {
        cp[j + 1] += cp[j];
    }
    let mut fill = cp.clone();
    let mut ci = vec![0usize; cp[n]];
    let mut cx = vec![0.0; cp[n]];
    for j in 0..n {
        for p in a.col_ptr[j]..a.col_ptr[j + 1] {
            let (u, v) = (inverse[j], inverse[a.row_idx[p]]);
            let slot = &mut fill[u.max(v)];
            ci[*slot] = u.min(v);
            cx[*slot] = a.values[p];
            *slot += 1;
        }
    }

    // Symbolic: the elimination tree and each factor column's entry count.
    let mut parent = vec![NONE; n];
    let mut flag = vec![NONE; n];
    let mut count = vec![0usize; n];
    for k in 0..n {
        flag[k] = k;
        for p in cp[k]..cp[k + 1] {
            let mut i = ci[p];
            while i < k && flag[i] != k {
                if parent[i] == NONE {
                    parent[i] = k;
                }
                count[i] += 1;
                flag[i] = k;
                i = parent[i];
            }
        }
    }
    let mut lp = vec![0usize; n + 1];
    for k in 0..n {
        lp[k + 1] = lp[k] + count[k];
    }

    // Numeric.
    let mut li = vec![0usize; lp[n]];
    let mut lx = vec![0.0; lp[n]];
    let mut d = vec![0.0; n];
    let mut y = vec![0.0; n];
    let mut pattern = vec![0usize; n];
    let mut filled = vec![0usize; n];
    for k in 0..n {
        let mut top = n;
        flag[k] = k;
        for p in cp[k]..cp[k + 1] {
            let mut i = ci[p];
            y[i] += cx[p];
            let mut len = 0;
            while flag[i] != k {
                pattern[len] = i;
                len += 1;
                flag[i] = k;
                i = parent[i];
            }
            while len > 0 {
                top -= 1;
                len -= 1;
                pattern[top] = pattern[len];
            }
        }
        d[k] = y[k] + lambda;
        y[k] = 0.0;
        for t in top..n {
            let i = pattern[t];
            let yi = y[i];
            y[i] = 0.0;
            let end = lp[i] + filled[i];
            for p in lp[i]..end {
                y[li[p]] -= lx[p] * yi;
            }
            let l_ki = yi / d[i];
            d[k] -= l_ki * yi;
            li[end] = k;
            lx[end] = l_ki;
            filled[i] += 1;
        }
        if !(d[k] > PIVOT_FLOOR) {
            return false;
        }
    }

    let mut x: Vec<f64> = perm.iter().map(|&old| rhs[old]).collect();
    for j in 0..n {
        for p in lp[j]..lp[j + 1] {
            x[li[p]] -= lx[p] * x[j];
        }
    }
    for j in 0..n {
        x[j] /= d[j];
    }
    for j in (0..n).rev() {
        for p in lp[j]..lp[j + 1] {
            x[j] -= lx[p] * x[li[p]];
        }
    }
    for (new, &old) in perm.iter().enumerate() {
        out[old] = x[new];
    }
    true
}
