-- Dashboard logins, identities from external providers, invitations and access groups.

ALTER TABLE users ADD COLUMN password_hash text;   -- Argon2id; NULL for users who only sign in through a provider

-- Which external identity is which user. Stable across a change of email at the provider.
CREATE TABLE user_identities (
    provider    text NOT NULL,
    subject     text NOT NULL,
    user_id     uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    created_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (provider, subject)
);
CREATE INDEX user_identities_user_idx ON user_identities (user_id);

CREATE TABLE sessions (
    token_hash    bytea PRIMARY KEY,                 -- HMAC(pepper, token); the cookie's token is not stored
    user_id       uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    provider      text NOT NULL,                     -- `password`, or the provider that signed the user in
    grants        jsonb NOT NULL DEFAULT '[]',       -- roles the provider's groups mapped to, for this session only
    ip            text,
    user_agent    text,
    created_at    timestamptz NOT NULL DEFAULT now(),
    last_seen_at  timestamptz NOT NULL DEFAULT now(),
    expires_at    timestamptz NOT NULL
);
CREATE INDEX sessions_user_idx ON sessions (user_id);
CREATE INDEX sessions_expiry_idx ON sessions (expires_at);

-- Shared across instances, so a login throttle cannot be dodged by reaching another one.
CREATE TABLE login_attempts (
    key           text PRIMARY KEY,                  -- `email:<address>` or `ip:<address>`
    failures      integer NOT NULL DEFAULT 0,
    locked_until  timestamptz,
    updated_at    timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE password_resets (
    token_hash  bytea PRIMARY KEY,
    user_id     uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    created_by  text NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now(),
    expires_at  timestamptz NOT NULL,
    used_at     timestamptz
);

CREATE TABLE invitations (
    id               uuid PRIMARY KEY,
    token_hash       bytea NOT NULL UNIQUE,
    email            text NOT NULL,
    organization_id  uuid REFERENCES organizations (id) ON DELETE CASCADE,
    team_id          uuid REFERENCES teams (id) ON DELETE CASCADE,
    role_id          text REFERENCES roles (id) ON DELETE RESTRICT,
    created_by       text NOT NULL,
    expires_at       timestamptz NOT NULL,
    accepted_at      timestamptz,
    accepted_by      uuid REFERENCES users (id) ON DELETE SET NULL,
    revoked_at       timestamptz,
    created_at       timestamptz NOT NULL DEFAULT now(),
    updated_at       timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX invitations_org_idx ON invitations (organization_id);
CREATE INDEX invitations_team_idx ON invitations (team_id);

ALTER TABLE invitations ENABLE ROW LEVEL SECURITY;
ALTER TABLE invitations FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON invitations
    USING (
        lv_scope_all()
        OR organization_id = ANY (lv_scope_ids('lv.scope_orgs'))
        OR team_id = ANY (lv_scope_ids('lv.scope_teams'))
    );

-- A named set of models, referenced from any allow-list as `group:<id>`.
CREATE TABLE access_groups (
    id               uuid PRIMARY KEY,
    organization_id  uuid REFERENCES organizations (id) ON DELETE RESTRICT,  -- NULL: usable instance-wide
    name             text NOT NULL,
    description      text,
    models           text[] NOT NULL DEFAULT '{}',
    created_at       timestamptz NOT NULL DEFAULT now(),
    updated_at       timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX access_groups_name_key
    ON access_groups (coalesce(organization_id, '00000000-0000-0000-0000-000000000000'), lower(name));

ALTER TABLE access_groups ENABLE ROW LEVEL SECURITY;
ALTER TABLE access_groups FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON access_groups
    USING (lv_scope_all() OR organization_id = ANY (lv_scope_ids('lv.scope_orgs')));
-- Everyone inside an organization can read its groups, and any scoped caller the shared ones.
CREATE POLICY shared_read ON access_groups FOR SELECT
    USING (organization_id IS NULL OR organization_id = ANY (lv_scope_ids('lv.scope_parent_orgs')));

UPDATE roles SET permissions = permissions || ARRAY['access_groups:read', 'access_groups:write', 'invitations:write'] WHERE id = 'admin';
UPDATE roles SET permissions = permissions || ARRAY['access_groups:read'] WHERE id IN ('viewer', 'developer');
