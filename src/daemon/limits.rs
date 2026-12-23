//! What each user may do, and who goes first.

use super::*;

impl Daemon {
    /// The limits of a user, worked out once: groups are not looked at again
    /// until we restart.
    pub(super) fn limits_of(&self, inner: &mut Inner, uid: u32, user: &str) -> policy::Limits {
        let limits = inner.limits.entry(uid).or_insert_with(|| {
            let groups = access::groups(user);
            self.config.limits.resolve(user, &groups)
        });
        limits.clone()
    }
}
