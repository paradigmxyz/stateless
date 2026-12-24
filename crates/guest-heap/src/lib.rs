//! Global allocator for zkVM guests whose default allocator never frees memory.
//!
//! The default allocators of OpenVM and ZisK only move a pointer through 512 MiB of memory. A valid
//! Ethereum block can allocate more than that in total, for example by calling the identity
//! precompile with 256 KiB of input in a loop.
//!
//! [`GuestHeap`] also moves a pointer, but it reuses freed memory blocks of at least
//! [`MIN_REUSED_SIZE`] bytes. Their sizes are rounded up to a size class, and each class has a list
//! of its freed blocks. Memory blocks are never split or merged, so the cost of an allocation
//! doesn't depend on the allocations before it.

#![cfg_attr(not(test), no_std)]

use core::{
    alloc::{GlobalAlloc, Layout},
    cell::UnsafeCell,
    ptr,
};

/// Size in bytes from which freed blocks are reused.
///
/// Most allocations are smaller, and freeing them too would cost instructions in every Ethereum
/// block. Gas limits how much memory they take: the worst case we know is a loop of calls that each
/// return 255 bytes, which needs about 90 MB in 60 million gas.
pub const MIN_REUSED_SIZE: usize = 256;

/// Alignment of all memory blocks. It allows a freed one to hold a [`FreeBlock`].
const BLOCK_ALIGN: usize = align_of::<FreeBlock>();

/// Size classes per power of two. They make a block at most an eighth larger than requested.
const CLASSES_PER_DOUBLING: usize = 8;

/// Upper bound for the number of size classes.
const CLASSES: usize = usize::BITS as usize * CLASSES_PER_DOUBLING;

/// Heap of a single-threaded guest.
#[derive(Debug)]
pub struct GuestHeap(UnsafeCell<State>);

// SAFETY: The caller of `init` guarantees that a single thread uses the heap.
unsafe impl Sync for GuestHeap {}

impl GuestHeap {
    /// Creates a heap without memory. All allocations fail until [`Self::init`] is called.
    pub const fn empty() -> Self {
        Self(UnsafeCell::new(State {
            unused: ptr::null_mut(),
            end: ptr::null_mut(),
            free: [ptr::null_mut(); CLASSES],
        }))
    }

    /// Sets the memory of the heap to the `size` bytes from the address `start`.
    ///
    /// # Safety
    ///
    /// - This must be called only once, and the program must have a single thread.
    /// - The memory must be zeroed, and nothing else may use it as long as the heap exists.
    pub unsafe fn init(&self, start: usize, size: usize) {
        let start = ptr::with_exposed_provenance_mut::<u8>(start);
        // SAFETY: The caller guarantees that nothing else accesses the state.
        let state = unsafe { &mut *self.0.get() };
        state.unused = start.map_addr(|addr| align_up(addr, BLOCK_ALIGN));
        state.end = start.wrapping_add(size);
    }
}

// SAFETY: `State::bump` hands out each part of the memory once, and a freed block is in the list of
// its size class until it is handed out again. All blocks of a class have the same size, which is
// at least the requested one.
unsafe impl GlobalAlloc for GuestHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: The guest has a single thread, and no other reference to the state is in use.
        let state = unsafe { &mut *self.0.get() };
        let mut size = layout.size();
        if size >= MIN_REUSED_SIZE {
            let (class, class_size) = size_class(size);
            let block = state.free[class];
            if !block.is_null() && block.addr() & (layout.align() - 1) == 0 {
                // SAFETY: `dealloc` initialized the block when it added it to the list.
                state.free[class] = unsafe { (*block).next };
                return block.cast();
            }
            size = class_size;
        }
        state.bump(size, layout.align())
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if layout.size() >= MIN_REUSED_SIZE {
            // SAFETY: As in `alloc`.
            let state = unsafe { &mut *self.0.get() };
            let (class, _) = size_class(layout.size());
            let block = ptr.cast::<FreeBlock>();
            // SAFETY: The block is no longer in use, and is large and aligned enough.
            unsafe { block.write(FreeBlock { next: state.free[class] }) };
            state.free[class] = block;
        }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: As in `alloc`.
        let unused = unsafe { (*self.0.get()).unused };
        // SAFETY: The caller upholds the contract of `alloc`.
        let ptr = unsafe { self.alloc(layout) };
        // Only reused blocks need clearing. Memory that was never handed out is still zero.
        if !ptr.is_null() && ptr < unused {
            // SAFETY: The block has at least the requested size.
            unsafe { ptr.write_bytes(0, layout.size()) };
        }
        ptr
    }
}

/// State of a [`GuestHeap`].
///
/// The order of the fields matters: behind the list of 4 KiB, access to the pointers would take
/// two more instructions each time.
#[repr(C)]
struct State {
    /// Start of the memory that was never handed out.
    unused: *mut u8,
    /// End of the memory.
    end: *mut u8,
    /// First freed block of each size class.
    free: [*mut FreeBlock; CLASSES],
}

impl State {
    /// Takes a block from the memory that was never handed out. Returns null if it doesn't fit.
    fn bump(&mut self, size: usize, align: usize) -> *mut u8 {
        let mut start = self.unused;
        if align > BLOCK_ALIGN {
            start = start.map_addr(|addr| align_up(addr, align));
        }
        // This can't overflow, because a layout has at most `isize::MAX` bytes.
        let end = start.wrapping_add(align_up(size, BLOCK_ALIGN));
        if end > self.end {
            return ptr::null_mut();
        }
        self.unused = end;
        start
    }
}

/// Start of a freed memory block.
struct FreeBlock {
    /// Next freed block of the same size class.
    next: *mut Self,
}

/// Returns the size class for `size` bytes and the size of its blocks.
///
/// `size` must be at least [`MIN_REUSED_SIZE`].
const fn size_class(size: usize) -> (usize, usize) {
    let mut class = 0;
    let mut step = MIN_REUSED_SIZE / CLASSES_PER_DOUBLING;
    let mut steps = (size - 1) / step;
    while steps >= 2 * CLASSES_PER_DOUBLING {
        class += CLASSES_PER_DOUBLING;
        step *= 2;
        steps /= 2;
    }
    (class + steps, (steps + 1) * step)
}

/// Rounds `value` up to a multiple of `align`, which must be a power of two.
const fn align_up(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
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
            // The start isn't necessarily aligned.
            unsafe { heap.init(memory.as_mut_ptr().expose_provenance() + 1, size - 1) };
            Self { heap, memory }
        }

        /// Returns the number of bytes that were never handed out.
        fn unused(&self) -> usize {
            let state = unsafe { &*self.heap.0.get() };
            state.end.addr() - state.unused.addr()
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
    fn size_classes_fit_their_sizes() {
        let powers = (12..usize::BITS - 1).map(|log| 1 << log);
        let sizes = (MIN_REUSED_SIZE..1 << 12)
            .chain(powers.flat_map(|power| [power - 1, power, power + 1]))
            .chain([isize::MAX as usize]);
        for size in sizes {
            let (class, class_size) = size_class(size);
            assert!(class < CLASSES);
            assert!(class_size >= size && class_size - size <= size / CLASSES_PER_DOUBLING);
            assert_eq!(size_class(class_size), (class, class_size));
        }
    }

    #[test]
    fn large_blocks_are_reused() {
        let heap = TestHeap::new(1 << 20);
        let layout = layout(256 << 10);
        for _ in 0..100 {
            let block = heap.block(unsafe { heap.heap.alloc(layout) }, layout);
            unsafe { heap.heap.dealloc(block.ptr, layout) };
        }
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
                    assert!(!frame.is_null());
                }
            }
            unused.push(heap.unused());
        }
        assert_eq!(unused, [unused[0]; 10]);
    }

    #[test]
    fn full_heap_stays_usable() {
        let heap = TestHeap::new(4 << 10);
        let kept = layout(1 << 10);
        let block = heap.block(unsafe { heap.heap.alloc(kept) }, kept);
        block.fill(1);

        for size in [4 << 10, isize::MAX as usize - 7] {
            assert!(unsafe { heap.heap.alloc(layout(size)) }.is_null());
            assert!(unsafe { heap.heap.realloc(block.ptr, kept, size) }.is_null());
        }
        assert!(!unsafe { heap.heap.alloc(layout(2 << 10)) }.is_null());
        block.check(1, kept.size());
    }

    #[derive(Debug, Clone)]
    enum Operation {
        Alloc(Layout),
        AllocZeroed(Layout),
        Realloc(Index, usize),
        Dealloc(Index),
    }

    fn operation() -> impl Strategy<Value = Operation> {
        let size = || prop_oneof![1..2 * MIN_REUSED_SIZE, 1..16_384_usize];
        let layout = move || {
            (size(), 0..7_u32)
                .prop_map(|(size, log)| Layout::from_size_align(size, 1 << log).unwrap())
        };
        prop_oneof![
            layout().prop_map(Operation::Alloc),
            layout().prop_map(Operation::AllocZeroed),
            (any::<Index>(), size()).prop_map(|(index, size)| Operation::Realloc(index, size)),
            any::<Index>().prop_map(Operation::Dealloc),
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
                    Operation::AllocZeroed(layout) => {
                        let block = heap.block(unsafe { heap.heap.alloc_zeroed(layout) }, layout);
                        block.check(0, layout.size());
                        block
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
