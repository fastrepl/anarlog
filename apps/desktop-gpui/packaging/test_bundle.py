import json
import os
from pathlib import Path
import shutil
import stat
import struct
import subprocess
import sys
import tarfile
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
    desktop_entry: str | None = None,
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
    rendered_desktop = (
        desktop_entry
        if desktop_entry is not None
        else bundle.render_linux_desktop_entry(
            make_config(product=product, exe=exe), "appimage"
        )
    )
    apps_dir = root / "usr/share/applications"
    apps_dir.mkdir(parents=True, exist_ok=True)
    (apps_dir / f"{product}.desktop").write_text(rendered_desktop)
    (root / f"{product}.desktop").write_text(rendered_desktop)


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
    desktop_entry: str | None = None,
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
        desktop_entry=desktop_entry,
    )
    script = f"""#!/usr/bin/env python3
import os, shutil, sys
from pathlib import Path
if "--appimage-extract" in sys.argv:
    dest = Path.cwd() / "squashfs-root"
    if dest.exists():
        shutil.rmtree(dest)
    shutil.copytree({str(payload_dir)!r}, dest)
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
            "publisher": "Fastrepl",
            "resources": {"src/staging.icns": "icons/staging.icns"},
            "linux": {"deb": {"depends": []}},
        },
        "deepLink": {"schemes": ["anarlog-staging"]},
    }


def make_args(bundle_dir: Path, *, target="x86_64-unknown-linux-gnu"):
    return SimpleNamespace(
        channel="staging",
        target=target,
        version="1.5.0",
        no_sign=True,
        team_id=None,
        bundles="appimage",
        meeting_helpers=None,
        bundle_dir=bundle_dir,
    )


class ConfigAndGeneratorTests(unittest.TestCase):
    def test_load_config_merges_gpui_configs_without_tauri_or_cabinsketch(self):
        arm_stable = bundle.load_config("stable", "aarch64-apple-darwin")
        self.assertEqual(arm_stable["productName"], "Anarlog")
        self.assertEqual(arm_stable["mainBinaryName"], "anarlog")
        self.assertEqual(arm_stable["identifier"], "com.hyprnote.stable")
        self.assertEqual(bundle.deep_link_schemes(arm_stable), ["anarlog", "hyprnote"])
        self.assertEqual(
            arm_stable["updater"]["endpoints"],
            [
                "https://desktop.anarlog.so/update/{{target}}-{{arch}}/{{current_version}}?channel=stable"
            ],
        )
        self.assertNotIn(
            "CabinSketch-Regular.ttf", arm_stable["bundle"]["resources"].values()
        )
        self.assertNotIn(
            "CabinSketch-OFL.txt", arm_stable["bundle"]["resources"].values()
        )
        self.assertIn(
            "macos/aarch64/cloudsync.dylib",
            arm_stable["bundle"]["macOS"]["frameworks"][0],
        )
        self.assertIn(
            "Resources/mlx-swift_Cmlx.bundle/default.metallib",
            arm_stable["bundle"]["macOS"]["files"],
        )

        intel_stable = bundle.load_config("stable", "x86_64-apple-darwin")
        self.assertIn(
            "macos/x86_64/cloudsync.dylib",
            intel_stable["bundle"]["macOS"]["frameworks"][0],
        )
        self.assertNotIn(
            "Resources/mlx-swift_Cmlx.bundle/default.metallib",
            intel_stable["bundle"]["macOS"]["files"],
        )

        linux_stable = bundle.load_config("stable", "x86_64-unknown-linux-gnu")
        deb = linux_stable["bundle"]["linux"]["deb"]
        self.assertNotIn("libwebkit2gtk-4.1-0", deb["depends"])
        self.assertIn("libgtk-3-0", deb["depends"])
        self.assertEqual(deb["provides"], ["char"])
        self.assertEqual(deb["conflicts"], ["char"])
        self.assertEqual(deb["replaces"], ["char"])

    def test_build_macos_info_plist_sets_version_schemes_and_omits_lsuielement(self):
        config = bundle.load_config("stable", "aarch64-apple-darwin")
        info = bundle.build_macos_info_plist(config, "2.1.0")
        self.assertEqual(info["CFBundleIdentifier"], "com.hyprnote.stable")
        self.assertEqual(info["CFBundleExecutable"], "anarlog")
        self.assertEqual(info["CFBundleName"], "Anarlog")
        self.assertEqual(info["CFBundleDisplayName"], "Anarlog")
        self.assertEqual(info["CFBundleShortVersionString"], "2.1.0")
        self.assertEqual(info["CFBundleVersion"], "2.1.0")
        self.assertEqual(info["LSMinimumSystemVersion"], "15.0")
        self.assertEqual(
            info["CFBundleURLTypes"][0]["CFBundleURLSchemes"],
            ["anarlog", "hyprnote"],
        )
        self.assertNotIn("LSUIElement", info)

    def test_render_linux_desktop_entry_and_deb_control(self):
        config = bundle.load_config("stable", "x86_64-unknown-linux-gnu")
        deb_desktop = bundle.render_linux_desktop_entry(config, "deb")
        self.assertIn("Exec=/usr/bin/anarlog %u\n", deb_desktop)
        self.assertIn("StartupWMClass=anarlog", deb_desktop)
        self.assertIn(
            "MimeType=x-scheme-handler/anarlog;x-scheme-handler/hyprnote;", deb_desktop
        )

        appimage_desktop = bundle.render_linux_desktop_entry(config, "appimage")
        self.assertIn("Exec=anarlog %u\n", appimage_desktop)
        self.assertNotIn("Exec=/usr/bin/anarlog", appimage_desktop)
        self.assertIn("StartupWMClass=anarlog", appimage_desktop)
        self.assertIn(
            "MimeType=x-scheme-handler/anarlog;x-scheme-handler/hyprnote;",
            appimage_desktop,
        )

        with self.assertRaises(ValueError):
            bundle.render_linux_desktop_entry(config, "rpm")

        control = bundle.render_deb_control(config, "2.1.0", "amd64", 42000)
        self.assertIn("Package: anarlog\n", control)
        self.assertIn("Version: 2.1.0\n", control)
        self.assertIn("Architecture: amd64\n", control)
        self.assertIn("Provides: char\n", control)
        self.assertIn(
            "Recommends: libvulkan1, mesa-vulkan-drivers | vulkan-icd\n", control
        )
        self.assertNotIn("libwebkit2gtk", control)

    def test_render_nsis_script_handles_updater_flags_and_url_schemes(self):
        config = bundle.load_config("stable", "x86_64-pc-windows-msvc")
        script = bundle.render_nsis_script(
            config,
            "2.1.0",
            Path("/stage"),
            Path("/out/Anarlog_2.1.0_x64-setup.exe"),
            Path("/icons/icon.ico"),
        )
        for expected in (
            'Name "Anarlog"',
            'OutFile "/out/Anarlog_2.1.0_x64-setup.exe"',
            '${GetOptions} $R0 "/P" $R1',
            '${GetOptions} $R0 "/R" $R1',
            '${GetOptions} $R0 "/UPDATE" $R1',
            '${GetOptions} $R0 "/ARGS" $R1',
            'taskkill /F /IM "anarlog.exe"',
            '"Anarlog is running. Select OK to close it and continue." /SD IDOK IDOK close_app',
            'WriteRegStr HKCU "Software\\Classes\\anarlog" "URL Protocol" ""',
            'WriteRegStr HKCU "Software\\Classes\\hyprnote" "URL Protocol" ""',
            'WriteUninstaller "$INSTDIR\\uninstall.exe"',
        ):
            self.assertIn(expected, script)

    def test_render_nsis_script_removes_tauri_uninstall_entry_left_by_upgrade(self):
        config = bundle.load_config("stable", "x86_64-pc-windows-msvc")
        with tempfile.TemporaryDirectory() as tmp:
            stage = Path(tmp)
            (stage / "CabinSketch-OFL.txt").write_text("still shipped")
            script = bundle.render_nsis_script(
                config, "2.1.0", stage, Path("/out/setup.exe"), None
            )
        install = script.split('Section "Uninstall"')[0]
        tauri_key = "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Anarlog"
        gpui_key = "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\com.hyprnote.stable"

        cleanup = install.index(f'ReadRegStr $R0 HKCU "{tauri_key}" "InstallLocation"')
        self.assertLess(
            install.index(f'WriteRegStr HKCU "{gpui_key}" "UninstallString"'), cleanup
        )
        self.assertIn("StrCmp $R0 '\"$INSTDIR\"' tauri_install_found", install)
        self.assertIn(
            'StrCmp $R0 "$INSTDIR" tauri_install_found tauri_install_done', install
        )
        self.assertIn(
            "  tauri_install_found:\n"
            f'    DeleteRegKey HKCU "{tauri_key}"\n'
            '    Delete "$INSTDIR\\CabinSketch-Regular.ttf"\n'
            "  tauri_install_done:",
            install,
        )

    def test_patch_bundle_type_marker_patches_once_and_preserves_prestamped_binary(
        self,
    ):
        with tempfile.TemporaryDirectory() as tmp:
            binary = Path(tmp) / "app"
            binary.write_bytes(b"prefix__TAURI_BUNDLE_TYPE_VAR_UNKsuffix")
            self.assertTrue(bundle.patch_bundle_type_marker(binary, "nsis"))
            patched = binary.read_bytes()
            self.assertEqual(patched, b"prefix__TAURI_BUNDLE_TYPE_VAR_NSSsuffix")
            # Re-running on an already-stamped binary (e.g. Authenticode-signed Windows exe) is a no-op.
            self.assertFalse(bundle.patch_bundle_type_marker(binary, "nsis"))
            self.assertEqual(binary.read_bytes(), patched)

            missing = Path(tmp) / "missing"
            missing.write_bytes(b"no-marker-here")
            with self.assertRaises(SystemExit):
                bundle.patch_bundle_type_marker(missing, "deb")

    def test_bundle_windows_refuses_a_console_program(self):
        with tempfile.TemporaryDirectory() as tmp:
            binary = Path(tmp) / "desktop-gpui.exe"
            header = bytearray(0x200)
            header[0:2] = b"MZ"
            header[0x3C:0x40] = struct.pack("<I", 0x80)
            header[0x80:0x84] = b"PE\0\0"
            header[0x80 + 92 : 0x80 + 94] = struct.pack("<H", 3)
            binary.write_bytes(bytes(header))
            args = SimpleNamespace(binary=binary, target="x86_64-pc-windows-msvc")
            with self.assertRaises(SystemExit):
                bundle.bundle_windows({}, args, Path(tmp), {"nsis"})

    def test_sign_updater_artifact_uses_custom_signer_and_requires_non_empty_sig(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            artifact = root / "Anarlog.app.tar.gz"
            artifact.write_bytes(b"archive")
            signer = root / "fake-signer.py"
            signer.write_text(
                "#!/usr/bin/env python3\n"
                "import sys\n"
                "from pathlib import Path\n"
                "p = Path(sys.argv[1])\n"
                "p.with_name(p.name + '.sig').write_text('sig-body\\n')\n"
            )
            signer.chmod(0o755)
            sig = bundle.sign_updater_artifact(
                artifact,
                env={**os.environ, "UPDATER_SIGNER": f"{sys.executable} {signer}"},
            )
            self.assertEqual(sig, artifact.with_name(artifact.name + ".sig"))
            self.assertEqual(sig.read_text(), "sig-body\n")

    def test_bundle_linux_shared_libs_copies_libthai_transitive_and_libkeyutils_while_skipping_host_libs(
        self,
    ):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sys_lib = root / "syslib"
            sys_lib.mkdir()
            appdir = root / "Anarlog.AppDir"
            exe = appdir / "usr/bin/anarlog"
            exe.parent.mkdir(parents=True)
            exe.write_bytes(b"elf")

            libs = {}
            for name in (
                "libpango-1.0.so.0",
                "libthai.so.0",
                "libdatrie.so.1",
                "libkrb5.so.3",
                "libkeyutils.so.1",
                "libc.so.6",
                "libwayland-client.so.0",
                "libpipewire-0.3.so.0",
                "libEGL.so.1",
            ):
                path = sys_lib / name
                path.write_bytes(name.encode())
                libs[name] = path

            deps = {
                exe.name: [
                    "libpango-1.0.so.0",
                    "libkrb5.so.3",
                    "libc.so.6",
                    "libwayland-client.so.0",
                    "libpipewire-0.3.so.0",
                    "libEGL.so.1",
                ],
                "libpango-1.0.so.0": ["libthai.so.0", "libc.so.6"],
                "libthai.so.0": ["libdatrie.so.1", "libc.so.6"],
                "libdatrie.so.1": ["libc.so.6"],
                "libkrb5.so.3": ["libkeyutils.so.1", "libc.so.6"],
                "libkeyutils.so.1": ["libc.so.6"],
            }

            def fake_run(cmd, capture_output=False, text=False, check=False):
                target_name = Path(cmd[1]).name
                lines = [
                    f"\t{dep} => {libs[dep]} (0x00007f0000000000)"
                    for dep in deps.get(target_name, [])
                ]
                return mock.Mock(returncode=0, stdout="\n".join(lines) + "\n")

            def fake_which(name):
                return "/usr/bin/ldd" if name == "ldd" else None

            with (
                mock.patch.object(bundle.shutil, "which", side_effect=fake_which),
                mock.patch.object(bundle.subprocess, "run", side_effect=fake_run),
            ):
                bundle.bundle_linux_shared_libs(appdir, [exe])

            bundled = {p.name for p in (appdir / "usr/lib").iterdir()}
            self.assertEqual(
                bundled,
                {
                    "libpango-1.0.so.0",
                    "libthai.so.0",
                    "libdatrie.so.1",
                    "libkrb5.so.3",
                    "libkeyutils.so.1",
                },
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

                    elf = bytearray(128)
                    elf[0:4] = b"\x7fELF"
                    elf[4] = 2
                    elf[5] = 1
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

    def test_verify_linux_enforces_deb_absolute_and_appimage_relative_desktop_exec(
        self,
    ):
        config = make_config()
        deb_desktop = bundle.render_linux_desktop_entry(config, "deb")
        appimage_desktop = bundle.render_linux_desktop_entry(config, "appimage")

        # AppImage must reject an absolute /usr/bin Exec line.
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
                desktop_entry=deb_desktop,
            )

            checks = bundle.Checks()
            with mock.patch.object(bundle, "can_run_linux_target", return_value=True):
                bundle.verify_linux(config, make_args(bundle_dir), checks)

            self.assertTrue(
                any(
                    "Exec=anarlog-staging %u" in failure for failure in checks.failures
                ),
                checks.failures,
            )

        # .deb must accept Exec=/usr/bin/<exe> %u and reject bare Exec=<exe> %u.
        for label, rendered_desktop, expect_ok in [
            ("deb_absolute_exec", deb_desktop, True),
            ("deb_relative_exec", appimage_desktop, False),
        ]:
            with self.subTest(case=label), tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                bundle_dir = tmp_path / "bundle"
                deb_dir = bundle_dir / "deb"
                deb_dir.mkdir(parents=True)
                (deb_dir / "Anarlog Staging_1.5.0_amd64.deb").write_bytes(b"deb")

                def fake_run(*command):
                    field_name = command[-1]
                    stdout = "1.5.0\n" if field_name == "Version" else "\n"
                    return mock.Mock(returncode=0, stdout=stdout, stderr="")

                def fake_extract(cmd, check=False):
                    root = Path(cmd[-1])
                    write_fake_appdir_contents(
                        root,
                        product="Anarlog Staging",
                        exe="anarlog-staging",
                        channel="staging",
                        version="1.5.0",
                        bundle_type="Deb",
                        marker=b"__TAURI_BUNDLE_TYPE_VAR_DEB",
                        desktop_entry=rendered_desktop,
                    )
                    return mock.Mock(returncode=0)

                args = make_args(bundle_dir)
                args.bundles = "deb"
                checks = bundle.Checks()
                with (
                    mock.patch.object(bundle, "run", side_effect=fake_run),
                    mock.patch.object(
                        bundle.subprocess, "run", side_effect=fake_extract
                    ),
                    mock.patch.object(bundle, "check_binary"),
                ):
                    bundle.verify_linux(config, args, checks)

                if expect_ok:
                    self.assertEqual(checks.failures, [])
                else:
                    self.assertTrue(
                        any(
                            "Exec=/usr/bin/anarlog-staging %u" in failure
                            for failure in checks.failures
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
        helpers_dir = root / "meeting-helpers"
        helpers_dir.mkdir(parents=True, exist_ok=True)
        if include_capture:
            capture = helpers_dir / bundle.MEETING_CAPTURE_BIN
            capture.write_bytes(b"capture-bin")
            capture.chmod(0o755)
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
            cam_bin.chmod(0o755)
        return helpers_dir

    def test_clean_signed_macos_release_succeeds_without_meeting_helpers_opt_in(self):
        config = make_config()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = bundle.resolve_meeting_helpers(
                config,
                self.TARGET,
                no_sign=False,
                helpers_dir=None,
            )
            self.assertIsNone(plan["capture_bin"])
            self.assertIsNone(plan["extension_dir"])
            self.assertIsNone(plan["camera_app"])
            self.assertEqual(plan["missing"], [])

            contents = root / "Contents"
            (contents / "MacOS").mkdir(parents=True)
            signed_default_args = SimpleNamespace(
                channel="staging",
                target=self.TARGET,
                version="1.5.0",
                no_sign=False,
                meeting_helpers=None,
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
            helpers_dir = self._stage_helpers(Path(tmp))
            plan = bundle.resolve_meeting_helpers(
                config,
                self.TARGET,
                no_sign=False,
                helpers_dir=helpers_dir,
            )
            self.assertEqual(
                plan["capture_bin"], helpers_dir / bundle.MEETING_CAPTURE_BIN
            )
            self.assertEqual(
                plan["extension_dir"], helpers_dir / bundle.MEETING_EXTENSION_RESOURCE
            )
            self.assertEqual(plan["camera_app"], helpers_dir / bundle.CAMERA_HELPER_SRC)
            self.assertEqual(plan["missing"], [])

        for label, kwargs in [
            ("missing_camera", {"include_camera": False}),
            ("missing_capture", {"include_capture": False}),
            ("wrong_channel", {"native_host": "so.anarlog.browser_meeting"}),
        ]:
            with self.subTest(case=label), tempfile.TemporaryDirectory() as tmp:
                helpers_dir = self._stage_helpers(Path(tmp), **kwargs)
                with self.assertRaises(SystemExit):
                    bundle.resolve_meeting_helpers(
                        config,
                        self.TARGET,
                        no_sign=False,
                        helpers_dir=helpers_dir,
                    )

    def test_macos_no_sign_tolerates_missing_dev_helpers_and_skips_app_store(self):
        with tempfile.TemporaryDirectory() as tmp:
            helpers_dir = self._stage_helpers(
                Path(tmp),
                include_capture=True,
                include_extension=False,
                include_camera=False,
            )
            plan = bundle.resolve_meeting_helpers(
                make_config(),
                self.TARGET,
                no_sign=True,
                helpers_dir=helpers_dir,
            )
            self.assertEqual(
                plan["capture_bin"], helpers_dir / bundle.MEETING_CAPTURE_BIN
            )
            self.assertIsNone(plan["extension_dir"])
            self.assertIsNone(plan["camera_app"])

        with tempfile.TemporaryDirectory() as tmp:
            helpers_dir = self._stage_helpers(Path(tmp))
            app_store_config = {
                **make_config(),
                "identifier": bundle.APP_STORE_IDENTIFIER,
            }
            plan = bundle.resolve_meeting_helpers(
                app_store_config,
                self.TARGET,
                no_sign=False,
                helpers_dir=helpers_dir,
            )
            self.assertIsNone(plan["capture_bin"])
            self.assertIsNone(plan["extension_dir"])
            self.assertIsNone(plan["camera_app"])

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
                meeting_helpers=Path(tmp) / "helpers",
            )
            ok = bundle.Checks()
            bundle.verify_macos_meeting_helpers(
                make_config(), signed_args, contents, ok
            )
            self.assertEqual(ok.failures, [])

            app_store_checks = bundle.Checks()
            bundle.verify_macos_meeting_helpers(
                {**make_config(), "identifier": bundle.APP_STORE_IDENTIFIER},
                signed_args,
                contents,
                app_store_checks,
            )
            self.assertEqual(len(app_store_checks.failures), 3)

            cam_bin.unlink()
            missing = bundle.Checks()
            bundle.verify_macos_meeting_helpers(
                make_config(), signed_args, contents, missing
            )
            self.assertTrue(
                any("Anarlog Camera" in failure for failure in missing.failures),
                missing.failures,
            )

    @unittest.skipUnless(
        sys.platform == "darwin" and shutil.which("cc"),
        "Requires macOS + cc for native Mach-O app bundle test",
    )
    def test_bundle_macos_end_to_end_layout_helpers_and_signing_order(self):
        host_arch = bundle.HOST_ARCH[os.uname().machine.lower()]
        target = f"{host_arch}-apple-darwin"
        config = bundle.load_config("staging", target)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            # Compile a tiny real Mach-O executable that implements `--print-package`.
            src = root / "stub.c"
            src.write_text(
                r"""
#include <libgen.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
static const char MARKER[] = "__TAURI_BUNDLE_TYPE_VAR_UNK";
int main(int argc, char **argv) {
    if (argc < 2 || strcmp(argv[1], "--print-package") != 0) return 2;
    char resolved[PATH_MAX];
    if (!realpath(argv[0], resolved)) return 3;
    char macos[PATH_MAX], contents[PATH_MAX];
    strncpy(macos, resolved, sizeof(macos) - 1);
    macos[sizeof(macos) - 1] = '\0';
    char *slash = strrchr(macos, '/');
    if (slash) *slash = '\0';
    strncpy(contents, macos, sizeof(contents) - 1);
    contents[sizeof(contents) - 1] = '\0';
    slash = strrchr(contents, '/');
    if (slash) *slash = '\0';
    printf("{\"channel\":\"staging\",\"version\":\"1.5.0\",\"bundle_type\":\"App\","
           "\"resources\":\"%s/Resources\",\"executables\":\"%s\",\"marker\":\"%s\"}\n",
           contents, macos, MARKER);
    return 0;
}
"""
            )
            binary = root / "desktop-gpui"
            subprocess.run(["cc", "-O2", str(src), "-o", str(binary)], check=True)
            if host_arch == "aarch64":
                (root / "mlx.metallib").write_bytes(b"MTLB")

            sidecars_dir = root / "sidecars"
            for sidecar in bundle.EXTERNAL_BIN["macos"]:
                path = sidecars_dir / f"{sidecar}-{target}"
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(b"#!/bin/sh\nexit 0\n")
                path.chmod(0o755)

            helpers_dir = self._stage_helpers(root)
            # Record a sentinel file inside Anarlog Camera.app to prove it is copied intact and never re-signed.
            camera_sig = (
                helpers_dir
                / bundle.CAMERA_HELPER_SRC
                / "Contents/embedded.provisionprofile"
            )
            camera_sig.write_bytes(b"preserved-profile")

            release = root / "out" / target / "release"
            args = SimpleNamespace(
                channel="staging",
                target=target,
                version="1.5.0",
                binary=binary,
                no_sign=True,
                team_id=None,
                bundles="app,dmg",
                meeting_helpers=helpers_dir,
                bundle_dir=release / "bundle",
            )
            bundle.bundle_macos(
                config,
                args,
                release,
                {"app", "dmg"},
                sidecar_dirs=[sidecars_dir],
                env={**os.environ, "CI": "true"},
            )

            checks = bundle.Checks()
            bundle.verify_macos(config, args, checks)
            self.assertEqual(checks.failures, [])

            dmg_arch = "aarch64" if host_arch == "aarch64" else "x64"
            dmg = (
                release
                / "bundle"
                / "dmg"
                / f"{config['productName']}_1.5.0_{dmg_arch}.dmg"
            )
            self.assertTrue(dmg.is_file())

            app = release / "bundle" / "macos" / f"{config['productName']}.app"
            self.assertEqual(
                (
                    app
                    / "Contents/Helpers/Anarlog Camera.app/Contents/embedded.provisionprofile"
                ).read_bytes(),
                b"preserved-profile",
            )
            self.assertFalse((app / "Contents/MacOS/check-permissions").exists())

            # Verify updater tarball has exactly one top-level `.app` entry (no `._*` AppleDouble).
            tarball = (
                release / "bundle" / "macos" / f"{config['productName']}.app.tar.gz"
            )
            with tarfile.open(tarball, "r:gz") as archive:
                top_levels = {
                    Path(m.name).parts[0] for m in archive.getmembers() if m.name
                }
            self.assertEqual(top_levels, {f"{config['productName']}.app"})

            # Verify signing mode signs capture helper with entitlements and never re-signs Anarlog Camera.app.
            signed_calls = []

            def spy_codesign(path, identity, entitlements=None):
                signed_calls.append((Path(path), identity, entitlements))

            args.no_sign = False
            with (
                mock.patch.object(bundle, "codesign_target", side_effect=spy_codesign),
                mock.patch.object(bundle, "notarize_macos_app"),
                mock.patch.object(
                    bundle,
                    "sign_updater_artifact",
                    side_effect=lambda p, env=None: p.with_name(
                        p.name + ".sig"
                    ).write_text("sig"),
                ),
            ):
                bundle.bundle_macos(
                    config,
                    args,
                    release,
                    {"app"},
                    sidecar_dirs=[sidecars_dir],
                    env={
                        **os.environ,
                        "APPLE_SIGNING_IDENTITY": "Developer ID Application: Test (ABCDE12345)",
                    },
                )

            signed_paths = [str(call[0]) for call in signed_calls]
            self.assertFalse(
                any("Anarlog Camera.app" in p for p in signed_paths),
                f"Must not re-sign Anarlog Camera.app: {signed_paths}",
            )
            capture_calls = [
                c for c in signed_calls if c[0].name == bundle.MEETING_CAPTURE_BIN
            ]
            self.assertEqual(len(capture_calls), 1)
            self.assertIsNotNone(capture_calls[0][2])
            self.assertEqual(signed_calls[-1][0], app)
            self.assertIsNotNone(signed_calls[-1][2])

    def test_staged_dmg_size_mb_pads_payload_without_following_symlinks(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            external = root / "external"
            external.mkdir()
            (external / "huge.bin").write_bytes(b"\x00" * (8 * 1024 * 1024))

            stage = root / "stage"
            stage.mkdir()
            (stage / "payload.bin").write_bytes(b"\x00" * (2 * 1024 * 1024))
            (stage / "Applications").symlink_to(external)

            self.assertEqual(bundle.staged_dmg_size_mb(stage), 66)


if __name__ == "__main__":
    unittest.main()
