"""The recording journey on the real desktop app, driven through its accessibility tree.

  journey.py --app <desktop-gpui binary> --fixture <dir> --out <dir>

Run it inside session.sh. The app gets a fresh profile, goes through onboarding like a new user,
points transcription and the language model at fake_providers.py on 127.0.0.1, records a note
while the fixture's microphone and speaker tracks play into the virtual devices, and checks the
note again after a restart. Each step prints its name and saves a screenshot. A failure writes
the accessibility tree and a screenshot to <out> and exits non-zero naming the step.
"""

import argparse
import json
import os
import re
import subprocess
import sys
from contextlib import contextmanager

from a11y import Driver

TITLE = "Linux E2E meeting"
MODEL = "e2e-fake"
MIC_PHRASE = "microphone fixture"
SYSTEM_PHRASE = "system audio fixture"
SUMMARY_PHRASE = "Key points"
SENTENCES_PER_CHANNEL = 2


class StepFailed(Exception):
    pass


class Journey:
    def __init__(self, args):
        self.args = args
        self.out = os.path.abspath(args.out)
        self.profile = os.path.join(os.environ["HOME"], "anarlog-profile")
        self.base_url = f"http://127.0.0.1:{args.port}/v1"
        self.state = os.path.join(self.out, "fake-providers.json")
        self.app = None
        self.driver = None
        self.players = []
        self.count = 0
        os.makedirs(os.path.join(self.out, "steps"), exist_ok=True)

    def screenshot(self, path):
        subprocess.run(["import", "-window", "root", path], check=False)

    @contextmanager
    def step(self, name):
        self.count += 1
        slug = f"{self.count:02d}-" + re.sub(r"[^a-z0-9]+", "-", name.lower()).strip(
            "-"
        )
        print(f"step {self.count}: {name}", flush=True)
        try:
            yield
        except Exception as error:
            tree = "(the app is not running)"
            if self.driver is not None and self.app.poll() is None:
                try:
                    tree = self.driver.dump()
                except Exception as dump_error:
                    tree = f"(could not read the tree: {dump_error})"
            with open(os.path.join(self.out, f"failure-{slug}.txt"), "w") as file:
                file.write(tree)
            self.screenshot(os.path.join(self.out, f"failure-{slug}.png"))
            raise StepFailed(
                f"step {self.count} '{name}' failed: {type(error).__name__}: {error}\n"
                f"providers saw: {self.provider_summary()}\n"
                f"accessibility tree:\n{tree}"
            ) from error
        self.screenshot(os.path.join(self.out, "steps", f"{slug}.png"))

    def provider_state(self):
        try:
            with open(self.state) as file:
                return json.load(file)
        except (OSError, ValueError):
            return None

    def provider_summary(self):
        state = self.provider_state()
        if state is None:
            return "nothing"
        sessions = [
            [
                {
                    key: channel[key]
                    for key in ("speech_seconds", "peak_rms", "sentences")
                }
                for channel in session["channels"]
            ]
            for session in state["listen_sessions"]
        ]
        batches = [
            request.get("error")
            or [channel["sentences"] for channel in request["channels"]]
            for request in state["batch_requests"]
        ]
        return json.dumps(
            {
                "listen_sessions": sessions,
                "batch_sentences": batches,
                "chat_requests": len(state["chat_requests"]),
            }
        )

    def launch(self):
        env = dict(os.environ, RUST_LOG="info,tantivy=warn", ANARLOG_DISABLE_SENTRY="1")
        with open(os.path.join(self.out, "app.log"), "a") as log:
            self.app = subprocess.Popen(
                [self.args.app, "--profile", self.profile],
                stdout=log,
                stderr=subprocess.STDOUT,
                env=env,
            )
        self.driver = Driver(self.app.pid)
        self.driver.wait("window")
        self.driver.locator("window").first().maximize()

    def quit(self):
        self.open_settings()
        self.driver.press("group[name='Quit Anarlog'] button[name='Quit']")
        try:
            self.app.wait(timeout=60)
        except subprocess.TimeoutExpired:
            raise AssertionError("the app was still running 60s after Quit")
        self.driver = None

    def go_home(self, timeout=30):
        d = self.driver
        back = d.wait_until(
            "Home or a way back to it",
            lambda: next(
                (
                    selector
                    for selector in (
                        "button[name='New']",
                        "button[name='Home']",
                        "button[name='Go home']",
                    )
                    if d.exists(selector)
                ),
                None,
            ),
            timeout=timeout,
        )
        if back != "button[name='New']":
            d.press(back)
            d.wait("button[name='New']")

    def open_settings(self):
        d = self.driver
        self.go_home()
        toggle = d.wait_until(
            "the sidebar toggle",
            lambda: next(
                (
                    selector
                    for selector in (
                        "button[name='Hide sidebar']",
                        "button[name='Show sidebar']",
                    )
                    if d.exists(selector)
                ),
                None,
            ),
        )
        if toggle == "button[name='Show sidebar']":
            d.press(toggle)
        d.press("landmark[name='Workspace'] button[name='Settings']")
        d.wait("landmark[name='Settings']")

    def configure_custom_provider(self, page):
        d = self.driver
        d.press(f"list[name='AI'] button[name='{page}']")
        d.wait(f"heading[name='{page}']")
        d.press("group[name='Custom'] button[name='Set up']")
        d.type_into("group[name='Custom'] text_field[name='Base URL']", self.base_url)
        d.wait_until(
            "the base URL to be saved",
            lambda: self.field_with_value(self.base_url),
        )
        d.press("combo_box[name='Default model']")
        d.press("landmark[name='Model providers'] button[name='Custom']")
        d.press("button[name='Enter a model ID…']")
        d.type_into("text_field[name='Model']", MODEL)
        d.wait_until("the model to be saved", lambda: self.field_with_value(MODEL))

    def field_with_value(self, value):
        return any(
            field.value == value
            for field in self.driver.locator("text_field").elements()
        )

    def transcript(self):
        items = self.driver.locator("list[name='Transcript'] list_item").elements()
        return " ".join(item.name or "" for item in items)

    def wait_for_transcript(self, sentences, timeout):
        def heard():
            text = self.transcript()
            return (
                text.count(MIC_PHRASE) >= sentences
                and text.count(SYSTEM_PHRASE) >= sentences
            )

        self.driver.wait_until(
            f"{sentences} microphone and {sentences} system audio sentences in the transcript",
            heard,
            timeout=timeout,
        )

    def wait_for_summary(self, timeout):
        self.driver.wait_until(
            f"a summary containing '{SUMMARY_PHRASE}'",
            lambda: SUMMARY_PHRASE in self.driver.dump(),
            timeout=timeout,
            interval=1,
        )

    def check_summary_prompt(self):
        prompts = [
            json.dumps(request["body"].get("messages", []))
            for request in self.provider_state()["chat_requests"]
        ]
        if not any(
            MIC_PHRASE in prompt and SYSTEM_PHRASE in prompt for prompt in prompts
        ):
            raise AssertionError(
                f"no summary request to the language model carried the transcript of both channels "
                f"({len(prompts)} requests)"
            )

    def play_fixture(self):
        for track, sink in (
            ("audio_mic.mp3", os.environ["E2E_MIC_SINK"]),
            ("audio_spk.mp3", os.environ["E2E_SPEAKER_SINK"]),
        ):
            source = os.path.join(self.args.fixture, track)
            self.players.append(
                subprocess.Popen(
                    f"ffmpeg -nostdin -loglevel error -t 150 -i '{source}' -f s16le -ac 1 -ar 16000 - "
                    f"| pacat --playback --device='{sink}' --format=s16le --rate=16000 --channels=1",
                    shell=True,
                )
            )

    def stop_fixture(self):
        for player in self.players:
            player.terminate()
        self.players = []

    def run(self):
        with open(os.path.join(self.out, "fake-providers.log"), "w") as log:
            providers = subprocess.Popen(
                [
                    sys.executable,
                    os.path.join(
                        os.path.dirname(os.path.abspath(__file__)), "fake_providers.py"
                    ),
                    "--port",
                    str(self.args.port),
                    "--state",
                    self.state,
                ],
                stderr=log,
            )
        try:
            with self.step("launch the app with a fresh profile"):
                self.launch()
                self.driver.wait("heading[name='Create account']", timeout=60)

            with self.step("skip sign-in, calendar and imports in onboarding"):
                self.driver.press("heading[name='Create account'] button[name='Skip']")
                self.driver.press(
                    "heading[name='Connect calendar'] button[name='Skip']"
                )
                self.driver.press(
                    "heading[name='Bring your meeting history'] button[name='Skip']"
                )
                self.driver.press("button[name='Open Anarlog']")
                self.go_home()

            with self.step("point transcription at the local fake provider"):
                self.open_settings()
                self.configure_custom_provider("Voice")

            with self.step("point intelligence at the local fake provider"):
                self.configure_custom_provider("Intelligence")

            with self.step("create a titled note"):
                self.go_home()
                self.driver.press("button[name='New']")
                self.driver.type_into("text_field[name='Session title']", TITLE)
                self.go_home()
                self.driver.press(f"list[name='Timeline'] button[name^='{TITLE}']")
                self.driver.wait("text_field[name='Session title']")

            with self.step("start recording while the fixture plays"):
                self.play_fixture()
                self.driver.press("button[name='Record']")
                self.driver.wait("button[name='Stop']", timeout=30)
                self.go_home()
                self.driver.wait("list[name='Timeline'] button[name='Stop listening']")
                self.driver.press(f"list[name='Timeline'] button[name^='{TITLE}']")

            with self.step(
                "see the live transcript of both microphone and system audio"
            ):
                self.driver.press("tab[name='Transcript']")
                self.wait_for_transcript(SENTENCES_PER_CHANNEL, timeout=120)

            with self.step("stop recording"):
                self.driver.press("button[name='Stop']")
                self.driver.wait("button[name='Play']", timeout=60)
                self.stop_fixture()

            with self.step("see the summary from the local fake model"):
                self.driver.press("tab[name='Summary']")
                self.wait_for_summary(timeout=120)
                self.check_summary_prompt()

            with self.step("quit and reopen the app"):
                self.quit()
                self.launch()
                self.go_home(timeout=60)

            with self.step(
                "find the note with its transcript and summary after the restart"
            ):
                self.driver.press(f"list[name='Timeline'] button[name^='{TITLE}']")
                self.driver.press("tab[name='Transcript']")
                self.wait_for_transcript(SENTENCES_PER_CHANNEL, timeout=30)
                self.driver.press("tab[name='Summary']")
                self.wait_for_summary(timeout=30)

            with self.step("quit the app"):
                self.quit()
        finally:
            self.stop_fixture()
            if self.app is not None and self.app.poll() is None:
                self.app.terminate()
                try:
                    self.app.wait(timeout=20)
                except subprocess.TimeoutExpired:
                    self.app.kill()
            providers.terminate()
        print(f"journey passed; providers saw: {self.provider_summary()}", flush=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--app", required=True)
    parser.add_argument("--fixture", required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--port", type=int, default=8765)
    args = parser.parse_args()
    try:
        Journey(args).run()
    except StepFailed as failure:
        print(failure, file=sys.stderr, flush=True)
        sys.exit(1)


if __name__ == "__main__":
    main()
