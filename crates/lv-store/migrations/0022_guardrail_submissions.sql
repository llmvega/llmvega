-- Guardrails a team's administrators ask for, for their own team. Each waits for an instance
-- administrator, who sees it with its credentials hidden and approves or declines it. Approving adds
-- the guardrail and attaches it to the team, which is the only place it can apply: a submission may
-- not be on for every request, nor set for models. Its settings are sealed until decided, then
-- dropped, the guardrail itself keeping them once approved.

CREATE TABLE guardrail_submissions (
    id               uuid PRIMARY KEY,
    name             text NOT NULL CHECK (name ~ '^[A-Za-z0-9_-]{1,64}$'),
    team_id          uuid NOT NULL REFERENCES teams (id) ON DELETE CASCADE,
    organization_id  uuid,
    sealed           bytea,
    -- What may be shown and audited: the settings with every credential hidden.
    summary          jsonb NOT NULL,
    note             text,
    status           text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'approved', 'declined', 'withdrawn')),
    decision_note    text,
    guardrail_id     uuid REFERENCES guardrails (id) ON DELETE SET NULL,
    submitted_by     text NOT NULL,
    submitted_at     timestamptz NOT NULL DEFAULT now(),
    decided_by       text,
    decided_at       timestamptz,
    CHECK ((status = 'pending') = (sealed IS NOT NULL))
);

CREATE INDEX guardrail_submissions_pending ON guardrail_submissions (submitted_at) WHERE status = 'pending';

ALTER TABLE guardrail_submissions ENABLE ROW LEVEL SECURITY;
ALTER TABLE guardrail_submissions FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON guardrail_submissions
    USING (lv_scope_all() OR organization_id = ANY (lv_scope_ids('lv.scope_orgs')) OR team_id = ANY (lv_scope_ids('lv.scope_teams')));
