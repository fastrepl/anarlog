import {
  defaultParseSearch,
  defaultStringifySearch,
} from "@tanstack/router-core";
import assert from "node:assert/strict";
import test from "node:test";
import { z } from "zod";

import {
  buildBillingRefreshDeeplink,
  checkoutSourceSchema,
  checkoutTrialSchema,
} from "./checkout-source.ts";

test("keeps mobile checkout attribution through validation", () => {
  assert.equal(checkoutSourceSchema.parse("mobile"), "mobile");
  assert.equal(checkoutSourceSchema.parse("yc_perk"), "yc_perk");
  assert.equal(
    checkoutSourceSchema.catch("unknown").parse("invalid"),
    "unknown",
  );
});

test("trial checkout links do not turn into paid checkout when the router rewrites the URL", () => {
  const search = z.object({ trial: checkoutTrialSchema });
  for (const [query, trial] of [
    ["?trial=true", true],
    ["?trial=%22true%22", true],
    ["?trial=false", false],
    ["?trial=%22false%22", false],
    ["", false],
  ] as const) {
    const first = search.parse(defaultParseSearch(query));
    const second = search.parse(
      defaultParseSearch(defaultStringifySearch(first)),
    );
    assert.deepEqual([first, second], [{ trial }, { trial }], query);
  }
});

test("returns checkout outcome and attribution to the app", () => {
  assert.equal(
    buildBillingRefreshDeeplink({
      scheme: "anarlog",
      checkout: "paid",
      source: "mobile",
    }),
    "anarlog://billing/refresh?checkout=paid&source=mobile",
  );

  assert.equal(
    buildBillingRefreshDeeplink({
      scheme: "anarlog-staging",
      checkout: "canceled",
      checkoutType: "trial",
      source: "mobile",
    }),
    "anarlog-staging://billing/refresh?checkout=canceled&checkout_type=trial&source=mobile",
  );

  assert.equal(
    buildBillingRefreshDeeplink({ scheme: "anarlog", source: "mobile" }),
    "anarlog://billing/refresh?source=mobile",
  );
});
