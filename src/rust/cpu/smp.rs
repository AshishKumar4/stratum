//! Several cpus, executed one at a time.
//!
//! The emulator has one set of cpu registers, at fixed addresses in wasm memory
//! (global_pointers.rs). With more than one cpu, those addresses hold the cpu
//! that executes, and the registers of the others are kept here. The main loop
//! gives every cpu that has something to execute a turn of one time slice.
//!
//! All cpus share memory, the JIT (compiled code depends on the code and the
//! cpu mode, not on the cpu) and the devices. Each has its own local APIC
//! (apic.rs). The TLB belongs to the cpu that executes and is emptied when
//! another one takes over.
//!
//! A cpu other than the first starts in wait-for-startup: it executes nothing
//! until another cpu sends it a startup IPI. Its registers are those after
//! reset, halted and with interrupts off, so that nothing but the startup runs
//! it.

use crate::cpu::cpu::{self, FLAG_INTERRUPT};
use crate::cpu::global_pointers::*;
use crate::cpu::{apic, fpu, pic};

use std::ptr;

pub const MAX_CPUS: usize = 8;

// The registers of a cpu: everything from reg8 to the end of pat
const STATE_START: usize = 64;
const STATE_END: usize = 1296;
const STATE_SIZE: usize = STATE_END - STATE_START;

const NO_STARTUP: i16 = -1;

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct CpuState([u8; STATE_SIZE]);

// Saved and restored as a whole with the machine state (smp_state_addr)
#[repr(C)]
struct Smp {
    cpu_count: u32,
    current: u32,
    waiting_for_startup: [u8; MAX_CPUS],
    pending_init: [u8; MAX_CPUS],
    pending_nmi: [u8; MAX_CPUS],
    pending_startup: [i16; MAX_CPUS],
    reset_state: CpuState,
    // Not meaningful for the cpu that executes
    states: [CpuState; MAX_CPUS],
}

static mut SMP: Smp = Smp {
    cpu_count: 1,
    current: 0,
    waiting_for_startup: [0; MAX_CPUS],
    pending_init: [0; MAX_CPUS],
    pending_nmi: [0; MAX_CPUS],
    pending_startup: [NO_STARTUP; MAX_CPUS],
    reset_state: CpuState([0; STATE_SIZE]),
    states: [CpuState([0; STATE_SIZE]); MAX_CPUS],
};

#[no_mangle]
pub unsafe fn smp_state_addr() -> u32 { &raw mut SMP as u32 }

#[no_mangle]
pub fn smp_state_size() -> u32 { std::mem::size_of::<Smp>() as u32 }

#[inline]
pub fn current() -> usize { unsafe { SMP.current as usize } }

#[inline]
pub fn cpu_count() -> usize { unsafe { SMP.cpu_count as usize } }

/// Create the cpus. The registers hold the state after reset
#[no_mangle]
pub unsafe fn smp_init(cpu_count: u32) {
    assert!(cpu_count >= 1 && cpu_count as usize <= MAX_CPUS);
    SMP.cpu_count = cpu_count;
    SMP.current = 0;
    ptr::copy_nonoverlapping(
        STATE_START as *const u8,
        (&raw mut SMP.reset_state.0).cast(),
        STATE_SIZE,
    );
    for cpu in 1..cpu_count as usize {
        park(cpu);
    }
    apic::init(cpu_count as usize);
}

/// Put a cpu that does not execute into wait-for-startup.
unsafe fn park(cpu: usize) {
    SMP.states[cpu] = SMP.reset_state;
    let state: *mut u8 = (&raw mut SMP.states[cpu].0).cast();
    state.add(in_hlt as usize - STATE_START).cast::<bool>().write(true);
    SMP.waiting_for_startup[cpu] = 1;
    SMP.pending_init[cpu] = 0;
    SMP.pending_nmi[cpu] = 0;
    SMP.pending_startup[cpu] = NO_STARTUP;
}

/// INIT IPI: the cpu is reset and waits for a startup IPI
pub fn post_init(cpu: usize) {
    unsafe {
        if cpu == current() {
            // its registers are in use until the main loop is between two time slices
            SMP.pending_init[cpu] = 1;
        }
        else {
            park(cpu);
        }
    }
}

/// Startup IPI: a cpu that waits for one starts in real mode at vector << 12
pub fn post_startup(cpu: usize, vector: u8) {
    unsafe {
        if SMP.waiting_for_startup[cpu] != 0 || SMP.pending_init[cpu] != 0 {
            SMP.pending_startup[cpu] = vector as i16;
        }
    }
}

pub fn post_nmi(cpu: usize) {
    unsafe { SMP.pending_nmi[cpu] = 1 }
}

unsafe fn saved<T: Copy>(cpu: usize, register: *mut T) -> T {
    let state: *const u8 = (&raw const SMP.states[cpu].0).cast();
    state.add(register as usize - STATE_START).cast::<T>().read_unaligned()
}

/// Whether a cpu has instructions to execute or an interrupt to take
unsafe fn wants_to_run(cpu: usize) -> bool {
    if SMP.waiting_for_startup[cpu] != 0 {
        return SMP.pending_startup[cpu] != NO_STARTUP;
    }
    if SMP.pending_nmi[cpu] != 0 {
        return true;
    }
    let (halted, interrupts_enabled) = if cpu == current() {
        (*in_hlt, *flags & FLAG_INTERRUPT != 0)
    }
    else {
        (saved(cpu, in_hlt), saved(cpu, flags) & FLAG_INTERRUPT != 0)
    };
    !halted
        || interrupts_enabled
            && (cpu == 0 && pic::has_irq() || *acpi_enabled && apic::has_deliverable_irq(cpu))
}

/// Whether a cpu other than the one that executes has something to do. A device that raises
/// an interrupt while the machine idles uses this to get the main loop going again
/// The cpu that executes has run PAUSE: it waits for another cpu.
static mut PAUSED: bool = false;

/// PAUSE ends the time slice of the cpu, so that the one it waits for gets to run. Without this
/// a cpu that gives up a lock and takes it again in one block (SeaBIOS does, while it waits for
/// the other cpus to start) never lets go of it where a time slice can end.
#[no_mangle]
pub unsafe fn smp_pause() {
    if cpu_count() > 1 {
        PAUSED = true;
    }
}

pub unsafe fn paused() -> bool { PAUSED }

pub unsafe fn other_cpu_wants_to_run() -> bool {
    (0..cpu_count()).any(|cpu| cpu != current() && wants_to_run(cpu))
}

/// Between two time slices: give the next cpu that has something to do its turn. Returns false
/// if none has, which means that the machine idles until an interrupt.
pub unsafe fn schedule() -> bool {
    PAUSED = false;
    if SMP.pending_init[current()] != 0 {
        let cpu = current();
        let startup = SMP.pending_startup[cpu];
        park(cpu);
        SMP.pending_startup[cpu] = startup;
        load(&raw const SMP.states[cpu]);
    }

    let count = cpu_count();
    for offset in 1..=count {
        let cpu = (current() + offset) % count;
        if wants_to_run(cpu) {
            if cpu != current() {
                switch_to(cpu);
            }
            take_pending_events(cpu);
            return true;
        }
    }
    false
}

unsafe fn switch_to(cpu: usize) {
    ptr::copy_nonoverlapping(
        STATE_START as *const u8,
        (&raw mut SMP.states[current()].0).cast(),
        STATE_SIZE,
    );
    SMP.current = cpu as u32;
    load(&raw const SMP.states[cpu]);
}

/// Replace the registers of the cpu that executes
unsafe fn load(state: *const CpuState) {
    // In the range of the registers, but properties of the machine
    let machine = (
        *acpi_enabled,
        *instruction_counter,
        *svga_dirty_bitmap_min_offset,
        *svga_dirty_bitmap_max_offset,
        *memory_size,
        *current_tsc,
    );

    ptr::copy_nonoverlapping(state.cast::<u8>(), STATE_START as *mut u8, STATE_SIZE);

    *acpi_enabled = machine.0;
    *instruction_counter = machine.1;
    *svga_dirty_bitmap_min_offset = machine.2;
    *svga_dirty_bitmap_max_offset = machine.3;
    *memory_size = machine.4;
    *current_tsc = machine.5;

    // State that is derived from the registers
    cpu::full_clear_tlb();
    fpu::set_control_word(*fpu_control_word);
}

/// With one cpu there is nothing to schedule, but an NMI that it sent itself is delivered here.
pub unsafe fn deliver_pending_nmi() {
    let cpu = current();
    if SMP.pending_nmi[cpu] != 0 {
        SMP.pending_nmi[cpu] = 0;
        *in_hlt = false;
        *previous_ip = *instruction_pointer;
        cpu::call_interrupt_vector(cpu::CPU_EXCEPTION_NMI, false, None);
    }
}

unsafe fn take_pending_events(cpu: usize) {
    let startup = SMP.pending_startup[cpu];
    if startup != NO_STARTUP {
        SMP.pending_startup[cpu] = NO_STARTUP;
        SMP.waiting_for_startup[cpu] = 0;
        *in_hlt = false;
        cpu::switch_cs_real_mode((startup as i32) << 8);
        *instruction_pointer = cpu::get_seg_cs();
        cpu::update_state_flags();
    }

    deliver_pending_nmi();
    cpu::handle_irqs();
}
