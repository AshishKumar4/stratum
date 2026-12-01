//! Guest RAM, paged in 64 KiB extents.
//!
//! The guest sees `logical` bytes of RAM. The host keeps a pool of 64 KiB slots
//! in wasm linear memory starting at `memory::mem8`. When the pool is as large
//! as the logical size, every extent lives at its own offset and this module
//! does no work after startup. When the pool is smaller, extents are loaded
//! from and written to a backing store on demand.
//!
//! Two kinds of address exist in the emulator:
//!
//! - A guest physical address (GPA) comes from guest state: CR3, a page table
//!   entry, a DMA pointer of a device.
//! - A host address is an offset from `memory::mem8`. The TLB, the JIT and the
//!   `memory::read*`/`memory::write*` functions work with host addresses.
//!
//! `host()` is the only conversion. A GPA that is not RAM (the VGA window, MMIO,
//! anything at or above the logical size) converts to itself, and
//! `memory::in_mapped_range` is true for it because the pool is never larger
//! than the logical size.
//!
//! Eviction rules. A host address stays valid while any of these holds for its
//! extent, so code may keep one across further translations:
//!
//! - a TLB entry maps into the extent,
//! - `host()` returned it since the last safe point,
//! - the extent is pinned (the first megabyte).
//!
//! Instruction execution never evicts. It takes a free slot, and when only the
//! reserve is left it abandons the instruction the way a page fault does; the
//! main loop refills the free list at the next safe point and the instruction
//! runs again. Interrupt delivery and device access cannot be abandoned. They
//! use the reserve and, when that is empty, evict extents that no TLB entry
//! maps and that were not touched since the last safe point.
//!
//! A safe point is a moment when no host address is live: between two units of
//! guest execution in the main loop, and any device access that arrives while
//! the main loop is not running.

use crate::cpu::cpu;
use crate::cpu::global_pointers::memory_size;
use crate::cpu::memory;
use crate::jit;
use crate::page::Page;

use std::ptr;

mod ext {
    #[link(wasm_import_module = "env")]
    extern "C" {
        /// Copy the stored extent into wasm memory at `ptr`. Returns 0 when the
        /// store holds nothing for it (the extent reads as zeros).
        pub fn ram_load(extent: u32, ptr: u32) -> i32;
        /// Persist the 64 KiB at `ptr` as the content of `extent`.
        pub fn ram_store(extent: u32, ptr: u32);
    }
}

pub const EXTENT_SHIFT: u32 = 16;
pub const EXTENT_SIZE: u32 = 1 << EXTENT_SHIFT;
const PAGES_PER_EXTENT: u32 = EXTENT_SIZE >> 12;
const MAX_EXTENTS: usize = 1 << (32 - EXTENT_SHIFT);

/// The first megabyte never moves: BIOS data, the VGA window and the option
/// ROMs are addressed directly by device code.
const PINNED_EXTENTS: u32 = 0x100000 >> EXTENT_SHIFT;
const VGA_FIRST_EXTENT: u32 = 0xA0000 >> EXTENT_SHIFT;
const VGA_END_EXTENT: u32 = 0xC0000 >> EXTENT_SHIFT;

/// Free slots kept back for interrupt delivery and device access.
const RESERVE: u32 = 32;
/// How many slots those free at once when the reserve is used up. Each may be
/// a write to the store that the host cannot make durable before they return.
const COMMITTED_REFILL: u32 = 8;
/// The safe point refills the free list up to this many slots above the reserve.
const REFILL: u32 = 64;

const SLOT_USED: u8 = 1 << 0;
const SLOT_DIRTY: u8 = 1 << 1;
const SLOT_REFERENCED: u8 = 1 << 2;
const SLOT_STALE: u8 = 1 << 3;

/// A host takes this many extents to store before it has to make them durable
/// (`ram_writes_synced`). Until then, eviction leaves extents with unsaved
/// content where they are.
const WRITES_PER_SYNC: u32 = 16;

/// What it costs the host to load an extent from the store and to store one,
/// in instructions (see cpu::count_work): about 0.2 and 0.4 ms.
const LOAD_WORK: u32 = 2000;
const STORE_WORK: u32 = 4000;

const NOT_RESIDENT: u16 = 0;

/// Slot index plus one for every extent, or `NOT_RESIDENT`.
static mut EXTENT_SLOT: [u16; MAX_EXTENTS] = [NOT_RESIDENT; MAX_EXTENTS];
/// One bit per extent: the backing store holds content for it.
static mut EXTENT_STORED: [u8; MAX_EXTENTS / 8] = [0; MAX_EXTENTS / 8];

static mut SLOT_EXTENT: Vec<u32> = Vec::new();
static mut SLOT_FLAGS: Vec<u8> = Vec::new();
static mut SLOT_EPOCH: Vec<u32> = Vec::new();
/// The pages of the extent in a slot that the guest has used since it was loaded, one bit each.
static mut SLOT_PAGES_USED: Vec<u16> = Vec::new();
/// Scratch for eviction: slots that a TLB entry maps into.
static mut SLOT_IN_TLB: Vec<u8> = Vec::new();

static mut LOGICAL_EXTENTS: u32 = 0;
static mut POOL_SLOTS: u32 = 0;
/// The pool is smaller than the guest's RAM, so extents compete for slots.
static mut OVERCOMMITTED: bool = false;
static mut FREE_SLOTS: u32 = 0;
static mut FREE_SCAN: u32 = 0;
static mut CLOCK_HAND: u32 = 0;
static mut EPOCH: u32 = 1;
static mut REFILL_REQUESTED: bool = false;
static mut WRITES_SINCE_SYNC: u32 = 0;
/// Depth of sections that cannot abandon the current instruction.
static mut NO_RESTART: u32 = 0;
/// True inside the main loop, where host addresses may be live.
static mut IN_MAIN_LOOP: bool = false;

#[repr(C)]
pub struct Stats {
    pub pool_slots: u32,
    pub free_slots: u32,
    pub dirty_slots: u32,
    pub loads: u32,
    pub zero_fills: u32,
    pub evictions: u32,
    pub evictions_written: u32,
    pub restarts: u32,
    pub tlb_flushes: u32,
    /// Of the pages of the extents that left the pool, how many the guest had used
    pub evicted_pages_used: u32,
    /// Pages with compiled code that left the pool: their code is generated again
    pub evicted_code_pages: u32,
}

static mut STATS: Stats = Stats {
    pool_slots: 0,
    free_slots: 0,
    dirty_slots: 0,
    loads: 0,
    zero_fills: 0,
    evictions: 0,
    evictions_written: 0,
    restarts: 0,
    tlb_flushes: 0,
    evicted_pages_used: 0,
    evicted_code_pages: 0,
};

/// Set up the pool. `memory::allocate_memory` has allocated `pool_slots`
/// extents; the guest sees `logical_extents`.
#[no_mangle]
pub unsafe fn ram_init(logical_extents: u32, pool_slots: u32) {
    assert!(pool_slots <= logical_extents, "RAM pool larger than guest RAM");
    assert!(logical_extents as usize <= MAX_EXTENTS);
    assert!(pool_slots >= PINNED_EXTENTS);
    assert!(*memory_size == pool_slots << EXTENT_SHIFT);

    LOGICAL_EXTENTS = logical_extents;
    POOL_SLOTS = pool_slots;
    OVERCOMMITTED = pool_slots < logical_extents;
    assert!(
        !OVERCOMMITTED || pool_slots >= PINNED_EXTENTS + 2 * (RESERVE + REFILL),
        "RAM pool too small to page"
    );
    SLOT_EXTENT = vec![0; pool_slots as usize];
    SLOT_FLAGS = vec![0; pool_slots as usize];
    SLOT_EPOCH = vec![0; pool_slots as usize];
    SLOT_PAGES_USED = vec![0; pool_slots as usize];
    SLOT_IN_TLB = vec![0; pool_slots as usize];
    FREE_SLOTS = pool_slots - PINNED_EXTENTS;
    FREE_SCAN = PINNED_EXTENTS;
    CLOCK_HAND = PINNED_EXTENTS;

    for extent in 0..PINNED_EXTENTS {
        SLOT_EXTENT[extent as usize] = extent;
        SLOT_FLAGS[extent as usize] = SLOT_USED;
        EXTENT_SLOT[extent as usize] = extent as u16 + 1;
    }
}

/// Forget every extent that is not pinned and take the pinned ones from the
/// store. The caller has filled the stored bitmap (`ram_stored_bitmap`) with
/// the extents of the checkpoint it restores.
#[no_mangle]
pub unsafe fn ram_restore() {
    for slot in PINNED_EXTENTS..POOL_SLOTS {
        let flags = SLOT_FLAGS[slot as usize];
        if flags & SLOT_USED != 0 {
            EXTENT_SLOT[SLOT_EXTENT[slot as usize] as usize] = NOT_RESIDENT;
            SLOT_FLAGS[slot as usize] = SLOT_STALE;
        }
    }
    FREE_SLOTS = POOL_SLOTS - PINNED_EXTENTS;
    FREE_SCAN = PINNED_EXTENTS;
    CLOCK_HAND = PINNED_EXTENTS;

    for extent in 0..PINNED_EXTENTS {
        if is_vga_window(extent) {
            continue;
        }
        let host = memory::mem8 as u32 + (extent << EXTENT_SHIFT);
        if !is_stored(extent) || ext::ram_load(extent, host) == 0 {
            ptr::write_bytes(host as *mut u8, 0, EXTENT_SIZE as usize);
        }
    }

    cpu::full_clear_tlb();
    jit::jit_clear_cache_js();
}

#[no_mangle]
pub unsafe fn ram_stored_bitmap() -> u32 { &raw mut EXTENT_STORED as u32 }

#[no_mangle]
pub unsafe fn ram_stats() -> u32 {
    STATS.pool_slots = POOL_SLOTS;
    STATS.free_slots = FREE_SLOTS;
    STATS.dirty_slots = (PINNED_EXTENTS..POOL_SLOTS)
        .filter(|&slot| SLOT_FLAGS[slot as usize] & (SLOT_USED | SLOT_DIRTY) == SLOT_USED | SLOT_DIRTY)
        .count() as u32;
    &raw mut STATS as u32
}

fn is_vga_window(extent: u32) -> bool { extent >= VGA_FIRST_EXTENT && extent < VGA_END_EXTENT }

unsafe fn is_stored(extent: u32) -> bool { EXTENT_STORED[(extent >> 3) as usize] & 1 << (extent & 7) != 0 }

unsafe fn set_stored(extent: u32) { EXTENT_STORED[(extent >> 3) as usize] |= 1 << (extent & 7) }

/// Convert a guest physical address to a host address. `None` means that the
/// extent is not resident and no slot is free for it.
#[inline]
pub unsafe fn host(gpa: u32, for_writing: bool) -> Option<u32> {
    let extent = gpa >> EXTENT_SHIFT;
    if extent >= LOGICAL_EXTENTS {
        return Some(gpa);
    }
    let slot = match EXTENT_SLOT[extent as usize] {
        NOT_RESIDENT => fault(extent)?,
        slot => slot as u32 - 1,
    };
    SLOT_FLAGS[slot as usize] |= SLOT_REFERENCED | if for_writing { SLOT_DIRTY } else { 0 };
    SLOT_EPOCH[slot as usize] = EPOCH;
    SLOT_PAGES_USED[slot as usize] |= 1 << (gpa >> 12 & (PAGES_PER_EXTENT - 1));
    Some(slot << EXTENT_SHIFT | gpa & (EXTENT_SIZE - 1))
}

/// Mark the extent behind a host address as in use until the next safe point.
#[inline]
pub unsafe fn touch(host_address: u32) {
    let slot = host_address >> EXTENT_SHIFT;
    if slot < POOL_SLOTS {
        SLOT_EPOCH[slot as usize] = EPOCH;
    }
}

#[cold]
unsafe fn fault(extent: u32) -> Option<u32> {
    let slot = if OVERCOMMITTED { allocate_slot(extent)? } else { extent };
    FREE_SLOTS -= 1;
    let host = memory::mem8 as u32 + (slot << EXTENT_SHIFT);
    if is_stored(extent) && ext::ram_load(extent, host) != 0 {
        cpu::count_work(LOAD_WORK);
        STATS.loads += 1;
    }
    else {
        if SLOT_FLAGS[slot as usize] & SLOT_STALE != 0 {
            ptr::write_bytes(host as *mut u8, 0, EXTENT_SIZE as usize);
        }
        STATS.zero_fills += 1;
    }
    SLOT_EXTENT[slot as usize] = extent;
    SLOT_FLAGS[slot as usize] = SLOT_USED;
    EXTENT_SLOT[extent as usize] = slot as u16 + 1;
    Some(slot)
}

/// Find a free slot. An extent goes to the slot at its own offset while that
/// slot is free, which keeps host address == guest physical address for as much
/// of the guest as possible.
unsafe fn allocate_slot(extent: u32) -> Option<u32> {
    if NO_RESTART == 0 && IN_MAIN_LOOP {
        if FREE_SLOTS <= RESERVE {
            return None;
        }
    }
    else if FREE_SLOTS == 0 && evict(COMMITTED_REFILL, false, false) == 0 {
        panic!("guest RAM pool exhausted inside one instruction");
    }

    if extent < POOL_SLOTS && SLOT_FLAGS[extent as usize] & SLOT_USED == 0 {
        return Some(extent);
    }
    loop {
        let slot = FREE_SCAN;
        FREE_SCAN = if slot + 1 == POOL_SLOTS { PINNED_EXTENTS } else { slot + 1 };
        if SLOT_FLAGS[slot as usize] & SLOT_USED == 0 {
            return Some(slot);
        }
    }
}

/// Free up to `count` slots. With `flush_tlb` false, only extents that no TLB
/// entry maps and that were not touched since the last safe point are taken, so
/// every live host address stays valid. With `within_write_budget`, extents with
/// unsaved content are taken only while the host takes writes. Returns the
/// number of slots freed.
unsafe fn evict(count: u32, flush_tlb: bool, within_write_budget: bool) -> u32 {
    if flush_tlb {
        cpu::full_clear_tlb();
        STATS.tlb_flushes += 1;
    }
    else {
        #[allow(static_mut_refs)]
        SLOT_IN_TLB.fill(0);
        for i in 0..cpu::valid_tlb_entries_count {
            let page = cpu::valid_tlb_entries[i as usize];
            let entry = cpu::tlb_data[page as usize];
            if entry != 0 && entry & cpu::TLB_IN_MAPPED_RANGE == 0 {
                let host = (entry as u32 & !0xFFF ^ (page as u32) << 12) - memory::mem8 as u32;
                SLOT_IN_TLB[(host >> EXTENT_SHIFT) as usize] = 1;
            }
        }
    }

    let mut freed = 0;
    // Two turns of the clock: the first clears reference bits, the second takes
    // what was not referenced again.
    for _ in 0..2 * (POOL_SLOTS - PINNED_EXTENTS) {
        if freed == count {
            break;
        }
        let slot = CLOCK_HAND;
        CLOCK_HAND = if slot + 1 == POOL_SLOTS { PINNED_EXTENTS } else { slot + 1 };

        let flags = SLOT_FLAGS[slot as usize];
        if flags & SLOT_USED == 0 {
            continue;
        }
        if !flush_tlb && (SLOT_IN_TLB[slot as usize] != 0 || SLOT_EPOCH[slot as usize] == EPOCH) {
            continue;
        }
        if flags & SLOT_REFERENCED != 0 {
            SLOT_FLAGS[slot as usize] = flags & !SLOT_REFERENCED;
            continue;
        }

        let extent = SLOT_EXTENT[slot as usize];
        if flags & SLOT_DIRTY != 0 {
            if within_write_budget && WRITES_SINCE_SYNC >= WRITES_PER_SYNC {
                continue;
            }
            ext::ram_store(extent, memory::mem8 as u32 + (slot << EXTENT_SHIFT));
            cpu::count_work(STORE_WORK);
            set_stored(extent);
            WRITES_SINCE_SYNC += 1;
            STATS.evictions_written += 1;
        }
        for page in 0..PAGES_PER_EXTENT {
            let page = Page::page_of((slot << EXTENT_SHIFT) + (page << 12));
            if jit::jit_page_has_code(page) {
                jit::jit_dirty_page(page);
                STATS.evicted_code_pages += 1;
            }
        }
        STATS.evicted_pages_used += SLOT_PAGES_USED[slot as usize].count_ones();
        SLOT_PAGES_USED[slot as usize] = 0;
        EXTENT_SLOT[extent as usize] = NOT_RESIDENT;
        SLOT_FLAGS[slot as usize] = SLOT_STALE;
        FREE_SLOTS += 1;
        STATS.evictions += 1;
        freed += 1;
    }
    freed
}

#[cold]
unsafe fn refill() {
    let wanted = (RESERVE + REFILL).saturating_sub(FREE_SLOTS);
    let freed = evict(wanted, false, true);
    if freed < wanted {
        evict(wanted - freed, true, true);
    }
    REFILL_REQUESTED = false;
}

/// The guest cannot continue until the host has made the extents durable that
/// eviction gave it. The main loop returns to the host for that.
pub unsafe fn host_sync_needed() -> bool {
    OVERCOMMITTED && FREE_SLOTS <= RESERVE && WRITES_SINCE_SYNC >= WRITES_PER_SYNC
}

/// The host has made durable what it was given to store.
#[no_mangle]
pub unsafe fn ram_writes_synced() { WRITES_SINCE_SYNC = 0 }

/// No host address is live here: the free list may be refilled and the TLB
/// flushed for it.
#[inline]
pub unsafe fn safe_point() {
    EPOCH = EPOCH.wrapping_add(1);
    if OVERCOMMITTED && (REFILL_REQUESTED || FREE_SLOTS <= RESERVE) {
        refill();
    }
}

pub unsafe fn set_in_main_loop(in_main_loop: bool) { IN_MAIN_LOOP = in_main_loop }

/// Abandon the current instruction because `host()` had no slot. The caller
/// returns `Err(())`; the instruction runs again after the next safe point.
#[cold]
pub unsafe fn restart_instruction(jit: bool) {
    REFILL_REQUESTED = true;
    STATS.restarts += 1;
    if jit {
        cpu::jit_exit_reason = cpu::JitExitReason::RamRefillBail;
    }
    else {
        *crate::cpu::global_pointers::instruction_pointer = *crate::cpu::global_pointers::previous_ip;
        // The interpreter leaves its loop: it would run the instruction again and again, up to
        // its limit of iterations, before it got to the safe point that frees a slot
        cpu::jit_block_boundary = true;
    }
}

/// Run `f` in a section that cannot abandon the current instruction.
#[inline]
pub unsafe fn without_restart<T>(f: impl FnOnce() -> T) -> T {
    NO_RESTART += 1;
    let result = f();
    NO_RESTART -= 1;
    result
}

/// `host()` for code that has committed to its instruction and cannot abandon it.
pub unsafe fn host_committed(gpa: u32, for_writing: bool) -> u32 {
    without_restart(|| host(gpa, for_writing)).unwrap()
}

/// Device access to guest memory: the host address of `gpa`, valid until the
/// next call into this module or into guest execution.
#[no_mangle]
pub unsafe fn ram_host(gpa: u32, for_writing: bool) -> u32 {
    if !IN_MAIN_LOOP {
        safe_point();
    }
    let extent = gpa >> EXTENT_SHIFT;
    if extent >= LOGICAL_EXTENTS {
        return gpa;
    }
    // The address is only good until the next call, so the extent must not count as in use
    // until the next safe point: a device that fills more memory than the pool holds, piece
    // by piece, would find nothing left to evict. An extent that the cpu uses stays in use
    let in_use = match EXTENT_SLOT[extent as usize] {
        NOT_RESIDENT => false,
        slot => SLOT_EPOCH[slot as usize - 1] == EPOCH,
    };
    let host = host_committed(gpa, for_writing);
    if !in_use {
        SLOT_EPOCH[(host >> EXTENT_SHIFT) as usize] = EPOCH.wrapping_sub(1);
    }
    host
}

const DIRTY_BATCH: usize = 64;
/// Pairs of (extent, host address) filled by `ram_take_dirty`.
static mut DIRTY_LIST: [u32; 2 * DIRTY_BATCH] = [0; 2 * DIRTY_BATCH];

#[no_mangle]
pub unsafe fn ram_dirty_list() -> u32 { &raw mut DIRTY_LIST as u32 }

/// Checkpoint: list up to `max` extents with unsaved content in
/// `ram_dirty_list` (at most one batch) and mark them saved. Returns how many;
/// the caller stores each and calls again until it gets zero. The TLB is
/// flushed, so the next write to a listed extent marks it again. The first
/// megabyte is not listed; the caller saves it with every checkpoint.
#[no_mangle]
pub unsafe fn ram_take_dirty(max: u32) -> u32 {
    let max = usize::min(max as usize, DIRTY_BATCH);
    let mut count = 0;
    for slot in PINNED_EXTENTS..POOL_SLOTS {
        if count == max {
            break;
        }
        let flags = SLOT_FLAGS[slot as usize];
        if flags & (SLOT_USED | SLOT_DIRTY) == SLOT_USED | SLOT_DIRTY {
            let extent = SLOT_EXTENT[slot as usize];
            SLOT_FLAGS[slot as usize] = flags & !SLOT_DIRTY;
            set_stored(extent);
            DIRTY_LIST[2 * count] = extent;
            DIRTY_LIST[2 * count + 1] = slot << EXTENT_SHIFT;
            count += 1;
        }
    }
    if count != 0 {
        cpu::full_clear_tlb();
    }
    count as u32
}

// Guest memory access for devices. Every address is a guest physical address;
// a value may cross into the next extent.

#[no_mangle]
pub unsafe fn guest_read8(gpa: u32) -> i32 { memory::read8(ram_host(gpa, false)) }

#[no_mangle]
pub unsafe fn guest_read16(gpa: u32) -> i32 {
    if gpa & (EXTENT_SIZE - 1) == EXTENT_SIZE - 1 {
        guest_read8(gpa) | guest_read8(gpa.wrapping_add(1)) << 8
    }
    else {
        memory::read16(ram_host(gpa, false))
    }
}

#[no_mangle]
pub unsafe fn guest_read32s(gpa: u32) -> i32 {
    if gpa & (EXTENT_SIZE - 1) > EXTENT_SIZE - 4 {
        guest_read16(gpa) | guest_read16(gpa.wrapping_add(2)) << 16
    }
    else {
        memory::read32s(ram_host(gpa, false))
    }
}

#[no_mangle]
pub unsafe fn guest_write8(gpa: u32, value: i32) { memory::write8(ram_host(gpa, true), value) }

#[no_mangle]
pub unsafe fn guest_write16(gpa: u32, value: i32) {
    if gpa & (EXTENT_SIZE - 1) == EXTENT_SIZE - 1 {
        guest_write8(gpa, value);
        guest_write8(gpa.wrapping_add(1), value >> 8);
    }
    else {
        memory::write16(ram_host(gpa, true), value)
    }
}

#[no_mangle]
pub unsafe fn guest_write32(gpa: u32, value: i32) {
    if gpa & (EXTENT_SIZE - 1) > EXTENT_SIZE - 4 {
        guest_write16(gpa, value);
        guest_write16(gpa.wrapping_add(2), value >> 16);
    }
    else {
        memory::write32(ram_host(gpa, true), value)
    }
}
