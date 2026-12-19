import assert from "node:assert/strict";
import { createRequire } from "node:module";
import test from "node:test";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";

import {
  type ConnectFlowState,
  type ConnectFlowEvent,
  nextConnectFlow,
  useConnectFlow,
} from "./integration-connect-flow.ts";

const require = createRequire(import.meta.url);
const { JSDOM } = require("jsdom") as {
  JSDOM: new (html?: string) => {
    window: Window & typeof globalThis & { close: () => void };
  };
};

const release = () => {};
const idle: ConnectFlowState = { status: "idle" };
const connecting: ConnectFlowState = { status: "connecting", release };
const success: ConnectFlowState = { status: "success" };
const error: ConnectFlowState = { status: "error", message: "Denied" };
const start: ConnectFlowEvent = { type: "start", release };
const cancel: ConnectFlowEvent = { type: "cancel" };
const succeed: ConnectFlowEvent = { type: "succeed" };
const fail: ConnectFlowEvent = { type: "fail", message: "Blocked" };
const reset: ConnectFlowEvent = { type: "reset" };

test("connect flow only settles an open sign-in and only starts from idle or error", () => {
  const table: [ConnectFlowState, ConnectFlowEvent, ConnectFlowState][] = [
    [idle, start, connecting],
    [error, start, connecting],
    [connecting, start, connecting],
    [success, start, success],
    [connecting, cancel, idle],
    [connecting, succeed, success],
    [connecting, fail, { status: "error", message: "Blocked" }],
    [success, cancel, success],
    [error, succeed, error],
    [idle, fail, idle],
  ];

  for (const [state, event, next] of table) {
    assert.deepEqual(
      nextConnectFlow(state, event),
      next,
      `${state.status} + ${event.type}`,
    );
  }
});

test("Try again without a session token clears a stale sign-in error", () => {
  assert.deepEqual(nextConnectFlow(error, reset), idle);
  assert.equal(nextConnectFlow(connecting, reset), connecting);
});

async function withConnectFlow(
  run: (flow: {
    current: () => ConnectFlowState;
    send: (event: ConnectFlowEvent) => Promise<boolean>;
    unmount: () => Promise<void>;
  }) => Promise<void>,
) {
  const dom = new JSDOM('<div id="root"></div>');
  const previous = {
    window: globalThis.window,
    document: globalThis.document,
    IS_REACT_ACT_ENVIRONMENT: Reflect.get(
      globalThis,
      "IS_REACT_ACT_ENVIRONMENT",
    ),
  };
  for (const [key, value] of Object.entries({
    window: dom.window,
    document: dom.window.document,
    IS_REACT_ACT_ENVIRONMENT: true,
  })) {
    Object.defineProperty(globalThis, key, { configurable: true, value });
  }

  let latest: ReturnType<typeof useConnectFlow> | undefined;
  function Probe() {
    latest = useConnectFlow();
    return null;
  }

  const rootElement = dom.window.document.getElementById("root");
  assert.ok(rootElement);
  const root = createRoot(rootElement);
  let mounted = true;
  const unmount = async () => {
    if (!mounted) return;
    mounted = false;
    await act(async () => root.unmount());
  };

  try {
    await act(async () => root.render(createElement(Probe)));
    await run({
      current: () => latest![0],
      send: async (event) => {
        let accepted = false;
        await act(async () => {
          accepted = latest![1](event);
        });
        return accepted;
      },
      unmount,
    });
  } finally {
    await unmount();
    dom.window.close();
    for (const [key, value] of Object.entries(previous)) {
      if (value === undefined) Reflect.deleteProperty(globalThis, key);
      else
        Object.defineProperty(globalThis, key, { configurable: true, value });
    }
  }
}

test("a failed sign-in releases its window once, ignores a later close, and can be retried", async () => {
  await withConnectFlow(async ({ current, send }) => {
    let releases = 0;
    await send({ type: "start", release: () => releases++ });
    assert.equal(await send({ type: "fail", message: "Blocked" }), true);
    assert.equal(await send({ type: "cancel" }), false);
    assert.deepEqual(current(), { status: "error", message: "Blocked" });
    assert.equal(releases, 1);

    assert.equal(
      await send({ type: "start", release: () => releases++ }),
      true,
    );
    assert.equal(current().status, "connecting");
  });
});

test("leaving the page mid sign-in releases it and ignores its late result", async () => {
  await withConnectFlow(async ({ send, unmount }) => {
    let releases = 0;
    await send({ type: "start", release: () => releases++ });

    await unmount();

    assert.equal(releases, 1);
    assert.equal(await send({ type: "succeed" }), false);
    assert.equal(await send({ type: "fail", message: "Late" }), false);
    assert.equal(releases, 1);
  });
});
