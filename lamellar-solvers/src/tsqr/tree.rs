//! The canonical binary reduction tree of TSQR: at every level nodes `(2k, 2k + 1)` are merged (`2k` on top) into
//! node `k` of the next level; an odd last node is carried up unchanged. Node `i` of level `l` therefore holds the
//! leaves whose index shifted right by `l` is `i`.
//!
//! Every node carries its row count `k = min(rows below it, n)`: its `n x n` R has zero rows from `k` on, and those
//! rows are not rows of `A`. Two full nodes (`k = n`) merge by the structured triangle merge. A merge with a short
//! node (a leaf or PE with fewer than `n` rows, or none) is a dense QR of the `ka + kb` real rows only, so that the
//! padding rows never enter a reflector: otherwise the thin Q of a rank-deficient matrix would put weight on rows that
//! do not exist and lose its orthogonality.

use crate::dense::MatRef;
use crate::dense::householder::{geqr2, leaf_apply_q, leaf_apply_qh, leaf_r, merge, merge_apply};
use crate::scalar::Scalar;

/// The reflectors of one merge.
#[derive(Clone, Debug)]
struct Merge<S> {
    /// structured: the bottom triangle's reflector vectors; general: the factored `(ka + kb) x n` stack
    vb: Vec<S>,
    taus: Vec<S>,
    /// `Some((ka, kb))` for a general (short-node) merge
    general: Option<(usize, usize)>,
}

/// Merge nodes `(a, ka)` (top) and `(b, kb)`: the merged R (in `a`'s storage), its row count, and the reflectors.
fn merge_nodes<S: Scalar>(
    mut a: Vec<S>,
    ka: usize,
    mut b: Vec<S>,
    kb: usize,
    n: usize,
) -> (Vec<S>, usize, Merge<S>) {
    if ka == n && kb == n {
        let taus = merge(&mut a, &mut b, n);
        return (
            a,
            n,
            Merge {
                vb: b,
                taus,
                general: None,
            },
        );
    }
    let k = ka + kb;
    let mut c = Vec::with_capacity(k * n);
    c.extend_from_slice(&a[..ka * n]);
    c.extend_from_slice(&b[..kb * n]);
    let taus = geqr2(&mut c, k, n);
    let r = leaf_r(&c, k, n);
    (
        r,
        k.min(n),
        Merge {
            vb: c,
            taus,
            general: Some((ka, kb)),
        },
    )
}

impl<S: Scalar> Merge<S> {
    /// Forward (`[top; bot] <- Q_m [top; 0]`, `bot` must be zero on entry) or adjoint (`top <- Q_m^H [top; bot]`) on
    /// a pair of `n x kk` blocks. Rows of a block at or beyond its node's row count are zero on exit.
    fn apply(&self, n: usize, top: &mut [S], bot: &mut [S], kk: usize, adjoint: bool) {
        let Some((ka, kb)) = self.general else {
            merge_apply(&self.vb, &self.taus, n, top, bot, kk, adjoint);
            return;
        };
        let k = ka + kb;
        if adjoint {
            let mut stack = Vec::with_capacity(k * kk);
            stack.extend_from_slice(&top[..ka * kk]);
            stack.extend_from_slice(&bot[..kb * kk]);
            let y = leaf_apply_qh(&self.vb, &self.taus, k, n, MatRef::raw(k, kk, &stack), kk);
            top.copy_from_slice(&y);
        } else {
            let mut out = vec![S::zero(); k * kk];
            leaf_apply_q(&self.vb, &self.taus, k, n, top, kk, &mut out);
            top.iter_mut().for_each(|x| *x = S::zero());
            bot.iter_mut().for_each(|x| *x = S::zero());
            top[..ka * kk].copy_from_slice(&out[..ka * kk]);
            bot[..kb * kk].copy_from_slice(&out[ka * kk..]);
        }
    }
}

/// The merges of a reduction (all of them, or only those a `keep` predicate selected).
#[derive(Clone, Debug)]
pub(crate) struct Tree<S> {
    /// nodes per level; `counts[0]` = leaves
    counts: Vec<usize>,
    /// `merges[l][k]` combined nodes `2k` and `2k + 1` of level `l`
    merges: Vec<Vec<Option<Merge<S>>>>,
}

/// For leaf `me` of `np`: the merge index `k` at each level (where a merge exists or not).
pub(crate) fn path_of(me: usize, np: usize) -> Vec<usize> {
    let mut path = Vec::new();
    let (mut cnt, mut l) = (np, 0usize);
    while cnt > 1 {
        path.push((me >> l) / 2);
        cnt = cnt.div_ceil(2);
        l += 1;
    }
    path
}

impl<S: Scalar> Tree<S> {
    /// Reduce `nodes` (each `n x n` upper triangular with its row count, at least one) to the root R and its row
    /// count; keep the merges for which `keep(level, k)`.
    pub(crate) fn reduce(
        nodes: Vec<(Vec<S>, usize)>,
        n: usize,
        keep: impl Fn(usize, usize) -> bool,
    ) -> (Vec<S>, usize, Self) {
        let mut counts = vec![nodes.len()];
        let mut merges = Vec::new();
        let mut cur = nodes;
        let mut l = 0usize;
        while cur.len() > 1 {
            let mut next = Vec::with_capacity(cur.len().div_ceil(2));
            let mut lev = Vec::with_capacity(cur.len() / 2);
            let mut it = cur.into_iter();
            let mut k = 0usize;
            loop {
                match (it.next(), it.next()) {
                    (Some((a, ka)), Some((b, kb))) => {
                        let (r, kr, mg) = merge_nodes(a, ka, b, kb, n);
                        lev.push(keep(l, k).then_some(mg));
                        next.push((r, kr));
                        k += 1;
                    }
                    (Some(a), None) => {
                        next.push(a);
                        break;
                    }
                    _ => break,
                }
            }
            merges.push(lev);
            counts.push(next.len());
            cur = next;
            l += 1;
        }
        let (root, kr) = cur.pop().unwrap_or_else(|| (vec![S::zero(); n * n], 0));
        (root, kr, Self { counts, merges })
    }

    /// Push the `n x kk` root matrix down to every leaf (`[top; bottom] = Q_m [X; 0]` at every merge). Needs every
    /// merge kept.
    pub(crate) fn down_all(&self, root: Vec<S>, n: usize, kk: usize) -> Vec<Vec<S>> {
        let mut mats = vec![root];
        for l in (0..self.merges.len()).rev() {
            let cnt = self.counts[l];
            let mut new = Vec::with_capacity(cnt);
            for (k, m) in mats.into_iter().enumerate() {
                if 2 * k + 1 < cnt {
                    let mut top = m;
                    let mut bot = vec![S::zero(); n * kk];
                    if let Some(Some(mg)) = self.merges[l].get(k) {
                        mg.apply(n, &mut top, &mut bot, kk, false);
                    }
                    new.push(top);
                    new.push(bot);
                } else {
                    new.push(m);
                }
            }
            mats = new;
        }
        mats
    }

    /// Reduce leaf matrices (`n x kk` each) up the tree in the adjoint direction: the root's `n x kk` matrix, the
    /// thin `Q^H` of the tree applied to the stacked leaves. Needs every merge kept.
    pub(crate) fn up_all(&self, ys: Vec<Vec<S>>, n: usize, kk: usize) -> Vec<S> {
        let mut cur = ys;
        for lev in &self.merges {
            let mut next = Vec::with_capacity(cur.len().div_ceil(2));
            let mut it = cur.into_iter();
            let mut k = 0usize;
            loop {
                match (it.next(), it.next()) {
                    (Some(mut a), Some(mut b)) => {
                        if let Some(Some(mg)) = lev.get(k) {
                            mg.apply(n, &mut a, &mut b, kk, true);
                        }
                        next.push(a);
                        k += 1;
                    }
                    (Some(a), None) => {
                        next.push(a);
                        break;
                    }
                    _ => break,
                }
            }
            cur = next;
        }
        cur.pop().unwrap_or_else(|| vec![S::zero(); n * kk])
    }

    /// Leaf `me`'s `n x n` block of the tree's thin Q (root identity), from the merges on its path.
    pub(crate) fn down_one(&self, me: usize, n: usize) -> Vec<S> {
        let mut x = vec![S::zero(); n * n];
        for i in 0..n {
            x[i * n + i] = S::one();
        }
        for l in (0..self.merges.len()).rev() {
            let idx = me >> l;
            let k = idx / 2;
            let paired = idx % 2 == 1 || idx + 1 < self.counts[l];
            if !paired {
                continue;
            }
            let mut bot = vec![S::zero(); n * n];
            if let Some(Some(mg)) = self.merges[l].get(k) {
                mg.apply(n, &mut x, &mut bot, n, false);
            }
            if idx % 2 == 1 {
                x = bot;
            }
        }
        x
    }
}
