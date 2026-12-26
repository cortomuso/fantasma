//! A competition where each matchday places the teams by their totals and gives points for it.

use std::cmp::Reverse;

/// The most places that can give points, and the most points a place can give.
const MAX_PLACES: usize = 50;
const MAX_POINTS: u16 = 1000;

/// Whether `points` can be what each place gives, the first place first.
#[must_use]
pub fn are_points(points: &[u16]) -> bool {
    (1..=MAX_PLACES).contains(&points.len())
        && points.iter().all(|points| *points <= MAX_POINTS)
        && points.is_sorted_by(|better, worse| better >= worse)
}

/// What a team made of a matchday.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placing<T> {
    /// From 1. Level teams share it, and the next team's counts them all.
    pub rank: usize,
    pub team: T,
    pub points: u16,
    /// In hundredths.
    pub total: i64,
}

/// Places `totals` by the highest. Level teams all get the points of their place, and a place
/// beyond `points` gives none. They keep the order of `totals`.
#[must_use]
pub fn placings<T: Copy>(points: &[u16], totals: &[(T, i64)]) -> Vec<Placing<T>> {
    ranked(totals, |(_, total)| *total)
        .into_iter()
        .map(|(rank, (team, total))| Placing {
            rank,
            team,
            points: points.get(rank - 1).copied().unwrap_or(0),
            total,
        })
        .collect()
}

/// A team's row in the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Row<T> {
    /// From 1. Level teams share it, and the next team's counts them all.
    pub rank: usize,
    pub team: T,
    pub points: i64,
    /// In hundredths, over the matchdays that were scored.
    pub total: i64,
}

/// The table of `teams` after `matchdays`, by points and then by total. Teams level on both keep
/// the order of `teams`.
#[must_use]
pub fn table<T: Copy + Eq>(teams: &[T], matchdays: &[Vec<Placing<T>>]) -> Vec<Row<T>> {
    let rows: Vec<_> = teams
        .iter()
        .map(|&team| {
            let own = matchdays.iter().flatten().filter(|own| own.team == team);
            own.fold((team, 0, 0), |(team, points, total), own| {
                (team, points + i64::from(own.points), total + own.total)
            })
        })
        .collect();
    ranked(&rows, |(_, points, total)| (*points, *total))
        .into_iter()
        .map(|(rank, (team, points, total))| Row {
            rank,
            team,
            points,
            total,
        })
        .collect()
}

/// `items` by the highest `score`, each with its rank.
fn ranked<I: Copy, S: Ord>(items: &[I], score: impl Fn(&I) -> S) -> Vec<(usize, I)> {
    let mut items = items.to_vec();
    items.sort_by_key(|item| Reverse(score(item)));
    let mut above = 0;
    items
        .chunk_by(|one, other| score(one) == score(other))
        .flat_map(|level| {
            let rank = above + 1;
            above += level.len();
            level.iter().map(move |item| (rank, *item))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placed(placings: &[Placing<char>]) -> Vec<(usize, char, u16)> {
        placings
            .iter()
            .map(|placing| (placing.rank, placing.team, placing.points))
            .collect()
    }

    #[test]
    fn level_teams_share_the_better_place_and_places_beyond_the_points_get_none() {
        let totals = [('A', 0), ('B', 7000), ('C', 6500), ('D', 6500), ('E', 6000)];
        assert_eq!(
            placed(&placings(&[10, 6, 4], &totals)),
            [
                (1, 'B', 10),
                (2, 'C', 6),
                (2, 'D', 6),
                (4, 'E', 0),
                (5, 'A', 0)
            ]
        );
    }

    #[test]
    fn the_table_adds_up_points_and_then_the_total_decides() {
        let matchdays = [
            placings(&[3, 1], &[('A', 50), ('B', 40), ('C', 40), ('D', 10)]),
            placings(&[3, 1], &[('A', 10), ('B', 60), ('C', 60), ('D', 65)]),
        ];
        let row = |rank, team, points, total| Row {
            rank,
            team,
            points,
            total,
        };
        assert_eq!(
            table(&['D', 'C', 'B', 'A', 'E'], &matchdays),
            [
                row(1, 'D', 3, 75),
                row(2, 'A', 3, 60),
                row(3, 'C', 2, 100),
                row(3, 'B', 2, 100),
                row(5, 'E', 0, 0)
            ]
        );
    }

    #[test]
    fn points_never_increase() {
        for points in [vec![0], vec![1000; 50], vec![25, 18, 18, 0]] {
            assert!(are_points(&points), "{points:?}");
        }
        for points in [vec![], vec![1; 51], vec![1001], vec![3, 4]] {
            assert!(!are_points(&points), "{points:?}");
        }
    }
}
