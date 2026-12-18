//! Serie A squads from Italian Wikipedia's club-season pages, published under CC BY-SA 4.0.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;

use fantasma_store::{
    CalendarImport, Club, Db, Fixture, Matchday, Member, Player, PlayerKey, SavedCalendar,
    SavedSquads, Source, Squad, SquadImport, Stored,
};
use serde::Deserialize;
use time::{Date, Duration, OffsetDateTime, UtcOffset};
use uuid::Uuid;

use crate::mediawiki::MediaWiki;
use crate::wikidata::{self, Property, Qid, SERIE_A};
use crate::wikitext::{self, Listed, Name, Played};
use crate::{Error, SeasonName, Sparql};

/// How long a revision must stand before it is read. Every revert measured on these pages came
/// within 48 hours of the edit it undid.
const SETTLED: Duration = Duration::hours(48);
/// How long on a day a matchday starts, when lineups are set: 107 of the 111 measured reverts came
/// within 24 hours.
const SETTLED_ON_MATCHDAY: Duration = Duration::hours(24);
/// Players a squad page lists as with the club. A page outside this range stops the import.
const SQUAD_SIZE: RangeInclusive<usize> = 18..=45;
/// Titles or revisions per request, the most `api.php` takes from a client that is not a bot.
const BATCH: usize = 50;
/// Revisions looked at, newest first, for one that was not reverted.
const HISTORY: &str = "50";

#[derive(Debug, Default)]
pub struct Imported {
    pub saved: SavedSquads,
    /// Players the registry did not hold: from Wikidata, or from Italian Wikipedia when the page
    /// names them without a Wikidata item.
    pub players_created: usize,
    /// Players left out for having a Wikidata item with no Italian, English or language-independent
    /// label.
    pub players_unnamed: usize,
    /// Wikidata statements about new players dropped because every reference cites a provider.
    pub dropped: BTreeMap<Property, usize>,
}

#[derive(Debug)]
pub struct ImportedCalendar {
    pub saved: SavedCalendar,
    /// Fixtures whose two clubs' pages give different kickoffs, saved without one.
    pub kickoffs_disputed: usize,
}

/// A club's season page at the revision the import reads.
struct Page {
    club_id: Uuid,
    /// The club's own article, which keys the players the page names without a link.
    article: String,
    title: String,
    revision_id: i64,
    revised_on: Date,
}

#[derive(Deserialize)]
struct History {
    title: String,
    #[serde(default)]
    missing: bool,
    #[serde(default)]
    revisions: Vec<Revision>,
}

#[derive(Clone, Deserialize)]
struct Revision {
    revid: i64,
    #[serde(with = "time::serde::rfc3339")]
    timestamp: OffsetDateTime,
    tags: Vec<String>,
}

#[derive(Deserialize)]
struct Contents {
    #[serde(default)]
    revisions: Vec<Content>,
}

#[derive(Deserialize)]
struct Content {
    revid: i64,
    slots: Slots,
}

#[derive(Deserialize)]
struct Slots {
    main: Main,
}

#[derive(Deserialize)]
struct Main {
    content: String,
}

#[derive(Deserialize)]
struct Props {
    title: String,
    pageprops: Option<PageProps>,
}

#[derive(Deserialize)]
struct PageProps {
    wikibase_item: Option<String>,
}

/// What a linked name leads to.
enum Linked {
    Item(Qid),
    /// An article without a Wikidata item, or one not written yet, by its title.
    Article(String),
}

/// Imports the squads of Serie A `name` from each club's season page, at the newest revision that
/// has stood unreverted for 48 hours by `now`, or 24 hours on a day a matchday starts. The clubs are the season's in the registry, so the
/// Wikidata import of the season runs first. Every page must be found and list 18 to 45 players;
/// otherwise, or when any request fails, nothing is written.
pub async fn import_squads(
    db: &Db,
    sparql: &Sparql,
    wiki: &MediaWiki,
    name: SeasonName,
    now: OffsetDateTime,
) -> Result<Imported, Error> {
    let now = now.to_offset(UtcOffset::UTC);
    let (season_id, clubs) = entered_clubs(db, name).await?;
    let settled = settled(db, season_id, now).await?;
    let read = db.read_revisions(Source::Itwiki, season_id).await?;
    let pages = pages(sparql, wiki, name, &clubs, now, settled, &read).await?;
    let mut texts = texts(wiki, &pages).await?;
    let mut listed = Vec::with_capacity(pages.len());
    for page in pages {
        let text = text(&mut texts, &page)?;
        let rows = wikitext::squad(&text).map_err(|row| Error::Row {
            page: page.title.clone(),
            row,
        })?;
        if !SQUAD_SIZE.contains(&rows.len()) {
            return Err(Error::SquadSize {
                page: page.title,
                listed: rows.len(),
            });
        }
        listed.push((page, rows));
    }

    let titles = listed
        .iter()
        .flat_map(|(_, rows)| rows)
        .filter_map(|row| match &row.name {
            Name::Linked { title, .. } => Some(title.as_str()),
            Name::Unlinked(_) => None,
        })
        .collect();
    let linked = link_targets(wiki, &titles).await?;
    let mut itwiki = BTreeMap::new();
    let mut squads: Vec<(Page, Vec<Member>)> = listed
        .into_iter()
        .map(|(page, rows)| {
            let members = rows
                .into_iter()
                .map(|row| member(&page, row, &linked, &mut itwiki))
                .collect();
            (page, members)
        })
        .collect();

    let mut imported = Imported::default();
    let items: BTreeSet<&Qid> = linked
        .values()
        .filter_map(|linked| match linked {
            Linked::Item(qid) => Some(qid),
            Linked::Article(_) => None,
        })
        .collect();
    let ids: Vec<&str> = items.iter().map(|qid| qid.as_str()).collect();
    let mut named = db.known_players(Source::Wikidata, &ids).await?;
    let unknown: Vec<Qid> = items
        .into_iter()
        .filter(|qid| !named.contains(qid.as_str()))
        .cloned()
        .collect();
    let new = wikidata::players(sparql, &unknown, &mut imported.dropped).await?;
    named.extend(new.iter().map(|player| player.source_id.clone()));
    imported.players_unnamed = unknown.len() - new.len();
    for (_, members) in &mut squads {
        let mut seen = BTreeSet::new();
        members.retain(|member| {
            (member.player.source != Source::Wikidata || named.contains(&member.player.source_id))
                && seen.insert(member.player.clone())
        });
    }

    let keys: Vec<&str> = itwiki.keys().map(String::as_str).collect();
    let known = db.known_players(Source::Itwiki, &keys).await?.len();
    imported.players_created = new.len() + itwiki.len() - known;
    imported.saved = db
        .save_squads(&SquadImport {
            source: Source::Itwiki,
            season_id,
            seen_on: now.date(),
            players: vec![
                (Source::Wikidata, new),
                (Source::Itwiki, itwiki.into_values().collect()),
            ],
            squads: squads
                .into_iter()
                .map(|(page, members)| Squad {
                    club_id: page.club_id,
                    revision_id: page.revision_id,
                    revised_on: page.revised_on,
                    members,
                })
                .collect(),
        })
        .await?;
    Ok(imported)
}

/// Imports the Serie A calendar of `name` from each club's season page, at the revision the squad
/// import reads. Each page names the clubs its own way, so a club's name is the one its page gives
/// in every league match. Every page must list each matchday once and every match must be on both
/// clubs' pages, or nothing is written. A kickoff counts only when both pages give the same one,
/// and a matchday starts and ends with its first and last kickoff once all of them are known.
pub async fn import_calendar(
    db: &Db,
    sparql: &Sparql,
    wiki: &MediaWiki,
    name: SeasonName,
    now: OffsetDateTime,
) -> Result<ImportedCalendar, Error> {
    let now = now.to_offset(UtcOffset::UTC);
    let (season_id, clubs) = entered_clubs(db, name).await?;
    let settled = settled(db, season_id, now).await?;
    let read = db.read_revisions(Source::Itwiki, season_id).await?;
    let pages = pages(sparql, wiki, name, &clubs, now, settled, &read).await?;
    let mut texts = texts(wiki, &pages).await?;
    let mut listed = Vec::with_capacity(pages.len());
    for page in &pages {
        let played =
            wikitext::fixtures(&text(&mut texts, page)?).map_err(|block| Error::Match {
                page: page.title.clone(),
                block,
            })?;
        listed.push(played);
    }

    let names = own_names(&pages, &listed)?;
    let (fixtures, kickoffs_disputed) = pair(&pages, &listed, &names)?;
    let saved = db
        .save_calendar(&CalendarImport {
            source: Source::Itwiki,
            season_id,
            matchdays: matchdays(&fixtures),
            fixtures,
        })
        .await?;
    Ok(ImportedCalendar {
        saved,
        kickoffs_disputed,
    })
}

/// Each page's index by the name it gives its own club, which no other page may give its club.
fn own_names(pages: &[Page], listed: &[Vec<Played>]) -> Result<BTreeMap<String, usize>, Error> {
    let mut names = BTreeMap::new();
    for (at, (page, played)) in pages.iter().zip(listed).enumerate() {
        let own = own_name(played).ok_or_else(|| Error::NoOwnName {
            page: page.title.clone(),
        })?;
        if let Some(first) = names.insert(own.to_owned(), at) {
            return Err(Error::SameName {
                name: own.to_owned(),
                first: pages[first].title.clone(),
                second: page.title.clone(),
            });
        }
    }
    Ok(names)
}

/// The league matches, each as both clubs' pages list it, and how many of them the two pages give
/// different kickoffs. Every page must list each matchday once.
fn pair(
    pages: &[Page],
    listed: &[Vec<Played>],
    names: &BTreeMap<String, usize>,
) -> Result<(Vec<Fixture>, usize), Error> {
    let rounds = i16::try_from(2 * (pages.len() - 1))
        .map_err(|_| Error::Malformed(format!("{} clubs in one season", pages.len())))?;
    let mut matches: BTreeMap<(i16, usize, usize), Vec<Option<OffsetDateTime>>> = BTreeMap::new();
    for (page, played) in pages.iter().zip(listed) {
        // European league phases are numbered too, but never pair two clubs of one country.
        let league: Vec<(&Played, usize, usize)> = played
            .iter()
            .filter_map(|played| {
                Some((played, *names.get(&played.home)?, *names.get(&played.away)?))
            })
            .collect();
        let mut matchdays: Vec<i16> = league.iter().map(|(played, ..)| played.matchday).collect();
        matchdays.sort_unstable();
        if !matchdays.iter().copied().eq(1..=rounds) {
            return Err(Error::Matchdays {
                page: page.title.clone(),
                listed: matchdays,
                rounds,
            });
        }
        for (played, home, away) in league {
            matches
                .entry((played.matchday, home, away))
                .or_default()
                .push(played.kickoff);
        }
    }

    let mut disputed = 0;
    let mut fixtures = Vec::with_capacity(matches.len());
    for ((matchday, home, away), kickoffs) in matches {
        let kicks_off_at = match kickoffs[..] {
            [Some(one), Some(other)] if one == other => Some(one),
            [Some(_), Some(_)] => {
                disputed += 1;
                None
            }
            [_, _] => None,
            _ => {
                return Err(Error::Unpaired {
                    matchday,
                    home: pages[home].title.clone(),
                    away: pages[away].title.clone(),
                });
            }
        };
        fixtures.push(Fixture {
            matchday,
            home_club_id: pages[home].club_id,
            away_club_id: pages[away].club_id,
            kicks_off_at,
            home_revision_id: pages[home].revision_id,
            away_revision_id: pages[away].revision_id,
        });
    }
    Ok((fixtures, disputed))
}

/// Each matchday the fixtures fall on, from its first to its last kickoff once all are known.
fn matchdays(fixtures: &[Fixture]) -> Vec<Matchday> {
    let numbers: BTreeSet<i16> = fixtures.iter().map(|fixture| fixture.matchday).collect();
    numbers
        .into_iter()
        .map(|number| {
            let kickoffs: Option<Vec<OffsetDateTime>> = fixtures
                .iter()
                .filter(|fixture| fixture.matchday == number)
                .map(|fixture| fixture.kicks_off_at)
                .collect();
            let kickoffs = kickoffs.unwrap_or_default();
            Matchday {
                number,
                starts_at: kickoffs.iter().min().copied(),
                ends_at: kickoffs.iter().max().copied(),
            }
        })
        .collect()
}

/// The name a page gives its own club: the one in every league match it lists.
fn own_name(played: &[Played]) -> Option<&str> {
    let first = played.first()?;
    let mut own = [first.home.as_str(), first.away.as_str()]
        .into_iter()
        .filter(|name| {
            played
                .iter()
                .all(|played| played.home == *name || played.away == *name)
        });
    let name = own.next()?;
    own.all(|other| other == name).then_some(name)
}

/// How long a revision must have stood by `now`: less on a day, in Italy, that a matchday of the
/// season starts, so squad changes reach the lineups set that day.
async fn settled(db: &Db, season_id: Uuid, now: OffsetDateTime) -> Result<Duration, Error> {
    let today = now.to_offset(wikitext::italian_offset(now)).date();
    let matchday_today = db
        .season_matchdays(season_id)
        .await?
        .unwrap_or_default()
        .iter()
        .filter_map(|matchday| matchday.value.starts_at)
        .any(|starts| starts.to_offset(wikitext::italian_offset(starts)).date() == today);
    Ok(if matchday_today {
        SETTLED_ON_MATCHDAY
    } else {
        SETTLED
    })
}

/// The Wikidata import's Serie A season `name` and the clubs entered in it.
async fn entered_clubs(db: &Db, name: SeasonName) -> Result<(Uuid, Vec<Stored<Club>>), Error> {
    let wanted = name.to_string();
    let season = db
        .seasons()
        .await?
        .into_iter()
        .find_map(|(season, competition)| {
            (competition.source == Source::Wikidata
                && competition.value.source_id == SERIE_A
                && season.value.name == wanted)
                .then_some(season.id)
        });
    if let Some(season_id) = season
        && let Some(clubs) = db.season_clubs(season_id).await?
        && !clubs.is_empty()
    {
        return Ok((season_id, clubs));
    }
    Err(Error::NotImported(name))
}

/// Each club's season page, `<article> 2026-2027` for the club's article, at its newest revision
/// that is not reverted and had stood `settled` by `now`, or is no newer than the revision `read`
/// last time, whichever is newer. A window that widens again after a matchday then never steps a
/// page back to an older revision, unless the one read has since been reverted.
async fn pages(
    sparql: &Sparql,
    wiki: &MediaWiki,
    name: SeasonName,
    clubs: &[Stored<Club>],
    now: OffsetDateTime,
    settled: Duration,
    read: &BTreeMap<Uuid, i64>,
) -> Result<Vec<Page>, Error> {
    let before = now - settled;
    let qids = clubs
        .iter()
        .map(|club| Qid::new(&club.value.source_id))
        .collect::<Result<Vec<_>, _>>()?;
    let articles = wikidata::itwiki_articles(sparql, &qids).await?;
    let start = format!(
        "{}T{:02}:{:02}:{:02}Z",
        before.date(),
        before.hour(),
        before.minute(),
        before.second()
    );
    let mut pages = Vec::with_capacity(clubs.len());
    for (club, qid) in clubs.iter().zip(qids) {
        let article = articles.get(&qid).ok_or(Error::NoArticle(qid))?;
        let title = format!("{article} {}-{}", name.start_year(), name.start_year() + 1);
        let page = history(wiki, &title, ("rvstart", &start)).await?;
        let mut revision = unreverted(&page);
        // A revision the registry read stays settled, and so does every one before it, so a window
        // that widens again never steps the page back.
        if let Some(&last_read) = read.get(&club.id)
            && revision
                .as_ref()
                .is_none_or(|settled| settled.revid < last_read)
        {
            let since_read = history(wiki, &title, ("rvstartid", &last_read.to_string())).await?;
            if let Some(newer) = unreverted(&since_read)
                && revision
                    .as_ref()
                    .is_none_or(|settled| settled.revid < newer.revid)
            {
                revision = Some(newer);
            }
        }
        let revision = revision.ok_or_else(|| Error::Unsettled {
            page: page.title.clone(),
            hours: settled.whole_hours(),
        })?;
        pages.push(Page {
            club_id: club.id,
            article: article.clone(),
            revision_id: revision.revid,
            revised_on: revision.timestamp.date(),
            title: page.title,
        });
    }
    Ok(pages)
}

/// Each page's wikitext at its revision, by revision id.
async fn texts(wiki: &MediaWiki, pages: &[Page]) -> Result<BTreeMap<i64, String>, Error> {
    let mut texts = BTreeMap::new();
    for batch in pages.chunks(BATCH) {
        let ids = batch
            .iter()
            .map(|page| page.revision_id.to_string())
            .collect::<Vec<_>>()
            .join("|");
        let query = wiki
            .query::<Contents>(&[
                ("prop", "revisions"),
                ("revids", &ids),
                ("rvprop", "ids|content"),
                ("rvslots", "main"),
            ])
            .await?;
        texts.extend(
            query
                .pages
                .into_iter()
                .flat_map(|page| page.revisions)
                .map(|revision| (revision.revid, revision.slots.main.content)),
        );
    }
    Ok(texts)
}

/// `title`'s history, newest first, from the revision or the time `from` names.
async fn history(wiki: &MediaWiki, title: &str, from: (&str, &str)) -> Result<History, Error> {
    let query = wiki
        .query::<History>(&[
            ("prop", "revisions"),
            ("titles", title),
            ("redirects", "1"),
            ("rvprop", "ids|timestamp|tags"),
            ("rvlimit", HISTORY),
            from,
        ])
        .await?;
    query
        .pages
        .into_iter()
        .find(|page| !page.missing)
        .ok_or_else(|| Error::NoPage(title.to_owned()))
}

/// The newest revision of `history` not reverted.
fn unreverted(history: &History) -> Option<Revision> {
    history
        .revisions
        .iter()
        .find(|revision| !revision.tags.iter().any(|tag| tag == "mw-reverted"))
        .cloned()
}

/// The wikitext of `page` at its revision, taken out of `texts`.
fn text(texts: &mut BTreeMap<i64, String>, page: &Page) -> Result<String, Error> {
    texts.remove(&page.revision_id).ok_or_else(|| {
        Error::Malformed(format!(
            "no wikitext for revision {} of {:?}",
            page.revision_id, page.title
        ))
    })
}

/// What each of `titles` leads to once redirects are followed.
async fn link_targets(
    wiki: &MediaWiki,
    titles: &BTreeSet<&str>,
) -> Result<BTreeMap<String, Linked>, Error> {
    let titles: Vec<&str> = titles.iter().copied().collect();
    let mut linked = BTreeMap::new();
    for batch in titles.chunks(BATCH) {
        let query = wiki
            .query::<Props>(&[
                ("prop", "pageprops"),
                ("ppprop", "wikibase_item"),
                ("redirects", "1"),
                ("titles", &batch.join("|")),
            ])
            .await?;
        for &title in batch {
            let target = query.target(title);
            let item = query
                .pages
                .iter()
                .find(|page| page.title == target)
                .and_then(|page| page.pageprops.as_ref()?.wikibase_item.as_deref());
            let leads_to = match item {
                Some(item) => Linked::Item(Qid::new(item)?),
                None => Linked::Article(target.to_owned()),
            };
            linked.insert(title.to_owned(), leads_to);
        }
    }
    Ok(linked)
}

/// The membership `row` on `page` describes. A player without a Wikidata item is keyed by the
/// article the row links to, or by the club's article and the name, and added to `itwiki`.
fn member(
    page: &Page,
    row: Listed,
    linked: &BTreeMap<String, Linked>,
    itwiki: &mut BTreeMap<String, Player>,
) -> Member {
    let mut itwiki_player = |source_id: String, name: String| {
        itwiki.entry(source_id.clone()).or_insert_with(|| Player {
            source_id: source_id.clone(),
            name,
            date_of_birth: None,
            position: None,
        });
        PlayerKey {
            source: Source::Itwiki,
            source_id,
        }
    };
    let player = match row.name {
        Name::Linked { title, text } => match &linked[title.as_str()] {
            Linked::Item(qid) => PlayerKey {
                source: Source::Wikidata,
                source_id: qid.to_string(),
            },
            Linked::Article(article) => itwiki_player(article.clone(), text),
        },
        Name::Unlinked(name) => itwiki_player(format!("{}#{name}", page.article), name),
    };
    Member {
        player,
        role: row.role,
        shirt_number: row.shirt_number,
    }
}
