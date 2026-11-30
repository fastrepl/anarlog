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

function setup({
  stripeCustomer = customer(),
  cardAddress = {
    country: "DE",
    postal_code: "10115",
  } as Stripe.Address | null,
  subscriptions = [subscription()],
  enableError,
}: {
  stripeCustomer?: Stripe.Customer | null;
  cardAddress?: Stripe.Address | null;
  subscriptions?: Stripe.Subscription[];
  enableError?: Error;
} = {}) {
  const calls = {
    address: [] as Stripe.AddressParam[],
    enabled: [] as string[],
  };
  const deps: AutomaticTaxDependencies = {
    getCustomer: async () => stripeCustomer,
    getPaymentMethod: async () =>
      ({ billing_details: { address: cardAddress } }) as Stripe.PaymentMethod,
    listSubscriptions: async () => subscriptions,
    setCustomerAddress: async (_id, address) => {
      calls.address.push(address);
    },
    enableAutomaticTax: async (id) => {
      if (enableError) throw enableError;
      calls.enabled.push(id);
    },
  };
  return { calls, deps };
}

describe("enableAutomaticTaxForEvent", () => {
  it("copies the card's billing country to the customer and enables tax", async () => {
    const { calls, deps } = setup();
    await enableAutomaticTaxForEvent(
      event("customer.subscription.updated", subscription()),
      deps,
    );
    expect(calls.address).toEqual([{ country: "DE", postal_code: "10115" }]);
    expect(calls.enabled).toEqual(["sub_123"]);
  });

  it("uses an existing customer address as is", async () => {
    const { calls, deps } = setup({
      stripeCustomer: customer({
        address: { country: "GB" } as Stripe.Address,
      }),
    });
    await enableAutomaticTaxForEvent(
      event("customer.updated", customer()),
      deps,
    );
    expect(calls.address).toEqual([]);
    expect(calls.enabled).toEqual(["sub_123"]);
  });

  it("waits while no location is known", async () => {
    const { calls, deps } = setup({ cardAddress: null });
    await enableAutomaticTaxForEvent(
      event("customer.subscription.created", subscription()),
      deps,
    );
    expect(calls.enabled).toEqual([]);
  });

  it("skips Char customers and subscriptions already taxed or ended", async () => {
    for (const [stripeCustomer, sub] of [
      [customer({ metadata: { autumn_id: "a", userId: "u" } }), subscription()],
      [customer({ metadata: {} }), subscription()],
      [customer(), subscription({ automatic_tax: { enabled: true } } as never)],
      [customer(), subscription({ status: "canceled" })],
    ] as const) {
      const { calls, deps } = setup({ stripeCustomer });
      await enableAutomaticTaxForEvent(
        event("customer.subscription.updated", sub),
        deps,
      );
      expect(calls.enabled).toEqual([]);
    }
  });

  it("backfills Char customers only on opt-in", async () => {
    const autumnCustomer = customer({ metadata: { autumn_id: "a" } });
    for (const [includeAutumn, expected] of [
      [false, []],
      [true, ["sub_123"]],
    ] as const) {
      const { calls, deps } = setup({ stripeCustomer: autumnCustomer });
      await enableAutomaticTaxForEvent(
        event("customer.subscription.updated", subscription()),
        deps,
        { includeAutumn },
      );
      expect(calls.enabled).toEqual([...expected]);
    }
  });

  it("leaves the subscription untaxed when Stripe rejects the location", async () => {
    const { calls, deps } = setup({
      enableError: Stripe.errors.StripeError.generate({
        type: "invalid_request_error",
        code: "customer_tax_location_invalid",
        message: "invalid location",
      }),
    });
    await enableAutomaticTaxForEvent(
      event("customer.subscription.updated", subscription()),
      deps,
    );
    expect(calls.enabled).toEqual([]);
  });
});
