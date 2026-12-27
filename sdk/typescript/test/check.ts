import { Configuration, LeaguesApi, MissingLineup, ResponseError } from '@cortomuso/fantasma'
import type { Problem } from '@cortomuso/fantasma'

declare const process: { argv: string[] }

const id = (n: number) => `0197a4c0-0000-7000-8000-${String(n).padStart(12, '0')}`
const [leagueId, leagueSeasonId, member, teamId] = [id(1), id(2), id(3), id(4)]
const [championship, cup, formulaOne, swiss] = [id(11), id(12), id(13), id(14)]
const inSeason = { leagueId, leagueSeasonId }

const api = (version: string) => new LeaguesApi(new Configuration({ basePath: `${process.argv[2]}/${version}`, accessToken: async () => 'ACCESS_TOKEN' }))
const [today, newer] = [api('today'), api('newer')]

function expect(holds: boolean, what: string, value?: unknown): asserts holds {
  if (!holds) throw new Error(`${what}: ${JSON.stringify(value)}`)
}
const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b)

/** The list of a newer server is the list of today's and then one unknown item, as it was sent. */
async function expectGrown<T>(what: string, list: (api: LeaguesApi) => Promise<T[]>, known: number, unknown: (item: T) => unknown, sent: unknown): Promise<T[]> {
  const before = await list(today)
  const after = await list(newer)
  expect(before.length === known, `today's ${what}`, before)
  expect(same(after.slice(0, -1), before) && same(unknown(after.at(-1)!), sent), `${what} of a newer server`, after)
  return before
}
const added = { added_later: { a: [1] } }

const leagues = await today.listLeagues()
const mine = leagues.leagues[0]
expect(mine.id === leagueId && mine.role === 'owner' && leagues.next === leagueId, 'the first page', leagues)
expect(mine.createdAt.toISOString() === '2026-12-27T01:49:00.123Z', 'a date with a fraction', mine)
const last = await today.listLeagues({ after: leagues.next })
expect(last.leagues[0].id === id(8) && last.next === undefined, 'the last page', last)
expect(same(await newer.listLeagues(), leagues), 'a field more')

const members = await expectGrown('members', async api => (await api.listMembers({ leagueId })).members, 3, member => member.role, 'viewer')
expect(same(members.map(member => member.role), ['owner', 'admin', 'member']), 'roles', members)
expect(members[0].joinedAt.toISOString() === '2026-12-27T01:49:00.000Z', 'a date without a fraction', members[0])

const changes = await expectGrown('changes', async api => (await api.listLeagueChanges({ leagueId, after: 0 })).changes, 15, change => change,
  { type: 'chat.posted', message_id: id(9), seq: 16, at: '2026-12-27T01:49:00Z', ...added })
const [scored, left] = [changes[0], changes[14]]
expect(scored.type === 'matchday.scored' && scored.matchday === 3 && scored.seq === 1 && scored.at instanceof Date, 'the first change', scored)
expect(left.type === 'member.left' && left.memberIds[0] === member && left.seq === 15, 'the last change', left)

const competitions = await expectGrown('competitions', async api => (await api.listLeagueCompetitions(inSeason)).competitions, 3, competition => competition.format, { kind: 'swiss', rounds: 5, ...added })
const [one, two, three] = competitions.map(competition => competition.format)
expect(one.kind === 'championship' && two.kind === 'cup' && two.groups?.qualifiers === 2 && three.kind === 'formula_one' && same(three.points, [25, 18]), 'formats', competitions)

const table = (api: LeaguesApi, competitionId: string) => api.readLeagueCompetitionTable({ ...inSeason, competitionId })
const league = await table(today, championship)
expect(league.kind === 'championship' && league.teams[0].goalsFor === 2, 'the table of a championship', league)
const groups = await table(today, cup)
expect(groups.kind === 'cup' && groups.groups[0].teams[0].total === 7250, 'the table of a cup', groups)
const race = await table(today, formulaOne)
expect(race.kind === 'formula_one' && race.teams[0].points === 25, 'the table of a Formula 1', race)
expect(same([await table(newer, championship), await table(newer, cup), await table(newer, formulaOne)], [league, groups, race]), 'tables of a newer server')
expect(same(await table(newer, swiss), { kind: 'swiss', pairings: [], ...added }), 'an unknown table')

const rounds = await expectGrown('rounds', async api => (await api.listLeagueCompetitionRounds({ ...inSeason, competitionId: cup })).rounds, 2, round => round.stage, { kind: 'playoff', ...added })
const [group, final] = rounds.map(round => round.stage)
expect(group?.kind === 'group' && final?.kind === 'knockout' && final.teams === 2 && rounds[1].matches[0].homeTeamId === teamId, 'rounds', rounds)

const rules = await expectGrown('rules', async api => (await api.listRulesVersions(inSeason)).versions, 1, version => [version.rules.substitutions, version.rules.tieBreakers], [{ strategy: 'coach_choice', ...added }, ['coin']])
const { substitutions, lineup } = rules[0].rules
expect(substitutions.strategy === 'bench_order' && substitutions.max === 3 && lineup.missing === MissingLineup.ReuseLast, 'rules', rules)

const matchday = { ...inSeason, matchday: 20 }
const lineups = await expectGrown('lineups', async api => (await api.listMatchdayLineups(matchday)).lineups, 3, lineup => lineup, { team_id: teamId, status: 'draft', ...added })
expect(lineups[0].status === 'none' && lineups[1].status === 'hidden' && lineups[2].status === 'visible' && lineups[2].submittedBy === member, 'lineups', lineups)
const versions = await expectGrown('lineup versions', async api => (await api.listLineupVersions({ ...matchday, teamId })).versions, 2, version => version, { status: 'draft', ...added })
expect(versions[0].status === 'hidden' && versions[1].status === 'visible', 'lineup versions', versions)
expect((await today.readLineup({ ...matchday, teamId })).status === 'visible', "a team's lineup")
expect(same(await newer.readLineup({ ...matchday, teamId }), { status: 'draft', ...added }), 'an unknown lineup')

const results = (api: LeaguesApi, matchday: number) => api.readMatchdayResults({ ...inSeason, matchday })
async function scoredResults(api: LeaguesApi) {
  const scored = await results(api, 20)
  expect(scored.status === 'scored', 'matchday 20 is scored', scored)
  return scored
}
const scores = await expectGrown('scores', async api => (await scoredResults(api)).scores, 3, score => score.lineup, { status: 'draft', ...added })
const counted = scores[2].lineup
expect(scores[0].lineup.status === 'none' && scores[1].lineup.status === 'hidden' && counted.status === 'visible' && counted.places[0].fantavoto === 650, 'scores', scores)
await expectGrown('reasons a run is outdated', async api => (await scoredResults(api)).outdated, 1, reason => reason, 'weather')
for (const api of [today, newer]) {
  const [notScored, queued, failed] = [await results(api, 21), await results(api, 22), await results(api, 23)]
  expect(notScored.status === 'not_scored' && queued.status === 'queued' && failed.status === 'failed' && failed.reason === 'overflow', 'results', [notScored, queued, failed])
}
expect(same(await results(newer, 24), { status: 'paused', ...added }), 'a results status of a newer server')

expect(await today.deleteLeague({ leagueId }) === undefined, 'an answer without a body')

const refused: unknown = await today.readLeague({ leagueId: leagueSeasonId }).catch((error: unknown) => error)
expect(refused instanceof ResponseError, 'a league that does not exist', refused)
const problem = await refused.response.json() as Problem
expect(refused.response.status === 404 && problem.status === 404 && problem.title === 'Not Found', 'a problem', problem)

for (const api of [today, newer]) {
  // The mock refuses a body with anything more or less than the name and the format.
  const created = await api.createLeagueCompetition({ ...inSeason, newLeagueCompetition: { name: 'Coppa', format: { kind: 'cup', legs: 2 } } })
  expect(created.id === cup, 'a new competition', created)
  // It also refuses a league file that is not the one it gave.
  const file = await api.exportLeague({ leagueId })
  const imported = await api.importLeague({ seat: 'none', displayName: 'Mario', requestBody: file })
  expect(imported.id === leagueId, 'an imported league', imported)
}
console.log("the SDK reads today's server and a newer one")
