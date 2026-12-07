// Prices are VAT-inclusive. Stripe Tax carves VAT out of the price wherever
// Fastrepl is registered (UK, EU OSS) and needs the buyer's address to do it.
// Business buyers can add a VAT ID so EU/UK B2B sales are reverse-charged.
export const CHECKOUT_TAX_FIELDS = {
  automatic_tax: { enabled: true },
  customer_update: { address: "auto", name: "auto" },
  tax_id_collection: { enabled: true },
} as const;
