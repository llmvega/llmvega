-- Routing settings changed at run time, in place of the configuration file's `routing` section until
-- removed. One row for the instance. Nothing here is secret: group names, counts and times.

CREATE TABLE router_settings (
    id          smallint PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    settings    jsonb NOT NULL,
    updated_by  text NOT NULL,
    updated_at  timestamptz NOT NULL DEFAULT now()
);

ALTER TABLE router_settings ENABLE ROW LEVEL SECURITY;
ALTER TABLE router_settings FORCE ROW LEVEL SECURITY;
CREATE POLICY instance_all ON router_settings USING (lv_scope_all());

-- Policies: named sets of guardrails with the conditions under which they apply, kept as versions
-- that never change once made. One version is live at a time; choosing another publishes it or rolls
-- back to it. A policy may build on another's live version, adding guardrails and exempting some of
-- those it inherits. Instance administrators make policies; anyone who may attach guardrails may
-- attach them to what is theirs.

CREATE TABLE policies (
    id              uuid PRIMARY KEY,
    name            text NOT NULL UNIQUE CHECK (name ~ '^[A-Za-z0-9_-]{1,64}$'),
    description     text,
    parent_id       uuid REFERENCES policies (id) ON DELETE RESTRICT,
    live_version    integer,
    created_by      text NOT NULL,
    created_at      timestamptz NOT NULL DEFAULT now(),
    updated_by      text NOT NULL,
    updated_at      timestamptz NOT NULL DEFAULT now(),
    CHECK (parent_id IS DISTINCT FROM id)
);

ALTER TABLE policies ENABLE ROW LEVEL SECURITY;
ALTER TABLE policies FORCE ROW LEVEL SECURITY;
CREATE POLICY instance_only ON policies USING (lv_scope_all());

CREATE TABLE policy_versions (
    policy_id   uuid NOT NULL REFERENCES policies (id) ON DELETE CASCADE,
    version     integer NOT NULL CHECK (version > 0),
    -- Guardrails by name, from the configuration file or added at run time.
    guardrails  text[] NOT NULL DEFAULT '{}',
    -- Inherited guardrails this policy leaves out.
    exempt      text[] NOT NULL DEFAULT '{}',
    -- {models: [patterns], tags: [any of], call_types: [...]}; an empty list matches anything.
    conditions  jsonb NOT NULL DEFAULT '{}',
    note        text,
    created_by  text NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (policy_id, version)
);

ALTER TABLE policy_versions ENABLE ROW LEVEL SECURITY;
ALTER TABLE policy_versions FORCE ROW LEVEL SECURITY;
CREATE POLICY instance_only ON policy_versions USING (lv_scope_all());

ALTER TABLE policies ADD CONSTRAINT policies_live_version_fk
    FOREIGN KEY (id, live_version) REFERENCES policy_versions (policy_id, version) DEFERRABLE INITIALLY DEFERRED;

CREATE TABLE policy_attachments (
    id               uuid PRIMARY KEY,
    policy_id        uuid NOT NULL REFERENCES policies (id) ON DELETE CASCADE,
    target_type      text NOT NULL CHECK (target_type IN ('instance', 'key', 'team', 'project', 'organization', 'model', 'tag')),
    target_id        text NOT NULL,
    organization_id  uuid,
    team_id          uuid,
    created_by       text NOT NULL,
    created_at       timestamptz NOT NULL DEFAULT now(),
    UNIQUE (policy_id, target_type, target_id)
);

ALTER TABLE policy_attachments ENABLE ROW LEVEL SECURITY;
ALTER TABLE policy_attachments FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_all ON policy_attachments
    USING (lv_scope_all() OR organization_id = ANY (lv_scope_ids('lv.scope_orgs')) OR team_id = ANY (lv_scope_ids('lv.scope_teams')));
