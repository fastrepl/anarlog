import { expect, test } from "bun:test";

test("each webhook stage failure keeps its HTTP result, telemetry and later stages", async () => {
  const child = Bun.spawn(
    [
      process.execPath,
      "--eval",
      `
    import { mock } from "bun:test";
    import assert from "node:assert/strict";
    import { Hono } from "hono";
    const env = { NODE_ENV: "production" };
    mock.module("./src/env", () => ({ env }));
    let plan = {};
    let calls = [];
    let args = {};
    const stage = (name) => async (...received) => {
      calls.push(name);
      args[name] = received;
      if (!(name in plan)) return undefined;
      if (plan[name] instanceof Error) throw plan[name];
      return plan[name];
    };
    mock.module("./src/integration/stripe-sync", () => ({ stripeSync: { processWebhook: stage("sync") } }));
    mock.module("./src/billing-bridge", () => ({ syncBillingBridge: stage("bridge") }));
    mock.module("./src/personal-plan-transition", () => ({ scheduleReplacedPersonalPlanCancellation: stage("plan") }));
    mock.module("./src/automatic-tax", () => ({ enableAutomaticTaxForEvent: stage("tax") }));
    mock.module("./src/referral-month-worker", () => ({ recordReferralTrial: stage("referral_trial") }));
    mock.module("./src/referral-rewards", () => ({ issueReferralReward: stage("referral_reward") }));
    mock.module("./src/analytics", () => ({
      captureBillingEvent: stage("analytics"),
      captureTrialEndingEmailSent: stage("trial_analytics"),
    }));
    mock.module("./src/subscription-notices", () => ({ sendSubscriptionAcknowledgment: stage("ack") }));
    mock.module("./src/subscription-welcome-email", () => ({ sendSubscriptionWelcomeEmail: stage("welcome") }));
    mock.module("./src/trial-emails", () => ({ sendTrialEndingEmail: stage("trial") }));
    mock.module("./src/new-customer-alert", () => ({ sendNewCustomerAlert: stage("alert") }));
    let reported = [];
    mock.module("./src/error-reporting", () => ({
      captureOperationalError(error, options) {
        reported.push([options.operation, options.level ?? "error", error.message, options.tags, options.context ?? null]);
      },
    }));
    let logged = [];
    console.error = (error) => logged.push(error.message);
    const { webhook } = await import("./src/routes/webhook");
    const event = { id: "evt_stage", type: "customer.subscription.updated", created: 1700000000, api_version: "2026-01-01", data: { object: { id: "sub_stage" } } };
    const app = new Hono();
    app.use("*", async (c, next) => {
      c.set("stripeEvent", event);
      c.set("stripeRawBody", "raw-body");
      c.set("stripeSignature", "verified-signature");
      await next();
    });
    app.route("/webhook", webhook);
    const all = ["sync", "bridge", "plan", "tax", "referral_trial", "referral_reward", "analytics", "ack", "welcome", "trial", "alert"];
    const upTo = (name) => all.slice(0, all.indexOf(name) + 1);
    const tags = { event_type: event.type };
    const ok = { ok: true };
    const receipt = { transactionalId: "tx_trial", trialEnd: 1700500000, userId: "user_1" };
    const rows = [
      ["no failure", {}, 200, ok, [], all],
      ["stripe sync", { sync: new Error("sync") }, 500, { error: "stripe_sync_failed" },
        [["stripe_webhook_process", "error", "sync", tags, { api_version: "2026-01-01" }]], upTo("sync")],
      ["unhandled event", { sync: new Error("Unhandled webhook event") }, 200, ok,
        [["stripe_webhook_unhandled_event", "warning", "Unhandled webhook event", { webhook: "stripe", event_type: event.type, api_version: "2026-01-01" }, null]], all],
      ["stripe sync outside production", { sync: new Error("sync") }, 200, ok, [], all, "development"],
      ["billing bridge", { bridge: new Error("bridge") }, 500, { error: "billing_bridge_sync_failed" },
        [["billing_bridge_sync", "error", "bridge", tags, null]], upTo("bridge")],
      ["personal plan", { plan: new Error("plan") }, 500, { error: "personal_plan_transition_failed" },
        [["personal_plan_transition", "error", "plan", tags, null]], upTo("plan")],
      ["automatic tax", { tax: new Error("tax") }, 200, ok,
        [["automatic_tax_enable", "warning", "tax", tags, null]], all],
      ["referral trial", { referral_trial: new Error("referral_trial") }, 500, { error: "referral_reward_failed" },
        [["referral_reward_issue", "error", "referral_trial", tags, null]], upTo("referral_trial")],
      ["referral reward", { referral_reward: new Error("referral_reward") }, 500, { error: "referral_reward_failed" },
        [["referral_reward_issue", "error", "referral_reward", tags, null]], upTo("referral_reward")],
      ["billing analytics", { analytics: new Error("analytics") }, 200, ok,
        [["billing_analytics_capture", "warning", "analytics", tags, null]], all],
      ["acknowledgment throws", { ack: new Error("ack") }, 500, { error: "subscription_acknowledgment_failed" },
        [["subscription_acknowledgment_send", "error", "ack", tags, null]], upTo("ack")],
      ["acknowledgment needs review", { ack: { state: "needs_review", key: "ack_key" } }, 200, ok,
        [["subscription_acknowledgment_needs_review", "error", "Subscription email delivery requires review: ack_key", tags, { delivery_key: "ack_key" }]], all],
      ["acknowledgment retryable", { ack: { state: "retryable_failed", key: "ack_key", error: new Error("loops timeout") } }, 500, { error: "subscription_acknowledgment_failed" },
        [["subscription_acknowledgment_send", "error", "loops timeout", tags, { delivery_key: "ack_key" }]], upTo("ack")],
      ["welcome email", { welcome: new Error("welcome") }, 200, ok,
        [["subscription_welcome_email_send", "error", "welcome", tags, null]], all],
      ["trial email", { trial: new Error("trial") }, 200, ok,
        [["trial_email_send", "error", "trial", tags, null]], all],
      ["trial email analytics", { trial: receipt, trial_analytics: new Error("trial_analytics") }, 200, ok,
        [["trial_email_analytics_capture", "warning", "trial_analytics", tags, null]], [...upTo("trial"), "trial_analytics", "alert"]],
      ["new customer alert", { alert: new Error("alert") }, 200, ok,
        [["new_customer_alert_send", "warning", "alert", tags, null]], all],
    ];
    for (const [name, nextPlan, status, body, reports, ran, nodeEnv = "production"] of rows) {
      env.NODE_ENV = nodeEnv;
      plan = nextPlan;
      calls = [];
      args = {};
      reported = [];
      logged = [];
      const response = await app.request("/webhook/stripe", { method: "POST" });
      assert.equal(response.status, status, name);
      assert.deepEqual(await response.json(), body, name);
      assert.deepEqual(reported, reports, name);
      assert.deepEqual(calls, ran, name);
      assert.deepEqual(logged, nodeEnv === "production" ? [] : ["sync"], name);
      assert.deepEqual(args.sync, ["raw-body", "verified-signature"], name);
      for (const stage of ran.filter((stage) => stage !== "sync" && stage !== "trial_analytics")) assert.deepEqual(args[stage], [event], name);
      if (ran.includes("trial_analytics")) assert.deepEqual(args.trial_analytics, [{ eventCreated: event.created, eventId: event.id, ...receipt }], name);
    }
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
