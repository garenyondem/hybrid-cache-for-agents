# Audit reports (2026-12-23)

These reports record **pre-fix findings** from four independent read-only audit agents and one black-box regression test run. Do not read them as descriptions of current behavior: the fix pass on 2026-12-23 addressed the confirmed correctness, data-safety, security, and DX issues, and `docs/v0.1-spec.md` and `docs/protocol.md` / `docs/security.md` / `docs/architecture.md` describe current contracts.

- `core-disk-audit.md` — core and disk reliability findings (fixed in `agentcache-core` / `agentcache-disk` with regression tests).
- `daemon-client-mcp-audit.md` — daemon, leases, HTTP clients, MCP, and CLI findings.
- `security-audit.md` — security and data-safety findings.
- `dx-audit.md` — hands-on developer experience and packaging findings.
- `triage.md` — fix ownership and intentionally deferred design limits.
- Verification of the fixed state was run independently by a fresh-context verifier and recorded in `docs/verification/reliability-dx-verification.md` (final verdict: **VERIFIED**; Windows and WSL Linux suites pass, and `tests/integration/suite_c.py` covers the end-to-end regressions above). Re-run affected commands after future changes.
