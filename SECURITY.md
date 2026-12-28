# Security policy

LLMVega holds provider credentials, keys and usage data for many tenants, so we treat security
reports as our highest priority.

## Reporting a vulnerability

Report it privately through GitHub: on this repository's **Security** tab, choose **Report a
vulnerability**. Please do not open a public issue, pull request or discussion about it.

Include what you can of:

- the version or commit, and how LLMVega was deployed;
- what an attacker can do, and what they need first (a key, a sign-in, network access);
- steps or a proof of concept that reproduce it;
- any logs, with secrets removed.

## What happens next

- We acknowledge the report within 3 working days.
- We confirm or rule it out, and tell you how severe we judge it, within 10 working days.
- We fix confirmed vulnerabilities in supported versions and publish a security advisory with the
  release that fixes them, crediting you unless you ask us not to.
- We ask that you keep the details private until the fix is released, and we aim to release within
  90 days of the report.

## Supported versions

Until version 1.0, only the latest release receives security fixes. From 1.0, the latest minor
release of each supported major version does.

## Scope

In scope: the gateway (`llmvega`), the dashboard, the Python SDK and CLI, the Helm chart and the
deployment files in this repository, and their default configuration.

Out of scope: vulnerabilities in model providers or other third-party services, findings that need
the master key or an instance owner's access to begin with, denial of service by sheer volume, and
reports from automated scanners without a demonstrated impact.

## Reviews

LLMVega had two security reviews before its first release, covering sign-in, sessions, key
handling, tenant isolation, outbound calls, request limits, dependencies and the dashboard. Every
finding was fixed, or kept with its reason; the dependencies kept are listed with their reasons in
`deny.toml`.
