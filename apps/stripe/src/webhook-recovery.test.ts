import { expect, test } from "bun:test";

// Module replacements live in a subprocess so other billing tests keep their
// real integrations and the route keeps its production error policy.
test("the webhook route completes once its database recovers", async () => {
  const child = Bun.spawn(
    [
      process.execPath,
      "--eval",
      `
    import { mock } from "bun:test";
    import assert from "node:assert/strict";
    import { Hono } from "hono";
    mock.module("./src/env", () => ({ env: { NODE_ENV: "production" } }));
    const receipts = new Set();
    let recovering = true;
    mock.module("./src/integration/stripe-sync", () => ({ stripeSync: {
      async processWebhook(body, signature) {
        assert.equal(signature, "verified-signature");
        if (recovering) { recovering = false; throw { code: "57P03" }; }
        receipts.add(JSON.parse(body).id);
      },
    } }));
    let noticeFailure = true;
    let acknowledged = false;
    mock.module("./src/subscription-notices", () => ({ async sendSubscriptionAcknowledgment() {
      if (noticeFailure) { noticeFailure = false; throw new Error("notice provider unavailable"); }
      acknowledged = true;
    } }));
    const reconciled = new Set();
    mock.module("./src/billing-bridge", () => ({ async syncBillingBridge(event) {
      assert.ok(receipts.has(event.id));
      reconciled.add(event.id);
    } }));
    for (const [path, names] of [
      ["analytics", ["captureBillingEvent", "captureTrialEndingEmailSent"]],
      ["new-customer-alert", ["sendNewCustomerAlert"]],
      ["personal-plan-transition", ["scheduleReplacedPersonalPlanCancellation"]],
      ["referral-rewards", ["issueReferralReward"]],
      ["referral-month-worker", ["recordReferralTrial"]],
      ["subscription-welcome-email", ["sendSubscriptionWelcomeEmail"]],
      ["trial-emails", ["sendTrialEndingEmail"]],
    ]) mock.module("./src/" + path, () => Object.fromEntries(names.map(name => [name, async () => {}])));
    mock.module("./src/error-reporting", () => ({ captureOperationalError(error) { if (error.message !== "notice provider unavailable") throw error; } }));
    const { webhook } = await import("./src/routes/webhook");
    const event = { id: "evt_recovery", type: "customer.created", data: { object: { id: "cus_recovery" } } };
    const app = new Hono();
    app.use("*", async (c, next) => {
      c.set("stripeEvent", event);
      c.set("stripeRawBody", JSON.stringify(event));
      c.set("stripeSignature", "verified-signature");
      await next();
    });
    app.route("/webhook", webhook);
    const failed = await app.request("/webhook/stripe", { method: "POST" });
    assert.equal(failed.status, 500);
    assert.equal(acknowledged, false);
    const response = await app.request("/webhook/stripe", { method: "POST" });
    assert.equal(response.status, 200);
    assert.deepEqual(await response.json(), { ok: true });
    assert.deepEqual([...receipts], [event.id]);
    assert.deepEqual([...reconciled], [event.id]);
    assert.equal(acknowledged, true);
  `,
    ],
    {
      cwd: new URL("..", import.meta.url).pathname,
      stdout: "pipe",
      stderr: "pipe",
    },
  );
  const [code, stderr] = await Promise.all([
    child.exited,
    new Response(child.stderr).text(),
  ]);
  expect(stderr).toBe("");
  expect(code).toBe(0);
});

test("Stage 7 needs_review escalation reports operational telemetry without blocking webhook Stages 8-10", async () => {
  const child = Bun.spawn(
    [
      process.execPath,
      "--eval",
      `
    import { mock } from "bun:test";
    import assert from "node:assert/strict";
    import { Hono } from "hono";
    mock.module("./src/env", () => ({ env: { NODE_ENV: "production" } }));
    mock.module("./src/integration/stripe-sync", () => ({ stripeSync: { async processWebhook() {} } }));
    mock.module("./src/billing-bridge", () => ({ async syncBillingBridge() {} }));
    mock.module("./src/personal-plan-transition", () => ({ async scheduleReplacedPersonalPlanCancellation() {} }));
    mock.module("./src/automatic-tax", () => ({ async enableAutomaticTaxForEvent() {} }));
    mock.module("./src/referral-month-worker", () => ({ async recordReferralTrial() {} }));
    mock.module("./src/referral-rewards", () => ({ async issueReferralReward() {} }));
    mock.module("./src/analytics", () => ({
      async captureBillingEvent() {},
      async captureTrialEndingEmailSent() {},
    }));
    mock.module("./src/subscription-notices", () => ({
      async sendSubscriptionAcknowledgment() {
        return {
          state: "needs_review",
          key: "subscription-ack:sub_stuck",
          attemptedAt: new Date("2026-10-01T00:00:00Z"),
        };
      },
    }));
    const downstream = [];
    mock.module("./src/subscription-welcome-email", () => ({
      async sendSubscriptionWelcomeEmail() { downstream.push("welcome"); },
    }));
    mock.module("./src/trial-emails", () => ({
      async sendTrialEndingEmail() { downstream.push("trial_ending"); return null; },
    }));
    mock.module("./src/new-customer-alert", () => ({
      async sendNewCustomerAlert() { downstream.push("new_customer_alert"); },
    }));
    const reported = [];
    mock.module("./src/error-reporting", () => ({
      captureOperationalError(error, options) {
        reported.push({ message: error.message, operation: options.operation, context: options.context });
      },
    }));
    const { webhook } = await import("./src/routes/webhook");
    const event = { id: "evt_sub_updated", type: "customer.subscription.updated", data: { object: { id: "sub_stuck" } } };
    const app = new Hono();
    app.use("*", async (c, next) => {
      c.set("stripeEvent", event);
      c.set("stripeRawBody", JSON.stringify(event));
      c.set("stripeSignature", "verified-signature");
      await next();
    });
    app.route("/webhook", webhook);
    const response = await app.request("/webhook/stripe", { method: "POST" });
    assert.equal(response.status, 200);
    assert.deepEqual(await response.json(), { ok: true });
    assert.deepEqual(downstream, ["welcome", "trial_ending", "new_customer_alert"]);
    assert.equal(reported.length, 1);
    assert.equal(reported[0].operation, "subscription_acknowledgment_needs_review");
    assert.equal(reported[0].context.delivery_key, "subscription-ack:sub_stuck");
  `,
    ],
    {
      cwd: new URL("..", import.meta.url).pathname,
      stdout: "pipe",
      stderr: "pipe",
    },
  );
  const [code, stderr] = await Promise.all([
    child.exited,
    new Response(child.stderr).text(),
  ]);
  expect(stderr).toBe("");
  expect(code).toBe(0);
});

test("Stage 7 retryable_failed returns HTTP 500 and reports operational telemetry without running Stages 8-10", async () => {
  const child = Bun.spawn(
    [
      process.execPath,
      "--eval",
      `
    import { mock } from "bun:test";
    import assert from "node:assert/strict";
    import { Hono } from "hono";
    mock.module("./src/env", () => ({ env: { NODE_ENV: "production" } }));
    mock.module("./src/integration/stripe-sync", () => ({ stripeSync: { async processWebhook() {} } }));
    mock.module("./src/billing-bridge", () => ({ async syncBillingBridge() {} }));
    mock.module("./src/personal-plan-transition", () => ({ async scheduleReplacedPersonalPlanCancellation() {} }));
    mock.module("./src/automatic-tax", () => ({ async enableAutomaticTaxForEvent() {} }));
    mock.module("./src/referral-month-worker", () => ({ async recordReferralTrial() {} }));
    mock.module("./src/referral-rewards", () => ({ async issueReferralReward() {} }));
    mock.module("./src/analytics", () => ({
      async captureBillingEvent() {},
      async captureTrialEndingEmailSent() {},
    }));
    let shouldFail = true;
    mock.module("./src/subscription-notices", () => ({
      async sendSubscriptionAcknowledgment() {
        if (shouldFail) {
          shouldFail = false;
          return {
            state: "retryable_failed",
            key: "subscription-ack:sub_retry",
            error: new Error("loops timeout"),
          };
        }
        return {
          state: "sent",
          key: "subscription-ack:sub_retry",
          alreadySent: false,
        };
      },
    }));
    const downstream = [];
    mock.module("./src/subscription-welcome-email", () => ({
      async sendSubscriptionWelcomeEmail() { downstream.push("welcome"); },
    }));
    mock.module("./src/trial-emails", () => ({
      async sendTrialEndingEmail() { downstream.push("trial_ending"); return null; },
    }));
    mock.module("./src/new-customer-alert", () => ({
      async sendNewCustomerAlert() { downstream.push("new_customer_alert"); },
    }));
    const reported = [];
    mock.module("./src/error-reporting", () => ({
      captureOperationalError(error, options) {
        reported.push({ message: error.message, operation: options.operation, context: options.context });
      },
    }));
    const { webhook } = await import("./src/routes/webhook");
    const event = { id: "evt_sub_retry", type: "invoice.paid", data: { object: { id: "in_retry" } } };
    const app = new Hono();
    app.use("*", async (c, next) => {
      c.set("stripeEvent", event);
      c.set("stripeRawBody", JSON.stringify(event));
      c.set("stripeSignature", "verified-signature");
      await next();
    });
    app.route("/webhook", webhook);
    const failed = await app.request("/webhook/stripe", { method: "POST" });
    assert.equal(failed.status, 500);
    assert.deepEqual(await failed.json(), { error: "subscription_acknowledgment_failed" });
    assert.deepEqual(downstream, []);
    assert.equal(reported.length, 1);
    assert.equal(reported[0].operation, "subscription_acknowledgment_send");
    assert.equal(reported[0].message, "loops timeout");
    assert.equal(reported[0].context.delivery_key, "subscription-ack:sub_retry");

    const recovered = await app.request("/webhook/stripe", { method: "POST" });
    assert.equal(recovered.status, 200);
    assert.deepEqual(await recovered.json(), { ok: true });
    assert.deepEqual(downstream, ["welcome", "trial_ending", "new_customer_alert"]);
  `,
    ],
    {
      cwd: new URL("..", import.meta.url).pathname,
      stdout: "pipe",
      stderr: "pipe",
    },
  );
  const [code, stderr] = await Promise.all([
    child.exited,
    new Response(child.stderr).text(),
  ]);
  expect(stderr).toBe("");
  expect(code).toBe(0);
});
