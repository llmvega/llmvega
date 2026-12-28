-- Search tools added while running, shared (an instance administrator's) or one organization's own;
-- the configuration file can name more. The service's key is sealed by the caller and never shown.
-- Who may use one is granted in object_permissions (object_type 'search_tool', by name).

CREATE TABLE search_tools (
    id                uuid PRIMARY KEY,
    name              text NOT NULL UNIQUE CHECK (name ~ '^[A-Za-z0-9_-]{1,64}$'),
    description       text,
    provider          text NOT NULL CHECK (provider IN ('perplexity', 'tavily', 'exa', 'brave', 'google_pse', 'serper', 'searxng')),
    api_base          text,
    engine_id         text,
    organization_id   uuid REFERENCES organizations (id) ON DELETE CASCADE,
    sealed            bytea,
    cost_per_query    numeric CHECK (cost_per_query >= 0),
    available_to_all  boolean NOT NULL DEFAULT false,
    enabled           boolean NOT NULL DEFAULT true,
    timeout_ms        integer NOT NULL DEFAULT 30000 CHECK (timeout_ms BETWEEN 1 AND 600000),
    created_by        text NOT NULL,
    created_at        timestamptz NOT NULL DEFAULT now(),
    updated_by        text NOT NULL,
    updated_at        timestamptz NOT NULL DEFAULT now()
);

ALTER TABLE search_tools ENABLE ROW LEVEL SECURITY;
ALTER TABLE search_tools FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON search_tools
    USING (lv_scope_all() OR organization_id = ANY (lv_scope_ids('lv.scope_orgs')));
-- Shared tools, and an organization's, can be seen by those within it, to be granted them.
CREATE POLICY shared_read ON search_tools FOR SELECT
    USING (organization_id IS NULL OR organization_id = ANY (lv_scope_ids('lv.scope_parent_orgs')));

UPDATE roles SET permissions = permissions || ARRAY['search_tools:read', 'search_tools:write'] WHERE id = 'admin';
UPDATE roles SET permissions = permissions || ARRAY['search_tools:read'] WHERE id IN ('viewer', 'developer');
