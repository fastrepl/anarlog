import type { ButtonHTMLAttributes, ReactNode } from "react";

import { PuzzlePiece } from "@anlg/ui/components/icons";
import { OutlookIcon } from "@anlg/ui/components/icons/outlook";
import { buttonVariants } from "@anlg/ui/components/ui/button";
import { cn } from "@anlg/utils";

import { Icon } from "@/components/icon";
import {
  logosClose,
  logosGithubIcon,
  logosGoogleCalendar,
  logosGoogleDrive,
  logosGoogleIcon,
  logosGoogleMeet,
  logosHubspot,
  logosLinearIcon,
  logosMicrosoftTeams,
  logosNotionIcon,
  logosPipedrive,
  logosSalesforce,
  logosSlackIcon,
  logosZoomIcon,
  simpleIconsCisco,
  simpleIconsFathom,
  thesvgColorAttio,
} from "@/lib/icons/app";

const BUTTON_VARIANTS = {
  primary: "default",
  danger: "destructive",
  secondary: "outline",
} as const;

export function integrationButtonClassName(
  variant: keyof typeof BUTTON_VARIANTS,
) {
  return cn([
    buttonVariants({ variant: BUTTON_VARIANTS[variant], size: "lg" }),
    "h-auto min-h-11 w-full py-2 whitespace-normal",
  ]);
}

export function IntegrationButton({
  variant = "primary",
  className,
  ...props
}: {
  variant?: keyof typeof BUTTON_VARIANTS;
  className?: string;
} & ButtonHTMLAttributes<HTMLButtonElement>) {
  return (
    <button
      className={cn([integrationButtonClassName(variant), className])}
      {...props}
    />
  );
}

export function IntegrationPageLayout({ children }: { children: ReactNode }) {
  return (
    <div className="flex min-h-screen items-center justify-center p-6">
      <div className="flex w-full max-w-md flex-col gap-8 text-center">
        {children}
      </div>
    </div>
  );
}

export function integrationIcon(integrationId: string, size = 20): ReactNode {
  switch (integrationId) {
    case "google-drive":
      return <Icon icon={logosGoogleDrive} width={size} height={size} />;
    case "google-calendar":
      return <Icon icon={logosGoogleCalendar} width={size} height={size} />;
    case "google-contacts":
      return <Icon icon={logosGoogleIcon} width={size} height={size} />;
    case "outlook":
      return <OutlookIcon size={size} />;
    case "linear":
      return <Icon icon={logosLinearIcon} width={size} height={size} />;
    case "github":
      return <Icon icon={logosGithubIcon} width={size} height={size} />;
    case "slack":
      return <Icon icon={logosSlackIcon} width={size} height={size} />;
    case "notion":
      return <Icon icon={logosNotionIcon} width={size} height={size} />;
    case "zoom":
      return <Icon icon={logosZoomIcon} width={size} height={size} />;
    case "fathom":
      return <Icon icon={simpleIconsFathom} width={size} height={size} />;
    case "webex":
      return <Icon icon={simpleIconsCisco} width={size} height={size} />;
    case "google-meet":
      return <Icon icon={logosGoogleMeet} width={size} height={size} />;
    case "microsoft-teams":
      return <Icon icon={logosMicrosoftTeams} width={size} height={size} />;
    case "attio":
      return <Icon icon={thesvgColorAttio} width={size} height={size} />;
    case "close":
      return <Icon icon={logosClose} width={size} height={size} />;
    case "hubspot":
      return <Icon icon={logosHubspot} width={size} height={size} />;
    case "pipedrive":
      return <Icon icon={logosPipedrive} width={size} height={size} />;
    case "salesforce":
      return <Icon icon={logosSalesforce} width={size} height={size} />;
    default:
      return <PuzzlePiece size={size} className="text-color-muted" />;
  }
}
