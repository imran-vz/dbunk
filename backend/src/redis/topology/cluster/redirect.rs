//! Redis redirects are hints, never authority to open a new socket. Only
//! top-level server errors from an expected key slot qualify for one retry.
use super::{Endpoint, Routes};
use redis::{ErrorKind, RedisError};

pub(crate) struct Redirect {
    pub(crate) slot: u16,
    pub(crate) asking: bool,
    address: Endpoint,
}

impl Redirect {
    pub(crate) fn parse(error: &RedisError, expected: u16) -> Option<Self> {
        let (target, slot) = error.redirect_node()?;
        if slot != expected
            || usize::from(slot) >= super::SLOTS
            || error.detail()?.split_ascii_whitespace().count() != 2
        {
            return None;
        }
        // Redis can return IPv6 without brackets. The final colon always
        // separates the mandatory port, including on a v6 address.
        let (host, port) = target.rsplit_once(':')?;
        let host = host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(host);
        let address = Endpoint::new(host, port.parse().ok()?).ok()?;
        Some(Self {
            slot,
            address,
            asking: error.kind() == ErrorKind::Ask,
        })
    }

    pub(crate) fn target(&self, routes: &Routes) -> Option<usize> {
        let target = routes
            .primaries
            .iter()
            .position(|p| p.endpoint == self.address)?;
        if self.asking == (target == routes.owner(self.slot)) {
            return None;
        }
        Some(target)
    }
}

impl Routes {
    /// Refresh ownership in place when the authenticated sockets still
    /// represent exactly this set of nodes. Keep the old socket ordering.
    pub(crate) fn remap(&mut self, update: &Self) -> bool {
        if self.count() != update.count() {
            return false;
        }
        let Some(indices): Option<Vec<_>> = update
            .primaries
            .iter()
            .map(|p| self.primaries.iter().position(|known| known == p))
            .collect()
        else {
            return false;
        };
        for (slot, owner) in self.owners.iter_mut().zip(update.owners.iter()) {
            *slot = indices[usize::from(*owner)] as u8;
        }
        true
    }

    pub(crate) fn owner_changed(&self, next: &Self, slot: u16) -> bool {
        self.primaries[self.owner(slot)].id != next.primaries[next.owner(slot)].id
    }

    pub(crate) fn snapshot(&self, node: usize, reply: &redis::Value) -> Result<Self, String> {
        Self::parse(reply, &self.primaries[node].endpoint.host)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn connection_failures_and_ambiguous_errors_never_trigger_a_retry() {
        for kind in [
            ErrorKind::IoError,
            ErrorKind::ReadOnly,
            ErrorKind::TryAgain,
            ErrorKind::ClusterDown,
            ErrorKind::ResponseError,
        ] {
            let error = RedisError::from((kind, "write failed", "123 host:6379".to_owned()));
            assert!(Redirect::parse(&error, 123).is_none());
        }
    }

    #[test]
    fn accepts_only_a_redirect_for_this_slot_and_a_complete_endpoint() {
        let redirect = |detail: &str| {
            Redirect::parse(
                &RedisError::from((ErrorKind::Moved, "MOVED", detail.into())),
                517,
            )
        };
        assert!(redirect("517 [::1]:7000").is_some());
        assert!(redirect("517 ::1:7000").is_some());
        for invalid in [
            "518 host:7000",
            "517 host",
            "517 host:0",
            "517 :7000",
            "517 host:7000 hidden",
            "517 redis://host:7000",
        ] {
            assert!(redirect(invalid).is_none(), "{invalid}");
        }
    }
}
