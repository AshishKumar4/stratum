//! Guest RAM, paged.
//!
//! The guest sees `logical` bytes of RAM. The host keeps a pool of 4 KiB frames
//! in wasm linear memory starting at `memory::mem8`. When the pool is as large
//! as the logical size, every page lives at its own offset and this module
//! does no work after startup. When the pool is smaller, pages are loaded
//! from and written to a backing store on demand.
//!
//! A frame holds one page of the guest, not more: a guest uses few of the pages
//! that lie next to each other. With units of 64 KiB, a desktop Linux had used
//! 2 of 16 pages when a unit left the pool, and the pool held an eighth of
//! what it could.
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
//! page, so code may keep one across further translations:
//!
//! - a TLB entry maps into the page,
//! - `host()` returned it since the last safe point,
//! - the page is pinned (the first megabyte).
//!
//! Instruction execution never evicts. It takes a free frame, and when only the
//! reserve is left it abandons the instruction the way a page fault does; the
//! main loop refills the free list at the next safe point and the instruction
//! runs again. Interrupt delivery and device access cannot be abandoned. They
//! use the reserve and, when that is empty, evict pages that no TLB entry
//! maps and that were not touched since the last safe point.
//!
//! A safe point is a moment when no host address is live: between two units of
//! guest execution in the main loop, and any device access that arrives while
//! the main loop is not running.
//!
//! A store that is still filled. A guest that continues from a copy of another
//! can run before its host has all of the copy (`ram_set_filling`): the host
//! says which pages it does not have yet (`ram_pending`), and guest execution
//! waits for one where it touches it (`ram_await`). The host suspends the
//! WebAssembly stack for that, which works only where no frame of the host
//! lies between the main loop and the fault. So while the store is filled,
//! nothing that the host calls from inside the main loop may touch a page that
//! can be pending:
//!
//! - a write that makes a device of the host copy guest memory waits for that
//!   memory first (`IO.register_write_copying` in io.js, starter.js): the
//!   device says which, and where it cannot, for the whole store,
//! - interrupts that a device raises are delivered by the main loop, not
//!   inside the call of the device (`handle_irqs_from_device` in cpu.rs). A
//!   device of the host may also act while the main loop is suspended, in the
//!   middle of an instruction: delivery there would change the cpu under it.
//!
//! A page that is needed elsewhere all the same ends the guest with an error
//! of the host (`ram_unavailable`), never with wrong content.

use crate::cpu::cpu;
use crate::cpu::global_pointers::{memory_size, tlb_data};
use crate::cpu::memory;
use crate::jit;
use crate::page::Page;

use std::ptr;

mod ext {
    #[link(wasm_import_module = "env")]
    extern "C" {
        /// Copy the stored page into wasm memory at `ptr`. Returns 0 when the
        /// store holds nothing for it (the page reads as zeros).
        pub fn ram_load(page: u32, ptr: u32) -> i32;
        /// Persist the page at `ptr`.
        pub fn ram_store(page: u32, ptr: u32);
        /// Nonzero while the store does not know yet what the page holds (see `ram_set_filling`).
        pub fn ram_pending(page: u32) -> i32;
        /// Returns when the store knows the page. The host suspends the WebAssembly stack for
        /// it, which it can only do where no call of the host lies below (see `fault`).
        pub fn ram_await(page: u32);
        /// A page that is pending was needed where nothing can wait. Does not return.
        pub fn ram_unavailable(page: u32);
    }
}

pub const PAGE_SHIFT: u32 = 12;
pub const PAGE_SIZE: u32 = 1 << PAGE_SHIFT;
const MAX_PAGES: usize = 1 << (32 - PAGE_SHIFT);

/// The first megabyte never moves: BIOS data, the VGA window and the option
/// ROMs are addressed directly by device code.
const PINNED_PAGES: u32 = 0x100000 >> PAGE_SHIFT;
const VGA_FIRST_PAGE: u32 = 0xA0000 >> PAGE_SHIFT;
const VGA_END_PAGE: u32 = 0xC0000 >> PAGE_SHIFT;

/// Free frames kept back for interrupt delivery and device access.
const RESERVE: u32 = 256;
/// How many frames those free at once when the reserve is used up. Each may be
/// a write to the store that the host cannot make durable before they return.
const COMMITTED_REFILL: u32 = 64;
/// The safe point refills the free list up to this many frames above the reserve.
const REFILL: u32 = 512;

const FRAME_USED: u8 = 1 << 0;
const FRAME_DIRTY: u8 = 1 << 1;
const FRAME_REFERENCED: u8 = 1 << 2;
const FRAME_STALE: u8 = 1 << 3;

/// A host takes this many pages to store before it has to make them durable
/// (`ram_writes_synced`). Until then, eviction leaves pages with unsaved
/// content where they are. A host that stores neighbours together may have
/// to write a whole group of them for each.
const WRITES_PER_SYNC: u32 = 64;

/// What it costs the host to load a page from the store and to store one,
/// in instructions (see cpu::count_work): about 0.03 and 0.05 ms.
const LOAD_WORK: u32 = 300;
const STORE_WORK: u32 = 500;

const NOT_RESIDENT: u32 = 0;

/// Frame index plus one for every page of the guest, or `NOT_RESIDENT`.
static mut PAGE_FRAME: Vec<u32> = Vec::new();
/// One bit per page: the backing store holds content for it.
static mut PAGE_STORED: [u8; MAX_PAGES / 8] = [0; MAX_PAGES / 8];

static mut FRAME_PAGE: Vec<u32> = Vec::new();
static mut FRAME_FLAGS: Vec<u8> = Vec::new();
static mut FRAME_EPOCH: Vec<u32> = Vec::new();
/// Scratch for eviction: frames that a TLB entry maps into.
static mut FRAME_IN_TLB: Vec<u8> = Vec::new();

static mut LOGICAL_PAGES: u32 = 0;
static mut POOL_FRAMES: u32 = 0;
/// The pool is smaller than the guest's RAM, so pages compete for frames.
static mut OVERCOMMITTED: bool = false;
static mut FREE_FRAMES: u32 = 0;
static mut FREE_SCAN: u32 = 0;
static mut CLOCK_HAND: u32 = 0;
/// Where `ram_take_dirty` goes on.
static mut DIRTY_CURSOR: u32 = 0;
static mut EPOCH: u32 = 1;
static mut REFILL_REQUESTED: bool = false;
static mut WRITES_SINCE_SYNC: u32 = 0;
/// Depth of sections that cannot abandon the current instruction.
static mut NO_RESTART: u32 = 0;
/// True inside the main loop, where host addresses may be live.
static mut IN_MAIN_LOOP: bool = false;
/// The host still fills its store, for a guest that continues from a copy of another: a stored
/// page may be pending.
static mut FILLING: bool = false;
/// The host has finished filling: `FILLING` ends with the next call of the main loop.
static mut FILLING_ENDS: bool = false;
/// Depth of device accesses: calls of the host into this module.
static mut DEVICE_ACCESS: u32 = 0;

#[repr(C)]
pub struct Stats {
    pub pool_frames: u32,
    pub free_frames: u32,
    pub dirty_frames: u32,
    pub loads: u32,
    pub zero_fills: u32,
    pub evictions: u32,
    pub evictions_written: u32,
    pub restarts: u32,
    pub tlb_flushes: u32,
    /// Pages with compiled code that left the pool: their code is generated again
    pub evicted_code_pages: u32,
}

static mut STATS: Stats = Stats {
    pool_frames: 0,
    free_frames: 0,
    dirty_frames: 0,
    loads: 0,
    zero_fills: 0,
    evictions: 0,
    evictions_written: 0,
    restarts: 0,
    tlb_flushes: 0,
    evicted_code_pages: 0,
};

/// Set up the pool. `memory::allocate_memory` has allocated `pool_frames`
/// pages; the guest sees `logical_pages`.
#[no_mangle]
pub unsafe fn ram_init(logical_pages: u32, pool_frames: u32) {
    assert!(pool_frames <= logical_pages, "RAM pool larger than guest RAM");
    assert!(logical_pages as usize <= MAX_PAGES);
    assert!(pool_frames >= PINNED_PAGES);
    assert!(*memory_size == pool_frames << PAGE_SHIFT);

    LOGICAL_PAGES = logical_pages;
    POOL_FRAMES = pool_frames;
    OVERCOMMITTED = pool_frames < logical_pages;
    assert!(
        !OVERCOMMITTED || pool_frames >= PINNED_PAGES + 2 * (RESERVE + REFILL),
        "RAM pool too small to page"
    );
    PAGE_FRAME = vec![NOT_RESIDENT; logical_pages as usize];
    FRAME_PAGE = vec![0; pool_frames as usize];
    FRAME_FLAGS = vec![0; pool_frames as usize];
    FRAME_EPOCH = vec![0; pool_frames as usize];
    FRAME_IN_TLB = vec![0; pool_frames as usize];
    FREE_FRAMES = pool_frames - PINNED_PAGES;
    FREE_SCAN = PINNED_PAGES;
    CLOCK_HAND = PINNED_PAGES;
    DIRTY_CURSOR = PINNED_PAGES;

    for page in 0..PINNED_PAGES {
        FRAME_PAGE[page as usize] = page;
        FRAME_FLAGS[page as usize] = FRAME_USED;
        PAGE_FRAME[page as usize] = page + 1;
    }
}

/// Forget every page that is not pinned and take the pinned ones from the
/// store. The caller has filled the stored bitmap (`ram_stored_bitmap`) with
/// the pages of the checkpoint it restores.
#[no_mangle]
pub unsafe fn ram_restore() {
    for frame in PINNED_PAGES..POOL_FRAMES {
        let flags = FRAME_FLAGS[frame as usize];
        if flags & FRAME_USED != 0 {
            PAGE_FRAME[FRAME_PAGE[frame as usize] as usize] = NOT_RESIDENT;
            FRAME_FLAGS[frame as usize] = FRAME_STALE;
        }
    }
    FREE_FRAMES = POOL_FRAMES - PINNED_PAGES;
    FREE_SCAN = PINNED_PAGES;
    CLOCK_HAND = PINNED_PAGES;

    for page in 0..PINNED_PAGES {
        if is_vga_window(page) {
            continue;
        }
        let host = memory::mem8 as u32 + (page << PAGE_SHIFT);
        if !is_stored(page) || ext::ram_load(page, host) == 0 {
            ptr::write_bytes(host as *mut u8, 0, PAGE_SIZE as usize);
        }
    }

    cpu::full_clear_tlb();
    jit::jit_clear_cache_js();
}

#[no_mangle]
pub unsafe fn ram_stored_bitmap() -> u32 { &raw mut PAGE_STORED as u32 }

/// Scratch for `ram_resident_bitmap`.
static mut PAGE_RESIDENT: [u8; MAX_PAGES / 8] = [0; MAX_PAGES / 8];

/// One bit per page: the page is in the pool, so the guest used it of late. Valid until the
/// next call.
#[no_mangle]
pub unsafe fn ram_resident_bitmap() -> u32 {
    #[allow(static_mut_refs)]
    PAGE_RESIDENT.fill(0);
    for page in 0..LOGICAL_PAGES {
        if PAGE_FRAME[page as usize] != NOT_RESIDENT {
            PAGE_RESIDENT[(page >> 3) as usize] |= 1 << (page & 7);
        }
    }
    &raw mut PAGE_RESIDENT as u32
}

#[no_mangle]
pub unsafe fn ram_stats() -> u32 {
    STATS.pool_frames = POOL_FRAMES;
    STATS.free_frames = FREE_FRAMES;
    STATS.dirty_frames = (PINNED_PAGES..POOL_FRAMES)
        .filter(|&frame| FRAME_FLAGS[frame as usize] & (FRAME_USED | FRAME_DIRTY) == FRAME_USED | FRAME_DIRTY)
        .count() as u32;
    &raw mut STATS as u32
}

fn is_vga_window(page: u32) -> bool { page >= VGA_FIRST_PAGE && page < VGA_END_PAGE }

unsafe fn is_stored(page: u32) -> bool { PAGE_STORED[(page >> 3) as usize] & 1 << (page & 7) != 0 }

unsafe fn set_stored(page: u32) { PAGE_STORED[(page >> 3) as usize] |= 1 << (page & 7) }

/// Convert a guest physical address to a host address. `None` means that the
/// page is not resident and no frame is free for it.
#[inline]
pub unsafe fn host(gpa: u32, for_writing: bool) -> Option<u32> {
    let page = gpa >> PAGE_SHIFT;
    if page >= LOGICAL_PAGES {
        return Some(gpa);
    }
    let frame = match PAGE_FRAME[page as usize] {
        NOT_RESIDENT => fault(page)?,
        frame => frame - 1,
    };
    FRAME_FLAGS[frame as usize] |= FRAME_REFERENCED | if for_writing { FRAME_DIRTY } else { 0 };
    FRAME_EPOCH[frame as usize] = EPOCH;
    Some(frame << PAGE_SHIFT | gpa & (PAGE_SIZE - 1))
}

/// Mark the page behind a host address as in use until the next safe point.
#[inline]
pub unsafe fn touch(host_address: u32) {
    let frame = host_address >> PAGE_SHIFT;
    if frame < POOL_FRAMES {
        FRAME_EPOCH[frame as usize] = EPOCH;
    }
}

#[cold]
unsafe fn fault(page: u32) -> Option<u32> {
    if FILLING && is_stored(page) && ext::ram_pending(page) != 0 {
        // Guest execution waits, whatever it is in the middle of: the host suspends the whole
        // stack. A device of the host that got here cannot be suspended; the host keeps its
        // devices from guest memory while it fills the store
        if IN_MAIN_LOOP && DEVICE_ACCESS == 0 {
            ext::ram_await(page)
        }
        else {
            ext::ram_unavailable(page)
        }
    }
    let frame = if OVERCOMMITTED { allocate_frame(page)? } else { page };
    FREE_FRAMES -= 1;
    let host = memory::mem8 as u32 + (frame << PAGE_SHIFT);
    if is_stored(page) && ext::ram_load(page, host) != 0 {
        cpu::count_work(LOAD_WORK);
        STATS.loads += 1;
    }
    else {
        if FRAME_FLAGS[frame as usize] & FRAME_STALE != 0 {
            ptr::write_bytes(host as *mut u8, 0, PAGE_SIZE as usize);
        }
        STATS.zero_fills += 1;
    }
    FRAME_PAGE[frame as usize] = page;
    FRAME_FLAGS[frame as usize] = FRAME_USED;
    PAGE_FRAME[page as usize] = frame + 1;
    Some(frame)
}

/// Find a free frame. A page goes to the frame at its own offset while that
/// frame is free, which keeps host address == guest physical address for as much
/// of the guest as possible.
unsafe fn allocate_frame(page: u32) -> Option<u32> {
    if NO_RESTART == 0 && IN_MAIN_LOOP {
        if FREE_FRAMES <= RESERVE {
            return None;
        }
    }
    else if FREE_FRAMES == 0 && evict(COMMITTED_REFILL, false, false) == 0 {
        panic!("guest RAM pool exhausted inside one instruction");
    }

    if page < POOL_FRAMES && FRAME_FLAGS[page as usize] & FRAME_USED == 0 {
        return Some(page);
    }
    loop {
        let frame = FREE_SCAN;
        FREE_SCAN = if frame + 1 == POOL_FRAMES { PINNED_PAGES } else { frame + 1 };
        if FRAME_FLAGS[frame as usize] & FRAME_USED == 0 {
            return Some(frame);
        }
    }
}

/// Free up to `count` frames. With `flush_tlb` false, only pages that no TLB
/// entry maps and that were not touched since the last safe point are taken, so
/// every live host address stays valid. With `within_write_budget`, pages with
/// unsaved content are taken only while the host takes writes. Returns the
/// number of frames freed.
unsafe fn evict(count: u32, flush_tlb: bool, within_write_budget: bool) -> u32 {
    if flush_tlb {
        cpu::full_clear_tlb();
        STATS.tlb_flushes += 1;
    }
    else {
        #[allow(static_mut_refs)]
        FRAME_IN_TLB.fill(0);
        for i in 0..cpu::valid_tlb_entries_count {
            let virtual_page = cpu::valid_tlb_entries[i as usize];
            let entry = (*tlb_data)[virtual_page as usize];
            if entry != 0 && entry & cpu::TLB_IN_MAPPED_RANGE == 0 {
                let host = (entry as u32 & !0xFFF ^ (virtual_page as u32) << 12) - memory::mem8 as u32;
                FRAME_IN_TLB[(host >> PAGE_SHIFT) as usize] = 1;
            }
        }
    }

    let mut freed = 0;
    // Two turns of the clock: the first clears reference bits, the second takes
    // what was not referenced again.
    for _ in 0..2 * (POOL_FRAMES - PINNED_PAGES) {
        if freed == count {
            break;
        }
        let frame = CLOCK_HAND;
        CLOCK_HAND = if frame + 1 == POOL_FRAMES { PINNED_PAGES } else { frame + 1 };

        let flags = FRAME_FLAGS[frame as usize];
        if flags & FRAME_USED == 0 {
            continue;
        }
        if !flush_tlb && (FRAME_IN_TLB[frame as usize] != 0 || FRAME_EPOCH[frame as usize] == EPOCH) {
            continue;
        }
        if flags & FRAME_REFERENCED != 0 {
            FRAME_FLAGS[frame as usize] = flags & !FRAME_REFERENCED;
            continue;
        }

        let page = FRAME_PAGE[frame as usize];
        if flags & FRAME_DIRTY != 0 {
            if within_write_budget && WRITES_SINCE_SYNC >= WRITES_PER_SYNC {
                continue;
            }
            ext::ram_store(page, memory::mem8 as u32 + (frame << PAGE_SHIFT));
            cpu::count_work(STORE_WORK);
            set_stored(page);
            WRITES_SINCE_SYNC += 1;
            STATS.evictions_written += 1;
        }
        // The compiled code of the page goes with it: it is generated again when the page is back
        let code_page = Page::page_of(frame << PAGE_SHIFT);
        if jit::jit_page_has_code(code_page) {
            jit::jit_dirty_page(code_page);
            STATS.evicted_code_pages += 1;
        }
        PAGE_FRAME[page as usize] = NOT_RESIDENT;
        FRAME_FLAGS[frame as usize] = FRAME_STALE;
        FREE_FRAMES += 1;
        STATS.evictions += 1;
        freed += 1;
    }
    freed
}

#[cold]
unsafe fn refill() {
    let wanted = (RESERVE + REFILL).saturating_sub(FREE_FRAMES);
    let freed = evict(wanted, false, true);
    if freed < wanted {
        evict(wanted - freed, true, true);
    }
    REFILL_REQUESTED = false;
}

/// The guest cannot continue until the host has made the pages durable that
/// eviction gave it. The main loop returns to the host for that.
pub unsafe fn host_sync_needed() -> bool {
    OVERCOMMITTED && FREE_FRAMES <= RESERVE && WRITES_SINCE_SYNC >= WRITES_PER_SYNC
}

/// The host has made durable what it was given to store.
#[no_mangle]
pub unsafe fn ram_writes_synced() { WRITES_SINCE_SYNC = 0 }

/// The host fills its store while the guest runs, or has finished (see `fault`). That it has
/// finished counts from the next call of the main loop: the call that is in progress may be
/// suspended in the middle of an instruction, and everything that is deferred for a store that
/// is filled stays deferred until that call has returned (`handle_irqs_from_device` in cpu.rs).
#[no_mangle]
pub unsafe fn ram_set_filling(filling: bool) {
    FILLING |= filling;
    FILLING_ENDS = !filling;
}

pub unsafe fn filling() -> bool { FILLING }

/// No host address is live here: the free list may be refilled and the TLB
/// flushed for it.
#[inline]
pub unsafe fn safe_point() {
    EPOCH = EPOCH.wrapping_add(1);
    if OVERCOMMITTED && (REFILL_REQUESTED || FREE_FRAMES <= RESERVE) {
        refill();
    }
}

pub unsafe fn set_in_main_loop(in_main_loop: bool) {
    IN_MAIN_LOOP = in_main_loop;
    if in_main_loop && FILLING_ENDS {
        FILLING = false;
        FILLING_ENDS = false;
    }
}

/// Abandon the current instruction because `host()` had no frame. The caller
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
        // its limit of iterations, before it got to the safe point that frees a frame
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
    let page = gpa >> PAGE_SHIFT;
    if page >= LOGICAL_PAGES {
        return gpa;
    }
    // The address is only good until the next call, so the page must not count as in use
    // until the next safe point: a device that fills more memory than the pool holds, piece
    // by piece, would find nothing left to evict. A page that the cpu uses stays in use
    let in_use = match PAGE_FRAME[page as usize] {
        NOT_RESIDENT => false,
        frame => FRAME_EPOCH[frame as usize - 1] == EPOCH,
    };
    DEVICE_ACCESS += 1;
    let host = host_committed(gpa, for_writing);
    DEVICE_ACCESS -= 1;
    if !in_use {
        FRAME_EPOCH[(host >> PAGE_SHIFT) as usize] = EPOCH.wrapping_sub(1);
    }
    host
}

const DIRTY_BATCH: usize = 1024;
/// Pairs of (page, host address) filled by `ram_take_dirty`.
static mut DIRTY_LIST: [u32; 2 * DIRTY_BATCH] = [0; 2 * DIRTY_BATCH];

#[no_mangle]
pub unsafe fn ram_dirty_list() -> u32 { &raw mut DIRTY_LIST as u32 }

/// Checkpoint: list up to `max` pages with unsaved content in
/// `ram_dirty_list` (at most one batch) and mark them saved. Returns how many;
/// the caller stores each and calls again until it gets zero. The TLB is
/// flushed, so the next write to a listed page marks it again. The first
/// megabyte is not listed; the caller saves it with every checkpoint.
///
/// The pages come in their order in guest memory, from where the last call
/// stopped: a host that stores pages near each other together gets them together.
#[no_mangle]
pub unsafe fn ram_take_dirty(max: u32) -> u32 {
    let max = usize::min(max as usize, DIRTY_BATCH);
    let mut count = 0;
    for _ in PINNED_PAGES..LOGICAL_PAGES {
        if count == max {
            break;
        }
        let page = DIRTY_CURSOR;
        DIRTY_CURSOR = if page + 1 == LOGICAL_PAGES { PINNED_PAGES } else { page + 1 };

        let frame = match PAGE_FRAME[page as usize] {
            NOT_RESIDENT => continue,
            frame => frame - 1,
        };
        let flags = FRAME_FLAGS[frame as usize];
        if flags & FRAME_DIRTY != 0 {
            FRAME_FLAGS[frame as usize] = flags & !FRAME_DIRTY;
            set_stored(page);
            DIRTY_LIST[2 * count] = page;
            DIRTY_LIST[2 * count + 1] = frame << PAGE_SHIFT;
            count += 1;
        }
    }
    if count != 0 {
        cpu::full_clear_tlb();
    }
    count as u32
}

// Guest memory access for devices. Every address is a guest physical address;
// a value may cross into the next page.

#[no_mangle]
pub unsafe fn guest_read8(gpa: u32) -> i32 { memory::read8(ram_host(gpa, false)) }

#[no_mangle]
pub unsafe fn guest_read16(gpa: u32) -> i32 {
    if gpa & (PAGE_SIZE - 1) == PAGE_SIZE - 1 {
        guest_read8(gpa) | guest_read8(gpa.wrapping_add(1)) << 8
    }
    else {
        memory::read16(ram_host(gpa, false))
    }
}

#[no_mangle]
pub unsafe fn guest_read32s(gpa: u32) -> i32 {
    if gpa & (PAGE_SIZE - 1) > PAGE_SIZE - 4 {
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
    if gpa & (PAGE_SIZE - 1) == PAGE_SIZE - 1 {
        guest_write8(gpa, value);
        guest_write8(gpa.wrapping_add(1), value >> 8);
    }
    else {
        memory::write16(ram_host(gpa, true), value)
    }
}

#[no_mangle]
pub unsafe fn guest_write32(gpa: u32, value: i32) {
    if gpa & (PAGE_SIZE - 1) > PAGE_SIZE - 4 {
        guest_write16(gpa, value);
        guest_write16(gpa.wrapping_add(2), value >> 16);
    }
    else {
        memory::write32(ram_host(gpa, true), value)
    }
}
