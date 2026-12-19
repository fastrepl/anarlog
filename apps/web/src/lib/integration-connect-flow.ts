import { useRef, useState } from "react";

import { useMountEffect } from "../hooks/useMountEffect.ts";

export type ConnectFlowState =
  | { status: "idle" }
  | { status: "connecting"; release: () => void }
  | { status: "success" }
  | { status: "error"; message: string };

export type ConnectFlowEvent =
  | { type: "start"; release: () => void }
  | { type: "cancel" }
  | { type: "succeed" }
  | { type: "fail"; message: string }
  | { type: "reset" };

export function nextConnectFlow(
  state: ConnectFlowState,
  event: ConnectFlowEvent,
): ConnectFlowState {
  if (event.type === "start") {
    return state.status === "idle" || state.status === "error"
      ? { status: "connecting", release: event.release }
      : state;
  }
  if (event.type === "reset") {
    return state.status === "error" ? { status: "idle" } : state;
  }
  if (state.status !== "connecting") return state;
  if (event.type === "cancel") return { status: "idle" };
  if (event.type === "succeed") return { status: "success" };
  return { status: "error", message: event.message };
}

export function useConnectFlow() {
  const [flow, setFlow] = useState<ConnectFlowState>({ status: "idle" });
  const flowRef = useRef(flow);

  const send = (event: ConnectFlowEvent) => {
    const previous = flowRef.current;
    flowRef.current = nextConnectFlow(previous, event);
    if (flowRef.current === previous) return false;
    if (previous.status === "connecting") previous.release();
    setFlow(flowRef.current);
    return true;
  };

  useMountEffect(() => () => {
    send({ type: "cancel" });
  });

  return [flow, send] as const;
}
