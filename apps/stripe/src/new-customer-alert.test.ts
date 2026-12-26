import { describe, expect, it } from "bun:test";
import type Stripe from "stripe";

import {
  sendNewCustomerAlert,
  type NewCustomerAlertDependencies,
} from "./new-customer-alert";

type Post = { webhookUrl: string; text: string };

const LINK = "<https://dashboard.stripe.com/customers/cus_new|new@example.com>";

function stripeEvent(
  type: string,
  object: Record<string, unknown>,
  data: Record<string, unknown> = {},
): Stripe.Event {
  return {
    id: "evt_1",
    type,
    livemode: true,
    data: { object, ...data },
  } as unknown as Stripe.Event;
}

function customer(
  metadata: Record<string, string>,
  overrides: Record<string, unknown> = {},
) {
  return { id: "cus_new", email: "new@example.com", metadata, ...overrides };
}

function subscription(status: string) {
  return {
    id: "sub_new",
    customer: "cus_new",
    status,
    items: { data: [{ price: { product: "prod_1" } }] },
  };
}

function dependencies(
  posts: Post[],
  overrides: Partial<NewCustomerAlertDependencies> = {},
  customerMetadata: Record<string, string> = { userId: "user-1" },
): NewCustomerAlertDependencies {
  return {
    anarlogWebhookUrl: "https://hooks.example/anarlog",
    charWebhookUrl: "https://hooks.example/char",
    getCustomer: async () =>
      customer(customerMetadata) as unknown as Stripe.Customer,
    getSubscription: async () =>
      subscription("active") as unknown as Stripe.Subscription,
    hasPaidInvoice: async () => true,
    isClaimed: async () => false,
    getProductName: async () => "Anarlog Pro",
    deliverOnce: async (_keys, post) => {
      await post();
      return true;
    },
    postSlackMessage: async (webhookUrl, text) => {
      posts.push({ webhookUrl, text });
    },
    ...overrides,
  };
}

describe("sendNewCustomerAlert", () => {
  it("announces an Anarlog signup when its Stripe customer is created", async () => {
    const posts: Post[] = [];

    const result = await sendNewCustomerAlert(
      stripeEvent("customer.created", customer({ userId: "user-1" })),
      dependencies(posts),
    );

    expect(result).toEqual({ product: "anarlog", kind: "signup" });
    expect(posts).toEqual([
      {
        webhookUrl: "https://hooks.example/anarlog",
        text: `${LINK} signed up to Anarlog`,
      },
    ]);
  });

  it("does not announce workspace or Char customers as signups", async () => {
    const posts: Post[] = [];

    await sendNewCustomerAlert(
      stripeEvent("customer.created", customer({ workspaceId: "ws-1" })),
      dependencies(posts),
    );
    await sendNewCustomerAlert(
      stripeEvent("customer.created", customer({ autumn_id: "member-1" })),
      dependencies(posts),
    );
    await sendNewCustomerAlert(
      stripeEvent(
        "customer.created",
        customer({ autumn_id: "member-1", userId: "user-1" }),
      ),
      dependencies(posts),
    );

    expect(posts).toEqual([]);
  });

  it("announces a subscription that starts paid", async () => {
    const posts: Post[] = [];

    const result = await sendNewCustomerAlert(
      stripeEvent("customer.subscription.created", subscription("active")),
      dependencies(posts),
    );

    expect(result).toEqual({ product: "anarlog", kind: "plan" });
    expect(posts).toEqual([
      {
        webhookUrl: "https://hooks.example/anarlog",
        text: `${LINK} started Pro plan`,
      },
    ]);
  });

  it("announces a Char trial converting to paid in the Char channel", async () => {
    const posts: Post[] = [];

    const result = await sendNewCustomerAlert(
      stripeEvent("customer.subscription.updated", subscription("active"), {
        previous_attributes: { status: "trialing" },
      }),
      dependencies(
        posts,
        { getProductName: async () => "Char Max" },
        { autumn_id: "member-1" },
      ),
    );

    expect(result).toEqual({ product: "char", kind: "plan" });
    expect(posts).toEqual([
      {
        webhookUrl: "https://hooks.example/char",
        text: `${LINK} started Max plan`,
      },
    ]);
  });

  it("ignores updates that are not a first paid start", async () => {
    const posts: Post[] = [];
    const results = await Promise.all([
      sendNewCustomerAlert(
        stripeEvent("customer.subscription.updated", subscription("active"), {
          previous_attributes: { status: "past_due" },
        }),
        dependencies(posts),
      ),
      sendNewCustomerAlert(
        stripeEvent("customer.subscription.updated", subscription("canceled"), {
          previous_attributes: { status: "trialing" },
        }),
        dependencies(posts),
      ),
    ]);

    expect(results).toEqual([null, null]);
    expect(posts).toEqual([]);
  });

  it("escapes Slack control characters and links test-mode customers", async () => {
    const posts: Post[] = [];

    await sendNewCustomerAlert(
      {
        ...stripeEvent(
          "customer.created",
          customer({ userId: "user-1" }, { email: "a<b>&c@example.com" }),
        ),
        livemode: false,
      } as Stripe.Event,
      dependencies(posts),
    );
    await sendNewCustomerAlert(
      stripeEvent("customer.subscription.created", subscription("active")),
      dependencies(posts, { getProductName: async () => "Anarlog <Pro>" }),
    );

    expect(posts.map((post) => post.text)).toEqual([
      "<https://dashboard.stripe.com/test/customers/cus_new|a&lt;b&gt;&amp;c@example.com> signed up to Anarlog",
      `${LINK} started &lt;Pro&gt; plan`,
    ]);
  });

  it("skips a channel whose webhook is not configured", async () => {
    const posts: Post[] = [];

    const result = await sendNewCustomerAlert(
      stripeEvent("customer.created", customer({ userId: "user-1" })),
      dependencies(posts, { anarlogWebhookUrl: undefined }),
    );

    expect(result).toBeNull();
    expect(posts).toEqual([]);
  });
});

const JAN_31 = Date.UTC(2027, 0, 31) / 1000;

function invoice(overrides: Record<string, unknown> = {}) {
  return {
    id: "in_1",
    object: "invoice",
    customer: "cus_new",
    billing_reason: "subscription_cycle",
    amount_paid: 800,
    currency: "usd",
    attempt_count: 1,
    period_end: JAN_31,
    parent: { subscription_details: { subscription: "sub_new" } },
    ...overrides,
  };
}

function claims() {
  const claimed = new Set<string>();
  return {
    isClaimed: async (key: string) => claimed.has(key),
    deliverOnce: async (keys: string[], post: () => Promise<void>) => {
      const fresh = keys.every((key) => !claimed.has(key));
      keys.forEach((key) => claimed.add(key));
      if (fresh) await post();
      return fresh;
    },
  };
}

describe("subscription lifecycle alerts", () => {
  const updated = (
    current: Record<string, unknown>,
    previous: Record<string, unknown>,
  ) =>
    stripeEvent(
      "customer.subscription.updated",
      { ...subscription("active"), ...current },
      { previous_attributes: previous },
    );
  const deleted = (overrides: Record<string, unknown> = {}) =>
    stripeEvent("customer.subscription.deleted", {
      ...subscription("canceled"),
      ...overrides,
    });
  const unpaid = { hasPaidInvoice: async () => false };
  const paidInvoiceCreated = (created: number) => ({
    hasPaidInvoice: async (_id: string, since: number | null) =>
      created >= (since ?? 0),
  });

  const rows: Array<
    [
      string,
      Stripe.Event,
      string | null,
      Partial<NewCustomerAlertDependencies>?,
    ]
  > = [
    [
      "trial start",
      stripeEvent("customer.subscription.created", subscription("trialing")),
      "started Pro trial",
    ],
    [
      "paused cardless trial",
      stripeEvent("customer.subscription.paused", subscription("paused")),
      "Pro trial ended without upgrading",
    ],
    [
      "web trial canceled at its end, with only its trial invoice paid",
      deleted({ trial_end: JAN_31 }),
      "Pro trial ended without upgrading",
      paidInvoiceCreated(JAN_31 - 86_400),
    ],
    [
      "canceled plan with a paid or fully discounted invoice after its trial",
      deleted({ trial_end: JAN_31 }),
      "canceled Pro plan",
      paidInvoiceCreated(JAN_31),
    ],
    [
      "canceled plan in a referral month",
      deleted({
        trial_end: JAN_31,
        metadata: { referral_extension: "true" },
      }),
      "canceled Pro plan",
      unpaid,
    ],
    ["canceled plan without a trial", deleted(), "canceled Pro plan"],
    [
      "subscription whose first charge never succeeded",
      deleted(),
      null,
      unpaid,
    ],
    [
      "first charge that succeeds on retry",
      updated({}, { status: "incomplete" }),
      "started Pro plan",
    ],
    [
      "subscription created before its first charge succeeds",
      stripeEvent("customer.subscription.created", subscription("incomplete")),
      null,
    ],
    [
      "cancel_at replaced by cancellation at period end",
      updated(
        { cancel_at_period_end: true, cancel_at: JAN_31 },
        { cancel_at_period_end: false, cancel_at: JAN_31 - 86_400 },
      ),
      null,
    ],
    [
      "cancellation at period end replaced by cancel_at",
      updated(
        { cancel_at_period_end: false, cancel_at: JAN_31 },
        { cancel_at_period_end: true },
      ),
      null,
    ],
    [
      "undone cancel_at",
      updated({ cancel_at: null }, { cancel_at: JAN_31 }),
      "resumed Pro plan",
    ],
    [
      "cancellation at period end",
      updated(
        { cancel_at_period_end: true, cancel_at: JAN_31 },
        { cancel_at_period_end: false, cancel_at: null },
      ),
      "scheduled cancellation of Pro plan (ends Jan 31, 2027)",
    ],
    [
      "cancellation through cancel_at only",
      updated(
        { cancel_at_period_end: false, cancel_at: JAN_31 },
        { cancel_at: null },
      ),
      "scheduled cancellation of Pro plan (ends Jan 31, 2027)",
    ],
    [
      "moved cancellation date",
      updated({ cancel_at: JAN_31 }, { cancel_at: JAN_31 - 86_400 }),
      null,
    ],
    [
      "undone cancellation",
      updated(
        { cancel_at_period_end: false, cancel_at: null },
        { cancel_at_period_end: true, cancel_at: JAN_31 },
      ),
      "resumed Pro plan",
    ],
    [
      "renewal",
      stripeEvent("invoice.paid", invoice()),
      "renewed Pro plan (USD\u00a08.00)",
    ],
    [
      "first invoice after a trial",
      stripeEvent("invoice.paid", invoice()),
      null,
      {
        getSubscription: async () =>
          ({
            ...subscription("active"),
            trial_end: JAN_31,
          }) as unknown as Stripe.Subscription,
      },
    ],
    [
      "first invoice after a referral month",
      stripeEvent("invoice.paid", invoice()),
      "renewed Pro plan (USD\u00a08.00)",
      {
        getSubscription: async () =>
          ({
            ...subscription("active"),
            trial_end: JAN_31,
            metadata: { referral_extension: "true" },
          }) as unknown as Stripe.Subscription,
      },
    ],
    [
      "initial invoice",
      stripeEvent(
        "invoice.paid",
        invoice({ billing_reason: "subscription_create" }),
      ),
      null,
    ],
    [
      "zero-amount renewal",
      stripeEvent("invoice.paid", invoice({ amount_paid: 0 })),
      null,
    ],
    [
      "failed payment",
      stripeEvent("invoice.payment_failed", invoice({ amount_paid: 0 })),
      "payment failed for Pro plan",
    ],
    [
      "invoice without a subscription",
      stripeEvent("invoice.payment_failed", invoice({ parent: null })),
      null,
    ],
    [
      "cancellation caused by deleting the customer",
      deleted(),
      null,
      { getCustomer: async () => null },
    ],
  ];

  it.each(rows)("%s", async (_name, event, verb, overrides) => {
    const posts: Post[] = [];
    await sendNewCustomerAlert(event, dependencies(posts, overrides));
    expect(posts).toEqual(
      verb
        ? [
            {
              webhookUrl: "https://hooks.example/anarlog",
              text: `${LINK} ${verb}`,
            },
          ]
        : [],
    );
  });

  it("labels workspace subscriptions", async () => {
    const posts: Post[] = [];
    const deps = dependencies(
      posts,
      { getProductName: async () => "Anarlog Team" },
      { workspaceId: "ws-1" },
    );
    for (const event of [
      stripeEvent("customer.subscription.created", subscription("active")),
      stripeEvent("invoice.paid", invoice()),
      stripeEvent("invoice.payment_failed", invoice()),
      updated({ cancel_at: JAN_31 }, { cancel_at: null }),
      deleted(),
    ]) {
      await sendNewCustomerAlert(event, deps);
    }
    expect(posts.map((post) => post.text)).toEqual([
      `${LINK} (workspace) started Team plan`,
      `${LINK} (workspace) renewed Team plan (USD\u00a08.00)`,
      `${LINK} (workspace) payment failed for Team plan`,
      `${LINK} (workspace) scheduled cancellation of Team plan (ends Jan 31, 2027)`,
      `${LINK} (workspace) canceled Team plan`,
    ]);
  });

  it("keeps Char lifecycle events out of both channels", async () => {
    const posts: Post[] = [];
    const deps = dependencies(posts, {}, { autumn_id: "member-1" });
    for (const [, event, verb] of rows) {
      if (verb !== "started Pro plan") {
        await sendNewCustomerAlert(event, deps);
      }
    }
    expect(posts).toEqual([]);
  });

  it("reports a plan that went active but never paid as canceled, not as an ended trial", async () => {
    const posts: Post[] = [];
    const deps = dependencies(posts, { ...unpaid, ...claims() });
    await sendNewCustomerAlert(
      updated({ trial_end: JAN_31 }, { status: "trialing" }),
      deps,
    );
    await sendNewCustomerAlert(
      { ...deleted({ trial_end: JAN_31 }), id: "evt_2" } as Stripe.Event,
      deps,
    );
    expect(posts.map((post) => post.text)).toEqual([
      `${LINK} started Pro plan`,
      `${LINK} canceled Pro plan`,
    ]);
  });

  it("does not repost a deletion whose plan start arrives late", async () => {
    const posts: Post[] = [];
    const deps = dependencies(posts, { ...unpaid, ...claims() });
    const deletion = {
      ...deleted({ trial_end: JAN_31 }),
      id: "evt_deleted",
    } as Stripe.Event;
    await sendNewCustomerAlert(deletion, deps);
    await sendNewCustomerAlert(
      updated({ trial_end: JAN_31 }, { status: "trialing" }),
      deps,
    );
    await sendNewCustomerAlert(deletion, deps);
    expect(posts.map((post) => post.text)).toEqual([
      `${LINK} Pro trial ended without upgrading`,
      `${LINK} started Pro plan`,
    ]);
  });

  it("posts once for replays, paired trial-end events, and payment retries", async () => {
    const posts: Post[] = [];
    const deps = dependencies(posts, claims());
    const events = [
      stripeEvent("invoice.paid", invoice()),
      stripeEvent("invoice.paid", invoice()),
      {
        ...updated({ status: "paused" }, { status: "trialing" }),
        id: "evt_2",
      },
      {
        ...stripeEvent("customer.subscription.paused", subscription("paused")),
        id: "evt_3",
      },
      { ...stripeEvent("invoice.payment_failed", invoice()), id: "evt_4" },
      {
        ...stripeEvent("invoice.payment_failed", invoice({ attempt_count: 2 })),
        id: "evt_5",
      },
    ] as Stripe.Event[];
    for (const event of events) {
      await sendNewCustomerAlert(event, deps);
    }
    expect(posts.map((post) => post.text)).toEqual([
      `${LINK} renewed Pro plan (USD\u00a08.00)`,
      `${LINK} Pro trial ended without upgrading`,
      `${LINK} payment failed for Pro plan`,
    ]);
  });
});
