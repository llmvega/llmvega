-- Response caching. Backends hold the answers: these say what happened, and what caching a team's or
-- a project's requests should do. Configuration covers the rest.

ALTER TABLE request_logs
    ADD COLUMN cache_hit     boolean NOT NULL DEFAULT false,  -- served without calling a provider
    ADD COLUMN saved_tokens  bigint  NOT NULL DEFAULT 0,      -- tokens not paid for, here because of the cache
    ADD COLUMN saved_cost    numeric;

-- Which cache controls a key's requests may use. NULL allows them all.
ALTER TABLE api_keys ADD COLUMN allowed_cache_controls text[];

CREATE TABLE cache_policies (
    scope_type       text NOT NULL CHECK (scope_type IN ('team', 'project')),
    scope_id         uuid NOT NULL,
    enabled          boolean,                                    -- NULL leaves what applies from further out
    mode             text CHECK (mode IN ('default_on', 'default_off')),
    ttl_secs         bigint CHECK (ttl_secs > 0),
    organization_id  uuid,
    team_id          uuid,
    created_by       text NOT NULL,
    created_at       timestamptz NOT NULL DEFAULT now(),
    updated_at       timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (scope_type, scope_id)
);

ALTER TABLE cache_policies ENABLE ROW LEVEL SECURITY;
ALTER TABLE cache_policies FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON cache_policies
    USING (lv_scope_all() OR organization_id = ANY (lv_scope_ids('lv.scope_orgs')) OR team_id = ANY (lv_scope_ids('lv.scope_teams')));

UPDATE roles SET permissions = permissions || ARRAY['cache:read', 'cache:write'] WHERE id = 'admin';
UPDATE roles SET permissions = permissions || ARRAY['cache:read'] WHERE id IN ('viewer', 'developer');
