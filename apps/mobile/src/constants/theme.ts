import { Platform } from "react-native";

import {
  DesignColors,
  DesignControl,
  DesignRadius,
  DesignSpacing,
  DesignTypography,
} from "@anlg/design-system";

// Desktop draws content on `card` and raised groups on `card` (light) or `muted` (dark);
// filled buttons use `foreground`. Mobile screens are all content, so they follow that.
function palette(mode: keyof typeof DesignColors) {
  const tokens = DesignColors[mode];
  const dark = mode === "dark";
  return {
    background: tokens.card,
    // Sign-in art fades in from the canvas at the top, like desktop onboarding's backdrop.
    artFade: `linear-gradient(to bottom, ${tokens.card} 0%, ${tokens.card}00 60%)`,
    paper: tokens.card,
    surface: dark ? tokens.muted : tokens.card,
    popover: tokens.popover,
    ink: tokens.foreground,
    inkInverse: tokens.background,
    primary: tokens.foreground,
    primaryForeground: tokens.background,
    secondary: tokens.secondary,
    mutedSurface: tokens.muted,
    // Desktop's muted text is 4.3:1 on dark card and 4.35:1 on light muted; mobile captions need 4.5:1 on both.
    muted: dark ? "#A19A95" : "#756F6A",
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
    scrim: tokens.scrim,
  } as const;
}

export const Colors = palette("light");
export const DarkColors = palette("dark");
export type ColorPalette = { [K in keyof typeof Colors]: string };

// Desktop onboarding draws its landscape at 28%; on the dark canvas that reads as glare.
export const ArtOpacity = { light: 0.28, dark: 0.16 } as const;

// Sign-in's wordmark sits above the title like a header, not a hero.
export const WordmarkSize = { width: 80, height: 22 } as const;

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
  pill: DesignRadius.pill,
} as const;

export const CornerCurve = {
  squircle: "continuous",
} as const;

// Desktop uses the system fonts: SF Pro and SF Mono on Apple platforms. SF can't ship on
// Android, so Android bundles Geist and Geist Mono (the website's fonts) through expo-font.
const sans = Platform.select({ android: { fontFamily: "Geist" }, default: {} });
export const MonoFont = Platform.select({
  android: "GeistMono",
  default: "ui-monospace",
});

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
  meta: { ...DesignTypography.caption, fontFamily: MonoFont },
  // Verification codes: mono so each digit reads on its own; Geist Mono ships up to 500.
  code: {
    ...DesignTypography.largeTitle,
    fontFamily: MonoFont,
    fontWeight: "500" as const,
    letterSpacing: 0,
  },
};
export const ControlSize = DesignControl;

export const LISTENING_CONTROL_HEIGHT = DesignControl.listening;
export const LISTENING_CONTROL_RADIUS = DesignRadius.pill;
