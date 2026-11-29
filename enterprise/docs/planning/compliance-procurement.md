# Compliance and procurement roadmap

ANLG-136.

## Immediate (sales/procurement, no certification claimed)

- DPA (with EU SCCs), privacy policy, ToS, subprocessor list
- EU DPIA & Works Council (*Betriebsrat*) packet (`docs/enterprise/eu-gdpr-packet.mdx`) and SIG Lite / CAIQ-style security questionnaire (`docs/enterprise/security-questionnaire.mdx`)
- Zero-processor Local-Only and EU-BYOK/gateway deployment path (on-device Soniqo 25 EU languages + Ollama/Mistral/Azure EU + fail-closed `managed_settings.json` with `audio_retention: "none"`)
- Security questionnaire answers grounded in: local-first E2EE, customer-hosted capture option, metadata-only analytics, offline license, no mandatory telemetry
- Incident response and access-review procedures for Fastrepl-operated cloud
- Data residency: customer-hosted data plane in the customer's region; Fastrepl cloud is US unless a certified-cloud SKU exists

## Certification programs (later, separately funded)

1. **ISO/IEC 27001:2022** (prioritized for EU/EEA/UK enterprise procurement) and **SOC 2 Type II** (shared control evidence via Oneleet/Vanta) for Fastrepl-operated cloud and control plane
2. **AIUC-1** for agent access once CLI/MCP permission boundaries are productized (ANLG-138)
3. **HIPAA**: only if we take on BAAs for certified-cloud; self-hosted customers own their covered-entity posture

Do not claim "ISO 27001 certified", "HIPAA compliant", or "SOC 2" in product copy until the named program is complete.
