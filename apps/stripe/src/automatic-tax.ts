import Stripe from "stripe";

import { getCustomerOwner, isAutumnManagedCustomer } from "./customer-metadata";

const SUBSCRIPTION_EVENTS: Stripe.Event.Type[] = [
  "customer.subscription.created",
  "customer.subscription.updated",
];
const TAXABLE_STATUSES = new Set<Stripe.Subscription.Status>([
  "trialing",
  "active",
  "past_due",
  "unpaid",
  "paused",
]);

export type AutomaticTaxDependencies = {
  getCustomer: (customerId: string) => Promise<Stripe.Customer | null>;
  getPaymentMethod: (id: string) => Promise<Stripe.PaymentMethod | null>;
  listSubscriptions: (customerId: string) => Promise<Stripe.Subscription[]>;
  setCustomerAddress: (
    customerId: string,
    address: Stripe.AddressParam,
  ) => Promise<void>;
  enableAutomaticTax: (subscriptionId: string) => Promise<void>;
};

// Card-less trials are created without an address, so Stripe Tax cannot run
// on them at creation. Once the customer has a location (Checkout address or
// the card's billing country), turn automatic tax on so VAT is carved out of
// the tax-inclusive price wherever Fastrepl is registered.
export async function enableAutomaticTaxForEvent(
  event: Stripe.Event,
  dependencies?: AutomaticTaxDependencies,
  // Char bills through Autumn on the same account. Autumn taxes what it
  // creates, so only the one-off backfill opts in to its older subscriptions.
  { includeAutumn = false }: { includeAutumn?: boolean } = {},
) {
  const isSubscriptionEvent = SUBSCRIPTION_EVENTS.includes(event.type);
  if (!isSubscriptionEvent && event.type !== "customer.updated") {
    return [];
  }

  const deps = dependencies ?? (await createDefaultDependencies());
  const customerId = isSubscriptionEvent
    ? getId((event.data.object as Stripe.Subscription).customer)
    : (event.data.object as Stripe.Customer).id;
  const customer = await deps.getCustomer(customerId);
  if (!customer || !isEligibleCustomer(customer, includeAutumn)) {
    return [];
  }

  const subscriptions = (
    isSubscriptionEvent
      ? [event.data.object as Stripe.Subscription]
      : await deps.listSubscriptions(customerId)
  ).filter(needsAutomaticTax);
  if (subscriptions.length === 0) {
    return [];
  }

  if (!hasCountry(customer.address)) {
    const address = await findBillingAddress(customer, subscriptions, deps);
    if (!address) {
      return [];
    }
    await deps.setCustomerAddress(customerId, address);
  }

  const enabled: string[] = [];
  for (const subscription of subscriptions) {
    try {
      await deps.enableAutomaticTax(subscription.id);
      enabled.push(subscription.id);
    } catch (error) {
      // An incomplete location (e.g. a US card without a postal code) stays
      // untaxed until the customer updates their address.
      if (
        error instanceof Stripe.errors.StripeError &&
        error.code === "customer_tax_location_invalid"
      ) {
        continue;
      }
      throw error;
    }
  }
  return enabled;
}

const isEligibleCustomer = (
  customer: Stripe.Customer,
  includeAutumn: boolean,
) =>
  isAutumnManagedCustomer(customer.metadata)
    ? includeAutumn
    : Boolean(getCustomerOwner(customer.metadata));

export const needsAutomaticTax = (subscription: Stripe.Subscription) =>
  !subscription.automatic_tax?.enabled &&
  TAXABLE_STATUSES.has(subscription.status);

async function findBillingAddress(
  customer: Stripe.Customer,
  subscriptions: Stripe.Subscription[],
  deps: AutomaticTaxDependencies,
): Promise<Stripe.AddressParam | null> {
  const paymentMethodIds = [
    ...subscriptions.map((s) => s.default_payment_method),
    customer.invoice_settings?.default_payment_method,
  ]
    .filter((pm): pm is string | Stripe.PaymentMethod => Boolean(pm))
    .map(getId);

  for (const id of new Set(paymentMethodIds)) {
    const address = (await deps.getPaymentMethod(id))?.billing_details.address;
    if (address && hasCountry(address)) {
      return {
        country: address.country!,
        ...(address.postal_code ? { postal_code: address.postal_code } : {}),
      };
    }
  }
  return null;
}

const hasCountry = (address: Stripe.Address | null | undefined) =>
  Boolean(address?.country);

const getId = (value: string | { id: string }) =>
  typeof value === "string" ? value : value.id;

async function createDefaultDependencies(): Promise<AutomaticTaxDependencies> {
  const { stripe } = await import("./integration/stripe");
  return createStripeDependencies(stripe);
}

export function createStripeDependencies(
  stripe: Stripe,
): AutomaticTaxDependencies {
  return {
    async getCustomer(customerId) {
      const customer = await stripe.customers.retrieve(customerId);
      return "deleted" in customer && customer.deleted ? null : customer;
    },
    async getPaymentMethod(id) {
      return stripe.paymentMethods.retrieve(id).catch(() => null);
    },
    async listSubscriptions(customerId) {
      const subscriptions: Stripe.Subscription[] = [];
      for await (const subscription of stripe.subscriptions.list({
        customer: customerId,
        status: "all",
        limit: 100,
      })) {
        subscriptions.push(subscription);
      }
      return subscriptions;
    },
    async setCustomerAddress(customerId, address) {
      await stripe.customers.update(customerId, { address });
    },
    async enableAutomaticTax(subscriptionId) {
      await stripe.subscriptions.update(subscriptionId, {
        automatic_tax: { enabled: true },
      });
    },
  };
}
