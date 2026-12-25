-- What a team got back for a player it released. Credits left are the budget less the price of
-- every entry a team has had plus every refund. Releases before this column refunded the whole
-- price, since credits counted only the players held, and keep doing so.
ALTER TABLE roster_entries ADD COLUMN refund integer;
UPDATE roster_entries SET refund = price WHERE released_at IS NOT NULL;
ALTER TABLE roster_entries
    ADD CONSTRAINT roster_entries_refund CHECK (refund >= 0 AND refund <= price),
    ADD CONSTRAINT roster_entries_released CHECK ((released_at IS NULL) = (refund IS NULL));
