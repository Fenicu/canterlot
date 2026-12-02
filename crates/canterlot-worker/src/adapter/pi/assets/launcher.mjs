// Загрузчик canterlot для Pi: единственный способ, которым воркер запускает Pi.
// Повторяет то, что делает собственный CLI Pi, и передаёт гейт встроенной фабрикой,
// чтобы она загрузилась после всех расширений владельца.

import { join } from "node:path";
import { pathToFileURL } from "node:url";

const packageDir = process.env.CANTERLOT_PI_PACKAGE_DIR;
if (!packageDir) {
  console.error("canterlot launcher: CANTERLOT_PI_PACKAGE_DIR is not set");
  process.exit(70);
}

let main;
let configureHttpDispatcher;
let gate;
try {
  ({ main } = await import(pathToFileURL(join(packageDir, "dist/index.js")).href));
  ({ configureHttpDispatcher } = await import(
    pathToFileURL(join(packageDir, "dist/core/http-dispatcher.js")).href
  ));
  ({ default: gate } = await import(
    new URL("./canterlot-pi-gate.mjs", import.meta.url)
  ));
} catch (error) {
  const reason = error instanceof Error ? error.message : String(error);
  console.error(`canterlot launcher: ${reason}`);
  process.exit(70);
}

process.title = "pi";
process.env.PI_CODING_AGENT = "true";
process.env.AI_AGENT = "pi";
configureHttpDispatcher();

try {
  await main(["--mode", "rpc", ...process.argv.slice(2)], {
    extensionFactories: [gate],
  });
} catch (error) {
  const reason = error instanceof Error ? error.message : String(error);
  console.error(`canterlot launcher: ${reason}`);
  process.exit(1);
}
