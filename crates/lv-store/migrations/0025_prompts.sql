-- Prompts: versioned message templates a request names with `prompt_id`, filling their variables
-- with `prompt_variables`. A prompt is shared (an instance administrator's), an organization's or a
-- team's; a request finds its team's first, then its organization's, then a shared one. One
-- version is live, used unless a request asks for another; going back is making an older one live.

CREATE TABLE prompts (
    id               uuid PRIMARY KEY,
    name             text NOT NULL CHECK (name ~ '^[A-Za-z0-9_-]{1,64}$'),
    description      text,
    organization_id  uuid REFERENCES organizations (id) ON DELETE CASCADE,
    team_id          uuid REFERENCES teams (id) ON DELETE CASCADE,
    live_version     integer,
    created_by       text NOT NULL,
    created_at       timestamptz NOT NULL DEFAULT now(),
    updated_by       text NOT NULL,
    updated_at       timestamptz NOT NULL DEFAULT now(),
    UNIQUE NULLS NOT DISTINCT (organization_id, team_id, name)
);

CREATE INDEX prompts_name_idx ON prompts (name);

ALTER TABLE prompts ENABLE ROW LEVEL SECURITY;
ALTER TABLE prompts FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON prompts
    USING (lv_scope_all() OR organization_id = ANY (lv_scope_ids('lv.scope_orgs')) OR team_id = ANY (lv_scope_ids('lv.scope_teams')));
-- Shared prompts can be read by everyone who can read prompts.
CREATE POLICY shared_read ON prompts FOR SELECT USING (organization_id IS NULL AND team_id IS NULL);

CREATE TABLE prompt_versions (
    prompt_id   uuid NOT NULL REFERENCES prompts (id) ON DELETE CASCADE,
    version     integer NOT NULL CHECK (version > 0),
    -- [{role, content}], content with `{{name}}` where a variable goes.
    messages    jsonb NOT NULL,
    -- Used when a request names no model.
    model       text,
    -- Defaults for the request, such as `temperature`.
    parameters  jsonb NOT NULL DEFAULT '{}',
    -- The variables the messages use, in order.
    variables   text[] NOT NULL DEFAULT '{}',
    note        text,
    created_by  text NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (prompt_id, version)
);

ALTER TABLE prompt_versions ENABLE ROW LEVEL SECURITY;
ALTER TABLE prompt_versions FORCE ROW LEVEL SECURITY;
-- A version is seen with its prompt, and changed only by those who may change the prompt.
CREATE POLICY seen_with_prompt ON prompt_versions FOR SELECT USING (EXISTS (SELECT 1 FROM prompts p WHERE p.id = prompt_id));
CREATE POLICY tenant_all ON prompt_versions
    USING (EXISTS (SELECT 1 FROM prompts p WHERE p.id = prompt_id AND (lv_scope_all()
        OR p.organization_id = ANY (lv_scope_ids('lv.scope_orgs')) OR p.team_id = ANY (lv_scope_ids('lv.scope_teams')))));

ALTER TABLE prompts ADD CONSTRAINT prompts_live_version_fk
    FOREIGN KEY (id, live_version) REFERENCES prompt_versions (prompt_id, version) DEFERRABLE INITIALLY DEFERRED;

UPDATE roles SET permissions = permissions || ARRAY['prompts:read', 'prompts:write'] WHERE id = 'admin';
UPDATE roles SET permissions = permissions || ARRAY['prompts:read'] WHERE id IN ('viewer', 'developer');
