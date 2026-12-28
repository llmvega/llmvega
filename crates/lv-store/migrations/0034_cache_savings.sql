-- What caching saved each day, in money: answers served from the response cache, and prompts read
-- from a provider's cache at its lower price. Days before this was kept count nothing saved.
ALTER TABLE usage_daily ADD COLUMN cache_savings numeric(24, 10) NOT NULL DEFAULT 0;
