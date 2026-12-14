-- A redeemed code stays until it expires, so presenting it again can revoke the refresh family its
-- first redemption created. refresh_family_id has no foreign key because a family can end before
-- its code expires, and an id left dangling deletes nothing.
ALTER TABLE authorization_codes
    ADD COLUMN redeemed_at timestamptz,
    ADD COLUMN refresh_family_id uuid;
