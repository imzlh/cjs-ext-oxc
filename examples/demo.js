// Demo: load the external native module and use it.
//
// Run with your cno binary, e.g.:  cno examples/demo.js
// Adjust the path below to wherever you built the module (swc.so/.dll/.dylib).

const here = new URL(".", import.meta.url).pathname;
import.meta.register("swc", here + "../build/swc.so");

const swc = import.meta.use("swc");
console.log(swc.version);

const source = `
import { foo } from "./foo";
import type { T } from "./types";        // type-only
export * from "./reexport";
import bar = require("./legacy");          // TS import = require

async function load() {
  const m = await import("./dynamic");     // dynamic import()
  const c = require("./cjs-dep");          // CommonJS require()
  return [m, c];
}

const el = <div className={foo as string}>{bar}</div>;  // JSX + TS cast
`;

// Full one-shot: transpile TS/JSX -> JS AND get the import list.
const { code, deps } = swc.transpile(source, { kind: "tsx" });
console.log("deps:", deps);
// => ["./foo","./types","./reexport","./legacy","./dynamic","./cjs-dep"]
console.log("code:\n" + code);

// Fast path: only scan imports (no codegen) — ideal for dependency graphing.
console.log("scanImports:", swc.scanImports(source, { kind: "tsx" }));
