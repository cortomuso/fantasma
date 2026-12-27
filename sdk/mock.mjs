// The API as an SDK sees it. /today answers as this version does. /newer answers as a later version
// could: every object has a field more, and every open list ends with a value this version lacks.
import http from 'node:http'
import { isDeepStrictEqual } from 'node:util'

const id = n => `0197a4c0-0000-7000-8000-${String(n).padStart(12, '0')}`
const [league, season, member, team, rival, player, run] = [1, 2, 3, 4, 5, 6, 7].map(id)
const [championship, cup, formulaOne] = [11, 12, 13].map(id)
const micros = '2026-12-27T01:49:00.123456Z'
const seconds = '2026-12-27T01:49:00Z'

const leagueView = { id: league, name: 'Lega', created_at: micros, member_id: member, role: 'owner', last_change: 15 }
const lineup = { matchday: 20, version: 1, starters: [player], bench: [], rules_version: 1, late: false, submitted_by: member, submitted_at: micros }
const row = { rank: 1, team_id: team, played: 1, won: 1, drawn: 0, lost: 0, points: 3, goals_for: 2, goals_against: 1, total: 7250 }
const inSeason = { league_season_id: season }
const changes = [
  { type: 'matchday.scored', ...inSeason, matchday: 3, version: 1 },
  { type: 'matchday.failed', ...inSeason, matchday: 4 },
  { type: 'lineup.submitted', ...inSeason, team_id: team, matchday: 3, version: 1 },
  { type: 'rules.published', ...inSeason, version: 2 },
  { type: 'publisher.changed', ...inSeason },
  { type: 'season.added', ...inSeason },
  { type: 'competition.created', ...inSeason, competition_id: cup },
  { type: 'competition.changed', ...inSeason, competition_id: cup },
  { type: 'competition.deleted', ...inSeason, competition_id: cup },
  { type: 'league.renamed' },
  { type: 'team.created', ...inSeason, team_ids: [team] },
  { type: 'roster.changed', ...inSeason, team_ids: [team] },
  { type: 'member.joined', member_ids: [member] },
  { type: 'member.changed', member_ids: [member] },
  { type: 'member.left', member_ids: [member] },
]
const competition = (id, format) => ({ id, name: format.kind, format, team_ids: [team, rival], created_at: micros })
const rules = {
  schema_version: 4,
  roster: { budget: 500, size: 25, roles: { goalkeeper: [3, 3], defender: [8, 8], midfielder: [8, 8], forward: [6, 6] } },
  lineup: { formations: ['3-4-3'], bench: 7, missing: 'reuse_last', visibility: 'after_deadline' },
  substitutions: { strategy: 'bench_order', max: 3, same_role: true },
  fantavoto: 'vote', team_score: 'sum', match_result: 'goals', points: { win: 3, draw: 1, loss: 0 }, releases: { refund_percent: 50 },
  tie_breakers: ['total', 'head_to_head', 'goal_difference', 'goals_scored'],
}
const version = n => ({ version: n, effective_from_matchday: n, created_by: member, created_at: seconds, rules })
// A null, a nested object and a number past 32 bits must come back as they left.
const leagueFile = { format: 'fantasma-league', version: 1, seasons: [{ total: 9007199254740991, half: 0.5, late: true, note: null }] }

const problem = (status, title, detail) => ({ status, body: { type: 'about:blank', title, status, detail }, type: 'application/problem+json' })

function answer(method, path, query, body, newer) {
  const ok = value => ({ status: 200, body: newer ? grown(value) : value })
  const and = (list, unknown) => newer ? [...list, unknown] : list
  const inLeague = `/v1/leagues/${league}`
  const at = `${inLeague}/seasons/${season}`
  switch (`${method} ${path}`) {
    case 'GET /v1/leagues':
      return ok(query.get('after')?.toLowerCase() === league ? { leagues: [{ ...leagueView, id: id(8) }] } : { leagues: [leagueView], next: league })
    case `GET ${inLeague}`:
      return ok(leagueView)
    case `DELETE ${inLeague}`:
      return { status: 204 }
    case `GET ${inLeague}/members`:
      return ok({ members: and(['owner', 'admin', 'member'], 'viewer').map(role => ({ id: member, display_name: role, role, has_account: true, joined_at: seconds })) })
    case `GET ${inLeague}/changes`:
      return ok({ changes: and(changes, { type: 'chat.posted', message_id: id(9) }).map((change, i) => ({ ...change, seq: i + 1, at: i % 2 ? seconds : micros })), last_change: 15 })
    case `GET ${inLeague}/export`:
      return { status: 200, body: leagueFile }
    case 'POST /v1/leagues/import':
      return isDeepStrictEqual(body, leagueFile) ? { ...ok(leagueView), status: 201 } : problem(422, 'Unprocessable Entity', `not the file that was exported: ${JSON.stringify(body)}`)
    case `GET ${at}/rules`:
      return ok({ versions: and([version(1)], { ...version(2), rules: { ...rules, substitutions: { strategy: 'coach_choice' }, tie_breakers: ['coin'] } }) })
    case `GET ${at}/competitions`:
      return ok({ competitions: and([
        competition(championship, { kind: 'championship' }),
        competition(cup, { kind: 'cup', legs: 2, groups: { count: 2, legs: 1, qualifiers: 2 } }),
        competition(formulaOne, { kind: 'formula_one', points: [25, 18] }),
      ], competition(id(14), { kind: 'swiss', rounds: 5 })) })
    case `POST ${at}/competitions`: {
      const sent = { name: 'Coppa', format: { kind: 'cup', legs: 2 } }
      return isDeepStrictEqual(body, sent) ? { ...ok(competition(cup, body.format)), status: 201 } : problem(422, 'Unprocessable Entity', `expected ${JSON.stringify(sent)}, got ${JSON.stringify(body)}`)
    }
    case `GET ${at}/competitions/${cup}/rounds`:
      return ok({ rounds: and([{ kind: 'group' }, { kind: 'knockout', teams: 2, leg: 1 }], { kind: 'playoff' }).map((stage, i) => ({ round: i + 1, matchday: i + 1, matches: [{ home_team_id: team, away_team_id: rival }], stage })) })
    case `GET ${at}/competitions/${championship}/table`:
      return ok({ kind: 'championship', tie_breakers: ['total'], teams: [row] })
    case `GET ${at}/competitions/${cup}/table`:
      return ok({ kind: 'cup', tie_breakers: ['total'], groups: [{ teams: [row] }] })
    case `GET ${at}/competitions/${formulaOne}/table`:
      return ok({ kind: 'formula_one', teams: [{ rank: 1, team_id: team, points: 25, total: 7250 }] })
    case `GET ${at}/competitions/${id(14)}/table`:
      return ok({ kind: 'swiss', pairings: [] })
    case `GET ${at}/matchdays/20/lineups`:
      return ok({ lineups: and([{ status: 'none' }, { status: 'hidden' }, { status: 'visible', ...lineup }], { status: 'draft' }).map(view => ({ team_id: team, ...view })) })
    case `GET ${at}/teams/${team}/lineups/20`:
      return ok(newer ? { status: 'draft' } : { status: 'visible', ...lineup })
    case `GET ${at}/teams/${team}/lineups/20/versions`:
      return ok({ versions: and([{ status: 'hidden' }, { status: 'visible', ...lineup }], { status: 'draft' }) })
    case `GET ${at}/matchdays/20/results`:
      return ok({
        status: 'scored',
        scores: and([{ status: 'none' }, { status: 'hidden' }, { status: 'visible', matchday: 20, version: 1, places: [{ starter: player, counted: player, fantavoto: 650 }] }], { status: 'draft' })
          .map(lineup => ({ team_id: team, total: 7250, lineup })),
        run: { version: 1, imported: false, rules_version: 1, deadline: seconds, scored_at: micros, fantavoti_set_id: run },
        outdated: and(['rules'], 'weather'),
      })
    case `GET ${at}/matchdays/21/results`:
      return ok({ status: 'not_scored' })
    case `GET ${at}/matchdays/22/results`:
      return ok({ status: 'queued' })
    case `GET ${at}/matchdays/23/results`:
      return ok({ status: 'failed', reason: 'overflow' })
    case `GET ${at}/matchdays/24/results`:
      return ok({ status: 'paused' })
    default:
      return problem(404, 'Not Found', path)
  }
}

const grown = value =>
  Array.isArray(value) ? value.map(grown)
    : value && typeof value === 'object' ? { ...Object.fromEntries(Object.entries(value).map(([key, inner]) => [key, grown(inner)])), added_later: { a: [1] } }
      : value

const server = http.createServer(async (request, response) => {
  let text = ''
  for await (const chunk of request) text += chunk
  const url = new URL(request.url, 'http://localhost')
  const [, version, path] = url.pathname.toLowerCase().match(/^\/(today|newer)(\/.*)$/) ?? [, '', url.pathname]
  const { status, body, type = 'application/json' } = request.headers.authorization === 'Bearer ACCESS_TOKEN'
    ? answer(request.method, path, url.searchParams, text && JSON.parse(text), version === 'newer')
    : problem(401, 'Unauthorized')
  response.writeHead(status, body && { 'content-type': type })
  response.end(body && JSON.stringify(body))
})
server.listen(0, '127.0.0.1', () => console.log(`http://127.0.0.1:${server.address().port}`))
