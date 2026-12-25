//! A team's roster against its league season's rules: whether it may take one more player,
//! whether it fits them as it stands, and how far it is from full.

use serde::Serialize;
use utoipa::ToSchema;

use crate::Role;
use crate::rules::{Formation, Roster};

/// The least a player costs, and so what a team keeps back for each place still empty.
pub const MIN_PRICE: u32 = 1;

/// Players of each role.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, ToSchema)]
pub struct RoleCounts {
    pub goalkeeper: u8,
    pub defender: u8,
    pub midfielder: u8,
    pub forward: u8,
}

impl RoleCounts {
    #[must_use]
    pub fn of(self, role: Role) -> u8 {
        match role {
            Role::Goalkeeper => self.goalkeeper,
            Role::Defender => self.defender,
            Role::Midfielder => self.midfielder,
            Role::Forward => self.forward,
        }
    }

    fn of_mut(&mut self, role: Role) -> &mut u8 {
        match role {
            Role::Goalkeeper => &mut self.goalkeeper,
            Role::Defender => &mut self.defender,
            Role::Midfielder => &mut self.midfielder,
            Role::Forward => &mut self.forward,
        }
    }

    #[must_use]
    pub fn total(self) -> u16 {
        Role::ALL
            .into_iter()
            .map(|role| u16::from(self.of(role)))
            .sum()
    }

    /// Whether `other` has at least as many players of every role.
    #[must_use]
    pub fn fits_in(self, other: Self) -> bool {
        Role::ALL
            .into_iter()
            .all(|role| self.of(role) <= other.of(role))
    }
}

impl FromIterator<Role> for RoleCounts {
    fn from_iter<I: IntoIterator<Item = Role>>(roles: I) -> Self {
        let mut counts = Self::default();
        for role in roles {
            let count = counts.of_mut(role);
            *count = count.saturating_add(1);
        }
        counts
    }
}

/// A formation's eleven, its goalkeeper included.
impl From<Formation> for RoleCounts {
    fn from(formation: Formation) -> Self {
        Self {
            goalkeeper: 1,
            defender: formation.defenders,
            midfielder: formation.midfielders,
            forward: formation.forwards,
        }
    }
}

/// A player a team holds or held, as its credits count them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub role: Role,
    pub price: u32,
    /// What the team got back when it released the player; `None` while it holds them.
    pub refund: Option<u32>,
}

/// The players a team holds now, and what every player it has had cost it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Held {
    /// Credits paid for every player the team has had, less the refunds of those it released.
    pub spent: u32,
    pub roles: RoleCounts,
}

/// Collects every entry a team has had.
impl FromIterator<Entry> for Held {
    fn from_iter<I: IntoIterator<Item = Entry>>(entries: I) -> Self {
        let mut held = Self::default();
        for Entry {
            role,
            price,
            refund,
        } in entries
        {
            match refund {
                None => {
                    held.spent = held.spent.saturating_add(price);
                    let count = held.roles.of_mut(role);
                    *count = count.saturating_add(1);
                }
                Some(refund) => {
                    held.spent = held.spent.saturating_add(price.saturating_sub(refund));
                }
            }
        }
        held
    }
}

impl Held {
    /// Credits left: the budget less what the team's players cost, net of refunds. Negative when
    /// newer rules cut the budget below that.
    #[must_use]
    pub fn credits(&self, roster: &Roster) -> i64 {
        i64::from(roster.budget) - i64::from(self.spent)
    }

    /// Whether the roster is full with every role within its quota.
    #[must_use]
    pub fn complete(&self, roster: &Roster) -> bool {
        self.roles.total() == u16::from(roster.size)
            && Role::ALL.into_iter().all(|role| {
                let quota = roster.roles.of(role);
                (quota.min..=quota.max).contains(&self.roles.of(role))
            })
    }
}

/// Why a team may not take a player.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The price is below [`MIN_PRICE`].
    BelowMinimum,
    /// The roster holds its size.
    RosterFull,
    /// The roster holds its quota's max of the player's role.
    RoleFull,
    /// Paying the price would leave less than [`MIN_PRICE`] for each place still empty.
    Unaffordable,
}

/// Whether a team holding `held` may take a player of `role` for `price`. Role minimums are left
/// to [`Held::complete`]: a purchase never has to fill them.
pub fn admit(roster: &Roster, held: &Held, role: Role, price: u32) -> Result<(), Refused> {
    if price < MIN_PRICE {
        return Err(Refused::BelowMinimum);
    }
    let players = held.roles.total();
    if players >= u16::from(roster.size) {
        return Err(Refused::RosterFull);
    }
    if held.roles.of(role) >= roster.roles.of(role).max {
        return Err(Refused::RoleFull);
    }
    let empty_after = i64::from(roster.size) - i64::from(players) - 1;
    if held.credits(roster) - i64::from(price) < empty_after * i64::from(MIN_PRICE) {
        return Err(Refused::Unaffordable);
    }
    Ok(())
}

/// How a roster breaks its rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unfit {
    /// More players than the roster's size.
    OverSize,
    /// More players of the role than its quota's max.
    OverQuota(Role),
    /// Less than [`MIN_PRICE`] left for each place still empty.
    Unaffordable,
}

/// Whether a team may hold `held` as it stands: no more players than the roster's size or a
/// role's max, and [`MIN_PRICE`] left for each place still empty. Role minimums are left to
/// [`Held::complete`].
pub fn fits(roster: &Roster, held: &Held) -> Result<(), Unfit> {
    let players = held.roles.total();
    if players > u16::from(roster.size) {
        return Err(Unfit::OverSize);
    }
    if let Some(role) = Role::ALL
        .into_iter()
        .find(|&role| held.roles.of(role) > roster.roles.of(role).max)
    {
        return Err(Unfit::OverQuota(role));
    }
    let empty = i64::from(roster.size) - i64::from(players);
    if held.credits(roster) < empty * i64::from(MIN_PRICE) {
        return Err(Unfit::Unaffordable);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Quota, classic};
    use Refused::{BelowMinimum, RoleFull, RosterFull, Unaffordable};
    use Role::{Defender, Forward, Goalkeeper, Midfielder};

    fn held(spent: u32, [goalkeeper, defender, midfielder, forward]: [u8; 4]) -> Held {
        Held {
            spent,
            roles: RoleCounts {
                goalkeeper,
                defender,
                midfielder,
                forward,
            },
        }
    }

    #[test]
    fn classic_admits_players_within_credits_and_quotas() {
        let roster = classic().roster;
        for (held, role, price, expected) in [
            (held(0, [0; 4]), Goalkeeper, 1, Ok(())),
            (held(0, [0; 4]), Forward, 0, Err(BelowMinimum)),
            // 500 credits for 25 places: the first player may cost all but one for each other.
            (held(0, [0; 4]), Forward, 476, Ok(())),
            (held(0, [0; 4]), Forward, 477, Err(Unaffordable)),
            (held(3, [3, 0, 0, 0]), Goalkeeper, 1, Err(RoleFull)),
            (held(3, [3, 0, 0, 0]), Defender, 1, Ok(())),
            (held(499, [3, 8, 8, 5]), Forward, 1, Ok(())),
            (held(499, [3, 8, 8, 5]), Forward, 2, Err(Unaffordable)),
            (held(500, [3, 8, 8, 5]), Forward, 1, Err(Unaffordable)),
            (held(500, [3, 8, 8, 6]), Forward, 1, Err(RosterFull)),
            (held(600, [1, 0, 0, 0]), Defender, 1, Err(Unaffordable)),
        ] {
            assert_eq!(
                admit(&roster, &held, role, price),
                expected,
                "{held:?} {role:?} for {price}"
            );
        }
    }

    #[test]
    fn classic_fits_rosters_within_size_quotas_and_credits() {
        let roster = classic().roster;
        for (held, expected) in [
            (held(0, [0; 4]), Ok(())),
            (held(500, [3, 8, 8, 6]), Ok(())),
            // 24 places still empty keep 24 credits.
            (held(476, [0, 0, 0, 1]), Ok(())),
            (held(477, [0, 0, 0, 1]), Err(Unfit::Unaffordable)),
            (held(600, [1, 0, 0, 0]), Err(Unfit::Unaffordable)),
            (held(20, [3, 8, 8, 7]), Err(Unfit::OverSize)),
            (held(20, [3, 8, 7, 7]), Err(Unfit::OverQuota(Forward))),
            (held(4, [4, 0, 0, 0]), Err(Unfit::OverQuota(Goalkeeper))),
            (held(0, [0, 9, 0, 0]), Err(Unfit::OverQuota(Defender))),
        ] {
            assert_eq!(fits(&roster, &held), expected, "{held:?}");
        }
    }

    #[test]
    fn ranged_quotas_fill_to_the_size_and_minimums_wait_for_complete() {
        let mut roster = classic().roster;
        roster.roles.defender = Quota { min: 7, max: 10 };
        roster.roles.midfielder = Quota { min: 7, max: 10 };
        roster.roles.forward = Quota { min: 5, max: 7 };
        assert_eq!(
            admit(&roster, &held(25, [3, 9, 8, 5]), Forward, 1),
            Err(RosterFull),
            "every role has room, the roster does not"
        );
        assert_eq!(
            admit(&roster, &held(9, [0, 9, 0, 0]), Defender, 1),
            Ok(()),
            "a tenth defender before any goalkeeper"
        );
        assert!(held(25, [3, 9, 8, 5]).complete(&roster));
        assert!(
            !held(25, [3, 10, 10, 2]).complete(&roster),
            "forwards below their minimum"
        );
    }

    #[test]
    fn a_classic_roster_is_complete_at_its_quotas() {
        let roster = classic().roster;
        assert!(held(500, [3, 8, 8, 6]).complete(&roster));
        for counts in [[0; 4], [3, 8, 8, 5], [3, 8, 8, 7], [2, 8, 8, 7]] {
            assert!(!held(500, counts).complete(&roster), "{counts:?}");
        }
    }

    fn bought(role: Role, price: u32) -> Entry {
        Entry {
            role,
            price,
            refund: None,
        }
    }

    fn released(role: Role, price: u32, refund: u32) -> Entry {
        Entry {
            role,
            price,
            refund: Some(refund),
        }
    }

    #[test]
    fn credits_are_the_budget_less_every_price_plus_every_refund() {
        let roster = classic().roster;
        for (entries, credits, roles) in [
            (vec![], 500, RoleCounts::default()),
            (
                vec![
                    bought(Goalkeeper, 1),
                    bought(Forward, 120),
                    bought(Forward, 79),
                ],
                300,
                RoleCounts {
                    goalkeeper: 1,
                    forward: 2,
                    ..RoleCounts::default()
                },
            ),
            // Bought for 100, released for half, the same player bought back for 90.
            (
                vec![released(Forward, 100, 50), bought(Forward, 90)],
                500 - 100 + 50 - 90,
                RoleCounts {
                    forward: 1,
                    ..RoleCounts::default()
                },
            ),
            (
                vec![released(Defender, 30, 0), released(Midfielder, 40, 40)],
                470,
                RoleCounts::default(),
            ),
            (
                vec![bought(Midfielder, 600)],
                -100,
                RoleCounts {
                    midfielder: 1,
                    ..RoleCounts::default()
                },
            ),
        ] {
            let held: Held = entries.iter().copied().collect();
            assert_eq!(held.credits(&roster), credits, "{entries:?}");
            assert_eq!(held.roles, roles, "{entries:?}");
        }
    }
}
