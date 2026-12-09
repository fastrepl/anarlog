#!/usr/bin/env python3
"""Bundle a prebuilt GPUI binary with native macOS/Linux/Windows packagers, and verify the result.

Reads GPUI-owned configs from `apps/desktop-gpui/packaging/config/desktop.conf*.json` and assets
from `apps/desktop-gpui/packaging/`. No `@tauri-apps/cli` or `apps/desktop` build is invoked.

  APP_VERSION=1.5.0 cargo build --locked --release
  bundle.py bundle --channel staging --target aarch64-apple-darwin \
      --binary target/release/desktop-gpui --version 1.5.0
  bundle.py verify --channel staging --target aarch64-apple-darwin \
      --version 1.5.0 <out>/aarch64-apple-darwin/release/bundle
"""

import argparse
import glob
import json
import os
import platform
import plistlib
import re
import shlex
import shutil
import stat
import struct
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

PACKAGING = Path(__file__).resolve().parent
CONFIG_DIR = PACKAGING / "config"
REPO = PACKAGING.parents[2]
MEETING_HELPERS_DIR = REPO / "target/meeting-helpers"

APP_STORE_IDENTIFIER = "com.hyprnote.desktop"
MEETING_CAPTURE_BIN = "anarlog-meeting-capture"
MEETING_CAPTURE_LEGACY_BIN = "binaries/anarlog-meeting-capture"
MEETING_EXTENSION_RESOURCE = "browser-meeting-extension"
MEETING_EXTENSION_CONFIG = "browser-meeting-extension/native-host.json"
CAMERA_HELPER_SRC = "Anarlog Camera.app"
CAMERA_HELPER_DEST = "Helpers/Anarlog Camera.app"
CAMERA_HELPER_EXECUTABLE = "Contents/MacOS/anarlog-camera"

# Must match `host_name` in crates/transcription-core/src/browser_meeting/host.rs.
MEETING_NATIVE_HOSTS = {
    "com.hyprnote.stable": "so.anarlog.browser_meeting",
    "com.hyprnote.nightly": "so.anarlog.nightly.browser_meeting",
    "com.hyprnote.staging": "so.anarlog.staging.browser_meeting",
    "com.hyprnote.dev": "so.anarlog.dev.browser_meeting",
}

# Sidecars staged per platform (`<path>-<target><exe>` -> `<file name>` beside the main binary).
EXTERNAL_BIN = {
    "macos": [
        "binaries/char-chrome-native-host",
        "resources/cli/anarlog-cli",
    ],
    "linux": [
        "binaries/char-chrome-native-host",
        "resources/cli/anarlog-cli",
    ],
    "windows": [
        "resources/cli/anarlog-cli",
    ],
}

PE_SUBSYSTEM_WINDOWS_GUI = 2

# Files the Tauri-built 1.4.x installer put in the install directory that GPUI no longer ships.
TAURI_NSIS_LEFTOVER_FILES = ["CabinSketch-Regular.ttf", "CabinSketch-OFL.txt"]

VERIFIED_BUNDLES = {
    "macos": ["app", "dmg"],
    "linux": ["deb", "appimage"],
    "windows": ["nsis"],
}

# Developer ID designated requirement (see `codesign -d -r-` on a release).
DESIGNATED_REQUIREMENT = (
    'identifier "{identifier}" and anchor apple generic and '
    "certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */ and "
    "certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */ and "
    'certificate leaf[subject.OU] = "{team}"'
)

BUNDLE_TYPE_PREFIX = b"__TAURI_BUNDLE_TYPE_VAR_"
BUNDLE_TYPE_CODES = {
    "deb": b"DEB",
    "appimage": b"APP",
    "nsis": b"NSS",
    "msi": b"MSI",
}

MACHO_CPU = {"aarch64": 0x0100000C, "x86_64": 0x01000007}
HOST_ARCH = {
    "x86_64": "x86_64",
    "amd64": "x86_64",
    "aarch64": "aarch64",
    "arm64": "aarch64",
}

# Shared libraries that must always come from the host OS inside Linux AppImages (glibc, loader,
# GPU/GL/EGL/Vulkan/X11/Wayland/PipeWire/ALSA/fontconfig/FreeType), matching AppImage's excludelist
# plus scripts/repack-linux-appimage.mjs.
LINUX_APPIMAGE_EXCLUDED_LIB_PATTERNS = [
    re.compile(pattern)
    for pattern in [
        r"^ld-linux.*\.so(?:\..*)?$",
        r"^libc\.so(?:\..*)?$",
        r"^libm\.so(?:\..*)?$",
        r"^libdl\.so(?:\..*)?$",
        r"^librt\.so(?:\..*)?$",
        r"^libpthread\.so(?:\..*)?$",
        r"^libresolv\.so(?:\..*)?$",
        r"^libutil\.so(?:\..*)?$",
        r"^libnss_.*\.so(?:\..*)?$",
        r"^libanl\.so(?:\..*)?$",
        r"^libBrokenLocale\.so(?:\..*)?$",
        r"^libgcc_s\.so(?:\..*)?$",
        r"^libstdc\+\+\.so(?:\..*)?$",
        r"^libz\.so(?:\..*)?$",
        r"^libexpat\.so(?:\..*)?$",
        r"^libuuid\.so(?:\..*)?$",
        r"^libgpg-error\.so(?:\..*)?$",
        r"^libcom_err\.so(?:\..*)?$",
        r"^libsystemd\.so(?:\..*)?$",
        r"^libudev\.so(?:\..*)?$",
        r"^libcap\.so(?:\..*)?$",
        r"^libgmp\.so(?:\..*)?$",
        r"^libGL\.so(?:\..*)?$",
        r"^libGLX\.so(?:\..*)?$",
        r"^libGLdispatch\.so(?:\..*)?$",
        r"^libEGL\.so(?:\..*)?$",
        r"^libOpenGL\.so(?:\..*)?$",
        r"^libGLESv2\.so(?:\..*)?$",
        r"^libvulkan\.so(?:\..*)?$",
        r"^libdrm\.so(?:\..*)?$",
        r"^libgbm\.so(?:\..*)?$",
        r"^libglapi\.so(?:\..*)?$",
        r"^libX11\.so(?:\..*)?$",
        r"^libX11-xcb\.so(?:\..*)?$",
        r"^libxcb\.so(?:\..*)?$",
        r"^libICE\.so(?:\..*)?$",
        r"^libSM\.so(?:\..*)?$",
        r"^libasound\.so(?:\..*)?$",
        r"^libfontconfig\.so(?:\..*)?$",
        r"^libfreetype\.so(?:\..*)?$",
        r"^libfribidi\.so(?:\..*)?$",
        r"^libharfbuzz\.so(?:\..*)?$",
        r"^libwayland-.*\.so(?:\..*)?$",
        r"^libpipewire-.*\.so(?:\..*)?$",
        r"^libspa-.*\.so(?:\..*)?$",
    ]
]

APPIMAGETOOL_URLS = {
    "x86_64": "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage",
    "aarch64": "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-aarch64.AppImage",
}


def platform_of(target):
    if target.endswith("-apple-darwin"):
        return "macos"
    if "-linux-" in target:
        return "linux"
    if "-windows-" in target:
        return "windows"
    sys.exit(f"Unsupported target {target}")


def target_arch(target):
    return target.split("-")[0]


def requested_bundles(args):
    plat = platform_of(args.target)
    if not args.bundles:
        return set(VERIFIED_BUNDLES[plat])
    kinds = {kind.strip() for kind in args.bundles.split(",") if kind.strip()}
    unknown = kinds - set(VERIFIED_BUNDLES[plat])
    if not kinds or unknown:
        sys.exit(
            f"Can't verify --bundles {args.bundles} for {args.target}; choose from "
            + ",".join(VERIFIED_BUNDLES[plat])
        )
    if "dmg" in kinds and "app" not in kinds:
        sys.exit("--bundles dmg needs app as well: verify checks the app the DMG holds")
    return kinds


def artifact(config, args, kind, suffix, checks):
    """The bundler names each package `<productName>_<version>_<arch><suffix>`; matching the
    product keeps another channel's package in the same folder from passing for this one."""
    pattern = f"{glob.escape(config['productName'])}_{args.version}_*{suffix}"
    return one(args.bundle_dir / kind, pattern, checks)


def merge(base, patch):
    """RFC 7396 merge patch."""
    if not isinstance(patch, dict):
        return patch
    result = dict(base) if isinstance(base, dict) else {}
    for key, value in patch.items():
        if value is None:
            result.pop(key, None)
        else:
            result[key] = merge(result.get(key), value)
    return result


def config_files(channel, target, config_dir=CONFIG_DIR):
    """Channel and platform overlay files merged over `desktop.conf.json`."""
    files = [config_dir / f"desktop.conf.{channel}.json"]
    if platform_of(target) == "macos":
        macos_channel = config_dir / f"desktop.conf.{channel}-macos.json"
        if macos_channel.is_file():
            files.append(macos_channel)
    if target == "x86_64-apple-darwin":
        files.append(config_dir / "desktop.conf.macos-intel.json")
    return files


def load_config(channel, target, config_dir=CONFIG_DIR):
    config = json.loads((config_dir / "desktop.conf.json").read_text())
    for path in config_files(channel, target, config_dir=config_dir):
        config = merge(config, json.loads(path.read_text()))
    return config


def deep_link_schemes(config):
    if isinstance(config.get("deepLink"), dict) and "schemes" in config["deepLink"]:
        return list(config["deepLink"]["schemes"])
    return list(
        config.get("plugins", {})
        .get("deep-link", {})
        .get("desktop", {})
        .get("schemes", [])
    )


def is_macos_direct_distribution(config, target):
    return (
        platform_of(target) == "macos"
        and config.get("identifier") != APP_STORE_IDENTIFIER
    )


def validate_native_host_config(path, identifier):
    expected_host = MEETING_NATIVE_HOSTS.get(identifier)
    if not expected_host:
        return f"no Meet native host configured for identifier {identifier!r}"
    if not path.is_file():
        return f"Missing Meet extension config {path}"
    try:
        data = json.loads(path.read_text())
    except (OSError, json.JSONDecodeError) as error:
        return f"Invalid Meet extension config {path}: {error}"
    if not isinstance(data, dict):
        return f"Invalid Meet extension config {path}: expected JSON object"
    if data.get("version") != 1:
        return f"Unsupported Meet extension config version in {path}: {data.get('version')!r}"
    if data.get("nativeHost") != expected_host:
        return (
            f"Meet extension config {path} nativeHost is {data.get('nativeHost')!r}, "
            f"expected {expected_host!r}"
        )
    extension_id = data.get("extensionId")
    if (
        not isinstance(extension_id, str)
        or len(extension_id) != 32
        or any(ch < "a" or ch > "p" for ch in extension_id)
    ):
        return f"Invalid Chrome extensionId in {path}: {extension_id!r}"
    return None


def resolve_meeting_helpers(
    config,
    target,
    *,
    no_sign=False,
    helpers_dir=None,
    sidecar_dirs=None,
):
    """Collects macOS direct-distribution meeting helpers (capture helper, Meet extension, and
    Anarlog Camera.app) when `--meeting-helpers <dir>` is supplied. Standard release builds
    without `--meeting-helpers`, App Store builds, and non-macOS builds skip them. Signed
    helper builds fail closed if any helper artifact is missing; `--no-sign` dev bundling
    tolerates missing helpers and bundles whichever ones are staged."""
    plan = {
        "capture_bin": None,
        "extension_dir": None,
        "camera_app": None,
        "missing": [],
    }
    if not helpers_dir or not is_macos_direct_distribution(config, target):
        return plan

    helpers_path = Path(helpers_dir)
    capture_candidates = [
        helpers_path / MEETING_CAPTURE_BIN,
        helpers_path / f"{MEETING_CAPTURE_BIN}-{target}",
        helpers_path / f"{MEETING_CAPTURE_LEGACY_BIN}-{target}",
    ]
    for directory in sidecar_dirs or ():
        capture_candidates.append(
            Path(directory) / f"{MEETING_CAPTURE_LEGACY_BIN}-{target}"
        )
    capture_src = next((p for p in capture_candidates if p.is_file()), None)
    if capture_src is not None:
        plan["capture_bin"] = capture_src
    else:
        plan["missing"].append(str(capture_candidates[0]))

    extension_src = helpers_path / MEETING_EXTENSION_RESOURCE
    extension_cfg = extension_src / "native-host.json"
    cfg_error = validate_native_host_config(extension_cfg, config["identifier"])
    if extension_src.is_dir() and (cfg_error is None or no_sign):
        plan["extension_dir"] = extension_src
    else:
        plan["missing"].append(cfg_error or str(extension_cfg))

    camera_src = helpers_path / CAMERA_HELPER_SRC
    camera_bin = camera_src / CAMERA_HELPER_EXECUTABLE
    if camera_src.is_dir() and camera_bin.is_file():
        plan["camera_app"] = camera_src
    else:
        plan["missing"].append(str(camera_bin))

    if plan["missing"] and not no_sign:
        sys.exit(
            "Missing macOS direct-distribution meeting helpers: "
            + ", ".join(plan["missing"])
            + ". Run apps/desktop-gpui/packaging/prepare-meeting-helpers.mjs first."
        )
    return plan


def default_sidecar_dirs():
    return [PACKAGING]


def resolve_sidecar(sidecar, target, exe, search_dirs=None):
    dirs = list(default_sidecar_dirs() if search_dirs is None else search_dirs)
    name = Path(sidecar).name
    for directory in dirs:
        directory = Path(directory)
        for rel in (f"{sidecar}-{target}{exe}", f"{name}-{target}{exe}"):
            candidate = directory / rel
            if candidate.is_file():
                return candidate
    return None


def resolve_macos_file(src_rel, binary_path, packaging_dir=PACKAGING):
    direct = (Path(packaging_dir) / src_rel).resolve()
    if direct.exists():
        return direct
    if Path(src_rel).name == "mlx.metallib":
        candidate = Path(binary_path).resolve().parent / "mlx.metallib"
        if candidate.is_file():
            return candidate
    return None


def patch_bundle_type_marker(binary_path: Path, bundle_kind: str) -> bool:
    """Patches `__TAURI_BUNDLE_TYPE_VAR_UNK` in place on a staged copy of the binary.

    Leaves an already-stamped binary untouched so a pre-patched, Authenticode-signed Windows
    executable keeps its signature intact. Returns True if bytes were rewritten."""
    code = BUNDLE_TYPE_CODES[bundle_kind]
    target_marker = BUNDLE_TYPE_PREFIX + code
    unknown_marker = BUNDLE_TYPE_PREFIX + b"UNK"
    data = binary_path.read_bytes()
    if target_marker in data and unknown_marker not in data:
        return False
    count = data.count(unknown_marker)
    if count != 1:
        sys.exit(
            f"Expected 1 bundle-type marker ({unknown_marker.decode()}) in {binary_path}, found {count}"
        )
    mode = binary_path.stat().st_mode
    binary_path.write_bytes(data.replace(unknown_marker, target_marker, 1))
    binary_path.chmod(mode)
    return True


def pe_subsystem(binary_path: Path) -> int:
    """The `Subsystem` field of a PE image's optional header."""
    with Path(binary_path).open("rb") as file:
        header = file.read(4096)
    pe = int.from_bytes(header[0x3C:0x40], "little")
    if header[pe : pe + 4] != b"PE\0\0":
        sys.exit(f"{binary_path} is not a PE image")
    return int.from_bytes(header[pe + 92 : pe + 94], "little")


def sign_updater_artifact(artifact_path: Path, env=None) -> Path:
    """Creates `<artifact>.sig` using `UPDATER_SIGNER` or `updater-core`'s `sign-updater-artifact`."""
    run_env = dict(os.environ if env is None else env)
    sig_path = artifact_path.with_name(artifact_path.name + ".sig")
    sig_path.unlink(missing_ok=True)
    custom_signer = run_env.get("UPDATER_SIGNER")
    if custom_signer:
        command = shlex.split(custom_signer)
        command[0] = shutil.which(command[0]) or command[0]
        subprocess.run(
            [*command, str(artifact_path)], cwd=REPO, env=run_env, check=True
        )
    else:
        subprocess.run(
            [
                "cargo",
                "run",
                "--locked",
                "-p",
                "updater-core",
                "--bin",
                "sign-updater-artifact",
                "--",
                str(artifact_path),
            ],
            cwd=REPO,
            env=run_env,
            check=True,
        )
    if not sig_path.is_file() or sig_path.stat().st_size == 0:
        sys.exit(f"Updater signer did not produce a non-empty signature at {sig_path}")
    return sig_path


def copy_entry(src: Path, dst: Path):
    if src.is_dir():
        shutil.copytree(src, dst, symlinks=True, dirs_exist_ok=True)
    else:
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dst)


def copy_executable(src: Path, dst: Path):
    dst.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(src, dst)
    if os.name != "nt":
        dst.chmod(dst.stat().st_mode | 0o755)


def build_macos_info_plist(config, version, packaging_dir=PACKAGING):
    info = plistlib.loads((Path(packaging_dir) / "Info.plist").read_bytes())
    product = config["productName"]
    exe = config["mainBinaryName"]
    info.setdefault("CFBundleDevelopmentRegion", "English")
    info["CFBundleDisplayName"] = product
    info["CFBundleExecutable"] = exe
    info["CFBundleIdentifier"] = config["identifier"]
    info["CFBundleInfoDictionaryVersion"] = "6.0"
    info["CFBundleName"] = product
    info["CFBundlePackageType"] = "APPL"
    info["CFBundleShortVersionString"] = version
    info["CFBundleVersion"] = version
    info["CSResourcesFileMapped"] = True
    info["LSMinimumSystemVersion"] = config["bundle"]["macOS"]["minimumSystemVersion"]
    info["NSHighResolutionCapable"] = True
    schemes = deep_link_schemes(config)
    if schemes:
        info["CFBundleURLTypes"] = [
            {
                "CFBundleTypeRole": "Editor",
                "CFBundleURLName": config["identifier"],
                "CFBundleURLSchemes": schemes,
            }
        ]
    return info


def codesign_target(path: Path, identity: str, entitlements: Path | None = None):
    command = ["codesign", "--force", "--sign", identity]
    if identity != "-":
        command += ["--timestamp", "--options", "runtime"]
    else:
        command += ["--options", "runtime"]
    if entitlements is not None:
        command += ["--entitlements", str(entitlements)]
    command.append(str(path))
    subprocess.run(command, check=True)


def notarize_macos_app(app: Path, env: dict):
    apple_id = env.get("APPLE_ID")
    apple_password = env.get("APPLE_PASSWORD")
    apple_team_id = env.get("APPLE_TEAM_ID")
    if not (apple_id and apple_password and apple_team_id):
        return
    auth = [
        "--apple-id",
        apple_id,
        "--password",
        apple_password,
        "--team-id",
        apple_team_id,
        "--output-format",
        "json",
        "--no-progress",
    ]
    transient_re = re.compile(
        r"NSURLErrorDomain\s+Code=-(?:1001|1005|1009)\b|"
        r"HTTPError\(statusCode:\s*(?:Optional\()?(?:429|500|502|503|504)\b|"
        r"Timeout reached|timed out while waiting",
        re.IGNORECASE,
    )
    with tempfile.TemporaryDirectory(prefix="anarlog-notarize-") as tmp:
        archive = Path(tmp) / f"{app.name}.zip"
        subprocess.run(
            ["ditto", "-c", "-k", "--keepParent", str(app), str(archive)],
            check=True,
        )
        submitted = subprocess.run(
            ["xcrun", "notarytool", "submit", str(archive), *auth, "--no-wait"],
            capture_output=True,
            text=True,
        )
        try:
            sub_json = json.loads(submitted.stdout)
        except json.JSONDecodeError:
            sub_json = {}
        sub_id = sub_json.get("id", "")
        if submitted.returncode != 0 or not re.fullmatch(
            r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}", sub_id, re.IGNORECASE
        ):
            sys.exit(
                f"Apple notarization submission failed for {app.name}: "
                f"{submitted.stderr.strip() or submitted.stdout.strip()}"
            )
        print(f"Apple notarization submission for {app.name}: {sub_id}")
        for attempt in range(1, 5):
            waited = subprocess.run(
                ["xcrun", "notarytool", "wait", sub_id, *auth, "--timeout", "10m"],
                capture_output=True,
                text=True,
            )
            try:
                wait_json = json.loads(waited.stdout)
            except json.JSONDecodeError:
                wait_json = {}
            status = wait_json.get("status")
            if waited.returncode == 0 and status == "Accepted":
                print(f"Apple accepted notarization submission {sub_id}")
                break
            if status and status != "In Progress":
                sys.exit(
                    f"Apple did not accept notarization submission {sub_id}: {status}"
                )
            combined = f"{waited.stdout}\n{waited.stderr}"
            if not transient_re.search(combined) or attempt == 4:
                sys.exit(
                    f"Notarization wait failed for {sub_id} (attempt {attempt}/4): {combined.strip()}"
                )
            time.sleep(30 * attempt)
    subprocess.run(["xcrun", "stapler", "staple", str(app)], check=True)


def create_macos_updater_tarball(app: Path, output_path: Path):
    output_path.parent.mkdir(parents=True, exist_ok=True)
    output_path.unlink(missing_ok=True)
    # COPYFILE_DISABLE prevents BSD tar on macOS from adding `._<name>` AppleDouble entries,
    # which would break the updater's single-top-level-entry check.
    env = {**os.environ, "COPYFILE_DISABLE": "1"}
    subprocess.run(
        ["tar", "-czf", str(output_path), "-C", str(app.parent), app.name],
        env=env,
        check=True,
    )


def style_dmg_window(
    mount_point: Path, product: str, dmg_config: dict, bg_name: str | None
):
    window = dmg_config.get("windowSize") or {}
    width = int(window.get("width", 660))
    height = int(window.get("height", 430))
    app_pos = dmg_config.get("appPosition") or {"x": 177, "y": 200}
    apps_pos = dmg_config.get("applicationFolderPosition") or {"x": 483, "y": 200}
    vol_name = mount_point.name
    bg_clause = ""
    if bg_name:
        bg_clause = f'set background picture of theViewOptions to file ".background:{bg_name}"\n'
    escaped_vol = vol_name.replace("\\", "\\\\").replace('"', '\\"')
    escaped_app = f"{product}.app".replace("\\", "\\\\").replace('"', '\\"')
    script = f"""
tell application "Finder"
  tell disk "{escaped_vol}"
    open
    set current view of container window to icon view
    set toolbar visible of container window to false
    set statusbar visible of container window to false
    set the bounds of container window to {{100, 100, {100 + width}, {100 + height}}}
    set theViewOptions to the icon view options of container window
    set arrangement of theViewOptions to not arranged
    set icon size of theViewOptions to 128
    {bg_clause}
    set position of item "{escaped_app}" of container window to {{{int(app_pos["x"])}, {int(app_pos["y"])}}}
    set position of item "Applications" of container window to {{{int(apps_pos["x"])}, {int(apps_pos["y"])}}}
    close
    open
    update without registering applications
    delay 2
    close
  end tell
end tell
"""
    subprocess.run(["osascript", "-e", script], check=True)


def staged_dmg_size_mb(stage: Path) -> int:
    total_bytes = 0
    for root, _dirs, files in os.walk(stage):
        for name in files:
            entry = Path(root) / name
            if not entry.is_symlink():
                total_bytes += entry.lstat().st_size
    stage_mb = (total_bytes + (1024 * 1024) - 1) // (1024 * 1024)
    # Pad the writable image so hdiutil and Finder (.DS_Store) never hit ENOSPC on
    # large bundles; the final UDZO conversion compresses unused blocks away.
    return max(stage_mb + 64, int(stage_mb * 1.25) + 16)


def create_macos_dmg(
    app: Path,
    config: dict,
    args,
    dmg_dir: Path,
    *,
    packaging_dir=PACKAGING,
    env=None,
):
    run_env = os.environ if env is None else env
    product = config["productName"]
    arch = "aarch64" if target_arch(args.target) == "aarch64" else "x64"
    dmg_dir.mkdir(parents=True, exist_ok=True)
    for stale in dmg_dir.glob(f"{glob.escape(product)}_*.dmg"):
        stale.unlink(missing_ok=True)
    final_dmg = dmg_dir / f"{product}_{args.version}_{arch}.dmg"
    dmg_config = config["bundle"]["macOS"].get("dmg", {})
    bg_rel = dmg_config.get("background")
    bg_src = (Path(packaging_dir) / bg_rel).resolve() if bg_rel else None

    with tempfile.TemporaryDirectory(prefix="anarlog-dmg-") as tmp:
        tmp_path = Path(tmp)
        stage = tmp_path / "stage"
        stage.mkdir()
        if shutil.which("ditto"):
            subprocess.run(["ditto", str(app), str(stage / app.name)], check=True)
        else:
            shutil.copytree(app, stage / app.name, symlinks=True)
        (stage / "Applications").symlink_to("/Applications")
        bg_name = None
        if bg_src and bg_src.is_file():
            bg_dir = stage / ".background"
            bg_dir.mkdir()
            bg_name = bg_src.name
            shutil.copy2(bg_src, bg_dir / bg_name)

        rw_dmg = tmp_path / "rw.dmg"
        size_mb = staged_dmg_size_mb(stage)
        subprocess.run(
            [
                "hdiutil",
                "create",
                "-volname",
                product,
                "-srcfolder",
                str(stage),
                "-fs",
                "HFS+",
                "-size",
                f"{size_mb}m",
                "-ov",
                "-format",
                "UDRW",
                str(rw_dmg),
            ],
            check=True,
        )
        if run_env.get("CI", "true").lower() == "false" and shutil.which("osascript"):
            attach = subprocess.run(
                [
                    "hdiutil",
                    "attach",
                    "-readwrite",
                    "-noverify",
                    "-noautoopen",
                    "-plist",
                    str(rw_dmg),
                ],
                capture_output=True,
                check=True,
            )
            plist = plistlib.loads(attach.stdout)
            device = None
            mount_point = None
            for entity in plist.get("system-entities", []):
                if entity.get("mount-point"):
                    device = entity.get("dev-entry")
                    mount_point = Path(entity["mount-point"])
                    break
            try:
                if mount_point:
                    style_dmg_window(mount_point, product, dmg_config, bg_name)
                    subprocess.run(["sync"], check=False)
            finally:
                if device:
                    for _ in range(5):
                        detached = subprocess.run(
                            ["hdiutil", "detach", device], check=False
                        )
                        if detached.returncode == 0:
                            break
                        time.sleep(1)
                    else:
                        subprocess.run(
                            ["hdiutil", "detach", "-force", device], check=False
                        )

        subprocess.run(
            [
                "hdiutil",
                "convert",
                str(rw_dmg),
                "-format",
                "UDZO",
                "-imagekey",
                "zlib-level=9",
                "-ov",
                "-o",
                str(final_dmg),
            ],
            check=True,
        )

    identity = run_env.get("APPLE_SIGNING_IDENTITY")
    if not args.no_sign and identity and shutil.which("codesign"):
        command = ["codesign", "--force", "--sign", identity]
        if identity != "-":
            command.append("--timestamp")
        command.append(str(final_dmg))
        subprocess.run(command, check=True)
    return final_dmg


def bundle_macos(
    config,
    args,
    release: Path,
    bundles: set,
    *,
    packaging_dir=PACKAGING,
    sidecar_dirs=None,
    env=None,
):
    run_env = os.environ if env is None else env
    packaging_path = Path(packaging_dir)
    product = config["productName"]
    exe = config["mainBinaryName"]
    bundle_dir = release / "bundle"
    macos_dir = bundle_dir / "macos"
    app = macos_dir / f"{product}.app"
    if app.exists():
        shutil.rmtree(app)

    contents = app / "Contents"
    macos_bin_dir = contents / "MacOS"
    resources_dir = contents / "Resources"
    frameworks_dir = contents / "Frameworks"
    macos_bin_dir.mkdir(parents=True, exist_ok=True)
    resources_dir.mkdir(parents=True, exist_ok=True)

    # 1. Main executable.
    copy_executable(args.binary, macos_bin_dir / exe)

    # 2. Platform sidecars.
    sidecars = []
    for sidecar in EXTERNAL_BIN["macos"]:
        src = resolve_sidecar(sidecar, args.target, "", search_dirs=sidecar_dirs)
        if src is None:
            sys.exit(
                f"Missing sidecar {sidecar}-{args.target} under "
                + ", ".join(str(d) for d in (sidecar_dirs or default_sidecar_dirs()))
            )
        dest = macos_bin_dir / Path(sidecar).name
        copy_executable(src, dest)
        sidecars.append(dest)

    # 3. Frameworks (e.g. cloudsync.dylib).
    frameworks = []
    for framework in config["bundle"]["macOS"].get("frameworks", []):
        src = (packaging_path / framework).resolve()
        if not src.is_file():
            sys.exit(f"Missing framework {src}")
        frameworks_dir.mkdir(parents=True, exist_ok=True)
        dest = frameworks_dir / src.name
        shutil.copy2(src, dest)
        frameworks.append(dest)

    # 4. Resources (`bundle.resources`).
    for src_rel, dest_rel in config["bundle"].get("resources", {}).items():
        src = (packaging_path / src_rel).resolve()
        if not src.exists():
            sys.exit(f"Missing resource {src}")
        copy_entry(src, resources_dir / dest_rel)

    # 5. macOS-specific files (`bundle.macOS.files`).
    for dest_rel, src_rel in config["bundle"]["macOS"].get("files", {}).items():
        if src_rel is None:
            continue
        src = resolve_macos_file(src_rel, args.binary, packaging_dir=packaging_path)
        if src is None:
            sys.exit(f"Missing macOS bundle file {src_rel} for {dest_rel}")
        copy_entry(src, contents / dest_rel)

    # Ensure AppIcon.icns exists in Contents/Resources if not provided via macOS.files.
    app_icon = resources_dir / "AppIcon.icns"
    if not app_icon.is_file():
        for icon_rel in config["bundle"].get("icon", []):
            if icon_rel.endswith(".icns"):
                icon_src = (packaging_path / icon_rel).resolve()
                if icon_src.is_file():
                    shutil.copy2(icon_src, app_icon)
                    break

    # 6. Optional macOS direct-distribution meeting helpers.
    helpers = resolve_meeting_helpers(
        config,
        args.target,
        no_sign=args.no_sign,
        helpers_dir=args.meeting_helpers,
        sidecar_dirs=sidecar_dirs,
    )
    capture_dest = None
    if helpers["capture_bin"] is not None:
        capture_dest = macos_bin_dir / MEETING_CAPTURE_BIN
        copy_executable(helpers["capture_bin"], capture_dest)
    if helpers["extension_dir"] is not None:
        copy_entry(helpers["extension_dir"], resources_dir / MEETING_EXTENSION_RESOURCE)
    if helpers["camera_app"] is not None:
        camera_dest = contents / CAMERA_HELPER_DEST
        if camera_dest.exists():
            shutil.rmtree(camera_dest)
        camera_dest.parent.mkdir(parents=True, exist_ok=True)
        # Preserve Anarlog Camera.app's own Developer ID signature and provisioning profiles.
        if shutil.which("ditto"):
            subprocess.run(
                ["ditto", str(helpers["camera_app"]), str(camera_dest)], check=True
            )
        else:
            shutil.copytree(helpers["camera_app"], camera_dest, symlinks=True)

    # 7. PkgInfo & Info.plist.
    (contents / "PkgInfo").write_bytes(b"APPL????")
    info = build_macos_info_plist(config, args.version, packaging_dir=packaging_path)
    (contents / "Info.plist").write_bytes(plistlib.dumps(info, fmt=plistlib.FMT_XML))

    # 8. Inside-out code signing + notarization (never re-signing Anarlog Camera.app).
    identity = run_env.get("APPLE_SIGNING_IDENTITY")
    if not args.no_sign and identity and shutil.which("codesign"):
        entitlements = (
            packaging_path / config["bundle"]["macOS"]["entitlements"]
        ).resolve()
        for fw in frameworks:
            codesign_target(fw, identity)
        for sidecar_path in sidecars:
            codesign_target(sidecar_path, identity)
        if capture_dest is not None:
            codesign_target(capture_dest, identity, entitlements=entitlements)
        codesign_target(app, identity, entitlements=entitlements)
        if identity != "-":
            notarize_macos_app(app, run_env)

    # 9. Updater tarball + signature.
    updater = macos_dir / f"{product}.app.tar.gz"
    create_macos_updater_tarball(app, updater)
    if not args.no_sign:
        sign_updater_artifact(updater, env=run_env)

    # 10. DMG.
    if "dmg" in bundles:
        create_macos_dmg(
            app,
            config,
            args,
            bundle_dir / "dmg",
            packaging_dir=packaging_path,
            env=run_env,
        )


def render_linux_desktop_entry(config, bundle_kind: str):
    if bundle_kind not in ("deb", "appimage"):
        raise ValueError(f"Unsupported Linux bundle_kind: {bundle_kind!r}")
    product = config["productName"]
    exe = config["mainBinaryName"]
    # .deb installs to /usr/bin/<exe>; an absolute Exec keeps an auto-installed
    # ~/.local/bin/<exe> CLI shim earlier on PATH from taking over menu launches.
    # AppImage keeps a bare Exec so AppRun invokes the bundled binary on its private PATH.
    exec_cmd = f"/usr/bin/{exe}" if bundle_kind == "deb" else exe
    schemes = deep_link_schemes(config)
    lines = [
        "[Desktop Entry]",
        "Categories=Utility;Office;",
        f"Comment={product}",
        f"Exec={exec_cmd} %u",
        f"Icon={exe}",
        f"Name={product}",
        f"StartupWMClass={exe}",
        "Terminal=false",
        "Type=Application",
    ]
    if schemes:
        mime = "".join(f"x-scheme-handler/{scheme};" for scheme in schemes)
        lines.append(f"MimeType={mime}")
    return "\n".join(lines) + "\n"


def render_deb_control(config, version, deb_arch, installed_size_kb):
    product = config["productName"]
    exe = config["mainBinaryName"]
    publisher = config["bundle"].get("publisher", "Fastrepl")
    deb_config = config["bundle"]["linux"]["deb"]
    lines = [
        f"Package: {exe}",
        f"Version: {version}",
        f"Architecture: {deb_arch}",
        f"Installed-Size: {max(1, int(installed_size_kb))}",
        f"Maintainer: {publisher}",
        "Priority: optional",
        "Section: utils",
    ]
    depends = deb_config.get("depends", [])
    if depends:
        lines.append("Depends: " + ", ".join(depends))
    for relation in ["recommends", "provides", "conflicts", "replaces"]:
        values = deb_config.get(relation, [])
        if values:
            lines.append(f"{relation.capitalize()}: " + ", ".join(values))
    lines.append(f"Description: {product}")
    lines.append(f" {product} desktop application.")
    return "\n".join(lines) + "\n"


def stage_linux_root(
    root: Path,
    config: dict,
    args,
    bundle_kind: str,
    *,
    packaging_dir=PACKAGING,
    sidecar_dirs=None,
):
    packaging_path = Path(packaging_dir)
    product = config["productName"]
    exe = config["mainBinaryName"]

    usr_bin = root / "usr/bin"
    usr_lib = root / "usr/lib" / product
    apps_dir = root / "usr/share/applications"
    usr_bin.mkdir(parents=True, exist_ok=True)
    usr_lib.mkdir(parents=True, exist_ok=True)
    apps_dir.mkdir(parents=True, exist_ok=True)

    main_binary = usr_bin / exe
    copy_executable(args.binary, main_binary)
    patch_bundle_type_marker(main_binary, bundle_kind)

    for sidecar in EXTERNAL_BIN["linux"]:
        src = resolve_sidecar(sidecar, args.target, "", search_dirs=sidecar_dirs)
        if src is None:
            sys.exit(
                f"Missing sidecar {sidecar}-{args.target} under "
                + ", ".join(str(d) for d in (sidecar_dirs or default_sidecar_dirs()))
            )
        copy_executable(src, usr_bin / Path(sidecar).name)

    for src_rel, dest_rel in config["bundle"].get("resources", {}).items():
        src = (packaging_path / src_rel).resolve()
        if not src.exists():
            sys.exit(f"Missing resource {src}")
        copy_entry(src, usr_lib / dest_rel)

    (apps_dir / f"{product}.desktop").write_text(
        render_linux_desktop_entry(config, bundle_kind)
    )

    icon_map = {
        "32x32.png": "32x32",
        "128x128.png": "128x128",
        "128x128@2x.png": "256x256@2",
    }
    primary_icon = None
    for icon_rel in config["bundle"].get("icon", []):
        icon_src = (packaging_path / icon_rel).resolve()
        size_dir = icon_map.get(icon_src.name)
        if size_dir and icon_src.is_file():
            dest = root / "usr/share/icons/hicolor" / size_dir / "apps" / f"{exe}.png"
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(icon_src, dest)
            if icon_src.name == "128x128.png":
                primary_icon = icon_src
    return main_binary, primary_icon


def is_excluded_linux_lib(lib_name: str) -> bool:
    return any(
        pattern.match(lib_name) for pattern in LINUX_APPIMAGE_EXCLUDED_LIB_PATTERNS
    )


def bundle_linux_shared_libs(appdir: Path, executables: list[Path]):
    ldd = shutil.which("ldd")
    if not ldd:
        return
    lib_dir = appdir / "usr/lib"
    lib_dir.mkdir(parents=True, exist_ok=True)
    seen: set[Path] = set()
    queue = list(executables)
    while queue:
        current = queue.pop(0)
        result = subprocess.run([ldd, str(current)], capture_output=True, text=True)
        if result.returncode != 0:
            continue
        for line in result.stdout.splitlines():
            match = re.search(r"=>\s+(/\S+)\s+\(", line)
            if not match:
                continue
            lib_path = Path(match.group(1))
            if not lib_path.is_file():
                continue
            soname = line.strip().split()[0]
            if is_excluded_linux_lib(soname) or is_excluded_linux_lib(lib_path.name):
                continue
            dest = lib_dir / soname
            if dest in seen:
                continue
            seen.add(dest)
            shutil.copy2(lib_path.resolve(), dest)
            queue.append(dest)
    patchelf = shutil.which("patchelf")
    if patchelf:
        for binary in executables:
            subprocess.run(
                [patchelf, "--set-rpath", "$ORIGIN/../lib", str(binary)],
                capture_output=True,
                check=False,
            )
        for lib in seen:
            subprocess.run(
                [patchelf, "--set-rpath", "$ORIGIN", str(lib)],
                capture_output=True,
                check=False,
            )


def find_or_fetch_appimagetool(arch: str, env=None) -> Path:
    run_env = os.environ if env is None else env
    explicit = run_env.get("APPIMAGETOOL")
    if explicit:
        path = Path(explicit)
        if not path.is_file():
            sys.exit(f"APPIMAGETOOL does not exist: {path}")
        return path
    found = shutil.which("appimagetool")
    if found:
        return Path(found)
    cache_home = Path(run_env.get("XDG_CACHE_HOME", Path.home() / ".cache"))
    cached = cache_home / "anarlog" / f"appimagetool-{arch}.AppImage"
    if cached.is_file() and cached.stat().st_size > 0:
        cached.chmod(cached.stat().st_mode | 0o755)
        return cached
    url = APPIMAGETOOL_URLS.get(arch)
    if not url:
        sys.exit(f"No appimagetool download configured for architecture {arch}")
    cached.parent.mkdir(parents=True, exist_ok=True)
    tmp = cached.with_suffix(".tmp")
    urllib.request.urlretrieve(url, tmp)
    tmp.chmod(0o755)
    tmp.replace(cached)
    return cached


def bundle_linux(
    config,
    args,
    release: Path,
    bundles: set,
    *,
    packaging_dir=PACKAGING,
    sidecar_dirs=None,
    env=None,
):
    run_env = os.environ if env is None else env
    arch = target_arch(args.target)
    deb_arch = {"x86_64": "amd64", "aarch64": "arm64"}[arch]
    appimage_arch = {"x86_64": "amd64", "aarch64": "aarch64"}[arch]
    product = config["productName"]
    exe = config["mainBinaryName"]
    bundle_dir = release / "bundle"

    if "deb" in bundles:
        deb_dir = bundle_dir / "deb"
        deb_dir.mkdir(parents=True, exist_ok=True)
        for stale in deb_dir.glob(f"{glob.escape(product)}_*.deb*"):
            stale.unlink(missing_ok=True)
        deb_path = deb_dir / f"{product}_{args.version}_{deb_arch}.deb"
        with tempfile.TemporaryDirectory(prefix="anarlog-deb-") as tmp:
            stage = Path(tmp) / "pkg"
            stage_linux_root(
                stage,
                config,
                args,
                "deb",
                packaging_dir=packaging_dir,
                sidecar_dirs=sidecar_dirs,
            )
            total_bytes = sum(p.stat().st_size for p in stage.rglob("*") if p.is_file())
            debian = stage / "DEBIAN"
            debian.mkdir(mode=0o755, exist_ok=True)
            control = debian / "control"
            control.write_text(
                render_deb_control(config, args.version, deb_arch, total_bytes // 1024)
            )
            control.chmod(0o644)
            cmd = [
                "dpkg-deb",
                "--root-owner-group",
                "--build",
                str(stage),
                str(deb_path),
            ]
            result = subprocess.run(cmd, capture_output=True, text=True)
            if result.returncode != 0 and "unknown option" in result.stderr:
                subprocess.run(
                    ["dpkg-deb", "--build", str(stage), str(deb_path)], check=True
                )
            elif result.returncode != 0:
                sys.exit(f"dpkg-deb failed: {result.stderr.strip()}")
        if not args.no_sign:
            sign_updater_artifact(deb_path, env=run_env)

    if "appimage" in bundles:
        appimage_dir = bundle_dir / "appimage"
        appimage_dir.mkdir(parents=True, exist_ok=True)
        for stale in appimage_dir.glob(f"{glob.escape(product)}_*.AppImage*"):
            stale.unlink(missing_ok=True)
        appdir = appimage_dir / f"{product}.AppDir"
        if appdir.exists():
            shutil.rmtree(appdir)
        main_binary, primary_icon = stage_linux_root(
            appdir,
            config,
            args,
            "appimage",
            packaging_dir=packaging_dir,
            sidecar_dirs=sidecar_dirs,
        )
        # Top-level AppDir metadata.
        shutil.copy2(
            appdir / "usr/share/applications" / f"{product}.desktop",
            appdir / f"{product}.desktop",
        )
        if primary_icon and primary_icon.is_file():
            shutil.copy2(primary_icon, appdir / f"{exe}.png")
            shutil.copy2(primary_icon, appdir / ".DirIcon")

        # Keep GTK backend hook aligned with scripts/repack-linux-appimage.mjs.
        hooks_dir = appdir / "apprun-hooks"
        hooks_dir.mkdir(parents=True, exist_ok=True)
        gtk_hook = hooks_dir / "linuxdeploy-plugin-gtk.sh"
        gtk_hook.write_text(
            '#!/usr/bin/env bash\nexport GDK_BACKEND="${GDK_BACKEND:-x11,wayland}"\n'
        )
        gtk_hook.chmod(0o755)

        apprun = appdir / "AppRun"
        apprun.write_text(
            "#!/usr/bin/env bash\n"
            "set -e\n"
            'APPDIR="$(dirname "$(readlink -f "$0")")"\n'
            "export APPDIR\n"
            'export PATH="$APPDIR/usr/bin:${PATH:-}"\n'
            'export LD_LIBRARY_PATH="$APPDIR/usr/lib:${LD_LIBRARY_PATH:-}"\n'
            'export XDG_DATA_DIRS="$APPDIR/usr/share:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"\n'
            'for hook in "$APPDIR"/apprun-hooks/*.sh; do\n'
            '  [ -r "$hook" ] && . "$hook"\n'
            "done\n"
            f'exec "$APPDIR/usr/bin/{exe}" "$@"\n'
        )
        apprun.chmod(0o755)

        executables = [main_binary] + [
            appdir / "usr/bin" / Path(sidecar).name for sidecar in EXTERNAL_BIN["linux"]
        ]
        bundle_linux_shared_libs(appdir, executables)

        appimage_path = (
            appimage_dir / f"{product}_{args.version}_{appimage_arch}.AppImage"
        )
        tool = find_or_fetch_appimagetool(arch, env=run_env)
        tool_env = {
            **run_env,
            "APPIMAGE_EXTRACT_AND_RUN": "1",
            "ARCH": arch,
        }
        subprocess.run(
            [str(tool), "--no-appstream", str(appdir), str(appimage_path)],
            env=tool_env,
            check=True,
        )
        appimage_path.chmod(appimage_path.stat().st_mode | 0o755)
        if not args.no_sign:
            sign_updater_artifact(appimage_path, env=run_env)


def nsis_escape(value: str) -> str:
    return value.replace("$", "$$").replace('"', '$\\"')


def render_nsis_script(
    config: dict,
    version: str,
    stage_dir: Path,
    output_exe: Path,
    icon_path: Path | None,
) -> str:
    product = config["productName"]
    exe = config["mainBinaryName"]
    identifier = config["identifier"]
    publisher = config["bundle"].get("publisher", "Fastrepl")
    schemes = deep_link_schemes(config)
    uninstall_key = (
        f"Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{identifier}"
    )
    install_reg_key = f"Software\\{publisher}\\{product}"
    # The Tauri-built 1.4.x app keyed its uninstall entry by product name, so upgrading it in place
    # left a second entry behind. GPUI keeps the identifier key that every 2.x install already has.
    tauri_uninstall_key = (
        f"Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{product}"
    )
    tauri_leftovers = [
        f'    Delete "$INSTDIR\\{nsis_escape(name)}"'
        for name in TAURI_NSIS_LEFTOVER_FILES
        if not (stage_dir / name).exists()
    ]

    icon_lines = []
    if icon_path is not None:
        icon_str = nsis_escape(str(icon_path))
        icon_lines.append(f'Icon "{icon_str}"')
        icon_lines.append(f'UninstallIcon "{icon_str}"')

    scheme_install = []
    scheme_uninstall = []
    for scheme in schemes:
        esc = nsis_escape(scheme)
        scheme_install.extend(
            [
                f'  WriteRegStr HKCU "Software\\Classes\\{esc}" "" "URL:{nsis_escape(product)}"',
                f'  WriteRegStr HKCU "Software\\Classes\\{esc}" "URL Protocol" ""',
                f'  WriteRegStr HKCU "Software\\Classes\\{esc}\\DefaultIcon" "" "$INSTDIR\\{nsis_escape(exe)}.exe,0"',
                f'  WriteRegStr HKCU "Software\\Classes\\{esc}\\shell\\open\\command" "" \'"$INSTDIR\\{nsis_escape(exe)}.exe" "%1"\'',
            ]
        )
        scheme_uninstall.append(f'  DeleteRegKey HKCU "Software\\Classes\\{esc}"')

    return "\n".join(
        [
            "Unicode True",
            "SetCompressor /SOLID lzma",
            '!include "FileFunc.nsh"',
            f'Name "{nsis_escape(product)}"',
            f'OutFile "{nsis_escape(str(output_exe))}"',
            f'InstallDir "$LOCALAPPDATA\\{nsis_escape(product)}"',
            f'InstallDirRegKey HKCU "{nsis_escape(install_reg_key)}" ""',
            "RequestExecutionLevel user",
            *icon_lines,
            "",
            "Var PassiveMode",
            "Var RelaunchApp",
            "Var UpdateMode",
            "Var AppArgs",
            "",
            "Function .onInit",
            '  StrCpy $PassiveMode "0"',
            '  StrCpy $RelaunchApp "0"',
            '  StrCpy $UpdateMode "0"',
            '  StrCpy $AppArgs ""',
            "  ${GetParameters} $R0",
            '  ${GetOptions} $R0 "/P" $R1',
            "  IfErrors +3 0",
            '    StrCpy $PassiveMode "1"',
            "    SetSilent silent",
            "  ClearErrors",
            '  ${GetOptions} $R0 "/R" $R1',
            "  IfErrors +2 0",
            '    StrCpy $RelaunchApp "1"',
            "  ClearErrors",
            '  ${GetOptions} $R0 "/UPDATE" $R1',
            "  IfErrors +2 0",
            '    StrCpy $UpdateMode "1"',
            "  ClearErrors",
            '  ${GetOptions} $R0 "/ARGS" $R1',
            "  IfErrors +2 0",
            "    StrCpy $AppArgs $R1",
            "  ClearErrors",
            # A running app keeps its executable locked, and a silent install skips the locked
            # file while still reporting success.
            '  StrCmp $UpdateMode "1" close_app',
            f'  nsExec::Exec \'"$SYSDIR\\cmd.exe" /c tasklist /FI "IMAGENAME eq {nsis_escape(exe)}.exe" /NH | "$SYSDIR\\find.exe" /I "{nsis_escape(exe)}.exe"\'',
            "  Pop $0",
            '  StrCmp $0 "0" 0 app_closed',
            f'  MessageBox MB_OKCANCEL|MB_ICONEXCLAMATION "{nsis_escape(product)} is running. Select OK to close it and continue." /SD IDOK IDOK close_app',
            "  Abort",
            "  close_app:",
            f"    nsExec::ExecToLog 'taskkill /F /IM \"{nsis_escape(exe)}.exe\"'",
            "    Sleep 500",
            "  app_closed:",
            "FunctionEnd",
            "",
            'Section "Install"',
            '  SetOutPath "$INSTDIR"',
            f'  File /r "{nsis_escape(str(stage_dir))}\\*.*"',
            '  WriteUninstaller "$INSTDIR\\uninstall.exe"',
            f'  WriteRegStr HKCU "{nsis_escape(install_reg_key)}" "" "$INSTDIR"',
            f'  WriteRegStr HKCU "{nsis_escape(uninstall_key)}" "DisplayName" "{nsis_escape(product)}"',
            f'  WriteRegStr HKCU "{nsis_escape(uninstall_key)}" "DisplayVersion" "{nsis_escape(version)}"',
            f'  WriteRegStr HKCU "{nsis_escape(uninstall_key)}" "Publisher" "{nsis_escape(publisher)}"',
            f'  WriteRegStr HKCU "{nsis_escape(uninstall_key)}" "InstallLocation" "$INSTDIR"',
            f'  WriteRegStr HKCU "{nsis_escape(uninstall_key)}" "DisplayIcon" "$INSTDIR\\{nsis_escape(exe)}.exe,0"',
            f'  WriteRegStr HKCU "{nsis_escape(uninstall_key)}" "UninstallString" \'"$INSTDIR\\uninstall.exe"\'',
            f'  ReadRegStr $R0 HKCU "{nsis_escape(tauri_uninstall_key)}" "InstallLocation"',
            "  StrCmp $R0 '\"$INSTDIR\"' tauri_install_found",
            '  StrCmp $R0 "$INSTDIR" tauri_install_found tauri_install_done',
            "  tauri_install_found:",
            f'    DeleteRegKey HKCU "{nsis_escape(tauri_uninstall_key)}"',
            *tauri_leftovers,
            "  tauri_install_done:",
            f'  CreateShortCut "$SMPROGRAMS\\{nsis_escape(product)}.lnk" "$INSTDIR\\{nsis_escape(exe)}.exe"',
            *scheme_install,
            '  StrCmp $RelaunchApp "1" 0 +2',
            f"    Exec '\"$INSTDIR\\{nsis_escape(exe)}.exe\" $AppArgs'",
            "SectionEnd",
            "",
            'Section "Uninstall"',
            f'  Delete "$SMPROGRAMS\\{nsis_escape(product)}.lnk"',
            *scheme_uninstall,
            f'  DeleteRegKey HKCU "{nsis_escape(uninstall_key)}"',
            f'  DeleteRegKey HKCU "{nsis_escape(install_reg_key)}"',
            '  RMDir /r "$INSTDIR"',
            "SectionEnd",
            "",
        ]
    )


def find_makensis(env=None) -> str:
    run_env = os.environ if env is None else env
    explicit = run_env.get("MAKENSIS")
    if explicit:
        return explicit
    found = shutil.which("makensis")
    if found:
        return found
    for candidate in (
        Path(r"C:\Program Files (x86)\NSIS\makensis.exe"),
        Path(r"C:\Program Files\NSIS\makensis.exe"),
    ):
        if candidate.is_file():
            return str(candidate)
    sys.exit("Could not find makensis; install NSIS or set MAKENSIS")


def bundle_windows(
    config,
    args,
    release: Path,
    bundles: set,
    *,
    packaging_dir=PACKAGING,
    sidecar_dirs=None,
    env=None,
):
    if "nsis" not in bundles:
        return
    if pe_subsystem(args.binary) != PE_SUBSYSTEM_WINDOWS_GUI:
        sys.exit(
            f"{args.binary} is a console program, so Windows would open a console window beside the app"
        )
    run_env = os.environ if env is None else env
    packaging_path = Path(packaging_dir)
    product = config["productName"]
    exe = config["mainBinaryName"]
    win_arch = {"x86_64": "x64", "aarch64": "arm64"}.get(
        target_arch(args.target), target_arch(args.target)
    )
    nsis_dir = release / "bundle" / "nsis"
    nsis_dir.mkdir(parents=True, exist_ok=True)
    for stale in nsis_dir.glob(f"{glob.escape(product)}_*-setup.exe*"):
        stale.unlink(missing_ok=True)
    output_exe = nsis_dir / f"{product}_{args.version}_{win_arch}-setup.exe"

    icon_path = None
    for icon_rel in config["bundle"].get("icon", []):
        if icon_rel.endswith(".ico"):
            candidate = (packaging_path / icon_rel).resolve()
            if candidate.is_file():
                icon_path = candidate
                break

    with tempfile.TemporaryDirectory(prefix="anarlog-nsis-") as tmp:
        tmp_path = Path(tmp)
        stage = tmp_path / "stage"
        stage.mkdir()

        staged_exe = stage / f"{exe}.exe"
        shutil.copy2(args.binary, staged_exe)
        patch_bundle_type_marker(staged_exe, "nsis")

        for sidecar in EXTERNAL_BIN["windows"]:
            src = resolve_sidecar(
                sidecar, args.target, ".exe", search_dirs=sidecar_dirs
            )
            if src is None:
                sys.exit(
                    f"Missing sidecar {sidecar}-{args.target}.exe under "
                    + ", ".join(
                        str(d) for d in (sidecar_dirs or default_sidecar_dirs())
                    )
                )
            shutil.copy2(src, stage / f"{Path(sidecar).name}.exe")

        for src_rel, dest_rel in config["bundle"].get("resources", {}).items():
            src = (packaging_path / src_rel).resolve()
            if not src.exists():
                sys.exit(f"Missing resource {src}")
            copy_entry(src, stage / dest_rel)

        nsi = tmp_path / "installer.nsi"
        nsi.write_text(
            render_nsis_script(config, args.version, stage, output_exe, icon_path),
            encoding="utf-8",
        )
        makensis = find_makensis(env=run_env)
        subprocess.run([makensis, "/NOCD", str(nsi)], env=run_env, check=True)

    if not args.no_sign:
        sign_updater_artifact(output_exe, env=run_env)


def bundle(args):
    plat = platform_of(args.target)
    bundles = requested_bundles(args)
    config = load_config(args.channel, args.target)
    out = args.out.resolve()
    release = out / args.target / "release"
    release.mkdir(parents=True, exist_ok=True)

    if plat == "macos":
        bundle_macos(config, args, release, bundles)
    elif plat == "linux":
        bundle_linux(config, args, release, bundles)
    elif plat == "windows":
        bundle_windows(config, args, release, bundles)

    args.bundle_dir = release / "bundle"
    verify(args)


class Checks:
    def __init__(self):
        self.failures = []

    def expect(self, condition, message):
        if not condition:
            self.failures.append(message)

    def equal(self, actual, expected, what):
        self.expect(
            actual == expected, f"{what}: expected {expected!r}, got {actual!r}"
        )


def one(directory, pattern, checks):
    found = sorted(directory.glob(pattern))
    checks.expect(
        len(found) == 1, f"Expected one {pattern} in {directory}, found {found}"
    )
    return found[0] if found else None


def run(*command):
    return subprocess.run(command, capture_output=True, text=True)


def check_binary(binary, expected, args, checks, extra_env=None):
    """The app's own view, run from the bundle (`--print-package`, src/platform/package.rs): the
    channel and version it was built with, the package type the bundler patched in, and the
    folders it reads its resources and sidecars from, which must be where they are."""
    data = binary.read_bytes() if binary.is_file() else b""
    # A binary without the flag would ignore it and start the app on this channel's real data.
    if b"--print-package" not in data:
        checks.expect(
            False, f"{binary.name} can't report its package (--print-package)"
        )
        return
    env = {
        key: value
        for key, value in os.environ.items()
        if key not in ("ANARLOG_NATIVE_RESOURCES", "APPDIR", "APPIMAGE")
    }
    if extra_env:
        env.update(extra_env)
    try:
        result = subprocess.run(
            [str(binary), "--print-package"],
            capture_output=True,
            text=True,
            env=env,
            timeout=60,
        )
        report = json.loads(result.stdout) if result.returncode == 0 else None
    except (OSError, subprocess.TimeoutExpired, json.JSONDecodeError) as error:
        result, report = None, None
        checks.expect(False, f"{binary.name} --print-package failed: {error}")
    if report is None:
        if result is not None:
            checks.expect(
                False,
                f"{binary.name} --print-package exited {result.returncode}: "
                + result.stderr.strip(),
            )
        return
    checks.equal(report["channel"], args.channel, f"{binary.name} compiled channel")
    checks.equal(report["version"], args.version, f"{binary.name} version")
    checks.equal(
        report["bundle_type"], expected["bundle_type"], f"{binary.name} package type"
    )
    for key in ["resources", "executables"]:
        checks.equal(
            Path(report[key]).resolve() if report[key] else None,
            expected[key].resolve(),
            f"{binary.name} {key} folder",
        )


def verify_macos(config, args, checks, *, packaging_dir=PACKAGING):
    packaging_path = Path(packaging_dir)
    product, exe = config["productName"], config["mainBinaryName"]
    app = args.bundle_dir / "macos" / f"{product}.app"
    contents = app / "Contents"
    info = plistlib.loads((contents / "Info.plist").read_bytes())
    expected = plistlib.loads((packaging_path / "Info.plist").read_bytes())
    expected |= {
        "CFBundleIdentifier": config["identifier"],
        "CFBundleExecutable": exe,
        "CFBundleName": product,
        "CFBundleDisplayName": product,
        "CFBundleShortVersionString": args.version,
        "CFBundleVersion": args.version,
        "LSMinimumSystemVersion": config["bundle"]["macOS"]["minimumSystemVersion"],
    }
    for key, value in expected.items():
        checks.equal(info.get(key), value, f"Info.plist {key}")
    schemes = [
        scheme
        for kind in info.get("CFBundleURLTypes", [])
        for scheme in kind["CFBundleURLSchemes"]
    ]
    checks.equal(schemes, deep_link_schemes(config), "URL schemes")
    # App launches as a regular app and toggles the Dock icon at runtime.
    checks.expect(
        "LSUIElement" not in info, "Info.plist sets LSUIElement; app must not"
    )

    binary = contents / "MacOS" / exe
    header = binary.read_bytes()[:8] if binary.is_file() else b""
    checks.equal(
        int.from_bytes(header[4:8], "little") if len(header) == 8 else None,
        MACHO_CPU[target_arch(args.target)],
        f"{binary.name} Mach-O CPU type",
    )
    for sidecar in EXTERNAL_BIN["macos"]:
        path = contents / "MacOS" / Path(sidecar).name
        checks.expect(
            path.is_file() and not path.is_symlink(), f"Missing sidecar {path}"
        )
    for framework in config["bundle"]["macOS"].get("frameworks", []):
        path = contents / "Frameworks" / Path(framework).name
        checks.expect(path.is_file(), f"Missing framework {path}")
    for destination in config["bundle"]["resources"].values():
        path = contents / "Resources" / destination
        checks.expect(path.exists(), f"Missing resource {path}")
    for destination, source in config["bundle"]["macOS"].get("files", {}).items():
        path = contents / destination
        checks.expect(source is None or path.exists(), f"Missing bundle file {path}")

    verify_macos_meeting_helpers(config, args, contents, checks)

    check_binary(
        binary,
        {
            "bundle_type": "App",
            "resources": contents / "Resources",
            "executables": contents / "MacOS",
        },
        args,
        checks,
    )

    updater = args.bundle_dir / "macos" / f"{product}.app.tar.gz"
    checks.expect(updater.is_file(), f"Missing updater artifact {updater}")
    if not args.no_sign:
        checks.expect(
            updater.with_name(updater.name + ".sig").is_file(),
            "Missing updater signature",
        )
    if "dmg" in requested_bundles(args):
        artifact(config, args, "dmg", ".dmg", checks)

    if not args.no_sign and shutil.which("codesign"):
        verify_macos_signature(config, args, app, checks, packaging_dir=packaging_path)


def verify_macos_meeting_helpers(config, args, contents, checks):
    capture_helper = contents / "MacOS" / MEETING_CAPTURE_BIN
    extension_dir = contents / "Resources" / MEETING_EXTENSION_RESOURCE
    extension_cfg = contents / "Resources" / MEETING_EXTENSION_CONFIG
    camera_app = contents / CAMERA_HELPER_DEST
    camera_bin = camera_app / CAMERA_HELPER_EXECUTABLE

    if not is_macos_direct_distribution(config, args.target):
        checks.expect(
            not capture_helper.exists(),
            f"App Store bundle must not include {capture_helper}",
        )
        checks.expect(
            not extension_dir.exists(),
            f"App Store bundle must not include {extension_dir}",
        )
        checks.expect(
            not camera_app.exists(),
            f"App Store bundle must not include {camera_app}",
        )
        return

    require_helpers = bool(getattr(args, "meeting_helpers", None)) and not args.no_sign
    if require_helpers or capture_helper.exists():
        checks.expect(
            capture_helper.is_file() and not capture_helper.is_symlink(),
            f"Missing meeting capture helper {capture_helper}",
        )
    if require_helpers or extension_dir.exists() or extension_cfg.exists():
        error = validate_native_host_config(extension_cfg, config["identifier"])
        checks.expect(error is None, error or "")
    if require_helpers or camera_app.exists():
        checks.expect(
            camera_bin.is_file() and not camera_bin.is_symlink(),
            f"Missing Anarlog Camera helper executable {camera_bin}",
        )


def verify_macos_signature(config, args, app, checks, *, packaging_dir=PACKAGING):
    result = run("codesign", "--verify", "--deep", "--strict", "--verbose=2", str(app))
    checks.expect(
        result.returncode == 0, f"codesign --verify failed: {result.stderr.strip()}"
    )
    details = run("codesign", "-dvvv", str(app)).stderr
    fields = dict(line.split("=", 1) for line in details.splitlines() if "=" in line)
    checks.equal(
        fields.get("Identifier"), config["identifier"], "Code signing identifier"
    )
    checks.expect(
        "runtime" in fields.get("CodeDirectory v", ""), "Hardened runtime is off"
    )
    entitlements = run(
        "codesign", "-d", "--entitlements", "-", "--xml", str(app)
    ).stdout
    expected = plistlib.loads(
        (Path(packaging_dir) / config["bundle"]["macOS"]["entitlements"]).read_bytes()
    )
    checks.equal(
        plistlib.loads(entitlements.encode()) if entitlements.strip() else None,
        expected,
        "Entitlements",
    )
    if args.team_id:
        requirement = run("codesign", "-d", "-r-", str(app)).stdout.strip()
        checks.equal(
            requirement.removeprefix("designated => "),
            DESIGNATED_REQUIREMENT.format(
                identifier=config["identifier"], team=args.team_id
            ),
            "Designated requirement",
        )
        checks.equal(fields.get("TeamIdentifier"), args.team_id, "Team identifier")


def check_signature(artifact_path, args, checks):
    if artifact_path and not args.no_sign:
        checks.expect(
            artifact_path.with_name(artifact_path.name + ".sig").is_file(),
            f"Missing {artifact_path}.sig",
        )


def can_run_linux_target(target):
    return sys.platform.startswith("linux") and HOST_ARCH.get(
        platform.machine().lower()
    ) == target_arch(target)


def squashfs_offset(appimage):
    max_scan = 4 * 1024 * 1024
    chunk_size = 65536
    with appimage.open("rb") as handle:
        header = handle.read(64)
        if (
            len(header) >= 64
            and header[:4] == b"\x7fELF"
            and header[4] == 2
            and header[5] == 1
        ):
            e_shoff = struct.unpack_from("<Q", header, 40)[0]
            e_shentsize, e_shnum = struct.unpack_from("<HH", header, 58)
            if e_shoff:
                candidate = e_shoff + e_shentsize * e_shnum
                handle.seek(candidate)
                if handle.read(4) == b"hsqs":
                    return candidate
        handle.seek(0)
        scanned = 0
        tail = b""
        while scanned < max_scan:
            chunk = handle.read(min(chunk_size, max_scan - scanned))
            if not chunk:
                break
            buf = tail + chunk
            index = buf.find(b"hsqs")
            if index != -1:
                return scanned - len(tail) + index
            scanned += len(chunk)
            tail = buf[-3:]
    return None


def extract_appimage(appimage, workdir, target, checks):
    extract_error = None
    if can_run_linux_target(target):
        copy = workdir / appimage.name
        shutil.copy2(appimage, copy)
        copy.chmod(copy.stat().st_mode | 0o111)
        try:
            result = subprocess.run(
                [str(copy), "--appimage-extract"],
                cwd=workdir,
                capture_output=True,
                text=True,
                timeout=120,
            )
            extracted = workdir / "squashfs-root"
            if result.returncode == 0 and extracted.is_dir():
                return extracted
            extract_error = (
                f"{appimage.name} --appimage-extract exited {result.returncode}: "
                + result.stderr.strip()
            )
        except (OSError, subprocess.TimeoutExpired) as error:
            extract_error = f"{appimage.name} --appimage-extract failed: {error}"

    unsquashfs = shutil.which("unsquashfs")
    offset = squashfs_offset(appimage)
    if unsquashfs and offset is not None:
        extracted = workdir / "squashfs-root"
        try:
            result = subprocess.run(
                [
                    unsquashfs,
                    "-no-progress",
                    "-f",
                    "-d",
                    str(extracted),
                    "-o",
                    str(offset),
                    str(appimage),
                ],
                capture_output=True,
                text=True,
                timeout=120,
            )
            if result.returncode == 0 and extracted.is_dir():
                return extracted
            extract_error = (
                f"unsquashfs exited {result.returncode}: " + result.stderr.strip()
            )
        except (OSError, subprocess.TimeoutExpired) as error:
            extract_error = f"unsquashfs failed: {error}"
    elif extract_error is None:
        reason = (
            "missing `unsquashfs`"
            if not unsquashfs
            else "could not locate SquashFS payload"
        )
        extract_error = f"Could not extract {appimage.name}: {reason}"

    checks.expect(False, extract_error)
    return None


def verify_linux_layout(root, product, exe, config, scope, checks):
    checks.expect((root / "usr/bin" / exe).is_file(), f"Missing /usr/bin/{exe}{scope}")
    for sidecar in EXTERNAL_BIN["linux"]:
        name = Path(sidecar).name
        checks.expect(
            (root / "usr/bin" / name).is_file(), f"Missing /usr/bin/{name}{scope}"
        )
    checks.expect(
        (root / "usr/lib" / product).is_dir(),
        f"Missing /usr/lib/{product}{scope}",
    )
    for destination in config["bundle"]["resources"].values():
        path = root / "usr/lib" / product / destination
        checks.expect(
            path.exists(), f"Missing resource /{path.relative_to(root)}{scope}"
        )


def verify_linux_desktop_entry(desktop, expected_exec, config, scope, checks):
    if not desktop.is_file():
        checks.expect(False, f"Missing {desktop.name}{scope}")
        return
    entry = desktop.read_text()
    checks.expect(
        f"Exec={expected_exec}" in entry.splitlines(),
        f"{desktop.name}{scope} does not have Exec={expected_exec}",
    )
    for scheme in deep_link_schemes(config):
        checks.expect(
            f"x-scheme-handler/{scheme}" in entry,
            f"{desktop.name}{scope} lacks {scheme}://",
        )


def verify_linux_appimage(config, args, appimage, checks):
    product, exe = config["productName"], config["mainBinaryName"]
    with tempfile.TemporaryDirectory() as directory:
        root = extract_appimage(appimage, Path(directory), args.target, checks)
        if root is None:
            return
        apprun = root / "AppRun"
        checks.expect(
            apprun.is_file(), f"Missing AppRun launcher file in {appimage.name}"
        )
        if apprun.is_file() and os.name != "nt":
            checks.expect(
                bool(stat.S_IMODE(apprun.stat().st_mode) & 0o111),
                f"AppRun in {appimage.name} is not executable",
            )
        scope = f" in {appimage.name}"
        verify_linux_layout(root, product, exe, config, scope, checks)
        verify_linux_desktop_entry(
            root / "usr/share/applications" / f"{product}.desktop",
            f"{exe} %u",
            config,
            scope,
            checks,
        )
        verify_linux_desktop_entry(
            root / f"{product}.desktop",
            f"{exe} %u",
            config,
            f" (top-level){scope}",
            checks,
        )
        binary = root / "usr/bin" / exe
        if can_run_linux_target(args.target):
            check_binary(
                binary,
                {
                    "bundle_type": "AppImage",
                    "resources": root / "usr/lib" / product,
                    "executables": root / "usr/bin",
                },
                args,
                checks,
                extra_env={
                    "APPDIR": str(root.resolve()),
                    "APPIMAGE": str(appimage.resolve()),
                },
            )
        else:
            data = binary.read_bytes() if binary.is_file() else b""
            checks.expect(
                b"__TAURI_BUNDLE_TYPE_VAR_APP" in data,
                f"{binary.name} in {appimage.name} lacks __TAURI_BUNDLE_TYPE_VAR_APP",
            )
            checks.expect(
                b"--print-package" in data,
                f"{binary.name} in {appimage.name} can't report its package (--print-package)",
            )


def verify_linux(config, args, checks):
    product, exe = config["productName"], config["mainBinaryName"]
    bundles = requested_bundles(args)
    if "appimage" in bundles:
        appimage = artifact(config, args, "appimage", ".AppImage", checks)
        check_signature(appimage, args, checks)
        if appimage:
            verify_linux_appimage(config, args, appimage, checks)
    if "deb" not in bundles:
        return
    deb = artifact(config, args, "deb", ".deb", checks)
    check_signature(deb, args, checks)
    if not deb:
        return

    def field(name):
        return run("dpkg-deb", "--field", str(deb), name).stdout.strip()

    deb_config = config["bundle"]["linux"]["deb"]
    checks.equal(field("Version"), args.version, "deb Version")
    checks.equal(
        [item.strip() for item in field("Depends").split(",") if item.strip()],
        deb_config["depends"],
        "deb Depends",
    )
    for relation in ["recommends", "provides", "conflicts", "replaces"]:
        checks.equal(
            [
                item.strip()
                for item in field(relation.capitalize()).split(",")
                if item.strip()
            ],
            deb_config.get(relation, []),
            f"deb {relation.capitalize()}",
        )
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        subprocess.run(["dpkg-deb", "-x", str(deb), str(root)], check=True)
        verify_linux_layout(root, product, exe, config, "", checks)
        check_binary(
            root / "usr/bin" / exe,
            {
                "bundle_type": "Deb",
                "resources": root / "usr/lib" / product,
                "executables": root / "usr/bin",
            },
            args,
            checks,
        )
        verify_linux_desktop_entry(
            root / "usr/share/applications" / f"{product}.desktop",
            f"/usr/bin/{exe} %u",
            config,
            "",
            checks,
        )


def verify_windows(config, args, checks):
    bundles = requested_bundles(args)
    if "nsis" in bundles:
        installer = artifact(config, args, "nsis", "-setup.exe", checks)
        check_signature(installer, args, checks)


def verify(args):
    config = load_config(args.channel, args.target)
    checks = Checks()
    {"macos": verify_macos, "linux": verify_linux, "windows": verify_windows}[
        platform_of(args.target)
    ](config, args, checks)
    if checks.failures:
        sys.exit("Bundle verification failed:\n- " + "\n- ".join(checks.failures))
    print(f"Verified {config['identifier']} {args.version} bundle for {args.target}")


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    commands = parser.add_subparsers(dest="command", required=True)
    for name in ["bundle", "verify"]:
        command = commands.add_parser(name)
        command.add_argument(
            "--channel", required=True, choices=["staging", "nightly", "stable"]
        )
        command.add_argument("--target", required=True)
        command.add_argument("--version", required=True)
        command.add_argument(
            "--no-sign",
            action="store_true",
            help="Built without code or updater signatures",
        )
        command.add_argument(
            "--team-id", help="Require this Developer ID designated requirement"
        )
        command.add_argument(
            "--bundles",
            help="Bundle types, e.g. app,dmg; verify checks only these "
            "(default: every type the platform builds)",
        )
        command.add_argument(
            "--meeting-helpers",
            metavar="DIR",
            type=Path,
            default=None,
            help="Directory of prepared macOS direct-distribution meeting helpers "
            "(from apps/desktop-gpui/packaging/prepare-meeting-helpers.mjs)",
        )
    commands.choices["bundle"].add_argument("--binary", required=True, type=Path)
    commands.choices["bundle"].add_argument(
        "--out", type=Path, default=REPO / "apps/desktop-gpui/target/packaging.noindex"
    )
    commands.choices["verify"].add_argument("bundle_dir", type=Path)
    args = parser.parse_args()
    {"bundle": bundle, "verify": verify}[args.command](args)


if __name__ == "__main__":
    main()
