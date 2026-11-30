import { describe, expect, it } from "bun:test";
import Stripe from "stripe";

import {
  type AutomaticTaxDependencies,
  enableAutomaticTaxForEvent,
} from "./automatic-tax";

const subscription = (
  overrides: Partial<Stripe.Subscription> = {},
): Stripe.Subscription =>
  ({
    id: "sub_123",
    customer: "cus_123",
    status: "trialing",
    automatic_tax: { enabled: false },
    default_payment_method: null,
    items: { data: [{ price: { tax_behavior: "unspecified" } }] },
    ...overrides,
  }) as Stripe.Subscription;

const customer = (overrides: Partial<Stripe.Customer> = {}): Stripe.Customer =>
  ({
    id: "cus_123",
    metadata: { userId: "user-123" },
    address: null,
    invoice_settings: { default_payment_method: "pm_123" },
    ...overrides,
  }) as Stripe.Customer;

const event = (type: Stripe.Event.Type, object: unknown) =>
  ({ type, data: { object } }) as Stripe.Event;

const invalidLocation = () =>
  Stripe.errors.StripeError.generate({
    type: "invalid_request_error",
    code: "customer_tax_location_invalid",
    message: "invalid location",
  });

function setup({
  stripeCustomer = customer(),
  stripeResolvesCard = true,
  alwaysInvalid = false,
}: {
  stripeCustomer?: Stripe.Customer | null;
  stripeResolvesCard?: boolean;
  alwaysInvalid?: boolean;
} = {}) {
  const calls = {
    address: [] as Stripe.AddressParam[],
    enabled: [] as string[],
  };
  const cardAddress = { country: "DE", state: null, postal_code: "10115" };
  const deps: AutomaticTaxDependencies = {
    getCustomer: async () => stripeCustomer,
    getPaymentMethod: async () =>
      ({ billing_details: { address: cardAddress } }) as Stripe.PaymentMethod,
    listSubscriptions: async () => [subscription()],
    setCustomerAddress: async (_id, address) => {
      calls.address.push(address);
    },
    enableAutomaticTax: async (id) => {
      const located =
        stripeResolvesCard ||
        Boolean(stripeCustomer?.address) ||
        calls.address.length > 0;
      if (alwaysInvalid || !located) throw invalidLocation();
      calls.enabled.push(id);
    },
  };
  return { calls, deps };
}

const updated = (sub = subscription()) =>
  event("customer.subscription.updated", sub);

describe("enableAutomaticTaxForEvent", () => {
  it("lets Stripe place the customer from their card", async () => {
    const { calls, deps } = setup();
    await enableAutomaticTaxForEvent(updated(), deps);
    expect(calls.address).toEqual([]);
    expect(calls.enabled).toEqual(["sub_123"]);
  });

  it("falls back to saving the card's billing address", async () => {
    const { calls, deps } = setup({ stripeResolvesCard: false });
    await enableAutomaticTaxForEvent(updated(), deps);
    expect(calls.address).toEqual([{ country: "DE", postal_code: "10115" }]);
    expect(calls.enabled).toEqual(["sub_123"]);
  });

  it("never overwrites an address the customer gave", async () => {
    const { calls, deps } = setup({
      stripeCustomer: customer({ address: { country: "GB" } as never }),
      alwaysInvalid: true,
    });
    await enableAutomaticTaxForEvent(
      event("customer.updated", customer()),
      deps,
    );
    expect(calls.address).toEqual([]);
    expect(calls.enabled).toEqual([]);
  });

  it("waits while the customer has neither address nor card", async () => {
    const { calls, deps } = setup({
      stripeCustomer: customer({
        invoice_settings: { default_payment_method: null } as never,
      }),
    });
    await enableAutomaticTaxForEvent(updated(), deps);
    expect(calls.enabled).toEqual([]);
  });

  it("skips Char, taxed, ended and tax-exclusive subscriptions", async () => {
    const exclusive = subscription({
      items: { data: [{ price: { tax_behavior: "exclusive" } }] } as never,
    });
    for (const [stripeCustomer, sub] of [
      [customer({ metadata: { autumn_id: "a", userId: "u" } }), subscription()],
      [customer({ metadata: {} }), subscription()],
      [customer(), subscription({ automatic_tax: { enabled: true } } as never)],
      [customer(), subscription({ status: "canceled" })],
      [customer(), exclusive],
    ] as const) {
      const { calls, deps } = setup({ stripeCustomer });
      await enableAutomaticTaxForEvent(updated(sub), deps);
      expect(calls.enabled).toEqual([]);
    }
  });

  it("backfills Char customers when asked", async () => {
    const { calls, deps } = setup({
      stripeCustomer: customer({ metadata: { autumn_id: "a" } }),
    });
    await enableAutomaticTaxForEvent(updated(), deps, { includeAutumn: true });
    expect(calls.enabled).toEqual(["sub_123"]);
  });

  it("leaves the subscription untaxed when no location works", async () => {
    const { calls, deps } = setup({ alwaysInvalid: true });
    await enableAutomaticTaxForEvent(updated(), deps);
    expect(calls.enabled).toEqual([]);
  });
});
