use std::collections::HashMap;

/// Error returned by the PMI implementations.
///
/// `c_err` carries the original PMI library error code when available;
/// `kind` is a normalized `ErrorKind` useful for matching at call sites.
pub struct PmiError {
    pub(crate) c_err: i32,
    /// Normalized enum describing the kind of error.
    pub kind: ErrorKind,
}

impl PmiError {
    /// Return the PMI library error code associated with this error, if any.
    ///
    /// The value is intended for diagnostic and logging purposes; callers
    /// should match on `kind` for programmatic handling.
    pub fn c_err(&self) -> i32 {
        self.c_err
    }
}

impl std::fmt::Debug for PmiError {
    // This trait requires `fmt` with this exact signature.
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "Error {:?}, code: {}", self.kind, self.c_err)
    }
}

/// Normalized categories for PMI errors.
///
/// These mirror common PMI failure modes to make handling consistent across
/// the different backend implementations (PMI1/PMI2/PMIx).
#[derive(Debug)]
pub enum ErrorKind {
    /// The PMI library was not initialized.
    NotInitialized,
    /// Not enough buffer/memory available.
    NoBufSpaceAvailable,
    /// An invalid argument was supplied to the PMI call.
    InvalidArg,
    /// A key was invalid or not found.
    InvalidKey,
    /// The provided key length was invalid.
    InvalidKeyLength,
    /// The provided value was invalid.
    InvalidVal,
    /// The provided value length was invalid.
    InvalidValLength,
    /// A general invalid length error.
    InvalidLength,
    /// The number of arguments parsed was invalid.
    InvalidNumArgs,
    /// Generic invalid arguments.
    InvalidArgs,
    /// Failed to parse a numeric value.
    InvalidNumParsed,
    /// Invalid key/value pointer.
    InvalidKeyValP,
    /// Reported size exceeded expectations.
    InvalidSize,
    /// KVS operation failed or KVS not found.
    InvalidKVS,
    /// Operation failed with no more specific reason.
    OperationFailed,
    /// Other/unknown error.
    Other,
}

/// Internal helper trait that combines encoding/decoding helpers with the
/// public `Pmi` trait. Implemented by each backend.
pub(crate) trait EncDec: Pmi {
    fn encode(&self, val: &[u8]) -> Vec<u8> {
        let mut res = vec![0; 2 * val.len() + 1];

        let encodings = [
            '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f',
        ];

        for i in 0..val.len() {
            res[2 * i] = encodings[(val[i] & 0xf) as usize] as u8;
            res[2 * i + 1] = encodings[(val[i] >> 4) as usize] as u8;
        }

        res
    }

    fn decode(&self, val: &[u8]) -> Vec<u8> {
        let mut res = vec![0; val.len() / 2];

        let mut j = 0;
        for el in &mut res {
            if val[j] >= (b'0') && val[j] <= (b'9') {
                *el = val[j] - b'0';
            } else {
                *el = val[j] - b'a' + 10;
            }
            j += 1;

            if val[j] >= b'0' && val[j] <= b'9' {
                *el |= (val[j] - b'0') << 4;
            } else {
                *el |= ((val[j] - b'a') + 10) << 4;
            }

            j += 1;
        }

        res
    }
}

/// Public PMI abstraction used by examples and tests.
///
/// Implementations for PMI1, PMI2 and PMIx expose rank/node information,
/// simple KVS `put`/`get` operations, and collective operations such as
/// `exchange` and `barrier`.
pub trait Pmi: Sync + Send {
    /// Return this process' rank in the job (0..N-1).
    fn rank(&self) -> usize;

    /// Return the node index assigned to this rank.
    ///
    /// Node indices are contiguous in the range 0..num_nodes().
    fn node(&self) -> usize;

    /// Return the number of distinct nodes in the job.
    ///
    /// Collective with the PMI1 and PMI2 backends (a put and a fence): every rank must call it, or the callers wait
    /// in the fence for the ranks that did not. PMIx answers locally.
    fn num_nodes(&self) -> usize;

    /// Return the list of ranks that live on the given `node` index.
    ///
    /// Example:
    ///
    /// ```no_run
    /// use pmi::Pmi;
    /// let pmi = pmi::PmiBuilder::init().unwrap();
    /// let ranks = pmi.ranks_on_node(0);
    /// println!("ranks on node 0: {:?}", ranks);
    /// ```
    ///
    /// Collective with the PMI1 and PMI2 backends (a put and a fence): every rank must call it, or the callers wait
    /// in the fence for the ranks that did not. PMIx answers locally.
    fn ranks_on_node(&self, node: usize) -> Vec<usize>;

    /// Return a slice containing all ranks in the job (0..N-1).
    fn ranks(&self) -> &[usize];

    /// Return a mapping from node index to the ranks on that node.
    ///
    /// Example:
    ///
    /// ```no_run
    /// use pmi::Pmi;
    /// let pmi = pmi::PmiBuilder::init().unwrap();
    /// let map = pmi.node_map();
    /// for (n, ranks) in map {
    ///     println!("node {} -> ranks {:?}", n, ranks);
    /// }
    /// ```
    ///
    /// Collective with the PMI1 and PMI2 backends (a put and a fence): every rank must call it, or the callers wait
    /// in the fence for the ranks that did not. PMIx answers locally.
    fn node_map(&self) -> HashMap<usize, Vec<usize>>;

    /// Return the raw job id string as provided by the runtime or derived by
    /// the backend. May be empty for singleton runs.
    ///
    /// Example:
    ///
    /// ```no_run
    /// use pmi::Pmi;
    /// let pmi = pmi::PmiBuilder::init().unwrap();
    /// println!("job id string: {}", pmi.job_id_str());
    /// ```
    fn job_id_str(&self) -> String;

    /// Return a deterministic numeric job id.
    ///
    /// If the runtime provided a numeric job id string the numeric value is
    /// returned directly; otherwise a deterministic hash is returned.
    ///
    /// Example:
    ///
    /// ```no_run
    /// use pmi::Pmi;
    /// let pmi = pmi::PmiBuilder::init().unwrap();
    /// let jid = pmi.job_id();
    /// println!("numeric job id: {}", jid);
    /// ```
    fn job_id(&self) -> usize;

    /// Retrieve the value previously stored under `key` by `rank`.
    ///
    /// `len` is the expected encoded buffer length for the backend; returns
    /// the raw decoded bytes on success or a `PmiError` on failure.
    ///
    /// Example:
    ///
    /// ```no_run
    /// use pmi::Pmi;
    /// let pmi = pmi::PmiBuilder::init().unwrap();
    /// pmi.put("k", b"v").unwrap();
    /// pmi.exchange().unwrap();
    /// let v = pmi.get("k", &0usize).unwrap();
    /// assert_eq!(v, b"v");
    /// ```
    fn get(&self, key: &str, rank: &usize) -> Result<Vec<u8>, PmiError>;

    /// Store `value` under `key` for this rank.
    ///
    /// Values are encoded by the backend before insertion into the KVS.
    ///
    /// Example:
    ///
    /// ```no_run
    /// use pmi::Pmi;
    /// let pmi = pmi::PmiBuilder::init().unwrap();
    /// pmi.put("hello", b"world").unwrap();
    /// pmi.exchange().unwrap();
    /// ```
    fn put(&self, key: &str, value: &[u8]) -> Result<(), PmiError>;

    /// Make recent `put` operations visible to other ranks (backend fence).
    fn exchange(&self) -> Result<(), PmiError>;

    /// Global barrier across all ranks. `collect_data` is reserved for
    /// backends that return additional collective information; it may be
    /// ignored by some implementations.
    ///
    /// Example:
    ///
    /// ```no_run
    /// use pmi::Pmi;
    /// let pmi = pmi::PmiBuilder::init().unwrap();
    /// pmi.barrier(false).unwrap();
    /// ```
    fn barrier(&self, collect_data: bool) -> Result<(), PmiError>;
}

/// Returns `Some(usize)` when `id` contains only ASCII digits.
///
/// Useful for preferring numeric job id strings as a raw `usize` instead of
/// hashing non-numeric job id strings.
pub fn numeric_job_id(id: &str) -> Option<usize> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().all(|c| c.is_ascii_digit()) {
        return trimmed.parse::<usize>().ok();
    }
    None
}

/// A PMI backend compiled into this build.
#[cfg(any(feature = "with-pmi1", feature = "with-pmi2", feature = "with-pmix"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// PMI-1 (`with-pmi1`).
    #[cfg(feature = "with-pmi1")]
    Pmi1,
    /// PMI-2 (`with-pmi2`), the wire protocol of Slurm's `--mpi=pmi2` and Hydra.
    #[cfg(feature = "with-pmi2")]
    Pmi2,
    /// PMIx (`with-pmix`), provided by `prterun`, `srun --mpi=pmix` and Open MPI's `mpirun`.
    #[cfg(feature = "with-pmix")]
    Pmix,
}

#[cfg(any(feature = "with-pmi1", feature = "with-pmi2", feature = "with-pmix"))]
impl Backend {
    /// The backend this process' launcher provides, among those compiled in.
    ///
    /// Looks at the environment the launcher gave the process: `PMIX_RANK`
    /// means PMIx; `PMI_FD` or `PMI_RANK` (set by Slurm's `pmi2` plugin and by
    /// Hydra) means PMI-2, or PMI-1 when only that is compiled in. When the
    /// environment says nothing (a singleton, or a launcher with no PMI), the
    /// first compiled-in backend in the order PMIx, PMI-2, PMI-1 is used, which
    /// is what a build with a single backend always does.
    pub fn detect() -> Backend {
        Self::detect_with(|name| std::env::var_os(name).is_some())
    }

    /// [`Backend::detect`] with the environment lookup supplied by the caller.
    pub fn detect_with(is_set: impl Fn(&str) -> bool) -> Backend {
        #[cfg(feature = "with-pmix")]
        if is_set("PMIX_RANK") {
            return Backend::Pmix;
        }
        if is_set("PMI_FD") || is_set("PMI_RANK") {
            #[cfg(feature = "with-pmi2")]
            return Backend::Pmi2;
            #[cfg(all(feature = "with-pmi1", not(feature = "with-pmi2")))]
            return Backend::Pmi1;
        }
        Self::first_compiled()
    }

    /// A short name for messages: `PMIx`, `PMI-2` or `PMI-1`.
    pub fn name(self) -> &'static str {
        match self {
            #[cfg(feature = "with-pmi1")]
            Backend::Pmi1 => "PMI-1",
            #[cfg(feature = "with-pmi2")]
            Backend::Pmi2 => "PMI-2",
            #[cfg(feature = "with-pmix")]
            Backend::Pmix => "PMIx",
        }
    }

    /// The names of the backends compiled into this build, in the order they are tried when the environment gives no hint.
    pub fn compiled() -> Vec<&'static str> {
        #[allow(unused_mut)]
        let mut names = Vec::new();
        #[cfg(feature = "with-pmix")]
        names.push(Backend::Pmix.name());
        #[cfg(feature = "with-pmi2")]
        names.push(Backend::Pmi2.name());
        #[cfg(feature = "with-pmi1")]
        names.push(Backend::Pmi1.name());
        names
    }

    /// The first compiled-in backend in the order PMIx, PMI-2, PMI-1.
    fn first_compiled() -> Backend {
        #[cfg(feature = "with-pmix")]
        return Backend::Pmix;
        #[cfg(all(feature = "with-pmi2", not(feature = "with-pmix")))]
        return Backend::Pmi2;
        #[cfg(all(
            feature = "with-pmi1",
            not(feature = "with-pmix"),
            not(feature = "with-pmi2")
        ))]
        return Backend::Pmi1;
    }
}

/// Lets `PmiBuilder::init` hand back whichever backend was selected at run time.
impl Pmi for Box<dyn Pmi> {
    fn rank(&self) -> usize {
        (**self).rank()
    }
    fn node(&self) -> usize {
        (**self).node()
    }
    fn num_nodes(&self) -> usize {
        (**self).num_nodes()
    }
    fn ranks_on_node(&self, node: usize) -> Vec<usize> {
        (**self).ranks_on_node(node)
    }
    fn ranks(&self) -> &[usize] {
        (**self).ranks()
    }
    fn node_map(&self) -> HashMap<usize, Vec<usize>> {
        (**self).node_map()
    }
    fn job_id_str(&self) -> String {
        (**self).job_id_str()
    }
    fn job_id(&self) -> usize {
        (**self).job_id()
    }
    fn get(&self, key: &str, rank: &usize) -> Result<Vec<u8>, PmiError> {
        (**self).get(key, rank)
    }
    fn put(&self, key: &str, value: &[u8]) -> Result<(), PmiError> {
        (**self).put(key, value)
    }
    fn exchange(&self) -> Result<(), PmiError> {
        (**self).exchange()
    }
    fn barrier(&self, collect_data: bool) -> Result<(), PmiError> {
        (**self).barrier(collect_data)
    }
}

/// Builder helpers for selecting and initializing a concrete PMI backend.
///
/// Use `PmiBuilder::init()` to create the default enabled backend, or
/// `with_pmi1`/`with_pmi2`/`with_pmix` to force a specific backend.
pub struct PmiBuilder {}

impl PmiBuilder {
    /// Initialize and return the PMI backend that matches the launcher.
    ///
    /// With one of `with-pmi1`, `with-pmi2` or `with-pmix` enabled, that backend
    /// is used. With several enabled, [`Backend::detect`] picks one from the
    /// environment the launcher set up (see there), so a single binary can run
    /// under `prterun`/`srun --mpi=pmix` (PMIx) and under `srun --mpi=pmi2`.
    ///
    /// Example (runtime required; shown for documentation):
    ///
    /// ```no_run
    /// use pmi::Pmi;
    /// use pmi::PmiBuilder;
    /// let pmi = PmiBuilder::init().expect("failed to init PMI backend");
    /// println!("rank {} / {} ranks", pmi.rank(), pmi.ranks().len());
    /// pmi.put("greeting", b"hello").unwrap();
    /// pmi.exchange().unwrap();
    /// ```
    #[cfg(any(feature = "with-pmi1", feature = "with-pmi2", feature = "with-pmix"))]
    pub fn init() -> Result<impl Pmi, PmiError> {
        let pmi: Box<dyn Pmi> = match Backend::detect() {
            #[cfg(feature = "with-pmi1")]
            Backend::Pmi1 => Box::new(crate::pmi1::Pmi1::new()?),
            #[cfg(feature = "with-pmi2")]
            Backend::Pmi2 => Box::new(crate::pmi2::Pmi2::new()?),
            #[cfg(feature = "with-pmix")]
            Backend::Pmix => Box::new(crate::pmix::PmiX::new()?),
        };
        Ok(pmi)
    }

    #[cfg(feature = "with-pmi1")]
    /// Initialize and return a PMI1 backend instance when the
    /// `with-pmi1` feature is enabled.
    pub fn with_pmi1() -> Result<impl Pmi, PmiError> {
        crate::pmi1::Pmi1::new()
    }

    #[cfg(feature = "with-pmi2")]
    /// Initialize and return a PMI2 backend instance when the
    /// `with-pmi2` feature is enabled.
    pub fn with_pmi2() -> Result<impl Pmi, PmiError> {
        crate::pmi2::Pmi2::new()
    }

    #[cfg(feature = "with-pmix")]
    /// Initialize and return a PMIx backend instance when the
    /// `with-pmix` feature is enabled.
    pub fn with_pmix() -> Result<impl Pmi, PmiError> {
        crate::pmix::PmiX::new()
    }
}

// One test, one PMI session: a process opens PMI once (PMI2 cannot be initialised twice in a process, and a world is one session),
// but the tests of a crate run as threads of one process, so initialising and exchanging data must not be split over two tests.
// Needs a launcher that provides a PMI (`srun --mpi=pmi2`, `prterun`, ...); run it with one.
#[test]
fn init_and_put_get() {
    let pmi = PmiBuilder::init().unwrap();
    println!(
        "Hello world from rank : {}/{}",
        pmi.rank(),
        pmi.ranks().len()
    );
    for i in 0..50 {
        let val = pmi.rank() as u8 + i as u8;
        pmi.put(format!("put{}", i).as_str(), std::slice::from_ref(&val))
            .unwrap();
        pmi.exchange().unwrap();
        let res = pmi
            .get(
                format!("put{}", i).as_str(),
                &((pmi.rank() + 1) % pmi.ranks().len()),
            )
            .unwrap();
        assert_eq!(res[0], (i + (pmi.rank() + 1) % pmi.ranks().len()) as u8);
    }
}

#[cfg(all(test, feature = "with-pmix", feature = "with-pmi2"))]
mod backend_detection_tests {
    use super::Backend;

    fn with_env(vars: &'static [&'static str]) -> Backend {
        Backend::detect_with(|name| vars.contains(&name))
    }

    #[test]
    fn picks_the_backend_the_launcher_provides() {
        // prterun, srun --mpi=pmix, mpirun
        assert_eq!(with_env(&["PMIX_RANK"]), Backend::Pmix);
        // srun --mpi=pmi2, Hydra
        assert_eq!(with_env(&["PMI_FD", "PMI_RANK"]), Backend::Pmi2);
        assert_eq!(with_env(&["PMI_RANK"]), Backend::Pmi2);
        // both present (a PMIx launcher that also exports legacy variables): PMIx wins
        assert_eq!(with_env(&["PMIX_RANK", "PMI_RANK"]), Backend::Pmix);
    }

    #[test]
    fn without_a_hint_the_first_compiled_backend_is_used() {
        assert_eq!(with_env(&[]), Backend::Pmix);
    }
}
