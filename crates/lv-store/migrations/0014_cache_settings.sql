-- The response cache's settings when changed at run time, in place of the configuration file's
-- `cache` section until removed. One row for the instance, sealed whole, since a backend's settings
-- carry its credentials (and Redis URLs their passwords).

CREATE TABLE cache_settings (
    id          smallint PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    sealed      bytea NOT NULL,
    updated_by  text NOT NULL,
    updated_at  timestamptz NOT NULL DEFAULT now()
);

ALTER TABLE cache_settings ENABLE ROW LEVEL SECURITY;
ALTER TABLE cache_settings FORCE ROW LEVEL SECURITY;
CREATE POLICY instance_all ON cache_settings USING (lv_scope_all());
