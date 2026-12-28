-- Finding out what went wrong, and following it into a trace.
ALTER TABLE request_logs ADD COLUMN error_message text, ADD COLUMN trace_id text;

CREATE INDEX request_logs_status_idx ON request_logs (started_at DESC) WHERE status <> 'success';
-- Stored bodies are few and can be cleared sooner than their logs, without reading every old row.
CREATE INDEX request_logs_bodies_idx ON request_logs (started_at)
    WHERE request_body IS NOT NULL OR response_body IS NOT NULL;
