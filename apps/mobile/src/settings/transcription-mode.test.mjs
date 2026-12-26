import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { presetProviderModels } from "./provider-model-catalog.ts";
import { defaultProviderConfig, providersFor } from "./providers-model.ts";
import {
  batchTranscriptionModel,
  supportsLiveTranscription,
} from "./transcription-mode.ts";

const LIVE_ONLY_PROVIDERS = new Set([
  "anarlog",
  "deepgram",
  "dashscope",
  "cartesia",
  "cloudflare_workers_ai",
  "xai",
  "nari",
  "wisprflow",
  "meta",
  "inworld",
  "gradium",
  "modulate",
  "alebex",
]);

const BATCH_ONLY_PROVIDERS = new Set([
  "apple_speech",
  "openrouter",
  "zai",
  "siliconflow",
  "google_cloud",
  "aws_transcribe",
  "azure_speech",
  "speechmatics",
  "groq",
  "scaleway",
  "revai",
  "together",
  "pyannote",
  "cohere",
  "aquavoice",
  "fishaudio",
  "amazon_bedrock",
  "litellm",
  "custom",
]);

const MIXED_LIVE_MODELS = {
  assemblyai: new Set([
    "assemblyai-stt-3-7-realtime",
    "universal-3-6-pro-realtime",
    "universal-3-5-pro-realtime",
  ]),
  openai: new Set(["gpt-live-transcribe"]),
  google_generative_ai: new Set([
    "gemini-3.5-transcribe-live",
    "gemini-transcribe-live-1",
  ]),
  elevenlabs: new Set(["scribe_v3_live", "scribe_v2_realtime"]),
  soniox: new Set(["stt-rt-v6"]),
  mistral: new Set([
    "voxtral-mini-transcribe-realtime-3-0",
    "voxtral-mini-transcribe-realtime-2602",
  ]),
  gladia: new Set(["solaria-1"]),
  smallestai: new Set(["pulse"]),
};

function desktopAfterRecordingProviders() {
  const source = readFileSync(
    new URL(
      "../../../desktop/src/product/provider_catalog.rs",
      import.meta.url,
    ),
    "utf8",
  );
  const start = source.indexOf("pub const STT: &[ProviderInfo] = &[");
  const end = source.indexOf("\n];", start);
  const block = source.slice(start, end);
  return Array.from(block.matchAll(/ProviderInfo\s*\{([\s\S]*?)\},/g))
    .filter(([, body]) => body.includes('badge: Some("After recording")'))
    .map(([, body]) => body.match(/id:\s*"([^"]+)"/)[1]);
}

test("mobile model modes classify every preset remote model consistently with desktop", () => {
  const afterRecording = new Set(desktopAfterRecordingProviders());
  assert.ok(afterRecording.size > 0);
  for (const id of afterRecording) {
    assert.ok(
      BATCH_ONLY_PROVIDERS.has(id),
      `desktop batch-only provider ${id} should be batch-only on mobile`,
    );
  }

  assert.equal(supportsLiveTranscription("anarlog", "cloud"), true);
  for (const { id } of providersFor("stt")) {
    const isLiveOnly = LIVE_ONLY_PROVIDERS.has(id);
    const isBatchOnly = BATCH_ONLY_PROVIDERS.has(id);
    const mixedLive = MIXED_LIVE_MODELS[id];
    assert.ok(
      isLiveOnly || isBatchOnly || mixedLive,
      `unclassified STT provider ${id}`,
    );
    for (const model of presetProviderModels("stt", id) ?? []) {
      const expectedLive = isLiveOnly
        ? true
        : isBatchOnly
          ? false
          : mixedLive.has(model);
      assert.equal(
        supportsLiveTranscription(id, model),
        expectedLive,
        `${id}/${model}`,
      );
    }
  }
  assert.equal(supportsLiveTranscription("soniox", "stt-async-v6"), false);
  assert.equal(supportsLiveTranscription("soniox", "stt-async-v5"), false);
  assert.equal(
    supportsLiveTranscription("mistral", "voxtral-small-transcribe-3"),
    false,
  );
  assert.equal(
    supportsLiveTranscription("mistral", "voxtral-mini-transcribe-latest"),
    false,
  );
  assert.equal(
    supportsLiveTranscription("openai", "gpt-4o-mini-transcribe-2025-12-15"),
    false,
  );
  assert.equal(supportsLiveTranscription("custom", "whisper-1"), false);
  assert.equal(supportsLiveTranscription("assemblyai", ""), false);
});

test("a saved recording uses the corresponding batch model after live failure", () => {
  for (const [provider, live, batch] of [
    ["assemblyai", "assemblyai-stt-3-7-realtime", "assemblyai-stt-3-7"],
    ["assemblyai", "universal-3-5-pro-realtime", "universal-3-5-pro"],
    ["assemblyai", "universal-3-6-pro-realtime", "universal-3-5-pro"],
    ["openai", "gpt-live-transcribe", "gpt-transcribe"],
    ["deepgram", "flux-general-en", "nova-3-general"],
    ["soniox", "stt-rt-v6", "stt-async-v6"],
    ["soniox", "stt-rt-v5", "stt-async-v5"],
    ["soniox", "my-custom-model", "my-custom-model"],
    [
      "google_generative_ai",
      "gemini-3.5-transcribe-live",
      "gemini-3.5-transcribe",
    ],
    ["elevenlabs", "scribe_v3_live", "scribe_v3"],
    ["elevenlabs", "scribe_v2_realtime", "scribe_v2"],
    [
      "mistral",
      "voxtral-mini-transcribe-realtime-3-0",
      "voxtral-mini-transcribe-3-0",
    ],
    ["mistral", "voxtral-mini-transcribe-realtime-2602", "voxtral-mini-2602"],
    ["custom", "own-model", "own-model"],
    ["wisprflow", "flow", "flow"],
    ["dashscope", "qwen3-asr-flash-realtime", null],
    ["nari", "qwen3-asr-fast", null],
    ["nari", "qwen3-asr", null],
  ])
    assert.equal(batchTranscriptionModel(provider, live), batch);
});

test("new Soniox setups start live while saved batch models remain supported", () => {
  const config = defaultProviderConfig("stt", "soniox");
  assert.ok(presetProviderModels("stt", "soniox").includes(config.model));
  assert.equal(supportsLiveTranscription(config.provider, config.model), true);
  assert.equal(
    batchTranscriptionModel(config.provider, config.model),
    "stt-async-v6",
  );
  assert.equal(
    batchTranscriptionModel("soniox", "stt-async-v6"),
    "stt-async-v6",
  );
});

test("Gemini Transcribe 1 offers selectable live and batch models without dropping the previous generation", () => {
  const models = presetProviderModels("stt", "google_generative_ai");
  for (const [live, batch] of [
    ["gemini-transcribe-live-1", "gemini-transcribe-1"],
    ["gemini-3.5-transcribe-live", "gemini-3.5-transcribe"],
  ]) {
    assert.ok(models.includes(live));
    assert.ok(models.includes(batch));
    assert.equal(supportsLiveTranscription("google_generative_ai", live), true);
    assert.equal(
      supportsLiveTranscription("google_generative_ai", batch),
      false,
    );
    assert.equal(batchTranscriptionModel("google_generative_ai", live), batch);
  }
});
