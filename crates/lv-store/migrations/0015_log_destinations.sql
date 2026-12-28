-- Where request logs are sent, added while running: for every request (an instance
-- administrator's), or for one organization's or one team's own. Each is sealed whole, since a
-- destination's settings carry its credentials. The configuration file can name more.

CREATE TABLE log_destinations (
    id               uuid PRIMARY KEY,
    owner_type       text NOT NULL CHECK (owner_type IN ('instance', 'organization', 'team')),
    owner_id         uuid,
    name             text NOT NULL CHECK (name ~ '^[A-Za-z0-9_-]{1,64}$'),
    kind             text NOT NULL CHECK (kind IN ('webhook', 'otlp', 's3', 'azure')),
    enabled          boolean NOT NULL DEFAULT true,
    sealed           bytea NOT NULL,
    organization_id  uuid,
    team_id          uuid,
    created_by       text NOT NULL,
    created_at       timestamptz NOT NULL DEFAULT now(),
    updated_by       text NOT NULL,
    updated_at       timestamptz NOT NULL DEFAULT now(),
    CHECK ((owner_type = 'instance') = (owner_id IS NULL))
);

-- A name is unique among one owner's destinations.
CREATE UNIQUE INDEX log_destinations_name_idx
    ON log_destinations (owner_type, coalesce(owner_id, '00000000-0000-0000-0000-000000000000'), name);

ALTER TABLE log_destinations ENABLE ROW LEVEL SECURITY;
ALTER TABLE log_destinations FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON log_destinations
    USING (lv_scope_all() OR organization_id = ANY (lv_scope_ids('lv.scope_orgs')) OR team_id = ANY (lv_scope_ids('lv.scope_teams')));

-- Requests through these keys, or by these teams, are not exported anywhere. Only an instance
-- administrator can say so, since destinations an administrator set up are theirs to keep.
ALTER TABLE api_keys ADD COLUMN not_exported boolean NOT NULL DEFAULT false;
ALTER TABLE teams ADD COLUMN not_exported boolean NOT NULL DEFAULT false;

UPDATE roles SET permissions = permissions || ARRAY['logs:read', 'logs:write'] WHERE id = 'admin';
UPDATE roles SET permissions = permissions || ARRAY['logs:read'] WHERE id IN ('viewer', 'developer');
