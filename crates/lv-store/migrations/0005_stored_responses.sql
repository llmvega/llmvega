-- Stored Responses API responses: conversation content, kept only when enabled, until it expires.
-- Who can use one is decided here as well as in the application (see the policy).

CREATE TABLE stored_responses (
    id               text PRIMARY KEY,                -- resp_<random>; given to the client
    key_id           uuid REFERENCES api_keys (id) ON DELETE CASCADE,
    user_id          uuid REFERENCES users (id) ON DELETE CASCADE,
    team_id          uuid REFERENCES teams (id) ON DELETE CASCADE,
    project_id       uuid REFERENCES projects (id) ON DELETE CASCADE,
    organization_id  uuid REFERENCES organizations (id) ON DELETE CASCADE,
    previous_id      text,                            -- not a foreign key: the earlier one may be gone, which a chain must notice
    model            text NOT NULL,
    status           text NOT NULL,
    input            jsonb NOT NULL,                  -- this request's items only
    response         jsonb NOT NULL,                  -- the response as returned
    created_at       timestamptz NOT NULL DEFAULT now(),
    expires_at       timestamptz NOT NULL
);
CREATE INDEX stored_responses_expiry_idx ON stored_responses (expires_at);
CREATE INDEX stored_responses_key_idx ON stored_responses (key_id);
CREATE INDEX stored_responses_team_idx ON stored_responses (team_id);

CREATE FUNCTION lv_scope_key() RETURNS uuid LANGUAGE sql STABLE AS
$$ SELECT nullif(current_setting('lv.scope_key', true), '')::uuid $$;

-- The narrowest thing a response belongs to: its project, else its team, else its user. The key
-- that made it can always reach it.
ALTER TABLE stored_responses ENABLE ROW LEVEL SECURITY;
ALTER TABLE stored_responses FORCE ROW LEVEL SECURITY;
CREATE POLICY owner_all ON stored_responses
    USING (
        lv_scope_all()
        OR key_id = lv_scope_key()
        OR project_id = ANY (lv_scope_ids('lv.scope_projects'))
        OR (project_id IS NULL AND team_id = ANY (lv_scope_ids('lv.scope_teams')))
        OR (project_id IS NULL AND team_id IS NULL AND user_id = lv_scope_user())
    );
