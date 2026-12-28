-- Draining an instance from anywhere (`POST /admin/v1/instances/{id}:drain`): the instance reads this
-- when it next says it is alive, and stops saying it is ready, so a load balancer sends it nothing new.
ALTER TABLE instances ADD COLUMN drain_requested boolean NOT NULL DEFAULT false;
