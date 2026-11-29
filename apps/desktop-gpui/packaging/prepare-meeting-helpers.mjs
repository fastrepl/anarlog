// Qualification packaging for the native meeting helpers (macOS direct distribution only).
//
//   DESKTOP_CONF_PATH=packaging/config/desktop.conf.stable.json node apps/desktop-gpui/packaging/prepare-meeting-helpers.mjs
//   python3 apps/desktop-gpui/packaging/bundle.py bundle ... --meeting-helpers target/meeting-helpers
//
// The App Store build never uses this and bundles none of these helpers.
// Tracked channel config files are never mutated; prepared outputs are written cleanly to
// `target/meeting-helpers/` (or `MEETING_HELPERS_OUT`).
//
// Channel selection: DESKTOP_CONF_PATH (relative to apps/desktop-gpui or repo root) or
//   ANARLOG_CHANNEL / CHANNEL (`stable`, `nightly`, `staging`, `dev`).
// Optional: TARGET_TRIPLE / TAURI_ENV_TARGET_TRIPLE (defaults to host arch).
// Extension: ANARLOG_BROWSER_MEETING_EXTENSION_KEY, the channel's public key (base64 DER
//   SubjectPublicKeyInfo, Chrome's manifest `key`), pins the extension id. When
//   ANARLOG_BROWSER_MEETING_EXTENSION_ID is also set, the key must produce that id.
// Camera (all or none): APPLE_TEAM_ID, DEVELOPER_ID_APPLICATION, ANARLOG_CAMERA_APP_PROFILE,
//   ANARLOG_CAMERA_EXTENSION_PROFILE, ANARLOG_CAMERA_VERSION ("<short>/<build>").
import { execFileSync } from "node:child_process";
import { createHash, createPublicKey } from "node:crypto";
import {
  cpSync,
  existsSync,
  mkdirSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const packagingDir = path.dirname(fileURLToPath(import.meta.url));
const gpuiDir = path.dirname(packagingDir);
const root = path.resolve(gpuiDir, "../..");
const configDir = path.join(packagingDir, "config");

export const HELPER_BIN = "anarlog-meeting-capture";
export const APP_STORE_IDENTIFIER = "com.hyprnote.desktop";
// Must match `host_name` in crates/transcription-core/src/browser_meeting/host.rs.
const CHANNELS = {
  "com.hyprnote.stable": { host: "so.anarlog.browser_meeting", icon: "stable" },
  "com.hyprnote.nightly": {
    host: "so.anarlog.nightly.browser_meeting",
    icon: "staging",
  },
  "com.hyprnote.staging": {
    host: "so.anarlog.staging.browser_meeting",
    icon: "staging",
  },
  "com.hyprnote.dev": { host: "so.anarlog.dev.browser_meeting", icon: "dev" },
};
export const CAMERA_INPUTS = [
  "APPLE_TEAM_ID",
  "DEVELOPER_ID_APPLICATION",
  "ANARLOG_CAMERA_APP_PROFILE",
  "ANARLOG_CAMERA_EXTENSION_PROFILE",
  "ANARLOG_CAMERA_VERSION",
];

export function channelFor(identifier) {
  if (identifier === APP_STORE_IDENTIFIER) {
    throw new Error(
      "the App Store build bundles no meeting helpers; use a direct-distribution channel config",
    );
  }
  const channel = CHANNELS[identifier];
  if (!channel) {
    throw new Error(`no meeting-helper channel for identifier "${identifier}"`);
  }
  return channel;
}

export function resolveChannelConfigPath(env) {
  const explicit = env.DESKTOP_CONF_PATH ?? env.TAURI_CONF_PATH;
  if (explicit) {
    if (path.isAbsolute(explicit)) {
      return explicit;
    }
    const fromGpui = path.resolve(gpuiDir, explicit);
    if (existsSync(fromGpui)) {
      return fromGpui;
    }
    return path.resolve(root, explicit);
  }
  const channel = env.ANARLOG_CHANNEL ?? env.CHANNEL;
  if (channel) {
    return path.join(
      configDir,
      channel === "dev" ? "desktop.conf.json" : `desktop.conf.${channel}.json`,
    );
  }
  throw new Error("DESKTOP_CONF_PATH or ANARLOG_CHANNEL is required");
}

/**
 * Chrome's id for an extension whose manifest `key` is `key`: the first 128 bits of the SHA-256 of
 * the DER public key, one letter a-p per hex digit. Only a base64 RSA SubjectPublicKeyInfo is
 * accepted, so a private key can never end up in the bundled manifest.
 */
export function extensionIdFromKey(key) {
  const der = Buffer.from(key.trim(), "base64");
  if (!/^[A-Za-z0-9+/]+={0,2}$/.test(key.trim()) || der.length === 0) {
    throw new Error(
      "ANARLOG_BROWSER_MEETING_EXTENSION_KEY must be base64 DER, without PEM headers",
    );
  }
  let publicKey;
  try {
    publicKey = createPublicKey({ key: der, format: "der", type: "spki" });
  } catch {
    throw new Error(
      "ANARLOG_BROWSER_MEETING_EXTENSION_KEY is not an RSA public key (SubjectPublicKeyInfo); never pass the private key",
    );
  }
  if (publicKey.asymmetricKeyType !== "rsa") {
    throw new Error("ANARLOG_BROWSER_MEETING_EXTENSION_KEY must be an RSA key");
  }
  // OpenSSL accepts trailing bytes after a valid key. Never copy those bytes into the manifest.
  if (!publicKey.export({ format: "der", type: "spki" }).equals(der)) {
    throw new Error(
      "ANARLOG_BROWSER_MEETING_EXTENSION_KEY must contain only the DER public key",
    );
  }
  return [...createHash("sha256").update(der).digest("hex").slice(0, 32)]
    .map((digit) => String.fromCharCode(97 + parseInt(digit, 16)))
    .join("");
}

/** The extension key and id, checked against each other; null when no key is given. */
export function pinnedExtension(env) {
  const key = env.ANARLOG_BROWSER_MEETING_EXTENSION_KEY;
  const expected = env.ANARLOG_BROWSER_MEETING_EXTENSION_ID;
  if (!key) {
    if (expected) {
      throw new Error(
        "ANARLOG_BROWSER_MEETING_EXTENSION_ID needs ANARLOG_BROWSER_MEETING_EXTENSION_KEY to pin it",
      );
    }
    return null;
  }
  const id = extensionIdFromKey(key);
  if (expected && expected !== id) {
    throw new Error(
      `ANARLOG_BROWSER_MEETING_EXTENSION_KEY gives extension id ${id}, not ${expected}`,
    );
  }
  return { key: key.trim(), id };
}

export function writeNativeHostConfig(extensionDir, channel, extension) {
  const file = path.join(extensionDir, "native-host.json");
  if (!extension) {
    rmSync(file, { force: true });
    return;
  }
  writeFileSync(
    file,
    `${JSON.stringify({ version: 1, extensionId: extension.id, nativeHost: channel.host }, null, 2)}\n`,
  );
}

/** The camera's signing inputs, checked before anything builds; missing names when incomplete. */
export function cameraSigning(env) {
  const missing = CAMERA_INPUTS.filter((name) => !env[name]);
  if (missing.length > 0) {
    return { missing };
  }
  const team = env.APPLE_TEAM_ID;
  if (!/^[A-Z0-9]{10}$/.test(team)) {
    throw new Error(`APPLE_TEAM_ID must be a 10-character team ID`);
  }
  const identity = env.DEVELOPER_ID_APPLICATION;
  const named = /^Developer ID Application: .+ \(([A-Z0-9]{10})\)$/.exec(
    identity,
  );
  if (named ? named[1] !== team : !/^[0-9A-F]{40}$/i.test(identity)) {
    throw new Error(
      `DEVELOPER_ID_APPLICATION must be a "Developer ID Application: … (${team})" identity or its SHA-1`,
    );
  }
  for (const name of [
    "ANARLOG_CAMERA_APP_PROFILE",
    "ANARLOG_CAMERA_EXTENSION_PROFILE",
  ]) {
    const file = env[name];
    if (
      !file.endsWith(".provisionprofile") ||
      !existsSync(file) ||
      !statSync(file).isFile()
    ) {
      throw new Error(
        `${name} must name a Developer ID .provisionprofile file`,
      );
    }
  }
  // sysextd replaces an installed extension only when this changes, so a fallback is never used.
  if (!/^\d+\.\d+\.\d+\/\d+(\.\d+){0,2}$/.test(env.ANARLOG_CAMERA_VERSION)) {
    throw new Error(
      'ANARLOG_CAMERA_VERSION must be "<major.minor.patch>/<numeric build>"',
    );
  }
  return {
    missing: [],
    args: [
      "--team-id",
      team,
      "--identity",
      identity,
      "--app-profile",
      env.ANARLOG_CAMERA_APP_PROFILE,
      "--extension-profile",
      env.ANARLOG_CAMERA_EXTENSION_PROFILE,
      "--version",
      env.ANARLOG_CAMERA_VERSION,
    ],
  };
}

function readJson(file) {
  return JSON.parse(readFileSync(file, "utf8"));
}

function main(env) {
  if (process.platform !== "darwin") {
    throw new Error("macOS only");
  }
  const channelConfigPath = resolveChannelConfigPath(env);
  const channelConfig = readJson(channelConfigPath);
  const identifier =
    channelConfig.identifier ??
    readJson(path.join(configDir, "desktop.conf.json")).identifier;
  const channel = channelFor(identifier);
  const extension = pinnedExtension(env);
  const camera = cameraSigning(env);

  const triple =
    env.TARGET_TRIPLE ??
    env.TAURI_ENV_TARGET_TRIPLE ??
    (process.arch === "arm64" ? "aarch64-apple-darwin" : "x86_64-apple-darwin");
  const arch = triple.startsWith("aarch64") ? "arm64" : "x86_64";
  const out = env.MEETING_HELPERS_OUT
    ? path.resolve(env.MEETING_HELPERS_OUT)
    : path.join(root, "target", "meeting-helpers");

  rmSync(out, { recursive: true, force: true });
  mkdirSync(out, { recursive: true });

  // 1. Meeting capture helper staged cleanly into `out/anarlog-meeting-capture`.
  const capture = path.join(root, "tools", "meeting-capture");
  const swiftBuild = [
    "build",
    "-c",
    "release",
    "--arch",
    arch,
    "--package-path",
    capture,
  ];
  execFileSync("swift", [...swiftBuild, "--product", HELPER_BIN], {
    stdio: "inherit",
  });
  const built = execFileSync("swift", [...swiftBuild, "--show-bin-path"])
    .toString()
    .trim();
  cpSync(path.join(built, HELPER_BIN), path.join(out, HELPER_BIN));

  // 2. Meet extension with this channel's native host name and, when given, its pinned key.
  const extensionDir = path.join(out, "browser-meeting-extension");
  cpSync(
    path.join(root, "browser-meeting-extension", "extension"),
    extensionDir,
    { recursive: true },
  );
  writeFileSync(
    path.join(extensionDir, "config.js"),
    `globalThis.AnarlogMeetingConfig = { nativeHost: ${JSON.stringify(channel.host)} };\n`,
  );
  if (extension) {
    const manifestPath = path.join(extensionDir, "manifest.json");
    writeFileSync(
      manifestPath,
      `${JSON.stringify({ ...readJson(manifestPath), key: extension.key }, null, 2)}\n`,
    );
    console.log(`[meeting-helpers] extension id ${extension.id}`);
  }
  writeNativeHostConfig(extensionDir, channel, extension);

  // 3. Anarlog Camera, nested in Contents/Helpers with its own signature and profiles.
  if (camera.missing.length === 0) {
    const icon = path.join(packagingDir, "icons", channel.icon, "icon.icns");
    execFileSync(
      process.execPath,
      [
        path.join(root, "tools", "camera-watermark", "scripts", "bundle.mjs"),
        ...camera.args,
        "--host-bundle-id",
        identifier,
        ...(existsSync(icon) ? ["--icon", icon] : []),
        "--out",
        out,
      ],
      { stdio: "inherit" },
    );
  }

  const unpinned = extension
    ? []
    : ["ANARLOG_BROWSER_MEETING_EXTENSION_KEY (extension id not pinned)"];
  for (const input of unpinned) {
    console.warn(`[meeting-helpers] missing ${input}`);
  }
  if (camera.missing.length > 0) {
    // An unsigned camera cannot activate; report it rather than bundling one that looks ready.
    console.error(
      `[meeting-helpers] camera not bundled, missing: ${camera.missing.join(", ")}`,
    );
    process.exit(2);
  }
  console.log(`[meeting-helpers] ready in ${out}`);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  try {
    main(process.env);
  } catch (error) {
    console.error(`[meeting-helpers] ${error.message}`);
    process.exit(1);
  }
}
