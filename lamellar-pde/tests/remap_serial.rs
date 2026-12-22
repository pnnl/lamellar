//! The grid layout's region map (serial): the plan of every new box out of the old boxes moves every point's value
//! to its place, between decompositions of different PE counts and shapes, exactly once.

use lamellar_pde::grid::{Boundary, BoxDecomp, Grid, GridLayout};
use lamellar_solvers::checkpoint::RegionMap;

/// The blocks of `f(lex index)` under `dec`, one per PE.
fn blocks(g: &Grid<3>, dec: &BoxDecomp<3>) -> Vec<(GridLayout<3>, Vec<u64>)> {
    (0..dec.np())
        .map(|p| {
            let lay = GridLayout::new(g, dec, p).unwrap();
            let v = (0..lay.local_len())
                .map(|k| lay.lex_index(lay.local_to_grid(k)) * 3 + 1)
                .collect();
            (lay, v)
        })
        .collect()
}

#[test]
fn grid_plans_redistribute_exactly() {
    let g = Grid::new([7, 6, 5], [0.0; 3], [1.0; 3], [Boundary::Dirichlet; 3]).unwrap();
    let decs = [
        BoxDecomp::new([2, 2, 1]),
        BoxDecomp::new([1, 2, 2]),
        BoxDecomp::new([4, 1, 1]),
        BoxDecomp::new([1, 3, 1]),
        BoxDecomp::new([2, 2, 2]),
        BoxDecomp::new([1, 1, 1]),
        BoxDecomp::new([3, 1, 1]),
    ];
    for a in &decs {
        let old = blocks(&g, a);
        let regions: Vec<Vec<u64>> = old.iter().map(|(l, _)| l.region()).collect();
        let rs: Vec<&[u64]> = regions.iter().map(|r| r.as_slice()).collect();
        for b in &decs {
            for (lay, want) in blocks(&g, b) {
                let plan = lay.plan(&rs).unwrap();
                let mut got = vec![0u64; lay.local_len()];
                let mut hits = vec![0u32; lay.local_len()];
                for p in &plan {
                    for t in 0..p.len as usize {
                        got[p.new_offset as usize + t] = old[p.old_pe].1[p.old_offset as usize + t];
                        hits[p.new_offset as usize + t] += 1;
                    }
                }
                assert!(hits.iter().all(|&h| h == 1), "{:?} from {:?}", b.pes, a.pes);
                assert_eq!(got, want, "{:?} from {:?}", b.pes, a.pes);
            }
        }
    }
}
