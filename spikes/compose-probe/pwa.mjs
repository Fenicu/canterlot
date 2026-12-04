// Прототип пробы: открыть PWA стенда в headless Chromium, войти по ссылке восстановления.
// Запуск: node spikes/compose-probe/pwa.mjs (нужен web/node_modules с Playwright).
import { execFileSync } from "node:child_process";
import { createRequire } from "node:module";

const here = new URL(".", import.meta.url).pathname;
const { chromium } = createRequire(new URL("../../web/package.json", import.meta.url))("playwright");
const link = execFileSync("docker", ["compose", "-f", `${here}compose.yaml`, "exec", "-T", "hub",
  "canterlot-hub", "auth", "recovery-link", "--config", "/etc/canterlot/hub/hub.toml"]).toString().trim();

const browser = await chromium.launch();
const page = await browser.newPage({ viewport: { width: 390, height: 844 } });
const errors = [];
const sockets = [];
page.on("console", (m) => m.type() === "error" && errors.push(m.text().slice(0, 200)));
page.on("pageerror", (e) => errors.push(String(e).slice(0, 200)));
page.on("websocket", (ws) => {
  const entry = { url: ws.url(), frames: 0 };
  sockets.push(entry);
  ws.on("framereceived", () => entry.frames++);
});
await page.goto(link);
const button = page.getByRole("button", { name: /Войти/ });
await button.first().click({ timeout: 5000 }).catch(() => {});
await page.waitForURL(/settings/, { timeout: 15000 }).catch(() => {});
await page.goto("http://localhost:18480/");
await page.getByText("Сессии").first().waitFor({ timeout: 20000 }).catch((e) => errors.push("no session list: " + e.message.split("\n")[0]));
const facts = await page.evaluate(async () => ({
  url: location.pathname,
  secureContext: window.isSecureContext,
}));
await page.screenshot({ path: "/tmp/cprobe-pwa.png" });
console.log(JSON.stringify({ facts, sockets, errors }, null, 1));
await browser.close();
