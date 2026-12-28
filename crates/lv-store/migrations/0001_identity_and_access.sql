-- Stage 7 batch 1: tenancy, identity, access and audit (ARCHITECTURE.md §7.1, §7.2, §7.5).

CREATE TABLE organizations (
    id          uuid PRIMARY KEY,
    name        text NOT NULL,
    models      text[] NOT NULL DEFAULT '{}',   -- empty = no restriction
    blocked     boolean NOT NULL DEFAULT false,
    metadata    jsonb NOT NULL DEFAULT '{}',
    created_at  timestamptz NOT NULL DEFAULT now(),
    updated_at  timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX organizations_name_key ON organizations (lower(name));

CREATE TABLE teams (
    id              uuid PRIMARY KEY,
    organization_id uuid REFERENCES organizations (id) ON DELETE RESTRICT,
    name            text NOT NULL,
    models          text[] NOT NULL DEFAULT '{}',
    blocked         boolean NOT NULL DEFAULT false,
    metadata        jsonb NOT NULL DEFAULT '{}',
    created_at      timestamptz NOT NULL DEFAULT now(),
    updated_at      timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX teams_org_name_key ON teams (coalesce(organization_id, '00000000-0000-0000-0000-000000000000'), lower(name));
CREATE INDEX teams_organization_idx ON teams (organization_id);

CREATE TABLE projects (
    id          uuid PRIMARY KEY,
    team_id     uuid NOT NULL REFERENCES teams (id) ON DELETE RESTRICT,
    name        text NOT NULL,
    description text,
    models      text[] NOT NULL DEFAULT '{}',
    blocked     boolean NOT NULL DEFAULT false,
    metadata    jsonb NOT NULL DEFAULT '{}',
    created_at  timestamptz NOT NULL DEFAULT now(),
    updated_at  timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX projects_team_name_key ON projects (team_id, lower(name));

CREATE TABLE users (
    id          uuid PRIMARY KEY,
    email       text NOT NULL,
    name        text,
    blocked     boolean NOT NULL DEFAULT false,
    metadata    jsonb NOT NULL DEFAULT '{}',
    created_at  timestamptz NOT NULL DEFAULT now(),
    updated_at  timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX users_email_key ON users (lower(email));

-- Membership only; authority comes from role bindings.
CREATE TABLE organization_members (
    organization_id uuid NOT NULL REFERENCES organizations (id) ON DELETE CASCADE,
    user_id         uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    created_at      timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (organization_id, user_id)
);
CREATE INDEX organization_members_user_idx ON organization_members (user_id);

CREATE TABLE team_members (
    team_id     uuid NOT NULL REFERENCES teams (id) ON DELETE CASCADE,
    user_id     uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    created_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (team_id, user_id)
);
CREATE INDEX team_members_user_idx ON team_members (user_id);

CREATE TABLE roles (
    id          text PRIMARY KEY,
    name        text NOT NULL,
    description text,
    permissions text[] NOT NULL,
    builtin     boolean NOT NULL DEFAULT false,
    created_at  timestamptz NOT NULL DEFAULT now()
);

INSERT INTO roles (id, name, description, permissions, builtin) VALUES
    ('owner',     'Owner',     'Full control within the scope, including role bindings',
        ARRAY['*'], true),
    ('admin',     'Admin',     'Manage keys, members, projects and settings within the scope',
        ARRAY['keys:read','keys:write','teams:read','teams:write','teams.members:write','organizations:read',
              'organizations:write','organizations.members:write','projects:read','projects:write','users:read',
              'users:write','audit:read','models:read','roles:read'], true),
    ('developer', 'Developer', 'Create and use API keys within the scope',
        ARRAY['keys:read','keys:write','teams:read','projects:read','organizations:read','models:read'], true),
    ('viewer',    'Viewer',    'Read-only access within the scope',
        ARRAY['keys:read','teams:read','organizations:read','projects:read','users:read','audit:read','models:read','roles:read'], true);

CREATE TABLE role_bindings (
    id          uuid PRIMARY KEY,
    user_id     uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    role_id     text NOT NULL REFERENCES roles (id) ON DELETE RESTRICT,
    scope_type  text NOT NULL CHECK (scope_type IN ('instance', 'organization', 'team', 'project')),
    scope_id    uuid,
    created_at  timestamptz NOT NULL DEFAULT now(),
    CHECK ((scope_type = 'instance') = (scope_id IS NULL))
);
CREATE UNIQUE INDEX role_bindings_key
    ON role_bindings (user_id, role_id, scope_type, coalesce(scope_id, '00000000-0000-0000-0000-000000000000'));
CREATE INDEX role_bindings_user_idx ON role_bindings (user_id);

CREATE TABLE api_keys (
    id                    uuid PRIMARY KEY,
    key_hash              bytea NOT NULL UNIQUE,     -- HMAC-SHA256(pepper, key); the key itself is never stored
    key_prefix            text NOT NULL,             -- e.g. "sk-lv-AbCd", for display
    key_last4             text NOT NULL,
    name                  text,
    user_id               uuid REFERENCES users (id) ON DELETE RESTRICT,
    team_id               uuid REFERENCES teams (id) ON DELETE RESTRICT,
    project_id            uuid REFERENCES projects (id) ON DELETE RESTRICT,
    organization_id       uuid REFERENCES organizations (id) ON DELETE RESTRICT,
    models                text[] NOT NULL DEFAULT '{}',
    scopes                text[] NOT NULL DEFAULT '{inference}',
    metadata              jsonb NOT NULL DEFAULT '{}',
    blocked               boolean NOT NULL DEFAULT false,
    expires_at            timestamptz,
    last_used_at          timestamptz,
    rotation_count        integer NOT NULL DEFAULT 0,
    previous_key_hash     bytea UNIQUE,              -- still valid until previous_valid_until (rotation grace)
    previous_valid_until  timestamptz,
    created_by            text NOT NULL,
    created_at            timestamptz NOT NULL DEFAULT now(),
    updated_at            timestamptz NOT NULL DEFAULT now(),
    deleted_at            timestamptz                -- soft delete keeps the record for audit and spend history
);
CREATE INDEX api_keys_team_idx ON api_keys (team_id) WHERE deleted_at IS NULL;
CREATE INDEX api_keys_user_idx ON api_keys (user_id) WHERE deleted_at IS NULL;
CREATE INDEX api_keys_org_idx ON api_keys (organization_id) WHERE deleted_at IS NULL;

-- Append-only: the application role should hold INSERT and SELECT only (see docs/operations).
CREATE TABLE audit_log (
    id              bigserial PRIMARY KEY,
    at              timestamptz NOT NULL DEFAULT now(),
    actor_type      text NOT NULL,      -- master_key | user
    actor_id        text NOT NULL,
    action          text NOT NULL,      -- e.g. keys.create
    object_type     text NOT NULL,
    object_id       text NOT NULL,
    organization_id uuid,
    team_id         uuid,
    before          jsonb,
    after           jsonb,
    request_id      text
);
CREATE INDEX audit_log_at_idx ON audit_log (at DESC);
CREATE INDEX audit_log_object_idx ON audit_log (object_type, object_id);
CREATE INDEX audit_log_org_idx ON audit_log (organization_id, at DESC);
CREATE INDEX audit_log_team_idx ON audit_log (team_id, at DESC);
