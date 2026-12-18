//! The squad rows of an Italian Wikipedia club-season page.

use fantasma_store::Position;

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
    for row in rows(&page) {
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

fn rows(page: &str) -> Vec<Row<'_>> {
    let mut rows = Vec::new();
    let mut at = 0;
    while let Some(offset) = page[at..].find("{{") {
        let start = at + offset;
        let (parts, end) = template(page, start + 2);
        let name = parts[0].trim().replace('_', " ");
        if name.eq_ignore_ascii_case("calciatore in rosa") {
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
}
