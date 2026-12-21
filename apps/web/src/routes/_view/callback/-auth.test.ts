import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { createRequire, registerHooks } from "node:module";
import test from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import { StrictMode, act, createElement, type ComponentType } from "react";
import { createRoot } from "react-dom/client";

const require = createRequire(import.meta.url);
const { JSDOM } = require("jsdom") as {
  JSDOM: new (
    html?: string,
    options?: { url?: string },
  ) => {
    window: Window & typeof globalThis & { close: () => void };
  };
};
const ts = require("typescript") as typeof import("typescript");

const srcDir = fileURLToPath(new URL("../../../", import.meta.url));
const stub = (source: string) =>
  `data:text/javascript,${encodeURIComponent(source)}`;
const stubs: Record<string, string> = {
  "@tanstack/react-router": stub(`
    export const createFileRoute = () => (options) => ({
      options,
      useSearch: () =>
        options.validateSearch.parse(globalThis.__callbackAuthTest.query),
      useRouteContext: () => ({ country: null }),
    });
    export const redirect = (options) => { throw options; };
  `),
  "@anlg/ui/components/icons": stub(
    "export const Check = () => null; export const Copy = () => null;",
  ),
  "@/components/auth-shell": stub(`
    import { createElement } from "react";
    export const AuthShell = ({ title, children }) =>
      createElement("main", null, createElement("h1", null, title), children);
    export const authNoticeClassName = "";
    export const authPrimaryButtonClassName = "";
    export const authSecondaryButtonClassName = "";
  `),
  "@/functions/account-identities": stub(
    "export const finishAccountIdentity = async () => ({});",
  ),
  "@/functions/auth": stub(
    "export const exchangeOAuthCode = async () => ({});",
  ),
  "@/functions/desktop-auth-code": stub(
    "export const createDesktopAuthCode = async (input) => globalThis.__callbackAuthTest.createCode(input);",
  ),
  "@/functions/request-country": stub(
    "export const fetchRequestCountry = async () => null;",
  ),
  "@/lib/private-route-analytics": stub(
    "export const capturePrivateRouteEvent = () => {};",
  ),
};

registerHooks({
  resolve(specifier, context, nextResolve) {
    if (stubs[specifier]) return { url: stubs[specifier], shortCircuit: true };
    if (specifier.startsWith("@/")) {
      const base = srcDir + specifier.slice(2);
      const file = [base, `${base}.ts`, `${base}.tsx`].find(
        (path) => existsSync(path) && !path.endsWith("/"),
      );
      assert.ok(file, specifier);
      return { url: pathToFileURL(file).href, shortCircuit: true };
    }
    return context.parentURL?.startsWith("data:")
      ? nextResolve(specifier, { ...context, parentURL: import.meta.url })
      : nextResolve(specifier, context);
  },
  load(url, context, nextLoad) {
    if (!url.endsWith(".tsx")) return nextLoad(url, context);
    const { outputText } = ts.transpileModule(
      readFileSync(fileURLToPath(url), "utf8"),
      {
        compilerOptions: {
          jsx: ts.JsxEmit.ReactJSX,
          module: ts.ModuleKind.ESNext,
          target: ts.ScriptTarget.ES2022,
        },
      },
    );
    return { format: "module", source: outputText, shortCircuit: true };
  },
});

const HANDOFF_KEY = "anarlog.desktop-auth-handoff";
const DESKTOP_STATE = "8d58e770-3a95-41ba-bfa1-ec03633a3a55";
const CODE_CHALLENGE = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

async function renderCallback({
  query,
  storedAt,
  strict,
}: {
  query: string;
  storedAt?: number;
  strict: boolean;
}) {
  const { Route } = await import("./auth.tsx");
  const url = `https://anarlog.so/callback/auth?${query}`;
  const dom = new JSDOM('<div id="root"></div>', { url });
  const globals = [
    "window",
    "document",
    "navigator",
    "IS_REACT_ACT_ENVIRONMENT",
  ];
  const previous = globals.map((key) => Reflect.get(globalThis, key));
  const define = (key: string, value: unknown) =>
    Object.defineProperty(globalThis, key, { configurable: true, value });
  define("window", dom.window);
  define("document", dom.window.document);
  define("navigator", dom.window.navigator);
  define("IS_REACT_ACT_ENVIRONMENT", true);
  dom.window.document.addEventListener("click", (event) =>
    event.preventDefault(),
  );
  if (storedAt !== undefined) {
    dom.window.sessionStorage.setItem(
      HANDOFF_KEY,
      JSON.stringify({
        accessToken: "stored-access",
        refreshToken: "stored-refresh",
        storedAt,
        desktopState: DESKTOP_STATE,
      }),
    );
  }
  const codeRequests: unknown[] = [];
  define("__callbackAuthTest", {
    query: Object.fromEntries(new URL(url).searchParams),
    createCode: async (input: unknown) => {
      codeRequests.push(input);
      return { code: "one-time-code" };
    },
  });

  const rootElement = dom.window.document.getElementById("root");
  assert.ok(rootElement);
  const root = createRoot(rootElement);
  const page = createElement(
    QueryClientProvider,
    { client: new QueryClient() },
    createElement(Route.options.component as ComponentType),
  );
  try {
    await act(async () => {
      root.render(strict ? createElement(StrictMode, null, page) : page);
    });
    await act(async () => {});
    const doc = dom.window.document;
    return {
      title: doc.querySelector("h1")?.textContent,
      links: [...doc.querySelectorAll("a")].map((a) => a.getAttribute("href")),
      codeRequests,
    };
  } finally {
    await act(async () => root.unmount());
    dom.window.close();
    globals.forEach((key, index) =>
      previous[index] === undefined
        ? Reflect.deleteProperty(globalThis, key)
        : define(key, previous[index]),
    );
    Reflect.deleteProperty(globalThis, "__callbackAuthTest");
  }
}

test("a desktop callback without a usable stored handoff offers retry instead of connecting forever", async () => {
  const codeQuery = `flow=desktop&handoff=stored&scheme=anarlog-staging&desktop_state=${DESKTOP_STATE}&code_challenge=${CODE_CHALLENGE}`;
  const tokenQuery = `flow=desktop&handoff=stored&scheme=anarlog-staging&desktop_state=${DESKTOP_STATE}`;
  const expired = Date.now() - 6 * 60 * 1000;
  const rows = [
    [codeQuery, undefined],
    [codeQuery, expired],
    [tokenQuery, undefined],
    [tokenQuery, expired],
  ] as const;
  for (const strict of [false, true]) {
    for (const [query, storedAt] of rows) {
      const page = await renderCallback({ query, storedAt, strict });
      assert.equal(page.title, "Sign-in didn’t work", query);
      assert.equal(page.codeRequests.length, 0);
      assert.ok(page.links[0]?.startsWith("/auth?flow=desktop"), query);
    }
  }
});

test("stored code, stored token and URL token desktop handoffs still reach the app", async () => {
  const state = `scheme=anarlog-staging&desktop_state=${DESKTOP_STATE}`;
  const rows = [
    [
      `flow=desktop&handoff=stored&${state}&code_challenge=${CODE_CHALLENGE}`,
      Date.now(),
      `anarlog-staging://auth/callback?code=one-time-code&state=${DESKTOP_STATE}`,
    ],
    [
      `flow=desktop&handoff=stored&${state}`,
      Date.now(),
      `anarlog-staging://auth/callback?access_token=stored-access&refresh_token=stored-refresh&state=${DESKTOP_STATE}`,
    ],
    [
      `flow=desktop&access_token=url-access&refresh_token=url-refresh&${state}`,
      undefined,
      `anarlog-staging://auth/callback?access_token=url-access&refresh_token=url-refresh&state=${DESKTOP_STATE}`,
    ],
  ] as const;
  for (const strict of [false, true]) {
    for (const [query, storedAt, deeplink] of rows) {
      const page = await renderCallback({ query, storedAt, strict });
      assert.equal(page.title, "You’re signed in", query);
      assert.equal(page.links[0], deeplink);
      assert.equal(
        page.codeRequests.length,
        query.includes("code_challenge") ? 1 : 0,
      );
    }
  }
});
