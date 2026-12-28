-- Settings for a model group added while running, which the configuration file does not have: what
-- it is for, and how the response cache treats it. A team's or a project's cache policy still takes
-- precedence over the group's.

CREATE TABLE model_group_settings (
    name           text PRIMARY KEY,
    description    text CHECK (description IS NULL OR length(description) <= 1000),
    cache_enabled  boolean,
    cache_mode     text CHECK (cache_mode IS NULL OR cache_mode IN ('default_on', 'default_off')),
    cache_ttl_secs bigint CHECK (cache_ttl_secs IS NULL OR cache_ttl_secs > 0),
    created_by     text NOT NULL,
    created_at     timestamptz NOT NULL DEFAULT now(),
    updated_at     timestamptz NOT NULL DEFAULT now()
);

ALTER TABLE model_group_settings ENABLE ROW LEVEL SECURITY;
ALTER TABLE model_group_settings FORCE ROW LEVEL SECURITY;
CREATE POLICY instance_all ON model_group_settings USING (lv_scope_all());
