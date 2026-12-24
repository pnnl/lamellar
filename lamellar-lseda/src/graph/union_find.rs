//! Union-find: a serial disjoint-set forest ([`DisjointSet`], used by the HDBSCAN extraction and the serial MST
//! oracle) and, with the feature `lamellar`, distributed pointer jumping ([`jump_to_roots`]) over a vector of parent
//! ids distributed by rows (the hooking step of [`super::boruvka`]).

/// A per-set value carried by [`DisjointSet`] and combined when two sets merge (prototype, not a settled interface:
/// for example a cluster's parity, boundary contact and size in union-find decoding). `merge` should be commutative
/// and associative, so that the value of a set depends only on its members, not on the order of the unions; the
/// union-by-size choice of the root never looks at the payload. `()` is the zero-cost default.
pub trait SetPayload: Clone {
    /// The value of the union of two disjoint sets.
    fn merge(a: Self, b: Self) -> Self;
}

impl SetPayload for () {
    #[inline]
    fn merge(_: (), _: ()) {}
}

/// A disjoint-set forest over `0..n` (path halving, union by size, ties to the smaller root id, so the roots are a
/// function of the sequence of unions only), optionally with a [`SetPayload`] per set.
#[derive(Clone, Debug)]
pub struct DisjointSet<P: SetPayload = ()> {
    parent: Vec<u32>,
    size: Vec<u32>,
    payload: Vec<P>,
}

impl DisjointSet<()> {
    /// `n` singletons (`n <= u32::MAX`).
    pub fn new(n: usize) -> Self {
        Self::with_payload(vec![(); n])
    }
}

impl<P: SetPayload> DisjointSet<P> {
    /// One singleton per payload value (`payload.len() <= u32::MAX`).
    pub fn with_payload(payload: Vec<P>) -> Self {
        let n = payload.len();
        Self {
            parent: (0..n as u32).collect(),
            size: vec![1; n],
            payload,
        }
    }

    /// The root of `x`'s set.
    #[inline]
    pub fn find(&mut self, mut x: u32) -> u32 {
        while self.parent[x as usize] != x {
            let g = self.parent[self.parent[x as usize] as usize];
            self.parent[x as usize] = g;
            x = g;
        }
        x
    }

    /// Merge the sets of `a` and `b` (and their payloads, the surviving root's first); `false` if they were already
    /// one set.
    pub fn union(&mut self, a: u32, b: u32) -> bool {
        let (mut ra, mut rb) = (self.find(a), self.find(b));
        if ra == rb {
            return false;
        }
        let (sa, sb) = (self.size[ra as usize], self.size[rb as usize]);
        if sa < sb || (sa == sb && rb < ra) {
            std::mem::swap(&mut ra, &mut rb);
        }
        self.parent[rb as usize] = ra;
        self.size[ra as usize] = sa + sb;
        if std::mem::size_of::<P>() > 0 {
            let pa = self.payload[ra as usize].clone();
            let pb = self.payload[rb as usize].clone();
            self.payload[ra as usize] = P::merge(pa, pb);
        }
        true
    }

    /// Size of `x`'s set.
    pub fn set_size(&mut self, x: u32) -> u32 {
        let r = self.find(x);
        self.size[r as usize]
    }

    /// The payload of `x`'s set.
    pub fn payload(&mut self, x: u32) -> &P {
        let r = self.find(x);
        &self.payload[r as usize]
    }
}

#[cfg(test)]
mod payload_tests {
    use super::*;

    /// Parity and size of a cluster, as in union-find decoding.
    #[derive(Clone, Debug, PartialEq)]
    struct Cluster {
        odd: bool,
        n: u32,
    }

    impl SetPayload for Cluster {
        fn merge(a: Self, b: Self) -> Self {
            Cluster {
                odd: a.odd ^ b.odd,
                n: a.n + b.n,
            }
        }
    }

    #[test]
    fn payload_follows_unions_and_roots_do_not_depend_on_it() {
        let marks = [true, false, true, true, false, false];
        let mut d =
            DisjointSet::with_payload(marks.iter().map(|&o| Cluster { odd: o, n: 1 }).collect());
        let mut plain = DisjointSet::new(6);
        for (a, b) in [(0, 1), (2, 3), (1, 3), (4, 5)] {
            assert_eq!(d.union(a, b), plain.union(a, b));
        }
        for x in 0..6 {
            assert_eq!(d.find(x), plain.find(x));
        }
        assert_eq!(d.payload(0), &Cluster { odd: true, n: 4 });
        assert_eq!(d.payload(5), &Cluster { odd: false, n: 2 });
    }
}

#[cfg(feature = "lamellar")]
pub use dist::jump_to_roots;

#[cfg(feature = "lamellar")]
mod dist {
    use crate::error::LsedaError;
    use lamellar_solvers::comm::{Comm, ReduceOp};
    use lamellar_solvers::dist::Halo;

    /// **Collective.** Pointer jumping: `par` holds, for each row of this PE (global id `lo + i`), the global id of
    /// its parent (`lo + i` itself for a root). The parent links must form a forest. Repeats `par[v] <-
    /// par[par[v]]` (one publication of `par` and one row-granular id fetch per round, through `halo`, which must
    /// have width 1 and this PE's rows) until no PE changes a link; afterwards every `par[v]` is the root of `v`'s
    /// tree. Returns the number of rounds. Bitwise deterministic (each round reads the previous round's snapshot).
    pub fn jump_to_roots<C: Comm + ?Sized>(
        halo: &mut Halo<u64>,
        comm: &mut C,
        par: &mut [u64],
    ) -> Result<u32, LsedaError> {
        let de = |e: lamellar_solvers::dist::DistError| LsedaError::Comm(format!("halo: {e:?}"));
        let lo = halo.local_rows().start;
        let mut rounds = 0u32;
        let mut ids: Vec<u64> = Vec::new();
        loop {
            ids.clear();
            ids.extend(
                par.iter()
                    .enumerate()
                    .filter(|&(i, &p)| p != lo + i as u64)
                    .map(|(_, &p)| p),
            );
            ids.sort_unstable();
            ids.dedup();
            let snap = par.to_vec();
            let changed = halo
                .with_published(&snap, |p| -> Result<u64, LsedaError> {
                    let v = p.fetch_rows(&ids).map_err(de)?;
                    let mut changed = 0u64;
                    for (i, x) in par.iter_mut().enumerate() {
                        if *x == lo + i as u64 {
                            continue;
                        }
                        let g = v
                            .row(*x)
                            .ok_or_else(|| LsedaError::Comm(format!("parent {x} not fetched")))?[0];
                        if g != *x {
                            *x = g;
                            changed += 1;
                        }
                    }
                    Ok(changed)
                })
                .map_err(de)??;
            rounds += 1;
            let mut c = [changed];
            comm.allreduce_u64(&mut c, ReduceOp::Sum)?;
            if c[0] == 0 {
                return Ok(rounds);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::DisjointSet;

    #[test]
    fn disjoint_set() {
        let mut d = DisjointSet::new(6);
        assert!(d.union(0, 1));
        assert!(d.union(2, 3));
        assert!(!d.union(1, 0));
        assert!(d.union(1, 3));
        assert_eq!(d.find(3), d.find(0));
        assert_eq!(d.set_size(2), 4);
        assert_ne!(d.find(4), d.find(5));
    }
}
