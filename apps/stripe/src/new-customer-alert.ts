import type Stripe from "stripe";

import { getBillingAnalyticsPayload } from "./analytics-payload";
import { getCustomerOwner, isAutumnManagedCustomer } from "./customer-metadata";
import { formatAmount } from "./subscription-notices";

type Product = "anarlog" | "char";

type AlertKind =
  | "plan"
  | "trial_started"
  | "trial_ended"
  | "renewed"
  | "payment_failed"
  | "cancel_scheduled"
  | "resumed"
  | "canceled";

const SLACK_TIMEOUT_MS = 3_000;

export type NewCustomerAlertDependencies = {
  anarlogWebhookUrl: string | undefined;
  charWebhookUrl: string | undefined;
  getCustomer: (customerId: string) => Promise<Stripe.Customer | null>;
  getSubscription: (subscriptionId: string) => Promise<Stripe.Subscription>;
  hasPaidInvoice: (
    subscriptionId: string,
    createdSince: number | null,
  ) => Promise<boolean>;
  isClaimed: (key: string) => Promise<boolean>;
  getProductName: (productId: string) => Promise<string>;
  deliverOnce: (keys: string[], post: () => Promise<void>) => Promise<boolean>;
  postSlackMessage: (webhookUrl: string, text: string) => Promise<void>;
};

export async function sendNewCustomerAlert(
  event: Stripe.Event,
  dependencies?: NewCustomerAlertDependencies,
) {
  if (event.type === "customer.created") {
    const customer = event.data.object;
    if (
      isAutumnManagedCustomer(customer.metadata) ||
      getCustomerOwner(customer.metadata)?.kind !== "user"
    ) {
      return null;
    }
    const deps = dependencies ?? (await createDefaultDependencies());
    const webhookUrl = deps.anarlogWebhookUrl;
    if (!webhookUrl) {
      return null;
    }
    const delivered = await deps.deliverOnce([event.id], () =>
      deps.postSlackMessage(
        webhookUrl,
        `${customerLink(event, customer)} signed up to Anarlog`,
      ),
    );
    return delivered
      ? { product: "anarlog" as Product, kind: "signup" as const }
      : null;
  }

  let kind = classifyAlert(event);
  if (!kind) {
    return null;
  }

  const object = event.data.object as Stripe.Subscription | Stripe.Invoice;
  const customerId =
    typeof object.customer === "string" ? object.customer : object.customer?.id;
  if (!customerId) {
    return null;
  }

  const deps = dependencies ?? (await createDefaultDependencies());
  const customer = await deps.getCustomer(customerId);
  if (!customer) {
    return null;
  }

  const product: Product = isAutumnManagedCustomer(customer.metadata)
    ? "char"
    : "anarlog";
  if (product === "char" && kind !== "plan") {
    return null;
  }
  const webhookUrl =
    product === "char" ? deps.charWebhookUrl : deps.anarlogWebhookUrl;
  if (!webhookUrl) {
    return null;
  }

  const invoice = object.object === "invoice" ? object : null;
  const subscriptionId = invoice ? getInvoiceSubscriptionId(invoice) : null;
  if (invoice && !subscriptionId) {
    return null;
  }
  const subscription = subscriptionId
    ? await deps.getSubscription(subscriptionId)
    : (object as Stripe.Subscription);

  if (
    kind === "renewed" &&
    invoice &&
    subscription.trial_end &&
    invoice.period_end <= subscription.trial_end &&
    !isReferralExtension(subscription)
  ) {
    return null;
  }
  if (
    kind === "canceled" &&
    !isReferralExtension(subscription) &&
    !(await deps.isClaimed(planStartedKey(subscription))) &&
    !(await deps.hasPaidInvoice(subscription.id, subscription.trial_end))
  ) {
    if (!subscription.trial_end) {
      return null;
    }
    kind = "trial_ended";
  }

  const productId = getProductId(subscription);
  if (!productId) {
    return null;
  }
  const plan = escapeSlackText(planLabel(await deps.getProductName(productId)));
  const workspace =
    getCustomerOwner(customer.metadata)?.kind === "workspace"
      ? " (workspace)"
      : "";
  const text = `${customerLink(event, customer)}${workspace} ${describeAlert(kind, plan, subscription, invoice)}`;

  const delivered = await deps.deliverOnce(
    alertKeys(product, kind, event, subscription, invoice),
    () => deps.postSlackMessage(webhookUrl, text),
  );
  return delivered ? { product, kind } : null;
}

function classifyAlert(event: Stripe.Event): AlertKind | null {
  if (endsTrialPaused(event)) {
    return isReferralExtension(event.data.object as Stripe.Subscription)
      ? null
      : "trial_ended";
  }

  switch (getBillingAnalyticsPayload(event)?.event) {
    case "trial_started":
      return "trial_started";
    case "subscription_activated": {
      const subscription = event.data.object as Stripe.Subscription;
      return subscription.status === "active" &&
        !isReferralExtension(subscription)
        ? "plan"
        : null;
    }
    case "subscription_cancel_scheduled":
      return previousCancelAt(event) ? null : "cancel_scheduled";
    case "subscription_resumed":
      return (event.data.object as Stripe.Subscription).cancel_at
        ? null
        : "resumed";
    case "subscription_canceled":
      return "canceled";
    case "subscription_payment_succeeded":
      return (event.data.object as Stripe.Invoice).billing_reason ===
        "subscription_cycle"
        ? "renewed"
        : null;
    case "subscription_payment_failed":
      return "payment_failed";
    default:
      return classifyUnreportedUpdate(event);
  }
}

function classifyUnreportedUpdate(event: Stripe.Event): AlertKind | null {
  if (event.type !== "customer.subscription.updated") {
    return null;
  }
  const subscription = event.data.object;
  if (
    subscription.status === "active" &&
    event.data.previous_attributes?.status === "incomplete"
  ) {
    return isReferralExtension(subscription) ? null : "plan";
  }
  const wasScheduled = Boolean(previousCancelAt(event));
  const isScheduled = Boolean(subscription.cancel_at);
  if (subscription.cancel_at_period_end || wasScheduled === isScheduled) {
    return null;
  }
  return isScheduled ? "cancel_scheduled" : "resumed";
}

function previousCancelAt(event: Stripe.Event) {
  const { cancel_at } = event.data.object as Stripe.Subscription;
  const previous = event.data
    .previous_attributes as Partial<Stripe.Subscription>;
  return previous?.cancel_at === undefined ? cancel_at : previous.cancel_at;
}

function describeAlert(
  kind: AlertKind,
  plan: string,
  subscription: Stripe.Subscription,
  invoice: Stripe.Invoice | null,
) {
  switch (kind) {
    case "plan":
      return `started ${plan} plan`;
    case "trial_started":
      return `started ${plan} trial`;
    case "trial_ended":
      return `${plan} trial ended without upgrading`;
    case "renewed":
      return `renewed ${plan} plan (${formatAmount(invoice!.amount_paid, invoice!.currency)})`;
    case "payment_failed":
      return `payment failed for ${plan} plan`;
    case "cancel_scheduled": {
      const end =
        subscription.cancel_at ??
        subscription.items.data[0]?.current_period_end;
      return `scheduled cancellation of ${plan} plan${end ? ` (ends ${formatDate(end)})` : ""}`;
    }
    case "resumed":
      return `resumed ${plan} plan`;
    case "canceled":
      return `canceled ${plan} plan`;
    default:
      return kind satisfies never;
  }
}

function planStartedKey(subscription: Stripe.Subscription) {
  return `plan-started:${subscription.id}`;
}

function alertKeys(
  product: Product,
  kind: AlertKind,
  event: Stripe.Event,
  subscription: Stripe.Subscription,
  invoice: Stripe.Invoice | null,
) {
  if (kind === "plan" && product === "anarlog") {
    return [event.id, planStartedKey(subscription)];
  }
  if (kind === "trial_ended") {
    return [event.id, `trial-ended:${subscription.id}`];
  }
  if (kind === "payment_failed" && invoice) {
    return [event.id, `payment-failed:${invoice.id}`];
  }
  return [event.id];
}

function endsTrialPaused(event: Stripe.Event) {
  return (
    event.type === "customer.subscription.paused" ||
    (event.type === "customer.subscription.updated" &&
      event.data.object.status === "paused" &&
      event.data.previous_attributes?.status === "trialing")
  );
}

function isReferralExtension(subscription: Stripe.Subscription) {
  return subscription.metadata?.referral_extension === "true";
}

function getInvoiceSubscriptionId(invoice: Stripe.Invoice) {
  const subscription =
    invoice.parent?.subscription_details?.subscription ??
    (invoice as Stripe.Invoice & { subscription?: string }).subscription;
  return typeof subscription === "string" ? subscription : subscription?.id;
}

function formatDate(timestamp: number) {
  return new Date(timestamp * 1000).toLocaleDateString("en-US", {
    timeZone: "UTC",
    year: "numeric",
    month: "short",
    day: "numeric",
  });
}

function getProductId(subscription: Stripe.Subscription) {
  const product = subscription.items?.data[0]?.price.product;
  if (!product) {
    return null;
  }
  return typeof product === "string" ? product : product.id;
}

export function customerLink(
  { livemode }: { livemode: boolean },
  customer: Stripe.Customer,
) {
  const dashboardUrl = `https://dashboard.stripe.com/${livemode ? "" : "test/"}customers/${customer.id}`;
  return `<${dashboardUrl}|${escapeSlackText(customer.email ?? customer.name ?? customer.id)}>`;
}

function planLabel(productName: string) {
  return productName.replace(/^(Anarlog|Char)\s+/, "");
}

function escapeSlackText(value: string) {
  return value
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;");
}

export async function postSlackMessage(webhookUrl: string, text: string) {
  const response = await fetch(webhookUrl, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ text }),
    signal: AbortSignal.timeout(SLACK_TIMEOUT_MS),
  });
  if (!response.ok) {
    throw new Error(`Slack webhook responded with ${response.status}`);
  }
}

async function createDefaultDependencies(): Promise<NewCustomerAlertDependencies> {
  const [{ env }, billingBridge, { stripe }, { pool }, delivery] =
    await Promise.all([
      import("./env"),
      import("./billing-bridge"),
      import("./integration/stripe"),
      import("./subscription-notice-runtime"),
      import("./slack-alert-delivery"),
    ]);

  return {
    anarlogWebhookUrl: env.SLACK_ALERT_ANARLOG_WEBHOOK_URL,
    charWebhookUrl: env.SLACK_ALERT_CHAR_WEBHOOK_URL,
    getCustomer: billingBridge.getStripeCustomer,
    getSubscription: (subscriptionId) =>
      stripe.subscriptions.retrieve(subscriptionId),
    async hasPaidInvoice(subscriptionId, createdSince) {
      const invoices = await stripe.invoices.list({
        subscription: subscriptionId,
        status: "paid",
        ...(createdSince ? { created: { gte: createdSince } } : {}),
        limit: 1,
      });
      return invoices.data.length > 0;
    },
    isClaimed: (key) => delivery.isSlackAlertClaimed(pool, key),
    deliverOnce: (keys, post) =>
      delivery.deliverSlackAlertOnce(pool, keys, post),
    async getProductName(productId) {
      return (await stripe.products.retrieve(productId)).name;
    },
    postSlackMessage,
  };
}
