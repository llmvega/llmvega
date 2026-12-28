-- Whether a key's or a team's requests keep what was asked and answered: `default` follows
-- `usage.store_bodies`, `on` keeps them, `off` never does. `off` on either the key or its team wins.
ALTER TABLE api_keys ADD COLUMN store_bodies text NOT NULL DEFAULT 'default'
    CHECK (store_bodies IN ('default', 'on', 'off'));
ALTER TABLE teams ADD COLUMN store_bodies text NOT NULL DEFAULT 'default'
    CHECK (store_bodies IN ('default', 'on', 'off'));
