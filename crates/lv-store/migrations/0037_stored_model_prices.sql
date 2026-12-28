-- A deployment added at run time can be priced as a catalog model of another name, and can carry
-- prices of its own, as the configuration file's deployments can.
ALTER TABLE stored_models ADD COLUMN base_model text;
ALTER TABLE stored_models ADD COLUMN prices jsonb NOT NULL DEFAULT '{}';
