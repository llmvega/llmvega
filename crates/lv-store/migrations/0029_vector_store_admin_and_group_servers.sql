-- Vector stores through the management API, and MCP servers in access groups.

-- An organization's administrators see the stores made within it, as they see its teams' logs.
-- Calls to /v1 never carry organizations in their scope, so this widens nothing there.
CREATE POLICY organization_admin ON vector_stores
    USING (organization_id = ANY (lv_scope_ids('lv.scope_orgs')));

UPDATE roles SET permissions = permissions || ARRAY['vector_stores:read', 'vector_stores:write'] WHERE id = 'admin';
UPDATE roles SET permissions = permissions || ARRAY['vector_stores:read'] WHERE id IN ('viewer', 'developer');

-- MCP servers, by name, granted together: an object_permissions grant of `group:<id>` reaches
-- each of them.
ALTER TABLE access_groups ADD COLUMN mcp_servers text[] NOT NULL DEFAULT '{}';
