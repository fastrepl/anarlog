import json
import pathlib
import subprocess
import sys
import tempfile
import unittest

from prepare_api_service_secrets import (
    AI,
    BILLING,
    CORE,
    EU_AI,
    SHARED,
    SYNC,
    select,
)


class ServiceSecretsTests(unittest.TestCase):
    def setUp(self):
        self.api = [
            {"key": key, "value": "test-value"} for key in (SHARED | AI | CORE | SYNC)
        ]
        self.webhooks = [
            {"key": key, "value": "webhook-value"}
            for key in {"DATABASE_URL", "STRIPE_WEBHOOK_SECRET"}
        ]
        self.api.append(
            {"key": "OTA_S3_SECRET_ACCESS_KEY", "value": "not-for-services"}
        )

    def test_roles_cannot_receive_unrelated_credentials(self):
        for role, excluded in [
            ("ai", BILLING | SYNC),
            ("sync", AI | BILLING),
            ("billing", AI | SYNC),
            ("core", AI),
        ]:
            with self.subTest(role=role):
                result = select(role, self.api, [], self.webhooks)
                self.assertFalse(result.keys() & excluded)
                self.assertNotIn("OTA_S3_SECRET_ACCESS_KEY", result)
                self.assertIn("SUPABASE_SERVICE_ROLE_KEY", result)

    def test_missing_or_conflicting_credentials_fail(self):
        with self.assertRaisesRegex(ValueError, "Missing"):
            select("billing", [], [])
        with self.assertRaisesRegex(ValueError, "Conflicting secret: SUPABASE_URL"):
            select("billing", self.api, [{"key": "SUPABASE_URL", "value": "different"}])

    def test_eu_ai_receives_only_eu_routable_credentials(self):
        result = select("eu-ai", self.api, [])
        self.assertLessEqual(result.keys(), SHARED | EU_AI | {"API_BASE_URL"})
        self.assertEqual(result["API_BASE_URL"], "https://anarlog-eu-inference.fly.dev")
        for key in ["EXA_API_KEY", "JINA_API_KEY", "OPENAI_API_KEY", "CALLBACK_SECRET"]:
            self.assertNotIn(key, result)
        without_eu_stt = [
            secret
            for secret in self.api
            if secret["key"] not in {"SONIOX_API_KEY", "DEEPGRAM_API_KEY"}
        ]
        with self.assertRaisesRegex(ValueError, "transcription provider"):
            select("eu-ai", without_eu_stt, [])
        without_posthog = [
            secret for secret in self.api if secret["key"] != "POSTHOG_API_KEY"
        ]
        with self.assertRaisesRegex(ValueError, "POSTHOG_API_KEY"):
            select("eu-ai", without_posthog, [])

    def test_callback_origin_belongs_to_ai_service(self):
        self.assertEqual(
            select("ai", self.api, [])["API_BASE_URL"],
            "https://anarlog-inference.fly.dev",
        )
        self.assertEqual(select("all", self.api, [])["API_BASE_URL"], "test-value")

    def test_webhook_credentials_only_reach_billing(self):
        result = select("billing", self.api, [], self.webhooks)
        self.assertEqual(result["DATABASE_URL"], "webhook-value")
        self.assertEqual(result["LOOPS_API_KEY"], result["LOOPS_KEY"])
        for role in ["core", "gateway", "ai", "sync"]:
            result = select(role, self.api, [], self.webhooks)
            self.assertNotIn("DATABASE_URL", result)
            self.assertNotIn("STRIPE_WEBHOOK_SECRET", result)
        with self.assertRaisesRegex(ValueError, "DATABASE_URL"):
            select("billing", self.api, [])

    def test_slack_alert_webhooks_are_optional_and_limited_to_their_roles(self):
        slack = [
            {
                "key": "SLACK_ALERT_ANARLOG_WEBHOOK_URL",
                "value": "https://hooks.example/a",
            },
            {"key": "SLACK_ALERT_CHAR_WEBHOOK_URL", "value": "https://hooks.example/c"},
        ]
        result = select("billing", self.api, [], self.webhooks + slack)
        self.assertEqual(
            result["SLACK_ALERT_ANARLOG_WEBHOOK_URL"], "https://hooks.example/a"
        )
        self.assertEqual(
            result["SLACK_ALERT_CHAR_WEBHOOK_URL"], "https://hooks.example/c"
        )
        without_slack = select("billing", self.api, [], self.webhooks)
        self.assertNotIn("SLACK_ALERT_ANARLOG_WEBHOOK_URL", without_slack)
        core = select("core", self.api, [], self.webhooks + slack)
        self.assertEqual(
            core["SLACK_ALERT_ANARLOG_WEBHOOK_URL"], "https://hooks.example/a"
        )
        self.assertNotIn("SLACK_ALERT_CHAR_WEBHOOK_URL", core)
        self.assertNotIn(
            "SLACK_ALERT_ANARLOG_WEBHOOK_URL",
            select("core", self.api, [], self.webhooks),
        )
        for role in ["gateway", "ai", "sync"]:
            result = select(role, self.api, [], self.webhooks + slack)
            self.assertNotIn("SLACK_ALERT_ANARLOG_WEBHOOK_URL", result)
            self.assertNotIn("SLACK_ALERT_CHAR_WEBHOOK_URL", result)

    def test_stale_sqlitecloud_secrets_are_ignored(self):
        stale_keys = {
            "ANARLOG_CLOUDSYNC_DATABASE_ID",
            "ANARLOG_CLOUDSYNC_E2EE_DATABASE_ID",
            "ANARLOG_CLOUDSYNC_PROTOCOL_MODE",
            "ANARLOG_CLOUDSYNC_TOKEN_TTL_SECONDS",
            "ANARLOG_CLOUDSYNC_DESKTOP_TRANSPORT",
            "ANARLOG_SQLITECLOUD_MODE",
            "SQLITECLOUD_CLOUDSYNC_MANAGEMENT_API_KEY",
            "SQLITECLOUD_PROJECT_URL",
            "SQLITECLOUD_TOKEN_ISSUER_API_KEY",
        }
        stale = [{"key": key, "value": "stale"} for key in stale_keys]
        for role in ["ai", "sync", "core", "billing", "all", "gateway"]:
            with self.subTest(role=role):
                staged = select(role, self.api + stale, stale, self.webhooks)
                self.assertFalse(staged.keys() & stale_keys)
        self.assertIn("RESEND_API_KEY", select("sync", self.api))

    def test_rollback_image_stages_retired_mode_without_provider_credentials(self):
        stale = [
            {"key": "SQLITECLOUD_PROJECT_URL", "value": "https://sqlite.example"},
            {"key": "ANARLOG_SQLITECLOUD_MODE", "value": "enabled"},
        ]
        for role in ["sync", "core"]:
            with self.subTest(role=role):
                normal = select(role, self.api + stale, stale, self.webhooks)
                self.assertNotIn("ANARLOG_SQLITECLOUD_MODE", normal)
                rollback = select(
                    role,
                    self.api + stale,
                    stale,
                    self.webhooks,
                    rollback_image=True,
                )
                self.assertEqual(rollback["ANARLOG_SQLITECLOUD_MODE"], "retired")
                self.assertNotIn("SQLITECLOUD_PROJECT_URL", rollback)
        self.assertNotIn(
            "ANARLOG_SQLITECLOUD_MODE",
            select("ai", self.api, [], self.webhooks, rollback_image=True),
        )

        with tempfile.TemporaryDirectory() as directory:
            api_path = pathlib.Path(directory, "api.json")
            out_path = pathlib.Path(directory, "out.env")
            api_path.write_text(json.dumps(self.api))
            script = pathlib.Path(__file__).with_name("prepare_api_service_secrets.py")
            subprocess.run(
                [
                    sys.executable,
                    str(script),
                    "--service",
                    "core",
                    "--api",
                    str(api_path),
                    "--output",
                    str(out_path),
                    "--rollback-image",
                ],
                check=True,
            )
            self.assertIn("ANARLOG_SQLITECLOUD_MODE=retired\n", out_path.read_text())

    def test_unknown_role_fails_closed(self):
        with self.assertRaisesRegex(ValueError, "Unknown"):
            select("misspelled", self.api, [])

    def test_drive_callback_reaches_core_and_combined_roles(self):
        key = "GOOGLE_DRIVE_PICKER_REDIRECT_URI"
        url = "https://anarlog.so/app/google-drive-picker"
        secrets = [secret for secret in self.api if secret["key"] != key]
        for role in ["core", "all", "gateway", "legacy"]:
            with self.subTest(role=role):
                self.assertNotIn(key, select(role, secrets, []))
                self.assertEqual(
                    select(role, secrets + [{"key": key, "value": url}], [])[key],
                    url,
                )
        for role in ["ai", "sync", "billing"]:
            with self.subTest(role=role):
                self.assertNotIn(
                    key,
                    select(
                        role, secrets + [{"key": key, "value": url}], [], self.webhooks
                    ),
                )


if __name__ == "__main__":
    unittest.main()
