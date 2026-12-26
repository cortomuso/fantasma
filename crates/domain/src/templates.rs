//! Rules documents a league can start from.

use crate::rules::{
    Formation, Lineup, LineupVisibility, MissingLineup, Points, Quota, Quotas, Releases, Roster,
    Rules, SCHEMA_VERSION, Substitutions, TieBreaker,
};

/// A named starting point for a league's rules.
#[derive(Debug, Clone, Copy)]
pub struct Template {
    pub name: &'static str,
    pub rules: fn() -> Rules,
}

/// Every template, the default first.
pub const TEMPLATES: &[Template] = &[Template {
    name: "classic",
    rules: classic,
}];

/// The rules a league season gets when it is created without any.
#[must_use]
pub fn default_rules() -> Rules {
    classic()
}

/// Serie A Classic: 500 credits for 25 players (3 goalkeepers, 8 defenders, 8 midfielders,
/// 6 forwards), half the price back for a released player, the seven usual formations, seven on
/// the bench coming on in order for a starter of their role, up to three. Lineups stay hidden
/// until the matchday starts, and a missing one carries over from the last. Goals by the 66-point
/// threshold in steps of 6, and 3, 1 and 0 table points, with ties broken in the default order.
#[must_use]
pub fn classic() -> Rules {
    let formation = |defenders, midfielders, forwards| Formation {
        defenders,
        midfielders,
        forwards,
    };
    let quota = |n| Quota { min: n, max: n };
    Rules {
        schema_version: SCHEMA_VERSION,
        roster: Roster {
            budget: 500,
            size: 25,
            roles: Quotas {
                goalkeeper: quota(3),
                defender: quota(8),
                midfielder: quota(8),
                forward: quota(6),
            },
        },
        releases: Some(Releases { refund_percent: 50 }),
        lineup: Lineup {
            formations: vec![
                formation(3, 4, 3),
                formation(3, 5, 2),
                formation(4, 3, 3),
                formation(4, 4, 2),
                formation(4, 5, 1),
                formation(5, 3, 2),
                formation(5, 4, 1),
            ],
            bench: 7,
            visibility: Some(LineupVisibility::AfterDeadline),
            missing: Some(MissingLineup::ReuseLast),
        },
        substitutions: Substitutions::BenchOrder {
            max: 3,
            same_role: true,
        },
        fantavoto: [
            "vote",
            "+ goals * 300",
            "+ assists * 100",
            "- yellow_cards * 50",
            "- red_cards * 100",
            "+ penalties_saved * 300",
            "- penalties_missed * 300",
            "- own_goals * 200",
            "+ (role == 'goalkeeper' ? (clean_sheet ? 100 : 0) - goals_conceded * 100 : 0)",
        ]
        .join(" "),
        team_score: "players.map(p, p.fantavoto).sum()".into(),
        match_result:
            "{'home': goals(home_total, 6600, 600), 'away': goals(away_total, 6600, 600)}".into(),
        points: Points {
            win: 3,
            draw: 1,
            loss: 0,
        },
        tie_breakers: Some(TieBreaker::DEFAULT),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Checked, Counted, Performance, Role};

    fn checked() -> Checked {
        classic().check().expect("Classic passes its own checks")
    }

    #[test]
    fn every_template_passes_the_checks() {
        for template in TEMPLATES {
            assert!((template.rules)().check().is_ok(), "{}", template.name);
        }
        assert_eq!(default_rules(), classic());
    }

    #[test]
    fn fantavoti_follow_the_classic_scale() {
        let rules = checked();
        let fantavoto = |performance| rules.fantavoto.fantavoto(&performance).expect("fantavoto");
        // A forward who scores twice, one from the spot, and is booked: 6.5 + 6 - 0.5.
        assert_eq!(
            fantavoto(Performance {
                vote: 650,
                goals: 2,
                penalties_scored: 1,
                yellow_cards: 1,
                role: Some(Role::Forward),
                ..Performance::default()
            }),
            1200
        );
        // A goalkeeper who concedes twice and saves a penalty: 6 - 2 + 3.
        assert_eq!(
            fantavoto(Performance {
                vote: 600,
                goals_conceded: 2,
                penalties_saved: 1,
                role: Some(Role::Goalkeeper),
                ..Performance::default()
            }),
            700
        );
        // A clean sheet is worth a point to the goalkeeper only.
        for (role, expected) in [(Role::Goalkeeper, 750), (Role::Defender, 650)] {
            assert_eq!(
                fantavoto(Performance {
                    vote: 650,
                    clean_sheet: true,
                    role: Some(role),
                    ..Performance::default()
                }),
                expected,
                "{role:?}"
            );
        }
        // A defender with an own goal, a missed penalty and a red card: 5 - 2 - 3 - 1.
        assert_eq!(
            fantavoto(Performance {
                vote: 500,
                own_goals: 1,
                penalties_missed: 1,
                red_cards: 1,
                role: Some(Role::Defender),
                ..Performance::default()
            }),
            -100
        );
    }

    #[test]
    fn teams_score_their_eleven_and_goals_follow_the_thresholds() {
        let rules = checked();
        let eleven = |fantavoti: [i64; 11]| -> Vec<Counted> {
            fantavoti
                .iter()
                .map(|&fantavoto| Counted {
                    role: Role::Midfielder,
                    fantavoto,
                })
                .collect()
        };
        let home = eleven([600, 650, 700, 550, 600, 900, 600, 650, 600, 1000, 600]);
        let away = eleven([600; 11]);
        let home_total = rules.team_score.team_score(&home, true).expect("home");
        let away_total = rules.team_score.team_score(&away, false).expect("away");
        assert_eq!(home_total, 7450, "no home bonus in Classic");
        assert_eq!(away_total, 6600);
        assert_eq!(
            rules.match_result.match_result(home_total, away_total),
            Ok((2, 1))
        );
        for (totals, goals) in [
            ((6599, 6600), (0, 1)),
            ((7199, 7200), (1, 2)),
            ((8400, 5000), (4, 0)),
        ] {
            assert_eq!(
                rules.match_result.match_result(totals.0, totals.1),
                Ok(goals),
                "{totals:?}"
            );
        }
    }
}
