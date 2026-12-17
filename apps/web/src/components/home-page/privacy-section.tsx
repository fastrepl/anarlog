import { Link } from "@tanstack/react-router";

import {
  ArrowRight,
  Cloud,
  Cpu,
  type Icon as PhosphorIcon,
  Key,
} from "@anlg/ui/components/icons";
import { cn } from "@anlg/utils";

const privacyCommitments = [
  {
    title: "Invisible while you meet",
    description:
      "No bot joins the meeting, and Anarlog stays hidden while sharing screens.",
    visual: "meeting",
  },
  {
    title: "Local by default",
    description:
      "Your notes, transcripts, attachments, and recordings stay on your device by default.",
    visual: "files",
  },
  {
    title: "Own your AI stack",
    description:
      "Run models on your device, bring your own keys, or use our AI.",
    visual: "key",
  },
];

export function PrivacySection() {
  return (
    <section className="py-16 md:py-20">
      <div>
        <h2 className="text-color text-2xl leading-tight tracking-wide md:text-4xl">
          Private from call to file
        </h2>
        <p className="mx-auto mt-6 max-w-2xl text-lg leading-8 text-[#4f4940]">
          Anarlog works quietly from your desktop, without joining your calls,
          forcing your data into the cloud, or locking it inside our app.
        </p>
      </div>

      <div className="relative left-1/2 mt-6 w-[100cqw] max-w-[1120px] -translate-x-1/2">
        <div className="grid gap-4 md:flex md:items-start md:justify-between md:gap-0">
          {privacyCommitments.map((commitment) => {
            return (
              <div
                key={commitment.description}
                className="flex flex-col px-6 py-3 text-center md:w-[31%] md:p-4"
              >
                <PrivacyVisual type={commitment.visual} />
                <h3 className="mt-5 text-base font-medium text-[#4f4940] md:mt-7">
                  {commitment.title}
                </h3>
                <p className="mx-auto mt-1 max-w-[17rem] text-sm leading-6 text-[#4f4940]">
                  {commitment.description}
                </p>
              </div>
            );
          })}
        </div>
      </div>
      <div className="text-brand-dark mt-6 flex flex-wrap items-center justify-center gap-x-6 gap-y-3 text-sm">
        <Link
          to="/security/"
          className="hover:text-fg inline-flex items-center gap-1 underline decoration-current underline-offset-4 transition-colors"
        >
          Security &amp; IT review
          <ArrowRight aria-hidden="true" />
        </Link>
        <Link
          to="/eu/"
          className="hover:text-fg inline-flex items-center gap-1 underline decoration-current underline-offset-4 transition-colors"
        >
          EU &amp; GDPR guide
          <ArrowRight aria-hidden="true" />
        </Link>
      </div>
    </section>
  );
}

function PrivacyVisual({
  type,
}: {
  type: (typeof privacyCommitments)[number]["visual"];
}) {
  if (type === "files") {
    return <LocalFilesVisual />;
  }

  if (type === "key") {
    return (
      <div className="flex h-24 items-center justify-center select-none md:h-28 md:w-full">
        <div className="relative h-20 w-44 transform-3d md:h-24 md:w-48">
          <AiOptionPlayingCard
            className="ai-option-card-cloud ai-option-card-red"
            rank="C"
            label="Anarlog Cloud"
            IconComponent={Cloud}
          />
          <AiOptionPlayingCard
            className="ai-option-card-key"
            rank="K"
            label="Bring your own API keys"
            IconComponent={Key}
          />
          <AiOptionPlayingCard
            className="ai-option-card-chip"
            rank="O"
            label="On-device models"
            IconComponent={Cpu}
          />
        </div>
      </div>
    );
  }

  return <MeetingCaptureVisual />;
}

function LocalFilesVisual() {
  return (
    <div className="flex h-20 items-center justify-center gap-2 select-none md:h-28 md:w-full md:justify-between md:gap-1">
      <img
        src="/icons/file.webp"
        alt=""
        className="duration-base w-10 rotate-[3deg] object-contain transition-transform hover:rotate-[7deg]"
        draggable={false}
      />
      <img
        src="/icons/file.webp"
        alt=""
        width={160}
        height={221}
        className="duration-base w-10 rotate-[-5deg] object-contain transition-transform hover:rotate-[-9deg]"
        draggable={false}
      />
      <img
        src="/icons/folderchar.svg"
        alt=""
        width={1004}
        height={841}
        className="duration-base w-14 object-contain transition-transform hover:rotate-[3deg]"
        draggable={false}
      />
      <img
        src="/icons/file.webp"
        alt=""
        width={160}
        height={221}
        className="duration-base w-10 rotate-[6deg] object-contain transition-transform hover:rotate-[10deg]"
        draggable={false}
      />
      <img
        src="/icons/file.webp"
        alt=""
        className="duration-base w-10 rotate-[-4deg] object-contain transition-transform hover:rotate-[-8deg]"
        draggable={false}
      />
    </div>
  );
}

function MeetingCaptureVisual() {
  return (
    <div className="flex h-20 items-center justify-center select-none md:h-28 md:w-full">
      <div className="flex w-full max-w-[260px] items-center gap-3 rounded-2xl border border-neutral-200 bg-white py-2 pr-3 pl-4 text-left shadow-[0_3px_10px_rgba(24,22,19,0.04)]">
        <img
          src="/icons/google-meet.svg"
          alt=""
          className="h-7 w-7 object-contain"
          draggable={false}
        />
        <div className="flex flex-col gap-1">
          <span className="text-sm font-medium text-stone-800">
            Sprint 3 planning
          </span>
          <span className="text-sm text-stone-400">5 participants</span>
        </div>
        <div
          className="meeting-audio-bars ml-auto flex h-6 items-center gap-0.5"
          aria-hidden="true"
        >
          <span className="meeting-audio-bar" />
          <span className="meeting-audio-bar" />
          <span className="meeting-audio-bar" />
        </div>
      </div>
    </div>
  );
}

function AiOptionPlayingCard({
  className,
  rank,
  label,
  IconComponent,
}: {
  className: string;
  rank: string;
  label: string;
  IconComponent: PhosphorIcon;
}) {
  return (
    <div
      role="img"
      aria-label={label}
      className={cn(["ai-option-card", className])}
    >
      <span className="ai-option-card-corner ai-option-card-corner-top">
        <span className="ai-option-card-rank">{rank}</span>
      </span>
      <div className="ai-option-card-face">
        <IconComponent aria-hidden="true" />
      </div>
      <span className="ai-option-card-corner ai-option-card-corner-bottom">
        <span className="ai-option-card-rank">{rank}</span>
      </span>
    </div>
  );
}
