-- Every instance says it is alive here, so any one of them can say what the others are doing; and
-- each deployment health check is kept for a week, so its history can be seen.

CREATE TABLE instances (
    id            uuid PRIMARY KEY,
    name          text NOT NULL,
    version       text NOT NULL,
    started_at    timestamptz NOT NULL,
    last_seen_at  timestamptz NOT NULL DEFAULT now(),
    -- False while it drains before shutting down.
    ready         boolean NOT NULL DEFAULT true
);

ALTER TABLE instances ENABLE ROW LEVEL SECURITY;
ALTER TABLE instances FORCE ROW LEVEL SECURITY;
CREATE POLICY instance_all ON instances USING (lv_scope_all());

CREATE TABLE health_checks (
    id             bigserial PRIMARY KEY,
    deployment_id  text NOT NULL,
    model_group    text NOT NULL,
    provider       text NOT NULL,
    -- The instance that ran it.
    instance_id    uuid,
    checked_at     timestamptz NOT NULL DEFAULT now(),
    healthy        boolean NOT NULL,
    latency_ms     double precision,
    error          text
);

CREATE INDEX health_checks_deployment ON health_checks (deployment_id, checked_at DESC);
CREATE INDEX health_checks_checked_at ON health_checks (checked_at);

ALTER TABLE health_checks ENABLE ROW LEVEL SECURITY;
ALTER TABLE health_checks FORCE ROW LEVEL SECURITY;
CREATE POLICY instance_all ON health_checks USING (lv_scope_all());
