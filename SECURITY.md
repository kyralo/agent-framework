# Security Policy

## Supported versions

| Version | Security fixes |
|---|---|
| 0.1.x | ✅ |

Older versions are not supported. Security fixes are shipped on the latest
patch release of the current minor line.

## Reporting a vulnerability

**Please do not open a public issue for a security problem.** Use GitHub's
private vulnerability reporting:

1. Open the repository's **Security** tab → **Advisories** → **Report a vulnerability**.
2. Include: affected version/commit, deployment mode (TLS/token, plugin or
   builtin, sandbox), reproduction steps, impact, and any suggested fix.
3. Do not include production credentials or customer data in the report.

We aim to acknowledge within **3 business days**, provide an initial assessment
within **7 business days**, and ship a fix or mitigation for confirmed
high/critical issues within **90 days**. Timelines may change for complex
issues; we will keep the reporter informed.

## Scope

In scope:

- `core/` Rust engine and CLI (`transport`, `run_loop`, `guard`, `state`,
  `supervisor`, tools, checkpoints, backup/restore).
- The three SDKs (`sdk-java`, `sdk-python`, `sdk-typescript`) and the wire
  protocol.
- Container/release artifacts and CI configuration in this repository.
- Documentation that could cause an insecure deployment if followed.

Out of scope (by design, see `agent-kit/docs/process/known-limitations.md`):

- Third-party plugins and their implementations; report to their maintainers.
- `LocalSandbox` isolation (it explicitly provides timeouts/output caps only).
- Multi-tenant isolation, HA, and cross-process agent deployments (not
  implemented; do not deploy as a multi-tenant service).
- Vulnerabilities requiring a compromised host, a leaked `AGENT_KIT_TOKEN`,
  or a malicious manifest/plugin that is already trusted.

## Deployment assumptions

The base is a **single-tenant, trusted** process. For any non-loopback
deployment:

- Terminate TLS with `AGENT_KIT_TLS_CERT/KEY` (invalid config fails closed).
- Require `AGENT_KIT_TOKEN` or `AGENT_KIT_TOKENS`; never expose the control
  port without authentication.
- Keep `/metrics` on loopback or an internal network (it is unauthenticated).
- Run as a non-root user with a read-only root filesystem where possible.
- Put state (`AGENT_KIT_STATE_DIR`) on a persistent volume and back it up
  with `agent-kit backup`; test `agent-kit restore` regularly.
- Do not run untrusted code with `LocalSandbox`; use a sandbox extension.
- Pin release artifacts and verify their `cosign` signatures and SBOM.

## Supply chain

CI runs Rust advisory auditing and npm production-dependency auditing; releases
publish a CycloneDX SBOM and `cosign` keyless signatures for binaries and the
container image. See `.github/workflows/ci.yml` and `.github/workflows/release.yml`.
