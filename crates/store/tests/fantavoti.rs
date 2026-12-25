use std::convert::Infallible;
use std::time::Duration;

use fantasma_store::{
    CreatedPublisher, Db, Fantavoti, FantavotiSet, MAX_PUBLISHERS, PublishedFantavoti, Publisher,
};
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

/// A well-formed id that names nothing.
const MISSING: Uuid = Uuid::from_u128(0x01a2_76f3_0000_7000_8000_0000_0000_0000);
const FORMULA: &str = "vote + 3 * goals";
const OTHER_FORMULA: &str = "vote + 3 * goals + assists";

async fn account(pool: &PgPool, email: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO accounts (email) VALUES ($1) RETURNING id")
        .bind(email)
        .fetch_one(pool)
        .await
        .expect("account")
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

/// Sets when `matchday` starts, from now.
async fn starts_in(pool: &PgPool, matchday: i16, seconds: i32) {
    sqlx::query(
        "UPDATE matchdays SET starts_at = clock_timestamp() + make_interval(secs => $2)
         WHERE number = $1",
    )
    .bind(matchday)
    .bind(f64::from(seconds))
    .execute(pool)
    .await
    .expect("start");
}

/// A formula check that must not be asked.
fn unasked(_: &str) -> Result<(), Infallible> {
    panic!("the formula is known")
}

/// Waits until `count` connections to the test database are blocked on a lock.
async fn wait_for_lock_waiters(pool: &PgPool, count: i64) {
    while sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM pg_stat_activity
         WHERE datname = current_database() AND wait_event_type = 'Lock'",
    )
    .fetch_one(pool)
    .await
    .expect("waiters")
        < count
    {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

struct Fixture {
    pool: PgPool,
    db: Db,
    mario: Uuid,
    luigi: Uuid,
    /// Mario's publisher.
    bar: Publisher,
    season_id: Uuid,
    /// Three players of the season; the last has left his club.
    players: [Uuid; 3],
}

/// Mario publishes for a season whose first matchday has started, whose second starts in an hour
/// and whose third has no date. Luigi has an account and no publisher.
async fn fixture(pool: PgPool) -> Fixture {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    sqlx::raw_sql(
        "INSERT INTO competitions (name, source, source_id, licence)
         VALUES ('Serie A', 'wikidata', 'Q15804', 'CC0-1.0');
         INSERT INTO seasons (competition_id, name, starts_on, ends_on, source, source_id, licence)
         SELECT id, '2026-27', '2026-08-23', '2027-05-30', 'wikidata', 'Q1', 'CC0-1.0'
         FROM competitions;
         INSERT INTO matchdays (season_id, number, source, licence)
         SELECT id, n, 'openfootball', 'CC0-1.0' FROM seasons, generate_series(1, 3) n;
         INSERT INTO clubs (name, source, source_id, licence)
         VALUES ('Inter', 'wikidata', 'Q631', 'CC0-1.0');
         INSERT INTO season_clubs (season_id, club_id, source, licence)
         SELECT seasons.id, clubs.id, 'wikidata', 'CC0-1.0' FROM seasons, clubs;
         INSERT INTO players (name, source, source_id, licence)
         SELECT 'Player ' || n, 'wikidata', 'P' || n, 'CC0-1.0' FROM generate_series(1, 3) n;
         INSERT INTO squad_members (season_id, club_id, player_id, role, joined_on, left_on,
                                    revision_id, source, licence)
         SELECT seasons.id, clubs.id, players.id, 'forward', '2026-07-01',
                CASE players.name WHEN 'Player 3' THEN '2026-08-24'::date END,
                1, 'wikidata', 'CC0-1.0'
         FROM seasons, clubs, players;",
    )
    .execute(&pool)
    .await
    .expect("season");
    starts_in(&pool, 1, 0).await;
    starts_in(&pool, 2, 3600).await;
    let season_id = sqlx::query_scalar("SELECT id FROM seasons")
        .fetch_one(&pool)
        .await
        .expect("season id");
    let players: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM players ORDER BY name")
        .fetch_all(&pool)
        .await
        .expect("players");
    let bar = publisher(&db, mario, "Voti del bar").await;
    Fixture {
        pool,
        db,
        mario,
        luigi,
        bar,
        season_id,
        players: players.try_into().expect("three players"),
    }
}

impl Fixture {
    /// Matchday 1's fantavoti under [`FORMULA`], for the players in order.
    fn fantavoti(&self, values: &[i32]) -> Fantavoti {
        Fantavoti {
            season_id: self.season_id,
            matchday: 1,
            formula: FORMULA.into(),
            r#final: true,
            by_player: self
                .players
                .into_iter()
                .zip(values.iter().copied())
                .collect(),
        }
    }

    /// Mario publishes `fantavoti`, under a formula nobody questions.
    async fn publish(&self, fantavoti: Fantavoti) -> PublishedFantavoti<Infallible> {
        self.db
            .publish_fantavoti(self.mario, self.bar.id, fantavoti, |_| Ok(()))
            .await
            .expect("publish")
    }

    /// Publishes every one of `sent` at once, none before all of them are under way.
    async fn publish_at_once(&self, sent: Vec<Fantavoti>) -> Vec<FantavotiSet> {
        let mut pause = self.pool.begin().await.expect("begin");
        sqlx::query("SELECT FROM publishers WHERE id = $1 FOR UPDATE")
            .bind(self.bar.id)
            .execute(&mut *pause)
            .await
            .expect("hold the publisher");
        let waiting = i64::try_from(sent.len()).expect("a few");
        let publications: Vec<_> = sent
            .into_iter()
            .map(|fantavoti| {
                let (db, mario, publisher_id) = (self.db.clone(), self.mario, self.bar.id);
                tokio::spawn(async move {
                    db.publish_fantavoti(mario, publisher_id, fantavoti, |_| Ok(()))
                        .await
                        .expect("publish")
                })
            })
            .collect();
        wait_for_lock_waiters(&self.pool, waiting).await;
        pause.commit().await.expect("commit");
        let mut sets = Vec::new();
        for publication in publications {
            sets.push(published(publication.await.expect("task")));
        }
        sets
    }

    async fn read(&self, set: &FantavotiSet) -> Option<FantavotiSet> {
        self.db
            .fantavoti_set(self.mario, set.publisher_id, set.id)
            .await
            .expect("read")
    }

    async fn stored(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM fantavoti_sets")
            .fetch_one(&self.pool)
            .await
            .expect("count")
    }
}

fn published(outcome: PublishedFantavoti<Infallible>) -> FantavotiSet {
    match outcome {
        PublishedFantavoti::Published(set) => set,
        other => panic!("not published: {other:?}"),
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_account_has_a_few_publishers(pool: PgPool) {
    let f = fixture(pool).await;
    assert_eq!(
        f.db.create_publisher(MISSING, "Nobody")
            .await
            .expect("create"),
        CreatedPublisher::NoSuchAccount
    );
    let mut held = vec![f.bar.clone()];
    for n in 1..MAX_PUBLISHERS - 1 {
        held.push(publisher(&f.db, f.mario, &format!("Publisher {n}")).await);
    }
    let mut pause = f.pool.begin().await.expect("begin");
    sqlx::query("SELECT FROM accounts WHERE id = $1 FOR UPDATE")
        .bind(f.mario)
        .execute(&mut *pause)
        .await
        .expect("hold the account");
    let last = {
        let create = |name: &'static str| {
            let (db, mario) = (f.db.clone(), f.mario);
            tokio::spawn(async move { db.create_publisher(mario, name).await.expect("create") })
        };
        [create("One more"), create("One too many")]
    };
    wait_for_lock_waiters(&f.pool, 2).await;
    pause.commit().await.expect("commit");
    let mut refused = 0;
    for creation in last {
        match creation.await.expect("task") {
            CreatedPublisher::Created(publisher) => held.push(publisher),
            CreatedPublisher::Full => refused += 1,
            CreatedPublisher::NoSuchAccount => panic!("Mario has an account"),
        }
    }
    assert_eq!(refused, 1, "only one of the two fits");
    assert_eq!(f.db.publishers(f.mario).await.expect("list"), held);
    assert_eq!(f.db.publishers(f.luigi).await.expect("list"), []);
    publisher(&f.db, f.luigi, "Voti del bar").await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn fantavoti_get_a_version_unless_they_are_the_newest(pool: PgPool) {
    let f = fixture(pool).await;
    let (a, b) = (f.fantavoti(&[650, -100, 0]), f.fantavoti(&[650, 700]));
    let first = published(f.publish(a.clone()).await);
    assert_eq!(first.version, 1);
    assert_eq!(first.publisher_id, f.bar.id);
    assert_eq!(first.fantavoti, a);

    let retried =
        f.db.publish_fantavoti(f.mario, f.bar.id, a.clone(), unasked)
            .await
            .expect("retry");
    assert_eq!(published(retried), first);
    assert_eq!(f.stored().await, 1, "a retry writes nothing");

    let corrected =
        f.db.publish_fantavoti(f.mario, f.bar.id, b.clone(), unasked)
            .await
            .expect("correct");
    let corrected = published(corrected);
    assert_eq!(corrected.version, 2);
    assert_eq!(corrected.fantavoti, b, "the whole set is replaced");
    assert_ne!(corrected.id, first.id);

    let back = published(f.publish(a.clone()).await);
    assert_eq!(back.version, 3, "only the newest version counts as a retry");

    let partial = Fantavoti {
        r#final: false,
        ..a
    };
    let reopened = published(f.publish(partial.clone()).await);
    assert_eq!(
        reopened.version, 4,
        "whether a set is final is part of what it says"
    );
    assert_eq!(published(f.publish(partial).await), reopened);
    for set in [first, corrected, back, reopened] {
        assert_eq!(f.read(&set).await.as_ref(), Some(&set));
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn each_publisher_formula_and_matchday_has_its_own_versions(pool: PgPool) {
    let f = fixture(pool).await;
    starts_in(&f.pool, 2, 0).await;
    let sent = f.fantavoti(&[600]);
    let first = published(f.publish(sent.clone()).await);
    let other_formula = Fantavoti {
        formula: OTHER_FORMULA.into(),
        ..sent.clone()
    };
    let other_matchday = Fantavoti {
        matchday: 2,
        ..sent.clone()
    };
    for other in [other_formula, other_matchday] {
        let set = published(f.publish(other.clone()).await);
        assert_eq!((set.version, &set.fantavoti), (1, &other));
    }

    let luigis = publisher(&f.db, f.luigi, "Voti di Luigi").await;
    let outcome =
        f.db.publish_fantavoti(f.luigi, luigis.id, sent.clone(), unasked)
            .await
            .expect("publish");
    let set = published(outcome);
    assert_eq!((set.version, set.publisher_id), (1, luigis.id));

    assert_eq!(published(f.publish(sent).await), first, "still the newest");
    assert_eq!(f.stored().await, 4);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn identical_fantavoti_sent_at_once_make_one_version(pool: PgPool) {
    let f = fixture(pool).await;
    let sent = f.fantavoti(&[650, 700]);
    let sets = f.publish_at_once(vec![sent.clone(), sent]).await;
    assert_eq!(sets[0], sets[1]);
    assert_eq!(sets[0].version, 1);
    assert_eq!(f.stored().await, 1);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn different_fantavoti_sent_at_once_make_consecutive_versions(pool: PgPool) {
    let f = fixture(pool).await;
    let sent = vec![f.fantavoti(&[650]), f.fantavoti(&[700]), f.fantavoti(&[0])];
    let sets = f.publish_at_once(sent.clone()).await;
    for (set, sent) in sets.iter().zip(&sent) {
        assert_eq!(&set.fantavoti, sent);
        assert_eq!(f.read(set).await.as_ref(), Some(set));
    }
    let mut versions: Vec<_> = sets.iter().map(|set| set.version).collect();
    versions.sort_unstable();
    assert_eq!(versions, [1, 2, 3]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn two_publishers_can_bring_the_same_new_formula_at_once(pool: PgPool) {
    let f = fixture(pool).await;
    let mut other = f.pool.begin().await.expect("begin");
    sqlx::query(
        "INSERT INTO fantavoto_formulas (hash, source)
         VALUES (sha256(convert_to($1, 'UTF8')), $1)",
    )
    .bind(FORMULA)
    .execute(&mut *other)
    .await
    .expect("the other publisher's formula");
    let publishing = {
        let (db, mario, publisher_id) = (f.db.clone(), f.mario, f.bar.id);
        let fantavoti = f.fantavoti(&[650]);
        tokio::spawn(async move {
            db.publish_fantavoti(mario, publisher_id, fantavoti, |_| Ok(()))
                .await
                .expect("publish")
        })
    };
    wait_for_lock_waiters(&f.pool, 1).await;
    other.commit().await.expect("commit");
    let set = published(publishing.await.expect("task"));
    assert_eq!(set.fantavoti.formula, FORMULA);
    assert_eq!(f.read(&set).await.as_ref(), Some(&set));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn nothing_is_published_before_the_matchday_starts(pool: PgPool) {
    let f = fixture(pool).await;
    for matchday in [2, 3] {
        let early = Fantavoti {
            matchday,
            ..f.fantavoti(&[600])
        };
        assert_eq!(
            f.publish(early).await,
            PublishedFantavoti::NotStarted,
            "matchday {matchday}"
        );
    }
    assert_eq!(f.stored().await, 0);

    let sent = f.fantavoti(&[600]);
    let first = published(f.publish(sent.clone()).await);
    starts_in(&f.pool, 1, 3600).await;
    assert_eq!(
        published(f.publish(sent).await),
        first,
        "a retry is safe even when the matchday was put back since"
    );
    assert_eq!(
        f.publish(f.fantavoti(&[650])).await,
        PublishedFantavoti::NotStarted
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn fantavoti_that_waited_for_the_start_are_published(pool: PgPool) {
    let f = fixture(pool).await;
    let mut pause = f.pool.begin().await.expect("begin");
    sqlx::query("SELECT FROM publishers WHERE id = $1 FOR UPDATE")
        .bind(f.bar.id)
        .execute(&mut *pause)
        .await
        .expect("hold the publisher");
    let publishing = {
        let (db, mario, publisher_id) = (f.db.clone(), f.mario, f.bar.id);
        let fantavoti = Fantavoti {
            matchday: 2,
            ..f.fantavoti(&[600])
        };
        tokio::spawn(async move {
            db.publish_fantavoti(mario, publisher_id, fantavoti, |_| Ok(()))
                .await
                .expect("publish")
        })
    };
    wait_for_lock_waiters(&f.pool, 1).await;
    starts_in(&f.pool, 2, 0).await;
    let started: OffsetDateTime =
        sqlx::query_scalar("SELECT starts_at FROM matchdays WHERE number = 2")
            .fetch_one(&f.pool)
            .await
            .expect("start");
    pause.commit().await.expect("commit");
    let set = published(publishing.await.expect("task"));
    assert!(set.published_at >= started);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn refused_fantavoti_leave_no_trace(pool: PgPool) {
    let f = fixture(pool).await;
    let sent = f.fantavoti(&[650, 700, 600]);
    for (account_id, publisher_id) in [(f.luigi, f.bar.id), (f.mario, MISSING)] {
        let outcome =
            f.db.publish_fantavoti(account_id, publisher_id, sent.clone(), unasked)
                .await
                .expect("publish");
        assert_eq!(outcome, PublishedFantavoti::NoSuchPublisher);
    }
    for (season_id, matchday) in [(MISSING, 1), (f.season_id, 4), (f.season_id, 0)] {
        let elsewhere = Fantavoti {
            season_id,
            matchday,
            ..sent.clone()
        };
        assert_eq!(
            f.publish(elsewhere).await,
            PublishedFantavoti::NoSuchMatchday
        );
    }

    let strangers = [MISSING, Uuid::max()];
    let mut with_strangers = sent.clone();
    with_strangers
        .by_player
        .extend(strangers.map(|player| (player, 600)));
    let outcome =
        f.db.publish_fantavoti(f.mario, f.bar.id, with_strangers, unasked)
            .await
            .expect("publish");
    assert_eq!(outcome, PublishedFantavoti::NotInSeason(strangers.to_vec()));

    for _ in 0..2 {
        let outcome =
            f.db.publish_fantavoti(f.mario, f.bar.id, sent.clone(), |formula| {
                Err(formula.to_owned())
            })
            .await
            .expect("publish");
        assert_eq!(outcome, PublishedFantavoti::Refused(FORMULA.to_owned()));
    }
    assert_eq!(f.stored().await, 0);
    assert_eq!(published(f.publish(sent).await).version, 1);
}

/// A replica that has everything `pool` has now and hears of nothing later: the same database,
/// but its tables are copies.
async fn stalled_replica(pool: &PgPool) -> PgPool {
    sqlx::raw_sql(
        "CREATE SCHEMA stalled;
         CREATE TABLE stalled.publishers AS TABLE public.publishers;
         CREATE TABLE stalled.fantavoto_formulas AS TABLE public.fantavoto_formulas;
         CREATE TABLE stalled.fantavoti_sets AS TABLE public.fantavoti_sets;",
    )
    .execute(pool)
    .await
    .expect("schema");
    let options = (*pool.connect_options())
        .clone()
        .options([("search_path", "stalled")]);
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("replica")
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_set_is_readable_by_its_publisher_alone_and_at_once(pool: PgPool) {
    let f = fixture(pool).await;
    let old = published(f.publish(f.fantavoti(&[600])).await);
    let db = Db::with_replica(f.pool.clone(), stalled_replica(&f.pool).await);
    let new = published(f.publish(f.fantavoti(&[650])).await);
    for set in [&old, &new] {
        assert_eq!(
            db.fantavoti_set(f.mario, f.bar.id, set.id)
                .await
                .expect("read")
                .as_ref(),
            Some(set),
            "on the replica or not yet"
        );
    }

    let marios_other = publisher(&f.db, f.mario, "Voti di riserva").await;
    let luigis = publisher(&f.db, f.luigi, "Voti di Luigi").await;
    for (account_id, publisher_id, set_id) in [
        (f.luigi, f.bar.id, new.id),
        (f.luigi, luigis.id, new.id),
        (f.mario, marios_other.id, new.id),
        (f.mario, f.bar.id, MISSING),
    ] {
        assert_eq!(
            db.fantavoti_set(account_id, publisher_id, set_id)
                .await
                .expect("read"),
            None
        );
    }
}
