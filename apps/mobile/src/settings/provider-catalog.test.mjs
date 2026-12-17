import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  modelOptions,
  presetProviderModels,
} from "./provider-model-catalog.ts";
import {
  isBuiltInProvider,
  isSubscriptionProvider,
  providersFor,
} from "./providers-model.ts";

const scalewayBase = readFileSync(
  new URL(
    "../../../../crates/owhisper-client/src/adapter/scaleway/mod.rs",
    import.meta.url,
  ),
  "utf8",
).match(/pub const API_BASE: &'static str = ("[^"]+");/);
assert.ok(scalewayBase, "missing Scaleway API_BASE");

const desktopCatalogSource = readFileSync(
  new URL(
    "../../../desktop-gpui/src/product/provider_catalog.rs",
    import.meta.url,
  ),
  "utf8",
).replaceAll("owhisper_client::ScalewayAdapter::API_BASE", scalewayBase[1]);

function desktopSttModels() {
  const start = desktopCatalogSource.indexOf("pub fn stt_models(");
  assert.notEqual(start, -1);
  const end = desktopCatalogSource.indexOf("\n}", start);
  assert.notEqual(end, -1);
  const block = desktopCatalogSource.slice(start, end);
  const modelsByProvider = new Map();
  for (const match of block.matchAll(/"([^"]+)"\s*=>\s*&\[([\s\S]*?)\],/g)) {
    const [, id, rawModels] = match;
    modelsByProvider.set(
      id,
      Array.from(rawModels.matchAll(/"([^"]+)"/g), (entry) => entry[1]),
    );
  }
  return modelsByProvider;
}

function desktopProviders(kind) {
  const constName = kind.toUpperCase();
  const start = desktopCatalogSource.indexOf(
    `pub const ${constName}: &[ProviderInfo] = &[`,
  );
  assert.notEqual(start, -1);
  const end = desktopCatalogSource.indexOf("\n];", start);
  assert.notEqual(end, -1);
  const block = desktopCatalogSource.slice(start, end);
  const sttModels = kind === "stt" ? desktopSttModels() : new Map();

  const providers = Array.from(
    block.matchAll(/ProviderInfo\s*\{([\s\S]*?)\},/g),
    ([, body]) => {
      const str = (field) => {
        const match = body.match(new RegExp(`${field}:\\s*"([^"]*)"`));
        assert.ok(match, `missing ${field}`);
        return match[1];
      };
      const bool = (field) => {
        const match = body.match(new RegExp(`${field}:\\s*(true|false)`));
        assert.ok(match, `missing ${field}`);
        return match[1] === "true";
      };
      const id = str("id");
      return {
        id,
        name: str("name"),
        baseUrl: str("base_url"),
        needsApiKey: bool("needs_api_key"),
        subscription: bool("subscription"),
        builtIn: bool("built_in"),
        models: sttModels.get(id) ?? [],
      };
    },
  );
  assert.ok(providers.length > 0);
  return providers.filter(
    (provider) =>
      provider.id === "custom" ||
      (provider.needsApiKey &&
        provider.id !== "zoom_scribe" &&
        !provider.subscription &&
        !provider.builtIn &&
        !provider.baseUrl.startsWith("http://")),
  );
}

test("transcription choices include desktop's live and post-recording models", () => {
  for (const provider of desktopProviders("stt")) {
    assert.deepEqual(
      presetProviderModels("stt", provider.id),
      provider.models,
      provider.id,
    );
  }
});

test("model options retain a saved or manually entered ID without duplicates or empty options", () => {
  assert.deepEqual(modelOptions(["known", "known"], "custom-model"), [
    "known",
    "custom-model",
  ]);
  assert.deepEqual(modelOptions(["known"], "known"), ["known"]);
  assert.deepEqual(modelOptions([], ""), []);
  assert.deepEqual(modelOptions([], "manual"), ["manual"]);
});

test("mobile catalogs include the desktop's remote API-key providers supported by mobile recording", () => {
  for (const kind of ["stt", "llm"]) {
    const desktop = desktopProviders(kind);
    const mobile = providersFor(kind).filter(
      (provider) =>
        !isBuiltInProvider(provider.id) && !isSubscriptionProvider(provider.id),
    );
    assert.deepEqual(
      mobile.map((provider) => provider.id).sort(),
      desktop.map((provider) => provider.id).sort(),
    );
    for (const provider of desktop) {
      const match = mobile.find((entry) => entry.id === provider.id);
      assert.equal(match.name, provider.name);
      assert.equal(match.baseUrl, provider.baseUrl);
    }
  }
});
