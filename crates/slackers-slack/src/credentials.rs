use std::fmt;

/// What signs a [`Session`](crate::Session) in: a Workspace's `xoxc-` token and the session's cookies.
///
/// They grant full access as the user, so [`Debug`] doesn't show them, and nothing in this crate logs them.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    token: String,
    d: String,
    d_s: Option<String>,
    /// The `Cookie` header value.
    cookies: String,
}

impl Credentials {
    /// Credentials from a Workspace's `token` and the session's `d` cookie, plus its `d-s` cookie when there is
    /// one. Cookie values are used as the browser stores them, still percent-encoded.
    pub fn new(token: String, d: &str, d_s: Option<&str>) -> Self {
        let cookies = match d_s {
            Some(d_s) => format!("d={d}; d-s={d_s}"),
            None => format!("d={d}"),
        };
        Self {
            token,
            d: d.to_owned(),
            d_s: d_s.map(str::to_owned),
            cookies,
        }
    }

    /// The Workspace's `xoxc-` token. Never log it.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// The session's `d` cookie. Never log it.
    pub fn d_cookie(&self) -> &str {
        &self.d
    }

    /// The session's `d-s` cookie, when present. Never log it.
    pub fn d_s_cookie(&self) -> Option<&str> {
        self.d_s.as_deref()
    }

    pub(crate) fn cookies(&self) -> &str {
        &self.cookies
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Credentials { .. }")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_hides_secrets() {
        let credentials = Credentials::new("xoxc-secret".into(), "xoxd-secret", Some("ds"));
        assert_eq!(format!("{credentials:?}"), "Credentials { .. }");
        assert_eq!(credentials.token(), "xoxc-secret");
        assert_eq!(credentials.d_cookie(), "xoxd-secret");
        assert_eq!(credentials.d_s_cookie(), Some("ds"));
        assert_eq!(credentials.cookies(), "d=xoxd-secret; d-s=ds");
    }
}
