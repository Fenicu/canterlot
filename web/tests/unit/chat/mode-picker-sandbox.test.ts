import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import BranchSheet from "#lib/screens/chat/BranchSheet.svelte";
import { errorText } from "#lib/api/errors.js";
import { ApiError } from "#lib/api/http.js";
import { permissionPickerHint } from "#lib/format/labels.js";

const NOTE =
  "Песочница Codex недоступна на этой машине, поэтому режим «только чтение» выключен.";
const SOURCE = "00000000-0000-4000-8000-0000000000a1";
const INPUT = "00000000-0000-4000-8000-0000000000a2";
const MACHINE = "00000000-0000-4000-8000-0000000000e1";

const preview = {
  conversation_id: SOURCE,
  input_id: INPUT,
  title: "Разбор очереди",
  machine_id: MACHINE,
  harness: "codex",
  model: "gpt-demo",
  effort: "medium",
  permission_mode: "bypass",
  workdir: "/srv/demo",
  base: { commit: null, source: "no_git", branch: null },
  message: { text: "Исправь порядок", attachment_ids: [], attachments: [] },
  excerpt: "",
  excerpt_bytes: 0,
  truncated: false,
};

const mocks = vi.hoisted(() => ({ sandbox: "" as string }));

vi.mock("#lib/ui/Sheet.svelte", async () => ({ default: (await import("./support/SheetStub.svelte")).default }));
vi.mock("$app/navigation", () => ({ goto: vi.fn(async () => undefined) }));
vi.mock("$app/paths", () => ({ resolve: (path: string) => path }));
vi.mock("#lib/api/client.js", () => ({
  branchPreview: vi.fn(async () => ({ data: preview })),
  recentWorkdirs: vi.fn(async () => ({ data: { workdirs: [] } })),
}));
vi.mock("#lib/api/config.js", () => ({ loadConfig: vi.fn(async () => ({ defaults: {} })) }));
vi.mock("#lib/app/browser.js", () => ({
  browserRuntime: async () => ({
    machines: {
      items: new Map([
        [
          MACHINE,
          {
            id: MACHINE,
            name: "workstation",
            availability: "ready",
            capabilities: ["pilot_v1", "session_tools_v1"],
            harnesses: [
              {
                id: "codex",
                title: "Codex",
                provider: "codex",
                permission_modes: mocks.sandbox
                  ? ["owner", "ask", "bypass"]
                  : ["owner", "ask", "bypass", "read_only"],
                sandbox_unavailable: mocks.sandbox || null,
                models: [{ id: "gpt-demo", title: "gpt-demo", efforts: ["medium"] }],
              },
            ],
          },
        ],
      ]),
    },
    list: { presets: [] },
    journal: { ops: new Map(), discard() {} },
  }),
}));

let instance: ReturnType<typeof mount> | undefined;

async function open(): Promise<HTMLElement> {
  const target = document.createElement("div");
  document.body.appendChild(target);
  instance = mount(BranchSheet, { target, props: { conversationId: SOURCE, inputId: INPUT, onclose: () => {} } });
  for (let i = 0; i < 6; i++) {
    await Promise.resolve();
    await tick();
  }
  flushSync();
  return target;
}

function modes(target: HTMLElement): string[] {
  const label = [...target.querySelectorAll("label")].find((item) => item.textContent?.trim() === "Режим разрешений")!;
  const select = target.querySelector<HTMLSelectElement>(`#${CSS.escape(label.htmlFor)}`)!;
  return [...select.options].map((option) => option.value);
}

beforeEach(() => {
  vi.stubGlobal("CSS", { escape: (value: string) => value });
  vi.stubGlobal("matchMedia", () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
});

afterEach(() => {
  vi.unstubAllGlobals();
  if (instance) void unmount(instance);
  instance = undefined;
  document.body.textContent = "";
  mocks.sandbox = "";
});

describe("выбор режима без песочницы Codex", () => {
  it("mode_picker_explains_missing_read_only", async () => {
    mocks.sandbox = "bwrap_namespace_denied";
    const target = await open();
    expect(modes(target)).toEqual(["owner", "ask", "bypass"]);
    expect(target.textContent).toContain(NOTE);
  });

  it("молчит, когда песочница работает или поля нет", async () => {
    const target = await open();
    expect(modes(target)).toContain("read_only");
    expect(target.textContent).not.toContain("Песочница Codex недоступна");
  });

  it("объяснение дополняет подсказку выбранного режима, а не заменяет её", () => {
    const plain = permissionPickerHint("bypass", "codex", null);
    expect(plain).not.toContain("Песочница Codex недоступна");
    expect(permissionPickerHint("bypass", "codex", "bwrap_namespace_denied")).toBe(`${plain} ${NOTE}`);
  });

  it("отказ боковому чату называет причину по-русски", () => {
    const refusal = new ApiError(409, "codex_sandbox_unavailable" as never, "x", "browser", "never", "c-1");
    expect(errorText(refusal, "Не удалось открыть боковой чат")).toBe(
      "Песочница Codex недоступна на этой машине: режим «только чтение» и боковой чат выключены",
    );
  });
});
