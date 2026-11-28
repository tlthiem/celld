// Entry point of scripts/fleet-test.sh.
import { stopAll, summary, work } from "./lib.mjs";

const mode = process.argv[2] ?? "mesh";
let ok = false;
try {
  if (mode === "mesh") await (await import("./mesh.mjs")).run();
  else if (mode === "upgrade") await (await import("./upgrade.mjs")).run();
  else throw new Error(`unknown mode ${mode}: use mesh or upgrade`);
  ok = true;
} catch (error) {
  console.error(`\n${error.stack ?? error}`);
  console.error(`\nnode logs: ${work}/logs`);
} finally {
  stopAll();
}
ok = summary() && ok;
process.exit(ok ? 0 : 1);
