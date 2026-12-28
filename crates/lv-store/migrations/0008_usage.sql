-- What requests did and cost. One row per request, written idempotently by request id, so an event
-- delivered twice is counted once. `request_logs` is partitioned by day so that retention can drop
-- whole partitions. `usage_daily` is one fact table: a row per day, dimension and breakdown.

CREATE TABLE request_logs (
    request_id           uuid NOT NULL,
    started_at           timestamptz NOT NULL,
    first_token_at       timestamptz,
    ended_at             timestamptz NOT NULL,
    call_type            text NOT NULL,        -- chat, embedding, messages, responses, image, ...
    status               text NOT NULL,        -- success, error, client_disconnected
    http_status          integer NOT NULL,
    error_code           text,
    api_key_id           uuid,
    user_id              uuid,
    team_id              uuid,
    project_id           uuid,
    organization_id      uuid,
    end_user             text,
    requested_model      text,
    model_group          text,
    deployment_id        text,
    provider             text,
    upstream_model       text,
    attempts             integer NOT NULL DEFAULT 0,
    fallbacks            text[] NOT NULL DEFAULT '{}',
    prompt_tokens        bigint NOT NULL DEFAULT 0,
    completion_tokens    bigint NOT NULL DEFAULT 0,
    cache_read_tokens    bigint NOT NULL DEFAULT 0,
    cache_write_tokens   bigint NOT NULL DEFAULT 0,
    reasoning_tokens     bigint NOT NULL DEFAULT 0,
    usage_estimated      boolean NOT NULL DEFAULT false,
    cost                 numeric(20, 10),       -- NULL when the model has no known price
    cost_breakdown       jsonb,
    stream               boolean NOT NULL DEFAULT false,
    tags                 text[] NOT NULL DEFAULT '{}',
    session_id           text,
    client_ip            text,
    PRIMARY KEY (request_id, started_at)
) PARTITION BY RANGE (started_at);

-- Catches anything outside the daily partitions, so a write is never refused for its date.
CREATE TABLE request_logs_default PARTITION OF request_logs DEFAULT;

CREATE INDEX request_logs_key_idx ON request_logs (api_key_id, started_at DESC);
CREATE INDEX request_logs_team_idx ON request_logs (team_id, started_at DESC);
CREATE INDEX request_logs_user_idx ON request_logs (user_id, started_at DESC);
CREATE INDEX request_logs_org_idx ON request_logs (organization_id, started_at DESC);
CREATE INDEX request_logs_session_idx ON request_logs (session_id) WHERE session_id IS NOT NULL;
CREATE INDEX request_logs_end_user_idx ON request_logs (end_user) WHERE end_user IS NOT NULL;
CREATE INDEX request_logs_tags_idx ON request_logs USING gin (tags);

-- Creates the partition for one day if it is missing. A day already holding rows in the default
-- partition is left to it: moving them is never worth failing a write path over.
CREATE FUNCTION lv_ensure_log_partition(day date) RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    name text := format('request_logs_%s', to_char(day, 'YYYYMMDD'));
BEGIN
    IF to_regclass(name) IS NOT NULL THEN
        RETURN;
    END IF;
    IF EXISTS (SELECT 1 FROM request_logs_default WHERE started_at >= day AND started_at < day + 1) THEN
        RETURN;
    END IF;
    EXECUTE format('CREATE TABLE %I PARTITION OF request_logs FOR VALUES FROM (%L) TO (%L)', name, day, day + 1);
END $$;

-- Drops daily partitions older than the cut-off, and old rows from the default one.
CREATE FUNCTION lv_drop_old_log_partitions(before_day date) RETURNS integer LANGUAGE plpgsql AS $$
DECLARE
    item record;
    dropped integer := 0;
BEGIN
    FOR item IN
        SELECT c.relname FROM pg_inherits i
        JOIN pg_class c ON c.oid = i.inhrelid
        WHERE i.inhparent = 'request_logs'::regclass AND c.relname ~ '^request_logs_[0-9]{8}$'
          AND to_date(substring(c.relname from 14), 'YYYYMMDD') < before_day
    LOOP
        EXECUTE format('DROP TABLE %I', item.relname);
        dropped := dropped + 1;
    END LOOP;
    DELETE FROM request_logs_default WHERE started_at < before_day;
    RETURN dropped;
END $$;

ALTER TABLE request_logs ENABLE ROW LEVEL SECURITY;
ALTER TABLE request_logs FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON request_logs
    USING (
        lv_scope_all()
        OR organization_id = ANY (lv_scope_ids('lv.scope_orgs'))
        OR team_id = ANY (lv_scope_ids('lv.scope_teams'))
        OR project_id = ANY (lv_scope_ids('lv.scope_projects'))
        OR user_id = lv_scope_user()
    );
ALTER TABLE request_logs_default ENABLE ROW LEVEL SECURITY;
ALTER TABLE request_logs_default FORCE ROW LEVEL SECURITY;
CREATE POLICY system_only ON request_logs_default USING (lv_scope_all());

-- Ids a row does not have are the all-zero id, so they can sit in the key. It is in nobody's scope.
CREATE TABLE usage_daily (
    day                  date NOT NULL,
    dimension_type       text NOT NULL,        -- global, key, user, team, project, organization, customer, tag
    dimension_id         text NOT NULL,
    api_key_id           uuid NOT NULL,
    team_id              uuid NOT NULL,
    project_id           uuid NOT NULL,
    organization_id      uuid NOT NULL,
    model_group          text NOT NULL,
    deployment_id        text NOT NULL,
    provider             text NOT NULL,
    call_type            text NOT NULL,
    prompt_tokens        bigint NOT NULL DEFAULT 0,
    completion_tokens    bigint NOT NULL DEFAULT 0,
    cache_read_tokens    bigint NOT NULL DEFAULT 0,
    cache_write_tokens   bigint NOT NULL DEFAULT 0,
    reasoning_tokens     bigint NOT NULL DEFAULT 0,
    spend                numeric(24, 10) NOT NULL DEFAULT 0,
    requests             bigint NOT NULL DEFAULT 0,
    successes            bigint NOT NULL DEFAULT 0,
    failures             bigint NOT NULL DEFAULT 0,
    total_latency_ms     bigint NOT NULL DEFAULT 0,
    PRIMARY KEY (day, dimension_type, dimension_id, api_key_id, team_id, project_id, organization_id,
                 model_group, deployment_id, provider, call_type)
);
CREATE INDEX usage_daily_dimension_idx ON usage_daily (dimension_type, dimension_id, day DESC);
CREATE INDEX usage_daily_team_idx ON usage_daily (team_id, day DESC);
CREATE INDEX usage_daily_org_idx ON usage_daily (organization_id, day DESC);

ALTER TABLE usage_daily ENABLE ROW LEVEL SECURITY;
ALTER TABLE usage_daily FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON usage_daily
    USING (
        lv_scope_all()
        OR organization_id = ANY (lv_scope_ids('lv.scope_orgs'))
        OR team_id = ANY (lv_scope_ids('lv.scope_teams'))
        OR project_id = ANY (lv_scope_ids('lv.scope_projects'))
        OR (dimension_type = 'user' AND dimension_id = lv_scope_user()::text)
    );
