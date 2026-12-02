#!/usr/bin/env node

// Guest RAM that is larger than the pool of the host (options.memory_pool_size, options.ram_store):
// the guest fills memory with data that differs from page to page, far more than the pool holds,
// and reads all of it back.

import fs from "node:fs";
import url from "node:url";

const __dirname = url.fileURLToPath(new URL(".", import.meta.url));

// The release build, as hosts use it: they hand over the files, the build reads none itself
const { V86 } = await import("../../build/libv86.mjs");
const file = name => fs.readFileSync(__dirname + "/../../" + name);
const buffer = name => ({ buffer: new Uint8Array(file(name)).buffer });

process.on("unhandledRejection", exn => { throw exn; });

const MB = 1024 * 1024;
const POOL_MB = +process.env.POOL_MB || 16;
const FILL_MB = +process.env.FILL_MB || 96;

let stored = new Map();
const counts = { loads: 0, stores: 0 };

const options = () => ({
    wasm_fn: async env => (await WebAssembly.instantiate(file("build/v86.wasm"), env)).instance.exports,
    bios: buffer("bios/seabios.bin"),
    vga_bios: buffer("bios/vgabios.bin"),
    bzimage: buffer("images/buildroot-bzimage68.bin"),
    network_relay_url: "<UNUSED>",
    memory_size: 256 * MB,
    memory_pool_size: POOL_MB * MB,
    ram_store: {
        load(page, into)
        {
            const bytes = stored.get(page);
            if(!bytes) return false;
            counts.loads++;
            into.set(bytes);
            return true;
        },
        store(page, bytes)
        {
            counts.stores++;
            stored.set(page, bytes.slice());
            // This store is durable at once
            emulator.v86.cpu.ram_writes_synced();
        },
    },
    filesystem: {},
    log_level: 0,
    disable_jit: +process.env.DISABLE_JIT,
});

let emulator = new V86({ ...options(), autostart: true });

emulator.bus.register("emulator-started", function()
{
    emulator.create_file("test.lua", Buffer.from(`
local t = {}
local pages = ${FILL_MB} * 256
for i = 1, pages do
    t[i] = string.rep(string.format("%08d", i), 512)
end
for round = 1, 2 do
    for i = 1, pages do
        assert(t[i] == string.rep(string.format("%08d", i), 512), "page " .. i .. " differs")
    end
end
print("paged ok " .. pages)
`));
});

const started = Date.now();
const lines = [];
let line = "";
let waiting = null;

function listen(emulator)
{
    emulator.add_listener("serial0-output-byte", function(byte)
    {
        const chr = String.fromCharCode(byte);
        if(chr === "\n")
        {
            if(line.trim()) console.error("Serial: %s", line);
            lines.push(line);
            line = "";
        }
        else if(chr >= " " && chr <= "~")
        {
            line += chr;
        }
        if(waiting && waiting.test())
        {
            const { resolve } = waiting;
            waiting = null;
            resolve();
        }
    });
}

/** Resolves when a line of the serial port starts with `start`, with that line. */
function line_with(start)
{
    const from = lines.length;
    const find = () => lines.slice(from).find(l => l.startsWith(start));
    return new Promise(resolve => { waiting = { test: find, resolve: () => resolve(find()) }; });
}

function prompt()
{
    return new Promise(resolve => { waiting = { test: () => line.endsWith("~% "), resolve }; });
}

function fail(why)
{
    console.error("Failed: %s", why);
    process.exit(1);
}

listen(emulator);
await prompt();
console.error("Booted in %d ms", Date.now() - started);

// More than the pool holds, written and read back while it is paged
emulator.serial0_send("lua /mnt/test.lua; echo lua fini''shed\n");
const paged = line_with("paged ok");
await line_with("lua finished");
if(!lines.some(l => l.startsWith("paged ok"))) fail("the guest read something else than it wrote");
void paged;
if(counts.loads === 0 && POOL_MB < 256) fail("nothing was paged");
console.error("%d ms, %d loads, %d stores, stats %o", Date.now() - started, counts.loads, counts.stores, emulator.v86.cpu.ram_get_stats());

// A checkpoint as a host takes it: the memory that changed, then the state of the devices
emulator.serial0_send("dd if=/dev/urandom of=/tmp/blob bs=1M count=48 2>/dev/null; echo sum $(md5sum /tmp/blob) $(wc -c < /tmp/blob)\n");
const sum = await line_with("sum ");
await emulator.stop();
const cpu = emulator.v86.cpu;
let saved = 0;
const save = (page, bytes) => { saved++; stored.set(page, bytes.slice()); };
while(!cpu.ram_save_changed(save, 256));
cpu.ram_save_low(save);
const video = new Map();
while(!cpu.video_memory_save_changed((chunk, bytes) => video.set(chunk, bytes.slice()), 16));
const state = await emulator.save_state();
const checkpoint = new Map(stored);
console.error("Checkpoint: %d pages saved, %d pages in the store, state of %d bytes", saved, checkpoint.size, state.byteLength);
await emulator.destroy();

// Another emulator continues from it
stored = new Map(checkpoint);
emulator = new V86({ ...options(), autostart: false });
await new Promise(resolve => emulator.add_listener("emulator-loaded", resolve));
await emulator.restore_state(state);
emulator.v86.cpu.ram_restore_from_store(checkpoint.keys());
emulator.v86.cpu.video_memory_restore((chunk, into) =>
{
    const bytes = video.get(chunk);
    if(bytes) into.set(bytes);
    return !!bytes;
});
listen(emulator);
emulator.run();
emulator.serial0_send("echo again $(md5sum /tmp/blob) $(wc -c < /tmp/blob)\n");
const again = await line_with("again ");

await emulator.destroy();
// The checksum of the whole blob: a guest that ran out of memory wrote a shorter one
const checksum = l => /^[0-9a-f]{32} /.exec(l.slice(l.indexOf(" ") + 1))?.[0] + (l.endsWith(" " + 48 * MB) ? "" : "short");
if(!checksum(sum) || checksum(sum) !== checksum(again)) fail("the memory of the checkpoint is not what the guest had: " + sum + " / " + again);

// A third continues while its store is still filled (ram_store.pending, wait and filled): it
// has the first megabyte, gets a page when it asks for one, and the rest after three seconds.
// The guest waits inside WebAssembly, which needs stack switching
if(typeof WebAssembly.Suspending === "function")
{
    stored = new Map([...checkpoint].filter(([page]) => page < 256));
    let waits = 0;
    let filled = false;
    const all = new Promise(resolve => setTimeout(() =>
    {
        for(const [page, bytes] of checkpoint) stored.has(page) || stored.set(page, bytes);
        filled = true;
        emulator.v86.cpu.ram_filled();
        resolve();
    }, 3000));
    emulator = new V86({
        ...options(),
        autostart: false,
        ram_store: {
            ...options().ram_store,
            pending: page => checkpoint.has(page) && !stored.has(page),
            wait: page => new Promise(resolve => setTimeout(() =>
            {
                waits++;
                stored.set(page, checkpoint.get(page));
                resolve();
            }, 1)),
            filled: () => filled ? null : all,
        },
    });
    await new Promise(resolve => emulator.add_listener("emulator-loaded", resolve));
    await emulator.restore_state(state);
    emulator.v86.cpu.ram_restore_from_store(checkpoint.keys(), true);
    emulator.v86.cpu.video_memory_restore((chunk, into) =>
    {
        const bytes = video.get(chunk);
        if(bytes) into.set(bytes);
        return !!bytes;
    });
    listen(emulator);
    emulator.run();
    emulator.serial0_send("echo third $(md5sum /tmp/blob) $(wc -c < /tmp/blob)\n");
    const third = await line_with("third ");
    await all;
    await emulator.destroy();
    console.error("While the store was filled, the guest waited for %d pages", waits);
    if(waits === 0) fail("the guest never waited for a page");
    if(checksum(sum) !== checksum(third)) fail("the memory that came while the guest ran is not what it had: " + sum + " / " + third);
}
else
{
    console.error("Skipped: a guest that runs while its store is filled (no WebAssembly.Suspending here)");
}
console.error("%d ms in all", Date.now() - started);
