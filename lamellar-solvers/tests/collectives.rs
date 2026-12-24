//! The provided collectives of `Comm` (f32 min / max all-reduce, variable-length all-gather) on simulated PEs,
//! against serial oracles.

mod sim;

use lamellar_solvers::comm::Comm;
use sim::sim;

fn val(p: usize, i: usize) -> f32 {
    // a mix of signs, zeros of both signs, infinities and NaNs, different on every PE
    match (p * 7 + i * 3) % 11 {
        0 => -0.0,
        1 => 0.0,
        2 => f32::INFINITY,
        3 => f32::NEG_INFINITY,
        4 if i.is_multiple_of(5) => f32::NAN,
        5 if i.is_multiple_of(7) => -f32::NAN,
        k => {
            (k as f32 - 5.5)
                * (1.0 + p as f32 / 8.0)
                * if i.is_multiple_of(2) { 1.0 } else { -1e-30 }
        }
    }
}

#[test]
fn f32_min_max_match_the_fold() {
    for np in [1, 2, 3, 5, 8] {
        let n = 41;
        let out = sim(np, move |c| {
            let me = c.rank();
            let mut mx: Vec<f32> = (0..n).map(|i| val(me, i)).collect();
            let mut mn = mx.clone();
            c.allreduce_max_f32(&mut mx).unwrap();
            c.allreduce_min_f32(&mut mn).unwrap();
            (mx, mn)
        });
        for i in 0..n {
            let all: Vec<f32> = (0..np).map(|p| val(p, i)).collect();
            let mx = all
                .iter()
                .copied()
                .reduce(|a, b| if b.total_cmp(&a).is_gt() { b } else { a });
            let mn = all
                .iter()
                .copied()
                .reduce(|a, b| if b.total_cmp(&a).is_lt() { b } else { a });
            for (p, (gmx, gmn)) in out.iter().enumerate() {
                assert_eq!(
                    gmx[i].to_bits(),
                    mx.unwrap().to_bits(),
                    "np {np} pe {p} max {i}"
                );
                assert_eq!(
                    gmn[i].to_bits(),
                    mn.unwrap().to_bits(),
                    "np {np} pe {p} min {i}"
                );
            }
        }
    }
}

#[test]
fn allgatherv_matches_the_concatenation() {
    for np in [1, 2, 3, 6] {
        let words = |p: usize| -> Vec<u64> {
            (0..(p * 5 + 2) % 4)
                .map(|i| {
                    (p as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (i as u64) ^ (u64::MAX << 60)
                })
                .collect()
        };
        let out = sim(np, move |c| c.allgatherv_u64(&words(c.rank())).unwrap());
        let mut data = Vec::new();
        let mut offsets = vec![0];
        for p in 0..np {
            data.extend(words(p));
            offsets.push(data.len());
        }
        for g in &out {
            assert_eq!(g.data, data);
            assert_eq!(g.offsets, offsets);
            for p in 0..np {
                assert_eq!(g.part(p), &words(p)[..]);
            }
        }
    }
    // every PE empty
    let out = sim(3, |c| c.allgatherv_u64(&[]).unwrap());
    assert!(
        out.iter()
            .all(|g| g.data.is_empty() && g.offsets == vec![0, 0, 0, 0])
    );
}
