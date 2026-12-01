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

const stored = new Map();
const counts = { loads: 0, stores: 0 };

const emulator = new V86({
    wasm_fn: async env => (await WebAssembly.instantiate(file("build/v86.wasm"), env)).instance.exports,
    bios: buffer("bios/seabios.bin"),
    vga_bios: buffer("bios/vgabios.bin"),
    bzimage: buffer("images/buildroot-bzimage68.bin"),
    network_relay_url: "<UNUSED>",
    autostart: true,
    memory_size: 256 * MB,
    memory_pool_size: POOL_MB * MB,
    ram_store: {
        load(extent, into)
        {
            const bytes = stored.get(extent);
            if(!bytes) return false;
            counts.loads++;
            into.set(bytes);
            return true;
        },
        store(extent, bytes)
        {
            counts.stores++;
            stored.set(extent, bytes.slice());
        },
    },
    filesystem: {},
    log_level: 0,
    disable_jit: +process.env.DISABLE_JIT,
});

// This store is durable at once
const synced = setInterval(() => emulator.v86?.cpu.ram_writes_synced(), 1);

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
let ran_command = false;
let line = "";
let ok = false;

emulator.add_listener("serial0-output-byte", function(byte)
{
    const chr = String.fromCharCode(byte);
    let new_line = "";

    if(chr === "\n")
    {
        new_line = line;
        if(ran_command) console.error("Serial: %s", line);
        line = "";
    }
    else if(chr >= " " && chr <= "~")
    {
        line += chr;
    }

    if(!ran_command && line.endsWith("~% "))
    {
        ran_command = true;
        console.error("Booted in %d ms", Date.now() - started);
        emulator.serial0_send("lua /mnt/test.lua\n");
        emulator.serial0_send("echo test fini''shed\n");
    }

    if(new_line.startsWith("paged ok")) ok = true;

    if(new_line.startsWith("test finished"))
    {
        const stats = emulator.v86.cpu.ram_get_stats();
        console.error("%d ms, %d loads, %d stores, %d extents stored, stats %o", Date.now() - started, counts.loads, counts.stores, stored.size, stats);
        clearInterval(synced);
        emulator.destroy();
        if(!ok || counts.loads === 0)
        {
            console.error("Failed: %s", ok ? "nothing was paged" : "the guest read something else than it wrote");
            process.exit(1);
        }
    }
});
