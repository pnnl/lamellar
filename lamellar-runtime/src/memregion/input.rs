use std::{ops::Range, sync::Arc};

use crate::{
    LamellarTeam,
    array::{LamellarArrayRdmaInput, TeamFrom},
    lamellae::{CommAllocInner, CommSlice, Remote},
    memregion::{
        Dist, LamellarMemoryRegion, OneSidedMemoryRegion, RegisteredMemoryRegion,
        SharedMemoryRegion, SubRegion,
    },
};

#[doc(hidden)]
#[derive(Clone)]
pub enum MemregionRdmaInput<T: Remote> {
    LamellarMemRegion(LamellarMemoryRegion<T>),
    SharedMemRegion(SharedMemoryRegion<T>),
    LocalMemRegion(OneSidedMemoryRegion<T>),
    Owned(T),
    ArcVec((Arc<Vec<T>>, Range<usize>)),
}

#[derive(Clone)]
pub(crate) enum MemregionRdmaInputInner<T: Remote> {
    LamellarMemRegion(LamellarMemoryRegion<T>),
    SharedMemRegion(SharedMemoryRegion<T>),
    LocalMemRegion(OneSidedMemoryRegion<T>),
    /// Memory the runtime treats as already registered with the network (`is_registered() == true`); see
    /// [`CommSlice`] for what the creator must guarantee. Never use this for arbitrary caller memory.
    Slice(CommSlice<T>),
    /// Borrowed caller memory that is NOT registered with the network and is not owned or copied by the runtime
    /// (`is_registered() == false`), so backends that need registered sources stage it (or send it inline when
    /// small). The creator guarantees it stays valid and unmodified until the transfer completes.
    Unregistered(CommSlice<T>),
    Owned(T),
    ArcVec((Arc<Vec<T>>, Range<usize>)),
}

impl<T: Remote> From<MemregionRdmaInput<T>> for MemregionRdmaInputInner<T> {
    fn from(input: MemregionRdmaInput<T>) -> Self {
        match input {
            MemregionRdmaInput::LamellarMemRegion(mr) => {
                MemregionRdmaInputInner::LamellarMemRegion(mr)
            }
            MemregionRdmaInput::SharedMemRegion(mr) => MemregionRdmaInputInner::SharedMemRegion(mr),
            MemregionRdmaInput::LocalMemRegion(mr) => MemregionRdmaInputInner::LocalMemRegion(mr),
            MemregionRdmaInput::Owned(v) => MemregionRdmaInputInner::Owned(v),
            MemregionRdmaInput::ArcVec((v, r)) => MemregionRdmaInputInner::ArcVec((v, r)),
        }
    }
}

impl<T: Dist> From<LamellarArrayRdmaInput<T>> for MemregionRdmaInput<T> {
    fn from(input: LamellarArrayRdmaInput<T>) -> Self {
        match input {
            LamellarArrayRdmaInput::LamellarMemRegion(mr) => {
                MemregionRdmaInput::LamellarMemRegion(mr)
            }
            LamellarArrayRdmaInput::SharedMemRegion(mr) => MemregionRdmaInput::SharedMemRegion(mr),
            LamellarArrayRdmaInput::LocalMemRegion(mr) => MemregionRdmaInput::LocalMemRegion(mr),
            LamellarArrayRdmaInput::Owned(v) => MemregionRdmaInput::Owned(v),
            LamellarArrayRdmaInput::OwnedVec(v) => {
                let len = v.len();
                MemregionRdmaInput::ArcVec((Arc::new(v), 0..len))
            }
        }
    }
}

impl<T: Remote> From<LamellarMemoryRegion<T>> for MemregionRdmaInput<T> {
    fn from(mem_region: LamellarMemoryRegion<T>) -> Self {
        MemregionRdmaInput::LamellarMemRegion(mem_region)
    }
}

impl<T: Remote> From<&LamellarMemoryRegion<T>> for MemregionRdmaInput<T> {
    fn from(mem_region: &LamellarMemoryRegion<T>) -> Self {
        MemregionRdmaInput::LamellarMemRegion(mem_region.clone())
    }
}

impl<T: Remote> From<OneSidedMemoryRegion<T>> for MemregionRdmaInput<T> {
    fn from(mem_region: OneSidedMemoryRegion<T>) -> Self {
        MemregionRdmaInput::LocalMemRegion(mem_region)
    }
}
impl<T: Remote> From<&OneSidedMemoryRegion<T>> for MemregionRdmaInput<T> {
    fn from(mem_region: &OneSidedMemoryRegion<T>) -> Self {
        MemregionRdmaInput::LocalMemRegion(mem_region.clone())
    }
}

impl<T: Remote> From<SharedMemoryRegion<T>> for MemregionRdmaInput<T> {
    fn from(mem_region: SharedMemoryRegion<T>) -> Self {
        MemregionRdmaInput::SharedMemRegion(mem_region)
    }
}

impl<T: Remote> From<&SharedMemoryRegion<T>> for MemregionRdmaInput<T> {
    fn from(mem_region: &SharedMemoryRegion<T>) -> Self {
        MemregionRdmaInput::SharedMemRegion(mem_region.clone())
    }
}

impl<T: Remote> From<&[T]> for MemregionRdmaInput<T> {
    fn from(slice: &[T]) -> Self {
        MemregionRdmaInput::ArcVec((Arc::new(slice.to_vec()), 0..slice.len()))
    }
}
impl<T: Remote> From<&Vec<T>> for MemregionRdmaInput<T> {
    fn from(slice: &Vec<T>) -> Self {
        MemregionRdmaInput::ArcVec((Arc::new(slice.clone()), 0..slice.len()))
    }
}
impl<T: Remote> From<Vec<T>> for MemregionRdmaInput<T> {
    fn from(slice: Vec<T>) -> Self {
        let len = slice.len();
        MemregionRdmaInput::ArcVec((Arc::new(slice), 0..len))
    }
}

impl<T: Remote> From<&T> for MemregionRdmaInput<T> {
    fn from(slice: &T) -> Self {
        MemregionRdmaInput::Owned(*slice)
    }
}
impl<T: Remote> From<T> for MemregionRdmaInput<T> {
    fn from(val: T) -> Self {
        MemregionRdmaInput::Owned(val)
    }
}

impl<T: Remote> MemregionRdmaInputInner<T> {
    /// Borrow `len` elements of caller memory at `ptr` as an *unregistered* source (see
    /// [`MemregionRdmaInputInner::Unregistered`]).
    ///
    /// # Safety
    /// `ptr` must be valid for reads of `len` elements and stay valid and unmodified until the transfer using
    /// the returned input has completed.
    pub(crate) unsafe fn unregistered_raw(ptr: *const T, len: usize) -> Self {
        MemregionRdmaInputInner::Unregistered(CommSlice {
            inner_alloc: Arc::new(CommAllocInner::Raw(
                ptr as usize,
                len * std::mem::size_of::<T>(),
            )),
            _phantom: std::marker::PhantomData,
        })
    }

    /// Shared view of the source elements.
    ///
    /// # Safety
    /// No write to the source window (local through another handle, or RDMA from any PE) may happen while the
    /// returned slice is live. For memregion variants this is the `MemoryRegion::as_slice` contract; for the
    /// borrowed `Slice`/`Unregistered` variants it is the creator's "unmodified until the transfer completes"
    /// promise; `Owned`/`ArcVec` cannot be written through any other path and need nothing.
    pub(crate) unsafe fn as_slice(&self) -> &[T] {
        match self {
            MemregionRdmaInputInner::LamellarMemRegion(m) => {
                // SAFETY: this fn's caller guarantees no local or RDMA write to the source window while the
                // returned slice (same lifetime as this borrow) is live, which is `MemoryRegion::as_slice`'s contract.
                unsafe { m.as_slice() }
            }
            MemregionRdmaInputInner::SharedMemRegion(m) => {
                // SAFETY: this fn's caller guarantees no local or RDMA write to the source window while the
                // returned slice (same lifetime as this borrow) is live, which is `MemoryRegion::as_slice`'s contract.
                unsafe { m.as_slice() }
            }
            MemregionRdmaInputInner::LocalMemRegion(m) => {
                // SAFETY: this fn's caller guarantees no local or RDMA write to the source window while the
                // returned slice (same lifetime as this borrow) is live, which is `MemoryRegion::as_slice`'s contract.
                unsafe { m.as_slice() }
            }
            MemregionRdmaInputInner::Slice(s) | MemregionRdmaInputInner::Unregistered(s) => {
                s.as_slice()
            }
            MemregionRdmaInputInner::Owned(v) => std::slice::from_ref(v),
            MemregionRdmaInputInner::ArcVec((v, r)) => &v[r.clone()],
        }
    }

    #[cfg(any(
        feature = "enable-libfabric-safe-basic",
        feature = "enable-libfabric-basic",
        feature = "enable-libfabric",
        feature = "enable-ucx"
    ))]
    pub(crate) fn is_registered(&self) -> bool {
        match self {
            MemregionRdmaInputInner::LamellarMemRegion(_) => true,
            MemregionRdmaInputInner::SharedMemRegion(_) => true,
            MemregionRdmaInputInner::LocalMemRegion(_) => true,
            MemregionRdmaInputInner::Slice(_) => true,
            MemregionRdmaInputInner::Unregistered(_) => false,
            MemregionRdmaInputInner::Owned(_) => false,
            MemregionRdmaInputInner::ArcVec(_) => false,
        }
    }

    /// Copy of the source elements as their object bytes.
    ///
    /// # Safety
    /// As for [`Self::as_slice`]: no write to the source window may happen during the copy (it completes before
    /// this returns).
    pub(crate) unsafe fn to_bytes(&self) -> Vec<u8> {
        let byte_len = self.len() * std::mem::size_of::<T>();
        let mut bytes = Vec::with_capacity(byte_len);
        // SAFETY: `as_ptr` points at `len()` initialized elements of the source, which this fn's caller guarantees
        // nobody writes during the copy; the new Vec has capacity `byte_len` and a fresh Vec cannot overlap it.
        unsafe {
            std::ptr::copy_nonoverlapping(self.as_ptr().cast::<u8>(), bytes.as_mut_ptr(), byte_len)
        };
        // SAFETY: the copy above initialised exactly `byte_len` bytes.
        unsafe { bytes.set_len(byte_len) };
        bytes
    }

    /// Address of the first source element. Safe because it only yields an address; reading through it needs the
    /// [`Self::as_slice`] contract.
    pub(crate) fn as_ptr(&self) -> *const T {
        match self {
            MemregionRdmaInputInner::LamellarMemRegion(m) => {
                // SAFETY: only the address is taken here; reads through it are the caller's business (see the
                // `as_slice` / `to_bytes` contracts).
                unsafe { m.as_ptr() }.unwrap()
            }
            MemregionRdmaInputInner::SharedMemRegion(m) => {
                // SAFETY: only the address is taken here; reads through it are the caller's business (see the
                // `as_slice` / `to_bytes` contracts).
                unsafe { m.as_ptr() }.unwrap()
            }
            MemregionRdmaInputInner::LocalMemRegion(m) => {
                // SAFETY: only the address is taken here; reads through it are the caller's business (see the
                // `as_slice` / `to_bytes` contracts).
                unsafe { m.as_ptr() }.unwrap()
            }
            MemregionRdmaInputInner::Slice(s) | MemregionRdmaInputInner::Unregistered(s) => {
                s.as_ptr()
            }
            MemregionRdmaInputInner::Owned(v) => std::ptr::from_ref::<T>(v),
            MemregionRdmaInputInner::ArcVec((v, r)) => v[r.clone()].as_ptr(),
        }
    }

    pub(crate) fn contains(&self, addr: &usize) -> bool {
        match self {
            MemregionRdmaInputInner::LamellarMemRegion(m) => {
                // SAFETY: only the address is used, nothing is read through it.
                let start = unsafe { m.as_ptr() }.unwrap() as usize;
                let end = start + m.len() * std::mem::size_of::<T>();
                (*addr >= start) && (*addr < end)
            }
            MemregionRdmaInputInner::SharedMemRegion(m) => {
                // SAFETY: only the address is used, nothing is read through it.
                let start = unsafe { m.as_ptr() }.unwrap() as usize;
                let end = start + m.len() * std::mem::size_of::<T>();
                (*addr >= start) && (*addr < end)
            }
            MemregionRdmaInputInner::LocalMemRegion(m) => {
                // SAFETY: only the address is used, nothing is read through it.
                let start = unsafe { m.as_ptr() }.unwrap() as usize;
                let end = start + m.len() * std::mem::size_of::<T>();
                (*addr >= start) && (*addr < end)
            }
            MemregionRdmaInputInner::Slice(s) | MemregionRdmaInputInner::Unregistered(s) => {
                s.contains(addr)
            }
            MemregionRdmaInputInner::Owned(v) => std::ptr::from_ref::<T>(v) as usize == *addr,
            MemregionRdmaInputInner::ArcVec((v, r)) => {
                // `r` is a range of element indices into `v`; compare the address with the bytes that range covers
                let start = v[r.clone()].as_ptr() as usize;
                let end = start + r.len() * std::mem::size_of::<T>();
                (*addr >= start) && (*addr < end)
            }
        }
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            MemregionRdmaInputInner::LamellarMemRegion(m) => m.len(),
            MemregionRdmaInputInner::SharedMemRegion(m) => m.len(),
            MemregionRdmaInputInner::LocalMemRegion(m) => m.len(),
            MemregionRdmaInputInner::Slice(s) | MemregionRdmaInputInner::Unregistered(s) => s.len(),
            MemregionRdmaInputInner::Owned(_) => 1,
            MemregionRdmaInputInner::ArcVec((_v, r)) => r.len(),
        }
    }

    pub(crate) fn num_bytes(&self) -> usize {
        self.len() * std::mem::size_of::<T>()
    }

    pub(crate) fn sub_region<R: std::ops::RangeBounds<usize>>(&self, range: R) -> Self {
        match self {
            MemregionRdmaInputInner::LamellarMemRegion(m) => {
                MemregionRdmaInputInner::LamellarMemRegion(m.sub_region(range))
            }
            MemregionRdmaInputInner::SharedMemRegion(m) => {
                MemregionRdmaInputInner::SharedMemRegion(m.sub_region(range))
            }
            MemregionRdmaInputInner::LocalMemRegion(m) => {
                MemregionRdmaInputInner::LocalMemRegion(m.sub_region(range))
            }
            MemregionRdmaInputInner::Slice(s) => MemregionRdmaInputInner::Slice(s.sub_slice(range)),
            MemregionRdmaInputInner::Unregistered(s) => {
                MemregionRdmaInputInner::Unregistered(s.sub_slice(range))
            }
            MemregionRdmaInputInner::Owned(v) => {
                if range.start_bound() == std::ops::Bound::Included(&0)
                    && (range.end_bound() == std::ops::Bound::Included(&0)
                        || range.end_bound() == std::ops::Bound::Excluded(&1))
                {
                    MemregionRdmaInputInner::Owned(*v)
                } else {
                    panic!("range out of bounds")
                }
            }
            MemregionRdmaInputInner::ArcVec((v, r)) => {
                // `range` is relative to the current sub-range `r` (like the other variants), not to the whole vector
                let (start, len) = crate::utils::range_to_start_len(range, r.len(), "buffer");
                MemregionRdmaInputInner::ArcVec((
                    v.clone(),
                    (r.start + start)..(r.start + start + len),
                ))
            }
        }
    }
}

impl<T: Dist> From<LamellarArrayRdmaInput<T>> for MemregionRdmaInputInner<T> {
    fn from(input: LamellarArrayRdmaInput<T>) -> Self {
        match input {
            LamellarArrayRdmaInput::LamellarMemRegion(mr) => {
                MemregionRdmaInputInner::LamellarMemRegion(mr)
            }
            LamellarArrayRdmaInput::SharedMemRegion(mr) => {
                MemregionRdmaInputInner::SharedMemRegion(mr)
            }
            LamellarArrayRdmaInput::LocalMemRegion(mr) => {
                MemregionRdmaInputInner::LocalMemRegion(mr)
            }
            LamellarArrayRdmaInput::Owned(v) => MemregionRdmaInputInner::Owned(v),
            LamellarArrayRdmaInput::OwnedVec(v) => {
                let len = v.len();
                MemregionRdmaInputInner::ArcVec((Arc::new(v), 0..len))
            }
        }
    }
}

impl<T: Remote> From<LamellarMemoryRegion<T>> for MemregionRdmaInputInner<T> {
    fn from(mem_region: LamellarMemoryRegion<T>) -> Self {
        MemregionRdmaInputInner::LamellarMemRegion(mem_region)
    }
}

impl<T: Remote> From<&LamellarMemoryRegion<T>> for MemregionRdmaInputInner<T> {
    fn from(mem_region: &LamellarMemoryRegion<T>) -> Self {
        MemregionRdmaInputInner::LamellarMemRegion(mem_region.clone())
    }
}

impl<T: Remote> From<OneSidedMemoryRegion<T>> for MemregionRdmaInputInner<T> {
    fn from(mem_region: OneSidedMemoryRegion<T>) -> Self {
        MemregionRdmaInputInner::LocalMemRegion(mem_region)
    }
}

impl<T: Remote> From<SharedMemoryRegion<T>> for MemregionRdmaInputInner<T> {
    fn from(mem_region: SharedMemoryRegion<T>) -> Self {
        MemregionRdmaInputInner::SharedMemRegion(mem_region)
    }
}

impl<T: Remote> From<CommSlice<T>> for MemregionRdmaInputInner<T> {
    fn from(slice: CommSlice<T>) -> Self {
        MemregionRdmaInputInner::Slice(slice)
    }
}

impl<T: Remote> From<&[T]> for MemregionRdmaInputInner<T> {
    fn from(slice: &[T]) -> Self {
        MemregionRdmaInputInner::ArcVec((Arc::new(slice.to_vec()), 0..slice.len()))
    }
}
impl<T: Remote> From<&Vec<T>> for MemregionRdmaInputInner<T> {
    fn from(slice: &Vec<T>) -> Self {
        MemregionRdmaInputInner::ArcVec((Arc::new(slice.clone()), 0..slice.len()))
    }
}
impl<T: Remote> From<Vec<T>> for MemregionRdmaInputInner<T> {
    fn from(slice: Vec<T>) -> Self {
        let len = slice.len();
        MemregionRdmaInputInner::ArcVec((Arc::new(slice), 0..len))
    }
}

impl<T: Remote> From<&T> for MemregionRdmaInputInner<T> {
    fn from(slice: &T) -> Self {
        MemregionRdmaInputInner::Owned(*slice)
    }
}
impl<T: Remote> From<T> for MemregionRdmaInputInner<T> {
    fn from(val: T) -> Self {
        MemregionRdmaInputInner::Owned(val)
    }
}

impl<T: Remote> TeamFrom<MemregionRdmaInputInner<T>> for LamellarMemoryRegion<T> {
    fn team_from(input: MemregionRdmaInputInner<T>, team: &Arc<LamellarTeam>) -> Self {
        match input {
            MemregionRdmaInputInner::LamellarMemRegion(mr) => mr,
            MemregionRdmaInputInner::SharedMemRegion(mr) => LamellarMemoryRegion::Shared(mr),
            MemregionRdmaInputInner::LocalMemRegion(mr) => LamellarMemoryRegion::Local(mr),
            MemregionRdmaInputInner::Slice(s) | MemregionRdmaInputInner::Unregistered(s) => {
                // SAFETY: every element is written by the copy below before the region is handed out.
                let mem_region = unsafe { team.alloc_one_sided_mem_region_uninit(s.len()) };
                // SAFETY: the region was just allocated on this PE and no other reference to it exists yet.
                let dst = unsafe { mem_region.as_mut_ptr() }.unwrap();
                // SAFETY: `s` is readable for `s.len()` elements (CommSlice invariant), `dst` is a fresh allocation of
                // the same length, so they cannot overlap.
                unsafe { std::ptr::copy_nonoverlapping(s.as_ptr(), dst, s.len()) };
                mem_region.into()
            }
            MemregionRdmaInputInner::Owned(v) => {
                // SAFETY: the single element is written below before the region is handed out.
                let mem_region = unsafe { team.alloc_one_sided_mem_region_uninit(1) };
                // SAFETY: the region was just allocated on this PE and no other reference to it exists yet.
                let dst: *mut T =
                    unsafe { mem_region.as_mut_ptr() }.expect("a new one-sided region is local");
                // SAFETY: `dst` is valid and aligned for one `T`; a raw write avoids forming `&mut T` over the
                // uninitialised element.
                unsafe { dst.write(v) };
                mem_region.into()
            }
            MemregionRdmaInputInner::ArcVec((v, r)) => {
                let len = r.len();
                // SAFETY: every element is written by the copy below before the region is handed out.
                let mem_region = unsafe { team.alloc_one_sided_mem_region_uninit(len) };
                // SAFETY: the region was just allocated on this PE and no other reference to it exists yet.
                let dst = unsafe { mem_region.as_mut_ptr() }.unwrap();
                // SAFETY: `v[r]` is `len` initialised elements (indexing bounds-checks `r`), `dst` is a fresh
                // allocation of `len` elements, so they cannot overlap.
                unsafe { std::ptr::copy_nonoverlapping(v[r].as_ptr(), dst, len) };
                mem_region.into()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arc_vec(len: usize) -> MemregionRdmaInputInner<usize> {
        MemregionRdmaInputInner::ArcVec((Arc::new((0..len).collect()), 0..len))
    }

    #[test]
    fn arc_vec_sub_region_is_relative_to_the_current_range() {
        let whole = arc_vec(10);
        let outer = whole.sub_region(2..8); // elements 2..8
        assert_eq!(outer.len(), 6);
        let inner = outer.sub_region(1..3); // elements 3..5 of the whole vector
        assert_eq!(inner.len(), 2);
        // the first element of `inner` is element 3 of the vector, and its address is one element after `outer`'s start
        assert_eq!(unsafe { *inner.as_ptr() }, 3);
        assert_eq!(
            inner.as_ptr() as usize,
            outer.as_ptr() as usize + std::mem::size_of::<usize>()
        );
        // an unbounded end stops at the end of the current range, not at the end of the vector
        let tail = outer.sub_region(4..);
        assert_eq!(tail.len(), 2);
        assert_eq!(unsafe { *tail.as_ptr() }, 6);
    }

    #[test]
    #[should_panic(expected = "sub-buffer range 3..7 exceeds the buffer's length 6")]
    fn arc_vec_sub_region_past_the_current_range_panics() {
        let outer = arc_vec(10).sub_region(2..8);
        let _ = outer.sub_region(3..7);
    }

    /// ARR-5 / H-12: the hand-rolled range in this arm computed `*b + 1` unchecked, so `..=usize::MAX`
    /// wrapped to an empty range in release builds instead of being rejected.
    #[test]
    #[should_panic(expected = "end bound 18446744073709551615 is out of range")]
    fn arc_vec_sub_region_inclusive_usize_max_is_rejected() {
        let _ = arc_vec(10).sub_region(..=usize::MAX);
    }

    #[test]
    #[should_panic(expected = "range 5..2 is inverted")]
    fn arc_vec_sub_region_inverted_is_rejected() {
        let _ = arc_vec(10).sub_region(5..2);
    }

    #[test]
    fn arc_vec_contains_compares_addresses_with_the_bytes_of_the_range() {
        let whole = arc_vec(10);
        let sub = whole.sub_region(2..5);
        let start = sub.as_ptr() as usize;
        let size = std::mem::size_of::<usize>();
        assert!(sub.contains(&start));
        assert!(sub.contains(&(start + 3 * size - 1)));
        assert!(!sub.contains(&(start + 3 * size)));
        assert!(!sub.contains(&(start - 1)));
        // an index that happens to fall inside the element-index range is not an address inside the buffer
        assert!(!sub.contains(&3));
    }
}
