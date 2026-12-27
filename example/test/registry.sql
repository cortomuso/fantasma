-- An invented season. The first matchday has no kick-off although it is over, as in the real calendar.
INSERT INTO competitions (name, source, source_id, licence)
VALUES ('Example League', 'wikidata', 'example', 'CC0-1.0');
INSERT INTO seasons (competition_id, name, starts_on, ends_on, source, source_id, licence)
SELECT id, 'Example season', current_date - 30, current_date + 300, 'wikidata', 'example', 'CC0-1.0'
FROM competitions;
INSERT INTO matchdays (season_id, number, starts_at, source, licence)
SELECT id, number, now() + days * interval '1 day', 'wikidata', 'CC0-1.0'
FROM seasons, (VALUES (1, NULL), (2, -7), (3, 7), (4, NULL)) AS matchday (number, days);
INSERT INTO clubs (name, source, source_id, licence)
VALUES ('Example Club', 'wikidata', 'example', 'CC0-1.0');
INSERT INTO season_clubs (season_id, club_id, source, licence)
SELECT seasons.id, clubs.id, 'wikidata', 'CC0-1.0' FROM seasons, clubs;
INSERT INTO players (name, position, source, source_id, licence)
SELECT initcap(position::text) || ' ' || n, position, 'wikidata', position || '-' || n, 'CC0-1.0'
FROM unnest(enum_range(NULL::player_position)) AS position, generate_series(1, 10) AS n;
-- The first of each position plays in no club, so the app cannot buy them.
INSERT INTO squad_members (season_id, club_id, player_id, role, revision_id, source, licence)
SELECT seasons.id, clubs.id, players.id, players.position, 1, 'wikidata', 'CC0-1.0'
FROM seasons, clubs, players WHERE players.source_id NOT LIKE '%-1';
