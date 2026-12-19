import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path


def capture(root, scene, out):
    app = root / "apps/desktop"
    if not (app / "tests/screens.rs").exists():
        app = root / "apps/desktop-gpui"
    screens = (app / "tests/screens.rs").read_text()
    anchor = "    seed(&runtime, &out);"
    if screens.count(anchor) != 1:
        raise SystemExit("Review the release's screens harness: seed hook changed")
    hook = """
    if std::env::var_os("NEWSLETTER_SCENE").is_some() {
        newsletter(&mut cx, window, &runtime, profile.path(), &out);
        return;
    }
"""
    target = screens.replace(anchor, hook + anchor)
    (app / "tests/newsletter.rs").write_text(
        target + '\ninclude!(env!("NEWSLETTER_SCENE"));\n'
    )
    with (app / "Cargo.toml").open("a") as manifest:
        manifest.write('\n[[test]]\nname = "newsletter"\nharness = false\n')
    env = {
        **os.environ,
        "TZ": "UTC",
        "NEWSLETTER_SCENE": str(scene.resolve(strict=True)),
        "ANLG_SCREENS_DIR": str(out.resolve()),
        "ANLG_SCREENS_ONLY": "newsletter",
        "CARGO_PROFILE_TEST_DEBUG": "0",
    }
    subprocess.run(
        ["cargo", "test", "--locked", "--test", "newsletter"],
        cwd=app,
        env=env,
        check=True,
    )


if __name__ == "__main__":
    version, scene, out = sys.argv[1:]
    if not re.fullmatch(r"\d+\.\d+\.\d+", version):
        raise SystemExit("Expected a stable version like 2.0.15")
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp) / "release"
        subprocess.run(
            [
                "git",
                "worktree",
                "add",
                "--detach",
                root,
                f"refs/tags/desktop_v{version}",
            ],
            check=True,
        )
        try:
            capture(root, Path(scene), Path(out))
        finally:
            subprocess.run(["git", "worktree", "remove", "--force", root], check=True)
