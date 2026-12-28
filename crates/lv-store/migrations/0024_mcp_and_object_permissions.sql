-- MCP servers added while running, shared (an instance administrator's) or one organization's own;
-- the configuration file can name more. What is sent to a server (its headers, which may carry a
-- token) is sealed by the caller. `header_names` says which headers are set, without their values.

CREATE TABLE mcp_servers (
    id                uuid PRIMARY KEY,
    name              text NOT NULL UNIQUE CHECK (name ~ '^[A-Za-z0-9_-]{1,64}$' AND position('__' IN name) = 0),
    description       text,
    url               text NOT NULL,
    organization_id   uuid REFERENCES organizations (id) ON DELETE CASCADE,
    sealed            bytea,
    header_names      text[] NOT NULL DEFAULT '{}',
    allowed_tools     text[] NOT NULL DEFAULT '{}',
    available_to_all  boolean NOT NULL DEFAULT false,
    enabled           boolean NOT NULL DEFAULT true,
    timeout_ms        integer NOT NULL DEFAULT 30000 CHECK (timeout_ms BETWEEN 1 AND 600000),
    created_by        text NOT NULL,
    created_at        timestamptz NOT NULL DEFAULT now(),
    updated_by        text NOT NULL,
    updated_at        timestamptz NOT NULL DEFAULT now()
);

ALTER TABLE mcp_servers ENABLE ROW LEVEL SECURITY;
ALTER TABLE mcp_servers FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON mcp_servers
    USING (lv_scope_all() OR organization_id = ANY (lv_scope_ids('lv.scope_orgs')));
-- Shared servers, and an organization's, can be seen by those within it, to be granted them.
CREATE POLICY shared_read ON mcp_servers FOR SELECT
    USING (organization_id IS NULL OR organization_id = ANY (lv_scope_ids('lv.scope_parent_orgs')));

-- Who may use what: a key, a user, a team, a project or an organization is granted an MCP server
-- (all its tools, or those named), and later vector stores and search tools. A grant to a team
-- reaches every key of the team, and so on up. `organization_id` and `team_id` place the row where
-- those who administer the subject can see it.

CREATE TABLE object_permissions (
    id               uuid PRIMARY KEY,
    subject_type     text NOT NULL CHECK (subject_type IN ('key', 'user', 'team', 'project', 'organization')),
    subject_id       uuid NOT NULL,
    object_type      text NOT NULL CHECK (object_type IN ('mcp_server', 'vector_store', 'search_tool')),
    object_id        text NOT NULL CHECK (length(object_id) BETWEEN 1 AND 200),
    -- For an MCP server: the only tools granted; empty grants all it offers.
    tools            text[] NOT NULL DEFAULT '{}',
    organization_id  uuid,
    team_id          uuid,
    created_by       text NOT NULL,
    created_at       timestamptz NOT NULL DEFAULT now(),
    UNIQUE (subject_type, subject_id, object_type, object_id)
);

CREATE INDEX object_permissions_object_idx ON object_permissions (object_type, object_id);

ALTER TABLE object_permissions ENABLE ROW LEVEL SECURITY;
ALTER TABLE object_permissions FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON object_permissions
    USING (lv_scope_all() OR organization_id = ANY (lv_scope_ids('lv.scope_orgs')) OR team_id = ANY (lv_scope_ids('lv.scope_teams')));

UPDATE roles SET permissions = permissions || ARRAY['mcp_servers:read', 'mcp_servers:write'] WHERE id = 'admin';
UPDATE roles SET permissions = permissions || ARRAY['mcp_servers:read'] WHERE id IN ('viewer', 'developer');
