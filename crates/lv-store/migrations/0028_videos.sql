-- Videos made through `/v1/videos`: handed to a deployment of the model asked for and followed
-- until they end, when what they cost (by the second) is recorded once.

CREATE TABLE videos (
    id                  text PRIMARY KEY,         -- video_lv_<random>
    key_id              uuid REFERENCES api_keys (id) ON DELETE CASCADE,
    user_id             uuid REFERENCES users (id) ON DELETE CASCADE,
    team_id             uuid REFERENCES teams (id) ON DELETE CASCADE,
    project_id          uuid REFERENCES projects (id) ON DELETE CASCADE,
    organization_id     uuid REFERENCES organizations (id) ON DELETE CASCADE,
    model_group         text NOT NULL,
    deployment_id       text NOT NULL,
    provider            text NOT NULL,
    upstream_model      text NOT NULL,
    upstream_id         text NOT NULL,
    status              text NOT NULL,
    progress            integer NOT NULL DEFAULT 0,
    seconds             text,
    size                text,
    prompt              text,
    remixed_from        text,
    error               jsonb,
    -- What it cost, once it has ended and been settled.
    cost                numeric,
    settled             boolean NOT NULL DEFAULT false,
    created_at          timestamptz NOT NULL DEFAULT now(),
    updated_at          timestamptz NOT NULL DEFAULT now(),
    completed_at        timestamptz,
    next_poll_at        timestamptz NOT NULL DEFAULT now(),
    expires_at          timestamptz NOT NULL
);
CREATE INDEX videos_poll_idx ON videos (next_poll_at) WHERE NOT settled;
CREATE INDEX videos_key_idx ON videos (key_id, created_at DESC);

ALTER TABLE videos ENABLE ROW LEVEL SECURITY;
ALTER TABLE videos FORCE ROW LEVEL SECURITY;
CREATE POLICY owner_all ON videos
    USING (
        lv_scope_all()
        OR key_id = lv_scope_key()
        OR project_id = ANY (lv_scope_ids('lv.scope_projects'))
        OR (project_id IS NULL AND team_id = ANY (lv_scope_ids('lv.scope_teams')))
        OR (project_id IS NULL AND team_id IS NULL AND user_id = lv_scope_user())
    );
