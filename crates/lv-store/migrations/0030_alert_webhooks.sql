-- Alert rules may post to webhooks (Slack, Teams, Discord or any JSON endpoint), besides or instead
-- of mailing. Their addresses are sealed by the gateway, since one is enough to post with.

ALTER TABLE alert_rules ADD COLUMN webhooks bytea;
ALTER TABLE alert_rules DROP CONSTRAINT alert_rules_emails_check;
ALTER TABLE alert_rules ADD CONSTRAINT alert_rules_emails_check
    CHECK (cardinality(emails) <= 50 AND (cardinality(emails) >= 1 OR webhooks IS NOT NULL));
