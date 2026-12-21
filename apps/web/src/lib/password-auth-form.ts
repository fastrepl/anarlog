export type PasswordAuthState = {
  mode: "signIn" | "signUp";
  captcha: { token?: string; key: number };
  phase:
    | { status: "editing" }
    | { status: "submitting"; captchaToken?: string }
    | { status: "submitted" }
    | { status: "error"; message: string };
};

export type PasswordAuthEvent =
  | { type: "captcha"; token: string | undefined }
  | { type: "toggle" }
  | { type: "submit"; password: string; confirmPassword: string }
  | { type: "settle"; phase: PasswordAuthState["phase"] };

export const initialPasswordAuth: PasswordAuthState = {
  mode: "signIn",
  captcha: { key: 0 },
  phase: { status: "editing" },
};

export function nextPasswordAuth(
  state: PasswordAuthState,
  event: PasswordAuthEvent,
): PasswordAuthState {
  if (event.type === "captcha") {
    return { ...state, captcha: { ...state.captcha, token: event.token } };
  }
  if (event.type === "toggle") {
    return {
      ...state,
      mode: state.mode === "signUp" ? "signIn" : "signUp",
      phase:
        state.phase.status === "error" ? { status: "editing" } : state.phase,
    };
  }
  if (event.type === "settle") {
    return state.phase.status === "submitting"
      ? { ...state, phase: event.phase }
      : state;
  }
  if (state.phase.status === "submitting") return state;
  const message =
    state.mode === "signIn"
      ? undefined
      : event.password !== event.confirmPassword
        ? "Passwords do not match"
        : event.password.length < 6
          ? "Password must be at least 6 characters"
          : undefined;
  return message
    ? { ...state, phase: { status: "error", message } }
    : {
        ...state,
        captcha: { key: state.captcha.key + 1 },
        phase: { status: "submitting", captchaToken: state.captcha.token },
      };
}

export function submitPasswordAuth(
  state: PasswordAuthState,
  event: Extract<PasswordAuthEvent, { type: "submit" }>,
  effects: { invalid: () => void; request: (captchaToken?: string) => void },
): PasswordAuthState {
  const next = nextPasswordAuth(state, event);
  if (next === state) return state;
  if (next.phase.status === "error") effects.invalid();
  if (next.phase.status === "submitting")
    effects.request(next.phase.captchaToken);
  return next;
}
