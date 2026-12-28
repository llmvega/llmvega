-- Reading back what requests did, and budgets on deployments and access groups.

-- Stored only when `usage.store_bodies` is on, and dropped with their day's partition.
ALTER TABLE request_logs ADD COLUMN request_body jsonb, ADD COLUMN response_body jsonb;

ALTER TABLE budget_assignments DROP CONSTRAINT budget_assignments_entity_type_check;
ALTER TABLE budget_assignments ADD CONSTRAINT budget_assignments_entity_type_check CHECK (entity_type IN
    ('key', 'user', 'team', 'team_member', 'project', 'organization', 'organization_member', 'customer', 'tag',
     'provider', 'deployment', 'access_group'));
ALTER TABLE rate_limits DROP CONSTRAINT rate_limits_entity_type_check;
ALTER TABLE rate_limits ADD CONSTRAINT rate_limits_entity_type_check CHECK (entity_type IN
    ('key', 'user', 'team', 'team_member', 'project', 'organization', 'organization_member', 'customer', 'tag',
     'access_group'));

-- Requests can carry any tag. This is the registry of those someone chose to name and describe.
CREATE TABLE tags (
    id               uuid PRIMARY KEY,
    name             text NOT NULL,
    description      text,
    metadata         jsonb NOT NULL DEFAULT '{}',
    organization_id  uuid REFERENCES organizations (id) ON DELETE CASCADE,
    created_by       text NOT NULL,
    created_at       timestamptz NOT NULL DEFAULT now(),
    updated_at       timestamptz NOT NULL DEFAULT now(),
    UNIQUE NULLS NOT DISTINCT (organization_id, name)
);
ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
ALTER TABLE tags FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON tags USING (lv_scope_all() OR organization_id = ANY (lv_scope_ids('lv.scope_orgs')));
CREATE POLICY shared_read ON tags FOR SELECT
    USING (
        (organization_id IS NULL AND coalesce(current_setting('lv.scope_all', true), '') <> '')
        OR organization_id = ANY (lv_scope_ids('lv.scope_parent_orgs'))
    );

-- An export holds what its creator could see, so only its creator can read it.
CREATE TABLE exports (
    id           uuid PRIMARY KEY,
    kind         text NOT NULL CHECK (kind IN ('usage', 'requests')),
    format       text NOT NULL CHECK (format IN ('csv', 'json')),
    query        jsonb NOT NULL,
    status       text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'running', 'done', 'failed')),
    error        text,
    row_count    bigint,
    result       bytea,
    owner_user   uuid,
    owner_key    uuid,
    created_at   timestamptz NOT NULL DEFAULT now(),
    finished_at  timestamptz
);
CREATE INDEX exports_created_idx ON exports (created_at);
ALTER TABLE exports ENABLE ROW LEVEL SECURITY;
ALTER TABLE exports FORCE ROW LEVEL SECURITY;
CREATE POLICY owner_all ON exports
    USING (
        lv_scope_all()
        OR owner_user = lv_scope_user()
        OR owner_key::text = nullif(current_setting('lv.scope_key', true), '')
    );

UPDATE roles SET permissions = permissions || ARRAY['usage:read', 'requests:read', 'requests.bodies:read', 'tags:read', 'tags:write']
    WHERE id = 'admin';
UPDATE roles SET permissions = permissions || ARRAY['usage:read', 'requests:read', 'tags:read'] WHERE id IN ('viewer', 'developer');
