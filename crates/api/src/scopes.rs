/// A permission an application can ask a user for, worded for the consent screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scope {
    pub name: &'static str,
    pub description: &'static str,
}

/// Every scope Fantasma grants. Adding one is an API change: clients and the consent screen see it.
pub const CATALOG: &[Scope] = &[
    Scope {
        name: "openid",
        description: "Know who you are",
    },
    Scope {
        name: "email",
        description: "See your email address",
    },
    Scope {
        name: "offline_access",
        description: "Stay connected when you are not using it",
    },
    Scope {
        name: "leagues:read",
        description: "See your leagues, teams and lineups",
    },
    Scope {
        name: "leagues:write",
        description: "Create and change your leagues, teams and lineups",
    },
    Scope {
        name: "fantavoti:write",
        description: "Publish fantavoti as you, and see what you published and which formulas leagues need",
    },
];

pub fn names() -> impl Iterator<Item = &'static str> {
    CATALOG.iter().map(|scope| scope.name)
}

pub fn find(name: &str) -> Option<&'static Scope> {
    CATALOG.iter().find(|scope| scope.name == name)
}

/// Parses a space-separated scope parameter into catalog names, deduplicated in request order.
/// `None` when any scope is unknown.
pub fn parse(requested: Option<&str>) -> Option<Vec<&'static str>> {
    let mut granted = Vec::new();
    for name in requested.unwrap_or_default().split_ascii_whitespace() {
        let scope = find(name)?;
        if !granted.contains(&scope.name) {
            granted.push(scope.name);
        }
    }
    Some(granted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_known_scopes_once() {
        assert_eq!(parse(None), Some(vec![]));
        assert_eq!(
            parse(Some("openid  leagues:read openid")),
            Some(vec!["openid", "leagues:read"])
        );
        assert_eq!(parse(Some("openid admin")), None);
    }

    #[test]
    fn every_scope_is_described_once() {
        for scope in CATALOG {
            assert!(!scope.description.is_empty(), "{}", scope.name);
            assert_eq!(names().filter(|name| *name == scope.name).count(), 1);
        }
        assert_eq!(
            find("fantavoti:write").map(|scope| scope.name),
            Some("fantavoti:write")
        );
    }
}
