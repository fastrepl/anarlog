import { Link } from "@tanstack/react-router";
import { useRef, useState } from "react";

import { ArrowRight, CaretDown } from "@anlg/ui/components/icons";
import { DancingSticks } from "@anlg/ui/components/ui/dancing-sticks";
import { Spinner } from "@anlg/ui/components/ui/spinner";
import { cn } from "@anlg/utils";

import { Icon } from "@/components/icon";
import { NotebookGrid } from "@/components/notebook-grid";
import { useMountEffect } from "@/hooks/useMountEffect";
import { toAnalyticsToken } from "@/lib/analytics-sanitization";
import {
  type DownloadPlatform,
  detectDownloadPlatform,
  getOrderedDownloadSections,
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
  return (
    <section id="hero" className="isolate pt-6 text-left md:pt-10">
      <div className="border-fg flex min-h-[80vh] flex-col rounded-lg border md:flex-row">
        <div className="flex flex-col gap-2 px-4 pt-8 pb-8 md:w-1/2 md:px-6 md:pt-12 md:pr-8 md:pb-12 md:pl-12">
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
          <div className="mt-4 flex flex-wrap items-start gap-4">
            <DownloadButton />
            <a
              href="https://github.com/fastrepl/anarlog"
              target="_blank"
              rel="noopener noreferrer"
              className="border-color-brand text-fg hover:bg-brand-dark flex h-12 items-center gap-2 rounded-full border px-6 text-sm whitespace-nowrap transition-colors hover:text-white sm:h-14 sm:px-8 sm:text-base"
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
        <div className="relative flex min-h-[480px] flex-col justify-end p-4 md:w-1/2 md:p-8">
          <NotebookGrid className="absolute inset-4 md:inset-8" />
          <div className="relative flex flex-col gap-3 p-3 md:p-6">
            <MarginNote />
            <HeroWorkflowDemo />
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

function HeroWorkflowDemo() {
  const [typedText1, setTypedText1] = useState("");
  const [typedText2, setTypedText2] = useState("");
  const [enhancedLines, setEnhancedLines] = useState(0);
  const [isTypingActive, setIsTypingActive] = useState(false);

  const text1 = "metrisc w/ john";
  const text2 = "stakehlder mtg";

  useMountEffect(() => {
    const timers = createTrackedTimers();

    const runAnimation = () => {
      setTypedText1("");
      setTypedText2("");
      setEnhancedLines(0);
      setIsTypingActive(false);

      let currentIndex1 = 0;
      timers.setTimeout(() => {
        setIsTypingActive(true);
        const interval1 = timers.setInterval(() => {
          if (currentIndex1 < text1.length) {
            setTypedText1(text1.slice(0, currentIndex1 + 1));
            currentIndex1++;
          } else {
            timers.clearInterval(interval1);

            let currentIndex2 = 0;
            const interval2 = timers.setInterval(() => {
              if (currentIndex2 < text2.length) {
                setTypedText2(text2.slice(0, currentIndex2 + 1));
                currentIndex2++;
              } else {
                timers.clearInterval(interval2);
                setIsTypingActive(false);

                timers.setTimeout(() => {
                  setEnhancedLines(1);
                  timers.setTimeout(() => {
                    setEnhancedLines(2);
                    timers.setTimeout(() => {
                      setEnhancedLines(3);
                      timers.setTimeout(() => {
                        setEnhancedLines(4);
                        timers.setTimeout(() => {
                          setEnhancedLines(5);
                          timers.setTimeout(() => {
                            setEnhancedLines(6);
                            timers.setTimeout(() => runAnimation(), 3000);
                          }, 800);
                        }, 800);
                      }, 800);
                    }, 800);
                  }, 800);
                }, 2000);
              }
            }, 50);
          }
        }, 50);
      }, 500);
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

  const isSummaryPhase = enhancedLines > 0;
  const isGeneratingSummary = enhancedLines > 0 && enhancedLines < 6;

  return (
    <div className="relative w-full max-w-[420px] self-end pb-6">
      <div className="surface border-color-brand relative overflow-hidden rounded-[28px] border shadow-xl not-supports-[corner-shape:squircle]:rounded-2xl">
        <div className="flex items-center gap-2 px-4 py-3">
          <div className="flex gap-2 [&>*]:[corner-shape:round]">
            <div className="h-3 w-3 rounded-full bg-red-400"></div>
            <div className="h-3 w-3 rounded-full bg-yellow-400"></div>
            <div className="h-3 w-3 rounded-full bg-green-400"></div>
          </div>
          <div className="ml-auto flex h-4 w-6 items-center justify-end">
            {isGeneratingSummary ? (
              <Spinner size={12} className="text-neutral-500" />
            ) : !isSummaryPhase ? (
              <DancingSticks
                amplitude={isTypingActive ? 1 : 0}
                height={12}
                color="#f87171"
              />
            ) : null}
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
              "absolute inset-0 space-y-3 px-5 pt-2 pb-5 transition-opacity duration-75 sm:px-6 sm:pt-3 sm:pb-6",
              isSummaryPhase ? "opacity-0" : "opacity-100",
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
            className={cn([
              "absolute inset-0 space-y-4 overflow-hidden px-5 pt-2 pb-5 text-left transition-opacity duration-75 sm:px-6 sm:pt-3 sm:pb-6",
              isSummaryPhase ? "opacity-100" : "opacity-0",
            ])}
          >
            <div className="space-y-2">
              <h4
                className={cn([
                  "font-semibold text-stone-700 transition-opacity duration-75",
                  enhancedLines >= 1 ? "opacity-100" : "opacity-0",
                ])}
              >
                Mobile UI Update and API Adjustments
              </h4>
              <ul className="list-disc space-y-2 pl-5 text-sm text-neutral-700">
                <li
                  className={cn([
                    "transition-opacity duration-75",
                    enhancedLines >= 1 ? "opacity-100" : "opacity-0",
                  ])}
                >
                  Sarah presented the new mobile UI update, which includes a
                  streamlined navigation bar and improved button placements for
                  better accessibility.
                </li>
                <li
                  className={cn([
                    "transition-opacity duration-75",
                    enhancedLines >= 2 ? "opacity-100" : "opacity-0",
                  ])}
                >
                  Ben confirmed that API adjustments are needed to support
                  dynamic UI changes, particularly for fetching personalized
                  user data more efficiently.
                </li>
                <li
                  className={cn([
                    "transition-opacity duration-75",
                    enhancedLines >= 3 ? "opacity-100" : "opacity-0",
                  ])}
                >
                  The UI update will be implemented in phases, starting with
                  core navigation improvements. Ben will ensure API
                  modifications are completed before development begins.
                </li>
              </ul>
            </div>
            <div className="space-y-2">
              <h4
                className={cn([
                  "font-semibold text-stone-700 transition-opacity duration-75",
                  enhancedLines >= 4 ? "opacity-100" : "opacity-0",
                ])}
              >
                New Dashboard - Urgent Priority
              </h4>
              <ul className="list-disc space-y-2 pl-5 text-sm text-neutral-700">
                <li
                  className={cn([
                    "transition-opacity duration-75",
                    enhancedLines >= 4 ? "opacity-100" : "opacity-0",
                  ])}
                >
                  Alice emphasized that the new analytics dashboard must be
                  prioritized due to increasing stakeholder demand.
                </li>
                <li
                  className={cn([
                    "transition-opacity duration-75",
                    enhancedLines >= 5 ? "opacity-100" : "opacity-0",
                  ])}
                >
                  The new dashboard will feature real-time user engagement
                  metrics and a customizable reporting system.
                </li>
                <li
                  className={cn([
                    "transition-opacity duration-75",
                    enhancedLines >= 5 ? "opacity-100" : "opacity-0",
                  ])}
                >
                  Ben mentioned that backend infrastructure needs optimization
                  to handle real-time data processing.
                </li>
                <li
                  className={cn([
                    "transition-opacity duration-75",
                    enhancedLines >= 5 ? "opacity-100" : "opacity-0",
                  ])}
                >
                  Mark stressed that the dashboard launch should align with
                  marketing efforts to maximize user adoption.
                </li>
                <li
                  className={cn([
                    "transition-opacity duration-75",
                    enhancedLines >= 5 ? "opacity-100" : "opacity-0",
                  ])}
                >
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
          "pointer-events-none absolute -right-2 bottom-0 z-10 w-[66%] transition-all duration-75 sm:-right-4 sm:w-[68%]",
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
  const [preferredPlatform, setPreferredPlatform] =
    useState<DownloadPlatform>("macos");
  const containerRef = useRef<HTMLDivElement>(null);
  const orderedSections = getOrderedDownloadSections(preferredPlatform);
  const preferredSection = orderedSections[0];
  const preferredDownload = preferredSection.downloads[0];
  const preferredLabel =
    preferredSection.platform === "macos"
      ? `Download for ${preferredDownload.name}`
      : `Download for ${preferredSection.name}`;

  useMountEffect(() => {
    setPreferredPlatform(
      detectDownloadPlatform(navigator.userAgent, navigator.maxTouchPoints),
    );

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
    <div
      ref={containerRef}
      className="relative inline-flex h-12 text-sm whitespace-nowrap sm:h-14 sm:text-base"
    >
      <a
        href={preferredDownload.url}
        onClick={(event) =>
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
        className="surface-dark inline-flex items-center gap-2 rounded-l-full pr-2 pl-4 text-white sm:pr-3 sm:pl-6"
      >
        {getPlatformIcon(preferredSection.platform, 16)}
        <span>{preferredLabel}</span>
      </a>
      <button
        type="button"
        aria-label="Choose download platform"
        aria-expanded={open}
        aria-haspopup="menu"
        onClick={() => setOpen((previous) => !previous)}
        className="surface-dark inline-flex h-full cursor-pointer items-center rounded-r-full border-l border-white/15 pr-3 pl-2 text-white sm:pr-5 sm:pl-3"
      >
        <CaretDown size={17} weight="bold" aria-hidden="true" />
      </button>
      {open && (
        <div
          role="menu"
          className="surface border-color-brand absolute top-[calc(100%+0.5rem)] left-0 z-30 w-72 max-w-[calc(100vw-2.5rem)] rounded-2xl border p-2 text-left text-sm shadow-[0_14px_40px_rgba(24,22,19,0.12)]"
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
                  className="text-color hover:surface-subtle flex items-center gap-3 rounded-full px-3.5 py-2.5 transition-colors"
                >
                  {getPlatformIcon(section.platform, 20)}
                  <span>
                    {getDownloadOptionLabel(section.platform, download.name)}
                  </span>
                </a>
              );
            }),
          )}
          <Link
            to="/download/"
            role="menuitem"
            onClick={() => setOpen(false)}
            className="text-color-muted hover:surface-subtle mt-1 flex items-center justify-between rounded-full px-3.5 py-2.5 transition-colors"
          >
            <span>View all downloads</span>
            <ArrowRight size={15} weight="bold" aria-hidden="true" />
          </Link>
        </div>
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
