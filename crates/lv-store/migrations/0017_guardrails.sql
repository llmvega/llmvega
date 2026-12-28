-- Guardrails added while running, each sealed whole since its headers can carry a credential.
-- Only instance administrators add them; the configuration file can name more.

CREATE TABLE guardrails (
    id          uuid PRIMARY KEY,
    name        text NOT NULL UNIQUE CHECK (name ~ '^[A-Za-z0-9_-]{1,64}$'),
    enabled     boolean NOT NULL DEFAULT true,
    sealed      bytea NOT NULL,
    created_by  text NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now(),
    updated_by  text NOT NULL,
    updated_at  timestamptz NOT NULL DEFAULT now()
);

ALTER TABLE guardrails ENABLE ROW LEVEL SECURITY;
ALTER TABLE guardrails FORCE ROW LEVEL SECURITY;
CREATE POLICY instance_only ON guardrails USING (lv_scope_all());

-- Which requests a guardrail applies to: those through a key, of a team, project or
-- organization, for a model group, or carrying a tag. Guardrails are named, whether from the file or
-- stored. Organizations' and teams' administrators may attach guardrails to what is theirs.
CREATE TABLE guardrail_attachments (
    id               uuid PRIMARY KEY,
    guardrail        text NOT NULL,
    target_type      text NOT NULL CHECK (target_type IN ('key', 'team', 'project', 'organization', 'model', 'tag')),
    target_id        text NOT NULL,
    organization_id  uuid,
    team_id          uuid,
    created_by       text NOT NULL,
    created_at       timestamptz NOT NULL DEFAULT now(),
    UNIQUE (guardrail, target_type, target_id)
);

ALTER TABLE guardrail_attachments ENABLE ROW LEVEL SECURITY;
ALTER TABLE guardrail_attachments FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON guardrail_attachments
    USING (lv_scope_all() OR organization_id = ANY (lv_scope_ids('lv.scope_orgs')) OR team_id = ANY (lv_scope_ids('lv.scope_teams')));

-- What each guardrail made of a request: [{guardrail, phase, result, ms, ...}].
ALTER TABLE request_logs ADD COLUMN guardrails jsonb;

UPDATE roles SET permissions = permissions || ARRAY['guardrails:read', 'guardrails:write'] WHERE id = 'admin';
UPDATE roles SET permissions = permissions || ARRAY['guardrails:read'] WHERE id IN ('viewer', 'developer');
