-- Erasing one key's, person's, organization's or end user's requests (`POST /admin/v1/requests:erase`).
UPDATE roles SET permissions = permissions || ARRAY['requests:delete']
    WHERE id = 'admin' AND NOT ('requests:delete' = ANY (permissions));
