import { createServerFn } from "@tanstack/react-start";
import {
  getRequestHeaders,
  setResponseHeader,
} from "@tanstack/react-start/server";

export const fetchRequestCountry = createServerFn({ method: "GET" }).handler(
  () => {
    setResponseHeader("Cache-Control", "private, no-store");
    const country = getRequestHeaders()
      .get("x-vercel-ip-country")
      ?.toUpperCase();
    return country && /^[A-Z]{2}$/.test(country) ? country : null;
  },
);
