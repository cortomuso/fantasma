use std::convert::Infallible;
use std::time::Duration;

use fantasma_store::{
    AddedSeason, CodeGrant, CreatedPublisher, CreatedTeam, Db, Fantavoti, FantavotiSetRecord,
    Joined, LineupRecord, MyLeague, PublishedFantavoti, Publisher, RefreshGrant, RefreshLifetime,
    Role, Selection, Submitted, Team, TokenHash,
};
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

const SESSION_TTL: Duration = Duration::from_hours(1);

fn hash(seed: u8) -> TokenHash {
    [seed; 32]
}

async fn account(db: &Db, email: &str, seed: u8) -> Uuid {
    db.issue_magic_link(
        &hash(seed),
        email,
        None,
        Duration::from_mins(15),
        Duration::from_mins(1),
    )
    .await
    .expect("issue");
    db.sign_in_with_magic_link(&hash(seed), &hash(seed + 1), SESSION_TTL)
        .await
        .expect("sign in")
        .expect("valid")
        .account
        .id
}

/// Gives `account_id` a passkey, a grant, a refresh token family and a ceremony.
async fn populate(db: &Db, account_id: Uuid, seed: u8) {
    let client = db
        .create_client(
            "web",
            &format!("App {seed}"),
            &["https://app.example/callback".into()],
            None,
        )
        .await
        .expect("client");
    db.add_passkey(account_id, &[seed], "Phone", "{}")
        .await
        .expect("passkey");
    db.save_grant(account_id, client.id, &["openid".into()])
        .await
        .expect("grant")
        .expect("account and client exist");
    let auth_time = OffsetDateTime::now_utc();
    let code = CodeGrant {
        client_id: client.id,
        account_id,
        redirect_uri: "https://app.example/callback".into(),
        scope: "openid offline_access".into(),
        code_challenge: "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM".into(),
        nonce: None,
        auth_time,
    };
    db.create_authorization_code(&hash(seed), &code, Duration::from_mins(1))
        .await
        .expect("code")
        .expect("account and client exist");
    let created = db
        .create_refresh_family(
            &hash(seed),
            Uuid::from_bytes([seed; 16]),
            &hash(seed),
            &RefreshGrant {
                client_id: client.id,
                account_id,
                scope: "openid offline_access".into(),
                auth_time,
            },
            &RefreshLifetime {
                idle: Duration::from_hours(1),
                absolute: Duration::from_hours(2),
            },
        )
        .await
        .expect("refresh");
    assert!(created);
    db.start_registration_ceremony(account_id, "{}", Duration::from_mins(5))
        .await
        .expect("ceremony")
        .expect("account exists");
}

async fn season(db: &Db) -> Uuid {
    sqlx::query_scalar(
        "WITH serie_a AS (
             INSERT INTO competitions (name, source, source_id, licence)
             VALUES ('Serie A', 'wikidata', 'Q15804', 'CC0-1.0') RETURNING id
         )
         INSERT INTO seasons (competition_id, name, starts_on, ends_on, source, source_id, licence)
         SELECT id, '2026-27', '2026-08-23', '2027-05-30', 'wikidata', 'Q1', 'CC0-1.0' FROM serie_a
         RETURNING id",
    )
    .fetch_one(db.write())
    .await
    .expect("season")
}

/// Enters `league` in the registry season; `by` runs it.
async fn league_season(db: &Db, by: Uuid, league: &MyLeague, season_id: Uuid) -> Uuid {
    match db
        .add_season(by, league.id, season_id, 1, r#"{"schema_version": 1}"#)
        .await
        .expect("add season")
    {
        Ok(AddedSeason::Added(league_season)) => league_season.id,
        other => panic!("season not added: {other:?}"),
    }
}

async fn team(db: &Db, account_id: Uuid, league: &MyLeague, league_season_id: Uuid) -> Team {
    match db
        .create_team(account_id, league.id, league_season_id, None, "Real Mario")
        .await
        .expect("create team")
    {
        Ok(CreatedTeam::Created(team)) => team,
        other => panic!("not created: {other:?}"),
    }
}

async fn publisher(db: &Db, account_id: Uuid, name: &str) -> Publisher {
    match db
        .create_publisher(account_id, name)
        .await
        .expect("publisher")
    {
        CreatedPublisher::Created(publisher) => publisher,
        other => panic!("not created: {other:?}"),
    }
}

/// Gives `season_id` two matchdays that have started and a player.
async fn started_matchdays(db: &Db, season_id: Uuid) -> Uuid {
    sqlx::query(
        "INSERT INTO matchdays (season_id, number, starts_at, source, licence)
         SELECT $1, n, clock_timestamp(), 'openfootball', 'CC0-1.0' FROM generate_series(1, 2) n",
    )
    .bind(season_id)
    .execute(db.write())
    .await
    .expect("matchdays");
    sqlx::query_scalar(
        "WITH club AS (
             INSERT INTO clubs (name, source, source_id, licence)
             VALUES ('Inter', 'wikidata', 'Q631', 'CC0-1.0') RETURNING id
         ), entered AS (
             INSERT INTO season_clubs (season_id, club_id, source, licence)
             SELECT $1, id, 'wikidata', 'CC0-1.0' FROM club RETURNING season_id, club_id
         ), player AS (
             INSERT INTO players (name, source, source_id, licence)
             VALUES ('Lautaro', 'wikidata', 'Q25929326', 'CC0-1.0') RETURNING id
         )
         INSERT INTO squad_members (season_id, club_id, player_id, role, revision_id, source,
                                    licence)
         SELECT season_id, club_id, player.id, 'forward', 1, 'wikidata', 'CC0-1.0'
         FROM entered, player
         RETURNING player_id",
    )
    .bind(season_id)
    .fetch_one(db.write())
    .await
    .expect("player")
}

/// Publishes `fantavoti`; returns what the export says about it.
async fn publish(
    db: &Db,
    account_id: Uuid,
    publisher_id: Uuid,
    fantavoti: Fantavoti,
) -> FantavotiSetRecord {
    match db
        .publish_fantavoti(account_id, publisher_id, fantavoti, |_| {
            Ok::<_, Infallible>(())
        })
        .await
        .expect("publish")
    {
        PublishedFantavoti::Published(set) => FantavotiSetRecord {
            id: set.id,
            publisher_id: set.publisher_id,
            season_id: set.fantavoti.season_id,
            matchday: set.fantavoti.matchday,
            formula: set.fantavoti.formula,
            version: set.version,
            r#final: set.fantavoti.r#final,
            published_at: set.published_at,
        },
        other => panic!("not published: {other:?}"),
    }
}

/// `table` is always one of [`OWNED`].
async fn count(db: &Db, table: &'static str, account_id: Uuid) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM {table} WHERE account_id = $1"
    )))
    .bind(account_id)
    .fetch_one(db.write())
    .await
    .expect("count")
}

const OWNED: [&str; 5] = [
    "sessions",
    "passkeys",
    "grants",
    "refresh_tokens",
    "webauthn_ceremonies",
];

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn exports_live_data_only(pool: PgPool) {
    let db = Db::from_pool(pool);
    assert_eq!(db.account_data(Uuid::nil()).await.expect("export"), None);
    let mario = account(&db, "mario@example.it", 1).await;
    populate(&db, mario, 10).await;
    let luigi = account(&db, "luigi@example.it", 3).await;
    populate(&db, luigi, 20).await;
    sqlx::query("UPDATE sessions SET expires_at = now() WHERE account_id = $1")
        .bind(mario)
        .execute(db.write())
        .await
        .expect("expire");
    account(&db, "mario@example.it", 5).await;
    let owned = db
        .create_league(mario, "Fantacalcio del bar", "Mario")
        .await
        .expect("league")
        .expect("account");
    let other = db
        .create_league(luigi, "Lega di Luigi", "Luigi")
        .await
        .expect("league")
        .expect("account");
    db.create_invite(luigi, other.id, &hash(40), Duration::from_hours(1), None)
        .await
        .expect("invite")
        .expect("allowed");
    let Joined::Joined(joined) = db
        .accept_invite(&hash(40), mario, "Supermario")
        .await
        .expect("join")
    else {
        panic!("not joined");
    };
    let season_id = season(&db).await;
    let owned_season = league_season(&db, mario, &owned, season_id).await;
    let other_season = league_season(&db, luigi, &other, season_id).await;
    let own_team = team(&db, mario, &owned, owned_season).await;
    let past_team = team(&db, mario, &other, other_season).await;
    team(&db, luigi, &other, other_season).await;
    db.remove_member(mario, other.id, joined.member_id)
        .await
        .expect("leave")
        .expect("allowed");

    let data = db
        .account_data(mario)
        .await
        .expect("export")
        .expect("account");
    assert_eq!(data.account.email, "mario@example.it");
    assert_eq!(data.sessions.len(), 1, "the expired session is gone");
    assert_eq!(data.passkeys.len(), 1);
    assert_eq!(data.passkeys[0].credential_id, [10]);
    assert_eq!(data.grants.len(), 1);
    assert_eq!(data.grants[0].client_name, "App 10");
    assert_eq!(data.refresh_tokens.len(), 1);
    assert_eq!(data.refresh_tokens[0].scope, "openid offline_access");
    let memberships: Vec<_> = data
        .memberships
        .iter()
        .map(|membership| {
            (
                membership.league_id,
                membership.league_name.as_str(),
                membership.member_id,
                membership.display_name.as_str(),
                membership.role,
                membership.left_at.is_some(),
            )
        })
        .collect();
    assert_eq!(
        memberships,
        [
            (
                owned.id,
                "Fantacalcio del bar",
                owned.member_id,
                "Mario",
                Role::Owner,
                false
            ),
            (
                other.id,
                "Lega di Luigi",
                joined.member_id,
                "Supermario",
                Role::Member,
                true
            ),
        ],
        "every membership, past ones too, oldest first"
    );
    let teams: Vec<_> = data
        .teams
        .iter()
        .map(|team| {
            (
                team.team_id,
                team.league_id,
                team.league_season_id,
                team.name.as_str(),
            )
        })
        .collect();
    assert_eq!(
        teams,
        [
            (
                own_team.id,
                owned.id,
                own_team.league_season_id,
                "Real Mario"
            ),
            (
                past_team.id,
                other.id,
                past_team.league_season_id,
                "Real Mario"
            ),
        ],
        "the teams of every membership, oldest first"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn exports_the_lineups_the_account_submitted(pool: PgPool) {
    let db = Db::from_pool(pool);
    let mario = account(&db, "mario@example.it", 1).await;
    let luigi = account(&db, "luigi@example.it", 3).await;
    let league = db
        .create_league(mario, "Fantacalcio del bar", "Mario")
        .await
        .expect("league")
        .expect("account");
    db.create_invite(mario, league.id, &hash(40), Duration::from_hours(1), None)
        .await
        .expect("invite")
        .expect("allowed");
    let Joined::Joined(joined) = db
        .accept_invite(&hash(40), luigi, "Luigi")
        .await
        .expect("join")
    else {
        panic!("not joined");
    };
    let season_id = season(&db).await;
    sqlx::query(
        "INSERT INTO matchdays (season_id, number, source, licence)
         SELECT $1, n, 'openfootball', 'CC0-1.0' FROM generate_series(1, 2) n",
    )
    .bind(season_id)
    .execute(db.write())
    .await
    .expect("matchdays");
    let league_season_id = league_season(&db, mario, &league, season_id).await;
    let marios = team(&db, mario, &league, league_season_id).await;
    let luigis = team(&db, luigi, &league, league_season_id).await;

    let mut submitted = Vec::new();
    for (account_id, team, matchday) in [
        (mario, &marios, 2),
        (luigi, &luigis, 1),
        (mario, &luigis, 1),
        (mario, &marios, 1),
    ] {
        let selection = Selection {
            matchday,
            starters: vec![Uuid::from_u128(submitted.len() as u128)],
            bench: vec![],
        };
        let lineup = db
            .submit_lineup(
                account_id,
                league.id,
                league_season_id,
                team.id,
                selection,
                |_, _| Ok::<_, ()>(()),
            )
            .await
            .expect("submit");
        let Ok(Submitted::Submitted(lineup)) = lineup else {
            panic!("not submitted: {lineup:?}");
        };
        submitted.push(LineupRecord {
            team_id: team.id,
            league_id: league.id,
            league_season_id,
            lineup,
        });
    }
    db.remove_member(luigi, league.id, joined.member_id)
        .await
        .expect("leave")
        .expect("allowed");

    let lineups = async |account_id| {
        db.account_data(account_id)
            .await
            .expect("export")
            .expect("account")
            .lineups
    };
    let [first, luigis_own, for_luigi, last] = submitted.try_into().expect("four");
    assert_eq!(
        lineups(mario).await,
        [first, for_luigi, last],
        "for another member's team too, oldest first"
    );
    assert_eq!(lineups(luigi).await, [luigis_own], "after leaving too");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn deleting_an_account_takes_everything_it_owns(pool: PgPool) {
    let db = Db::from_pool(pool);
    let mario = account(&db, "mario@example.it", 1).await;
    populate(&db, mario, 10).await;
    let luigi = account(&db, "luigi@example.it", 3).await;
    populate(&db, luigi, 20).await;
    for (seed, email) in [(30, "mario@example.it"), (31, "luigi@example.it")] {
        db.issue_magic_link(
            &hash(seed),
            email,
            None,
            Duration::from_mins(15),
            Duration::ZERO,
        )
        .await
        .expect("issue");
    }
    let league = db
        .create_league(luigi, "Fantacalcio del bar", "Luigi")
        .await
        .expect("league")
        .expect("account");
    db.create_invite(luigi, league.id, &hash(32), Duration::from_hours(1), None)
        .await
        .expect("invite")
        .expect("allowed");
    db.accept_invite(&hash(32), mario, "Mario")
        .await
        .expect("join");
    let league_season_id = league_season(&db, luigi, &league, season(&db).await).await;
    let marios = team(&db, mario, &league, league_season_id).await;

    assert!(db.delete_account(mario, &hash(2)).await.expect("delete"));
    assert_eq!(db.account(mario).await.expect("read"), None);
    for table in OWNED {
        assert_eq!(count(&db, table, mario).await, 0, "{table}");
        assert_eq!(count(&db, table, luigi).await, 1, "{table}");
    }
    let links: Vec<String> = sqlx::query_scalar("SELECT email FROM magic_links ORDER BY email")
        .fetch_all(db.write())
        .await
        .expect("links");
    assert_eq!(links, ["luigi@example.it"]);
    let members: Vec<(Option<Uuid>, String)> =
        sqlx::query_as("SELECT account_id, display_name FROM league_members ORDER BY display_name")
            .fetch_all(db.write())
            .await
            .expect("members");
    assert_eq!(
        members,
        [(None, "Deleted user".into()), (Some(luigi), "Luigi".into())],
        "other members' leagues keep the departed member"
    );
    assert_eq!(
        db.teams(marios.league_season_id, None, 50)
            .await
            .expect("teams"),
        [marios],
        "and their team"
    );
    assert!(!db.delete_account(mario, &hash(2)).await.expect("delete"));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn exports_the_publishers_of_the_account_and_what_they_sent(pool: PgPool) {
    let db = Db::from_pool(pool);
    let mario = account(&db, "mario@example.it", 1).await;
    let luigi = account(&db, "luigi@example.it", 3).await;
    let season_id = season(&db).await;
    let player = started_matchdays(&db, season_id).await;
    let first = publisher(&db, mario, "Voti del bar").await;
    let second = publisher(&db, mario, "Voti di riserva").await;
    let luigis = publisher(&db, luigi, "Voti di Luigi").await;

    let sent = |matchday, formula: &str, r#final, value| Fantavoti {
        season_id,
        matchday,
        formula: formula.into(),
        r#final,
        by_player: [(player, value)].into(),
    };
    let sets = [
        publish(&db, mario, second.id, sent(2, "vote", true, 600)).await,
        publish(&db, mario, first.id, sent(1, "vote", false, 600)).await,
        publish(&db, mario, first.id, sent(1, "vote", true, 650)).await,
        publish(&db, mario, first.id, sent(1, "vote + goals", true, 650)).await,
    ];
    let luigis_set = publish(&db, luigi, luigis.id, sent(1, "vote", true, 600)).await;

    let export = async |account_id| {
        let data = db
            .account_data(account_id)
            .await
            .expect("export")
            .expect("account");
        (data.publishers, data.fantavoti_sets)
    };
    assert_eq!(export(mario).await, (vec![first, second], sets.to_vec()));
    assert_eq!(export(luigi).await, (vec![luigis], vec![luigis_set]));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn what_a_deleted_account_published_stays_under_no_name(pool: PgPool) {
    let db = Db::from_pool(pool);
    let mario = account(&db, "mario@example.it", 1).await;
    let luigi = account(&db, "luigi@example.it", 3).await;
    let season_id = season(&db).await;
    let player = started_matchdays(&db, season_id).await;
    let marios = publisher(&db, mario, "Mario Rossi").await;
    let luigis = publisher(&db, luigi, "Voti di Luigi").await;
    let set = publish(
        &db,
        mario,
        marios.id,
        Fantavoti {
            season_id,
            matchday: 1,
            formula: "vote".into(),
            r#final: true,
            by_player: [(player, 650)].into(),
        },
    )
    .await;

    // Another request creates a publisher that the deletion can see only once it commits.
    let mut creating = db.write().begin().await.expect("begin");
    let late: Uuid = sqlx::query_scalar(
        "INSERT INTO publishers (account_id, name) VALUES ($1, 'Mario Rossi bis') RETURNING id",
    )
    .bind(mario)
    .fetch_one(&mut *creating)
    .await
    .expect("publisher");
    let deleting = {
        let db = db.clone();
        tokio::spawn(async move { db.delete_account(mario, &hash(2)).await.expect("delete") })
    };
    while sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM pg_stat_activity
         WHERE datname = current_database() AND wait_event_type = 'Lock'",
    )
    .fetch_one(db.write())
    .await
    .expect("waiters")
        == 0
    {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    creating.commit().await.expect("commit");
    assert!(deleting.await.expect("task"));

    let left: Vec<(Uuid, Option<Uuid>, String)> =
        sqlx::query_as("SELECT id, account_id, name FROM publishers ORDER BY id")
            .fetch_all(db.write())
            .await
            .expect("publishers");
    assert_eq!(
        left,
        [
            (marios.id, None, "Deleted publisher".into()),
            (luigis.id, Some(luigi), "Voti di Luigi".into()),
            (late, None, "Deleted publisher".into()),
        ]
    );
    let sets: Vec<(Uuid, Uuid, Vec<Uuid>, Vec<i32>)> =
        sqlx::query_as("SELECT id, publisher_id, players, fantavoti FROM fantavoti_sets")
            .fetch_all(db.write())
            .await
            .expect("sets");
    assert_eq!(sets, [(set.id, marios.id, vec![player], vec![650])]);
}
