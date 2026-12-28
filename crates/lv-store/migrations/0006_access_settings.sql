-- The rest of identity and access: per-key model aliases and scheduled rotation, user and customer
-- limits, roles and teams from an identity provider's groups, tokens that act as a key, providers
-- configured at runtime, command-line sign-in, and models a team brings with its own credentials.

ALTER TABLE api_keys
    ADD COLUMN aliases                jsonb NOT NULL DEFAULT '{}',  -- model a client names -> model it gets
    ADD COLUMN rotation_interval_secs bigint,
    ADD COLUMN rotation_grace_secs    bigint,
    ADD COLUMN next_rotation_at       timestamptz,
    ADD COLUMN expiry_alert_sent_at   timestamptz;
CREATE INDEX api_keys_rotation_idx ON api_keys (next_rotation_at) WHERE next_rotation_at IS NOT NULL AND deleted_at IS NULL;
CREATE INDEX api_keys_expiry_idx ON api_keys (expires_at) WHERE expires_at IS NOT NULL AND deleted_at IS NULL;
CREATE INDEX api_keys_name_idx ON api_keys (lower(name));

ALTER TABLE users ADD COLUMN models text[] NOT NULL DEFAULT '{}';                -- empty = no restriction
ALTER TABLE customers ADD COLUMN allowed_regions text[] NOT NULL DEFAULT '{}';   -- empty = any; entries may end in `*`
ALTER TABLE teams ADD COLUMN self_join boolean NOT NULL DEFAULT false;

-- Who added a membership: `manual`, or `idp:<provider>` for one kept in step with a provider's groups.
ALTER TABLE team_members ADD COLUMN source text NOT NULL DEFAULT 'manual';
ALTER TABLE organization_members ADD COLUMN source text NOT NULL DEFAULT 'manual';

-- Members of a provider's group hold a role at a scope, and optionally belong to the scope's team.
CREATE TABLE group_bindings (
    id           uuid PRIMARY KEY,
    provider     text,                 -- issuer the group comes from; NULL for any configured provider
    group_name   text NOT NULL,
    role_id      text REFERENCES roles (id) ON DELETE RESTRICT,   -- NULL: membership only
    scope_type   text NOT NULL CHECK (scope_type IN ('instance', 'organization', 'team', 'project')),
    scope_id     uuid,
    team_member  boolean NOT NULL DEFAULT false,
    created_at   timestamptz NOT NULL DEFAULT now(),
    CHECK ((scope_type = 'instance') = (scope_id IS NULL)),
    CHECK (role_id IS NOT NULL OR team_member),
    CHECK (NOT team_member OR scope_type = 'team')
);
CREATE UNIQUE INDEX group_bindings_key ON group_bindings (
    coalesce(provider, ''), group_name, coalesce(role_id, ''), scope_type,
    coalesce(scope_id, '00000000-0000-0000-0000-000000000000')
);
CREATE INDEX group_bindings_group_idx ON group_bindings (group_name);

ALTER TABLE group_bindings ENABLE ROW LEVEL SECURITY;
ALTER TABLE group_bindings FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON group_bindings
    USING (
        lv_scope_all()
        OR (scope_type = 'organization' AND scope_id = ANY (lv_scope_ids('lv.scope_orgs')))
        OR (scope_type = 'team' AND (
            scope_id = ANY (lv_scope_ids('lv.scope_teams'))
            OR EXISTS (SELECT 1 FROM teams t WHERE t.id = group_bindings.scope_id AND t.organization_id = ANY (lv_scope_ids('lv.scope_orgs')))
        ))
        OR (scope_type = 'project' AND (
            scope_id = ANY (lv_scope_ids('lv.scope_projects'))
            OR EXISTS (
                SELECT 1 FROM projects p JOIN teams t ON t.id = p.team_id
                WHERE p.id = group_bindings.scope_id
                  AND (p.team_id = ANY (lv_scope_ids('lv.scope_teams')) OR t.organization_id = ANY (lv_scope_ids('lv.scope_orgs')))
            )
        ))
    );

-- A verified token from `issuer` whose subject is `subject` acts as this key.
CREATE TABLE jwt_key_mappings (
    id          uuid PRIMARY KEY,
    issuer      text NOT NULL,
    subject     text NOT NULL,
    key_id      uuid NOT NULL REFERENCES api_keys (id) ON DELETE CASCADE,
    created_by  text NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now(),
    UNIQUE (issuer, subject)
);
CREATE INDEX jwt_key_mappings_key_idx ON jwt_key_mappings (key_id);

-- Visible exactly when the key is: the subquery runs under api_keys' own policy.
ALTER TABLE jwt_key_mappings ENABLE ROW LEVEL SECURITY;
ALTER TABLE jwt_key_mappings FORCE ROW LEVEL SECURITY;
CREATE POLICY through_key ON jwt_key_mappings
    USING (lv_scope_all() OR EXISTS (SELECT 1 FROM api_keys k WHERE k.id = jwt_key_mappings.key_id));

-- Single sign-on providers added at runtime, beside those in the config file.
CREATE TABLE sso_providers (
    id             text PRIMARY KEY,
    issuer         text NOT NULL,
    client_id      text NOT NULL,
    client_secret  bytea NOT NULL,            -- encrypted with a key derived from the pepper and this id
    redirect_uri   text NOT NULL,
    scopes         text[] NOT NULL,
    identity       jsonb NOT NULL DEFAULT '{}',
    enabled        boolean NOT NULL DEFAULT true,
    created_at     timestamptz NOT NULL DEFAULT now(),
    updated_at     timestamptz NOT NULL DEFAULT now()
);
ALTER TABLE sso_providers ENABLE ROW LEVEL SECURITY;
ALTER TABLE sso_providers FORCE ROW LEVEL SECURITY;
CREATE POLICY instance_all ON sso_providers USING (lv_scope_all());

-- A command-line sign-in in progress (RFC 8628): started by the tool, approved in a browser.
CREATE TABLE cli_logins (
    device_hash   bytea PRIMARY KEY,          -- HMAC(pepper, device code); the tool holds the code itself
    user_code     text NOT NULL UNIQUE,
    user_id       uuid REFERENCES users (id) ON DELETE CASCADE,    -- set on approval
    team_id       uuid REFERENCES teams (id) ON DELETE CASCADE,
    approved_at   timestamptz,
    consumed_at   timestamptz,
    last_poll_at  timestamptz,
    expires_at    timestamptz NOT NULL,
    created_at    timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX cli_logins_expiry_idx ON cli_logins (expires_at);

-- A model a team brings with its own credentials. Reachable only by that team.
CREATE TABLE team_models (
    id                  uuid PRIMARY KEY,
    team_id             uuid NOT NULL REFERENCES teams (id) ON DELETE CASCADE,
    organization_id     uuid REFERENCES organizations (id) ON DELETE CASCADE,
    name                text NOT NULL,      -- what the team's callers ask for
    provider            text NOT NULL,
    model               text NOT NULL,
    api_base            text,
    api_version         text,
    region              text,
    secrets             bytea NOT NULL,     -- encrypted with a key derived from the pepper and this id
    has_api_key         boolean NOT NULL,
    credential_names    text[] NOT NULL DEFAULT '{}',
    weight              integer NOT NULL DEFAULT 1,
    order_index         integer NOT NULL DEFAULT 0,
    rpm                 bigint,
    tpm                 bigint,
    max_parallel        integer,
    timeout_ms          bigint,
    stream_timeout_ms   bigint,
    max_input_tokens    bigint,
    mode                text NOT NULL DEFAULT 'chat',
    created_by          text NOT NULL,
    created_at          timestamptz NOT NULL DEFAULT now(),
    updated_at          timestamptz NOT NULL DEFAULT now(),
    UNIQUE (team_id, name, provider, model)
);
CREATE INDEX team_models_team_idx ON team_models (team_id);

ALTER TABLE team_models ENABLE ROW LEVEL SECURITY;
ALTER TABLE team_models FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON team_models
    USING (lv_scope_all() OR team_id = ANY (lv_scope_ids('lv.scope_teams')) OR organization_id = ANY (lv_scope_ids('lv.scope_orgs')));

UPDATE roles SET permissions = permissions || ARRAY['models:write'] WHERE id = 'admin';
