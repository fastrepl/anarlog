import { createEnv } from "@t3-oss/env-core";
import { z } from "zod";

const requiredInProduction = <T extends z.ZodTypeAny>(schema: T) =>
  Bun.env.NODE_ENV === "production" ? schema : schema.optional();

export const env = createEnv({
  server: {
    PORT: z.coerce.number().default(8788),
    NODE_ENV: z
      .enum(["development", "test", "production"])
      .default("development"),
    DATABASE_URL: z.string().min(1),
    SUPABASE_URL: z.url(),
    SUPABASE_SERVICE_ROLE_KEY: z.string().min(1),
    STRIPE_SECRET_KEY: z.string().min(1),
    STRIPE_WEBHOOK_SECRET: z.string().min(1),
    POSTHOG_API_KEY: z.string().min(1).optional(),
    LOOPS_API_KEY: requiredInProduction(z.string().min(1)),
    SUBSCRIPTION_NOTICES_ENABLED: z
      .enum(["true", "false"])
      .default("false")
      .transform((value) => value === "true"),
    LOOPS_SUBSCRIPTION_ACKNOWLEDGMENT_ID: z
      .string()
      .min(1)
      .default("cmvhnbe6k07hh0kz9qpod13y4"),
    LOOPS_YEARLY_RENEWAL_ID: z
      .string()
      .min(1)
      .default("cmvhncczm07g80jx1mi4o64lm"),
    SLACK_ALERT_ANARLOG_WEBHOOK_URL: z.url().optional(),
    SLACK_ALERT_CHAR_WEBHOOK_URL: z.url().optional(),
  },
  runtimeEnv: Bun.env,
  emptyStringAsUndefined: true,
  skipValidation: Bun.env.CI === "true",
});
