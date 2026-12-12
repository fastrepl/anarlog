import { StripeSync } from "@supabase/stripe-sync-engine";

export function createStripeSync({
  databaseUrl,
  stripeApiVersion,
  stripeSecretKey,
  stripeWebhookSecret,
}: {
  databaseUrl: string;
  stripeApiVersion: string;
  stripeSecretKey: string;
  stripeWebhookSecret: string;
}) {
  return new StripeSync({
    schema: "stripe",
    poolConfig: { connectionString: databaseUrl },
    stripeSecretKey,
    stripeWebhookSecret,
    stripeApiVersion,
    backfillRelatedEntities: true,
    // Stripe event timestamps have one-second precision and deliveries can arrive
    // late or out of order, so subscription and entitlement events reconcile
    // against Stripe's current state instead of the event payload.
    revalidateObjectsViaStripeApi: ["subscription", "entitlements"],
  });
}
