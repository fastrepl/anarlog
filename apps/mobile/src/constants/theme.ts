import { Platform } from "react-native";

import {
  DesignColors,
  DesignControl,
  DesignRadius,
  DesignSpacing,
  DesignTypography,
} from "@anlg/design-system";

function palette(mode: keyof typeof DesignColors) {
  const tokens = DesignColors[mode];
  const dark = mode === "dark";
  return {
    background: tokens.card,
    artFade: `linear-gradient(to bottom, ${tokens.card} 0%, ${tokens.card}00 60%)`,
    artDescription: dark ? "#C0B5A5" : "#6D6459",
    paper: tokens.card,
    surface: dark ? tokens.muted : tokens.card,
    popover: tokens.popover,
    ink: tokens.foreground,
    inkInverse: tokens.background,
    primary: dark ? tokens.foreground : tokens.primary,
    primaryForeground: tokens.background,
    secondary: tokens.secondary,
    mutedSurface: tokens.muted,
    muted: dark ? "#A19A95" : "#756F6A",
    primaryOverlay: dark ? "rgba(31, 27, 25, 0.1)" : "rgba(250, 250, 249, 0.1)",
    success: "#00A63E",
    accentSurface: tokens.accent,
    border: tokens.border,
    input: tokens.input,
    ring: tokens.ring,
    accent: "#EF4444",
    destructive: tokens.destructive,
    destructiveForeground: tokens.destructiveForeground,
    alert: tokens.alert,
    alertForeground: tokens.alertForeground,
    alertBorder: tokens.alertBorder,
    warning: "#E17100",
    shadow: dark ? "rgba(0, 0, 0, 0.32)" : "rgba(0, 0, 0, 0.1)",
    segmentTrack: dark ? "rgba(250, 250, 249, 0.1)" : "rgba(28, 25, 23, 0.1)",
    segmentSelected: dark ? tokens.accent : tokens.card,
    switchTint: dark ? tokens.mutedForeground : tokens.primary,
    scrim: tokens.scrim,
  } as const;
}

export const Colors = palette("light");
export const DarkColors = palette("dark");
export type ColorPalette = { [K in keyof typeof Colors]: string };

export const Spacing = {
  xxs: 2,
  xs: DesignSpacing.xs,
  sm: DesignSpacing.sm,
  md: DesignSpacing.lg,
  lg: DesignSpacing.xl,
  xl: DesignSpacing.xxl,
  compact: DesignSpacing.md,
  roomy: DesignSpacing.xxxl,
} as const;

export const Radius = {
  card: DesignRadius.xl,
  row: DesignRadius.lg,
  control: DesignRadius.pill,
  panel: DesignRadius.panel,
  sheet: DesignRadius.sheet,
  group: 32,
  pill: DesignRadius.pill,
} as const;

export const CornerCurve = {
  squircle: "continuous",
} as const;

const sans = Platform.select({ android: { fontFamily: "Geist" }, default: {} });
export const MonoFont = Platform.select({
  android: "GeistMono",
  default: "ui-monospace",
});
const heading = {
  fontFamily: Platform.select({
    android: "GeistMono",
    default: "GeistMono-Medium",
  }),
  fontWeight: "500",
} as const;
export const HEADING_MAX_SCALE = 2;
export const PAGE_TITLE_MAX_SCALE = 1.6;

function withSans<T extends Record<string, object>>(styles: T) {
  return Object.fromEntries(
    Object.entries(styles).map(([name, style]) => [
      name,
      { ...style, ...sans },
    ]),
  ) as { [K in keyof T]: T[K] & { fontFamily?: string } };
}

export const Typography = {
  ...withSans(DesignTypography),
  display: { ...heading, fontSize: 28, lineHeight: 34 },
  heading: { ...heading, fontSize: 20, lineHeight: 28 },
  stepLabel: { ...heading, fontSize: 12, lineHeight: 16 },
  meta: { ...DesignTypography.caption, fontFamily: MonoFont },
  code: {
    ...DesignTypography.largeTitle,
    fontFamily: MonoFont,
    fontWeight: "500" as const,
    letterSpacing: 0,
  },
};
export const ControlSize = { ...DesignControl, icon: 28 } as const;

export const LISTENING_CONTROL_HEIGHT = DesignControl.listening;
export const LISTENING_CONTROL_RADIUS = DesignRadius.pill;
