-- `drain.leagues` leagues of ten teams that all follow one publisher, in a season of which
-- `drain.scored` matchdays are scored and the next has started. They play with 700 players, of
-- whom each team holds 25, and 100 have no fantavoto: each team misses one or two starters. Each
-- league plays `drain.competitions` championships, as many cups and as many Formula 1s. A cup has
-- five rounds of groups, and the matchday to score is the last of them.
BEGIN;
SET LOCAL session_replication_role = replica;
SET LOCAL work_mem = '256MB';

INSERT INTO accounts (email) VALUES ('mario@example.it');
INSERT INTO accounts (email)
SELECT 'member' || n || '@example.it'
FROM generate_series(1, 9 * current_setting('drain.leagues')::int) n;

INSERT INTO competitions (name, source, source_id, licence)
VALUES ('Serie A', 'wikidata', 'Q15804', 'CC0-1.0');
INSERT INTO seasons (competition_id, name, starts_on, ends_on, source, source_id, licence)
SELECT id, '2026-27', '2026-08-23', '2027-05-30', 'wikidata', 'Q1', 'CC0-1.0' FROM competitions;
INSERT INTO matchdays (season_id, number, starts_at, source, licence)
SELECT id, n, now() - interval '1 hour'
              + (n - 1 - current_setting('drain.scored')::int) * interval '7 days',
       'openfootball', 'CC0-1.0'
FROM seasons, generate_series(1, 38) n;
INSERT INTO clubs (name, source, source_id, licence)
VALUES ('Inter', 'wikidata', 'Q631', 'CC0-1.0');
INSERT INTO season_clubs (season_id, club_id, source, licence)
SELECT seasons.id, clubs.id, 'wikidata', 'CC0-1.0' FROM seasons, clubs;

CREATE TEMP TABLE lines ON COMMIT DROP AS
SELECT * FROM (VALUES ('goalkeeper'::player_position, 3, 1, 1), ('defender', 8, 4, 2),
                      ('midfielder', 8, 4, 2), ('forward', 6, 2, 2))
              AS lines (role, held, starting, benched);
CREATE TEMP TABLE listed ON COMMIT DROP AS
SELECT uuidv7() AS id, role, nth, nth % 7 > 0 AS played
FROM lines, generate_series(0, held * 28 - 1) nth;
INSERT INTO players (id, name, position, source, source_id, licence)
SELECT id, concat(CASE WHEN played THEN 'Player ' ELSE 'Absent ' END, role, ' ', nth), role,
       'wikidata', concat(role, nth), 'CC0-1.0'
FROM listed;
INSERT INTO squad_members (season_id, club_id, player_id, role, revision_id, source, licence)
SELECT season_id, club_id, listed.id, role, 1, 'wikidata', 'CC0-1.0' FROM listed, season_clubs;

INSERT INTO publishers (account_id, name)
SELECT id, 'Voti' FROM accounts WHERE email = 'mario@example.it';
INSERT INTO fantavoto_formulas (hash, source)
SELECT fantavoto_formula_hash(source), source
FROM (SELECT current_setting('drain.rules')::jsonb ->> 'fantavoto' AS source);
INSERT INTO fantavoti_sets (publisher_id, season_id, matchday, formula_hash, version, players,
                            fantavoti, final, published_at)
SELECT publishers.id, seasons.id, matchday, hash, 1, array_agg(listed.id ORDER BY listed.id),
       array_agg(600), true, now()
FROM publishers, seasons, fantavoto_formulas, listed,
     generate_series(1, current_setting('drain.scored')::int) matchday
WHERE played GROUP BY 1, 2, 3, 4;

INSERT INTO leagues (name)
SELECT 'League ' || n FROM generate_series(1, current_setting('drain.leagues')::int) n;
INSERT INTO league_seasons (league_id, season_id, publisher_id)
SELECT leagues.id, seasons.id, publishers.id FROM leagues, seasons, publishers;
CREATE TEMP TABLE sides ON COMMIT DROP AS
SELECT league_id, id AS league_season_id, league, side, uuidv7() AS member_id, uuidv7() AS team_id
FROM (SELECT *, row_number() OVER (ORDER BY id) - 1 AS league FROM league_seasons),
     generate_series(0, 9) side;
INSERT INTO league_members (id, league_id, account_id, display_name, role)
SELECT member_id, league_id, accounts.id, 'Member ' || side,
       CASE side WHEN 0 THEN 'owner' ELSE 'member' END::league_role
FROM sides JOIN accounts ON email = CASE side WHEN 0 THEN 'mario@example.it'
                                    ELSE 'member' || league * 9 + side || '@example.it' END;
INSERT INTO teams (id, league_season_id, member_id, name)
SELECT team_id, league_season_id, member_id, 'Team ' || side FROM sides;
INSERT INTO league_rules (league_season_id, version, effective_from_matchday, schema_version,
                          document, created_by)
SELECT league_season_id, 1, 1, (document ->> 'schema_version')::int, document, member_id
FROM sides, (SELECT current_setting('drain.rules')::jsonb AS document) WHERE side = 0;

CREATE TEMP TABLE held ON COMMIT DROP AS
SELECT league_season_id, team_id, role, place, listed.id AS player_id
FROM sides CROSS JOIN lines CROSS JOIN generate_series(0, held - 1) place
     JOIN listed USING (role)
WHERE listed.nth = (side * held + place + league) % (held * 28);
INSERT INTO roster_entries (team_id, league_season_id, player_id, role, price, acquired_at)
SELECT team_id, league_season_id, player_id, role, 20, now() - interval '1 year' FROM held;
INSERT INTO roster_entries (team_id, league_season_id, player_id, role, price, acquired_at,
                            released_at, refund)
SELECT team_id, league_season_id, listed.id, role, 20, now() - interval '1 year',
       now() - interval '30 days', 10
FROM sides CROSS JOIN lines JOIN listed USING (role)
WHERE listed.nth = (10 * held + side + league) % (held * 28);

-- One team in ten sent none for the matchday to score, so its last one is carried over.
INSERT INTO lineups (team_id, matchday, version, starters, bench, rules_version, late,
                     submitted_by, submitted_at)
SELECT team_id, matchday, version, starters, bench, 1, false, member_id,
       now() - interval '2 hours'
             + (matchday - 1 - current_setting('drain.scored')::int) * interval '7 days'
FROM (SELECT team_id,
             array_agg(player_id ORDER BY role, place) FILTER (WHERE place < starting) AS starters,
             array_agg(player_id ORDER BY role, place)
                 FILTER (WHERE place BETWEEN starting AND starting + benched - 1) AS bench
      FROM held JOIN lines USING (role) GROUP BY team_id)
     JOIN sides USING (team_id),
     generate_series(1, current_setting('drain.scored')::int + 1) matchday,
     generate_series(1, 2) version
WHERE matchday <= current_setting('drain.scored')::int OR (league + side) % 10 > 0;

INSERT INTO scoring_runs (league_season_id, matchday, version, set_id, rules_version, deadline,
                          scored_at)
SELECT league_seasons.id, matchday, 1, fantavoti_sets.id, 1, starts_at, now()
FROM league_seasons, fantavoti_sets JOIN matchdays ON number = matchday;
INSERT INTO team_scores (league_season_id, matchday, version, team_id, lineup_matchday,
                         lineup_version, fielded, fantavoti, total, home_total)
SELECT league_season_id, matchday, 1, team_id, matchday, 2, starters, array_fill(600, ARRAY[11]),
       points, CASE WHEN current_setting('drain.competitions')::int > 0 THEN points END
FROM sides JOIN lineups USING (team_id),
     LATERAL (SELECT 6600 + (league * side * matchday) % 1000 AS points)
WHERE version = 2 AND matchday <= current_setting('drain.scored')::int;
INSERT INTO standings (league_season_id, team_id, total, matchdays)
SELECT league_season_id, team_id, sum(total), count(*) FROM team_scores GROUP BY 1, 2;

INSERT INTO league_competitions (league_season_id, name, format)
SELECT id, concat(name, ' ', n), format::jsonb
FROM league_seasons, generate_series(1, current_setting('drain.competitions')::int) n,
     (VALUES ('Campionato', '{"kind": "championship"}'),
             ('Coppa', '{"kind": "cup", "legs": 1,
                         "groups": {"count": 2, "legs": 1, "qualifiers": 4}}'),
             ('Formula 1', '{"kind": "formula_one", "points": [25, 18, 15, 12, 10, 8, 6, 4, 2, 1]}'))
     AS formats (name, format);
INSERT INTO league_competition_teams (competition_id, team_id, position)
SELECT league_competitions.id, team_id, side + 1
FROM league_competitions JOIN sides USING (league_season_id);
INSERT INTO league_competition_rounds (competition_id, round, matchday)
SELECT id, n, n + CASE format ->> 'kind' WHEN 'cup' THEN current_setting('drain.scored')::int - 4
                                         ELSE 0 END
FROM league_competitions,
     generate_series(1, CASE format ->> 'kind' WHEN 'cup' THEN 8 ELSE 38 END) n;
-- In a championship side 9 stays and the others go round it. In a cup the groups are the sides
-- 0, 3, 4, 7, 8 and 1, 2, 5, 6, 9, and one of each rests.
CREATE TEMP TABLE pairs ON COMMIT DROP AS
SELECT 'championship' AS kind, round, slot, CASE round % 2 WHEN 0 THEN one ELSE other END AS home,
       CASE round % 2 WHEN 0 THEN other ELSE one END AS away
FROM generate_series(1, 38) round, generate_series(1, 5) slot,
     LATERAL (SELECT (round + slot) % 9 AS one,
                     CASE slot WHEN 5 THEN 9 ELSE (round + 10 - slot) % 9 END AS other)
UNION ALL
SELECT 'cup', round, row_number() OVER (PARTITION BY round ORDER BY sides, one),
       sides[one], sides[other]
FROM generate_series(1, 5) round,
     (VALUES (ARRAY[0, 3, 4, 7, 8]), (ARRAY[1, 2, 5, 6, 9])) AS groups (sides),
     generate_series(1, 5) one, generate_series(1, 5) other
WHERE one < other AND (one + other) % 5 = round % 5;
INSERT INTO league_competition_matches (competition_id, round, slot, home_team_id, away_team_id)
SELECT league_competitions.id, round, slot, host.team_id, guest.team_id
FROM pairs JOIN sides host ON host.side = home JOIN sides guest USING (league_season_id)
     JOIN league_competitions USING (league_season_id)
WHERE guest.side = away AND format ->> 'kind' = kind;
INSERT INTO league_competition_results (competition_id, round, slot, run_version, home_goals,
                                        away_goals, home_points, away_points)
SELECT competition_id, round, slot, 1, home_goals, away_goals,
       CASE sign(home_goals - away_goals) WHEN 1 THEN 3 WHEN 0 THEN 1 ELSE 0 END,
       CASE sign(away_goals - home_goals) WHEN 1 THEN 3 WHEN 0 THEN 1 ELSE 0 END
FROM league_competition_matches
     JOIN league_competition_rounds USING (competition_id, round)
     JOIN team_scores host USING (matchday)
     JOIN team_scores guest USING (matchday),
     LATERAL (SELECT (host.home_total - 6000) / 600 AS home_goals,
                     (guest.total - 6000) / 600 AS away_goals)
WHERE host.team_id = home_team_id AND guest.team_id = away_team_id;
COMMIT;
