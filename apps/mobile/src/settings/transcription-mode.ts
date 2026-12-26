export function supportsLiveTranscription(provider: string, model: string) {
  if (!model) return false;
  switch (provider) {
    case "anarlog":
      return true;
    case "deepgram":
    case "cloudflare_workers_ai":
    case "cartesia":
    case "dashscope":
    case "nari":
    case "inworld":
    case "gradium":
    case "modulate":
    case "alebex":
    case "xai":
    case "meta":
    case "wisprflow":
      return true;
    case "assemblyai":
      return ![
        "universal-3-pro",
        "universal-3-5-pro",
        "assemblyai-stt-3-7",
      ].includes(model);
    case "openai":
      return model === "gpt-live-transcribe";
    case "google_generative_ai":
      return model.includes("transcribe-live");
    case "elevenlabs":
      return !["scribe_v1", "scribe_v2", "scribe_v3"].includes(model);
    case "soniox":
      return !["stt-async-v6", "stt-async-v5", "stt-async-v4"].includes(model);
    case "mistral":
      return ![
        "voxtral-mini-transcribe-3-0",
        "voxtral-small-transcribe-3-0",
        "voxtral-mini-transcribe-3",
        "voxtral-small-transcribe-3",
        "voxtral-mini-transcribe-latest",
        "voxtral-small-transcribe-latest",
        "voxtral-mini-2602",
        "voxtral-mini-latest",
      ].includes(model);
    case "gladia":
      return model !== "solaria-3";
    case "smallestai":
      return model !== "pulse-pro";
    default:
      return false;
  }
}

export function batchTranscriptionModel(provider: string, model: string) {
  if (
    ["dashscope", "nari", "inworld", "gradium", "modulate", "alebex"].includes(
      provider,
    )
  )
    return null;
  if (provider === "openai" && model === "gpt-live-transcribe")
    return "gpt-transcribe";
  if (provider === "deepgram" && model.startsWith("flux-"))
    return "nova-3-general";
  if (provider === "assemblyai" && model === "assemblyai-stt-3-7-realtime")
    return "assemblyai-stt-3-7";
  if (
    provider === "assemblyai" &&
    [
      "u3-rt-pro",
      "universal-3-5-pro-realtime",
      "universal-3-6-pro-realtime",
    ].includes(model)
  )
    return "universal-3-5-pro";
  if (provider === "google_generative_ai" && model.includes("transcribe-live"))
    return model.replace("transcribe-live", "transcribe");
  if (provider === "elevenlabs" && model === "scribe_v3_live")
    return "scribe_v3";
  if (provider === "elevenlabs" && model === "scribe_v2_realtime")
    return "scribe_v2";
  if (
    provider === "mistral" &&
    model === "voxtral-mini-transcribe-realtime-3-0"
  )
    return "voxtral-mini-transcribe-3-0";
  if (
    provider === "mistral" &&
    model === "voxtral-mini-transcribe-realtime-2602"
  )
    return "voxtral-mini-2602";
  if (provider === "soniox" && /^stt-(?:rt-)?v[4-6]$/.test(model))
    return model.replace(/^stt-(?:rt-)?/, "stt-async-");
  return model;
}

export function maxRecordingSeconds(provider: string, model: string) {
  return provider === "google_generative_ai" &&
    model.replace(/^models\//, "") === "gemini-transcribe-1"
    ? 15 * 60
    : null;
}
