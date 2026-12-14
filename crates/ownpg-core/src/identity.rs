use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalKind {
    Local,
    OsUser,
    TokenSubject,
    Bearer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub name: String,
    pub kind: PrincipalKind,
    pub scopes: Option<Vec<String>>,
}

impl Principal {
    #[must_use]
    pub fn local(os_user: Option<&str>) -> Self {
        match os_user {
            Some(user) if !user.is_empty() => Self {
                name: user.to_owned(),
                kind: PrincipalKind::OsUser,
                scopes: None,
            },
            _ => Self {
                name: "local".to_owned(),
                kind: PrincipalKind::Local,
                scopes: None,
            },
        }
    }

    #[must_use]
    pub fn from_token(name: String, kind: PrincipalKind, scopes: Vec<String>) -> Self {
        Self {
            name,
            kind,
            scopes: Some(scopes),
        }
    }

    #[must_use]
    pub fn allows(&self, scope: &str) -> bool {
        scope_allowed(self.scopes.as_deref(), scope)
    }
}

pub(crate) fn scope_allowed(scopes: Option<&[String]>, scope: &str) -> bool {
    scopes.is_none_or(|held| held.iter().any(|granted| granted == scope))
}
