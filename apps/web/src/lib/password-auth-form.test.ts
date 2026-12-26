import assert from "node:assert/strict";
import test from "node:test";

import {
  initialPasswordAuth,
  nextPasswordAuth,
  type PasswordAuthEvent,
  type PasswordAuthState,
  submitPasswordAuth,
} from "./password-auth-form.ts";

const run = (state: PasswordAuthState, ...events: PasswordAuthEvent[]) =>
  events.reduce(nextPasswordAuth, state);

const signIn = { type: "submit", password: "pw", confirmPassword: "" } as const;
const signUp = {
  type: "submit",
  password: "secret1",
  confirmPassword: "secret1",
} as const;
const editing = { type: "settle", phase: { status: "editing" } } as const;

test("a captcha token is handed to exactly one submit and the widget resets after every attempt", () => {
  const solved = run(initialPasswordAuth, { type: "captcha", token: "t1" });

  const first = run(solved, signIn);
  assert.deepEqual(first.phase, { status: "submitting", captchaToken: "t1" });
  assert.deepEqual(first.captcha, { key: 1 });
  assert.equal(run(first, signIn), first);

  const failed = run(first, {
    type: "settle",
    phase: { status: "error", message: "Invalid login credentials" },
  });
  const retry = run(failed, signIn);
  assert.deepEqual(retry.phase, {
    status: "submitting",
    captchaToken: undefined,
  });
  assert.deepEqual(retry.captcha, { key: 2 });

  const resolved = run(
    retry,
    editing,
    { type: "captcha", token: "t2" },
    signIn,
  );
  assert.deepEqual(resolved.phase, {
    status: "submitting",
    captchaToken: "t2",
  });
  assert.deepEqual(resolved.captcha, { key: 3 });
});

test("sign-up validation errors keep the solved captcha for the next attempt", () => {
  const solved = run(
    initialPasswordAuth,
    { type: "toggle" },
    { type: "captcha", token: "t1" },
  );
  const cases: [PasswordAuthEvent, string][] = [
    [
      { type: "submit", password: "secret1", confirmPassword: "other" },
      "Passwords do not match",
    ],
    [
      { type: "submit", password: "short", confirmPassword: "short" },
      "Password must be at least 6 characters",
    ],
  ];
  for (const [event, message] of cases) {
    const next = run(solved, event);
    assert.deepEqual(next.phase, { status: "error", message });
    assert.deepEqual(next.captcha, solved.captcha);
  }
  assert.equal(
    run(initialPasswordAuth, {
      type: "submit",
      password: "x",
      confirmPassword: "",
    }).phase.status,
    "submitting",
  );
});

test("a submit settles once into submitted, error, or back to editing", () => {
  const submitting = run(initialPasswordAuth, { type: "toggle" }, signUp);
  const phases = [
    { status: "submitted" },
    { status: "error", message: "User already registered" },
    { status: "editing" },
  ] as const;
  for (const phase of phases) {
    const settled = run(submitting, { type: "settle", phase });
    assert.deepEqual(settled.phase, phase);
    assert.equal(run(settled, editing), settled);
  }
});

test("switching between sign-in and sign-up clears an error but not an in-flight submit or captcha", () => {
  const failed = run(
    initialPasswordAuth,
    { type: "captcha", token: "t1" },
    { type: "toggle" },
    { type: "submit", password: "secret1", confirmPassword: "other" },
  );
  const switched = run(failed, { type: "toggle" });
  assert.deepEqual(switched, {
    mode: "signIn",
    captcha: { token: "t1", key: 0 },
    phase: { status: "editing" },
  });

  const inFlight = run(switched, signIn, { type: "toggle" });
  assert.equal(inFlight.mode, "signUp");
  assert.deepEqual(inFlight.phase, {
    status: "submitting",
    captchaToken: "t1",
  });
});

test("a second submit while one is in flight dispatches no request and reuses no captcha token", () => {
  const requests: (string | undefined)[] = [];
  const invalid: string[] = [];
  const effects = {
    invalid: () => invalid.push("invalid"),
    request: (captchaToken?: string) => requests.push(captchaToken),
  };
  const solved = run(initialPasswordAuth, { type: "captcha", token: "t1" });

  const first = submitPasswordAuth(solved, signIn, effects);
  const second = submitPasswordAuth(first, signIn, effects);
  assert.equal(second, first);
  assert.deepEqual(requests, ["t1"]);

  const signingUp = run(initialPasswordAuth, { type: "toggle" });
  submitPasswordAuth(
    signingUp,
    { type: "submit", password: "short", confirmPassword: "short" },
    effects,
  );
  assert.deepEqual(invalid, ["invalid"]);
  assert.deepEqual(requests, ["t1"]);
});
