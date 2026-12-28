-- Email alerts. Rules say who is told of what; the configuration file can name more. Alerts are
-- about the whole gateway, so only instance administrators see and set them.

CREATE TABLE alert_rules (
    id                 uuid PRIMARY KEY,
    name               text NOT NULL UNIQUE CHECK (name ~ '^[A-Za-z0-9_-]{1,64}$'),
    enabled            boolean NOT NULL DEFAULT true,
    emails             text[] NOT NULL CHECK (cardinality(emails) BETWEEN 1 AND 50),
    kinds              text[] NOT NULL DEFAULT '{}',
    repeat_after_mins  integer NOT NULL CHECK (repeat_after_mins BETWEEN 1 AND 10080),
    created_by         text NOT NULL,
    created_at         timestamptz NOT NULL DEFAULT now(),
    updated_by         text NOT NULL,
    updated_at         timestamptz NOT NULL DEFAULT now()
);

ALTER TABLE alert_rules ENABLE ROW LEVEL SECURITY;
ALTER TABLE alert_rules FORCE ROW LEVEL SECURITY;
CREATE POLICY instance_only ON alert_rules USING (lv_scope_all());

-- What each rule has been told, so that every instance watching sends an alert once between them,
-- again only after the rule's repeat time while it lasts, and once more when it is over.
CREATE TABLE alert_state (
    rule          text NOT NULL,
    fingerprint   text NOT NULL,
    kind          text NOT NULL,
    active        boolean NOT NULL,
    first_at      timestamptz NOT NULL DEFAULT now(),
    last_sent_at  timestamptz NOT NULL,
    PRIMARY KEY (rule, fingerprint)
);

ALTER TABLE alert_state ENABLE ROW LEVEL SECURITY;
ALTER TABLE alert_state FORCE ROW LEVEL SECURITY;
CREATE POLICY instance_only ON alert_state USING (lv_scope_all());

-- What was sent, or failed to be, kept for 30 days.
CREATE TABLE alert_notifications (
    id           uuid PRIMARY KEY,
    rule         text NOT NULL,
    kind         text NOT NULL,
    fingerprint  text NOT NULL,
    resolved     boolean NOT NULL,
    subject      text NOT NULL,
    body         text NOT NULL,
    recipients   integer NOT NULL,
    status       text NOT NULL CHECK (status IN ('sent', 'failed')),
    error        text,
    created_at   timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX alert_notifications_created_idx ON alert_notifications (created_at DESC, id DESC);

ALTER TABLE alert_notifications ENABLE ROW LEVEL SECURITY;
ALTER TABLE alert_notifications FORCE ROW LEVEL SECURITY;
CREATE POLICY instance_only ON alert_notifications USING (lv_scope_all());

-- Work done once a day by whichever instance gets to it first, such as the FOCUS file. A claim that
-- was never finished can be taken again after a while.
CREATE TABLE scheduled_runs (
    job         text NOT NULL,
    day         date NOT NULL,
    claimed_at  timestamptz NOT NULL DEFAULT now(),
    done        boolean NOT NULL DEFAULT false,
    PRIMARY KEY (job, day)
);

ALTER TABLE scheduled_runs ENABLE ROW LEVEL SECURITY;
ALTER TABLE scheduled_runs FORCE ROW LEVEL SECURITY;
CREATE POLICY instance_only ON scheduled_runs USING (lv_scope_all());

UPDATE roles SET permissions = permissions || ARRAY['alerts:read', 'alerts:write'] WHERE id = 'admin';
UPDATE roles SET permissions = permissions || ARRAY['alerts:read'] WHERE id = 'viewer';

-- Costs in the FOCUS format are one more kind of export.
ALTER TABLE exports DROP CONSTRAINT exports_kind_check;
ALTER TABLE exports ADD CONSTRAINT exports_kind_check CHECK (kind IN ('usage', 'requests', 'focus'));
