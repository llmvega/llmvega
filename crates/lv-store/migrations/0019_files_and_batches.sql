-- Files uploaded through /v1/files, held here and bound to their owner like stored responses, and
-- batches made from them: handed to an OpenAI or Azure OpenAI deployment and followed until they end.

CREATE TABLE managed_files (
    id               text PRIMARY KEY,                -- file-lv-<random>; given to the client
    key_id           uuid REFERENCES api_keys (id) ON DELETE CASCADE,
    user_id          uuid REFERENCES users (id) ON DELETE CASCADE,
    team_id          uuid REFERENCES teams (id) ON DELETE CASCADE,
    project_id       uuid REFERENCES projects (id) ON DELETE CASCADE,
    organization_id  uuid REFERENCES organizations (id) ON DELETE CASCADE,
    purpose          text NOT NULL,
    filename         text NOT NULL,
    bytes            bigint NOT NULL,
    content          bytea NOT NULL,
    created_at       timestamptz NOT NULL DEFAULT now(),
    expires_at       timestamptz NOT NULL
);
CREATE INDEX managed_files_expiry_idx ON managed_files (expires_at);
CREATE INDEX managed_files_key_idx ON managed_files (key_id, created_at DESC);

ALTER TABLE managed_files ENABLE ROW LEVEL SECURITY;
ALTER TABLE managed_files FORCE ROW LEVEL SECURITY;
CREATE POLICY owner_all ON managed_files
    USING (
        lv_scope_all()
        OR key_id = lv_scope_key()
        OR project_id = ANY (lv_scope_ids('lv.scope_projects'))
        OR (project_id IS NULL AND team_id = ANY (lv_scope_ids('lv.scope_teams')))
        OR (project_id IS NULL AND team_id IS NULL AND user_id = lv_scope_user())
    );

CREATE TABLE managed_batches (
    id                      text PRIMARY KEY,         -- batch_lv_<random>
    key_id                  uuid REFERENCES api_keys (id) ON DELETE CASCADE,
    user_id                 uuid REFERENCES users (id) ON DELETE CASCADE,
    team_id                 uuid REFERENCES teams (id) ON DELETE CASCADE,
    project_id              uuid REFERENCES projects (id) ON DELETE CASCADE,
    organization_id         uuid REFERENCES organizations (id) ON DELETE CASCADE,
    endpoint                text NOT NULL,
    completion_window       text NOT NULL,
    model_group             text NOT NULL,
    deployment_id           text NOT NULL,
    provider                text NOT NULL,
    upstream_model          text NOT NULL,
    input_file_id           text NOT NULL,
    provider_batch_id       text NOT NULL,
    provider_input_file_id  text NOT NULL,
    status                  text NOT NULL,
    request_counts          jsonb NOT NULL DEFAULT '{"total": 0, "completed": 0, "failed": 0}',
    metadata                jsonb,
    errors                  jsonb,
    output_file_id          text,
    error_file_id           text,
    -- What it used and cost, once it has ended and been settled.
    usage                   jsonb,
    settled                 boolean NOT NULL DEFAULT false,
    created_at              timestamptz NOT NULL DEFAULT now(),
    updated_at              timestamptz NOT NULL DEFAULT now(),
    next_poll_at            timestamptz NOT NULL DEFAULT now(),
    expires_at              timestamptz NOT NULL
);
CREATE INDEX managed_batches_poll_idx ON managed_batches (next_poll_at) WHERE NOT settled;
CREATE INDEX managed_batches_key_idx ON managed_batches (key_id, created_at DESC);

ALTER TABLE managed_batches ENABLE ROW LEVEL SECURITY;
ALTER TABLE managed_batches FORCE ROW LEVEL SECURITY;
CREATE POLICY owner_all ON managed_batches
    USING (
        lv_scope_all()
        OR key_id = lv_scope_key()
        OR project_id = ANY (lv_scope_ids('lv.scope_projects'))
        OR (project_id IS NULL AND team_id = ANY (lv_scope_ids('lv.scope_teams')))
        OR (project_id IS NULL AND team_id IS NULL AND user_id = lv_scope_user())
    );
