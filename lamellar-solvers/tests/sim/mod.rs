//! Simulated PEs (threads) with the `TeamComm` contract: every all-reduce folds the contributions in PE order, and
//! [`Comm::split`] creates sub-communicators (the members' new ranks in member order).

#![allow(dead_code)]

use lamellar_solvers::comm::{Comm, CommError, ReduceOp, check_members};
use std::collections::HashMap;
use std::sync::{Arc, Barrier, Mutex};

type Subs = Mutex<HashMap<(u64, Vec<u32>), Arc<Shared>>>;

pub struct Shared {
    barrier: Barrier,
    slots: Mutex<Vec<Vec<f64>>>,
    slots_u: Mutex<Vec<Vec<u64>>>,
    subs: Subs,
}

impl Shared {
    fn new(np: usize) -> Arc<Self> {
        Arc::new(Self {
            barrier: Barrier::new(np),
            slots: Mutex::new(vec![Vec::new(); np]),
            slots_u: Mutex::new(vec![Vec::new(); np]),
            subs: Mutex::new(HashMap::new()),
        })
    }
}

pub struct SimComm {
    me: usize,
    np: usize,
    sh: Arc<Shared>,
    splits: u64,
}

impl Comm for SimComm {
    fn rank(&self) -> usize {
        self.me
    }
    fn size(&self) -> usize {
        self.np
    }
    fn allreduce_sum(&mut self, buf: &mut [f64]) -> Result<(), CommError> {
        self.sh.slots.lock().unwrap()[self.me] = buf.to_vec();
        self.sh.barrier.wait();
        {
            let s = self.sh.slots.lock().unwrap();
            let mut acc = s[0].clone();
            for p in &s[1..] {
                assert_eq!(p.len(), acc.len(), "allreduce lengths differ");
                for (a, b) in acc.iter_mut().zip(p) {
                    *a += *b;
                }
            }
            buf.copy_from_slice(&acc);
        }
        self.sh.barrier.wait();
        Ok(())
    }
    fn allreduce_u64(&mut self, buf: &mut [u64], op: ReduceOp) -> Result<(), CommError> {
        self.sh.slots_u.lock().unwrap()[self.me] = buf.to_vec();
        self.sh.barrier.wait();
        {
            let s = self.sh.slots_u.lock().unwrap();
            let mut acc = s[0].clone();
            for p in &s[1..] {
                assert_eq!(p.len(), acc.len(), "allreduce lengths differ");
                for (a, b) in acc.iter_mut().zip(p) {
                    *a = match op {
                        ReduceOp::Sum => a.wrapping_add(*b),
                        ReduceOp::Max => (*a).max(*b),
                        _ => *a | *b,
                    };
                }
            }
            buf.copy_from_slice(&acc);
        }
        self.sh.barrier.wait();
        Ok(())
    }
    fn barrier(&mut self) -> Result<(), CommError> {
        self.sh.barrier.wait();
        Ok(())
    }
    fn split(&mut self, members: &[u32]) -> Result<Option<Box<dyn Comm + Send>>, CommError> {
        check_members(members, self.np)?;
        self.splits += 1;
        let r = match members.iter().position(|&p| p as usize == self.me) {
            Some(pos) => {
                let sub = self
                    .sh
                    .subs
                    .lock()
                    .unwrap()
                    .entry((self.splits, members.to_vec()))
                    .or_insert_with(|| Shared::new(members.len()))
                    .clone();
                Some(Box::new(SimComm {
                    me: pos,
                    np: members.len(),
                    sh: sub,
                    splits: 0,
                }) as Box<dyn Comm + Send>)
            }
            None => None,
        };
        self.sh.barrier.wait();
        Ok(r)
    }
}

/// Run `f(comm)` on `np` simulated PEs; results in PE order.
pub fn sim<T: Send + 'static>(
    np: usize,
    f: impl Fn(&mut SimComm) -> T + Send + Sync + 'static,
) -> Vec<T> {
    let sh = Shared::new(np);
    let f = Arc::new(f);
    let hs: Vec<_> = (0..np)
        .map(|me| {
            let (sh, f) = (sh.clone(), f.clone());
            std::thread::Builder::new()
                .stack_size(16 << 20)
                .spawn(move || {
                    f(&mut SimComm {
                        me,
                        np,
                        sh,
                        splits: 0,
                    })
                })
                .unwrap()
        })
        .collect();
    hs.into_iter().map(|h| h.join().unwrap()).collect()
}
