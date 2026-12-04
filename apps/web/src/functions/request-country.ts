import { createServerFn } from "@tanstack/react-start";
import {
  getRequestHeaders,
  setResponseHeader,
} from "@tanstack/react-start/server";

// The sign-in request's country from Vercel's geo header, handed to the desktop app so it can
// tell whether to ask an EU user where meetings are processed. Nothing stores it.
export const fetchRequestCountry = createServerFn({ method: "GET" }).handler(
  () => {
    setResponseHeader("Cache-Control", "private, no-store");
    const country = getRequestHeaders()
      .get("x-vercel-ip-country")
      ?.toUpperCase();
    return country && /^[A-Z]{2}$/.test(country) ? country : null;
  },
);
