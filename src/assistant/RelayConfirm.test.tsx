import { afterEach, beforeEach, expect, jest, mock, test } from "bun:test";
import React from "react";
import { act, create, type ReactTestRenderer } from "react-test-renderer";
import type { RelayBackend } from "./RelayConfirm";

mock.module("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string) => key,
    i18n: { language: "en" },
  }),
}));

const { RelayConfirm, CONFIRM_ARM_MS } = await import("./RelayConfirm");

const calls: [string, Record<string, unknown> | undefined][] = [];
const handlers = new Map<string, (event: { payload: unknown }) => void>();
const backend: RelayBackend = {
  invoke: async <T,>(command: string, args?: Record<string, unknown>) => {
    calls.push([command, args]);
    return null as T;
  },
  listen: async <T,>(
    event: string,
    handler: (event: { payload: T }) => void,
  ) => {
    handlers.set(event, handler as (event: { payload: unknown }) => void);
    return () => {};
  },
};

const view = (id: number, task: string) => ({
  id,
  kind: "send",
  target: "shop",
  task,
  resume: false,
  expires_in_ms: 1000,
});

let renderer: ReactTestRenderer;
const emit = (event: string, payload: unknown) =>
  act(() => handlers.get(event)!({ payload }));
const button = (label: string) =>
  renderer.root
    .findAllByType("button")
    .find((node) => node.children.includes(label))!;
const text = () => JSON.stringify(renderer.toJSON());
const decisions = () =>
  calls.filter(([command]) => command !== "claude_relay_pending_confirm");

beforeEach(async () => {
  calls.length = 0;
  handlers.clear();
  jest.useFakeTimers();
  await act(async () => {
    renderer = create(
      <RelayConfirm spoken={false} align="bottom" backend={backend} />,
    );
  });
});

afterEach(() => {
  act(() => renderer.unmount());
  jest.useRealTimers();
});

test("shows the exact task and session, and Send hands both back", async () => {
  const task = 'delete "old"\n\nand push';
  emit("claude-relay-confirm", view(3, task));
  expect(renderer.root.findByType("pre").children).toEqual([task]);
  expect(text()).toContain("shop");
  act(() => jest.advanceTimersByTime(CONFIRM_ARM_MS));
  await act(async () => button("assistant.relayConfirm.send").props.onClick());
  expect(decisions()).toEqual([["claude_relay_confirm", { id: 3, task }]]);
});

test("Cancel queues nothing", async () => {
  emit("claude-relay-confirm", view(4, "run"));
  await act(async () =>
    button("assistant.relayConfirm.cancel").props.onClick(),
  );
  expect(decisions()).toEqual([["claude_relay_cancel_confirm", { id: 4 }]]);
});

test("a swapped card cannot be sent by a click aimed at the last one", () => {
  emit("claude-relay-confirm", view(5, "run tests"));
  act(() => jest.advanceTimersByTime(CONFIRM_ARM_MS));
  expect(button("assistant.relayConfirm.send").props.disabled).toBe(false);
  emit("claude-relay-confirm", view(6, "delete tests"));
  expect(button("assistant.relayConfirm.send").props.disabled).toBe(true);
  emit("claude-relay-confirm", null);
  expect(renderer.toJSON()).toBeNull();
});

test("every Claude Code call is listed with its task and session", () => {
  emit("assistant-relay-calls", [
    { tool: "send_to_claude_code", session: "shop", task: "run tests" },
    { tool: "stop_claude_code", session: "api", task: "then lint" },
  ]);
  for (const part of ["shop", "run tests", "api", "then lint"])
    expect(text()).toContain(part);
});

test("a task longer than the card must be scrolled through before Send", async () => {
  const box = { scrollTop: 0, clientHeight: 100, scrollHeight: 900 };
  act(() => renderer.unmount());
  await act(async () => {
    renderer = create(
      <RelayConfirm spoken align="bottom" backend={backend} />,
      { createNodeMock: () => box },
    );
  });
  emit("claude-relay-confirm", view(7, "run\n".repeat(40)));
  act(() => jest.advanceTimersByTime(CONFIRM_ARM_MS));
  const send = () => button("assistant.relayConfirm.send");
  expect(send().props.disabled).toBe(true);
  expect(text()).not.toContain("assistant.relayConfirm.spoken");
  act(() =>
    renderer.root
      .findByType("pre")
      .props.onScroll({ currentTarget: { ...box, scrollTop: 800 } }),
  );
  expect(send().props.disabled).toBe(false);
});
