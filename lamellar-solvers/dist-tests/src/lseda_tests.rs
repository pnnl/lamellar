//! `lseda`: the collectives and the halo id fetch that lamellar-lseda uses, against serial oracles. f32 min / max
//! all-reduce (bitwise, totalOrder, including NaNs and signed zeros), the variable-length all-gather (empty
//! contributions included), and `Published::start_fetch_ids` / `wait_ids` on an even and an uneven partition, at the
//! full and at a reduced publish width, with small pieces, two fetches in flight waited for out of order, and one
//! never waited for (completed before the release barrier); the same with the row-granular `start_fetch_rows`, and
//! with one fetch of each kind in flight together.

use lamellar::LamellarTeam;
use lamellar_solvers::comm::{Comm, TeamComm};
use lamellar_solvers::dist::{Halo, HaloOpts, HaloPlan, Partition};
use lamellar_solvers_dist_tests::mix;
use std::sync::Arc;

type R = Result<(), String>;

fn e2s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

fn fval(p: usize, i: usize) -> f32 {
    let h = mix((p as u64) << 32 ^ i as u64);
    match h % 13 {
        0 => -0.0,
        1 => 0.0,
        2 => f32::INFINITY,
        3 => f32::NEG_INFINITY,
        4 => f32::from_bits(0x7fc0_0000 | (h >> 40) as u32 & 0xff),
        5 => -f32::NAN,
        _ => f32::from_bits((h >> 17) as u32 & 0x7f7f_ffff) * if h & 64 != 0 { 1.0 } else { -1.0 },
    }
}

fn words(p: usize) -> Vec<u64> {
    (0..(p * 7 + 3) % 6)
        .map(|i| mix(p as u64 * 1000 + i as u64))
        .collect()
}

/// Row `r`, element `j` of the published test vector.
fn cell(r: u64, j: usize) -> f64 {
    (r * 10 + j as u64) as f64 + 0.25
}

pub fn run(team: &Arc<LamellarTeam>, comm: &mut TeamComm) -> R {
    let (me, np) = (comm.rank(), comm.size());
    // f32 min / max
    let n = 257;
    let mut mx: Vec<f32> = (0..n).map(|i| fval(me, i)).collect();
    let mut mn = mx.clone();
    comm.allreduce_max_f32(&mut mx).map_err(e2s)?;
    comm.allreduce_min_f32(&mut mn).map_err(e2s)?;
    for i in 0..n {
        let all = (0..np).map(|p| fval(p, i));
        let omx = all
            .clone()
            .reduce(|a, b| if b.total_cmp(&a).is_gt() { b } else { a });
        let omn = all.reduce(|a, b| if b.total_cmp(&a).is_lt() { b } else { a });
        if mx[i].to_bits() != omx.map_or(0, f32::to_bits)
            || mn[i].to_bits() != omn.map_or(0, f32::to_bits)
        {
            return Err(format!(
                "f32 min/max element {i}: {} {} vs {omx:?} {omn:?}",
                mx[i], mn[i]
            ));
        }
    }
    // all-gather of different lengths
    let g = comm.allgatherv_u64(&words(me)).map_err(e2s)?;
    for p in 0..np {
        if g.part(p) != &words(p)[..] {
            return Err(format!("allgatherv part {p}"));
        }
    }
    if g.data.len() != (0..np).map(|p| words(p).len()).sum::<usize>() {
        return Err("allgatherv total".into());
    }
    // halo id fetch, even and uneven partitions
    let nr = 1003u64;
    let w: u64 = (1..=np as u64).sum();
    let mut off = vec![0u64];
    for p in 0..np as u64 {
        off.push(if p + 1 == np as u64 {
            nr
        } else {
            off[p as usize] + nr * (p + 1) / w
        });
    }
    for part in [
        Partition::equal(nr, np).map_err(e2s)?,
        Partition::from_offsets(off).map_err(e2s)?,
    ] {
        ids_case(team, &part, me)?;
    }
    Ok(())
}

fn ids_case(team: &Arc<LamellarTeam>, part: &Partition, me: usize) -> R {
    let width = 3;
    let plan = HaloPlan::build(part, me, 0, 0, |_| Vec::new()).map_err(e2s)?;
    let mut halo = Halo::<f64>::new(
        team,
        part.clone(),
        plan,
        width,
        HaloOpts::default().with_get_piece(7),
    )
    .map_err(e2s)?;
    let lr = part.range(me);
    let nr = part.n();
    // 0: element loads only, 1: row messages only, 2: one of each in flight
    for (wpub, kind) in [3usize, 2]
        .into_iter()
        .flat_map(|w| [(w, 0u8), (w, 1), (w, 2)])
    {
        let x: Vec<f64> = lr
            .clone()
            .flat_map(|r| (0..wpub).map(move |j| cell(r, j)))
            .collect();
        // two id sets (with local ids among them), and a third never waited for
        let pick = |k: u64| -> Vec<u64> {
            (0..nr)
                .filter(|&r| mix(r ^ (me as u64) << 20 ^ k).is_multiple_of(3))
                .collect()
        };
        let (a, b, c) = (pick(1), pick(2), pick(3));
        let res = halo
            .with_published_width(&x, wpub, |p| -> R {
                if p.start_fetch_ids(&[5, 3]).is_ok() || p.start_fetch_rows(&[5, 3]).is_ok() {
                    return Err("unsorted ids accepted".into());
                }
                if p.start_fetch_rows(&[nr]).is_ok() {
                    return Err("out-of-range id accepted".into());
                }
                let ta = if kind == 0 {
                    p.start_fetch_ids(&a)
                } else {
                    p.start_fetch_rows(&a)
                }
                .map_err(e2s)?;
                let tb = if kind == 1 {
                    p.start_fetch_rows(&b)
                } else {
                    p.start_fetch_ids(&b)
                }
                .map_err(e2s)?;
                let _forgotten = if kind == 0 {
                    p.start_fetch_ids(&c)
                } else {
                    p.start_fetch_rows(&c)
                }
                .map_err(e2s)?;
                for (ids, t) in [(&b, tb), (&a, ta)] {
                    let v = p.wait_ids(t).map_err(e2s)?;
                    for &r in ids.iter() {
                        let row = v.row(r).ok_or(format!("row {r} missing"))?;
                        if row.len() != wpub || (0..wpub).any(|j| row[j] != cell(r, j)) {
                            return Err(format!("width {wpub} kind {kind}: row {r} = {row:?}"));
                        }
                    }
                    if v.ids().iter().any(|r| lr.contains(r)) {
                        return Err("a local id was fetched".into());
                    }
                    for (i, &r) in v.ids().iter().enumerate() {
                        if v.remote_row(i) != v.row(r) {
                            return Err("remote_row and row disagree".into());
                        }
                    }
                }
                let e = p.fetch_ids(&[]).map_err(e2s)?;
                if !e.ids().is_empty() {
                    return Err("empty fetch".into());
                }
                let e = p.fetch_rows(&[]).map_err(e2s)?;
                if !e.ids().is_empty() {
                    return Err("empty row fetch".into());
                }
                // the blocking row fetch equals the element fetch
                let va: Vec<f64> = p.fetch_ids(&a).map_err(e2s)?.remote_rows().to_vec();
                if p.fetch_rows(&a).map_err(e2s)?.remote_rows() != &va[..] {
                    return Err("fetch_rows differs from fetch_ids".into());
                }
                Ok(())
            })
            .map_err(e2s)?;
        res?;
    }
    Ok(())
}
