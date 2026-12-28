-- Spending limits. A budget is a reusable definition; an assignment applies it to one entity, optionally
-- for one model, and keeps that entity's own spend for the current window. This row is the record:
-- it is updated in the same transaction as the request log, so a replayed event adds nothing.

CREATE TABLE budgets (
    id                        uuid PRIMARY KEY,
    organization_id           uuid REFERENCES organizations (id) ON DELETE RESTRICT,  -- NULL: instance-wide
    name                      text NOT NULL,
    max_budget                numeric(20, 10),        -- NULL: track and alert only
    soft_budget               numeric(20, 10),        -- alerts when crossed, blocks nothing
    duration                  text,                   -- 1h, 1d, 7d, 1w, 1mo, 1y; NULL: never resets
    timezone                  text NOT NULL DEFAULT 'UTC',
    temp_increase             numeric(20, 10),
    temp_increase_expires_at  timestamptz,
    per_session               boolean NOT NULL DEFAULT false,  -- applies to each session on its own
    created_by                text NOT NULL,
    created_at                timestamptz NOT NULL DEFAULT now(),
    updated_at                timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX budgets_name_key
    ON budgets (coalesce(organization_id, '00000000-0000-0000-0000-000000000000'), lower(name));

ALTER TABLE budgets ENABLE ROW LEVEL SECURITY;
ALTER TABLE budgets FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON budgets
    USING (lv_scope_all() OR organization_id = ANY (lv_scope_ids('lv.scope_orgs')));
-- Those inside an organization can see what limits apply to them, and any scoped caller the shared ones.
CREATE POLICY shared_read ON budgets FOR SELECT
    USING (
        (organization_id IS NULL AND coalesce(current_setting('lv.scope_all', true), '') <> '')
        OR organization_id = ANY (lv_scope_ids('lv.scope_parent_orgs'))
    );

-- Shared access groups had the same gap: with no scope set at all, they showed. No scope means no rows.
-- A setting once used on a pooled connection reads back as empty rather than NULL, so test for both.
ALTER POLICY shared_read ON access_groups
    USING (
        (organization_id IS NULL AND coalesce(current_setting('lv.scope_all', true), '') <> '')
        OR organization_id = ANY (lv_scope_ids('lv.scope_parent_orgs'))
    );

CREATE TABLE budget_assignments (
    id               uuid PRIMARY KEY,
    budget_id        uuid NOT NULL REFERENCES budgets (id) ON DELETE RESTRICT,
    entity_type      text NOT NULL CHECK (entity_type IN
        ('key', 'user', 'team', 'team_member', 'project', 'organization', 'organization_member', 'customer', 'tag', 'provider')),
    entity_id        text NOT NULL,
    model            text NOT NULL DEFAULT '',   -- '' for all models; may end in `*`
    fallback_model   text,                       -- used instead of refusing, once exhausted
    organization_id  uuid,                       -- where it sits, for row-level security
    team_id          uuid,
    spend            numeric(24, 10) NOT NULL DEFAULT 0,
    window_start     timestamptz NOT NULL DEFAULT now(),
    reset_at         timestamptz,
    created_by       text NOT NULL,
    created_at       timestamptz NOT NULL DEFAULT now(),
    UNIQUE (entity_type, entity_id, model)
);
CREATE INDEX budget_assignments_budget_idx ON budget_assignments (budget_id);
CREATE INDEX budget_assignments_reset_idx ON budget_assignments (reset_at) WHERE reset_at IS NOT NULL;

ALTER TABLE budget_assignments ENABLE ROW LEVEL SECURITY;
ALTER TABLE budget_assignments FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON budget_assignments
    USING (lv_scope_all() OR organization_id = ANY (lv_scope_ids('lv.scope_orgs')) OR team_id = ANY (lv_scope_ids('lv.scope_teams')));

UPDATE roles SET permissions = permissions || ARRAY['budgets:read', 'budgets:write'] WHERE id = 'admin';
UPDATE roles SET permissions = permissions || ARRAY['budgets:read'] WHERE id IN ('viewer', 'developer');
