import assert from "node:assert/strict";
import { createRequire } from "node:module";
import test from "node:test";

import { applyConsentWithdrawal } from "./cookie-consent.ts";
import { reportDownloadConversion } from "./google-ads-conversion.ts";
import {
  GOOGLE_ADS_ID,
  GOOGLE_ANALYTICS_ID,
  GOOGLE_TAG_ID,
  configureGoogleTag,
  disableGoogleTag,
  loadingGoogleTagForbids,
  updateGoogleTagConsent,
  updateGoogleTagRoute,
} from "./google-tag.ts";

const require = createRequire(import.meta.url);
const { JSDOM } = require("jsdom") as {
  JSDOM: new (
    html: string,
    options: { url: string; referrer?: string },
  ) => { window: Window & typeof globalThis & { close: () => void } };
};

function installDom(t: test.TestContext, url: string, referrer?: string) {
  const dom = new JSDOM(
    "<!doctype html><html><head></head><body></body></html>",
    {
      url,
      referrer,
    },
  );
  t.after(() => dom.window.close());
  for (const key of ["window", "document"] as const) {
    const previous = Object.getOwnPropertyDescriptor(globalThis, key);
    Object.defineProperty(globalThis, key, {
      configurable: true,
      value: key === "window" ? dom.window : dom.window.document,
    });
    t.after(() => {
      if (previous) Object.defineProperty(globalThis, key, previous);
      else Reflect.deleteProperty(globalThis, key);
    });
  }
  return dom.window as Window &
    typeof globalThis & {
      dataLayer?: IArguments[];
      gtag?: (...args: unknown[]) => void;
    };
}

function dataLayerEntries(win: { dataLayer?: IArguments[] }) {
  return (win.dataLayer ?? []).map((entry) => Array.from(entry));
}

const ANALYTICS_SCRIPT_ID = `${GOOGLE_TAG_ID}-${GOOGLE_ANALYTICS_ID}`;
const ADS_SCRIPT_ID = `${GOOGLE_TAG_ID}-${GOOGLE_ADS_ID}`;

function scriptSource(id: string) {
  return (document.getElementById(id) as HTMLScriptElement | null)?.src;
}

// jsdom never fetches the scripts, so finish loading every Google tag script.
function loadTagScripts() {
  for (const script of document.querySelectorAll(
    `script[id^="${GOOGLE_TAG_ID}-"]`,
  )) {
    script.dispatchEvent(new window.Event("load"));
  }
}

function tagCommands(win: { dataLayer?: IArguments[] }) {
  return dataLayerEntries(win).filter(
    (entry) => entry[0] === "config" || entry[0] === "event",
  );
}

test("marketing-only consent initializes gtag for Google Ads download conversions without GA4", (t) => {
  const win = installDom(t, "https://anarlog.so/download/");

  configureGoogleTag({ analyticsEnabled: false, marketingEnabled: true });
  loadTagScripts();

  assert.equal(
    scriptSource(ADS_SCRIPT_ID),
    `https://www.googletagmanager.com/gtag/js?id=${GOOGLE_ADS_ID}`,
  );
  assert.equal(scriptSource(ANALYTICS_SCRIPT_ID), undefined);
  assert.equal(
    (win as unknown as Record<string, unknown>)[
      `ga-disable-${GOOGLE_ANALYTICS_ID}`
    ],
    true,
  );

  const entries = dataLayerEntries(win);
  assert.deepEqual(entries[0], [
    "consent",
    "default",
    {
      analytics_storage: "denied",
      ad_storage: "granted",
      ad_user_data: "granted",
      ad_personalization: "denied",
    },
  ]);
  assert.equal(
    entries.some(
      (entry) => entry[0] === "config" && entry[1] === GOOGLE_ADS_ID,
    ),
    true,
  );
  assert.equal(
    entries.some(
      (entry) => entry[1] === GOOGLE_ANALYTICS_ID || entry[1] === "page_view",
    ),
    false,
  );

  assert.equal(typeof win.gtag, "function");
  reportDownloadConversion(win.gtag);
  const conversion = dataLayerEntries(win).find(
    (entry) => entry[0] === "event" && entry[1] === "conversion",
  );
  assert.ok(conversion);
  assert.equal(
    (conversion[2] as { send_to: string }).send_to,
    `${GOOGLE_ADS_ID}/i7OTCMKHiJUdEIWI8uxE`,
  );
});

test("analytics-only consent configures GA4 only and upgrading enables Ads without duplicating the script", (t) => {
  const win = installDom(t, "https://anarlog.so/pricing/");

  configureGoogleTag({ analyticsEnabled: true, marketingEnabled: false });
  loadTagScripts();

  assert.equal(
    scriptSource(ANALYTICS_SCRIPT_ID),
    `https://www.googletagmanager.com/gtag/js?id=${GOOGLE_ANALYTICS_ID}`,
  );
  assert.equal(scriptSource(ADS_SCRIPT_ID), undefined);
  assert.equal(
    (win as unknown as Record<string, unknown>)[
      `ga-disable-${GOOGLE_ANALYTICS_ID}`
    ],
    false,
  );

  let entries = dataLayerEntries(win);
  assert.deepEqual(entries[0], [
    "consent",
    "default",
    {
      analytics_storage: "granted",
      ad_storage: "denied",
      ad_user_data: "denied",
      ad_personalization: "denied",
    },
  ]);
  assert.equal(
    entries.some(
      (entry) => entry[0] === "config" && entry[1] === GOOGLE_ANALYTICS_ID,
    ),
    true,
  );
  assert.equal(
    entries.some(
      (entry) => entry[0] === "config" && entry[1] === GOOGLE_ADS_ID,
    ),
    false,
  );

  // Upgrading to both updates consent and configures Ads without duplicating script or page_view.
  configureGoogleTag({ analyticsEnabled: true, marketingEnabled: true });
  loadTagScripts();
  assert.equal(document.querySelectorAll(`#${ANALYTICS_SCRIPT_ID}`).length, 1);
  assert.equal(
    scriptSource(ADS_SCRIPT_ID),
    `https://www.googletagmanager.com/gtag/js?id=${GOOGLE_ADS_ID}`,
  );

  entries = dataLayerEntries(win);
  assert.equal(
    entries.filter((entry) => entry[0] === "event" && entry[1] === "page_view")
      .length,
    1,
  );
  assert.deepEqual(
    entries.find((entry) => entry[0] === "consent" && entry[1] === "update"),
    [
      "consent",
      "update",
      {
        analytics_storage: "granted",
        ad_storage: "granted",
        ad_user_data: "granted",
        ad_personalization: "denied",
      },
    ],
  );
  assert.equal(
    entries.some(
      (entry) => entry[0] === "config" && entry[1] === GOOGLE_ADS_ID,
    ),
    true,
  );

  // Disabling revokes all consent signals and sets ga-disable.
  disableGoogleTag();
  assert.equal(
    (win as unknown as Record<string, unknown>)[
      `ga-disable-${GOOGLE_ANALYTICS_ID}`
    ],
    true,
  );
  assert.deepEqual(dataLayerEntries(win).at(-1), [
    "consent",
    "update",
    {
      analytics_storage: "denied",
      ad_storage: "denied",
      ad_user_data: "denied",
      ad_personalization: "denied",
    },
  ]);
});

test("partial cross-tab consent withdrawal on a private route keeps Google consent denied and GA disabled", (t) => {
  const win = installDom(t, "https://anarlog.so/pricing/");

  configureGoogleTag({ analyticsEnabled: true, marketingEnabled: true });
  disableGoogleTag();

  const countBefore = dataLayerEntries(win).length;
  for (const next of [
    { analytics: true, marketing: false },
    { analytics: false, marketing: true },
  ]) {
    const result = applyConsentWithdrawal(
      {
        previous: { analytics: true, marketing: true },
        next,
        source: "external",
      },
      {
        analyticsActive: false,
        marketingActive: false,
        updateGoogleConsent: updateGoogleTagConsent,
      },
    );
    assert.equal(result.reloaded, false);
    assert.equal(
      (win as unknown as Record<string, unknown>)[
        `ga-disable-${GOOGLE_ANALYTICS_ID}`
      ],
      true,
    );
  }

  const entries = dataLayerEntries(win);
  assert.equal(entries.length, countBefore);
  assert.deepEqual(entries.at(-1), [
    "consent",
    "update",
    {
      analytics_storage: "denied",
      ad_storage: "denied",
      ad_user_data: "denied",
      ad_personalization: "denied",
    },
  ]);
});

test("consent mode never grants ad personalization, and Google Analytics gets only the referring site", (t) => {
  const win = installDom(
    t,
    "https://anarlog.so/pricing/",
    "https://www.google.com/search?q=private+words",
  );

  configureGoogleTag({ analyticsEnabled: true, marketingEnabled: true });
  loadTagScripts();
  for (const analytics of [true, false]) {
    for (const marketing of [true, false]) {
      updateGoogleTagConsent({ analytics, marketing });
    }
  }

  const entries = dataLayerEntries(win);
  const consentStates = entries
    .filter((entry) => entry[0] === "consent")
    .map((entry) => entry[2] as Record<string, string>);
  assert.equal(consentStates.length, 5);
  for (const state of consentStates) {
    assert.equal(state.ad_personalization, "denied");
  }
  assert.equal(consentStates[0].ad_user_data, "granted");

  const analyticsHits = entries.filter(
    (entry) =>
      (entry[0] === "config" && entry[1] === GOOGLE_ANALYTICS_ID) ||
      (entry[0] === "event" && entry[1] === "page_view"),
  );
  assert.equal(analyticsHits.length, 2);
  for (const hit of analyticsHits) {
    assert.equal(
      (hit[2] as Record<string, string>).page_referrer,
      "https://www.google.com",
    );
  }
});

test("Google tags get the route without its query, and Google Ads keeps only its click parameters", (t) => {
  const win = installDom(
    t,
    "https://anarlog.so/pricing/?gad_campaignid=9&gclid=CLICK1&wbraid=W2&dclid=D3&gclsrc=aw.ds&gad_source=1#top",
    "https://www.google.com/",
  );

  configureGoogleTag({ analyticsEnabled: true, marketingEnabled: true });
  loadTagScripts();
  reportDownloadConversion(win.gtag);

  const entries = dataLayerEntries(win);
  const fieldsOf = (match: (entry: unknown[]) => boolean) => {
    const fields = entries.find(match)?.[2] as Record<string, string>;
    return {
      page_location: fields.page_location,
      page_referrer: fields.page_referrer,
    };
  };
  const page = "https://anarlog.so/pricing/";
  const referrer = "https://www.google.com";
  assert.deepEqual(entries.find((entry) => entry[0] === "set")?.[1], {
    page_location: page,
    page_referrer: referrer,
  });
  assert.deepEqual(
    fieldsOf((entry) => entry[0] === "event" && entry[1] === "page_view"),
    { page_location: page, page_referrer: referrer },
  );
  for (const match of [
    (entry: unknown[]) => entry[0] === "config" && entry[1] === GOOGLE_ADS_ID,
    (entry: unknown[]) => entry[0] === "event" && entry[1] === "conversion",
  ]) {
    assert.deepEqual(fieldsOf(match), {
      page_location: `${page}?gclid=CLICK1&wbraid=W2&dclid=D3&gclsrc=aw.ds&gad_source=1&gad_campaignid=9`,
      page_referrer: referrer,
    });
  }
});

test("the Google Ads tag stays off while the query has any key besides its click parameters", (t) => {
  for (const extra of [
    "utm_source=news",
    "email=a%40b.example",
    "GCLID=CLICK2",
    "gclid_extra=1",
    "ref=abc",
    "=x",
  ]) {
    const win = installDom(
      t,
      `https://anarlog.so/pricing/?gclid=CLICK1&${extra}`,
      "https://www.google.com/",
    );

    configureGoogleTag({ analyticsEnabled: true, marketingEnabled: true });
    loadTagScripts();
    let navigated = false;
    reportDownloadConversion(win.gtag, () => {
      navigated = true;
    });

    assert.equal(navigated, true, extra);
    assert.equal(scriptSource(ADS_SCRIPT_ID), undefined, extra);
    assert.deepEqual(
      tagCommands(win).map(([command, target]) => [command, target]),
      [
        ["config", GOOGLE_ANALYTICS_ID],
        ["event", "page_view"],
      ],
      extra,
    );
  }
});

test("Google tags wait for an address without site-search terms", (t) => {
  for (const key of ["q", "s", "search", "query", "keyword", "Q"]) {
    const win = installDom(
      t,
      `https://anarlog.so/blog/?${key}=private+words`,
      "https://www.google.com/",
    );

    configureGoogleTag({ analyticsEnabled: true, marketingEnabled: true });
    loadTagScripts();

    assert.equal(scriptSource(ANALYTICS_SCRIPT_ID), undefined, key);
    assert.equal(scriptSource(ADS_SCRIPT_ID), undefined, key);
    assert.deepEqual(tagCommands(win), [], key);

    win.history.pushState(null, "", "/blog/");
    updateGoogleTagRoute({ analyticsEnabled: true, marketingEnabled: true });
    loadTagScripts();

    assert.deepEqual(
      tagCommands(win).map(([command, target]) => [command, target]),
      [
        ["config", GOOGLE_ANALYTICS_ID],
        ["event", "page_view"],
        ["config", GOOGLE_ADS_ID],
      ],
      key,
    );
  }
});

test("a tag script that finishes loading after navigation configures only on a route it may see", (t) => {
  for (const blockedRoute of [
    "/invite/0123456789abcdef01234567/",
    "/admin/",
    "/reset-password/?token=SECRET",
    "/pricing/?utm_source=news",
  ]) {
    const win = installDom(t, "https://anarlog.so/pricing/");

    configureGoogleTag({ analyticsEnabled: true, marketingEnabled: true });
    win.history.pushState(null, "", blockedRoute);
    updateGoogleTagRoute({ analyticsEnabled: true, marketingEnabled: true });
    loadTagScripts();

    const commands = () =>
      tagCommands(win).map(([command, target]) => [command, target]);
    assert.deepEqual(
      commands(),
      blockedRoute.includes("utm_source")
        ? [
            ["config", GOOGLE_ANALYTICS_ID],
            ["event", "page_view"],
          ]
        : [],
      blockedRoute,
    );

    win.history.pushState(null, "", "/download/");
    updateGoogleTagRoute({ analyticsEnabled: true, marketingEnabled: true });

    assert.deepEqual(
      commands(),
      [
        ["config", GOOGLE_ANALYTICS_ID],
        ["event", "page_view"],
        ["config", GOOGLE_ADS_ID],
      ],
      blockedRoute,
    );
  }
});

test("while a tag script loads, it flags the addresses it must not see", (t) => {
  installDom(t, "https://anarlog.so/pricing/", "https://www.google.com/");

  configureGoogleTag({ analyticsEnabled: true, marketingEnabled: true });

  const forbidden = [
    "/invite/0123456789abcdef01234567/",
    "/admin/",
    "/reset-password/?token=SECRET",
    "/blog/?q=private+words",
    "/pricing/?utm_source=news",
  ];
  for (const href of forbidden) {
    assert.equal(loadingGoogleTagForbids(href), true, href);
  }
  for (const href of ["/download/", "/pricing/?gclid=CLICK1", "/blog/"]) {
    assert.equal(loadingGoogleTagForbids(href), false, href);
  }

  loadTagScripts();
  for (const href of forbidden) {
    assert.equal(loadingGoogleTagForbids(href), false, href);
  }
});

test("a download conversion made while Google Ads loads waits for it, and is dropped once the visitor has moved on", (t) => {
  for (const movedTo of [
    undefined,
    "/invite/0123456789abcdef01234567/",
    "/pricing/?gclid=CLICK2",
  ]) {
    const win = installDom(
      t,
      "https://anarlog.so/download/?gclid=CLICK1",
      "https://www.google.com/",
    );
    const conversion = () =>
      dataLayerEntries(win).find(
        (entry) => entry[0] === "event" && entry[1] === "conversion",
      );

    configureGoogleTag({ analyticsEnabled: false, marketingEnabled: true });
    let navigated = false;
    reportDownloadConversion(win.gtag, () => {
      navigated = true;
    });

    assert.equal(conversion(), undefined);
    assert.equal(navigated, false);

    if (movedTo) win.history.pushState(null, "", movedTo);
    loadTagScripts();

    if (movedTo) {
      assert.equal(conversion(), undefined, movedTo);
      assert.equal(navigated, true, movedTo);
      continue;
    }
    assert.deepEqual(
      tagCommands(win).map(([command, target]) => [command, target]),
      [
        ["config", GOOGLE_ADS_ID],
        ["event", "conversion"],
      ],
    );
    const fields = conversion()?.[2] as {
      page_location: string;
      event_callback: () => void;
    };
    assert.equal(
      fields.page_location,
      "https://anarlog.so/download/?gclid=CLICK1",
    );
    assert.equal(navigated, false);
    fields.event_callback();
    assert.equal(navigated, true);
  }
});

test("a tag script that finishes loading after consent is withdrawn configures nothing", (t) => {
  const win = installDom(t, "https://anarlog.so/pricing/");

  configureGoogleTag({ analyticsEnabled: true, marketingEnabled: true });
  disableGoogleTag();
  loadTagScripts();

  assert.deepEqual(tagCommands(win), []);
});

test("Google tags never load on a route with an identifier, and load after navigating to one without", (t) => {
  for (const analyticsEnabled of [false, true]) {
    const win = installDom(
      t,
      "https://anarlog.so/invite/0123456789abcdef01234567/?gclid=CLICK1",
      "https://www.google.com/",
    );
    const configs = () =>
      dataLayerEntries(win).filter(
        (entry) => entry[0] === "config" || entry[0] === "event",
      );
    const scripts = () =>
      [scriptSource(ANALYTICS_SCRIPT_ID), scriptSource(ADS_SCRIPT_ID)].filter(
        Boolean,
      );

    configureGoogleTag({ analyticsEnabled, marketingEnabled: true });
    let navigated = false;
    reportDownloadConversion(win.gtag, () => {
      navigated = true;
    });

    assert.equal(navigated, true);
    assert.deepEqual(configs(), []);
    assert.deepEqual(scripts(), []);

    win.history.pushState(null, "", "/download/");
    updateGoogleTagRoute({ analyticsEnabled, marketingEnabled: true });
    loadTagScripts();

    assert.deepEqual(
      scripts(),
      [...(analyticsEnabled ? [GOOGLE_ANALYTICS_ID] : []), GOOGLE_ADS_ID].map(
        (id) => `https://www.googletagmanager.com/gtag/js?id=${id}`,
      ),
    );
    const page = {
      page_location: "https://anarlog.so/download/",
      page_referrer: "https://www.google.com",
    };
    assert.deepEqual(
      configs().map(([command, target, fields]) => [command, target, fields]),
      [
        ...(analyticsEnabled
          ? [
              [
                "config",
                GOOGLE_ANALYTICS_ID,
                { send_page_view: false, page_referrer: page.page_referrer },
              ],
              [
                "event",
                "page_view",
                {
                  send_to: GOOGLE_ANALYTICS_ID,
                  ...page,
                  page_path: "/download/",
                },
              ],
            ]
          : []),
        ["config", GOOGLE_ADS_ID, { send_page_view: false, ...page }],
      ],
    );
  }
});

test("the Google Ads tag never loads when the referrer has a path it would report", (t) => {
  for (const referrer of [
    "https://news.example.com/item?id=1",
    "https://anarlog.so/invite/0123456789abcdef01234567/",
  ]) {
    const win = installDom(t, "https://anarlog.so/download/", referrer);

    configureGoogleTag({ analyticsEnabled: false, marketingEnabled: true });
    let navigated = false;
    reportDownloadConversion(win.gtag, () => {
      navigated = true;
    });

    assert.equal(navigated, true);
    assert.equal(document.getElementById(ADS_SCRIPT_ID), null);
    assert.equal(
      dataLayerEntries(win).some(
        (entry) => entry[0] === "config" || entry[0] === "event",
      ),
      false,
    );
  }
});
