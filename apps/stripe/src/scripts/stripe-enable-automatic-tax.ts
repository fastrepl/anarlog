// Turn on Stripe Tax for existing Anarlog subscriptions.
//
// Prices stay VAT-inclusive: the account default tax behavior is set to
// "inclusive", so customers keep paying the same amount and Stripe carves VAT
// out wherever Fastrepl has an active registration (UK, EU non-Union OSS).
// Subscriptions whose customer has no known location are left untouched; the
// webhook enables tax once a card or address is added.
//
// Pass --include-autumn to also cover Char's (Autumn-managed) subscriptions;
// Autumn's automatic tax setting only applies to what it creates from now on.
//
// Dry run by default. Pass --apply to write.
import Stripe from "stripe";
import { parseArgs } from "util";

import {
  createStripeDependencies,
  enableAutomaticTaxForEvent,
  needsAutomaticTax,
} from "../automatic-tax";

const STRIPE_API_VERSION = "2026-02-25.clover";

const { values } = parseArgs({
  args: Bun.argv.slice(2),
  options: {
    apply: { type: "boolean", default: false },
    "include-autumn": { type: "boolean", default: false },
    subscription: { type: "string" },
  },
  strict: true,
  allowPositionals: false,
});

const apply = values.apply ?? false;
const { STRIPE_SECRET_KEY } = Bun.env;
if (!STRIPE_SECRET_KEY) {
  throw new Error("Missing required STRIPE_SECRET_KEY environment variable");
}

const stripe = new Stripe(STRIPE_SECRET_KEY, {
  apiVersion: STRIPE_API_VERSION,
});

const settings = await stripe.tax.settings.retrieve();
console.log(
  `Tax settings: status=${settings.status} default_tax_behavior=${settings.defaults.tax_behavior ?? "unset"}`,
);
if (settings.defaults.tax_behavior !== "inclusive") {
  if (apply) {
    await stripe.tax.settings.update({
      defaults: { tax_behavior: "inclusive" },
    });
  }
  console.log(
    `${apply ? "Set" : "Would set"} default tax behavior to inclusive`,
  );
}

const live = createStripeDependencies(stripe);
const counts = { enabled: 0, left: 0 };

const subscriptions = values.subscription
  ? [await stripe.subscriptions.retrieve(values.subscription)]
  : stripe.subscriptions.list({ status: "all", limit: 100 });

for await (const subscription of subscriptions) {
  if (!needsAutomaticTax(subscription)) continue;

  const enabled = await enableAutomaticTaxForEvent(
    {
      type: "customer.subscription.updated",
      data: { object: subscription },
    } as Stripe.Event,
    apply
      ? live
      : {
          ...live,
          setCustomerAddress: async () => {},
          enableAutomaticTax: async () => {},
        },
    { includeAutumn: values["include-autumn"] ?? false },
  );

  if (enabled.length > 0) {
    counts.enabled += 1;
    console.log(`${apply ? "Enabled" : "Would enable"} ${subscription.id}`);
  } else {
    counts.left += 1;
  }
}

console.log(
  `${apply ? "Applied" : "Dry run"}: enabled=${counts.enabled} left_untaxed=${counts.left} (no location yet, or not an Anarlog customer)`,
);
