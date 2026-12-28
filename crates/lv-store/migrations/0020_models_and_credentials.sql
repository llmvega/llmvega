-- Models and credentials added at run time (FEATURE_PARITY MM-02, MM-12). The config file's models
-- stay as they are; these join them, in the same groups or new ones, on every instance at once.

-- Provider credentials with a name, which models added here use instead of their own.
CREATE TABLE credentials (
    id                  uuid PRIMARY KEY,
    name                text NOT NULL UNIQUE,
    description         text,
    provider            text,               -- the provider it is meant for, if it is meant for one
    secrets             bytea NOT NULL,     -- encrypted with a key derived from the pepper and this id
    has_api_key         boolean NOT NULL,
    credential_names    text[] NOT NULL DEFAULT '{}',
    created_by          text NOT NULL,
    created_at          timestamptz NOT NULL DEFAULT now(),
    updated_at          timestamptz NOT NULL DEFAULT now()
);

ALTER TABLE credentials ENABLE ROW LEVEL SECURITY;
ALTER TABLE credentials FORCE ROW LEVEL SECURITY;
CREATE POLICY instance_all ON credentials USING (lv_scope_all());

-- A deployment of a model group, added here rather than in the config file.
CREATE TABLE stored_models (
    id                  uuid PRIMARY KEY,
    model_group         text NOT NULL,      -- what callers ask for; may be a group the file has too
    provider            text NOT NULL,
    model               text NOT NULL,
    api_base            text,
    api_version         text,
    region              text,
    -- Either a named credential or credentials of its own (or neither, for a provider that needs none).
    credential_id       uuid REFERENCES credentials (id) ON DELETE RESTRICT,
    secrets             bytea,
    has_api_key         boolean NOT NULL DEFAULT false,
    credential_names    text[] NOT NULL DEFAULT '{}',
    weight              integer NOT NULL DEFAULT 1,
    order_index         integer NOT NULL DEFAULT 0,
    rpm                 bigint,
    tpm                 bigint,
    max_parallel        integer,
    timeout_ms          bigint,
    stream_timeout_ms   bigint,
    max_input_tokens    bigint,
    mode                text NOT NULL DEFAULT 'chat',
    tags                text[] NOT NULL DEFAULT '{}',
    blocked             boolean NOT NULL DEFAULT false,
    created_by          text NOT NULL,
    created_at          timestamptz NOT NULL DEFAULT now(),
    updated_at          timestamptz NOT NULL DEFAULT now(),
    CHECK (credential_id IS NULL OR secrets IS NULL)
);
CREATE INDEX stored_models_group_idx ON stored_models (model_group);
CREATE INDEX stored_models_credential_idx ON stored_models (credential_id);

ALTER TABLE stored_models ENABLE ROW LEVEL SECURITY;
ALTER TABLE stored_models FORCE ROW LEVEL SECURITY;
CREATE POLICY instance_all ON stored_models USING (lv_scope_all());
