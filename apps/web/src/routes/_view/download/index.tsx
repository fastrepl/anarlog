import { createFileRoute, Link, useHydrated } from "@tanstack/react-router";
import { useRef, useState } from "react";
import { z } from "zod";

import {
  ArrowSquareOut,
  Clock,
  DownloadSimple,
} from "@anlg/ui/components/icons";
import { cn } from "@anlg/utils";

import { Icon } from "@/components/icon";
import { IphoneDownloadDialog } from "@/components/iphone-download-dialog";
import { SiteFooter } from "@/components/site-footer";
import { useExperiment } from "@/hooks/use-experiment";
import { useIphoneDownloadAvailable } from "@/hooks/use-iphone-download-available";
import { useMountEffect } from "@/hooks/useMountEffect";
import { toAnalyticsToken } from "@/lib/analytics-sanitization";
import {
  desktopDownloadSections,
  detectDownloadPlatform,
  iphoneDownload,
  platformIcons,
} from "@/lib/download";
import { experimentProperties } from "@/lib/experiments";
import { simpleIconsApple } from "@/lib/icons";
import { getCanonicalUrl } from "@/lib/seo";
import { useAnalytics } from "@/providers/posthog";

const downloadSections = desktopDownloadSections;

const downloadButtonClassName =
  "items-center gap-1.5 rounded-full bg-[#181613] px-4 py-3 text-[13px] font-medium text-white sm:text-sm";

const gridCellClassName =
  "border-color-subtle flex flex-col gap-7 border-b py-10 md:border-l md:px-9 md:[&:nth-child(3n+1)]:border-l-0 md:[&:nth-child(3n+1)]:pl-0 md:[&:nth-child(3n)]:pr-0";

export const Route = createFileRoute("/_view/download/")({
  validateSearch: z.object({
    client: z.literal("ios").optional().catch(undefined),
  }),
  component: Component,
  head: () => ({
    links: [{ rel: "canonical", href: getCanonicalUrl("/download") }],
    meta: [
      { title: "Download Anarlog for Mac, Windows & Linux" },
      {
        name: "description",
        content:
          "Download Anarlog for macOS, Windows, or Linux. Choose your chip and installer, check local AI requirements, and follow the desktop setup guide.",
      },
      {
        property: "og:title",
        content: "Download Anarlog for Mac, Windows & Linux",
      },
      { property: "og:url", content: getCanonicalUrl("/download") },
    ],
  }),
});

function IphoneDownloadActions({
  showQr,
  className,
}: {
  showQr: boolean;
  className: string;
}) {
  const [qrOpen, setQrOpen] = useState(false);
  const qrButtonRef = useRef<HTMLButtonElement>(null);

  return (
    <>
      {showQr && (
        <button
          ref={qrButtonRef}
          type="button"
          onClick={() => setQrOpen(true)}
          className={cn([downloadButtonClassName, className, "cursor-pointer"])}
        >
          <span>Show QR code</span>
        </button>
      )}
      <a
        href={iphoneDownload.url}
        target="_blank"
        rel="noreferrer"
        aria-label={`${iphoneDownload.actionLabel}: ${iphoneDownload.label}`}
        className={cn([downloadButtonClassName, className])}
      >
        {iphoneDownload.actionLabel}
        <ArrowSquareOut size={16} aria-hidden="true" />
      </a>
      {showQr && (
        <IphoneDownloadDialog
          open={qrOpen}
          onOpenChange={setQrOpen}
          returnFocusRef={qrButtonRef}
        />
      )}
    </>
  );
}

const nextDevices = ["Dongle", "Pin"] as const;

function NextDeviceButton() {
  const [index, setIndex] = useState(0);

  useMountEffect(() => {
    const reducedMotion = window.matchMedia("(prefers-reduced-motion: reduce)");
    let id: number | undefined;

    const sync = () => {
      window.clearInterval(id);
      id = reducedMotion.matches
        ? undefined
        : window.setInterval(
            () => setIndex((current) => (current + 1) % nextDevices.length),
            1800,
          );
    };

    sync();
    reducedMotion.addEventListener("change", sync);
    return () => {
      window.clearInterval(id);
      reducedMotion.removeEventListener("change", sync);
    };
  });

  return (
    <span
      aria-disabled="true"
      aria-label={`Coming next: ${nextDevices.join(", ")}`}
      className={cn([
        downloadButtonClassName,
        "mt-auto flex w-full cursor-not-allowed justify-between opacity-40",
      ])}
    >
      <span>{nextDevices[index]}</span>
      <Clock size={16} aria-hidden="true" />
    </span>
  );
}

function Component() {
  const { track } = useAnalytics();
  const { variant, ready } = useExperiment("downloadLayout");
  const experiment = ready
    ? experimentProperties("downloadLayout", variant)
    : {};
  const threeColumn = variant === "three-column";
  const search = Route.useSearch();
  const hydrated = useHydrated();
  const client = hydrated ? search.client : undefined;
  const iphoneAvailable = useIphoneDownloadAvailable() && client !== "ios";
  const onIphone =
    hydrated &&
    detectDownloadPlatform(navigator.userAgent, navigator.maxTouchPoints) ===
      "ios";

  return (
    <main className="surface text-color min-h-screen">
      <div
        className={cn([
          "mx-auto w-full px-5 py-8 md:px-8 md:py-12",
          threeColumn ? "max-w-[1040px]" : "max-w-[700px]",
        ])}
      >
        <header>
          {client === "ios" ? (
            <img src="/logo.svg" alt="Anarlog" className="h-9 w-auto" />
          ) : (
            <Link to="/" aria-label="Anarlog home">
              <img src="/logo.svg" alt="Anarlog" className="h-9 w-auto" />
            </Link>
          )}
        </header>

        <section
          className={cn([
            threeColumn ? "pt-20 pb-14 md:pt-28" : "pt-24 pb-16 md:pt-32",
          ])}
        >
          <h1 className="text-color text-4xl leading-[1.06] font-semibold tracking-[-0.03em] text-balance md:text-6xl">
            Download Anarlog
          </h1>
        </section>

        {threeColumn && (
          <section aria-labelledby="all-downloads" className="mb-12">
            <h2 id="all-downloads" className="sr-only">
              Downloads
            </h2>
            <div className="border-color-subtle grid border-t md:grid-cols-3">
              {downloadSections.map((section) => (
                <div key={section.name} className={gridCellClassName}>
                  <h3 className="flex items-center gap-2.5 text-2xl leading-tight font-semibold tracking-tight">
                    <Icon
                      icon={platformIcons[section.name]}
                      className="text-2xl"
                      aria-hidden="true"
                    />
                    {section.name}
                  </h3>
                  <ul className="mt-auto flex flex-col gap-2">
                    {section.downloads
                      .filter((download) => download.showInMenu)
                      .map((download) => (
                        <li key={download.name}>
                          <a
                            href={download.url}
                            {...("actionLabel" in download
                              ? { target: "_blank", rel: "noreferrer" }
                              : {})}
                            aria-label={
                              "actionLabel" in download
                                ? `${download.actionLabel}: ${download.name}`
                                : `Download ${download.name} for ${section.name}`
                            }
                            onClick={(event) =>
                              track(
                                "download_clicked",
                                {
                                  platform: section.platform,
                                  spec: download.name,
                                  source: "download_page",
                                  ...experiment,
                                },
                                event,
                              )
                            }
                            className={cn([
                              downloadButtonClassName,
                              "flex justify-between",
                            ])}
                          >
                            {"actionLabel" in download
                              ? download.actionLabel
                              : download.name}
                            {"actionLabel" in download ? (
                              <ArrowSquareOut size={16} aria-hidden="true" />
                            ) : (
                              <DownloadSimple size={16} aria-hidden="true" />
                            )}
                          </a>
                        </li>
                      ))}
                  </ul>
                </div>
              ))}
              {iphoneAvailable && (
                <div
                  className={cn([
                    gridCellClassName,
                    onIphone && "max-md:order-first",
                  ])}
                >
                  <div className="flex flex-col gap-2">
                    <h3 className="flex items-center gap-2.5 text-2xl leading-tight font-semibold tracking-tight">
                      <Icon
                        icon={simpleIconsApple}
                        className="text-2xl"
                        aria-hidden="true"
                      />
                      iPhone
                    </h3>
                    <p className="text-color text-sm">
                      {iphoneDownload.channel}
                    </p>
                  </div>
                  <div className="mt-auto flex flex-col gap-2">
                    <IphoneDownloadActions
                      showQr={!onIphone}
                      className="flex w-full justify-between"
                    />
                  </div>
                </div>
              )}
              <div className={gridCellClassName}>
                <h3 className="text-2xl leading-tight font-semibold tracking-tight">
                  Next?
                </h3>
                <NextDeviceButton />
              </div>
            </div>
            {downloadSections
              .filter((section) =>
                section.downloads.some((download) => !download.showInMenu),
              )
              .map((section) => (
                <p
                  key={section.name}
                  className="text-color-muted mt-6 text-sm leading-6"
                >
                  More {section.name} installers:{" "}
                  {section.downloads
                    .filter((download) => !download.showInMenu)
                    .map((download, index) => (
                      <span key={download.name}>
                        {index > 0 && " · "}
                        <a
                          href={download.url}
                          {...("actionLabel" in download
                            ? { target: "_blank", rel: "noreferrer" }
                            : {})}
                          onClick={(event) =>
                            track(
                              "download_clicked",
                              {
                                platform: section.platform,
                                spec: toAnalyticsToken(download.name),
                                source: "download_page",
                                ...experiment,
                              },
                              event,
                            )
                          }
                          className="text-color underline underline-offset-2"
                        >
                          {download.name}
                        </a>
                      </span>
                    ))}
                </p>
              ))}
          </section>
        )}

        {!threeColumn && (
          <div className="grid gap-14 pb-12">
            {downloadSections.map((section) => {
              const headingId = `${section.name.toLowerCase()}-downloads`;

              return (
                <section key={section.name} aria-labelledby={headingId}>
                  <h2
                    id={headingId}
                    className="mb-5 flex items-center gap-2.5 text-2xl leading-tight font-semibold tracking-tight"
                  >
                    <Icon
                      icon={platformIcons[section.name]}
                      className="text-2xl"
                      aria-hidden="true"
                    />
                    {section.name}
                  </h2>

                  <ul className="border-color-subtle divide-y divide-[var(--color-border-subtle)] border-y">
                    {section.downloads.map((download) => (
                      <li key={download.name}>
                        <div className="flex items-center justify-between gap-6 px-1 py-5">
                          <span className="font-medium">{download.name}</span>
                          <a
                            href={download.url}
                            {...("actionLabel" in download
                              ? {
                                  target: "_blank",
                                  rel: "noreferrer",
                                }
                              : {})}
                            aria-label={
                              "actionLabel" in download
                                ? `${download.actionLabel}: ${download.name}`
                                : `Download ${download.name} for ${section.name}`
                            }
                            onClick={(event) =>
                              track(
                                "download_clicked",
                                {
                                  platform: section.platform,
                                  spec: download.name,
                                  source: "download_page",
                                  ...experiment,
                                },
                                event,
                              )
                            }
                            className={cn([
                              downloadButtonClassName,
                              "inline-flex shrink-0 sm:px-5",
                            ])}
                          >
                            {"actionLabel" in download ? (
                              <>
                                {download.actionLabel}
                                <ArrowSquareOut size={16} aria-hidden="true" />
                              </>
                            ) : (
                              <>
                                Download
                                <DownloadSimple size={16} aria-hidden="true" />
                              </>
                            )}
                          </a>
                        </div>
                      </li>
                    ))}
                  </ul>
                  {section.platform === "linux" && (
                    <p className="text-color-muted mt-4 text-sm leading-6">
                      If the window is black on Wayland with NVIDIA, see{" "}
                      <a
                        href="https://docs.anarlog.so/desktop-installation#appimage"
                        className="text-color underline underline-offset-4"
                      >
                        Linux install notes
                      </a>
                      .
                    </p>
                  )}
                </section>
              );
            })}
            {iphoneAvailable && (
              <section
                aria-labelledby="iphone-downloads"
                className={cn([onIphone && "order-first"])}
              >
                <h2
                  id="iphone-downloads"
                  className="mb-5 flex items-center gap-2.5 text-2xl leading-tight font-semibold tracking-tight"
                >
                  <Icon
                    icon={simpleIconsApple}
                    className="text-2xl"
                    aria-hidden="true"
                  />
                  iPhone
                </h2>
                <div className="border-color-subtle flex flex-wrap items-center justify-between gap-x-6 gap-y-3 border-y px-1 py-5">
                  <span className="font-medium">{iphoneDownload.channel}</span>
                  <div className="flex flex-wrap gap-2">
                    <IphoneDownloadActions
                      showQr={!onIphone}
                      className="inline-flex shrink-0 sm:px-5"
                    />
                  </div>
                </div>
              </section>
            )}
          </div>
        )}

        <section
          aria-labelledby="desktop-setup"
          className="border-color-subtle border-t pt-10 pb-6"
        >
          <h2
            id="desktop-setup"
            className="text-2xl leading-tight font-semibold tracking-tight"
          >
            Choose and install your desktop build
          </h2>
          <p className="text-color mt-5 text-sm leading-7">
            These downloads install the latest stable desktop app. Choose the
            package for your operating system and processor. Windows and Linux
            support are in beta; include your app version and platform when
            reporting a problem.
          </p>
          <ul className="text-color mt-4 list-disc space-y-3 pl-5 text-sm leading-7">
            <li>
              On macOS 15 or later, choose Apple Silicon for an M-series chip or
              Intel for an Intel-based Mac. Find your chip in Apple menu → About
              This Mac. Open the DMG, then move Anarlog to Applications.
            </li>
            <li>
              On Windows, use the x64 installer or Microsoft Store. Run the
              installer and follow its setup steps. The Store manages
              installation and updates for its version.
            </li>
            <li>
              On Linux, match x64 or ARM64 to your machine. AppImage is a
              portable build that you make executable before opening. Use DEB or
              the APT repository on Debian and Ubuntu, or the maintained
              PKGBUILD on Arch.
            </li>
          </ul>
          <p className="text-color mt-5 text-sm leading-7">
            Recording support and local AI support are separate. Built-in
            Soniqo, Apple Speech, and on-device file transcription require
            supported Apple Silicon hardware. On other platforms, configure a
            supported local transcription server or a hosted provider. Choose
            your summary model separately in Intelligence settings; downloading
            the app alone does not make every AI feature offline.
          </p>
          <p className="text-color mt-4 text-sm leading-7">
            Follow the{" "}
            <a
              href="https://docs.anarlog.so/desktop-installation"
              className="text-color underline underline-offset-4"
            >
              desktop installation guide
            </a>{" "}
            for package commands and platform requirements, then{" "}
            <a
              href="https://docs.anarlog.so/quickstart"
              className="text-color underline underline-offset-4"
            >
              record your first meeting
            </a>
            . For capture or launch problems, use the{" "}
            <a
              href="https://docs.anarlog.so/troubleshooting"
              className="text-color underline underline-offset-4"
            >
              troubleshooting guide
            </a>
            .
          </p>
        </section>
      </div>

      <SiteFooter client={client} />
    </main>
  );
}
