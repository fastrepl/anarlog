import { z } from "zod";

// Only the callback schemes current apps request. The desktop app still registers older
// schemes so old links open it, but no supported build asks the web to call back on them.
export const DESKTOP_SCHEMES = [
  "anarlog",
  "anarlog-staging",
  "anarlog-nightly",
  "anarlog-dev",
] as const;

export const DEFAULT_DESKTOP_SCHEME = "anarlog";
export const desktopSchemeSchema = z.enum(DESKTOP_SCHEMES);
export const desktopAuthStateSchema = z.uuid();
export const desktopCodeChallengeSchema = z
  .string()
  .regex(/^[A-Za-z0-9_-]{43}$/);
export type DesktopScheme = z.infer<typeof desktopSchemeSchema>;

export const flowSearchSchema = <T extends z.ZodRawShape>(
  common: T,
  opts: { defaultFlow?: "desktop" | "web" } = {},
) => {
  const defaultFlow = opts.defaultFlow ?? "web";
  const desktopFlowSchema =
    defaultFlow === "desktop"
      ? z.literal("desktop").default("desktop")
      : z.literal("desktop");
  const webFlowSchema =
    defaultFlow === "web" ? z.literal("web").default("web") : z.literal("web");

  return z.union([
    z.object({
      ...common,
      desktop_state: desktopAuthStateSchema.optional(),
      code_challenge: desktopCodeChallengeSchema.optional(),
      flow: desktopFlowSchema,
      scheme: desktopSchemeSchema,
    }),
    z.object({
      ...common,
      desktop_state: desktopAuthStateSchema.optional(),
      code_challenge: desktopCodeChallengeSchema.optional(),
      flow: webFlowSchema,
      scheme: desktopSchemeSchema.optional(),
    }),
  ]);
};
