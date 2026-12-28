-- Langfuse, LangSmith and Datadog destinations, besides webhooks, OTLP, S3 and Azure.
ALTER TABLE log_destinations DROP CONSTRAINT log_destinations_kind_check;
ALTER TABLE log_destinations ADD CONSTRAINT log_destinations_kind_check
    CHECK (kind IN ('webhook', 'otlp', 's3', 'azure', 'langfuse', 'langsmith', 'datadog'));
