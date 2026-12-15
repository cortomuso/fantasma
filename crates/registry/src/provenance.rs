use url::Url;

/// A football data provider. Fantasma stores nothing that only providers support, so a statement
/// whose every reference cites one of these is dropped.
pub(crate) struct Provider {
    /// The provider's Wikidata item, as a reference cites it in "stated in" (P248).
    pub item: Option<&'static str>,
    /// Host labels of its sites, as a reference cites them in "reference URL" (P854).
    pub hosts: &'static [&'static str],
}

#[rustfmt::skip]
pub(crate) const PROVIDERS: &[Provider] = &[
    // Transfermarkt
    Provider { item: Some("Q2449070"), hosts: &["transfermarkt"] },
    // FBref, Stats Perform's Opta data
    Provider { item: Some("Q56239490"), hosts: &["fbref"] },
    // Soccerway
    Provider { item: Some("Q24192203"), hosts: &["soccerway"] },
    // Argentine Soccer Database
    Provider { item: Some("Q19368470"), hosts: &["bdfa"] },
    // worldfootball.net
    Provider { item: Some("Q20773699"), hosts: &["worldfootball", "weltfussball"] },
    // Sofascore
    Provider { item: None, hosts: &["sofascore"] },
    // FotMob
    Provider { item: Some("Q119659420"), hosts: &["fotmob"] },
    // kicker
    Provider { item: Some("Q62445094"), hosts: &["kicker"] },
    // ESPN and ESPN FC
    Provider { item: Some("Q3046137"), hosts: &["espn"] },
    Provider { item: Some("Q3046181"), hosts: &["espnfc"] },
    // WhoScored
    Provider { item: Some("Q123120532"), hosts: &["whoscored"] },
    // Flashscore
    Provider { item: Some("Q70835280"), hosts: &["flashscore"] },
    // FootballDatabase.eu
    Provider { item: Some("Q17589204"), hosts: &["footballdatabase"] },
    // National-Football-Teams.com
    Provider { item: Some("Q18693731"), hosts: &["national-football-teams"] },
    // BeSoccer
    Provider { item: Some("Q97386521"), hosts: &["besoccer"] },
    // PlaymakerStats and zerozero
    Provider { item: Some("Q10395044"), hosts: &["playmakerstats", "zerozero"] },
    // EU-Football.info
    Provider { item: Some("Q19428050"), hosts: &["eu-football"] },
    // Sportmonks, Opta and Stats Perform
    Provider { item: None, hosts: &["sportmonks", "optasports", "statsperform"] },
];

pub(crate) fn is_provider_item(item: &str) -> bool {
    PROVIDERS.iter().any(|provider| provider.item == Some(item))
}

/// Whether the URL's host, like `www.transfermarkt.it`, carries a provider's label.
pub(crate) fn is_provider_url(url: &str) -> bool {
    let Ok(url) = Url::parse(url) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    host.split('.').any(|label| {
        PROVIDERS
            .iter()
            .any(|provider| provider.hosts.contains(&label))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_sites_are_recognised_by_any_of_their_hosts() {
        for url in [
            "https://www.transfermarkt.it/",
            "https://www.transfermarkt.co.uk/",
            "https://int.soccerway.com/",
            "https://fbref.com/en/",
            "http://www.weltfussball.de/",
            "https://WWW.SOFASCORE.COM/",
            "https://www.espn.com/soccer/",
        ] {
            assert!(is_provider_url(url), "{url}");
        }
        for url in [
            "https://www.legaseriea.it/",
            "https://it.wikipedia.org/wiki/Serie_A",
            "https://as.com/",
            "https://www.gazzetta.it/transfermarkt",
            "not a url",
        ] {
            assert!(!is_provider_url(url), "{url}");
        }
        assert!(is_provider_item("Q2449070"));
        assert!(!is_provider_item("Q11920"));
    }
}
