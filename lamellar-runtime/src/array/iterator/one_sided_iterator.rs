//! One-sided (i.e. serial, not parallel) iteration of a LamellarArray on a single PE
//!
//! This module provides serial iteration of an entire LamellarArray on the calling PE.
//! The resulting OneSidedIterator can be converted in to standard Iterator, to allow
//! using all the functionality and capabilities those provide.
//!
//! These iterators will automatically transfer data in from Remote PEs as needed
//!
//! # Examples
//!
//! Examples can be found under [lamellar-runtime/examples/array_examples/](https://github.com/pnnl/lamellar/tree/master/lamellar-runtime/examples/array_examples)
mod chunks;
use chunks::*;

mod skip;
use skip::*;

mod step_by;
use step_by::*;

mod zip;
use tracing::trace;
use zip::*;

//TODO: further test the buffered iter
// mod buffered;
// use buffered::*;

use crate::LamellarTask;
use crate::array::LamellarArray;
use crate::array::rdma::private::Sealed;
use crate::memregion::Dist;
use crate::warnings::RuntimeWarning;
use futures_util::Stream;
use pin_project::pin_project;
use std::pin::Pin;
use std::task::{Context, Poll};

//TODO: Think about an active message based method for transfering data that performs data reducing iterators before sending
// i.e. for something like step_by(N) we know that only every N elements actually needs to get sent...
pub(crate) mod private {
    use crate::array::rdma::private::LamellarRdmaGet;
    use crate::memregion::Dist;
    use crate::{LamellarArray, LamellarEnv};
    use std::pin::Pin;
    use std::task::{Context, Poll};
    pub trait OneSidedIteratorInner {
        /// The type of item this distributed iterator produces
        type Item: Send;

        /// The underlying element type of the Array this iterator belongs to
        type ElemType: Dist + 'static;

        /// The original array that created this iterator
        type Array: LamellarRdmaGet<Self::ElemType>
            + LamellarArray<Self::ElemType>
            + LamellarEnv
            + Send;

        fn init(&mut self);
        /// Return the next element in the iterator, otherwise return None
        fn next(&mut self) -> Option<Self::Item>;

        fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>>;

        /// advance the internal iterator location by count elements
        fn advance_index(&mut self, count: usize);

        fn advance_index_pin(self: Pin<&mut Self>, count: usize);

        /// Where the elements this iterator yields next sit in `array()`, before it is started (`init`): the index of
        /// the next one and the distance between consecutive ones. `chunks` fetches each chunk with one `get_buffer`
        /// from this, instead of from index 0 with stride 1 (ARR-SKCH1).
        fn elem_layout(&self) -> (usize, usize);

        /// Return the original array this distributed iterator belongs too
        fn array(&self) -> Self::Array;

        /// The size of the returned Item
        fn item_size(&self) -> usize {
            std::mem::size_of::<Self::Item>()
        }
    }
}
/// An interface for dealing with one sided iterators of LamellarArrays
///
/// The functions in this trait are available on all [one-sided iterators](crate::array::iterator::one_sided_iterator)
/// (which run over the data of a distributed array on a single PE).  Typically
/// the provided iterator functions are optimized versions of the standard Iterator equivalents to reduce data movement associated with handling distributed arrays
///
/// Additonaly functionality can be found by converting these iterators into Standard Iterators (with potential loss in data movement optimizations)
///
/// Note that currently One Sided Iterators will iterate over the distributed array serially, we are planning a parallel version in a future release.
pub trait OneSidedIterator: private::OneSidedIteratorInner {
    // /// Buffer (fetch/get) the next element in the array into the provided memory region (transferring data from a remote PE if necessary)
    // fn buffered_next(
    //     &mut self,
    //     mem_region: OneSidedMemoryRegion<u8>,
    // ) -> Option<Pin<Box<Future<()>>>>;

    // /// return the first `Self::Item` from a `u8` buffer
    // fn from_mem_region(&self, mem_region: OneSidedMemoryRegion<u8>) -> Option<Self::Item>;

    /// Split an iterator into fixed-sized chunks
    ///
    /// Returns an iterator that returns OneSidedMemoryRegions of the chunked array.
    /// If the number of elements is not evenly divisible by `size`, the last chunk may be shorter than `size`
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = LocalLockArray::<usize>::new(&world,24,Distribution::Block).block();
    /// let my_pe = world.my_pe();
    /// array.dist_iter_mut().for_each(move|e| *e = my_pe).block(); //initialize array using a distributed iterator
    /// if my_pe == 0 {
    ///     for chunk in array.onesided_iter().chunks(5).into_iter() { //convert into a standard Iterator
    ///         // SAFETY: chunk is safe in self instance because self will be the only handle to the memory region,
    ///         // and the runtime has verified that data is already placed in it
    ///         println!("PE: {my_pe} chunk: {:?}",unsafe {chunk.as_slice()});
    ///     }
    /// }
    /// ```
    /// Output on a 4 PE execution
    ///```text
    /// PE: 0 chunk: [0, 0, 0, 0, 0]
    /// PE: 0 chunk: [0, 1, 1, 1, 1]
    /// PE: 0 chunk: [1, 1, 2, 2, 2]
    /// PE: 0 chunk: [2, 2, 2, 3, 3]
    /// PE: 0 chunk: [3, 3, 3, 3]
    ///```
    fn chunks(self, chunk_size: usize) -> Chunks<Self>
    where
        Self: Sized + Send,
    {
        Chunks::new(self, chunk_size)
    }

    /// An iterator that skips the first `n` elements
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = LocalLockArray::<usize>::new(&world,8,Distribution::Block).block();
    /// let my_pe = world.my_pe();
    /// array.dist_iter_mut().for_each(move|e| *e = my_pe).block(); //initialize array using a distributed iterator
    /// if my_pe == 0 {
    ///     for elem in array.onesided_iter().skip(3).into_iter() {  //convert into a standard Iterator
    ///         println!("PE: {my_pe} elem: {elem}");
    ///     }
    /// }
    /// ```
    /// Output on a 4 PE execution
    ///```text
    /// PE: 0 elem: 1
    /// PE: 0 elem: 2
    /// PE: 0 elem: 2
    /// PE: 0 elem: 3
    /// PE: 0 elem: 3
    ///```
    fn skip(self, count: usize) -> Skip<Self>
    where
        Self: Sized + Send,
    {
        Skip::new(self, count)
    }

    /// An iterator that steps by `step_size` elements
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = LocalLockArray::<usize>::new(&world,8,Distribution::Block).block();
    /// let my_pe = world.my_pe();
    /// array.dist_iter_mut().for_each(move|e| *e = my_pe).block(); //initialize array using a distributed iterator
    /// if my_pe == 0 {
    ///     for elem in array.onesided_iter().step_by(3).into_iter() { //convert into a standard Iterator
    ///         println!("PE: {my_pe} elem: {elem}");
    ///     }
    /// }
    ///```
    /// Output on a 4 PE execution
    ///```text
    /// PE: 0 elem: 0
    /// PE: 0 elem: 1
    /// PE: 0 elem: 3
    ///```
    fn step_by(self, step_size: usize) -> StepBy<Self>
    where
        Self: Sized + Send,
    {
        StepBy::new(self, step_size)
    }

    /// Iterates over tuples `(A,B)` where the `A` items are from this iterator and the `B` items are from the iter in the argument.
    /// If the two iterators are of unequal length, the returned iterator will be equal in length to the shorter of the two.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let array_A = LocalLockArray::<usize>::new(&world,8,Distribution::Block).block();
    /// let array_B: LocalLockArray<usize> = LocalLockArray::new(&world,12,Distribution::Block).block();
    /// let my_pe = world.my_pe();
    /// //initialize arrays using a distributed iterator
    /// let _ = array_A.dist_iter_mut().for_each(move|e| *e = my_pe).spawn();
    /// let _ = array_B.dist_iter_mut().enumerate().for_each(move|(i,elem)| *elem = i).spawn();
    /// world.wait_all(); // instead of waiting on both arrays in separate calls, just wait for all tasks at the world level
    ///
    /// if my_pe == 0 {
    ///     for (elemA,elemB) in array_A.onesided_iter().zip(array_B.onesided_iter()).into_iter() { //convert into a standard Iterator
    ///         println!("PE: {my_pe} A: {elemA} B: {elemB}");
    ///     }
    /// }
    /// ```
    /// Output on a 4 PE execution
    ///```text
    /// PE: 0 A: 0 B: 0
    /// PE: 0 A: 0 B: 1
    /// PE: 0 A: 1 B: 2
    /// PE: 0 A: 1 B: 3
    /// PE: 0 A: 2 B: 4
    /// PE: 0 A: 2 B: 5
    /// PE: 0 A: 3 B: 6
    /// PE: 0 A: 3 B: 7
    ///```
    fn zip<I>(self, iter: I) -> Zip<Self, I>
    where
        Self: Sized + Send,
        I: OneSidedIterator + Sized + Send,
    {
        Zip::new(self, iter)
    }

    // fn buffered(self, buf_size: usize) -> Buffered<Self>
    // where
    //     Self: Sized + Send,
    // {
    //     Buffered::new(self, buf_size)
    // }

    /// Convert a one-sided iterator into a standard Rust [Iterator], enabling one to use any of the functions available on `Iterator`s
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = LocalLockArray::<usize>::new(&world,8,Distribution::Block).block();
    /// let my_pe = world.my_pe();
    /// array.dist_iter_mut().for_each(move|e| *e = my_pe).block(); //initialize array using a distributed iterator
    /// if my_pe == 0 {
    ///     let sum = array.onesided_iter().into_iter().take(4).map(|elem| elem as f64).sum::<f64>();
    ///     println!("Sum: {sum}")
    /// }
    /// ```
    ///  Output on a 4 PE execution
    ///```text
    /// Sum: 2.0
    ///```
    fn into_iter(mut self) -> OneSidedIteratorIter<Self>
    where
        Self: Sized + Send,
    {
        RuntimeWarning::BlockingCall("into_iter", "into_stream()").print();

        // println!("Into Iter");
        self.init();
        OneSidedIteratorIter { iter: self }
    }

    /// Convert a one-sided iterator into a standard Rust [Stream] for iteration in async contexts, enabling one to use any of the functions available on `Stream`s
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// use futures_util::stream::{StreamExt};
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = LocalLockArray::<usize>::new(&world,8,Distribution::Block).block();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    /// let _ =array.dist_iter_mut().for_each(move|e| *e = my_pe).spawn(); //initialize array using a distributed iterator
    /// array.wait_all();
    ///
    /// world.block_on (async move {
    ///      if my_pe == 0 {
    ///          let result = array.onesided_iter().into_stream().take(4).map(|elem|elem as f64).all(|elem|async move{ elem < num_pes as f64});
    ///          assert_eq!(result.await, true);
    ///      }
    ///  });
    /// ```
    fn into_stream(mut self) -> OneSidedStream<Self>
    where
        Self: Sized + Send,
    {
        // println!("Into Stream");
        self.init();
        OneSidedStream { iter: self }
    }
}

/// An immutable standard Rust [Iterator] backed by a [OneSidedIterator](crate::array::iterator::one_sided_iterator).
///
/// This object iterates over data serially on a single PE ; compare with [distributed iterators](crate::array::iterator::distributed_iterator), which iterate over data on all PEs associate with the array.
///
/// This struct is created by calling [into_iter][OneSidedIterator::into_iter] a OneSidedIterator
///
/// # Examples
///```
/// use lamellar::array::prelude::*;
///
/// let world = LamellarWorldBuilder::new().build();
/// let array = AtomicArray::<usize>::new(&world,100,Distribution::Block).block();
///
/// let std_iter = array.onesided_iter().into_iter();
/// for e in std_iter {
///     println!("{e}");
/// }
///```
pub struct OneSidedIteratorIter<I> {
    pub(crate) iter: I,
}

impl<I> Iterator for OneSidedIteratorIter<I>
where
    I: OneSidedIterator,
{
    type Item = <I as private::OneSidedIteratorInner>::Item;
    fn next(&mut self) -> Option<Self::Item> {
        self.iter.next()
    }
}

/// An immutable one sided iterator of a LamellarArray
///
/// This struct is created by calling `onesided_iter` on any of the LamellarArray types
///
/// # Examples
///```
/// use lamellar::array::prelude::*;
///
/// let world = LamellarWorldBuilder::new().build();
/// let array = AtomicArray::<usize>::new(&world,100,Distribution::Block).block();
///
/// let one_sided_iter = array.onesided_iter();
///```
#[pin_project]
pub struct OneSidedIter<T: Dist + 'static, A: LamellarArray<T>> {
    array: A,
    // buf_0: OneSidedMemoryRegion<T>,
    // buf_0: LamellarBuffer<T, Vec<T>>,
    buf_size: usize,
    index: usize,
    buf_index: usize,
    // ptr: SendNonNull<T>,
    state: State<T>,
    // _marker: PhantomData<&'a T>,
}

pub(crate) enum State<T> {
    /// Created, no request issued yet (`init` issues the first one).
    Init,
    /// A single-element get for `index`.
    SinglePending(LamellarTask<T>),
    /// A buffered get of the given number of elements, starting at `index - buf_index`.
    BufferedPending(LamellarTask<Vec<T>>, usize),
    /// A received buffer starting at `index - buf_index`.
    Buffered(Vec<T>),
    Finished,
}

impl<T: Dist + 'static, A: LamellarArray<T>> OneSidedIter<T, A> {
    pub(crate) fn new(array: &A, buf_size: usize) -> OneSidedIter<T, A> {
        // let buf_0 = array.team().alloc_one_sided_mem_region(buf_size);
        // potentially unsafe depending on the array type (i.e. UnsafeArray - which requries unsafe to construct an iterator),
        // but safe with respect to the buf_0 as self is the only reference

        // let req = unsafe { array.internal_get(0, &buf_0) };
        // let ptr = unsafe {
        //     SendNonNull(
        //         NonNull::new(buf_0.as_mut_ptr().expect("data should be local"))
        //             .expect("ptr is non null"),
        //     )
        // };

        OneSidedIter {
            array: array.clone(),
            // buf_0: LamellarBuffer::<T, Vec<T>>::from_vec(vec![Default::default(); buf_size]),
            buf_size,
            index: 0,
            buf_index: 0,
            // ptr: ptr,
            state: State::Init,
        }
    }
}

impl<T: Dist + 'static + Clone + Send, A: LamellarArray<T> + Send> OneSidedIterator
    for OneSidedIter<T, A>
{
}

impl<T: Dist + 'static + Clone + Send, A: LamellarArray<T> + Send> OneSidedIter<T, A> {
    /// Issues the request for the elements starting at `index` and resets `buf_index` to the start of that buffer:
    /// one element when unbuffered, otherwise at most `buf_size`, never past the end of the array. At or past the
    /// end there is nothing to fetch and the iterator is finished; this is also what makes an iterator over an empty
    /// array (or an empty sub-array) yield nothing (review finding ARR-12b).
    fn refill(&mut self) {
        self.buf_index = 0;
        let len = self.array.len();
        self.state = if self.index >= len {
            trace!("one sided iter finished");
            State::Finished
        } else if self.buf_size <= 1 {
            // SAFETY: `index < array.len()` (checked above). `LamellarRdmaGet` leaves the access contract to the
            // array type (the safe array types meet it internally; `UnsafeArray` passes it to the user through
            // `unsafe fn onesided_iter`).
            let req = unsafe { self.array.get(self.index, Sealed) };
            State::SinglePending(req.spawn())
        } else {
            let num = std::cmp::min(self.buf_size, len - self.index);
            // SAFETY: `index + num <= array.len()` (`num` is clamped above), so the range is in bounds. The access
            // contract is the array type's, as for the single get above.
            let req = unsafe { self.array.get_buffer(self.index, num, Sealed) };
            State::BufferedPending(req.spawn(), num)
        };
    }

    /// Takes the next element out of a received buffer, prefetching the following buffer once this one is used up.
    /// `None` means the buffer holds no element at `buf_index` (only after an `advance_index`); the caller refills.
    fn take_buffered(&mut self, data: Vec<T>) -> Option<T> {
        let val = *data.get(self.buf_index)?;
        self.index += 1;
        self.buf_index += 1;
        if self.buf_index < data.len() {
            self.state = State::Buffered(data);
        } else {
            self.refill();
        }
        Some(val)
    }
}

impl<T: Dist + 'static + Clone + Send, A: LamellarArray<T> + Send> private::OneSidedIteratorInner
    for OneSidedIter<T, A>
{
    type ElemType = T;
    type Item = T;
    type Array = A;

    fn init(&mut self) {
        // `index` is not always 0 here: `Skip::new` advances the iterator before `init` (review finding ARR-OS1), so
        // the first request starts at the current index, sized to what is left of the array.
        trace!(
            "one sided iter init: index {} buf_size {} array len {}",
            self.index,
            self.buf_size,
            self.array.len()
        );
        self.refill();
    }

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match std::mem::replace(&mut self.state, State::Finished) {
                State::Init => self.refill(),
                State::SinglePending(req) => {
                    let val = req.block();
                    self.index += 1;
                    self.refill();
                    return Some(val);
                }
                State::BufferedPending(req, _) => {
                    trace!("one sided iter buffered pending blocking");
                    self.state = State::Buffered(req.block());
                }
                State::Buffered(data) => match self.take_buffered(data) {
                    Some(val) => return Some(val),
                    None => self.refill(),
                },
                State::Finished => return None,
            }
        }
    }

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            match std::mem::replace(&mut this.state, State::Finished) {
                State::Init => this.refill(),
                State::SinglePending(mut req) => match Pin::new(&mut req).poll(cx) {
                    Poll::Ready(val) => {
                        this.index += 1;
                        this.refill();
                        return Poll::Ready(Some(val));
                    }
                    Poll::Pending => {
                        this.state = State::SinglePending(req);
                        return Poll::Pending;
                    }
                },
                State::BufferedPending(mut req, num) => match Pin::new(&mut req).poll(cx) {
                    Poll::Ready(data) => this.state = State::Buffered(data),
                    Poll::Pending => {
                        this.state = State::BufferedPending(req, num);
                        return Poll::Pending;
                    }
                },
                State::Buffered(data) => match this.take_buffered(data) {
                    Some(val) => return Poll::Ready(Some(val)),
                    None => this.refill(),
                },
                State::Finished => return Poll::Ready(None),
            }
        }
    }

    fn advance_index(&mut self, count: usize) {
        let this = Pin::new(self);
        this.advance_index_pin(count);
    }

    fn advance_index_pin(self: Pin<&mut Self>, count: usize) {
        let this = self.get_mut();
        this.index = this.index.saturating_add(count);
        match std::mem::replace(&mut this.state, State::Finished) {
            // Not started yet (`skip` before `init`): only move the index; `init` fetches from there. This used to
            // issue a request here that `init` then replaced, and `init` asked for a full buffer from the moved index,
            // past the end of the array for a large skip, while `buf_index` kept the skipped count (ARR-OS1).
            State::Init => this.state = State::Init,
            State::Finished => {}
            // the pending single get is for the old index
            State::SinglePending(_) => this.refill(),
            // keep the current (or pending) buffer if it still holds the new index
            State::BufferedPending(req, num) => {
                this.buf_index = this.buf_index.saturating_add(count);
                if this.buf_index < num {
                    this.state = State::BufferedPending(req, num);
                } else {
                    this.refill();
                }
            }
            State::Buffered(data) => {
                this.buf_index = this.buf_index.saturating_add(count);
                if this.buf_index < data.len() {
                    this.state = State::Buffered(data);
                } else {
                    this.refill();
                }
            }
        }
    }
    fn elem_layout(&self) -> (usize, usize) {
        (self.index, 1)
    }

    fn array(&self) -> Self::Array {
        self.array.clone()
    }

    fn item_size(&self) -> usize {
        std::mem::size_of::<T>()
    }
}

/// An immutable standard Rust [Stream] backed by a [OneSidedIterator](crate::array::iterator::one_sided_iterator) for iteration in async contexts.
///
/// This object iterates over data serially on a single PE ; compare with [distributed iterators](crate::array::iterator::distributed_iterator), which iterate over data on all PEs associate with the array.
///
/// This struct is created by calling [into_stream][OneSidedIterator::into_stream] a OneSidedIterator
///
/// # Examples
///```
/// use lamellar::array::prelude::*;
/// use futures_util::stream::StreamExt;
///
/// let world = LamellarWorldBuilder::new().build();
/// let array = AtomicArray::<usize>::new(&world,100,Distribution::Block).block();
/// world.block_on(async move {
///     let mut stream = array.onesided_iter().into_stream();
///     while let Some(e) = stream.next().await {
///         println!("{e}");
///     }
/// });
///```
#[pin_project]
pub struct OneSidedStream<I> {
    #[pin]
    pub(crate) iter: I,
}

impl<I> Stream for OneSidedStream<I>
where
    I: OneSidedIterator,
{
    type Item = <I as private::OneSidedIteratorInner>::Item;
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // let me = self.get_mut();
        // println!("OneSidedStream polling");
        let this = self.project();
        let res = this.iter.poll_next(cx);
        match res {
            Poll::Ready(Some(res)) => {
                // println!("OneSidedStream ready");
                Poll::Ready(Some(res))
            }
            Poll::Ready(None) => {
                // println!("OneSidedStream finished");
                Poll::Ready(None)
            }
            Poll::Pending => {
                // println!("OneSidedStream pending");
                Poll::Pending
            }
        }
    }
}
