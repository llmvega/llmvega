-- How fast something may go. Counters live in Redis, or in the process without it: these rows say
-- only what the limits are.

CREATE TABLE rate_limits (
    id                    uuid PRIMARY KEY,
    entity_type           text NOT NULL CHECK (entity_type IN
        ('key', 'user', 'team', 'team_member', 'project', 'organization', 'organization_member', 'customer', 'tag')),
    entity_id             text NOT NULL,
    model                 text NOT NULL DEFAULT '',   -- '' for all models; may end in `*`
    rpm                   bigint,
    tpm                   bigint,
    tpd                   bigint,
    max_parallel          integer,
    max_session_requests  bigint,                     -- agent loops: requests one session may make
    limit_type            text NOT NULL DEFAULT 'guaranteed' CHECK (limit_type IN ('guaranteed', 'best_effort', 'dynamic')),
    priority_weight       integer NOT NULL DEFAULT 1 CHECK (priority_weight > 0),
    organization_id       uuid,
    team_id               uuid,
    created_by            text NOT NULL,
    created_at            timestamptz NOT NULL DEFAULT now(),
    updated_at            timestamptz NOT NULL DEFAULT now(),
    UNIQUE (entity_type, entity_id, model)
);

ALTER TABLE rate_limits ENABLE ROW LEVEL SECURITY;
ALTER TABLE rate_limits FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON rate_limits
    USING (lv_scope_all() OR organization_id = ANY (lv_scope_ids('lv.scope_orgs')) OR team_id = ANY (lv_scope_ids('lv.scope_teams')));

UPDATE roles SET permissions = permissions || ARRAY['rate_limits:read', 'rate_limits:write'] WHERE id = 'admin';
UPDATE roles SET permissions = permissions || ARRAY['rate_limits:read'] WHERE id IN ('viewer', 'developer');
