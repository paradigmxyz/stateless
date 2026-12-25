//! Provides `crates/guest-heap` under the name that `openvm-platform` uses for its heap.

#![no_std]

pub use guest_heap::GuestHeap as LlffHeap;
