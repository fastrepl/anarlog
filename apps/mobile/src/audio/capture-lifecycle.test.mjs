import assert from "node:assert/strict";
import test from "node:test";

import {
  beginMobileCapture,
  endMobileCapture,
  getMobileCaptureActive,
  isMobileSessionCaptureActive,
  registerMobileCapture,
  reserveMobileCapture,
  stopMobileCapture,
} from "./capture-lifecycle.ts";

test("keeps the mobile gate open until every active capture is settled", () => {
  beginMobileCapture("session-1");
  beginMobileCapture("session-2");
  assert.equal(getMobileCaptureActive(), true);

  endMobileCapture("session-1");
  assert.equal(getMobileCaptureActive(), true);

  endMobileCapture("session-2");
  assert.equal(getMobileCaptureActive(), false);
});

test("stops the active capture through the registered handler", async () => {
  const stopped = [];
  beginMobileCapture("session-1", async () => {
    stopped.push("session-1");
    endMobileCapture("session-1");
  });

  assert.equal(await stopMobileCapture(), true);
  assert.deepEqual(stopped, ["session-1"]);
  assert.equal(getMobileCaptureActive(), false);
  assert.equal(await stopMobileCapture(), false);
});

test("waits for a starting capture to register its stop handler", async () => {
  beginMobileCapture("session-1");
  const stopRequested = stopMobileCapture();

  beginMobileCapture("session-1", async () => {
    endMobileCapture("session-1");
  });

  assert.equal(await stopRequested, true);
  assert.equal(getMobileCaptureActive(), false);
});

const pending = Symbol("pending");
const settledOrPending = (promise) =>
  Promise.race([
    promise,
    new Promise((resolve) => setImmediate(() => resolve(pending))),
  ]);

test("capture transitions: reserve, register and end from each state", async () => {
  const stopped = [];
  const stopAs = (name) => async () => {
    stopped.push(name);
  };
  const enter = {
    none: () => {},
    reserved: () => reserveMobileCapture("table"),
    registered: () => registerMobileCapture("table", stopAs("first")),
  };
  const act = {
    reserve: () => reserveMobileCapture("table"),
    register: () => registerMobileCapture("table", stopAs("second")),
    end: () => endMobileCapture("table"),
  };
  const observe = async () => {
    if (!isMobileSessionCaptureActive("table")) return "none";
    const stopping = stopMobileCapture();
    const outcome = await settledOrPending(stopping);
    endMobileCapture("table");
    await stopping;
    return outcome === pending ? "reserved" : `registered:${stopped.pop()}`;
  };
  const table = [
    ["none", "reserve", "reserved"],
    ["none", "register", "registered:second"],
    ["none", "end", "none"],
    ["reserved", "reserve", "reserved"],
    ["reserved", "register", "registered:second"],
    ["reserved", "end", "none"],
    ["registered", "reserve", "registered:first"],
    ["registered", "register", "registered:second"],
    ["registered", "end", "none"],
  ];

  for (const [from, action, expected] of table) {
    enter[from]();
    act[action]();
    assert.equal(
      getMobileCaptureActive(),
      expected !== "none",
      `${from} + ${action}`,
    );
    assert.equal(await observe(), expected, `${from} + ${action}`);
    assert.equal(getMobileCaptureActive(), false);
  }
});

test("end of a reserved session resolves its waiters with null", async () => {
  const stopped = [];
  reserveMobileCapture("reserved");
  const first = stopMobileCapture();
  const second = stopMobileCapture();

  endMobileCapture("reserved");
  registerMobileCapture("reserved", async () => {
    stopped.push("reserved");
  });

  assert.equal(await first, false);
  assert.equal(await second, false);
  assert.deepEqual(stopped, []);
  endMobileCapture("reserved");
  assert.equal(getMobileCaptureActive(), false);
});

test("stop waits for a reserved session's registration", async () => {
  const stopped = [];
  reserveMobileCapture("reserved");
  const stopping = stopMobileCapture();

  assert.equal(await settledOrPending(stopping), pending);
  assert.deepEqual(stopped, []);

  registerMobileCapture("reserved", async () => {
    stopped.push("reserved");
    endMobileCapture("reserved");
  });

  assert.equal(await stopping, true);
  assert.deepEqual(stopped, ["reserved"]);
  assert.equal(getMobileCaptureActive(), false);
});

test("a stop on a reservation that never registers resolves once its wait expires", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  t.after(() => endMobileCapture("orphan"));
  reserveMobileCapture("orphan");
  const stopping = stopMobileCapture();

  assert.equal(await settledOrPending(stopping), pending);

  t.mock.timers.tick(60_000);

  assert.equal(await settledOrPending(stopping), false);
  assert.equal(getMobileCaptureActive(), false);
});

test("an expired stop wait never ends a capture that registered in time", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  reserveMobileCapture("in-time");
  const stopping = stopMobileCapture();
  registerMobileCapture("in-time", async () => {});

  assert.equal(await stopping, true);

  t.mock.timers.tick(60_000);

  assert.equal(isMobileSessionCaptureActive("in-time"), true);
  endMobileCapture("in-time");
});

test("a capture that registers after its stop's wait expired is stopped at once", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  t.after(() => endMobileCapture("late"));
  const stopped = [];
  reserveMobileCapture("late");
  const stopping = stopMobileCapture();
  t.mock.timers.tick(60_000);
  assert.equal(await stopping, false);

  registerMobileCapture("late", async () => {
    stopped.push("late");
    endMobileCapture("late");
  });
  await new Promise(setImmediate);

  assert.deepEqual(stopped, ["late"]);
  assert.equal(getMobileCaptureActive(), false);
});
