// Entry point of scripts/fleet-test.sh.
import { stopAll, summary, work } from "./lib.mjs";

// A socket that closes under a pending `fetch` can throw from a timer of
// the HTTP client. That is no result of the test. Any other stray exception
// ends the run, and the nodes with it: a crashed runner used to leave them
// running on their ports.
process.on("uncaughtException", (error) => {
  if (error?.syscall === "setTypeOfService") return;
  console.error(`\n${error?.stack ?? error}`);
  stopAll();
  process.exit(1);
});

const mode = process.argv[2] ?? "mesh";
let ok = false;
try {
  if (mode === "mesh") await (await import("./mesh.mjs")).run();
  else if (mode === "upgrade") await (await import("./upgrade.mjs")).run();
  else if (mode === "ops") await (await import("./ops.mjs")).run();
  else if (mode === "coldstart") await (await import("./coldstart.mjs")).run();
  else if (mode === "outage") await (await import("./outage.mjs")).run();
  else if (mode === "siteloss") await (await import("./siteloss.mjs")).run();
  else if (mode === "fencedown") await (await import("./fencedown.mjs")).run();
  else throw new Error(`unknown mode ${mode}: use mesh, upgrade, ops, coldstart, outage, siteloss or fencedown`);
  ok = true;
} catch (error) {
  console.error(`\n${error.stack ?? error}`);
  console.error(`\nnode logs: ${work}/logs`);
} finally {
  stopAll();
}
ok = summary() && ok;
process.exit(ok ? 0 : 1);
