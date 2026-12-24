//! ZisK Reth stateless validator guest program.

#![no_main]

use ere_platform_zisk::{ZiskPlatform, ziskos};
use guest_heap::GuestHeap;
use stateless_validator_reth::guest::entrypoint;

#[global_allocator]
static HEAP: GuestHeap = GuestHeap::empty();

ziskos::entrypoint!(main);

fn main() {
    init_heap();
    entrypoint::<ZiskPlatform>();
}

/// Gives the memory that the linker script reserves for the heap to [`HEAP`].
fn init_heap() {
    unsafe extern "C" {
        static _heap_bottom: u8;
        static _heap_top: u8;
    }

    let start = (&raw const _heap_bottom).expose_provenance();
    let end = (&raw const _heap_top).addr();
    // SAFETY: The guest has a single thread. ZisK zeroes this memory and doesn't use it itself.
    unsafe { HEAP.init(start, end - start) };
}

#[unsafe(no_mangle)]
fn _critical_section_1_0_acquire() -> u64 {
    0
}

#[unsafe(no_mangle)]
fn _critical_section_1_0_release(_: u64) {}
