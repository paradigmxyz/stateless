//! Global allocator for zkVM guests whose default allocator never frees memory.
//!
//! The default allocators of OpenVM and ZisK only move a pointer through 512 MiB of memory. A valid
//! Ethereum block can allocate more than that in total, for example by calling the identity
//! precompile with 256 KiB of input in a loop.
//!
//! [`GuestHeap`] also takes memory from a range of unused memory by moving a pointer, but it reuses
//! freed blocks of at least [`MIN_REUSED_SIZE`] bytes for new blocks of the same size. Once the
//! range is used up, adjacent freed blocks are merged into new ranges, so that their memory can
//! serve all sizes. Ordinary Ethereum blocks don't get there.

#![cfg_attr(not(test), no_std)]

use core::{
    alloc::{GlobalAlloc, Layout},
    cell::UnsafeCell,
    hint, mem, ptr,
};

/// Size in bytes from which freed blocks are reused.
///
/// Most allocations are smaller, and freeing them too would cost instructions in every Ethereum
/// block. Gas limits how much memory they take. The worst cases we know need 317 MB in 60 million
/// gas on OpenVM, with KECCAK256 of unaligned memory, and 250 MB on ZisK, with MODEXP.
pub const MIN_REUSED_SIZE: usize = 256;

/// Alignment of small blocks and their sizes. The zkVMs access aligned memory faster.
const SMALL_ALIGN: usize = 8;

/// Alignment of large blocks and their sizes. The guests don't ask for more, so there are no gaps
/// between these blocks. A gap would be lost, and keep the memory around it from being merged.
const LARGE_ALIGN: usize = 32;

/// Number of lists for freed blocks.
const LISTS: usize = 512;

/// Heap of a single-threaded guest.
#[derive(Debug)]
pub struct GuestHeap(UnsafeCell<State>);

// SAFETY: The caller of `init` guarantees that a single thread uses the heap.
unsafe impl Sync for GuestHeap {}

impl GuestHeap {
    /// Creates a heap without memory. All allocations fail until [`Self::init`] is called.
    pub const fn empty() -> Self {
        Self(UnsafeCell::new(State {
            start: ptr::null_mut(),
            end: ptr::null_mut(),
            freed: [const { List::empty() }; LISTS],
            ranges: List::empty(),
        }))
    }

    /// Sets the memory of the heap to the `size` bytes from the address `start`.
    ///
    /// # Safety
    ///
    /// - This must be called only once, and the program must have a single thread.
    /// - Nothing else may use the memory as long as the heap exists. It must not contain the address
    ///   0.
    pub unsafe fn init(&self, start: usize, size: usize) {
        let start = ptr::with_exposed_provenance_mut::<u8>(start);
        // SAFETY: The caller guarantees that nothing else accesses the state.
        let state = unsafe { &mut *self.0.get() };
        state.start = start.map_addr(|addr| align_up(addr, SMALL_ALIGN));
        state.end = start.wrapping_add(size).map_addr(|addr| align_down(addr, LARGE_ALIGN));
    }
}

// SAFETY: A block is cut from the unused range, or is a freed one of the same size. It has at least
// the requested size and alignment, and isn't in any list or range until it is freed.
unsafe impl GlobalAlloc for GuestHeap {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: The guest has a single thread, and no other reference to the state is in use.
        let state = unsafe { &mut *self.0.get() };
        let ptr = match state.take(layout) {
            Some(ptr) => ptr,
            None => state.take_from_next_range(layout),
        };
        // This saves the null check of the caller.
        // SAFETY: The memory of the heap doesn't contain the address 0.
        unsafe { hint::assert_unchecked(!ptr.is_null()) };
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if layout.size() >= MIN_REUSED_SIZE {
            // SAFETY: As in `alloc`.
            let state = unsafe { &mut *self.0.get() };
            let size = align_up(layout.size(), LARGE_ALIGN);
            // `ptr` may be limited to this block, but after merging it is part of a larger range.
            let start = state.start.with_addr(ptr.addr());
            // SAFETY: The block is no longer in use, and it was allocated with this size.
            unsafe { state.freed[list_index(size)].push(start, size) };
        }
    }
}

/// State of a [`GuestHeap`].
///
/// The order of the fields matters: behind the 4 KiB of lists, each access to the pointers would
/// take two more instructions.
#[repr(C)]
struct State {
    /// Start of the unused range. Small blocks are cut from here. They are never freed, and would
    /// keep large ones from being merged if they were in between.
    start: *mut u8,
    /// End of the unused range. Large blocks are cut from here.
    end: *mut u8,
    /// Freed blocks. [`list_index`] returns the list for a size.
    freed: [List; LISTS],
    /// Other unused ranges.
    ranges: List,
}

impl State {
    /// Reuses a freed block, or cuts one from the range. Returns `None` if it doesn't fit.
    #[inline]
    fn take(&mut self, layout: Layout) -> Option<*mut u8> {
        if layout.size() < MIN_REUSED_SIZE {
            let mut start = self.start;
            if layout.align() > SMALL_ALIGN {
                start = start.map_addr(|addr| align_up(addr, layout.align()));
            }
            let end = start.wrapping_add(align_up(layout.size(), SMALL_ALIGN));
            if end > self.end {
                return None;
            }
            self.start = end;
            return Some(start);
        }
        let size = align_up(layout.size(), LARGE_ALIGN);
        let fits = |start: *mut u8, freed_size| {
            freed_size == size && start.addr() & (layout.align() - 1) == 0
        };
        if let Some((start, _)) = self.freed[list_index(size)].pop_if(fits) {
            return Some(start);
        }
        let start = self.end.wrapping_sub(size).map_addr(|addr| align_down(addr, layout.align()));
        // This must be a signed comparison: the address is negative if `size` is larger than `end`.
        if start.addr().cast_signed() < self.start.addr().cast_signed() {
            return None;
        }
        self.end = start;
        Some(start)
    }

    /// Takes the block from another range, which replaces the current one.
    ///
    /// # Panics
    ///
    /// Panics if there is no memory for the block. Returning null would lead to the abort of
    /// `handle_alloc_error`, but OpenVM ignores the instruction for that and runs into whatever
    /// code follows.
    #[cold]
    #[inline(never)]
    fn take_from_next_range(&mut self, layout: Layout) -> *mut u8 {
        if let Some(ptr) = self.take_from_ranges(layout) {
            return ptr;
        }
        self.merge();
        let Some(ptr) = self.take_from_ranges(layout) else { panic!("out of memory") };
        ptr
    }

    /// Takes the block from the first range that has room for it, starting with the current one.
    ///
    /// Returns `None` if there is no such range. The current one is empty then.
    fn take_from_ranges(&mut self, layout: Layout) -> Option<*mut u8> {
        let mut skipped = List::empty();
        let ptr = loop {
            let ptr = self.take(layout);
            if ptr.is_some() {
                break ptr;
            }
            let size = self.end.addr().saturating_sub(self.start.addr());
            if size >= MIN_REUSED_SIZE {
                // SAFETY: The memory is unused, and no longer belongs to the current range below.
                unsafe { skipped.push(self.start, size) };
            }
            self.end = self.start;
            let Some((start, size)) = self.ranges.pop() else { break None };
            (self.start, self.end) = (start, start.wrapping_add(size));
        };
        skipped.move_to(&mut self.ranges);
        ptr
    }

    /// Merges adjacent free memory. All of it is in `ranges` then, starting with the lowest address.
    ///
    /// This doesn't include the current range.
    fn merge(&mut self) {
        let mut blocks = mem::replace(&mut self.ranges, List::empty());
        self.freed.iter_mut().for_each(|list| list.move_to(&mut blocks));
        // Sort by address, one digit after the other from the lowest to the highest. Each round
        // distributes the blocks to the lists, one for each value of the digit, and collects them
        // again. The lowest bits don't matter, because each block has at least `MIN_REUSED_SIZE`
        // bytes.
        let mut shift = MIN_REUSED_SIZE.ilog2();
        let mut sorted = false;
        while !sorted {
            sorted = true;
            while let Some((start, size)) = blocks.pop() {
                let digits = start.addr() >> shift;
                sorted &= digits < LISTS;
                // SAFETY: The block comes from another list.
                unsafe { self.freed[digits % LISTS].push(start, size) };
            }
            self.freed.iter_mut().for_each(|list| list.move_to(&mut blocks));
            shift += LISTS.ilog2();
        }
        // The highest address comes first, so only the range that was added last can be adjacent.
        while let Some((start, mut size)) = blocks.pop() {
            if start.wrapping_add(size) == self.ranges.0.cast()
                && let Some((_, next_size)) = self.ranges.pop()
            {
                size += next_size;
            }
            // SAFETY: The block comes from another list, and so does the memory after it.
            unsafe { self.ranges.push(start, size) };
        }
    }
}

/// List of free memory. Each entry is stored at the start of the memory that it describes.
struct List(*mut Entry);

impl List {
    const fn empty() -> Self {
        Self(ptr::null_mut())
    }

    /// Adds the `size` bytes from `start` to the front of the list.
    ///
    /// # Safety
    ///
    /// Nothing else may use the memory until it is removed from the list. It must have at least
    /// [`MIN_REUSED_SIZE`] bytes, and `start` must be a multiple of [`SMALL_ALIGN`].
    unsafe fn push(&mut self, start: *mut u8, size: usize) {
        let entry = start.cast::<Entry>();
        // SAFETY: The caller guarantees that the memory is unused, large and aligned enough.
        unsafe { entry.write(Entry { next: self.0, size }) };
        self.0 = entry;
    }

    /// Removes the first entry, and returns the start and size of its memory.
    fn pop(&mut self) -> Option<(*mut u8, usize)> {
        self.pop_if(|_, _| true)
    }

    /// Like [`Self::pop`], but only if the start and size of the memory meet the condition.
    #[inline]
    fn pop_if(
        &mut self,
        condition: impl FnOnce(*mut u8, usize) -> bool,
    ) -> Option<(*mut u8, usize)> {
        if self.0.is_null() {
            return None;
        }
        let start = self.0.cast();
        // SAFETY: `push` wrote the entry, and nothing else has used the memory since then.
        let Entry { next, size } = unsafe { self.0.read() };
        if !condition(start, size) {
            return None;
        }
        self.0 = next;
        Some((start, size))
    }

    /// Moves all entries one by one to the front of another list, which reverses their order.
    fn move_to(&mut self, list: &mut Self) {
        while let Some((start, size)) = self.pop() {
            // SAFETY: The memory is no longer in this list.
            unsafe { list.push(start, size) };
        }
    }
}

/// Entry of a [`List`].
struct Entry {
    next: *mut Self,
    size: usize,
}

/// Returns the index of the list for freed blocks of `size` bytes.
///
/// Different sizes can share a list. Without the second term, all multiples of 16 KiB would.
const fn list_index(size: usize) -> usize {
    let units = size / LARGE_ALIGN;
    (units ^ (units / LISTS)) % LISTS
}

/// Rounds `value` up to a multiple of `align`, which must be a power of two.
const fn align_up(value: usize, align: usize) -> usize {
    align_down(value + align - 1, align)
}

/// Rounds `value` down to a multiple of `align`, which must be a power of two.
const fn align_down(value: usize, align: usize) -> usize {
    value & !(align - 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::{ops::Range, slice};
    use proptest::{collection::vec, prelude::*, sample::Index};

    /// Heap in the memory of the test process.
    struct TestHeap {
        heap: GuestHeap,
        memory: Vec<u64>,
    }

    impl TestHeap {
        fn new(size: usize) -> Self {
            let mut memory = vec![0; size / size_of::<u64>()];
            let heap = GuestHeap::empty();
            // The start and the end aren't necessarily aligned.
            unsafe { heap.init(memory.as_mut_ptr().expose_provenance() + 1, size - 2) };
            Self { heap, memory }
        }

        #[expect(clippy::mut_from_ref, reason = "each test has a single thread")]
        fn state(&self) -> &mut State {
            unsafe { &mut *self.heap.0.get() }
        }

        /// Returns the number of bytes that are left in the current range.
        fn unused(&self) -> usize {
            let state = self.state();
            state.end.addr() - state.start.addr()
        }

        /// Returns the block of a successful allocation.
        fn block(&self, ptr: *mut u8, layout: Layout) -> Block {
            let Range { start, end } = self.memory.as_ptr_range();
            assert!(ptr.addr() >= start.addr() && ptr.addr() + layout.size() <= end.addr());
            assert!(ptr.addr().is_multiple_of(layout.align()));
            Block { ptr, layout }
        }
    }

    /// Allocated block of a [`TestHeap`].
    struct Block {
        ptr: *mut u8,
        layout: Layout,
    }

    impl Block {
        fn fill(&self, value: u8) {
            unsafe { self.ptr.write_bytes(value, self.layout.size()) };
        }

        /// Checks that the first `size` bytes have the given value.
        fn check(&self, value: u8, size: usize) {
            let bytes = unsafe { slice::from_raw_parts(self.ptr, size) };
            assert!(bytes.iter().all(|byte| *byte == value));
        }
    }

    fn layout(size: usize) -> Layout {
        Layout::from_size_align(size, 8).unwrap()
    }

    #[test]
    fn large_blocks_are_reused() {
        let heap = TestHeap::new(1 << 20);
        let layout = layout(256 << 10);
        let unused = heap.unused();
        for _ in 0..100 {
            let block = heap.block(unsafe { heap.heap.alloc(layout) }, layout);
            unsafe { heap.heap.dealloc(block.ptr, layout) };
        }
        assert_eq!(heap.unused(), unused - layout.size());
    }

    /// `alloc` and `dealloc` must agree on which blocks are large.
    #[test]
    fn reused_blocks_have_room_for_the_new_size() {
        let sizes = || (MIN_REUSED_SIZE - 16..MIN_REUSED_SIZE + 48).map(layout);
        for (old, new) in sizes().flat_map(|old| sizes().map(move |new| (old, new))) {
            let heap = TestHeap::new(4 << 10);
            let blocks = [(); 3].map(|()| heap.block(unsafe { heap.heap.alloc(old) }, old));
            blocks.iter().for_each(|block| block.fill(1));
            unsafe { heap.heap.dealloc(blocks[1].ptr, old) };
            heap.block(unsafe { heap.heap.alloc(new) }, new).fill(2);
            blocks[0].check(1, old.size());
            blocks[2].check(1, old.size());
        }
    }

    /// Different sizes can share a list.
    #[test]
    fn blocks_are_only_reused_for_the_same_size() {
        let [small, large] = [MIN_REUSED_SIZE, MIN_REUSED_SIZE * LISTS].map(layout);
        assert_eq!(list_index(small.size()), list_index(large.size()));
        for [old, new] in [[small, large], [large, small]] {
            let heap = TestHeap::new(1 << 20);
            let freed = unsafe { heap.heap.alloc(old) };
            unsafe { heap.heap.dealloc(freed, old) };
            assert_ne!(unsafe { heap.heap.alloc(new) }, freed);
            assert_eq!(unsafe { heap.heap.alloc(old) }, freed);
        }
    }

    /// The guests use these alignments for large blocks.
    #[test]
    fn aligned_blocks_leave_no_gaps() {
        let heap = TestHeap::new(4 << 10);
        let unused = heap.unused();
        for align in [32, 16, 8, 32] {
            let layout = Layout::from_size_align(MIN_REUSED_SIZE + 1, align).unwrap();
            heap.block(unsafe { heap.heap.alloc(layout) }, layout);
        }
        assert_eq!(heap.unused(), unused - 4 * align_up(MIN_REUSED_SIZE + 1, LARGE_ALIGN));
    }

    /// Nested calls grow the memory of each frame, and evm2 shrinks it before the next transaction.
    #[test]
    fn growing_and_shrinking_blocks_are_reused() {
        let heap = TestHeap::new(1 << 20);
        let layouts = [layout(4 << 10), layout(8 << 10)];
        let mut frames = [(); 10].map(|()| unsafe { heap.heap.alloc(layouts[0]) });
        let mut unused = Vec::new();
        for _ in 0..10 {
            for [from, to] in [layouts, [layouts[1], layouts[0]]] {
                for frame in &mut frames {
                    *frame = unsafe { heap.heap.realloc(*frame, from, to.size()) };
                }
            }
            unused.push(heap.unused());
        }
        assert_eq!(unused, [unused[0]; 10]);
    }

    /// Each round fills most of the heap with blocks of another size, and small ones in between.
    #[test]
    fn freed_blocks_are_merged() {
        const SIZE: usize = 1 << 20;
        let heap = TestHeap::new(SIZE);
        for size in (0..20).map(|round| layout(MIN_REUSED_SIZE + round * 1000)) {
            let mut blocks = (0..SIZE * 3 / 4 / size.size())
                .map(|_| {
                    unsafe { heap.heap.alloc(layout(8)) };
                    heap.block(unsafe { heap.heap.alloc(size) }, size)
                })
                .collect::<Vec<_>>();
            while !blocks.is_empty() {
                let block = blocks.swap_remove(blocks.len() / 2);
                unsafe { heap.heap.dealloc(block.ptr, size) };
            }
        }
    }

    #[test]
    fn full_heap_has_room_for_smaller_blocks() {
        let heap = TestHeap::new(4 << 10);
        for size in [4 << 10, isize::MAX as usize - 7] {
            assert!(heap.state().take_from_ranges(layout(size)).is_none());
        }
        let smaller = layout(3 << 10);
        heap.block(unsafe { heap.heap.alloc(smaller) }, smaller);
    }

    /// The entry of a list would overwrite the block after the range.
    #[test]
    fn small_rest_of_a_range_is_dropped() {
        let heap = TestHeap::new(4 << 10);
        let large = layout(3 << 10);
        let block = heap.block(unsafe { heap.heap.alloc(large) }, large);
        block.fill(1);
        while heap.unused() > 8 {
            unsafe { heap.heap.alloc(layout(8)) };
        }
        assert!(heap.state().take_from_ranges(large).is_none());
        block.check(1, large.size());
    }

    /// OpenVM would run on if `alloc` returned null.
    #[test]
    #[should_panic(expected = "out of memory")]
    fn full_heap_panics() {
        unsafe { TestHeap::new(4 << 10).heap.alloc(layout(4 << 10)) };
    }

    #[test]
    #[should_panic(expected = "out of memory")]
    fn heap_without_memory_panics() {
        unsafe { GuestHeap::empty().alloc(layout(1)) };
    }

    #[derive(Debug, Clone)]
    enum Operation {
        Alloc(Layout),
        Realloc(Index, usize),
        Dealloc(Index),
        /// Continues as if the current range was used up.
        NextRange,
        Merge,
    }

    fn operation() -> impl Strategy<Value = Operation> {
        let size = || prop_oneof![1..16_384_usize, 1..2 * MIN_REUSED_SIZE];
        let layout = (size(), 0..7_u32)
            .prop_map(|(size, log)| Layout::from_size_align(size, 1 << log).unwrap());
        prop_oneof![
            6 => layout.prop_map(Operation::Alloc),
            3 => (any::<Index>(), size()).prop_map(|(index, size)| Operation::Realloc(index, size)),
            6 => any::<Index>().prop_map(Operation::Dealloc),
            1 => Just(Operation::NextRange),
            1 => Just(Operation::Merge),
        ]
    }

    proptest! {
        /// Fills each block with its own value, which operations on other blocks must not change.
        #[test]
        fn blocks_do_not_overlap(operations in vec(operation(), 1..200)) {
            let heap = TestHeap::new(4 << 20);
            let mut blocks = Vec::<(Block, u8)>::new();
            for (value, operation) in (1..=u8::MAX).cycle().zip(operations) {
                let block = match operation {
                    Operation::Alloc(layout) => {
                        heap.block(unsafe { heap.heap.alloc(layout) }, layout)
                    }
                    Operation::Realloc(index, size) if !blocks.is_empty() => {
                        let (old, value) = blocks.swap_remove(index.index(blocks.len()));
                        let ptr = unsafe { heap.heap.realloc(old.ptr, old.layout, size) };
                        let layout = Layout::from_size_align(size, old.layout.align()).unwrap();
                        let block = heap.block(ptr, layout);
                        block.check(value, size.min(old.layout.size()));
                        block
                    }
                    Operation::Dealloc(index) if !blocks.is_empty() => {
                        let (block, value) = blocks.swap_remove(index.index(blocks.len()));
                        block.check(value, block.layout.size());
                        unsafe { heap.heap.dealloc(block.ptr, block.layout) };
                        continue;
                    }
                    Operation::NextRange => {
                        assert!(heap.state().take_from_ranges(layout(8 << 20)).is_none());
                        continue;
                    }
                    Operation::Merge => {
                        heap.state().merge();
                        let mut range = heap.state().ranges.0;
                        while let Some(Entry { next, size }) = unsafe { range.as_ref() } {
                            // The ranges are in order, and none is adjacent to the next one.
                            assert!(next.is_null() || range.addr() + size < next.addr());
                            range = *next;
                        }
                        continue;
                    }
                    Operation::Realloc(..) | Operation::Dealloc(_) => continue,
                };
                block.fill(value);
                blocks.push((block, value));
            }
            for (block, value) in blocks {
                block.check(value, block.layout.size());
            }
        }
    }
}
