//! The process's one PMI session.
//!
//! The world builder opens it before any network backend starts (the placement code needs to know which PEs share the node, and only the
//! process manager can say), and every backend takes a clone of it instead of opening a session of its own. Opening PMI more than once
//! per process is not safe on every flavour (PMIx counts its initialisations, PMI2 does not), and the session that starts PMIx is the one
//! that has to finalize it: a session stored in a `static` is never dropped, so the process would exit without a finalize.
//!
//! The session is closed when the last holder drops it: the world releases its own reference at the end of its teardown, after the
//! lamellae (which hold the others) have been dropped.

use parking_lot::Mutex;
use pmi::pmi::{Pmi, PmiBuilder, PmiError};
use std::sync::Arc;

static SESSION: Mutex<Option<Arc<dyn Pmi>>> = Mutex::new(None);

/// The process's PMI session, opened on the first call.
pub(crate) fn get() -> Result<Arc<dyn Pmi>, PmiError> {
    let mut session = SESSION.lock();
    if let Some(pmi) = session.as_ref() {
        return Ok(pmi.clone());
    }
    let pmi: Arc<dyn Pmi> = Arc::new(PmiBuilder::init()?);
    *session = Some(pmi.clone());
    Ok(pmi)
}

/// Drops the world's own reference to the session. It closes once the backends that took clones have dropped theirs.
pub(crate) fn release() {
    *SESSION.lock() = None;
}
