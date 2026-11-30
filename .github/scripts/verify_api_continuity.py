#!/usr/bin/env python3
"""Exercise real AI requests through replacement, rollback, and repeated drain on Fly."""

import argparse
import asyncio
import json
import re
import time
import tempfile
import wave
import uuid
from pathlib import Path

import httpx
from websockets.asyncio.client import connect

import deploy_api_drain as deploy
import prepare_api_service_secrets as secrets_config


def event(stage, **details):
    print(json.dumps({"time": time.time(), "stage": stage, **details}), flush=True)


async def authenticate(client, secrets_file, email):
    secrets = {
        entry["key"]: entry["value"]
        for entry in json.loads(Path(secrets_file).read_text())
    }
    base = secrets["SUPABASE_URL"].rstrip("/")
    key = secrets["SUPABASE_SERVICE_ROLE_KEY"]
    response = await client.post(
        base + "/auth/v1/admin/generate_link",
        headers={"apikey": key, "Authorization": "Bearer " + key},
        json={"type": "magiclink", "email": email},
    )
    if response.status_code != 200:
        raise RuntimeError(f"QA link generation HTTP {response.status_code}")
    link = response.json()
    token_hash = link.get("hashed_token") or link.get("properties", {}).get(
        "hashed_token"
    )
    response = await client.post(
        base + "/auth/v1/verify",
        headers={"apikey": secrets["SUPABASE_ANON_KEY"]},
        json={"type": "magiclink", "token_hash": token_hash},
    )
    if response.status_code != 200:
        raise RuntimeError(f"QA sign-in HTTP {response.status_code}")
    return response.json()["access_token"]


class Traffic:
    def __init__(self, base, token, audio, gateway=False):
        self.base = base
        self.gateway = gateway
        self.business_reads = 0
        self.headers = {"Authorization": "Bearer " + token}
        self.audio = audio
        self.streams = []
        self.tasks = []
        self.errors = []
        self.closing = False
        self.draining_direct = False
        self.draining_confirmed = False
        self.health = 0
        self.llms = 0
        self.llm_replays = 0

    async def record(self, machine_id):
        socket = await connect(
            self.base.replace("https:", "wss:").replace("http:", "ws:")
            + "/listen?provider=deepgram&model=nova-3&encoding=linear16&sample_rate=16000&channels=1&language=en&interim_results=true",
            additional_headers={**self.headers, "fly-force-instance-id": machine_id},
            open_timeout=30,
            close_timeout=10,
        )
        state = {
            "id": machine_id,
            "transcripts": 0,
            "last_transcript": time.monotonic(),
            "sent_bytes": 0,
            "closed": False,
        }
        self.streams.append((socket, state))

        async def send():
            offset = 0
            try:
                while not self.closing:
                    chunk = self.audio[offset : offset + 3200]
                    await socket.send(chunk)
                    state["sent_bytes"] += len(chunk)
                    offset = (offset + len(chunk)) % len(self.audio)
                    await asyncio.sleep(0.1)
            except Exception as error:
                if not self.closing:
                    self.errors.append(f"{machine_id} sender: {type(error).__name__}")

        async def receive():
            try:
                async for raw in socket:
                    message = json.loads(raw)
                    if any(
                        item.get("transcript", "").strip()
                        for item in message.get("channel", {}).get("alternatives", [])
                    ):
                        state["transcripts"] += 1
                        state["last_transcript"] = time.monotonic()
                    if message.get("type") == "Error":
                        self.errors.append(f"{machine_id} provider error")
            except Exception as error:
                if not self.closing:
                    self.errors.append(f"{machine_id} receiver: {type(error).__name__}")
            finally:
                state["closed"] = True
                if not self.closing:
                    self.errors.append(f"{machine_id} closed before QA finished")

        self.tasks.extend([asyncio.create_task(send()), asyncio.create_task(receive())])
        deadline = time.monotonic() + 45
        while state["transcripts"] == 0:
            self.check()
            if time.monotonic() > deadline:
                raise RuntimeError("No initial transcript from " + machine_id)
            await asyncio.sleep(1)
        event("recording", machine=machine_id)

    def check(self):
        for _, state in self.streams:
            if state["closed"] or time.monotonic() - state["last_transcript"] > 60:
                raise RuntimeError("Recording continuity failed on " + state["id"])
        if self.errors:
            raise RuntimeError(self.errors[0])

    async def requests(self):
        # Readiness deliberately becomes 503 while draining; probe client liveness here.
        async with httpx.AsyncClient(timeout=60) as client:

            async def health():
                while not self.closing:
                    try:
                        response = await client.get(self.base + "/health", timeout=15)
                        if response.status_code != 200:
                            self.errors.append(f"health HTTP {response.status_code}")
                        self.health += 1
                    except Exception as error:
                        self.errors.append("health: " + type(error).__name__)
                    await asyncio.sleep(2)

            async def llm():
                while not self.closing:
                    started_while_draining = self.draining_confirmed
                    try:
                        async with client.stream(
                            "POST",
                            self.base + "/llm/chat/completions",
                            headers=self.headers,
                            json={
                                "messages": [
                                    {
                                        "role": "user",
                                        "content": "Count from 1 to 100, one number per line.",
                                    }
                                ],
                                "stream": True,
                                "max_tokens": 500,
                            },
                        ) as response:
                            if (
                                self.draining_direct
                                and response.status_code == 503
                                and response.headers.get("fly-replay")
                                == "elsewhere=true"
                            ):
                                self.llm_replays += 1
                            elif started_while_draining:
                                self.errors.append(
                                    f"LLM accepted during drain HTTP {response.status_code}"
                                )
                            else:
                                if response.status_code != 200:
                                    self.errors.append(
                                        f"LLM HTTP {response.status_code}"
                                    )
                                done = False
                                async for line in response.aiter_lines():
                                    done |= "[DONE]" in line
                                if not done:
                                    self.errors.append("LLM missing final DONE")
                                self.llms += int(done)
                    except Exception as error:
                        self.errors.append("LLM: " + type(error).__name__)
                    await asyncio.sleep(2)

            async def business_reads():
                while not self.closing:
                    for path in ["/nango/connections", "/subscription/can-start-trial"]:
                        try:
                            response = await client.get(
                                self.base + path, headers=self.headers
                            )
                            if response.status_code != 200:
                                self.errors.append(
                                    f"{path} HTTP {response.status_code}"
                                )
                            else:
                                self.business_reads += 1
                        except Exception as error:
                            self.errors.append(f"{path}: {type(error).__name__}")
                    await asyncio.sleep(2)

            tasks = [health(), llm()]
            if self.gateway:
                tasks.append(business_reads())
            await asyncio.gather(*tasks)

    async def hold(self, seconds, stage):
        for elapsed in range(seconds):
            self.check()
            if elapsed % 30 == 0:
                event(
                    stage,
                    elapsed=elapsed,
                    health=self.health,
                    llms=self.llms,
                    streams=[
                        {
                            key: value
                            for key, value in state.items()
                            if key != "last_transcript"
                        }
                        for _, state in self.streams
                    ],
                )
            await asyncio.sleep(1)
        self.check()

    async def close(self):
        self.closing = True
        for socket, _ in self.streams:
            await socket.close()
        for task in self.tasks:
            task.cancel()
        await asyncio.gather(*self.tasks, return_exceptions=True)


async def command(*args):
    process = await asyncio.create_subprocess_exec(
        *args, stdout=asyncio.subprocess.PIPE
    )
    output, _ = await process.communicate()
    if process.returncode:
        raise RuntimeError(f"{args[0]} {args[1]} failed")
    return output.decode().strip()


def fixture_audio():
    with wave.open("crates/data/src/english_1/audio.wav") as source:
        if (source.getnchannels(), source.getsampwidth(), source.getframerate()) != (
            1,
            2,
            16000,
        ):
            raise RuntimeError("Unexpected fixture audio format")
        return source.readframes(source.getnframes())


async def verify_isolated_drain(args, token, audio, *, stop_timeout=90):
    # The exact production image runs on loopback, with no customer ingress or cleanup worker.
    await command("flyctl", "auth", "docker")
    await command("docker", "pull", args.image)
    name = "anlg-drain-qa-" + uuid.uuid4().hex
    values = secrets_config.select("ai", json.loads(Path(args.secrets).read_text()), [])
    values.update(
        ANARLOG_SERVICE="ai", PORT="3001", ANARLOG_ATTACHMENT_BACKUP_GC_ENABLED="false"
    )
    traffic = monitor = None
    created = False
    with tempfile.NamedTemporaryFile(mode="w") as env_file:
        for key, value in values.items():
            env_file.write(
                key + "=" + value.replace("\n", "\\n").replace("\r", "") + "\n"
            )
        env_file.flush()
        try:
            await command(
                "docker",
                "create",
                "--name",
                name,
                "--env-file",
                env_file.name,
                "--publish",
                "127.0.0.1::3001",
                args.image,
            )
            created = True
            await command("docker", "start", name)
            address = await command("docker", "port", name, "3001/tcp")
            if (
                not address.startswith("127.0.0.1:")
                or not address.split(":")[1].isdigit()
            ):
                raise RuntimeError("Isolated runtime must bind only to loopback")
            base = "http://" + address
            async with httpx.AsyncClient(timeout=5) as client:
                deadline = time.monotonic() + 90
                while True:
                    try:
                        response = await client.get(base + "/health")
                        if response.status_code == 200:
                            break
                    except httpx.HTTPError:
                        pass
                    if time.monotonic() >= deadline:
                        raise RuntimeError("Isolated runtime did not become ready")
                    await asyncio.sleep(1)
                traffic = Traffic(base, token, audio)
                await traffic.record(name)
                monitor = asyncio.create_task(traffic.requests())
                await traffic.hold(5, "isolated_recording")
                # Without Fly Proxy in front of this single loopback container,
                # new streaming LLM requests during drain return 503 + fly-replay.
                traffic.draining_direct = True
                await command("docker", "kill", "--signal", "SIGUSR1", name)
                response = await client.get(base + "/drain")
                response.raise_for_status()
                drain = response.json()
                active_streams = drain.get("active_streams")
                if (
                    drain.get("draining") is not True
                    or isinstance(active_streams, bool)
                    or not isinstance(active_streams, int)
                    or not (1 <= active_streams <= 2)
                ):
                    raise RuntimeError(
                        "Isolated drain must hold only the active QA streams"
                    )
                async with client.stream(
                    "POST",
                    base + "/llm/chat/completions",
                    headers={"Authorization": "Bearer " + token},
                    json={
                        "messages": [{"role": "user", "content": "Reply with ok."}],
                        "stream": True,
                        "max_tokens": 16,
                    },
                ) as replay_response:
                    if (
                        replay_response.status_code != 503
                        or replay_response.headers.get("fly-replay") != "elsewhere=true"
                    ):
                        raise RuntimeError(
                            "Isolated drain must replay new streaming LLM requests"
                        )
                traffic.draining_confirmed = True
                await traffic.hold(15, "isolated_drain")
                await traffic.close()
                await monitor
                if traffic.errors or traffic.llms == 0:
                    raise RuntimeError("Isolated request continuity failed")
            deadline = time.monotonic() + stop_timeout
            while True:
                state = await command(
                    "docker",
                    "inspect",
                    "--format",
                    "{{.State.Running}} {{.State.ExitCode}}",
                    name,
                )
                if state == "false 0":
                    break
                if state.startswith("false") or time.monotonic() >= deadline:
                    raise RuntimeError(
                        "Isolated runtime did not exit cleanly after QA closed"
                    )
                await asyncio.sleep(1)
            result = {
                "passed": True,
                "image": args.image,
                "exit_code": 0,
                "llms": traffic.llms,
                "llm_replays": 1 + traffic.llm_replays,
                "health": traffic.health,
                "errors": traffic.errors,
            }
            event("isolated_drain_passed", **result)
            return result
        finally:
            try:
                if traffic is not None:
                    await traffic.close()
                if monitor is not None:
                    await monitor
            finally:
                # Only this runner-owned, loopback-only container can be removed here.
                if created:
                    await command("docker", "rm", "--force", name)


async def run(args):
    if args.app not in {"anarlog-inference", "anarlog-gateway", "anarlog-ai"}:
        raise RuntimeError("Continuity QA supports the AI runtime and Anarlog gateway")
    if not re.fullmatch(
        r"registry\.fly\.io/(anarlog-gateway|anarlog-ai|anarlog-inference|anarlog-core|anarlog-sync|anarlog-billing-api|hyprnote-ai)@sha256:[0-9a-f]{64}",
        args.image,
    ):
        raise RuntimeError("Continuity QA requires an immutable API image")
    audio = fixture_audio()
    async with httpx.AsyncClient(timeout=30) as client:
        token = await authenticate(client, args.secrets, args.email)
    if getattr(args, "isolated_drain_only", False):
        result = {"passed": False, "candidate": args.image}
        try:
            result["isolated_drain"] = await verify_isolated_drain(args, token, audio)
            result["passed"] = True
        finally:
            Path(args.output).write_text(json.dumps(result, indent=2))
        return
    if args.verified_image_digest:
        deploy.adopt_drain_image(args.app, args.verified_image_digest, args.image)
    # The immutable candidate is built separately so recording time excludes remote builds.
    all_machines = await asyncio.to_thread(deploy.list_machines, args.app)
    machines = deploy.serving_machines(all_machines)
    machines = [machine for machine in machines if deploy.is_started(machine)]
    if not machines or any(
        not deploy.supports_session_drain(machine) for machine in machines
    ):
        raise RuntimeError("Need serving machines with a verified drain protocol")
    if args.rollback_image:
        rollback = args.rollback_image
        originals = [
            machine
            for machine in all_machines
            if (machine.get("image_ref") or {}).get("digest")
            == rollback.rsplit("@", 1)[-1]
            and deploy.supports_session_drain(machine)
        ]
        if not originals:
            raise RuntimeError(
                "Explicit rollback needs an existing independently verified image"
            )
    else:
        originals = machines
        digests = {machine["image_ref"]["digest"] for machine in originals}
        if len(digests) != 1:
            raise RuntimeError("Serving set must have one known rollback image")
        repository = originals[0]["config"]["image"].split("@")[0].split(":")[0]
        rollback = repository + "@" + digests.pop()
    if rollback == args.image:
        raise RuntimeError(
            "Use a different immutable image to exercise a real rollback"
        )
    rollback_file = tempfile.NamedTemporaryFile(mode="w", suffix=".toml")
    rollback_file.write(deploy.rollback_health_config(args.config, originals[0]))
    rollback_file.flush()
    gateway = args.app in {"anarlog-gateway", "anarlog-ai"}
    base = getattr(args, "base_url", None) or f"https://{args.app}.fly.dev"
    traffic = Traffic(base, token, audio, gateway=gateway)
    monitor = asyncio.create_task(traffic.requests())
    result = {
        "passed": False,
        "candidate": args.image,
        "rollback": rollback,
        "stages": [],
    }
    try:
        for machine in machines:
            await traffic.record(machine["id"])
        for stage, image, hold in [
            ("replacement", args.image, 330),
            ("rollback", rollback, 65),
            ("rollforward", args.image, 65),
        ]:
            traffic.check()
            event(stage + "_start", image=image)
            await asyncio.to_thread(
                deploy.deploy,
                args.app,
                rollback_file.name if stage == "rollback" else args.config,
                args.dockerfile,
                args.version,
                image,
                rollback.rsplit("@", 1)[-1]
                if stage == "rollback"
                else args.verified_image_digest,
            )
            serving = deploy.serving_machines(
                await asyncio.to_thread(deploy.list_machines, args.app)
            )
            if not serving or any(
                (machine.get("image_ref") or {}).get("digest")
                != image.rsplit("@", 1)[-1]
                for machine in serving
            ):
                raise RuntimeError("Serving image does not match " + stage)
            event(
                stage + "_serving",
                image=image,
                machines=[machine["id"] for machine in serving],
            )
            await traffic.hold(hold, stage)
            result["stages"].append(stage)
            if stage != "rollforward":
                for machine in serving:
                    await traffic.record(machine["id"])
        if traffic.llms == 0 or traffic.health == 0:
            raise RuntimeError("Missing HTTP coverage")
        await traffic.close()
        await monitor
        if traffic.errors:
            raise RuntimeError(traffic.errors[0])
        current = await asyncio.to_thread(deploy.list_machines, args.app)
        qa_ids = {state["id"] for _, state in traffic.streams}
        pending = [
            machine["id"]
            for machine in current
            if machine["id"] in qa_ids and deploy.is_started(machine)
        ]
        if pending:
            result["pending_production_drains"] = pending
            event("production_drains_pending", machines=pending)
        result["isolated_drain"] = await verify_isolated_drain(args, token, audio)
        result["passed"] = True
    finally:
        rollback_file.close()
        await traffic.close()
        await monitor
        result.update(
            health=traffic.health,
            llms=traffic.llms,
            business_reads=traffic.business_reads,
            errors=traffic.errors,
            streams=[state for _, state in traffic.streams],
        )
        Path(args.output).write_text(json.dumps(result, indent=2))
        event(
            "finished",
            passed=result["passed"],
            health=traffic.health,
            llms=traffic.llms,
            errors=traffic.errors,
        )


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    for name in [
        "app",
        "config",
        "dockerfile",
        "version",
        "image",
        "secrets",
        "email",
        "output",
    ]:
        parser.add_argument("--" + name, required=True)
    parser.add_argument(
        "--base-url",
        choices=[
            "https://api.anarlog.so",
            "https://anarlog-gateway.fly.dev",
            "https://anarlog-ai.fly.dev",
            "https://anarlog-inference.fly.dev",
        ],
        help="Traffic origin; defaults to the selected app before custom-domain cutover",
    )
    parser.add_argument("--verified-image-digest")
    parser.add_argument("--rollback-image")
    parser.add_argument("--isolated-drain-only", action="store_true")
    asyncio.run(run(parser.parse_args()))
