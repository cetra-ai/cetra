//! Authentication building blocks: roles, tokens, passwords, rate limits, and web sessions.

pub(crate) mod cache;
pub(crate) mod device;
pub(crate) mod last_used;
pub(crate) mod limits;
pub(crate) mod oidc;
pub(crate) mod password;
pub(crate) mod principal;
pub(crate) mod reset;
pub(crate) mod roles;
pub(crate) mod secret;
pub(crate) mod session;

pub(crate) use limits::Limits;

/// A failure while minting a token or hashing a password.
///
/// The text is static. It does not include the password, the token, or the salt.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AuthError {
    /// The OS random source failed.
    #[error("random number generator failed")]
    Rng,
    /// argon2 rejected the parameters or the hash operation failed.
    #[error("password hash failed")]
    PasswordHash,
    /// The Cloud cell label was empty, longer than 63 chars, not `[a-z0-9]+`,
    /// or passed for a key kind (`scim`) that cannot carry a cell.
    #[error("invalid cloud cell label")]
    InvalidCell,
}

pub(crate) use roles::{
    OrgRole, ProjectOverride, org_role_str, parse_org_role, parse_project_override,
    project_override_str,
};
