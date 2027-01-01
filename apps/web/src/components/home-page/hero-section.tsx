import { Link, useHydrated } from "@tanstack/react-router";
import { useRef, useState } from "react";

import { ArrowRight, CaretDown } from "@anlg/ui/components/icons";
import { buttonVariants } from "@anlg/ui/components/ui/button";
import { DancingSticks } from "@anlg/ui/components/ui/dancing-sticks";
import { Spinner } from "@anlg/ui/components/ui/spinner";
import { cn } from "@anlg/utils";

import { textActionClassName } from "@/components/controls";
import { Icon } from "@/components/icon";
import { IphoneDownloadDialog } from "@/components/iphone-download-dialog";
import { NotebookGrid } from "@/components/notebook-grid";
import { useIphoneDownloadAvailable } from "@/hooks/use-iphone-download-available";
import { useMotionInView } from "@/hooks/use-motion-in-view";
import { useMountEffect } from "@/hooks/useMountEffect";
import { toAnalyticsToken } from "@/lib/analytics-sanitization";
import {
  type DownloadPlatform,
  detectDownloadPlatform,
  getOrderedDownloadSections,
  iphoneDownload,
} from "@/lib/download";
import {
  simpleIconsApple,
  simpleIconsGithub,
  simpleIconsLinux,
  simpleIconsWindows,
} from "@/lib/icons";
import { getResizedImageUrl } from "@/lib/image-cdn";
import { runWhenIdle } from "@/lib/run-when-idle";
import { createTrackedTimers } from "@/lib/tracked-timers";
import { useAnalytics } from "@/providers/posthog";

import { CredibilityLogoMarquee } from "./social-proof-sections";

export function HeroSection({
  formattedGithubStars,
}: {
  formattedGithubStars: string | null;
}) {
  const demo = useRef<HTMLDivElement>(null);
  const playing = useMotionInView(demo);

  return (
    <section id="hero" className="isolate pt-6 text-left md:pt-10">
      <div className="border-fg flex min-h-[80vh] flex-col rounded-lg border lg:min-h-[min(80vh,48rem)] lg:flex-row">
        <div className="flex flex-col gap-2 px-4 pt-8 pb-8 md:px-6 md:pt-12 md:pr-8 md:pb-4 md:pl-12 lg:w-1/2 lg:justify-center lg:pb-12">
          <h1
            className="text-color break-words"
            style={{ fontSize: "clamp(1.5rem, 2rem + 3.2vw, 3.75rem)" }}
          >
            The AI notepad for private meetings.
          </h1>
          <p className="text-brand-dark text-base leading-relaxed sm:text-xl">
            Take bot-free, open-source meeting notes while keeping sensitive
            conversations secure and under your control.
          </p>
          <div className="mt-4 flex flex-wrap items-start gap-x-1.5 gap-y-4 sm:gap-x-4">
            <DownloadButton />
            <a
              href="https://github.com/fastrepl/anarlog"
              target="_blank"
              rel="noopener noreferrer"
              className={buttonVariants({
                variant: "outline",
                size: "hero",
                className:
                  "px-[calc(--spacing(3)-1px)] sm:px-[calc(--spacing(6)-1px)]",
              })}
            >
              <Icon
                icon={simpleIconsGithub}
                width={18}
                height={18}
                className="shrink-0"
                aria-hidden="true"
              />
              <span>
                {formattedGithubStars
                  ? `${formattedGithubStars} stars`
                  : "GitHub"}
              </span>
            </a>
          </div>
        </div>
        <div className="relative flex min-h-[480px] flex-1 flex-col justify-end p-4 md:p-8 lg:w-1/2">
          <NotebookGrid className="absolute inset-4 md:inset-8" />
          <div
            ref={demo}
            className="relative flex w-full flex-col gap-3 self-end p-3 md:max-w-[468px] md:p-6"
          >
            <MarginNote />
            <HeroWorkflowDemo key={String(playing)} playing={playing} />
          </div>
        </div>
      </div>
      <CredibilityLogoMarquee />
    </section>
  );
}

function MarginNote() {
  return (
    <p className="font-note text-ink relative w-fit -rotate-2 text-[2rem] leading-none md:text-[2.5rem]">
      no bot joined this call
      <svg
        viewBox="0 0 300 12"
        preserveAspectRatio="none"
        className="absolute -bottom-2 left-0 h-3 w-[104%]"
        aria-hidden="true"
      >
        <path
          d="M2 8c48-4 97-6 146-5s100 2 150-2"
          fill="none"
          stroke="currentColor"
          strokeWidth="2"
          strokeLinecap="round"
        />
      </svg>
    </p>
  );
}

function HeroWorkflowDemo({ playing }: { playing: boolean }) {
  const [typed, setTyped] = useState(0);
  const [phase, setPhase] = useState<"notes" | "generating" | "summary">(
    "notes",
  );
  const text1 = "metrisc w/ john";
  const text2 = "stakehlder mtg";
  const typedText1 = text1.slice(0, typed);
  const typedText2 = text2.slice(0, Math.max(0, typed - text1.length));
  const isTypingActive = typed > 0 && typed < text1.length + text2.length;
  const isSummaryPhase = phase !== "notes";

  useMountEffect(() => {
    if (!playing) return;
    const timers = createTrackedTimers();
    const runAnimation = () => {
      setTyped(0);
      setPhase("notes");
      const characters = text1.length + text2.length;
      for (let i = 1; i <= characters; i++) {
        timers.setTimeout(() => setTyped(i), 500 + i * 50);
      }
      timers.setTimeout(() => setPhase("generating"), 4000);
      timers.setTimeout(() => setPhase("summary"), 5400);
      timers.setTimeout(runAnimation, 11000);
    };

    const cancelIdle = runWhenIdle(runAnimation, {
      timeout: 2000,
      fallbackDelay: 1000,
    });

    return () => {
      cancelIdle();
      timers.clear();
    };
  });

  const layer = (visible: boolean) =>
    visible ? "opacity-100 delay-100 duration-slow" : "opacity-0 duration-base";

  return (
    <div className="relative w-full max-w-[420px] self-end pb-6">
      <div className="surface border-color-brand relative overflow-hidden rounded-[28px] border shadow-xl not-supports-[corner-shape:squircle]:rounded-2xl">
        <div className="flex items-center gap-2 px-4 py-3">
          <div className="flex gap-2 [&>*]:[corner-shape:round]">
            <div className="h-3 w-3 rounded-full bg-red-400"></div>
            <div className="h-3 w-3 rounded-full bg-yellow-400"></div>
            <div className="h-3 w-3 rounded-full bg-green-400"></div>
          </div>
          <div className="relative ml-auto flex h-4 w-6 items-center justify-end">
            <div
              className={cn([
                "duration-base transition-opacity",
                isSummaryPhase && "opacity-0",
              ])}
            >
              <DancingSticks
                amplitude={isTypingActive ? 1 : 0}
                height={12}
                color="#f87171"
              />
            </div>
            <div
              className={cn([
                "duration-base absolute right-0 flex transition-opacity",
                phase !== "generating" &&
                  "opacity-0 [&_*]:[animation-play-state:paused]",
              ])}
            >
              <Spinner size={12} className="text-neutral-500" />
            </div>
          </div>
        </div>
        <div
          className="relative min-h-[260px] overflow-hidden text-left text-sm sm:min-h-[300px]"
          style={{
            WebkitMaskImage:
              "linear-gradient(to bottom, black 0%, black calc(100% - 4rem), transparent 100%)",
            maskImage:
              "linear-gradient(to bottom, black 0%, black calc(100% - 4rem), transparent 100%)",
          }}
        >
          <div
            className={cn([
              "absolute inset-0 space-y-3 px-5 pt-2 pb-5 transition-opacity sm:px-6 sm:pt-3 sm:pb-6",
              layer(!isSummaryPhase),
            ])}
          >
            <div className="text-neutral-700">ui update - moble</div>
            <div className="text-neutral-700">api</div>
            <div className="mt-4 text-neutral-700">new dash - urgnet</div>
            <div className="text-neutral-700">a/b tst next wk</div>
            <div className="mt-4 min-h-5 text-neutral-700">
              {typedText1}
              <span
                className={cn([
                  typedText1 && typedText1.length < text1.length
                    ? "animate-pulse"
                    : "opacity-0",
                ])}
              >
                |
              </span>
            </div>
            <div className="min-h-5 text-neutral-700">
              {typedText2}
              <span
                className={cn([
                  typedText2 && typedText2.length < text2.length
                    ? "animate-pulse"
                    : "opacity-0",
                ])}
              >
                |
              </span>
            </div>
          </div>
          <div
            data-visible={isSummaryPhase}
            className={cn([
              "hero-summary absolute inset-0 space-y-4 overflow-hidden px-5 pt-2 pb-5 text-left transition-opacity sm:px-6 sm:pt-3 sm:pb-6",
              layer(isSummaryPhase),
            ])}
          >
            <div className="space-y-2">
              <h4 className="font-semibold text-stone-700">
                Mobile UI Update and API Adjustments
              </h4>
              <ul className="list-disc space-y-2 pl-5 text-sm text-neutral-700">
                <li>
                  Sarah presented the new mobile UI update, which includes a
                  streamlined navigation bar and improved button placements for
                  better accessibility.
                </li>
                <li>
                  Ben confirmed that API adjustments are needed to support
                  dynamic UI changes, particularly for fetching personalized
                  user data more efficiently.
                </li>
                <li>
                  The UI update will be implemented in phases, starting with
                  core navigation improvements. Ben will ensure API
                  modifications are completed before development begins.
                </li>
              </ul>
            </div>
            <div className="space-y-2">
              <h4 className="font-semibold text-stone-700">
                New Dashboard - Urgent Priority
              </h4>
              <ul className="list-disc space-y-2 pl-5 text-sm text-neutral-700">
                <li>
                  Alice emphasized that the new analytics dashboard must be
                  prioritized due to increasing stakeholder demand.
                </li>
                <li>
                  The new dashboard will feature real-time user engagement
                  metrics and a customizable reporting system.
                </li>
                <li>
                  Ben mentioned that backend infrastructure needs optimization
                  to handle real-time data processing.
                </li>
                <li>
                  Mark stressed that the dashboard launch should align with
                  marketing efforts to maximize user adoption.
                </li>
                <li>
                  Development will start immediately, and a basic prototype must
                  be ready for stakeholder review next week.
                </li>
              </ul>
            </div>
          </div>
        </div>
      </div>
      <div
        className={cn([
          "duration-slow pointer-events-none absolute -right-2 bottom-0 z-10 w-[66%] transition-[translate,opacity] sm:-right-4 sm:w-[68%]",
          isSummaryPhase
            ? "translate-y-2 opacity-0"
            : "translate-y-0 opacity-100",
        ])}
      >
        <img
          src={getResizedImageUrl("/images/hero-meeting-participants.webp", {
            width: 600,
          })}
          srcSet={[300, 600, 900]
            .map(
              (width) =>
                `${getResizedImageUrl("/images/hero-meeting-participants.webp", { width })} ${width}w`,
            )
            .join(", ")}
          sizes="(min-width: 640px) 286px, 66vw"
          alt="Four participants in a video meeting"
          width={1200}
          height={215}
          className="h-auto w-full rounded-xl"
          decoding="async"
        />
      </div>
    </div>
  );
}

function DownloadButton() {
  const { track } = useAnalytics();
  const [open, setOpen] = useState(false);
  const [iphoneOpen, setIphoneOpen] = useState(false);
  const iphoneReturnFocusRef = useRef<HTMLElement | null>(null);
  const hydrated = useHydrated();
  const preferredPlatform: DownloadPlatform = hydrated
    ? detectDownloadPlatform(navigator.userAgent, navigator.maxTouchPoints)
    : "macos";
  const containerRef = useRef<HTMLDivElement>(null);
  const menuButtonRef = useRef<HTMLButtonElement>(null);
  const iphoneAvailable = useIphoneDownloadAvailable();
  const orderedSections = getOrderedDownloadSections(preferredPlatform);
  const preferredSection = orderedSections[0];
  const preferredDownload =
    preferredPlatform !== "ios"
      ? preferredSection.downloads[0]
      : iphoneAvailable
        ? { name: iphoneDownload.label, url: iphoneDownload.url }
        : { name: "All downloads", url: "/download/" };
  const preferredLabel =
    preferredPlatform !== "ios"
      ? preferredSection.platform === "macos"
        ? `Download for ${preferredDownload.name}`
        : `Download for ${preferredSection.name}`
      : iphoneAvailable
        ? iphoneDownload.primaryLabel
        : "View all downloads";
  const primaryPlatform =
    preferredPlatform === "ios" ? "ios" : preferredSection.platform;
  const offerIphone =
    iphoneAvailable &&
    preferredPlatform !== "ios" &&
    preferredPlatform !== "android";

  useMountEffect(() => {
    const onPointerDown = (event: MouseEvent | TouchEvent) => {
      if (
        containerRef.current &&
        !containerRef.current.contains(event.target as Node)
      ) {
        setOpen(false);
      }
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") setOpen(false);
    };

    document.addEventListener("mousedown", onPointerDown);
    document.addEventListener("touchstart", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("mousedown", onPointerDown);
      document.removeEventListener("touchstart", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
    };
  });

  return (
    <div className="flex flex-col items-start gap-3">
      <div ref={containerRef} className="relative inline-flex">
        <div className="inline-flex items-center">
          {!hydrated && (
            <a
              key="ios"
              href="/download/"
              className={buttonVariants({
                size: "hero",
                className:
                  "hidden rounded-r-none pr-1.5 pl-3 focus-visible:z-10 supports-[-webkit-touch-callout:none]:inline-flex sm:pr-3 sm:pl-6",
              })}
            >
              {getPlatformIcon("ios", 16)}
              <span>View all downloads</span>
            </a>
          )}
          <a
            key={preferredPlatform === "ios" ? "ios" : "desktop"}
            href={preferredDownload.url}
            onClick={
              preferredPlatform === "ios"
                ? undefined
                : (event) =>
                    track(
                      "download_clicked",
                      {
                        platform: preferredSection.platform,
                        spec: toAnalyticsToken(preferredDownload.name),
                        source: "homepage",
                      },
                      event,
                    )
            }
            className={buttonVariants({
              size: "hero",
              className: cn([
                "rounded-r-none pr-1.5 pl-3 focus-visible:z-10 sm:pr-3 sm:pl-6",
                !hydrated && "supports-[-webkit-touch-callout:none]:hidden",
              ]),
            })}
          >
            {getPlatformIcon(primaryPlatform, 16)}
            <span>{preferredLabel}</span>
          </a>
          <button
            ref={menuButtonRef}
            type="button"
            aria-label="Choose download platform"
            aria-expanded={open}
            aria-haspopup="menu"
            onClick={() => setOpen((previous) => !previous)}
            className={buttonVariants({
              size: "hero",
              className:
                "rounded-l-none border-l border-white/15 pr-3 pl-2 focus-visible:z-10 sm:pr-6 sm:pl-3",
            })}
          >
            <CaretDown size={16} aria-hidden="true" />
          </button>
        </div>
        {open && (
          <div
            role="menu"
            className="surface border-color-subtle absolute top-[calc(100%+0.5rem)] left-0 z-30 w-72 max-w-[calc(100vw-2.5rem)] rounded-[20px] border p-1.5 text-left text-sm shadow-[0_14px_40px_rgba(24,22,19,0.12)] transition-[translate,opacity] motion-safe:starting:-translate-y-1 motion-safe:starting:opacity-0"
          >
            {orderedSections.map((section) =>
              section.downloads.map((download) => {
                if (!download.showInMenu) return null;
                if (download.url === preferredDownload.url) {
                  return null;
                }

                return (
                  <a
                    key={download.url}
                    href={download.url}
                    role="menuitem"
                    onClick={(event) => {
                      track(
                        "download_clicked",
                        {
                          platform: section.platform,
                          spec: toAnalyticsToken(download.name),
                          source: "homepage_menu",
                        },
                        event,
                      );
                      setOpen(false);
                    }}
                    className="text-color hover:bg-surface-subtle flex items-center gap-3 rounded-full px-3.5 py-2.5 transition-colors"
                  >
                    {getPlatformIcon(section.platform, 20)}
                    <span>
                      {getDownloadOptionLabel(section.platform, download.name)}
                    </span>
                  </a>
                );
              }),
            )}
            {offerIphone && (
              <button
                type="button"
                role="menuitem"
                onClick={() => {
                  setOpen(false);
                  iphoneReturnFocusRef.current = menuButtonRef.current;
                  setIphoneOpen(true);
                }}
                className="text-color hover:bg-surface-subtle flex w-full cursor-pointer items-center gap-3 rounded-full px-3.5 py-2.5 text-left transition-colors"
              >
                {getPlatformIcon("ios", 20)}
                <span>{iphoneDownload.label}</span>
              </button>
            )}
            <Link
              to="/download/"
              role="menuitem"
              onClick={() => setOpen(false)}
              className="text-color-muted hover:bg-surface-subtle mt-1 flex items-center justify-between rounded-full px-3.5 py-2.5 transition-colors"
            >
              <span>View all downloads</span>
              <ArrowRight size={16} aria-hidden="true" />
            </Link>
          </div>
        )}
      </div>
      {offerIphone && (
        <button
          type="button"
          onClick={(event) => {
            iphoneReturnFocusRef.current = event.currentTarget;
            setIphoneOpen(true);
          }}
          className={cn([textActionClassName, "px-1"])}
        >
          {getPlatformIcon("ios", 14)}
          <span>{`Also on ${iphoneDownload.label}`}</span>
        </button>
      )}
      {iphoneAvailable && (
        <IphoneDownloadDialog
          open={iphoneOpen}
          onOpenChange={setIphoneOpen}
          returnFocusRef={iphoneReturnFocusRef}
        />
      )}
    </div>
  );
}

function getPlatformIcon(platform: DownloadPlatform, size: number) {
  const icon =
    platform === "windows"
      ? simpleIconsWindows
      : platform === "linux"
        ? simpleIconsLinux
        : simpleIconsApple;
  return (
    <Icon
      icon={icon}
      width={size}
      height={size}
      className="shrink-0"
      aria-hidden="true"
    />
  );
}

function getDownloadOptionLabel(
  platform: DownloadPlatform,
  downloadName: string,
) {
  if (platform === "macos" && downloadName === "Intel") return "Apple Intel";
  const label = downloadName.replace(/ x64$/, "");
  if (platform === "linux") return `Linux ${label}`;
  return label;
}
