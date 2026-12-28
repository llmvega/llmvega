-- Background responses: stored at once as queued, finished by whichever instance runs them. A run
-- holds a lease it renews while it works; one whose lease runs out (its instance stopped) is marked
-- failed rather than run again, since running it twice could cost twice.
ALTER TABLE stored_responses ADD COLUMN background boolean NOT NULL DEFAULT false;
ALTER TABLE stored_responses ADD COLUMN lease_until timestamptz;
CREATE INDEX stored_responses_lease_idx ON stored_responses (lease_until) WHERE lease_until IS NOT NULL;
