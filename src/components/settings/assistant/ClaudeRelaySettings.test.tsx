import { afterEach, beforeEach, expect, mock, test } from "bun:test";
import React from "react";
import { act, create, type ReactTestRenderer } from "react-test-renderer";
import type { ClaudeRelayStatus } from "@/bindings";

let statusResolve: (value: ClaudeRelayStatus) => void;
let statusPromise: Promise<ClaudeRelayStatus>;
let statusEvent: ((event: { payload: ClaudeRelayStatus }) => void) | undefined;
const calls: { command: string; args: unknown }[] = [];
let failure: string | null = null;
const settings = {
  claude_relay_enabled: false,
  claude_relay_port: 7860,
  claude_relay_progress_seconds: 30,
  claude_relay_projects_dir: null,
  claude_relay_terminal: null,
};
mock.module("@/hooks/useSettings", () => ({
  useSettings: () => ({ settings, refreshSettings: async () => {} }),
}));
mock.module("react-i18next", () => ({
  useTranslation: () => ({ t: (s: string) => s }),
}));
mock.module("@tauri-apps/api/event", () => ({
  listen: async (_name: string, handler: typeof statusEvent) => {
    statusEvent = handler;
    return () => {};
  },
  emit: async () => {},
}));
mock.module("@tauri-apps/api/core", () => ({
  isTauri: () => false,
  invoke: async (command: string, args: unknown) => {
    calls.push({ command, args });
    if (command === "claude_relay_status") return statusPromise;
    if (failure) throw failure;
    return null;
  },
}));
const { commands } = await import("@/bindings");
let previous: Partial<typeof commands>;
const { ClaudeRelaySettings } = await import("./ClaudeRelaySettings");
let renderer: ReactTestRenderer;
const state = (
  state: ClaudeRelayStatus["state"],
  sessions: ClaudeRelayStatus["sessions"] = [],
): ClaudeRelayStatus => ({ state, sessions, port: 7860, detail: null });
beforeEach(async () => {
  previous = { ...commands };
  const setter = async (command: string, args: unknown) => {
    calls.push({ command, args });
    return failure
      ? { status: "error" as const, error: failure }
      : { status: "ok" as const, data: null };
  };
  commands.claudeRelayStatus = async () => statusPromise;
  commands.setClaudeRelayEnabled = (enabled) =>
    setter("set_claude_relay_enabled", { enabled });
  commands.setClaudeRelayPort = (port) =>
    setter("set_claude_relay_port", { port });
  commands.setClaudeRelayProjectsDir = (projectsDir) =>
    setter("set_claude_relay_projects_dir", { projectsDir });
  commands.setClaudeRelayTerminal = (terminal) =>
    setter("set_claude_relay_terminal", { terminal });
  commands.setClaudeRelayProgressSeconds = (seconds) =>
    setter("set_claude_relay_progress_seconds", { seconds });
  calls.length = 0;
  failure = null;
  statusEvent = undefined;
  statusPromise = new Promise((resolve) => {
    statusResolve = resolve;
  });
  await act(async () => {
    renderer = create(<ClaudeRelaySettings />);
  });
});
afterEach(async () => {
  await act(async () => renderer.unmount());
  Object.assign(commands, previous);
});
test("newer status event wins over the initial read and shows sessions", async () => {
  await act(async () => {
    statusEvent?.({
      payload: state("Listening", [
        { name: "project", running: true, waiting: false },
      ]),
    });
    statusResolve(state("Off"));
  });
  expect(JSON.stringify(renderer.toJSON())).toContain("project");
  expect(JSON.stringify(renderer.toJSON())).toContain("activity.running");
  expect(JSON.stringify(renderer.toJSON())).not.toContain("states.Off");
});
test("validates ranges, avoids unchanged writes, and displays setter errors", async () => {
  await act(async () => {
    statusResolve(state("PortInUse"));
  });
  const port = renderer.root.findByProps({
    "aria-label": "settings.claudeRelay.port",
  });
  await act(async () => {
    port.props.onFocus();
    port.props.onBlur();
  });
  expect(
    calls.filter((c) => c.command === "set_claude_relay_port"),
  ).toHaveLength(0);
  await act(async () => {
    port.props.onChange({ target: { value: "100" } });
  });
  await act(async () => {
    port.props.onBlur();
  });
  expect(
    calls.filter((c) => c.command === "set_claude_relay_port"),
  ).toHaveLength(0);
  failure = "failure";
  await act(async () => {
    port.props.onChange({ target: { value: "8000" } });
  });
  await act(async () => {
    port.props.onBlur();
  });
  expect(JSON.stringify(renderer.toJSON())).toContain("failure");
});
test("toggle invokes the relay setter", async () => {
  await act(async () => {
    statusResolve(state("Off"));
  });
  const toggle = renderer.root.findByProps({
    label: "settings.claudeRelay.enabled",
  });
  await act(async () => {
    toggle.props.onChange(true);
  });
  expect(calls.some((c) => c.command === "set_claude_relay_enabled")).toBe(
    true,
  );
});
