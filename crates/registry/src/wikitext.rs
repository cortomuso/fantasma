//! The squad rows and the fixtures of an Italian Wikipedia club-season page.

use fantasma_store::Position;
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset};

/// The role codes rows use: the Italian initials, and the English ones some pages use instead.
#[rustfmt::skip]
const ROLES: &[(&str, Position)] = &[
    ("P", Position::Goalkeeper), ("D", Position::Defender),
    ("C", Position::Midfielder), ("A", Position::Forward),
    ("GK", Position::Goalkeeper), ("DF", Position::Defender),
    ("MF", Position::Midfielder), ("FW", Position::Forward),
];

/// A player a squad lists as with the club.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Listed {
    pub shirt_number: Option<i16>,
    pub role: Position,
    pub name: Name,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Name {
    /// A link to an article, which may not exist yet, and the text it shows.
    Linked {
        title: String,
        text: String,
    },
    Unlinked(String),
}

/// The players `page`'s `{{Calciatore in rosa}}` rows list as with the club. A row whose name is
/// in italics lists a player who left during the season, and is left out. Fails with the first
/// row that has no name or a role outside the table.
pub(crate) fn squad(page: &str) -> Result<Vec<Listed>, String> {
    let page = without_comments(page);
    let mut listed = Vec::new();
    for row in templates(&page, "calciatore in rosa") {
        let param = |name: &str| {
            row.params
                .iter()
                .find(|(key, _)| *key == name)
                .map(|&(_, value)| strip(value))
        };
        let refuse = || row.text.to_owned();
        let nome = param("nome").ok_or_else(refuse)?;
        if italic(&nome) {
            continue;
        }
        let role = param("ruolo")
            .and_then(|code| {
                ROLES
                    .iter()
                    .find(|(known, _)| known.eq_ignore_ascii_case(code.trim()))
                    .map(|&(_, role)| role)
            })
            .ok_or_else(refuse)?;
        listed.push(Listed {
            shirt_number: param("n")
                .and_then(|n| words(&n).parse().ok())
                .filter(|n| (1..=99).contains(n)),
            role,
            name: name(&nome).ok_or_else(refuse)?,
        });
    }
    Ok(listed)
}

struct Row<'a> {
    text: &'a str,
    /// Named parameters, trimmed.
    params: Vec<(&'a str, &'a str)>,
}

/// Every use of the template `wanted`, by its name in lower case.
fn templates<'a>(page: &'a str, wanted: &str) -> Vec<Row<'a>> {
    let mut rows = Vec::new();
    let mut at = 0;
    while let Some(offset) = page[at..].find("{{") {
        let start = at + offset;
        let (parts, end) = template(page, start + 2);
        let name = parts[0].trim().replace('_', " ");
        if name.eq_ignore_ascii_case(wanted) {
            let params = parts[1..]
                .iter()
                .filter_map(|part| {
                    let (key, value) = part.split_once('=')?;
                    (!key.contains(['[', '{', '<'])).then(|| (key.trim(), value.trim()))
                })
                .collect();
            rows.push(Row {
                text: &page[start..end],
                params,
            });
            at = end;
        } else {
            at = start + 2;
        }
    }
    rows
}

/// The `|`-separated parts of the template whose name starts at `start`, through its closing
/// `}}`, and the offset past that; an unclosed template runs to the end of `page`. Pipes inside
/// nested templates, links and refs separate nothing.
fn template(page: &str, start: usize) -> (Vec<&str>, usize) {
    let bytes = page.as_bytes();
    let (mut parts, mut depth, mut from, mut at) = (Vec::new(), 0_usize, start, start);
    while at < bytes.len() {
        if let Some(end) = past_ref(bytes, at) {
            at = end;
            continue;
        }
        match &bytes[at..bytes.len().min(at + 2)] {
            b"}}" if depth == 0 => {
                parts.push(&page[from..at]);
                return (parts, at + 2);
            }
            b"{{" | b"[[" => {
                depth += 1;
                at += 2;
            }
            b"}}" | b"]]" => {
                depth = depth.saturating_sub(1);
                at += 2;
            }
            [b'|', ..] if depth == 0 => {
                parts.push(&page[from..at]);
                from = at + 1;
                at += 1;
            }
            _ => at += 1,
        }
    }
    parts.push(&page[from..]);
    (parts, bytes.len())
}

/// The offset past the `<ref>` that opens at `at`, closing tag included, if one does.
fn past_ref(bytes: &[u8], at: usize) -> Option<usize> {
    let tag = bytes.get(at..at + 5)?;
    if !tag[..4].eq_ignore_ascii_case(b"<ref") || !matches!(tag[4], b'>' | b'/' | b' ' | b'\t') {
        return None;
    }
    let open_end = at + bytes[at..].iter().position(|&b| b == b'>')?;
    if bytes[open_end - 1] == b'/' {
        return Some(open_end + 1);
    }
    let close = bytes[open_end..]
        .windows(6)
        .position(|window| window.eq_ignore_ascii_case(b"</ref>"))
        .map_or(bytes.len(), |offset| open_end + offset + 6);
    Some(close)
}

fn without_comments(page: &str) -> String {
    let mut kept = String::with_capacity(page.len());
    let mut rest = page;
    while let Some(start) = rest.find("<!--") {
        kept.push_str(&rest[..start]);
        rest = rest[start..]
            .find("-->")
            .map_or("", |end| &rest[start + end + 3..]);
    }
    kept.push_str(rest);
    kept
}

/// `value` without its refs and templates.
fn strip(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut kept = String::with_capacity(value.len());
    let (mut from, mut at) = (0, 0);
    while at < bytes.len() {
        let skip = past_ref(bytes, at).or_else(|| {
            bytes[at..]
                .starts_with(b"{{")
                .then(|| template(value, at + 2).1)
        });
        if let Some(end) = skip {
            kept.push_str(&value[from..at]);
            from = end;
            at = end;
        } else {
            at += 1;
        }
    }
    kept.push_str(&value[from..]);
    kept
}

/// The Italian month names `Giornomese` uses.
const MONTHS: [(&str, Month); 12] = [
    ("gennaio", Month::January),
    ("febbraio", Month::February),
    ("marzo", Month::March),
    ("aprile", Month::April),
    ("maggio", Month::May),
    ("giugno", Month::June),
    ("luglio", Month::July),
    ("agosto", Month::August),
    ("settembre", Month::September),
    ("ottobre", Month::October),
    ("novembre", Month::November),
    ("dicembre", Month::December),
];

/// A league match a club-season page lists, by the names the page gives the two clubs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Played {
    pub matchday: i16,
    pub home: String,
    pub away: String,
    /// Set only when the page gives both the day and the time: pages fill unannounced kickoffs
    /// with a month, a weekend or `--:--`.
    pub kickoff: Option<OffsetDateTime>,
}

/// The matches `page`'s `{{Incontro di club}}` blocks list for a numbered round, `Nª giornata`.
/// Cup ties are named after their round and are left out; league-phase European matches are
/// numbered too, and the caller tells them apart by the clubs. Results and scorers are never
/// read. Fails with the first numbered block that does not name both clubs.
pub(crate) fn fixtures(page: &str) -> Result<Vec<Played>, String> {
    let page = without_comments(page);
    let mut played = Vec::new();
    for block in templates(&page, "incontro di club") {
        let param = |wanted: &str| {
            block
                .params
                .iter()
                .find(|(key, _)| *key == wanted)
                .map(|&(_, value)| strip(value))
        };
        let Some(matchday) = param("Turno").and_then(|turno| round(&turno)) else {
            continue;
        };
        let refuse = || block.text.to_owned();
        let club = |key: &str| {
            param(key)
                .and_then(|value| name(&value))
                .map(|name| match name {
                    Name::Linked { text, .. } | Name::Unlinked(text) => text,
                })
                .ok_or_else(refuse)
        };
        let day = param("Giornomese")
            .zip(param("Anno"))
            .and_then(|(day, year)| date(&day, &year));
        let time = param("Ora").and_then(|ora| time(&ora));
        played.push(Played {
            matchday,
            home: club("Squadra 1")?,
            away: club("Squadra 2")?,
            kickoff: day.zip(time).map(|(day, time)| italian(day, time)),
        });
    }
    Ok(played)
}

/// `n` from `Nª giornata`.
fn round(turno: &str) -> Option<i16> {
    let number = words(turno).strip_suffix("ª giornata")?.parse().ok()?;
    (number > 0).then_some(number)
}

/// The day `Giornomese` and `Anno` give, as `5 settembre` or `1º novembre`. A month alone or a
/// range of days is no day.
fn date(giornomese: &str, anno: &str) -> Option<Date> {
    let giornomese = words(giornomese);
    let (day, month) = giornomese.split_once(' ')?;
    let day: u8 = day.trim_end_matches(['º', '°']).parse().ok()?;
    let month = MONTHS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(month))?
        .1;
    Date::from_calendar_date(words(anno).parse().ok()?, month, day).ok()
}

/// The first `hh:mm` in `Ora`, whose zone the caller derives from the date.
fn time(ora: &str) -> Option<Time> {
    let bytes = ora.as_bytes();
    (0..bytes.len()).find_map(|at| {
        let digits = |range: std::ops::Range<usize>| {
            let field = bytes.get(range)?;
            field
                .iter()
                .all(u8::is_ascii_digit)
                .then(|| std::str::from_utf8(field).ok()?.parse::<u8>().ok())?
        };
        if at > 0 && bytes[at - 1].is_ascii_digit() || bytes.get(at + 2) != Some(&b':') {
            return None;
        }
        Time::from_hms(digits(at..at + 2)?, digits(at + 3..at + 5)?, 0).ok()
    })
}

/// `day` at `time` in Italy. Pages label the zone, but the rule is surer.
fn italian(day: Date, time: Time) -> OffsetDateTime {
    let local = PrimitiveDateTime::new(day, time);
    let as_summer = local.assume_offset(SUMMER);
    if italian_offset(as_summer) == SUMMER {
        as_summer
    } else {
        local.assume_offset(WINTER)
    }
}

const SUMMER: UtcOffset = match UtcOffset::from_hms(2, 0, 0) {
    Ok(offset) => offset,
    Err(_) => panic!("UTC+2"),
};
const WINTER: UtcOffset = match UtcOffset::from_hms(1, 0, 0) {
    Ok(offset) => offset,
    Err(_) => panic!("UTC+1"),
};

/// Italy's offset at `at`: summer time from the last Sunday of March to the last Sunday of
/// October, switching at 01:00 UTC.
pub(crate) fn italian_offset(at: OffsetDateTime) -> UtcOffset {
    let at = at.to_offset(UtcOffset::UTC);
    let switch = |month| {
        let last =
            Date::from_calendar_date(at.year(), month, 31).expect("March and October have 31 days");
        let back = last.weekday().number_days_from_sunday();
        PrimitiveDateTime::new(
            last - time::Duration::days(back.into()),
            Time::from_hms(1, 0, 0).expect("01:00"),
        )
        .assume_utc()
    };
    if at >= switch(Month::March) && at < switch(Month::October) {
        SUMMER
    } else {
        WINTER
    }
}

/// Whether `name` opens in italics: two quotes, or five for bold italics.
fn italic(name: &str) -> bool {
    let quotes = name
        .trim_start()
        .bytes()
        .take_while(|&b| b == b'\'')
        .count();
    matches!(quotes, 2 | 5)
}

fn name(nome: &str) -> Option<Name> {
    if let Some(start) = nome.find("[[").map(|at| at + 2)
        && let Some(end) = nome[start..].find("]]").map(|len| start + len)
    {
        let (target, text) = nome[start..end]
            .split_once('|')
            .unwrap_or((&nome[start..end], ""));
        let title = words(&target.split('#').next()?.replace('_', " "));
        let title = title.trim_start_matches(':').trim();
        if !title.is_empty() {
            let text = words(text);
            return Some(Name::Linked {
                text: if text.is_empty() {
                    title.to_owned()
                } else {
                    text
                },
                title: title.to_owned(),
            });
        }
    }
    let text = words(nome);
    (!text.is_empty()).then_some(Name::Unlinked(text))
}

/// `text` without its italic and bold quotes, its whitespace collapsed.
fn words(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("''") {
        plain.push_str(&rest[..at]);
        rest = rest[at..].trim_start_matches('\'');
    }
    plain.push_str(rest);
    plain.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linked(title: &str, text: &str) -> Name {
        Name::Linked {
            title: title.to_owned(),
            text: text.to_owned(),
        }
    }

    #[test]
    fn reads_the_rows_still_with_the_club() {
        let page = r"== Rosa ==
{{Calciatore in rosa/inizio}}
{{Calciatore in rosa|n=1|nazione=ESP|ruolo=P|nome=[[Josep Martínez]]}}
{{Calciatore in rosa|n=10|nazione=ARG|ruolo=A|nome=[[Lautaro Martínez]]|altro={{capitano}}}}
{{Calciatore in rosa|n=11|nazione=BRA|ruolo=C|nome=[[Luis Henrique (calciatore 2001)|Luis Henrique]]}}
{{Calciatore in rosa/medio}}{{Calciatore in rosa|n=53|nazione=ITA|ruolo=A|nome=Matteo Lavelli<ref>Aggregato dalla formazione Under-23 | Primavera.</ref>}}
{{calciatore in rosa|n=5 |ruolo=DF|nazione=AUT|nome=[[David Alaba]]<ref> Tesserato il 24 settembre 2026</ref><ref>{{cita web|url=https://www.udinese.it/|titolo=Alaba}}</ref>}}
{{Calciatore in rosa|n=''8''|nazione=ITA|nome=''[[Rolando Mandragora]]''<ref name=cessest>Ceduto durante la sessione estiva.</ref>|ruolo=C}}
{{Calciatore in rosa|n=|nazione=PRT|nome=''Dinis Rodrigues''<ref name=x/>|ruolo=A}}
<!-- {{Calciatore in rosa|n=99|ruolo=Q|nome=Commented Out}} -->
{{Calciatore in rosa|n=43|nazione=ESP|nome=[[david_de Gea#Carriera|]] (capitano)|ruolo=gk}}
{{Calciatore in rosa|n=100|nazione=ITA|nome=  Christian   '''Comotto''' |ruolo=MF}}
{{Calciatore in rosa|nazione=ITA|nome=[[:Pio Esposito]]|ruolo=FW}}
{{Calciatore in rosa/fine}}";
        let listed = |n, role, name| Listed {
            shirt_number: n,
            role,
            name,
        };
        assert_eq!(
            squad(page),
            Ok(vec![
                listed(
                    Some(1),
                    Position::Goalkeeper,
                    linked("Josep Martínez", "Josep Martínez")
                ),
                listed(
                    Some(10),
                    Position::Forward,
                    linked("Lautaro Martínez", "Lautaro Martínez")
                ),
                listed(
                    Some(11),
                    Position::Midfielder,
                    linked("Luis Henrique (calciatore 2001)", "Luis Henrique")
                ),
                listed(
                    Some(53),
                    Position::Forward,
                    Name::Unlinked("Matteo Lavelli".to_owned())
                ),
                listed(
                    Some(5),
                    Position::Defender,
                    linked("David Alaba", "David Alaba")
                ),
                listed(
                    Some(43),
                    Position::Goalkeeper,
                    linked("david de Gea", "david de Gea")
                ),
                listed(
                    None,
                    Position::Midfielder,
                    Name::Unlinked("Christian Comotto".to_owned())
                ),
                listed(
                    None,
                    Position::Forward,
                    linked("Pio Esposito", "Pio Esposito")
                ),
            ])
        );
    }

    #[test]
    fn refuses_a_row_without_a_name_or_a_known_role() {
        for row in [
            "{{Calciatore in rosa|n=1|ruolo=X|nome=[[Josep Martínez]]}}",
            "{{Calciatore in rosa|n=1|nome=[[Josep Martínez]]}}",
            "{{Calciatore in rosa|n=1|ruolo=P}}",
            "{{Calciatore in rosa|n=1|ruolo=P|nome=<ref>only a note</ref>}}",
        ] {
            assert_eq!(squad(&format!("== Rosa ==\n{row}\n")), Err(row.to_owned()));
        }
    }

    #[test]
    fn an_unclosed_row_or_ref_runs_to_the_end_of_the_page() {
        assert_eq!(
            squad("{{Calciatore in rosa|ruolo=P|nome=[[Josep Martínez]]"),
            Ok(vec![Listed {
                shirt_number: None,
                role: Position::Goalkeeper,
                name: linked("Josep Martínez", "Josep Martínez"),
            }])
        );
        assert_eq!(
            squad("{{Calciatore in rosa|ruolo=A|nome=Lavelli<ref>never closed}}|n=53}}"),
            Ok(vec![Listed {
                shirt_number: None,
                role: Position::Forward,
                name: Name::Unlinked("Lavelli".to_owned()),
            }])
        );
        assert_eq!(
            squad("<!-- {{Calciatore in rosa|ruolo=P|nome=X}}"),
            Ok(vec![])
        );
    }

    fn block(turno: &str, giornomese: &str, ora: &str) -> String {
        format!(
            "{{{{Incontro di club|Giornomese = {giornomese}|Anno = 2026|Ora = {ora}\n\
             |Turno = {turno}|Squadra 1 = [[Inter]]|Squadra 2 = Napoli|Punteggio 1 = 3}}}}"
        )
    }

    fn kickoff(giornomese: &str, ora: &str) -> Option<OffsetDateTime> {
        let played = fixtures(&block("3ª giornata", giornomese, ora)).expect("a match");
        assert_eq!(played.len(), 1);
        played[0].kickoff
    }

    fn utc(year: i32, month: Month, day: u8, hour: u8, minute: u8) -> OffsetDateTime {
        let date = Date::from_calendar_date(year, month, day).expect("a date");
        let time = Time::from_hms(hour, minute, 0).expect("a time");
        PrimitiveDateTime::new(date, time).assume_utc()
    }

    #[test]
    fn reads_numbered_rounds_and_the_clubs_they_name() {
        let page = [
            block("3ª giornata", "5 settembre", "18:00 [[CEST]]"),
            block("Ottavi di finale", "3 dicembre", "21:00 [[CET]]"),
            block("Spareggi - Andata", "3 dicembre", "21:00 [[CET]]"),
            "<!-- ".to_owned() + &block("4ª giornata", "1 ottobre", "") + " -->",
        ]
        .concat();
        assert_eq!(
            fixtures(&page),
            Ok(vec![Played {
                matchday: 3,
                home: "Inter".to_owned(),
                away: "Napoli".to_owned(),
                kickoff: Some(utc(2026, Month::September, 5, 16, 0)),
            }])
        );
        let nameless = "{{Incontro di club|Turno = 1ª giornata|Squadra 1 = Inter}}";
        assert_eq!(fixtures(nameless), Err(nameless.to_owned()));
    }

    #[test]
    fn a_kickoff_needs_both_the_day_and_the_time() {
        let at_six = Some(utc(2026, Month::November, 1, 17, 0));
        assert_eq!(kickoff("1º novembre", "18:00 [[CET]]"), at_six);
        assert_eq!(
            kickoff("1° novembre", "18:00 [[Central European Time|CET]]"),
            at_six
        );
        assert_eq!(kickoff("1 Novembre", "t 18:00 [[CET]]"), at_six);
        assert_eq!(
            kickoff(
                "1 novembre",
                "18:00 [[CET]]<ref>Inizialmente 20:45.</ref>{{efn|anticipata: 12:30}}"
            ),
            at_six
        );
        for (giornomese, ora) in [
            ("novembre", "18:00 [[CET]]"),
            ("1-2 novembre", "18:00 [[CET]]"),
            ("31 novembre", "18:00 [[CET]]"),
            ("", "18:00 [[CET]]"),
            ("1 novembre", "--:-- [[CET]]"),
            ("1 novembre", "[[CET]]"),
            ("1 novembre", "118:00"),
            ("1 novembre", "25:00"),
            ("1 novembre", ""),
        ] {
            assert_eq!(kickoff(giornomese, ora), None, "{giornomese:?} {ora:?}");
        }
    }

    #[test]
    fn italy_keeps_summer_time_from_the_last_sunday_of_march_to_the_last_of_october() {
        let local = |month, day, hour| {
            italian(
                Date::from_calendar_date(2027, month, day).expect("a date"),
                Time::from_hms(hour, 0, 0).expect("a time"),
            )
        };
        assert_eq!(
            local(Month::March, 28, 1),
            utc(2027, Month::March, 28, 0, 0)
        );
        assert_eq!(
            local(Month::March, 28, 15),
            utc(2027, Month::March, 28, 13, 0)
        );
        assert_eq!(
            local(Month::October, 30, 20),
            utc(2027, Month::October, 30, 18, 0)
        );
        assert_eq!(
            local(Month::October, 31, 15),
            utc(2027, Month::October, 31, 14, 0)
        );
        assert_eq!(
            local(Month::January, 6, 15),
            utc(2027, Month::January, 6, 14, 0)
        );
    }
}
