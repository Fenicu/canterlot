import { describe, expect, it } from "vitest";
import { permissionView } from "#lib/requests/permissionView.js";

describe("requests/permission view of OpenCode", () => {
  it("a_shell_request_shows_the_command", () => {
    const view = permissionView({
      tool_name: "shell",
      command: "echo one > one.txt",
      agent: "orchestrator",
      deny_also_interrupts: false,
    });
    expect(view.command).toBe("echo one > one.txt");
    expect(view.denyInterrupts).toBe(false);
  });

  it("a_read_request_shows_the_file", () => {
    const view = permissionView({
      tool_name: "read",
      input: { file_path: "one.txt" },
    });
    expect(view.facts).toEqual([{ label: "Файл", value: "one.txt" }]);
    expect(view.fields).toEqual([]);
  });

  it("an_edit_request_shows_the_change", () => {
    const view = permissionView({
      tool_name: "edit",
      changes: [{ path: "w.txt", kind: "add", diff: "+w" }],
    });
    expect(view.changes).toEqual([
      { path: "w.txt", kind: "Новый файл", diff: "+w" },
    ]);
  });

  it("an_external_directory_request_shows_the_folder", () => {
    const view = permissionView({
      tool_name: "external_directory",
      grant_root: "/etc/*",
    });
    expect(view.facts).toEqual([{ label: "Доступ к папке", value: "/etc/*" }]);
  });
});

describe("requests/permission view of Pi", () => {
  it("an_unknown_tool_shows_its_extra_arguments", () => {
    const view = permissionView({
      tool_name: "custom_tool",
      input_full: true,
      input: { pattern: "SENTINEL", limit: 7 },
    });
    expect(view.fields).toEqual([
      { label: "pattern", value: "SENTINEL" },
      { label: "limit", value: "7" },
    ]);
  });

  it("a_write_keeps_the_content_next_to_the_file", () => {
    const view = permissionView({
      tool_name: "write",
      input_full: true,
      input: {
        path: "/srv/one.txt",
        content: "hello",
        file_path: "/srv/one.txt",
      },
    });
    expect(view.facts).toEqual([{ label: "Файл", value: "/srv/one.txt" }]);
    expect(view.fields).toEqual([
      { label: "path", value: "/srv/one.txt" },
      { label: "content", value: "hello" },
    ]);
  });
});

describe("requests/permission view of Codex", () => {
  it("a_command_card_does_not_repeat_the_whole_input_as_fields", () => {
    const input = {
      command: "cargo test",
      cwd: "/srv/project",
      reason: "run the tests",
      commandActions: [{ type: "unknown", command: "cargo test" }],
      availableDecisions: ["accept", "decline"],
    };
    const view = permissionView({
      tool_name: "shell",
      command: "cargo test",
      cwd: "/srv/project",
      reason: "run the tests",
      command_actions: input.commandActions,
      available_decisions: input.availableDecisions,
      network: null,
      input,
      tool_use_id: "call_1",
      agent: "orchestrator",
      deny_also_interrupts: true,
    });
    expect(view.command).toBe("cargo test");
    expect(view.facts).toEqual([{ label: "Папка", value: "/srv/project" }]);
    expect(view.fields).toEqual([]);
  });
});
