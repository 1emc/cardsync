-- CardDAV reads the delivered contacts of a tenant page by page in id order
-- (WHERE tenant_id=$1 AND is_deleted=false AND is_suppressed=false ... ORDER BY id).
-- A partial index keeps large tenants fast and stays small.
CREATE INDEX IF NOT EXISTS contacts_delivered_tenant_id_id_idx
    ON contacts (tenant_id, id)
    WHERE is_deleted = false AND is_suppressed = false;
