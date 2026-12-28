-- Row-level security as a backstop behind the application's own checks, version stamps for
-- every mutable resource, and stored responses for idempotent POSTs.
--
-- A transaction states its scope with set_config (see Store::begin). With no scope set, tenant
-- tables show no rows at all. FORCE applies the policies to the table owner too; only superusers
-- and BYPASSRLS roles skip them, and the gateway warns at startup if it connects as one. Later
-- migrations that change rows in these tables must set lv.scope_all themselves.

ALTER TABLE roles ADD COLUMN updated_at timestamptz NOT NULL DEFAULT now();

CREATE TABLE idempotency_keys (
    key_hash     bytea PRIMARY KEY,    -- HMAC(pepper, caller + client key); the client's key is not stored
    fingerprint  bytea NOT NULL,       -- SHA-256 of method, path and body
    status       integer,              -- NULL while the first request is still running
    response     bytea,                -- encrypted with a key only the client's key can derive
    created_at   timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX idempotency_keys_created_idx ON idempotency_keys (created_at);

CREATE FUNCTION lv_scope_all() RETURNS boolean LANGUAGE sql STABLE AS
$$ SELECT coalesce(current_setting('lv.scope_all', true) = 'on', false) $$;

CREATE FUNCTION lv_scope_ids(setting text) RETURNS uuid[] LANGUAGE sql STABLE AS
$$ SELECT coalesce(string_to_array(nullif(current_setting(setting, true), ''), ',')::uuid[], '{}') $$;

CREATE FUNCTION lv_scope_user() RETURNS uuid LANGUAGE sql STABLE AS
$$ SELECT nullif(current_setting('lv.scope_user', true), '')::uuid $$;

-- parent_* grant reading a scope's ancestors only: a team's holder must see its organization's
-- model ceiling, without gaining the organization's other teams.

ALTER TABLE organizations ENABLE ROW LEVEL SECURITY;
ALTER TABLE organizations FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON organizations
    USING (lv_scope_all() OR id = ANY (lv_scope_ids('lv.scope_orgs')));
CREATE POLICY parent_read ON organizations FOR SELECT
    USING (id = ANY (lv_scope_ids('lv.scope_parent_orgs')));

ALTER TABLE teams ENABLE ROW LEVEL SECURITY;
ALTER TABLE teams FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON teams
    USING (lv_scope_all() OR organization_id = ANY (lv_scope_ids('lv.scope_orgs')) OR id = ANY (lv_scope_ids('lv.scope_teams')));
CREATE POLICY parent_read ON teams FOR SELECT
    USING (id = ANY (lv_scope_ids('lv.scope_parent_teams')));

ALTER TABLE projects ENABLE ROW LEVEL SECURITY;
ALTER TABLE projects FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON projects
    USING (
        lv_scope_all()
        OR id = ANY (lv_scope_ids('lv.scope_projects'))
        OR team_id = ANY (lv_scope_ids('lv.scope_teams'))
        OR EXISTS (SELECT 1 FROM teams t WHERE t.id = projects.team_id AND t.organization_id = ANY (lv_scope_ids('lv.scope_orgs')))
    );

ALTER TABLE organization_members ENABLE ROW LEVEL SECURITY;
ALTER TABLE organization_members FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON organization_members
    USING (lv_scope_all() OR organization_id = ANY (lv_scope_ids('lv.scope_orgs')));
CREATE POLICY related_read ON organization_members FOR SELECT
    USING (user_id = lv_scope_user() OR organization_id = ANY (lv_scope_ids('lv.scope_parent_orgs')));

ALTER TABLE team_members ENABLE ROW LEVEL SECURITY;
ALTER TABLE team_members FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON team_members
    USING (
        lv_scope_all()
        OR team_id = ANY (lv_scope_ids('lv.scope_teams'))
        OR EXISTS (SELECT 1 FROM teams t WHERE t.id = team_members.team_id AND t.organization_id = ANY (lv_scope_ids('lv.scope_orgs')))
    );
CREATE POLICY related_read ON team_members FOR SELECT
    USING (user_id = lv_scope_user() OR team_id = ANY (lv_scope_ids('lv.scope_parent_teams')));

ALTER TABLE role_bindings ENABLE ROW LEVEL SECURITY;
ALTER TABLE role_bindings FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON role_bindings
    USING (
        lv_scope_all()
        OR (scope_type = 'organization' AND scope_id = ANY (lv_scope_ids('lv.scope_orgs')))
        OR (scope_type = 'team' AND (
            scope_id = ANY (lv_scope_ids('lv.scope_teams'))
            OR EXISTS (SELECT 1 FROM teams t WHERE t.id = role_bindings.scope_id AND t.organization_id = ANY (lv_scope_ids('lv.scope_orgs')))
        ))
        OR (scope_type = 'project' AND (
            scope_id = ANY (lv_scope_ids('lv.scope_projects'))
            OR EXISTS (
                SELECT 1 FROM projects p JOIN teams t ON t.id = p.team_id
                WHERE p.id = role_bindings.scope_id
                  AND (p.team_id = ANY (lv_scope_ids('lv.scope_teams')) OR t.organization_id = ANY (lv_scope_ids('lv.scope_orgs')))
            )
        ))
    );
CREATE POLICY own_read ON role_bindings FOR SELECT
    USING (user_id = lv_scope_user());

ALTER TABLE api_keys ENABLE ROW LEVEL SECURITY;
ALTER TABLE api_keys FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON api_keys
    USING (
        lv_scope_all()
        OR organization_id = ANY (lv_scope_ids('lv.scope_orgs'))
        OR team_id = ANY (lv_scope_ids('lv.scope_teams'))
        OR project_id = ANY (lv_scope_ids('lv.scope_projects'))
        OR user_id = lv_scope_user()
    );

ALTER TABLE customers ENABLE ROW LEVEL SECURITY;
ALTER TABLE customers FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON customers
    USING (lv_scope_all() OR organization_id = ANY (lv_scope_ids('lv.scope_orgs')));

-- Append-only: rows can be added under any scope and read within one; with no UPDATE or DELETE
-- policy, nobody but a superuser can change them.
ALTER TABLE audit_log ENABLE ROW LEVEL SECURITY;
ALTER TABLE audit_log FORCE ROW LEVEL SECURITY;
CREATE POLICY append ON audit_log FOR INSERT WITH CHECK (true);
CREATE POLICY tenant_read ON audit_log FOR SELECT
    USING (lv_scope_all() OR organization_id = ANY (lv_scope_ids('lv.scope_orgs')) OR team_id = ANY (lv_scope_ids('lv.scope_teams')));
