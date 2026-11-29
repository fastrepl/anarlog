import json
import os
from pathlib import Path
import stat
import struct
import sys
import tempfile
import unittest
from types import SimpleNamespace
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import bundle  # noqa: E402


FAKE_PRINT_PACKAGE_SCRIPT = """#!/usr/bin/env python3
import json
import os
import sys
from pathlib import Path

if "--print-package" not in sys.argv:
    sys.exit(2)

# Mirror platform/package.rs: `APPDIR` and executable path determine resources & executables.
exe = Path(sys.argv[0]).resolve()
executables = exe.parent
product = os.environ.get("TEST_PRODUCT", "Anarlog Staging")
beside = executables.parent / "lib" / product
if beside.is_dir():
    resources = beside
else:
    appdir = Path(os.environ.get("APPDIR", "/"))
    resources = appdir / "usr" / "lib" / product

env_log = os.environ.get("TEST_ENV_LOG")
if env_log:
    Path(env_log).write_text(json.dumps({
        "APPDIR": os.environ.get("APPDIR"),
        "APPIMAGE": os.environ.get("APPIMAGE"),
        "ANARLOG_NATIVE_RESOURCES": os.environ.get("ANARLOG_NATIVE_RESOURCES"),
    }))

print(json.dumps({
    "channel": os.environ.get("TEST_CHANNEL", "staging"),
    "version": os.environ.get("TEST_VERSION", "1.5.0"),
    "bundle_type": os.environ.get("TEST_BUNDLE_TYPE"),
    "resources": str(resources),
    "executables": str(executables),
    "seen_appdir": os.environ.get("APPDIR"),
    "seen_appimage": os.environ.get("APPIMAGE"),
    "seen_native_resources": os.environ.get("ANARLOG_NATIVE_RESOURCES"),
}))
"""


def write_fake_appdir_contents(
    root: Path,
    *,
    product: str,
    exe: str,
    channel: str,
    version: str,
    bundle_type: str | None,
    marker: bytes = b"__TAURI_BUNDLE_TYPE_VAR_APP",
    include_sidecar: bool = True,
    include_resource: bool = True,
    apprun_mode: int = 0o755,
    apprun_is_dir: bool = False,
):
    root.mkdir(parents=True, exist_ok=True)
    apprun = root / "AppRun"
    if apprun_is_dir:
        apprun.mkdir(parents=True, exist_ok=True)
    else:
        apprun.write_text("#!/bin/sh\nexit 0\n")
        apprun.chmod(apprun_mode)
    usr_bin = root / "usr/bin"
    usr_bin.mkdir(parents=True, exist_ok=True)
    binary = usr_bin / exe
    script = (
        FAKE_PRINT_PACKAGE_SCRIPT.replace(
            'os.environ.get("TEST_PRODUCT", "Anarlog Staging")', repr(product)
        )
        .replace('os.environ.get("TEST_CHANNEL", "staging")', repr(channel))
        .replace('os.environ.get("TEST_VERSION", "1.5.0")', repr(version))
        .replace('os.environ.get("TEST_BUNDLE_TYPE")', repr(bundle_type))
        + f"\n# {marker.decode('ascii', errors='replace')}\n"
    )
    binary.write_text(script)
    binary.chmod(0o755)
    if include_sidecar:
        for sidecar in bundle.EXTERNAL_BIN["linux"]:
            path = usr_bin / Path(sidecar).name
            path.write_text("#!/bin/sh\nexit 0\n")
            path.chmod(0o755)
    if include_resource:
        res_dir = root / "usr/lib" / product / "icons"
        res_dir.mkdir(parents=True, exist_ok=True)
        (res_dir / "staging.icns").write_bytes(b"icns")


def write_self_extracting_appimage(
    path: Path,
    *,
    product: str,
    exe: str,
    channel: str,
    version: str,
    bundle_type: str | None = "AppImage",
    include_sidecar: bool = True,
    include_resource: bool = True,
    apprun_mode: int = 0o755,
    apprun_is_dir: bool = False,
):
    payload_dir = path.parent / "_payload_src"
    payload_dir.mkdir(parents=True, exist_ok=True)
    write_fake_appdir_contents(
        payload_dir,
        product=product,
        exe=exe,
        channel=channel,
        version=version,
        bundle_type=bundle_type,
        include_sidecar=include_sidecar,
        include_resource=include_resource,
        apprun_mode=apprun_mode,
        apprun_is_dir=apprun_is_dir,
    )
    script = f"""#!/usr/bin/env python3
import os, shutil, sys
from pathlib import Path
if "--appimage-extract" in sys.argv:
    dest = Path.cwd() / "squashfs-root"
    if dest.exists():
        shutil.rmtree(dest)
    shutil.copytree({str(payload_dir)!r}, dest)
    # Record APPDIR/APPIMAGE check if invoked with --print-package directly
    sys.exit(0)
sys.exit(1)
"""
    path.write_text(script)
    path.chmod(0o644)


def make_config(product="Anarlog Staging", exe="anarlog-staging"):
    return {
        "productName": product,
        "mainBinaryName": exe,
        "identifier": "com.hyprnote.staging",
        "bundle": {
            "resources": {"src/staging.icns": "icons/staging.icns"},
            "linux": {"deb": {"depends": []}},
        },
        "plugins": {"deep-link": {"desktop": {"schemes": ["anarlog-staging"]}}},
    }


def make_args(bundle_dir: Path, *, target="x86_64-unknown-linux-gnu"):
    return SimpleNamespace(
        channel="staging",
        target=target,
        version="1.5.0",
        no_sign=True,
        team_id=None,
        bundles="appimage",
        bundle_dir=bundle_dir,
    )


class VerifyLinuxAppImageTests(unittest.TestCase):
    def test_host_arch_extract_verifies_appimage_and_preserves_artifact_mode(self):
        with tempfile.TemporaryDirectory() as tmp:
            bundle_dir = Path(tmp) / "bundle"
            appimage_dir = bundle_dir / "appimage"
            appimage_dir.mkdir(parents=True)
            appimage = appimage_dir / "Anarlog Staging_1.5.0_amd64.AppImage"
            write_self_extracting_appimage(
                appimage,
                product="Anarlog Staging",
                exe="anarlog-staging",
                channel="staging",
                version="1.5.0",
                bundle_type="AppImage",
            )
            before_mode = stat.S_IMODE(appimage.stat().st_mode)
            self.assertEqual(before_mode, 0o644)

            checks = bundle.Checks()
            seen_env = {}
            real_check_binary = bundle.check_binary

            def spy_check_binary(binary, expected, args, chk, extra_env=None):
                seen_env["extra_env"] = extra_env
                # Also execute the binary directly to inspect what env vars reached it.
                real_check_binary(binary, expected, args, chk, extra_env=extra_env)

            env_log = Path(tmp) / "env.json"
            with (
                mock.patch.dict(
                    os.environ,
                    {
                        "ANARLOG_NATIVE_RESOURCES": "/stale/resources",
                        "APPDIR": "/stale/appdir",
                        "APPIMAGE": "/stale/appimage",
                        "TEST_ENV_LOG": str(env_log),
                    },
                ),
                mock.patch.object(bundle, "can_run_linux_target", return_value=True),
                mock.patch.object(bundle, "check_binary", side_effect=spy_check_binary),
            ):
                bundle.verify_linux(
                    make_config(),
                    make_args(bundle_dir),
                    checks,
                )

            self.assertEqual(checks.failures, [])
            self.assertEqual(stat.S_IMODE(appimage.stat().st_mode), 0o644)
            self.assertIsNotNone(seen_env["extra_env"])
            self.assertTrue(seen_env["extra_env"]["APPDIR"].endswith("squashfs-root"))
            self.assertEqual(
                Path(seen_env["extra_env"]["APPIMAGE"]), appimage.resolve()
            )
            child_env = json.loads(env_log.read_text())
            self.assertEqual(child_env["APPDIR"], seen_env["extra_env"]["APPDIR"])
            self.assertEqual(child_env["APPIMAGE"], seen_env["extra_env"]["APPIMAGE"])
            self.assertIsNone(child_env["ANARLOG_NATIVE_RESOURCES"])

    def test_host_arch_reports_unpatched_marker_missing_sidecar_and_missing_resource(
        self,
    ):
        with tempfile.TemporaryDirectory() as tmp:
            bundle_dir = Path(tmp) / "bundle"
            appimage_dir = bundle_dir / "appimage"
            appimage_dir.mkdir(parents=True)
            appimage = appimage_dir / "Anarlog Staging_1.5.0_amd64.AppImage"
            write_self_extracting_appimage(
                appimage,
                product="Anarlog Staging",
                exe="anarlog-staging",
                channel="staging",
                version="1.5.0",
                bundle_type=None,
                include_sidecar=False,
                include_resource=False,
            )

            checks = bundle.Checks()
            with mock.patch.object(bundle, "can_run_linux_target", return_value=True):
                bundle.verify_linux(
                    make_config(),
                    make_args(bundle_dir),
                    checks,
                )

            joined = "\n".join(checks.failures)
            self.assertIn("package type", joined)
            self.assertIn("anarlog-cli", joined)
            self.assertIn("Missing /usr/lib/Anarlog Staging", joined)

    def test_cross_arch_unsquashfs_fallback_checks_offset_and_bundle_marker(self):
        for marker, expect_ok in [
            (b"__TAURI_BUNDLE_TYPE_VAR_APP", True),
            (b"__TAURI_BUNDLE_TYPE_VAR_UNK", False),
        ]:
            with self.subTest(marker=marker):
                with tempfile.TemporaryDirectory() as tmp:
                    tmp_path = Path(tmp)
                    bundle_dir = tmp_path / "bundle"
                    appimage_dir = bundle_dir / "appimage"
                    appimage_dir.mkdir(parents=True)
                    appimage = appimage_dir / "Anarlog Staging_1.5.0_aarch64.AppImage"

                    # Construct minimal ELF64 little-endian header: e_shoff=64, e_shentsize=64, e_shnum=1 -> offset=128
                    elf = bytearray(128)
                    elf[0:4] = b"\x7fELF"
                    elf[4] = 2  # ELFCLASS64
                    elf[5] = 1  # ELFDATA2LSB
                    struct.pack_into("<Q", elf, 40, 64)
                    struct.pack_into("<HH", elf, 58, 64, 1)
                    appimage.write_bytes(
                        bytes(elf) + b"hsqs_synthetic_squashfs_payload"
                    )

                    payload_dir = tmp_path / "payload"
                    write_fake_appdir_contents(
                        payload_dir,
                        product="Anarlog Staging",
                        exe="anarlog-staging",
                        channel="staging",
                        version="1.5.0",
                        bundle_type="AppImage",
                        marker=marker,
                    )

                    bin_dir = tmp_path / "fakebin"
                    bin_dir.mkdir()
                    offset_log = tmp_path / "seen_offset.txt"
                    fake_unsquashfs = bin_dir / "unsquashfs"
                    fake_unsquashfs.write_text(
                        f"""#!/usr/bin/env python3
import shutil, sys
from pathlib import Path
args = sys.argv[1:]
dest = Path(args[args.index("-d") + 1])
offset = args[args.index("-o") + 1]
Path({str(offset_log)!r}).write_text(offset)
if dest.exists():
    shutil.rmtree(dest)
shutil.copytree({str(payload_dir)!r}, dest)
"""
                    )
                    fake_unsquashfs.chmod(0o755)

                    checks = bundle.Checks()
                    with (
                        mock.patch.dict(
                            os.environ,
                            {"PATH": f"{bin_dir}:{os.environ.get('PATH', '')}"},
                        ),
                        mock.patch.object(
                            bundle, "can_run_linux_target", return_value=False
                        ),
                    ):
                        bundle.verify_linux(
                            make_config(),
                            make_args(bundle_dir, target="aarch64-unknown-linux-gnu"),
                            checks,
                        )

                    self.assertEqual(offset_log.read_text(), "128")
                    if expect_ok:
                        self.assertEqual(checks.failures, [])
                    else:
                        self.assertTrue(
                            any(
                                "__TAURI_BUNDLE_TYPE_VAR_APP" in failure
                                for failure in checks.failures
                            ),
                            checks.failures,
                        )

    def test_rejects_non_executable_or_directory_apprun(self):
        for label, kwargs, expected_fragment in [
            ("non_executable", {"apprun_mode": 0o644}, "not executable"),
            (
                "directory",
                {"apprun_is_dir": True},
                "Missing AppRun launcher file",
            ),
        ]:
            with self.subTest(case=label):
                with tempfile.TemporaryDirectory() as tmp:
                    bundle_dir = Path(tmp) / "bundle"
                    appimage_dir = bundle_dir / "appimage"
                    appimage_dir.mkdir(parents=True)
                    appimage = appimage_dir / "Anarlog Staging_1.5.0_amd64.AppImage"
                    write_self_extracting_appimage(
                        appimage,
                        product="Anarlog Staging",
                        exe="anarlog-staging",
                        channel="staging",
                        version="1.5.0",
                        bundle_type="AppImage",
                        **kwargs,
                    )

                    checks = bundle.Checks()
                    with mock.patch.object(
                        bundle, "can_run_linux_target", return_value=True
                    ):
                        bundle.verify_linux(
                            make_config(),
                            make_args(bundle_dir),
                            checks,
                        )

                    self.assertTrue(
                        any(
                            expected_fragment in failure for failure in checks.failures
                        ),
                        checks.failures,
                    )


class MacOsMeetingHelperBundlingTests(unittest.TestCase):
    TARGET = "aarch64-apple-darwin"
    EXT_ID = "abcdefghijklmnopabcdefghijklmnop"

    def _stage_helpers(
        self,
        root: Path,
        *,
        native_host: str = "so.anarlog.staging.browser_meeting",
        include_capture: bool = True,
        include_extension: bool = True,
        include_camera: bool = True,
    ):
        tauri_dir = root / "src-tauri"
        helpers_dir = root / "meeting-helpers"
        tauri_dir.mkdir(parents=True, exist_ok=True)
        helpers_dir.mkdir(parents=True, exist_ok=True)
        if include_capture:
            sidecar = tauri_dir / f"{bundle.MEETING_CAPTURE_BIN}-{self.TARGET}"
            sidecar.parent.mkdir(parents=True, exist_ok=True)
            sidecar.write_bytes(b"capture-bin")
        if include_extension:
            ext_dir = helpers_dir / bundle.MEETING_EXTENSION_RESOURCE
            ext_dir.mkdir(parents=True, exist_ok=True)
            (ext_dir / "native-host.json").write_text(
                json.dumps(
                    {
                        "version": 1,
                        "extensionId": self.EXT_ID,
                        "nativeHost": native_host,
                    }
                )
            )
        if include_camera:
            cam_bin = (
                helpers_dir / bundle.CAMERA_HELPER_SRC / bundle.CAMERA_HELPER_EXECUTABLE
            )
            cam_bin.parent.mkdir(parents=True, exist_ok=True)
            cam_bin.write_bytes(b"camera-bin")
        return tauri_dir, helpers_dir

    def test_clean_signed_macos_release_succeeds_without_meeting_helpers_opt_in(self):
        config = make_config()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tauri_dir, helpers_dir = self._stage_helpers(
                root,
                include_capture=False,
                include_extension=False,
                include_camera=False,
            )
            plan = bundle.resolve_meeting_helpers(
                config,
                self.TARGET,
                no_sign=False,
                include_meeting_helpers=False,
                tauri_dir=tauri_dir,
                helpers_dir=helpers_dir,
            )
            self.assertEqual(plan["external_bin"], [])
            self.assertEqual(plan["resources"], {})
            self.assertEqual(plan["macos_files"], {})
            self.assertEqual(plan["missing"], [])

            contents = root / "Contents"
            (contents / "MacOS").mkdir(parents=True)
            signed_default_args = SimpleNamespace(
                channel="staging",
                target=self.TARGET,
                version="1.5.0",
                no_sign=False,
                meeting_helpers=False,
            )
            ok = bundle.Checks()
            bundle.verify_macos_meeting_helpers(
                config, signed_default_args, contents, ok
            )
            self.assertEqual(ok.failures, [])

            # Even without --meeting-helpers, a broken extension directory still fails verification.
            (contents / "Resources" / bundle.MEETING_EXTENSION_RESOURCE).mkdir(
                parents=True
            )
            bad = bundle.Checks()
            bundle.verify_macos_meeting_helpers(
                config, signed_default_args, contents, bad
            )
            self.assertEqual(len(bad.failures), 1)

    def test_macos_direct_distribution_resolves_all_helpers_and_fails_closed_when_signed(
        self,
    ):
        config = make_config()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tauri_dir, helpers_dir = self._stage_helpers(root)
            plan = bundle.resolve_meeting_helpers(
                config,
                self.TARGET,
                no_sign=False,
                include_meeting_helpers=True,
                tauri_dir=tauri_dir,
                helpers_dir=helpers_dir,
            )
            self.assertEqual(plan["external_bin"], [bundle.MEETING_CAPTURE_BIN])
            self.assertEqual(
                list(plan["resources"].values()), [bundle.MEETING_EXTENSION_RESOURCE]
            )
            self.assertIn(bundle.CAMERA_HELPER_DEST, plan["macos_files"])
            self.assertEqual(plan["missing"], [])

        # Missing camera or mismatched channel config must fail closed in release mode.
        for label, kwargs in [
            ("missing_camera", {"include_camera": False}),
            ("missing_capture", {"include_capture": False}),
            ("wrong_channel", {"native_host": "so.anarlog.browser_meeting"}),
        ]:
            with self.subTest(case=label), tempfile.TemporaryDirectory() as tmp:
                tauri_dir, helpers_dir = self._stage_helpers(Path(tmp), **kwargs)
                with self.assertRaises(SystemExit):
                    bundle.resolve_meeting_helpers(
                        config,
                        self.TARGET,
                        no_sign=False,
                        include_meeting_helpers=True,
                        tauri_dir=tauri_dir,
                        helpers_dir=helpers_dir,
                    )

    def test_macos_no_sign_tolerates_missing_dev_helpers_and_skips_app_store(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tauri_dir, helpers_dir = self._stage_helpers(
                root,
                include_capture=True,
                include_extension=False,
                include_camera=False,
            )
            plan = bundle.resolve_meeting_helpers(
                make_config(),
                self.TARGET,
                no_sign=True,
                include_meeting_helpers=True,
                tauri_dir=tauri_dir,
                helpers_dir=helpers_dir,
            )
            self.assertEqual(plan["external_bin"], [bundle.MEETING_CAPTURE_BIN])
            self.assertEqual(plan["resources"], {})
            self.assertEqual(plan["macos_files"], {})

        # App Store builds skip all meeting helpers even when staged on disk.
        with tempfile.TemporaryDirectory() as tmp:
            tauri_dir, helpers_dir = self._stage_helpers(Path(tmp))
            app_store_config = {
                **make_config(),
                "identifier": bundle.APP_STORE_IDENTIFIER,
            }
            plan = bundle.resolve_meeting_helpers(
                app_store_config,
                self.TARGET,
                no_sign=False,
                include_meeting_helpers=True,
                tauri_dir=tauri_dir,
                helpers_dir=helpers_dir,
            )
            self.assertEqual(plan["external_bin"], [])
            self.assertEqual(plan["resources"], {})
            self.assertEqual(plan["macos_files"], {})

    def test_verify_macos_meeting_helpers_enforces_direct_vs_app_store_layout(self):
        with tempfile.TemporaryDirectory() as tmp:
            contents = Path(tmp) / "Contents"
            (contents / "MacOS").mkdir(parents=True)
            (contents / "MacOS/anarlog-meeting-capture").write_bytes(b"bin")
            ext_cfg = contents / "Resources" / bundle.MEETING_EXTENSION_CONFIG
            ext_cfg.parent.mkdir(parents=True)
            ext_cfg.write_text(
                json.dumps(
                    {
                        "version": 1,
                        "extensionId": self.EXT_ID,
                        "nativeHost": "so.anarlog.staging.browser_meeting",
                    }
                )
            )
            cam_bin = (
                contents / bundle.CAMERA_HELPER_DEST / bundle.CAMERA_HELPER_EXECUTABLE
            )
            cam_bin.parent.mkdir(parents=True)
            cam_bin.write_bytes(b"cam")

            signed_args = SimpleNamespace(
                channel="staging",
                target=self.TARGET,
                version="1.5.0",
                no_sign=False,
                meeting_helpers=True,
            )
            ok = bundle.Checks()
            bundle.verify_macos_meeting_helpers(
                make_config(), signed_args, contents, ok
            )
            self.assertEqual(ok.failures, [])

            # App Store verification fails if helpers leaked into the bundle.
            app_store_checks = bundle.Checks()
            bundle.verify_macos_meeting_helpers(
                {**make_config(), "identifier": bundle.APP_STORE_IDENTIFIER},
                signed_args,
                contents,
                app_store_checks,
            )
            self.assertEqual(len(app_store_checks.failures), 3)

            # Removing camera helper fails signed direct-distribution verification.
            cam_bin.unlink()
            missing = bundle.Checks()
            bundle.verify_macos_meeting_helpers(
                make_config(), signed_args, contents, missing
            )
            self.assertTrue(
                any("Anarlog Camera" in failure for failure in missing.failures),
                missing.failures,
            )


if __name__ == "__main__":
    unittest.main()
