import Fantasma
import Foundation

func id(_ n: Int) -> UUID { UUID(uuidString: "0197a4c0-0000-7000-8000-" + String(repeating: "0", count: 12 - "\(n)".count) + "\(n)")! }
let (league, season, member, team) = (id(1), id(2), id(3), id(4))
let (championship, cup, formulaOne, swiss) = (id(11), id(12), id(13), id(14))

func api(_ version: String) -> FantasmaAPIConfiguration {
    .init(basePath: "\(CommandLine.arguments[1])/\(version)", customHeaders: ["Authorization": "Bearer ACCESS_TOKEN"])
}
let (today, newer) = (api("today"), api("newer"))

func expect(_ holds: Bool, _ what: String, line: Int = #line) {
    guard holds else {
        print("line \(line): \(what)")
        exit(1)
    }
}

/// The list of a newer server is the list of today's and then one unknown item.
func expectGrown<T: Equatable>(_ what: String, _ list: (FantasmaAPIConfiguration) async throws -> [T], known: Int, unknown: (T) -> Bool) async throws -> [T] {
    let before = try await list(today)
    let after = try await list(newer)
    expect(before.count == known && !before.contains(where: unknown), "today's \(what): \(before)")
    expect(Array(after.dropLast()) == before && after.last.map(unknown) == true, "\(what) of a newer server: \(after)")
    return before
}

let leagues = try await LeaguesAPI.listLeagues(apiConfiguration: today)
let mine = leagues.leagues[0]
expect(mine.id == league && mine.role == .owner && leagues.next == league, "\(leagues)")
expect(abs(mine.createdAt.timeIntervalSince1970 - 1_798_336_140.123) < 0.002, "a date with a fraction: \(mine.createdAt.timeIntervalSince1970)")
let last = try await LeaguesAPI.listLeagues(after: leagues.next, apiConfiguration: today)
expect(last.leagues[0].id == id(8) && last.next == nil, "the last page: \(last)")
let grown = try await LeaguesAPI.listLeagues(apiConfiguration: newer)
expect(grown == leagues, "a field more: \(grown)")

let members = try await expectGrown("members", { try await LeaguesAPI.listMembers(leagueId: league, apiConfiguration: $0).members }, known: 3) { $0.role == .unknownDefaultOpenApi }
expect(members.map(\.role) == [.owner, .admin, .member], "roles: \(members)")
expect(members[0].joinedAt.timeIntervalSince1970 == 1_798_336_140, "a date without a fraction: \(members[0].joinedAt)")

let changes = try await expectGrown("changes", { try await LeaguesAPI.listLeagueChanges(leagueId: league, after: 0, apiConfiguration: $0).changes }, known: 15) { $0 == .unknownDefaultOpenApi }
guard case .typeMatchdayScoredChange(let scored) = changes[0], case .typeMemberLeftChange(let left) = changes[14] else { fatalError("\(changes)") }
expect(scored.matchday == 3 && scored.seq == 1 && left.seq == 15, "\(scored), \(left)")

let competitions = try await expectGrown("competitions", { try await LeaguesAPI.listLeagueCompetitions(leagueId: league, leagueSeasonId: season, apiConfiguration: $0).competitions }, known: 3) { $0.format == .unknownDefaultOpenApi }
guard case .typeChampionshipFormat = competitions[0].format, case .typeCupFormat(let cupFormat) = competitions[1].format, case .typeFormulaOneFormat(let points) = competitions[2].format else { fatalError("\(competitions)") }
expect(cupFormat.groups?.qualifiers == 2 && points.points == [25, 18], "\(competitions)")

func table(_ competition: UUID, _ api: FantasmaAPIConfiguration) async throws -> CompetitionTableView {
    try await LeaguesAPI.readLeagueCompetitionTable(leagueId: league, leagueSeasonId: season, competitionId: competition, apiConfiguration: api)
}
let tables = try await (table(championship, today), table(cup, today), table(formulaOne, today))
guard case .typeChampionshipCompetitionTable(let one) = tables.0, case .typeCupCompetitionTable(let groups) = tables.1, case .typeFormulaOneCompetitionTable(let race) = tables.2 else { fatalError("\(tables)") }
expect(one.teams[0].goalsFor == 2 && groups.groups[0].teams[0].total == 7250 && race.teams[0].points == 25, "\(tables)")
let grownTables = try await (table(championship, newer), table(cup, newer), table(formulaOne, newer), table(swiss, newer))
expect(grownTables == (tables.0, tables.1, tables.2, .unknownDefaultOpenApi), "\(grownTables)")

let rounds = try await expectGrown("rounds", { try await LeaguesAPI.listLeagueCompetitionRounds(leagueId: league, leagueSeasonId: season, competitionId: cup, apiConfiguration: $0).rounds }, known: 2) { $0.stage == .unknownDefaultOpenApi }
guard case .typeGroupStage = rounds[0].stage, case .typeKnockoutStage(let final) = rounds[1].stage else { fatalError("\(rounds)") }
expect(final.teams == 2 && rounds[1].matches[0].homeTeamId == team, "\(rounds)")

let rules = try await expectGrown("rules", { try await LeaguesAPI.listRulesVersions(leagueId: league, leagueSeasonId: season, apiConfiguration: $0).versions }, known: 1) { $0.rules.substitutions == .unknownDefaultOpenApi && $0.rules.tieBreakers == [.unknownDefaultOpenApi] }
guard case .typeBenchOrderSubstitutions(let substitutions) = rules[0].rules.substitutions else { fatalError("\(rules)") }
expect(substitutions.max == 3 && rules[0].rules.lineup.missing == MissingLineup.reuseLast, "\(rules)")

let lineups = try await expectGrown("lineups", { try await LeaguesAPI.listMatchdayLineups(leagueId: league, leagueSeasonId: season, matchday: 20, apiConfiguration: $0).lineups }, known: 3) { $0 == .unknownDefaultOpenApi }
guard case .typeNoneTeamLineup = lineups[0], case .typeHiddenTeamLineup = lineups[1], case .typeVisibleTeamLineup(let visible) = lineups[2] else { fatalError("\(lineups)") }
expect(visible.submittedBy == member, "\(visible)")
let versions = try await expectGrown("lineup versions", { try await LeaguesAPI.listLineupVersions(leagueId: league, leagueSeasonId: season, teamId: team, matchday: 20, apiConfiguration: $0).versions }, known: 2) { $0 == .unknownDefaultOpenApi }
guard case .typeHiddenLineupVersion = versions[0], case .typeVisibleLineupVersion = versions[1] else { fatalError("\(versions)") }
func lineup(_ api: FantasmaAPIConfiguration) async throws -> MatchdayLineupView {
    try await LeaguesAPI.readLineup(leagueId: league, leagueSeasonId: season, teamId: team, matchday: 20, apiConfiguration: api)
}
guard case .typeVisibleMatchdayLineup = try await lineup(today), case .unknownDefaultOpenApi = try await lineup(newer) else { fatalError("a team's lineup") }

func results(_ matchday: Int, _ api: FantasmaAPIConfiguration) async throws -> MatchdayResultsView {
    try await LeaguesAPI.readMatchdayResults(leagueId: league, leagueSeasonId: season, matchday: matchday, apiConfiguration: api)
}
func scoredResults(_ api: FantasmaAPIConfiguration) async throws -> ScoredMatchdayResults {
    guard case .typeScoredMatchdayResults(let scored) = try await results(20, api) else { fatalError("matchday 20 is scored") }
    return scored
}
let scores = try await expectGrown("scores", { try await scoredResults($0).scores }, known: 3) { $0.lineup == .unknownDefaultOpenApi }
guard case .typeNoneCountedLineup = scores[0].lineup, case .typeHiddenCountedLineup = scores[1].lineup, case .typeVisibleCountedLineup(let counted) = scores[2].lineup else { fatalError("\(scores)") }
expect(counted.places[0].fantavoto == 650, "\(counted)")
_ = try await expectGrown("reasons a run is outdated", { try await scoredResults($0).outdated }, known: 1) { $0 == .unknownDefaultOpenApi }
for api in [today, newer] {
    guard case .typeNotScoredMatchdayResults = try await results(21, api), case .typeQueuedMatchdayResults = try await results(22, api), case .typeFailedMatchdayResults(let failed) = try await results(23, api) else { fatalError("results") }
    expect(failed.reason == "overflow", "\(failed)")
}
expect(try await results(24, newer) == .unknownDefaultOpenApi, "a results status of a newer server")

try await LeaguesAPI.deleteLeague(leagueId: league, apiConfiguration: today)

do {
    _ = try await LeaguesAPI.readLeague(leagueId: season, apiConfiguration: today)
    expect(false, "a league that does not exist")
} catch ErrorResponse.error(let status, let body, _, _) {
    let problem = try JSONDecoder().decode(Problem.self, from: body ?? Data())
    expect(status == 404 && problem.status == 404 && problem.title == "Not Found", "\(status) \(problem)")
}

for api in [today, newer] {
    // The mock refuses a body with anything more or less than the name and the format.
    let created = try await LeaguesAPI.createLeagueCompetition(leagueId: league, leagueSeasonId: season, newLeagueCompetition: .init(format: .typeCupFormat(.init(kind: .cup, legs: 2)), name: "Coppa"), apiConfiguration: api)
    expect(created.id == cup, "\(created)")
    // It also refuses a league file that is not the one it gave.
    let file = try await LeaguesAPI.exportLeague(leagueId: league, apiConfiguration: api)
    let imported = try await LeaguesAPI.importLeague(seat: "none", requestBody: file, displayName: "Mario", apiConfiguration: api)
    expect(imported.id == league, "\(imported)")
}
print("the SDK reads today's server and a newer one")
