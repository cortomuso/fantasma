use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{Setup, Team, full_team, setup};

/// A league where every team's lineup for matchday 2 counts until the last matchday, the tenth.
/// Teams go by their place in `teams`, where Mario's is the first and Luigi's the second.
pub struct League {
    pub s: Setup,
    pub teams: Vec<Team>,
}

pub async fn league(pool: PgPool, teams: usize) -> League {
    let s = setup(pool).await;
    sqlx::query(
        "INSERT INTO matchdays (season_id, number, starts_at, source, licence)
         SELECT $1, n, now() + n * interval '7 days', 'openfootball', 'CC0-1.0'
         FROM generate_series(4, 10) n",
    )
    .bind(s.season_id)
    .execute(&s.pool)
    .await
    .expect("matchdays");
    let mut added = Vec::new();
    for n in 2..teams {
        let member_id: Uuid = sqlx::query_scalar(
            "INSERT INTO league_members (league_id, display_name, role)
             SELECT league_id, $2, 'member' FROM league_seasons WHERE id = $1 RETURNING id",
        )
        .bind(s.league_season_id)
        .bind(format!("Toad {n}"))
        .fetch_one(&s.pool)
        .await
        .expect("member");
        let team = full_team(&s.pool, s.league_season_id, member_id).await;
        let ids = |ids: &Value| serde_json::from_value::<Vec<Uuid>>(ids.clone()).expect("ids");
        let lineup = team.lineup();
        sqlx::query(
            "INSERT INTO lineups (team_id, matchday, version, starters, bench, rules_version, late,
                                  submitted_by, submitted_at)
             VALUES ($1, 2, 1, $2, $3, 1, false, $4, now() - interval '2 days')",
        )
        .bind(team.id)
        .bind(ids(&lineup["starters"]))
        .bind(ids(&lineup["bench"]))
        .bind(member_id)
        .execute(&s.pool)
        .await
        .expect("lineup");
        added.push(team);
    }
    s.submit_both(2).await;
    sqlx::query("UPDATE lineups SET submitted_at = now() - interval '2 days'")
        .execute(&s.pool)
        .await
        .expect("submitted");
    let clone = |team: &Team| Team {
        id: team.id,
        players: team.players.clone(),
    };
    let teams = [clone(&s.marios), clone(&s.luigis)]
        .into_iter()
        .chain(added);
    League {
        teams: teams.collect(),
        s,
    }
}

impl League {
    /// The ids of the first `count` teams, the best seed first.
    pub fn seeds(&self, count: usize) -> Vec<Uuid> {
        self.teams[..count].iter().map(|team| team.id).collect()
    }

    pub fn cup(&self, legs: u8, groups: &Value, matchdays: &[i16]) -> Value {
        let mut format = json!({"kind": "cup", "legs": legs});
        if !groups.is_null() {
            format["groups"] = groups.clone();
        }
        json!({
            "name": "Coppa",
            "format": format,
            "team_ids": self.seeds(self.teams.len()),
            "matchdays": matchdays,
        })
    }

    /// Publishes fantavoti that give each team its total in hundredths, 6000 at least.
    pub async fn publish(&self, matchday: i16, totals: &[i32]) -> String {
        assert_eq!(totals.len(), self.teams.len());
        let mut fantavoti = Vec::new();
        for (team, total) in self.teams.iter().zip(totals) {
            fantavoti.extend(team.players.iter().map(|id| (*id, Some(600))));
            fantavoti.push((team.players[3], Some(total - 6000)));
        }
        self.s.publish(matchday, 600, &fantavoti, true).await
    }

    pub async fn score(&self, matchday: i16, totals: &[i32]) -> String {
        self.s.starts_in(matchday, -1).await;
        let set_id = self.publish(matchday, totals).await;
        self.s.settle().await;
        let results = self.s.results(&self.s.owner, matchday).await;
        assert_eq!(results["status"], "scored", "{results}");
        set_id
    }

    pub async fn correct(&self, matchday: i16, totals: &[i32]) {
        let set_id = self.publish(matchday, totals).await;
        self.s.settle().await;
        self.s.requested(&self.s.owner, matchday, &set_id).await;
    }
}
