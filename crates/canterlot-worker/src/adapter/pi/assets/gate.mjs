// Гейт canterlot как встроенное расширение Pi. Заготовка: подтверждает готовность
// и пропускает режимы владельца, остальные режимы закрывает до появления карточек.

import { readFileSync } from "node:fs";

function readControl() {
  const path = process.env.CANTERLOT_PI_CONTROL;
  if (!path) return null;
  try {
    return JSON.parse(readFileSync(path, "utf8"));
  } catch {
    return null;
  }
}

export default function gate(pi) {
  pi.on("session_start", async (_event, ctx) => {
    const control = readControl();
    if (!control || typeof control.nonce !== "string") return;
    ctx.ui.setStatus("canterlot", "gate-ready:" + control.nonce);
  });

  pi.on("tool_call", async () => {
    const control = readControl();
    if (!control) {
      return { block: true, reason: "canterlot gate: control file unavailable" };
    }
    if (control.mode === "owner" || control.mode === "bypass") {
      return undefined;
    }
    return { block: true, reason: "canterlot gate: mode not supported yet" };
  });
}
