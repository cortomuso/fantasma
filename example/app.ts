import { Configuration, FetchError, LeaguesApi, RegistryApi, ResponseError } from '@cortomuso/fantasma'
import type { LeagueView, Position, Problem } from '@cortomuso/fantasma'
import { AuthorizationResponseError, ResponseBodyError } from 'oauth4webapi'
import { server } from './config.js'
import { accessToken, finishSignIn, signIn, signOut } from './signin.js'

const main = document.querySelector('main')!
const status = document.querySelector('[role=status]')!
// ANCHOR: configure
const configuration = new Configuration({ basePath: server, accessToken })
const leagues = new LeaguesApi(configuration)
const registry = new RegistryApi(configuration)
// ANCHOR_END: configure

// The browser's Back button can bring the page back as it was left, waiting. Start again instead.
addEventListener('pageshow', (event) => { if (event.persisted) location.reload() })

showSignIn()
await run(async () => { if (await finishSignIn()) await showLeagues() })

/** Runs what a button does, with the page locked, and tells the person what went wrong. */
async function run(action: () => Promise<unknown>) {
  main.inert = true
  status.textContent = ''
  try {
    await action()
  } catch (error) {
    console.error(error)
    status.textContent = await explain(error)
    if (error instanceof ResponseError && error.response.status === 401) showSignIn()
  }
  main.inert = false
}

// ANCHOR: explain
async function explain(error: unknown): Promise<string> {
  if (error instanceof AuthorizationResponseError || error instanceof ResponseBodyError) {
    if (error.error === 'access_denied') return 'You did not allow this app to see your leagues.'
    return error.error_description ?? error.error
  }
  if (error instanceof FetchError) return 'Fantasma does not answer. Try again.'
  if (!(error instanceof ResponseError)) return error instanceof Error ? error.message : String(error)
  const { status, headers } = error.response
  if (status === 401) return 'Your sign-in has ended.'
  if (status === 429) return `Too many requests. Try again in ${headers.get('Retry-After')} seconds.`
  const problem: Problem | undefined = await error.response.json().catch(() => undefined)
  return problem?.detail ?? problem?.title ?? `Fantasma answered ${status}.`
}
// ANCHOR_END: explain

function button(text: string, action: () => Promise<unknown>): HTMLElement {
  const element = document.createElement('button')
  element.textContent = text
  element.onclick = () => run(action)
  return element
}

function element(tag: string, ...content: (string | Node)[]): HTMLElement {
  const element = document.createElement(tag)
  element.append(...content)
  return element
}

function showSignIn() {
  main.replaceChildren(button('Sign in with Fantasma', signIn))
}

function showSignedOut() {
  showSignIn()
  const account = document.createElement('a')
  account.href = `${server}/account`
  account.textContent = 'sign out of Fantasma'
  main.append(element('p', 'You are signed out of this app. On a shared computer, also ', account, '.'))
}

async function showLeagues() {
  const page = await leagues.listLeagues()
  const sections = await Promise.all(page.leagues.map(section))
  if (!sections.length) {
    sections.push(button('Create a demo league', async () => { await createDemo(); await showLeagues() }))
  }
  main.replaceChildren(...sections, element('p', button('Sign out', async () => { signOut(); showSignedOut() })))
}

/** A league with the person's team and its lineup for the next matchday. */
async function section(league: LeagueView): Promise<HTMLElement> {
  const show = (...content: (string | Node)[]) => element('section', element('h2', league.name), ...content)

  // ANCHOR: lineup
  const season = (await leagues.listLeagueSeasons({ leagueId: league.id })).seasons.at(-1)
  if (!season) return show('This league plays no season yet.')
  const at = { leagueId: league.id, leagueSeasonId: season.id }

  const { matchdays } = await registry.listSeasonMatchdays({ id: season.seasonId })
  // A matchday can lack its kick-off, even one in the past, so take the one after the last known to have started.
  const started = matchdays.findLastIndex(({ startsAt }) => startsAt && startsAt <= new Date())
  const next = matchdays[started + 1]
  if (!next) return show('The season is over.')

  const team = (await leagues.listTeams(at)).teams.find(({ memberId }) => memberId === league.memberId)
  if (!team) return show('You have no team in this league.')
  const where = { ...at, teamId: team.id, matchday: next.number }
  const [{ roster }, lineup] = await Promise.all([leagues.readTeam(where), leagues.readLineup(where)])
  const players = await Promise.all(roster.map(({ playerId }) => registry.readPlayer({ id: playerId })))
  const names = new Map(players.map(({ id, name }) => [id, name]))

  const first = (role: Position, count: number) =>
    roster.filter((entry) => entry.role === role).slice(0, count).map(({ playerId }) => playerId)
  const submit = button('Submit a 4-3-3', async () => {
    const starters = [...first('goalkeeper', 1), ...first('defender', 4), ...first('midfielder', 3), ...first('forward', 3)]
    await leagues.submitLineup({ ...where, newLineup: { starters, bench: [] } })
    await showLeagues()
  })
  // ANCHOR_END: lineup

  return show(
    element('h3', `${team.name}, matchday ${next.number}`),
    element('p', lineup.status === 'visible'
      ? `Lineup: ${lineup.starters.map((id) => names.get(id) ?? 'a player you sold').join(', ')}`
      : 'No lineup yet.'),
    submit,
    element('ul', ...roster.map(({ playerId, role }) => element('li', `${names.get(playerId)}, ${role}`))),
  )
}

/** A league with one full team, so that there is a lineup to submit. */
async function createDemo() {
  const [season] = (await registry.listSeasons()).seasons
  if (!season) throw new Error('This server has no season to play yet.')
  const league = await leagues.createLeague({ newLeague: { name: 'Demo league', displayName: 'Demo' } })
  const { id } = await leagues.addLeagueSeason({ leagueId: league.id, newLeagueSeason: { seasonId: season.id } })
  const at = { leagueId: league.id, leagueSeasonId: id }
  const team = await leagues.createTeam({ ...at, newTeam: { name: 'Demo United' } })

  const wanted: Record<Position, number> = { goalkeeper: 3, defender: 8, midfielder: 8, forward: 6 }
  let after: string | undefined
  do {
    const page = await registry.listPlayers({ after, limit: 500 })
    for (const { id: playerId, position } of page.players) {
      if (!position || !wanted[position]) continue
      try {
        await leagues.buyPlayer({ ...at, teamId: team.id, newPurchase: { playerId, price: 1 } })
        wanted[position] -= 1
      } catch (error) {
        // The registry has players of every season. One who is not in this season cannot be bought.
        if (!(error instanceof ResponseError) || error.response.status !== 400) throw error
      }
    }
    after = page.next ? page.players.at(-1)?.id : undefined
  } while (after && Object.values(wanted).some(Boolean))
}
