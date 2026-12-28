# Operating LLMVega

For whoever runs LLMVega in production.

- [monitoring.md](monitoring.md): the metrics, what to watch, the alerts that come with it, health endpoints, traces and logs.
- [runbooks.md](runbooks.md): what to do when each alert fires, and routine operations such as rotating keys, applying migrations, trimming the audit log and erasing someone's data.
- [scaling.md](scaling.md): what instances share, sizing, what happens when Redis is down, rolling out a new version, and running in more than one region.

Related:

- [BACKUPS.md](../BACKUPS.md): what to back up, and how to restore it.
- [COMPATIBILITY.md](../COMPATIBILITY.md): what each kind of release may change, and how to upgrade without stopping.
- [DATA_HANDLING.md](../DATA_HANDLING.md): what is kept, for how long, and what leaves the gateway.
- [SECURITY.md](../SECURITY.md): reporting vulnerabilities, and how the gateway is hardened.
- `deploy/`: compose, Helm and Terraform. The compose deployment runs Prometheus with the alerts in `deploy/compose/prometheus/alerts.yml`, and Grafana with the dashboard in `deploy/compose/grafana/dashboards/llmvega.json`.
