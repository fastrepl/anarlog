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
// a card), turn automatic tax on so VAT is carved out of the tax-inclusive
// price wherever Fastrepl is registered.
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
  ).filter(
    (subscription) =>
      needsAutomaticTax(subscription) &&
      hasLocationSignal(customer, subscription),
  );

  const enabled: string[] = [];
  let fallbackSaved = false;
  for (const subscription of subscriptions) {
    // Let Stripe resolve the location first (customer address, or the
    // default card's billing details), so a later card keeps working.
    if (await enableIfLocated(deps, subscription.id)) {
      enabled.push(subscription.id);
      continue;
    }
    // Only when Stripe cannot place the customer, save the card's billing
    // address on a customer who never gave one, then retry.
    if (hasCountry(customer.address)) continue;
    if (!fallbackSaved) {
      const address = await findBillingAddress(customer, subscription, deps);
      if (!address || !(await setAddressIfValid(deps, customerId, address))) {
        continue;
      }
      fallbackSaved = true;
    }
    if (await enableIfLocated(deps, subscription.id)) {
      enabled.push(subscription.id);
    }
  }
  return enabled;
}

const isInvalidLocation = (error: unknown) =>
  error instanceof Stripe.errors.StripeError &&
  error.code === "customer_tax_location_invalid";

async function enableIfLocated(
  deps: AutomaticTaxDependencies,
  subscriptionId: string,
) {
  try {
    await deps.enableAutomaticTax(subscriptionId);
    return true;
  } catch (error) {
    if (isInvalidLocation(error)) return false;
    throw error;
  }
}

async function setAddressIfValid(
  deps: AutomaticTaxDependencies,
  customerId: string,
  address: Stripe.AddressParam,
) {
  try {
    await deps.setCustomerAddress(customerId, address);
    return true;
  } catch (error) {
    if (isInvalidLocation(error)) return false;
    throw error;
  }
}

const hasLocationSignal = (
  customer: Stripe.Customer,
  subscription: Stripe.Subscription,
) =>
  hasCountry(customer.address) ||
  Boolean(subscription.default_payment_method) ||
  Boolean(customer.invoice_settings?.default_payment_method);

const isEligibleCustomer = (
  customer: Stripe.Customer,
  includeAutumn: boolean,
) =>
  isAutumnManagedCustomer(customer.metadata)
    ? includeAutumn
    : Boolean(getCustomerOwner(customer.metadata));

// A price explicitly marked tax-exclusive would add VAT on top of the list
// price, so those subscriptions are left for a manual decision.
export const needsAutomaticTax = (subscription: Stripe.Subscription) =>
  !subscription.automatic_tax?.enabled &&
  TAXABLE_STATUSES.has(subscription.status) &&
  !(subscription.items?.data ?? []).some(
    (item) => item.price.tax_behavior === "exclusive",
  );

async function findBillingAddress(
  customer: Stripe.Customer,
  subscription: Stripe.Subscription,
  deps: AutomaticTaxDependencies,
): Promise<Stripe.AddressParam | null> {
  const paymentMethodIds = [
    subscription.default_payment_method,
    customer.invoice_settings?.default_payment_method,
  ]
    .filter((pm): pm is string | Stripe.PaymentMethod => Boolean(pm))
    .map(getId);

  for (const id of new Set(paymentMethodIds)) {
    const address = (await deps.getPaymentMethod(id))?.billing_details.address;
    if (address && hasCountry(address)) {
      return {
        country: address.country!,
        ...(address.state ? { state: address.state } : {}),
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
