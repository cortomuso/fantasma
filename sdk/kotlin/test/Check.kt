import fantasma.apis.LeaguesApi
import fantasma.infrastructure.ClientError
import fantasma.infrastructure.ClientException
import fantasma.infrastructure.Serializer
import fantasma.models.*
import java.util.UUID
import kotlin.system.exitProcess
import okhttp3.OkHttpClient

fun id(n: Int): UUID = UUID.fromString("0197a4c0-0000-7000-8000-%012d".format(n))
val league = id(1)
val season = id(2)
val member = id(3)
val team = id(4)
val championship = id(11)
val cup = id(12)
val formulaOne = id(13)
val swiss = id(14)

fun expect(holds: Boolean, what: Any?) = check(holds) { what.toString() }

suspend fun main(args: Array<String>) {
    val client = OkHttpClient.Builder().addInterceptor { chain ->
        chain.proceed(chain.request().newBuilder().header("Authorization", "Bearer ACCESS_TOKEN").build())
    }.build()
    val today = LeaguesApi("${args[0]}/today", client)
    val newer = LeaguesApi("${args[0]}/newer", client)

    /** The list of a newer server is the list of today's and then one unknown item. */
    suspend fun <T> expectGrown(what: String, known: Int, list: suspend LeaguesApi.() -> List<T>, unknown: (T) -> Boolean): List<T> {
        val before = today.list()
        val after = newer.list()
        expect(before.size == known && before.none(unknown), "today's $what: $before")
        expect(after.dropLast(1) == before && unknown(after.last()), "$what of a newer server: $after")
        return before
    }

    val leagues = today.listLeagues()
    val mine = leagues.leagues[0]
    expect(mine.id == league && mine.role == Role.OWNER && leagues.next == league, leagues)
    expect(mine.createdAt.toInstant().toEpochMilli() == 1_798_336_140_123, "a date with a fraction: ${mine.createdAt}")
    val last = today.listLeagues(after = leagues.next)
    expect(last.leagues[0].id == id(8) && last.next == null, "the last page: $last")
    val grown = newer.listLeagues()
    expect(grown == leagues, "a field more: $grown")

    val members = expectGrown("members", 3, { listMembers(league).members }) { it.role == Role.UNKNOWN_DEFAULT_OPEN_API }
    expect(members.map { it.role } == listOf(Role.OWNER, Role.ADMIN, Role.MEMBER), "roles: $members")
    expect(members[0].joinedAt.toInstant().toEpochMilli() == 1_798_336_140_000, "a date without a fraction: ${members[0].joinedAt}")

    val changes = expectGrown("changes", 15, { listLeagueChanges(league, after = 0).changes }) { it is ChangeView.Unknown }
    val scored = (changes[0] as ChangeView.MatchdayscoredWrapper).value
    val left = (changes[14] as ChangeView.MemberleftWrapper).value
    expect(scored.matchday == 3 && scored.seq == 1L && left.seq == 15L, "$scored, $left")

    val competitions = expectGrown("competitions", 3, { listLeagueCompetitions(league, season).competitions }) { it.format is Format.Unknown }
    expect(competitions[0].format is Format.ChampionshipWrapper, competitions)
    expect((competitions[1].format as Format.CupWrapper).value.groups?.qualifiers == 2, competitions)
    expect((competitions[2].format as Format.FormulaOneWrapper).value.points == listOf(25, 18), competitions)

    val tables = listOf(championship, cup, formulaOne).map { today.readLeagueCompetitionTable(league, season, it) }
    expect((tables[0] as CompetitionTableView.ChampionshipWrapper).value.teams[0].goalsFor == 2L, tables)
    expect((tables[1] as CompetitionTableView.CupWrapper).value.groups[0].teams[0].total == 7250L, tables)
    expect((tables[2] as CompetitionTableView.FormulaOneWrapper).value.teams[0].points == 25L, tables)
    val grownTables = listOf(championship, cup, formulaOne).map { newer.readLeagueCompetitionTable(league, season, it) }
    expect(grownTables == tables, grownTables)
    expect(newer.readLeagueCompetitionTable(league, season, swiss) is CompetitionTableView.Unknown, "a table of a newer server")

    val rounds = expectGrown("rounds", 2, { listLeagueCompetitionRounds(league, season, cup).rounds }) { it.stage is StageView.Unknown }
    expect(rounds[0].stage is StageView.GroupWrapper, rounds)
    expect((rounds[1].stage as StageView.KnockoutWrapper).value.teams == 2 && rounds[1].matches[0].homeTeamId == team, rounds)

    val rules = expectGrown("rules", 1, { listRulesVersions(league, season).versions }) {
        it.rules.substitutions is Substitutions.Unknown && it.rules.tieBreakers == listOf(TieBreaker.UNKNOWN_DEFAULT_OPEN_API)
    }
    expect((rules[0].rules.substitutions as Substitutions.BenchOrderWrapper).value.max == 3, rules)
    expect(rules[0].rules.lineup.missing == MissingLineup.REUSE_LAST, rules)

    val lineups = expectGrown("lineups", 3, { listMatchdayLineups(league, season, 20).lineups }) { it is TeamLineupView.Unknown }
    expect(lineups[0] is TeamLineupView.NoneWrapper && lineups[1] is TeamLineupView.HiddenWrapper, lineups)
    expect((lineups[2] as TeamLineupView.VisibleWrapper).value.submittedBy == member, lineups)
    val versions = expectGrown("lineup versions", 2, { listLineupVersions(league, season, team, 20).versions }) { it is LineupVersionView.Unknown }
    expect(versions[0] is LineupVersionView.HiddenWrapper && versions[1] is LineupVersionView.VisibleWrapper, versions)
    expect(today.readLineup(league, season, team, 20) is MatchdayLineupView.VisibleWrapper, "a team's lineup")
    expect(newer.readLineup(league, season, team, 20) is MatchdayLineupView.Unknown, "a team's lineup of a newer server")

    suspend fun LeaguesApi.scored() = (readMatchdayResults(league, season, 20) as MatchdayResultsView.ScoredWrapper).value
    val scores = expectGrown("scores", 3, { scored().scores }) { it.lineup is CountedLineupView.Unknown }
    expect(scores[0].lineup is CountedLineupView.NoneWrapper && scores[1].lineup is CountedLineupView.HiddenWrapper, scores)
    expect((scores[2].lineup as CountedLineupView.VisibleWrapper).value.places[0].fantavoto == 650, scores)
    expectGrown("reasons a run is outdated", 1, { scored().outdated }) { it == OutdatedView.UNKNOWN_DEFAULT_OPEN_API }
    for (api in listOf(today, newer)) {
        expect(api.readMatchdayResults(league, season, 21) is MatchdayResultsView.NotScoredWrapper, "matchday 21 is not scored")
        expect(api.readMatchdayResults(league, season, 22) is MatchdayResultsView.QueuedWrapper, "matchday 22 is queued")
        val failed = api.readMatchdayResults(league, season, 23) as MatchdayResultsView.FailedWrapper
        expect(failed.value.reason == "overflow", failed)
    }
    expect(newer.readMatchdayResults(league, season, 24) is MatchdayResultsView.Unknown, "a results status of a newer server")

    today.deleteLeague(league)

    try {
        today.readLeague(season)
        error("a league that does not exist")
    } catch (error: ClientException) {
        val body = (error.response as ClientError<*>).body as String
        val problem = Serializer.kotlinxSerializationJson.decodeFromString<Problem>(body)
        expect(error.statusCode == 404 && problem.status == 404 && problem.title == "Not Found", "${error.statusCode} $problem")
    }

    for (api in listOf(today, newer)) {
        // The mock refuses a body with anything more or less than the name and the format.
        val format = Format.CupWrapper(CupFormat(CupFormat.Kind.CUP, legs = 2))
        val created = api.createLeagueCompetition(league, season, NewLeagueCompetition(format, "Coppa"))
        expect(created.id == cup, created)
        // It also refuses a league file that is not the one it gave.
        val file = api.exportLeague(league)
        val imported = api.importLeague("none", file, displayName = "Mario")
        expect(imported.id == league, imported)
    }
    println("the SDK reads today's server and a newer one")
    exitProcess(0)
}
