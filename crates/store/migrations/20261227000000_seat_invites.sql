-- An invite to one seat: it puts an account on a membership that came without one. It works while
-- the seat is free, so nothing counts its uses. The check also stops v0.1.0, which counts the uses
-- of every invite, from taking the code as one that adds a member.
ALTER TABLE league_invites
    ADD COLUMN member_id uuid REFERENCES league_members ON DELETE CASCADE,
    ADD CONSTRAINT league_invites_seat_uses CHECK (member_id IS NULL OR uses = 0);
CREATE INDEX league_invites_member_id ON league_invites (member_id) WHERE member_id IS NOT NULL;
