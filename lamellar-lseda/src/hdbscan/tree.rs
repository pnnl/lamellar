//! Serial cluster extraction from a minimum spanning tree (on one PE): the single-linkage tree, the condensed tree
//! with `min_cluster_size`, excess-of-mass (EOM) selection and labels, following the published algorithm (Campello,
//! Moulavi and Sander 2013; McInnes and Healy 2017). fast_hdbscan 0.3.4 (`cluster_trees.py`) is the behavioural
//! reference for the conventions; nothing is copied from it:
//!
//! - edges are processed in increasing `(w, a, b)` order (lexicographic on the weight, then the two ends as given);
//!   each merge creates node `n + i` with the larger of the two merged node ids first;
//! - `lambda = 1 / w` (`inf` for `w = 0`, `0` for `w = inf`), stored as f32;
//! - a split with both sides at least `min_cluster_size` creates two clusters; a smaller side falls out (its points at
//!   that lambda), the larger side continues as the parent;
//! - stability `sum (lambda_p - lambda_birth) * size` over the rows of a cluster; EOM over the children of the root
//!   (the root itself is never selected: `allow_single_cluster = false`);
//! - a point's label is the nearest selected cluster above the row where it fell out, else noise (`-1`); points that
//!   fell out at `lambda = 0` (joined by a `+inf` bridge between the trees of a forest) are noise.
//!
//! A forest is made a tree first by [`bridge_forest`]: `+inf` edges between the smallest ids of consecutive trees, the
//! convention of fast_hdbscan's `bridge_forest_with_inf`.

use crate::graph::union_find::DisjointSet;

/// One MST edge for the extraction: ends (original ids) and weight.
pub type Edge = (u32, u32, f64);

/// Make a spanning forest of `n` points a spanning tree with `+inf` edges: one representative per tree (its smallest
/// id), representatives in increasing order, an edge between consecutive ones. Returns the number of trees.
pub fn bridge_forest(n: usize, edges: &mut Vec<Edge>) -> usize {
    let mut ds = DisjointSet::new(n);
    for &(a, b, _) in edges.iter() {
        ds.union(a, b);
    }
    let mut seen = vec![false; n];
    let mut reps = Vec::new();
    for i in 0..n as u32 {
        let r = ds.find(i) as usize;
        if !seen[r] {
            seen[r] = true;
            reps.push(i);
        }
    }
    for w in reps.windows(2) {
        edges.push((w[0], w[1], f64::INFINITY));
    }
    reps.len()
}

/// The single-linkage tree: row `i` merges `left` and `right` (node ids, `left > right`) at distance `dist` into
/// node `n + i` of `size` points.
#[derive(Clone, Debug, Default)]
pub struct Linkage {
    /// larger merged node id
    pub left: Vec<u32>,
    /// smaller merged node id
    pub right: Vec<u32>,
    /// merge distance
    pub dist: Vec<f64>,
    /// points in the new node
    pub size: Vec<u32>,
}

/// Sort the `n - 1` edges of a spanning tree by `(w, a, b)` and build the single-linkage tree.
pub fn linkage(n: usize, edges: &mut [Edge]) -> Linkage {
    edges.sort_by(|x, y| x.2.total_cmp(&y.2).then(x.0.cmp(&y.0)).then(x.1.cmp(&y.1)));
    let m = edges.len();
    let mut parent: Vec<u32> = (0..(n + m) as u32).collect();
    let mut size: Vec<u32> = vec![1; n + m];
    let find = |parent: &mut [u32], mut x: u32| -> u32 {
        while parent[x as usize] != x {
            let g = parent[parent[x as usize] as usize];
            parent[x as usize] = g;
            x = g;
        }
        x
    };
    let mut l = Linkage::default();
    for (i, &(a, b, w)) in edges.iter().enumerate() {
        let (ca, cb) = (find(&mut parent, a), find(&mut parent, b));
        let node = (n + i) as u32;
        let s = size[ca as usize] + size[cb as usize];
        l.left.push(ca.max(cb));
        l.right.push(ca.min(cb));
        l.dist.push(w);
        l.size.push(s);
        size[node as usize] = s;
        parent[ca as usize] = node;
        parent[cb as usize] = node;
    }
    l
}

/// The condensed tree: rows `(parent, child, lambda, child_size)`; cluster ids start at `n` (the root), children
/// below `n` are points.
#[derive(Clone, Debug, Default)]
pub struct Condensed {
    /// parent cluster
    pub parent: Vec<u32>,
    /// child cluster or point
    pub child: Vec<u32>,
    /// lambda at which the child left the parent
    pub lambda: Vec<f32>,
    /// points in the child
    pub child_size: Vec<u32>,
    /// clusters (`n .. n + n_clusters`)
    pub n_clusters: u32,
}

fn lambda_of(d: f64) -> f32 {
    if d > 0.0 {
        (1.0 / d) as f32
    } else {
        f32::INFINITY
    }
}

/// Condense the single-linkage tree of `n` points with `min_cluster_size >= 2` (top-down, breadth first from the
/// root).
pub fn condense(l: &Linkage, n: usize, min_cluster_size: usize) -> Condensed {
    let mut c = Condensed::default();
    if n == 0 || l.left.is_empty() {
        if n == 1 {
            c.n_clusters = 1;
        }
        return c;
    }
    let m = l.left.len();
    let root = (n + m - 1) as u32;
    let count = |x: u32| -> u32 {
        if (x as usize) < n {
            1
        } else {
            l.size[x as usize - n]
        }
    };
    let mcs = min_cluster_size.max(1) as u32;
    let mut relabel = vec![0u32; n + m];
    relabel[root as usize] = n as u32;
    let mut next = n as u32 + 1;
    let mut ignore = vec![false; n + m];
    // points below a node
    let points_below = |x: u32, out: &mut Vec<u32>, ignore: &mut [bool]| {
        let mut stack = vec![x];
        while let Some(y) = stack.pop() {
            if (y as usize) < n {
                out.push(y);
            } else {
                ignore[y as usize] = true;
                let i = y as usize - n;
                stack.push(l.right[i]);
                stack.push(l.left[i]);
            }
        }
    };
    let mut queue = std::collections::VecDeque::new();
    queue.push_back(root);
    let mut pts = Vec::new();
    while let Some(node) = queue.pop_front() {
        if (node as usize) < n || ignore[node as usize] {
            continue;
        }
        let i = node as usize - n;
        let (left, right) = (l.left[i], l.right[i]);
        queue.push_back(left);
        queue.push_back(right);
        let pnode = relabel[node as usize];
        let lam = lambda_of(l.dist[i]);
        let (lc, rc) = (count(left), count(right));
        let mut fall = |x: u32, c: &mut Condensed, ignore: &mut [bool]| {
            pts.clear();
            points_below(x, &mut pts, ignore);
            for &p in pts.iter() {
                c.parent.push(pnode);
                c.child.push(p);
                c.lambda.push(lam);
                c.child_size.push(1);
            }
        };
        match (lc >= mcs, rc >= mcs) {
            (true, true) => {
                for (x, s) in [(left, lc), (right, rc)] {
                    relabel[x as usize] = next;
                    c.parent.push(pnode);
                    c.child.push(next);
                    c.lambda.push(lam);
                    c.child_size.push(s);
                    next += 1;
                }
            }
            (true, false) => {
                relabel[left as usize] = pnode;
                fall(right, &mut c, &mut ignore);
            }
            (false, true) => {
                relabel[right as usize] = pnode;
                fall(left, &mut c, &mut ignore);
            }
            (false, false) => {
                fall(left, &mut c, &mut ignore);
                fall(right, &mut c, &mut ignore);
            }
        }
    }
    c.n_clusters = next - n as u32;
    c
}

/// EOM selection: the selected clusters (ids `>= n`), increasing. Stabilities are summed in f64. No recursion (the
/// cluster tree can be as deep as the number of clusters).
pub fn select_eom(c: &Condensed, n: usize) -> Vec<u32> {
    let nc = c.n_clusters as usize;
    if nc <= 1 {
        return Vec::new();
    }
    let mut score = vec![0f64; nc];
    let mut kids: Vec<Vec<u32>> = vec![Vec::new(); nc];
    for i in 0..c.parent.len() {
        let p = c.parent[i] as usize - n;
        let v = c.lambda[i] as f64 * c.child_size[i] as f64;
        if c.child_size[i] > 1 {
            let ch = c.child[i] as usize - n;
            score[ch] -= v;
            kids[p].push(c.child[i]);
        }
        score[p] += v;
    }
    // Post-order without recursion: a child's id is always larger than its parent's (clusters are numbered as they
    // are created, top-down), so decreasing ids visit every child before its parent. `best[x]` is the stability of
    // the best selection in the subtree of `x`; children are summed in row order, as a recursive pass would.
    let mut selected = vec![false; nc];
    let mut best = vec![0f64; nc];
    for x in (1..nc).rev() {
        let own = score[x].max(0.0);
        let mut sub = 0.0;
        for &k in &kids[x] {
            sub += best[k as usize - n];
        }
        if sub > own {
            best[x] = sub;
        } else {
            best[x] = own;
            selected[x] = true;
        }
    }
    // a selected cluster unselects everything below it (parents first: increasing ids)
    let mut below = vec![false; nc];
    for x in 0..nc {
        if below[x] || (x > 0 && selected[x]) {
            for &k in &kids[x] {
                below[k as usize - n] = true;
            }
        }
        if below[x] {
            selected[x] = false;
        }
    }
    (0..nc)
        .filter(|&x| selected[x])
        .map(|x| (x + n) as u32)
        .collect()
}

/// Labels of the `n` points: the index of the nearest selected cluster above the row where the point fell out (in
/// the increasing order of `selected`), `-1` for noise.
pub fn labels(c: &Condensed, selected: &[u32], n: usize) -> Vec<i32> {
    let nc = c.n_clusters as usize;
    let mut out = vec![-1i32; n];
    if nc == 0 {
        return out;
    }
    let mut lab_of = vec![-1i32; nc];
    for (k, &s) in selected.iter().enumerate() {
        lab_of[s as usize - n] = k as i32;
    }
    // nearest selected cluster at or above each cluster (rows are in breadth-first order: parents first)
    let mut up = vec![-1i32; nc];
    for i in 0..c.parent.len() {
        if c.child_size[i] > 1 {
            let ch = c.child[i] as usize - n;
            let p = c.parent[i] as usize - n;
            up[ch] = if lab_of[ch] >= 0 { lab_of[ch] } else { up[p] };
        }
    }
    for i in 0..c.parent.len() {
        if c.child_size[i] == 1 && (c.child[i] as usize) < n {
            let p = c.parent[i] as usize - n;
            if c.lambda[i] != 0.0 {
                out[c.child[i] as usize] = up[p];
            }
        }
    }
    out
}

/// Membership strengths (fast_hdbscan's `probabilities_`): for a point with label `l`, `min(lambda_p, lambda_max) /
/// lambda_max`, where `lambda_p` is the lambda of the point's row and `lambda_max` the largest lambda of a point row
/// whose parent is the selected cluster `l` itself (points that fell out of its sub-clusters do not count); `1` when
/// `lambda_max == 0` or `lambda_p` is infinite; `0` for noise. Computed in f64, stored as f32.
pub fn membership(c: &Condensed, selected: &[u32], labels: &[i32], n: usize) -> Vec<f32> {
    let mut out = vec![0f32; n];
    let nc = c.n_clusters as usize;
    if nc == 0 || selected.is_empty() {
        return out;
    }
    let mut death = vec![0f64; nc];
    for i in 0..c.parent.len() {
        if c.child_size[i] == 1 {
            let p = c.parent[i] as usize - n;
            death[p] = death[p].max(c.lambda[i] as f64);
        }
    }
    for i in 0..c.parent.len() {
        let p = c.child[i] as usize;
        if p >= n || labels[p] < 0 {
            continue;
        }
        let max_l = death[selected[labels[p] as usize] as usize - n];
        let lam = c.lambda[i] as f64;
        out[p] = if max_l == 0.0 || !lam.is_finite() {
            1.0
        } else {
            (lam.min(max_l) / max_l) as f32
        };
    }
    out
}

/// The result of [`extract`].
#[derive(Clone, Debug, Default)]
pub struct Extraction {
    /// cluster label per point, `-1` for noise
    pub labels: Vec<i32>,
    /// membership strength per point ([`membership`])
    pub probabilities: Vec<f32>,
    /// selected clusters
    pub n_clusters: usize,
    /// trees of the input forest (before [`bridge_forest`])
    pub trees: usize,
    /// rows of the condensed tree
    pub condensed_rows: usize,
}

/// The whole extraction: bridge a forest, linkage, condense, EOM, labels and membership strengths.
pub fn extract(n: usize, mut edges: Vec<Edge>, min_cluster_size: usize) -> Extraction {
    let trees = bridge_forest(n, &mut edges);
    let l = linkage(n, &mut edges);
    let c = condense(&l, n, min_cluster_size);
    let sel = select_eom(&c, n);
    let labels = labels(&c, &sel, n);
    let probabilities = membership(&c, &sel, &labels, n);
    Extraction {
        n_clusters: sel.len(),
        trees,
        condensed_rows: c.parent.len(),
        labels,
        probabilities,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two tight groups of 5 on a line, far apart, and one outlier: two clusters, the outlier is noise.
    #[test]
    fn two_groups() {
        let mut e: Vec<Edge> = Vec::new();
        for g in 0..2u32 {
            for i in 0..4u32 {
                e.push((g * 5 + i, g * 5 + i + 1, 1.0 + 0.01 * i as f64));
            }
        }
        e.push((4, 5, 100.0));
        e.push((9, 10, 500.0));
        let x = extract(11, e, 3);
        let lab = x.labels;
        assert_eq!(x.trees, 1);
        assert_eq!(x.n_clusters, 2);
        assert!(x.probabilities[..10].iter().all(|&p| p > 0.0 && p <= 1.0));
        assert_eq!(x.probabilities[10], 0.0);
        assert!(lab[..5].iter().all(|&x| x == lab[0]) && lab[0] >= 0);
        assert!(lab[5..10].iter().all(|&x| x == lab[5]) && lab[5] >= 0);
        assert_ne!(lab[0], lab[5]);
        assert_eq!(lab[10], -1);
    }

    /// A deep chain of nested clusters (each level sheds a group of 3 far out): the non-recursive EOM must not
    /// overflow and must select something.
    #[test]
    fn deep_cluster_tree() {
        let levels = 20_000u32;
        let mut e: Vec<Edge> = Vec::new();
        // spine 0..levels with decreasing merge distances; a group of 3 hangs at each spine point
        let mut next = levels;
        for i in 0..levels {
            for _ in 0..3 {
                e.push((i, next, 0.5));
                next += 1;
            }
            if i + 1 < levels {
                e.push((i, i + 1, 1000.0 - i as f64 * 0.01));
            }
        }
        let n = next as usize;
        let x = extract(n, e, 3);
        assert_eq!(x.labels.len(), n);
        assert!(x.n_clusters >= 1);
    }

    #[test]
    fn forest_is_bridged() {
        let mut e: Vec<Edge> = vec![(0, 1, 1.0), (2, 3, 1.0)];
        assert_eq!(bridge_forest(5, &mut e), 3);
        assert_eq!(e.len(), 4);
        assert!(e[2..].iter().all(|x| x.2.is_infinite()));
    }
}
