#!/usr/bin/env node
// Bundles the emulator as an ES module: build/libv86.mjs.
//
// A release build logs nothing, and dbg_log and dbg_assert return at once. Their arguments
// would still be computed: a text with the hex form of a value for every access to a port.
// So every call is made to depend on DEBUG, which the bundler knows to be false here, and
// is gone with its arguments.

import { readFile } from "node:fs/promises";
import { build } from "esbuild";

const root = new URL("..", import.meta.url).pathname;

await build({
    entryPoints: [`${root}src/browser/starter.js`],
    outfile: `${root}build/libv86.mjs`,
    bundle: true,
    format: "esm",
    platform: "browser",
    target: "es2020",
    define: { DEBUG: "false" },
    minifySyntax: true,
    sourcemap: true,
    external: ["perf_hooks", "fs", "crypto", "node:crypto", "node:fs/promises", "./capstone-x86.min.js", "./libwabt.cjs"],
    plugins: [
        {
            name: "debug-calls",
            setup(build)
            {
                build.onLoad({ filter: /\.js$/ }, async ({ path }) => ({
                    contents: (await readFile(path, "utf8"))
                        .replace(/(?<!function )(?<![\w.$])(dbg_log|dbg_assert|dbg_trace)\(/g, "DEBUG && $1("),
                    loader: "js",
                }));
            },
        },
    ],
});
