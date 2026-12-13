import { describe, it, expect, vi, beforeEach } from "vitest";
import {
  getAttachmentContent,
  branchPreview,
  addMachineMcpServer,
  editMachineMcpServer,
  getClaudeAutoMemorySettings,
  getMachineMcpServers,
  putClaudeAutoMemorySettings,
  previewMachineOpenCodeCatalog,
  putMachineOpenCodeCatalog,
  resetMachineOpenCodeCatalog,
  putMachineMcpDelegation,
  removeMachineMcpServer,
  setMachineMcpServerEnabled,
  getMedia,
  markRead,
  me,
  patchScheduled,
  postInput,
  putOwnerFile,
  putProjectInstruction,
  setConversationGroups,
  resume,
  getModelUsage,
} from "#lib/api/client.js";
import { uploadLimits, loadConfig } from "#lib/api/config.js";

describe("api/client", () => {
  beforeEach(() => {
    vi.restoreAllMocks();
  });

  it("claude_auto_memory_settings_round_trip_over_get_and_keyed_put", async () => {
    const calls: Array<[string, RequestInit]> = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string, init: RequestInit) => {
        calls.push([url, init]);
        return new Response(JSON.stringify({ claude_auto_memory: "off" }), {
          status: 200,
          headers: { "content-type": "application/json" },
        });
      }),
    );
    expect((await getClaudeAutoMemorySettings()).data.claude_auto_memory).toBe("off");
    const saved = await putClaudeAutoMemorySettings({ claude_auto_memory: "off" }, "k-mem");
    expect(saved.data.claude_auto_memory).toBe("off");
    expect(calls.map(([url, init]) => [url, init.method])).toEqual([
      ["/api/v1/claude-auto-memory-settings", "GET"],
      ["/api/v1/claude-auto-memory-settings", "PUT"],
    ]);
    expect(new Headers(calls[1]?.[1].headers).get("Idempotency-Key")).toBe("k-mem");
    expect(JSON.parse(String(calls[1]?.[1].body))).toEqual({ claude_auto_memory: "off" });
  });

  it("model_usage_uses_canonical_pair_query_and_the_abort_signal", async () => {
    const calls: Array<[string, RequestInit]> = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string, init: RequestInit) => {
        calls.push([url, init]);
        return new Response(JSON.stringify({ models: [], has_undated_usage: false }), {
          status: 200,
          headers: { "content-type": "application/json" },
        });
      }),
    );
    const controller = new AbortController();
    const all = await getModelUsage(undefined, { signal: controller.signal });
    expect(all.data).toEqual({ models: [], has_undated_usage: false });
    await getModelUsage(
      { from: "2026-01-01T00:00:00.000Z", to: "2026-01-08T00:00:00.000Z" },
      { signal: controller.signal },
    );
    expect(calls.map(([url]) => url)).toEqual([
      "/api/v1/model-usage",
      "/api/v1/model-usage?from=2026-01-01T00%3A00%3A00.000Z&to=2026-01-08T00%3A00%3A00.000Z",
    ]);
    // http() может обернуть сигнал таймаутом, но отмена вызывающего обязана дойти до запроса.
    expect(calls.every(([, init]) => init.signal instanceof AbortSignal)).toBe(true);
    controller.abort();
    expect(calls.every(([, init]) => init.signal?.aborted)).toBe(true);
  });

  it("branch_preview_carries_the_requested_harness_and_model", async () => {
    const urls: string[] = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string) => {
        urls.push(url);
        return new Response("{}", { status: 200, headers: { "content-type": "application/json" } });
      }),
    );
    await branchPreview("c1", "i1");
    await branchPreview("c1", "i1", { harness: "codex", model: "gpt-demo" });
    // Пустые значения не попадают в запрос: хаб сам подставит значения источника.
    await branchPreview("c1", "i1", { harness: "", model: undefined });
    expect(urls).toEqual([
      "/api/v1/conversations/c1/branch?at=i1",
      "/api/v1/conversations/c1/branch?at=i1&harness=codex&model=gpt-demo",
      "/api/v1/conversations/c1/branch?at=i1",
    ]);
  });

  it("instruction writes are sent without an idempotency key", async () => {
    const calls: Array<[string, RequestInit]> = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string, init: RequestInit) => {
        calls.push([url, init]);
        return new Response(
          JSON.stringify({
            kind: "codex_global",
            path: "/srv/AGENTS.md",
            present: true,
            size: 1,
            mtime: null,
            digest: "d",
          }),
          { status: 200, headers: { "content-type": "application/json" } },
        );
      }),
    );
    await putOwnerFile("m1", {
      kind: "codex_global",
      base_digest: "absent",
      content: "x",
    });
    await putProjectInstruction("c1", "f1", {
      base_digest: "absent",
      content: "y",
    });
    expect(calls.map(([url, init]) => [url, init.method])).toEqual([
      ["/api/v1/machines/m1/owner-instructions/file", "PUT"],
      ["/api/v1/conversations/c1/instructions/f1", "PUT"],
    ]);
    expect(new Headers(calls[0]?.[1].headers).get("Idempotency-Key")).toBeNull();
    expect(new Headers(calls[1]?.[1].headers).get("Idempotency-Key")).toBeNull();
    expect(JSON.parse(String(calls[0]?.[1].body))).toEqual({
      kind: "codex_global",
      base_digest: "absent",
      content: "x",
    });
  });

  it("coverage_functions_call_the_generated_paths_with_the_client_header", async () => {
    const fetchMock = vi.fn(async () => {
      return new Response(
        JSON.stringify({
          owner_id: "u",
          login: "u",
          limits: {
            max_attachment_bytes: 104857600,
            max_attachments_per_input: 10,
            upload_chunk_bytes: 8388608,
          },
        }),
        {
          status: 200,
          headers: { "content-type": "application/json" },
        },
      );
    });
    vi.stubGlobal("fetch", fetchMock);

    await me();
    expect(fetchMock).toHaveBeenCalledWith(
      "/api/v1/me",
      expect.objectContaining({
        method: "GET",
        credentials: "same-origin",
        redirect: "manual",
      }),
    );
    const first = fetchMock.mock.calls[0] as [string, RequestInit] | undefined;
    const headers = new Headers(first?.[1].headers);
    expect(headers.get("X-Canterlot-Client")).toBe("1");
    expect(headers.get("X-Correlation-Id")).toBeTruthy();

    fetchMock.mockClear();
    await expect(
      postInput("c-1", { text: "hi" } as never, ""),
    ).rejects.toThrow();
    expect(fetchMock).not.toHaveBeenCalled();

    await markRead("c-1", { seq: "1" } as never);
    const readCall = fetchMock.mock.calls[0] as
      [string, RequestInit] | undefined;
    expect(readCall?.[0]).toBe("/api/v1/conversations/c-1/read");
    const readHeaders = new Headers(readCall?.[1].headers);
    expect(readHeaders.get("Idempotency-Key")).toBeNull();
  });

  it("mcp_edit_requests_are_sent_without_idempotency_key", async () => {
    const calls: Array<[string, RequestInit]> = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string, init: RequestInit) => {
        calls.push([url, init]);
        const body = url.endsWith("/mcp-servers")
          ? { clis: [], delegate_mcp_servers: null }
          : { results: [{ harness: "codex", code: "ok" }] };
        return new Response(JSON.stringify(body), {
          status: 200,
          headers: { "content-type": "application/json" },
        });
      }),
    );
    const body = {
      name: "docs",
      harnesses: ["codex"],
      transport: "stdio",
      command: ["npx"],
      url: "",
      env: [],
      headers: [],
    } as never;
    await getMachineMcpServers("m-1");
    await addMachineMcpServer("m-1", body);
    await editMachineMcpServer("m-1", "docs", body);
    await removeMachineMcpServer("m-1", "docs", ["codex"]);
    await setMachineMcpServerEnabled("m-1", "docs", "codex", false);
    await putMachineMcpDelegation("m-1", { servers: ["docs"] }, "delegate-key");
    expect(calls).toHaveLength(6);
    for (const [index, [url, init]] of calls.entries()) {
      const headers = new Headers(init.headers);
      // У правок MCP ключа нет: тело с секретами не должно попасть в хранилище повторов.
      if (index >= 1 && index <= 4) {
        expect(headers.get("Idempotency-Key"), url).toBeNull();
      }
      if (index === 5) expect(headers.get("Idempotency-Key")).toBe("delegate-key");
    }
  });

  it("opencode_catalog_requests_are_sent_without_idempotency_key", async () => {
    const calls: Array<[string, RequestInit]> = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string, init: RequestInit) => {
        calls.push([url, init]);
        return new Response(JSON.stringify({ models: [] }), {
          status: 200,
          headers: { "content-type": "application/json" },
        });
      }),
    );
    const setting = { providers: [] };
    await putMachineOpenCodeCatalog("m-1", setting);
    await resetMachineOpenCodeCatalog("m-1");
    await previewMachineOpenCodeCatalog("m-1", { setting });
    expect(calls.map(([url, init]) => [init.method, url])).toEqual([
      ["PUT", "/api/v1/machines/m-1/opencode-catalog"],
      ["DELETE", "/api/v1/machines/m-1/opencode-catalog"],
      ["POST", "/api/v1/machines/m-1/opencode-catalog/preview"],
    ]);
    // Замена и сброс идемпотентны сами, предпросмотр ничего не меняет.
    for (const [url, init] of calls)
      expect(new Headers(init.headers).get("Idempotency-Key"), url).toBeNull();
  });

  it("upload_limits_default_until_config_is_loaded", async () => {
    expect(uploadLimits()).toEqual({
      maxBytes: 104857600,
      maxPerInput: 10,
      sliceBytes: 8388608,
    });
    vi.stubGlobal(
      "fetch",
      vi.fn(
        async () =>
          new Response(
            JSON.stringify({
              limits: {
                max_attachment_bytes: 100,
                max_attachments_per_input: 2,
                upload_chunk_bytes: 1000,
                max_input_meta_bytes: 1,
                max_input_text_bytes: 1,
                queue_limit: 1,
              },
            }),
            { status: 200, headers: { "content-type": "application/json" } },
          ),
      ),
    );
    await loadConfig();
    expect(uploadLimits().maxBytes).toBe(100);
    expect(uploadLimits().maxPerInput).toBe(2);
    expect(uploadLimits().sliceBytes).toBe(1000);
  });

  it("client_exports_cover_the_pilot_table", async () => {
    const urls: string[] = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string) => {
        urls.push(String(url));
        if (
          String(url).includes("/media/") ||
          String(url).endsWith("/content")
        ) {
          const type = String(url).includes("/media/")
            ? "image/png"
            : "application/octet-stream";
          return new Response(new Uint8Array([1, 2, 3]), {
            status: 200,
            headers: { "content-type": type },
          });
        }
        return new Response(JSON.stringify({ id: "ok" }), {
          status: 200,
          headers: { "content-type": "application/json" },
        });
      }),
    );
    await setConversationGroups("c/1", { group_ids: ["g"] } as never, "k1");
    await resume("c 1", { continue_queue: false }, "k2");
    await patchScheduled("s/1", { text: "later" } as never, "k3");
    const media = await getMedia("m/1");
    const file = await getAttachmentContent("a/1");
    expect(urls).toEqual([
      "/api/v1/conversations/c%2F1/groups",
      "/api/v1/conversations/c%201/resume",
      "/api/v1/scheduled/s%2F1",
      "/api/v1/media/m%2F1",
      "/api/v1/attachments/a%2F1/content",
    ]);
    expect(media.data).toBeInstanceOf(ArrayBuffer);
    expect(file.data.byteLength).toBe(3);
  });
});
