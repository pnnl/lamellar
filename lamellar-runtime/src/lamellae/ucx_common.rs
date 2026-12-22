//! Code the two UCX backends (`ucx`, `ucx-basic`) share: the UCX status/error type, the PMI exchange-slot token
//! helpers and the packed-rkey buffer. The rest of their fabric layers differ (`ucx` shards its workers and
//! endpoints), so each backend keeps its own.

use std::ffi::c_void;

use lamellar_ucx_sys::*;
use tracing::trace;

pub(crate) mod error;

/// Bytes appended to the slot every PE writes in `exchange_key_pmi` / `exchange_key_alloc`: one `u64` token that the
/// on-node shared-memory backing uses to hand a same-node peer what it needs to attach (the xpmem segid; 0 = nothing).
/// A compile-time constant, so every PE uses the same slot size; zero (and no token at all) without `enable-on-node-shmem`.
pub(crate) const SLOT_TOKEN_BYTES: usize = if cfg!(feature = "enable-on-node-shmem") {
    8
} else {
    0
};

pub(crate) fn push_token(slot: &mut Vec<u8>, token: u64) {
    if SLOT_TOKEN_BYTES > 0 {
        slot.extend_from_slice(&token.to_ne_bytes());
    }
}

/// Splits a received slot (`[addr][packed rkey][token]`) into the packed rkey and the token.
pub(crate) fn split_slot(slot: &[u8]) -> (&[u8], u64) {
    if SLOT_TOKEN_BYTES > 0 {
        let (key, tok) = slot[8..].split_at(slot.len() - 8 - SLOT_TOKEN_BYTES);
        (key, u64::from_ne_bytes(tok.try_into().unwrap()))
    } else {
        (&slot[8..], 0)
    }
}

/// An owned buffer containing remote access key.
#[derive(Debug)]
pub(crate) struct RKeyBuffer {
    pub(crate) buf: *mut c_void,
    pub(crate) len: usize,
}

impl AsRef<[u8]> for RKeyBuffer {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: `buf`/`len` are the packed key `ucp_rkey_pack` returned, which stays valid until `Drop` releases it.
        unsafe { std::slice::from_raw_parts(self.buf as _, self.len as _) }
    }
}

impl Drop for RKeyBuffer {
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop RKeyBuffer");
        // SAFETY: `buf` is the packed key buffer from `ucp_rkey_pack`, released exactly once, here.
        unsafe { ucp_rkey_buffer_release(self.buf.cast()) }
        trace!(target: "drop", "end drop RKeyBuffer");
    }
}
