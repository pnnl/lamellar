//! Data: loaders (`.npy`, stored `.npz` members, IDX), writers, synthetic generators seeded from global ids, a seeded
//! row permutation, and [`DistPoints`], this PE's rows of a dataset.

pub mod idx;
pub mod npy;
pub mod perm;
pub mod synth;

pub use npy::{Dtype, NpyArray, write_npy};
pub use perm::Perm;

use crate::error::{LsedaError, io_err};
use crate::graph::KnnRows;
use lamellar_solvers::layout::Partition;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;

/// This PE's rows of an `n x d` dataset: new (permuted) ids `part.range(me)`, row-major f32.
#[derive(Clone, Debug)]
pub struct DistPoints {
    /// row partition over new ids
    pub part: Partition,
    /// this PE
    pub me: usize,
    /// features per row
    pub d: usize,
    /// rows, row-major
    pub local: Vec<f32>,
    /// the permutation from original to new ids
    pub perm: Perm,
}

/// A dense input file: `.npy` (any supported dtype, n x d) or IDX unsigned bytes (n x 28 x 28 and the like).
#[derive(Clone, Debug)]
pub enum DenseFile {
    /// `.npy`
    Npy(NpyArray),
    /// IDX
    Idx(idx::IdxArray),
}

impl DenseFile {
    /// Open by extension: `.npy`, otherwise IDX.
    pub fn open(path: &Path) -> Result<Self, LsedaError> {
        if path.extension().is_some_and(|e| e == "npy") {
            Ok(DenseFile::Npy(NpyArray::open(path)?))
        } else {
            Ok(DenseFile::Idx(idx::IdxArray::open(path)?))
        }
    }

    /// Rows.
    pub fn rows(&self) -> usize {
        match self {
            DenseFile::Npy(a) => a.rows(),
            DenseFile::Idx(a) => a.rows(),
        }
    }

    /// Features per row.
    pub fn row_len(&self) -> usize {
        match self {
            DenseFile::Npy(a) => a.row_len(),
            DenseFile::Idx(a) => a.row_len(),
        }
    }

    /// Original rows `ids` as f32.
    pub fn read_rows_f32(&self, ids: &[u64]) -> Result<Vec<f32>, LsedaError> {
        match self {
            DenseFile::Npy(a) => a.read_rows_f32(ids),
            DenseFile::Idx(a) => a.read_rows_f32(ids),
        }
    }
}

impl DistPoints {
    /// Load this PE's rows of `file` under the equal partition of the new ids.
    pub fn load(file: &DenseFile, np: usize, me: usize, perm: Perm) -> Result<Self, LsedaError> {
        let n = file.rows() as u64;
        if perm.n() != n {
            return Err(LsedaError::InvalidArgument(
                "permutation size differs from the data".into(),
            ));
        }
        let part = Partition::equal(n, np)?;
        let ids: Vec<u64> = part.range(me).map(|j| perm.invert(j)).collect();
        let local = file.read_rows_f32(&ids)?;
        Ok(Self {
            part,
            me,
            d: file.row_len(),
            local,
            perm,
        })
    }

    /// Rows held here.
    pub fn local_rows(&self) -> usize {
        self.local.len() / self.d.max(1)
    }
}

/// SHA-256 of a file, hex.
pub fn sha256_file(path: &Path) -> Result<String, LsedaError> {
    let mut f = std::fs::File::open(path).map_err(|e| io_err(path, e))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 22];
    loop {
        let k = f.read(&mut buf).map_err(|e| io_err(path, e))?;
        if k == 0 {
            break;
        }
        h.update(&buf[..k]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// This PE's rows of a kNN graph stored as `.npz` members `indices` (n x k, int32 or int64, original ids, `-1` for
/// missing) and `dists` (n x k, f32): the rows of new ids `part.range(me)`, with neighbour ids mapped to new ids.
pub fn load_knn_rows(
    path: &Path,
    part: &Partition,
    me: usize,
    perm: &Perm,
) -> Result<KnnRows, LsedaError> {
    let ia = NpyArray::open_npz(path, "indices")?;
    let da = NpyArray::open_npz(path, "dists")?;
    if ia.shape != da.shape || ia.shape.len() != 2 || ia.rows() as u64 != part.n() {
        return Err(LsedaError::Format(format!(
            "{}: indices {:?}, dists {:?}, partition n {}",
            path.display(),
            ia.shape,
            da.shape,
            part.n()
        )));
    }
    let rows = part.range(me);
    let ids: Vec<u64> = rows.clone().map(|j| perm.invert(j)).collect();
    let mut indices = ia.read_rows_i64(&ids)?;
    for j in indices.iter_mut() {
        if *j >= 0 {
            *j = perm.apply(*j as u64) as i64;
        }
    }
    let dists = da.read_rows_f32(&ids)?;
    Ok(KnnRows {
        rows,
        k: ia.row_len(),
        indices,
        dists,
    })
}
