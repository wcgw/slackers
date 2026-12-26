//! macOS Keychain access. Pass the complete value as bytes to the Security framework.
//! The interactive `security` tool can truncate long Slack credentials.

use anyhow::{Context as _, Result};
use security_framework::passwords::{
    PasswordOptions, delete_generic_password, generic_password, set_generic_password,
};
use security_framework_sys::base::errSecItemNotFound;

use super::Secret;

const SERVICE: &str = "slackers";

pub(super) fn read(secret: Secret<'_>) -> Result<Option<String>> {
    let options = PasswordOptions::new_generic_password(SERVICE, &account(secret));
    match generic_password(options) {
        Ok(bytes) => Ok(Some(
            String::from_utf8(bytes).context("a stored secret isn't UTF-8")?,
        )),
        Err(error) if error.code() == errSecItemNotFound => Ok(None),
        Err(error) => Err(error).context("couldn't read from the Keychain"),
    }
}

pub(super) fn write(secret: Secret<'_>, value: &str) -> Result<()> {
    set_generic_password(SERVICE, &account(secret), value.as_bytes())
        .context("couldn't save to the Keychain")
}

pub(super) fn delete(secret: Secret<'_>) -> Result<()> {
    match delete_generic_password(SERVICE, &account(secret)) {
        Ok(()) => Ok(()),
        Err(error) if error.code() == errSecItemNotFound => Ok(()),
        Err(error) => Err(error).context("couldn't delete from the Keychain"),
    }
}

// Keep the account names used by earlier versions, including the legacy shared cookies.
fn account(secret: Secret<'_>) -> String {
    match secret {
        Secret::Token(workspace) => format!("token:{workspace}"),
        Secret::WorkspaceDCookie(workspace) => format!("d-cookie:{workspace}"),
        Secret::WorkspaceDsCookie(workspace) => format!("d-s-cookie:{workspace}"),
        Secret::SharedDCookie => "d-cookie".to_owned(),
        Secret::SharedDsCookie => "d-s-cookie".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;
    use crate::credentials::{self, Loaded};
    use slackers_slack::Credentials;

    #[test]
    fn keeps_existing_keychain_names() {
        assert_eq!(SERVICE, "slackers");
        assert_eq!(account(Secret::Token("cncf")), "token:cncf");
        assert_eq!(account(Secret::WorkspaceDCookie("cncf")), "d-cookie:cncf");
        assert_eq!(
            account(Secret::WorkspaceDsCookie("cncf")),
            "d-s-cookie:cncf"
        );
        assert_eq!(account(Secret::SharedDCookie), "d-cookie");
        assert_eq!(account(Secret::SharedDsCookie), "d-s-cookie");
    }

    #[test]
    #[ignore = "writes temporary credentials to the macOS Keychain"]
    fn long_credentials_round_trip_through_keychain() -> Result<()> {
        struct TestWorkspace(String);
        impl Drop for TestWorkspace {
            fn drop(&mut self) {
                let _ = credentials::delete(&self.0);
            }
        }

        let nonce = SystemTime::UNIX_EPOCH.elapsed()?.as_nanos();
        let label = format!("slackers-test-{}-{nonce}", std::process::id());
        assert_eq!(credentials::load(&label)?, Loaded::Missing);
        let workspace = TestWorkspace(label);
        let label = &workspace.0;

        let token = format!("xoxc-{}-end", "A".repeat(3000));
        let cookie = format!("xoxd-{}%3D", "a%2B".repeat(800));
        for credentials in [
            Credentials::new(token.clone(), &cookie, Some("1700000000")),
            Credentials::new(format!("{token}-updated"), &format!("{cookie}%3D"), None),
        ] {
            credentials::save(label, &credentials)?;
            assert_eq!(
                credentials::load(label)?,
                Loaded::Found {
                    credentials,
                    own_session: true
                }
            );
        }

        credentials::delete(label)?;
        assert_eq!(credentials::load(label)?, Loaded::Missing);
        assert!(read(Secret::WorkspaceDCookie(label))?.is_none());
        Ok(())
    }
}
