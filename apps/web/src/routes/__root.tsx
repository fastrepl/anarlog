import type { QueryClient } from "@tanstack/react-query";
import {
  createRootRouteWithContext,
  HeadContent,
  Link,
  Outlet,
  Scripts,
  useRouterState,
} from "@tanstack/react-router";

import { buttonVariants } from "@anlg/ui/components/ui/button";

import { WebProviders } from "@/components/web-providers";
import geistFont from "@/fonts/geist/geist-latin-wght-normal.woff2?url";
import geistMonoFont from "@/fonts/geist/geist-mono-latin-wght-normal.woff2?url";
import { isTelemetryPrivateLocation } from "@/lib/auth-route-privacy";
import { redirectRootAuthReturn } from "@/lib/root-auth-callback";
import {
  ANARLOG_SITE_NAME,
  ANARLOG_SITE_URL,
  DEFAULT_OG_IMAGE_URL,
  type LocaleHub,
  ROOT_DESCRIPTION,
  ROOT_KEYWORDS,
  ROOT_TITLE,
  getCanonicalUrl,
  getHreflangLinks,
  getPageLocale,
} from "@/lib/seo";
import appCss from "@/styles.css?url";

declare const __PUBLISHED_LOCALE_HUBS__: LocaleHub[];

interface RouterContext {
  queryClient: QueryClient;
}

export const Route = createRootRouteWithContext<RouterContext>()({
  head: () => ({
    meta: [
      { charSet: "utf-8" },
      {
        name: "viewport",
        content: "width=device-width, initial-scale=1",
      },
      { title: ROOT_TITLE },
      { name: "description", content: ROOT_DESCRIPTION },
      { name: "keywords", content: ROOT_KEYWORDS },
      { name: "ai-sitemap", content: `${ANARLOG_SITE_URL}/llms.txt` },
      { name: "ai-content", content: "public" },
      { name: "apple-mobile-web-app-title", content: "Anarlog" },
      { name: "theme-color", content: "#ffe09d" },
      { property: "og:type", content: "website" },
      { property: "og:site_name", content: ANARLOG_SITE_NAME },
      { property: "og:title", content: ROOT_TITLE },
      { property: "og:description", content: ROOT_DESCRIPTION },
      { property: "og:url", content: getCanonicalUrl() },
      {
        property: "og:image",
        content: DEFAULT_OG_IMAGE_URL,
      },
      { property: "og:image:width", content: "1200" },
      { property: "og:image:height", content: "630" },
      { name: "twitter:card", content: "summary_large_image" },
      { name: "twitter:site", content: "@anarlogapp" },
      { name: "twitter:creator", content: "@anarlogapp" },
      { name: "twitter:title", content: ROOT_TITLE },
      { name: "twitter:description", content: ROOT_DESCRIPTION },
      { name: "twitter:url", content: getCanonicalUrl() },
      {
        name: "twitter:image",
        content: DEFAULT_OG_IMAGE_URL,
      },
    ],
    links: [
      { rel: "icon", href: "/favicon.ico", sizes: "any" },
      {
        rel: "icon",
        href: "/favicon-32x32.png",
        type: "image/png",
        sizes: "32x32",
      },
      {
        rel: "icon",
        href: "/favicon-16x16.png",
        type: "image/png",
        sizes: "16x16",
      },
      {
        rel: "apple-touch-icon",
        href: "/apple-touch-icon.png",
        sizes: "180x180",
      },
      { rel: "manifest", href: "/manifest.json" },
    ],
  }),
  component: RootApp,
  shellComponent: RootDocument,
  notFoundComponent: NotFound,
});

function RootApp() {
  const { queryClient } = Route.useRouteContext();
  const telemetryEnabled = useRouterState({
    select: (state) =>
      !isTelemetryPrivateLocation(
        state.location.pathname,
        state.location.search,
      ),
  });

  return (
    <WebProviders queryClient={queryClient} telemetryEnabled={telemetryEnabled}>
      <Outlet />
    </WebProviders>
  );
}

function RootDocument({ children }: { children: React.ReactNode }) {
  const routeId = useRouterState({
    select: (state) => state.matches.at(-1)?.routeId ?? "",
  });
  return (
    <html lang={getPageLocale(routeId)}>
      <head>
        <script
          dangerouslySetInnerHTML={{
            __html: `(${redirectRootAuthReturn.toString()})();`,
          }}
        />
        <link rel="stylesheet" href={appCss} />
        {getHreflangLinks(routeId, __PUBLISHED_LOCALE_HUBS__).map((link) => (
          <link key={link.hrefLang} {...link} />
        ))}
        {[geistMonoFont, geistFont].map((href) => (
          <link
            key={href}
            rel="preload"
            href={href}
            as="font"
            type="font/woff2"
            crossOrigin="anonymous"
          />
        ))}
        <HeadContent />
      </head>
      <body>
        {children}
        <Scripts />
      </body>
    </html>
  );
}

function NotFound() {
  return (
    <main className="flex min-h-screen items-center justify-center bg-[#f7f2e8] px-5 text-center text-[#181613]">
      <div>
        <p className="text-sm font-medium tracking-[0.18em] text-[#756b5d] uppercase">
          Not found
        </p>
        <h1 className="mt-3 text-4xl font-semibold tracking-normal">
          This page is not available.
        </h1>
        <Link
          to="/"
          className={buttonVariants({ size: "lg", className: "mt-6" })}
        >
          Back to Anarlog
        </Link>
      </div>
    </main>
  );
}
