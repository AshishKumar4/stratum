# Stratum

A fork of [v86](https://github.com/copy/v86) for hosts that are not a browser tab. I use it in
[do86](https://github.com/AshishKumar4/do86), which runs x86 PCs inside Cloudflare Durable
Objects. Everything here also works in a browser.

It follows upstream `master` by merging it.

## What it adds

**Paged guest RAM** (`src/rust/cpu/ram.rs`). The guest sees up to 3.5 GB. The host keeps a pool
of 4 KiB frames in wasm memory and loads and stores the other pages through a store that it
supplies (`options.ram_store`, `options.memory_pool_size`). There is one conversion from guest
physical to host addresses. Pages are evicted only where no host address is live; an
instruction that finds no free frame is abandoned and runs again. Devices reach guest memory by
guest physical address (`cpu.read_blob`, `cpu.write_blob`, `cpu.read8` and so on).
`tests/api/paged-ram.js` fills and checks more memory than the pool holds, takes a checkpoint
and continues from it in a second emulator.

**JIT modules that a host can keep** (`src/rust/jit.rs`, `options.jit_modules`). A module covers
one page and takes its wasm table index as an argument, so its bytes depend only on the code. A
host that cannot compile WebAssembly at run time compiles the modules of an earlier run when it
loads, and the JIT finds them again by content. The host also returns the entry points that an
earlier run found in a page, so that the same module is generated. A page whose module the host
has is compiled when it first runs, not when it is hot again. `find` is told how many
instructions were interpreted in the page before the module was generated, so that a host can
tell which of the modules that it lacks are worth loading.

The bytes of a module must not depend on the build of the emulator either, or a host loses every
module that it kept with each build. Generated code refers to memory by address, so what it
refers to has a fixed address in `src/rust/cpu/global_pointers.rs`, below the data of the linker
(`GLOBAL_BASE` in the Makefile): the cpu state, and the TLB. A static has another address with
every build. `tools/rust-lld-wrapper` keeps the stack out of that area.

This holds for the release build with modules of one page (`MAX_PAGES` is 1). Code that spans
pages has the address of guest RAM in it (`gen_page_switch_check`), which is allocated at run
time, and a profiling or debug build generates other code. A host finds a module by its exact
bytes, so a module that does not fit is never run; it is only of no use.

**The saved state has a version** (`STATE_VERSION` in `src/state.js`, exported). Whoever changes
what `save_state` writes, or what a device expects of it, raises it. A host that keeps states
across builds names them by it.

**Several cpus** (`src/rust/cpu/smp.rs`, `options.cpu_count`). Up to 8, executed one at a time.
Each has its own local APIC; interrupts are routed by destination; INIT and startup IPIs work.
A cpu that executes PAUSE ends its time slice there, in the interpreter and in compiled code:
it waits for another cpu, and SeaBIOS gives up and retakes a lock in one block while it does.

**An AHCI controller** (`src/ahci.js`, `options.ahci`) with SATA disks on the same buffer
interface as the IDE disks.

**A host that schedules the emulator** and has no clock while the cpu runs:

- `options.microtick`: the clock of all emulated hardware, the RTC included.
- `options.yield(idle_ms, resume)`: called after each run of the cpu.
- `cpu.set_main_loop_work(n)`: a run ends after `n` instructions. Repeated string instructions,
  device accesses and paging count as several (`count_work` in `src/rust/cpu/cpu.rs`).
- `cpu.clock_begin(now, real, ms_per_work, max_ahead)`, `cpu.clock_now()`, `cpu.clock_end()`: the
  clock for one run of the cpu. It moves with the work done and needs no call into JavaScript.
  `options.microtick` gives the time outside a run.

**Other host options**: `screen_adapter`, `network_adapter`, disks that the host stores (any
object with the buffer interface), video memory saved in chunks
(`cpu.video_memory_save_changed`), the bus events `acpi-power-off` and `emulator-load-failed`.

## Building

```sh
bun install
make build/v86.wasm     # needs rustup with the wasm32-unknown-unknown target, and clang
bun run build:esm       # build/libv86.mjs
```

The release bundle is made with esbuild. `dbg_log` and `dbg_assert` are marked as free of side
effects, so their calls and arguments are dropped.

## State of things

do86's end-to-end test boots sixteen systems with this emulator, among them Linux, three BSDs,
MINIX, SerenityOS, HelenOS, 9front, Redox and KolibriOS. Paged RAM, the kept JIT modules, save and
restore are exercised there. Several cpus and AHCI have run with one guest, AqeousOS, and not
reliably.
