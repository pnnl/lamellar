use crate::array::iterator::one_sided_iterator::{private::*, *};
use crate::array::rdma::private::{LamellarRdmaGet, Sealed};

use pin_project::pin_project;

#[pin_project]
pub struct Chunks<I>
where
    I: OneSidedIterator + Send,
{
    #[pin]
    iter: I,
    /// array index of the first element of the next chunk to request
    index: usize,
    /// distance in the array between consecutive elements of `iter` (more than 1 under `step_by`)
    stride: usize,
    chunk_size: usize,
    #[pin]
    state: ChunkState<I::ElemType>,
}

#[pin_project(project = ChunkStateProj)]
enum ChunkState<E: Dist> {
    /// a requested chunk, which starts at the given array index
    Pending(#[pin] LamellarTask<Vec<E>>, usize),
    Finished,
}

impl<I> Chunks<I>
where
    I: OneSidedIterator + Send,
{
    pub(crate) fn new(iter: I, chunk_size: usize) -> Chunks<I> {
        // The chunks are cut from the elements `iter` would yield: start where it stands (after a `skip`) and take
        // every `stride`-th element (after a `step_by`). They used to start at index 0 with stride 1 whatever `iter`
        // was (ARR-SKCH1).
        let (index, stride) = iter.elem_layout();
        Chunks {
            iter,
            index,
            stride: stride.max(1),
            chunk_size,
            state: ChunkState::Finished,
        }
    }

    /// Request the chunk that starts at array index `start`, and move `index` past it.
    fn request(
        array: &I::Array,
        start: usize,
        chunk_size: usize,
        stride: usize,
        index: &mut usize,
    ) -> ChunkState<I::ElemType> {
        let len = array.len();
        if start >= len {
            *index = start;
            return ChunkState::Finished;
        }
        // elements left from `start`, every `stride`-th one
        let left = (len - start).div_ceil(stride);
        let num = std::cmp::min(chunk_size, left);
        // the array range those elements span
        let span = if num == 0 { 0 } else { (num - 1) * stride + 1 };
        // SAFETY: `start < len` and `start + span <= start + (left - 1) * stride + 1 <= len`, so the range is in bounds
        // (and `get_buffer` checks it); the access contract is the array type's, as for `OneSidedIter`.
        let req = unsafe { array.get_buffer(start, span, Sealed).spawn() };
        *index = start.saturating_add(num.saturating_mul(stride));
        ChunkState::Pending(req, start)
    }

    /// Keep every `stride`-th element of a fetched span.
    fn take_stride(data: Vec<I::ElemType>, stride: usize) -> Vec<I::ElemType> {
        if stride == 1 {
            data
        } else {
            data.into_iter().step_by(stride).collect()
        }
    }
}

impl<I> OneSidedIterator for Chunks<I> where I: OneSidedIterator + Send {}

impl<I> OneSidedIteratorInner for Chunks<I>
where
    I: OneSidedIterator + Send,
{
    type ElemType = I::ElemType;
    type Item = Vec<I::ElemType>;
    type Array = I::Array;

    fn init(&mut self) {
        // An empty array (or a start at or past its end, after `skip`) has no chunk; asking for one fetched an empty
        // range and then yielded it as a chunk, or underflowed `len - index` (review finding ARR-12b).
        let array = self.array();
        self.state = Self::request(
            &array,
            self.index,
            self.chunk_size,
            self.stride,
            &mut self.index,
        );
    }
    fn next(&mut self) -> Option<Self::Item> {
        let array = self.array();
        match std::mem::replace(&mut self.state, ChunkState::Finished) {
            ChunkState::Pending(req, _) => {
                //prefetch
                self.state = Self::request(
                    &array,
                    self.index,
                    self.chunk_size,
                    self.stride,
                    &mut self.index,
                );
                Some(Self::take_stride(req.block(), self.stride))
            }
            ChunkState::Finished => None,
        }
    }

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let array = self.array();
        let mut this = self.as_mut().project();

        match this.state.as_mut().project() {
            ChunkStateProj::Pending(req, _) => match req.poll(cx) {
                Poll::Ready(data) => {
                    //prefetch
                    let next = Self::request(
                        &array,
                        *this.index,
                        *this.chunk_size,
                        *this.stride,
                        this.index,
                    );
                    this.state.set(next);
                    Poll::Ready(Some(Self::take_stride(data, *this.stride)))
                }
                Poll::Pending => Poll::Pending,
            },
            ChunkStateProj::Finished => Poll::Ready(None),
        }
    }

    fn advance_index(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        let skip = count
            .saturating_mul(self.chunk_size)
            .saturating_mul(self.stride);
        match self.state {
            // see `advance_index_pin`
            ChunkState::Pending(_, start) => {
                let array = self.array();
                self.state = Self::request(
                    &array,
                    start.saturating_add(skip),
                    self.chunk_size,
                    self.stride,
                    &mut self.index,
                );
            }
            ChunkState::Finished => self.index = self.index.saturating_add(skip),
        }
    }

    fn advance_index_pin(self: Pin<&mut Self>, count: usize) {
        if count == 0 {
            return;
        }
        let array = self.array();
        let mut this = self.project();
        let skip = count
            .saturating_mul(*this.chunk_size)
            .saturating_mul(*this.stride);
        match this.state.as_mut().project() {
            // the prefetched chunk is the next one to yield: skip it and the `count - 1` after it (it used to be
            // yielded anyway, so `chunks(k).step_by(s)` returned the chunk after each yielded one)
            ChunkStateProj::Pending(_, start) => {
                let start = start.saturating_add(skip);
                let next = Self::request(&array, start, *this.chunk_size, *this.stride, this.index);
                this.state.set(next);
            }
            // not started yet (or done): just move the start
            ChunkStateProj::Finished => *this.index = this.index.saturating_add(skip),
        }
    }

    fn elem_layout(&self) -> (usize, usize) {
        let start = match &self.state {
            ChunkState::Pending(_, start) => *start,
            ChunkState::Finished => self.index,
        };
        (start, self.stride)
    }

    fn array(&self) -> Self::Array {
        self.iter.array()
    }
    fn item_size(&self) -> usize {
        self.chunk_size * std::mem::size_of::<I::ElemType>()
    }
}

// impl<I> Iterator for Chunks<I>
// where
//     I: OneSidedIterator + Iterator
// {
//     type Item = OneSidedMemoryRegion<I::ElemType>;
//     fn next(&mut self) -> Option<Self::Item> {
//         <Self as OneSidedIterator>::next(self)
//     }
// }

// use futures_util::task::{Context, Poll};
// use futures_util::Stream;
// use std::pin::Pin;

// impl<I> Stream for Chunks<I>
// where
//     I: OneSidedIterator + Stream + Unpin
// {
//     type Item = OneSidedMemoryRegion<I::ElemType>;
//     fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
//         // println!("{:?} {:?}",self.index,self.array.len()/std::mem::size_of::<<Self as OneSidedIterator>::ElemType>());
//         println!("async getting {:?} {:?}",self.index,self.chunk_size);
//         if self.index < self.array.len(){
//             let size = std::cmp::min(self.chunk_size, self.array.len() - self.index);
//             // self.fill_buffer(0, &self.mem_region.sub_region(..size));
//             let mem_region: OneSidedMemoryRegion<I::ElemType> = self.array.team().alloc_one_sided_mem_region(size);
//             self.fill_buffer(101010101, &mem_region);
//             if self.check_for_valid(101010101,&mem_region){
//                 self.index += size;
//                 Poll::Ready(Some(mem_region))
//             }
//             else{
//                 Poll::Pending
//             }
//         }
//         else{
//             Poll::Ready(None)
//         }
//     }
// }
