//! Process-wide permission for the assistant's public Internet tools.

use anyhow::{ensure, Context, Result};
use std::sync::RwLock;
use tokio_util::sync::CancellationToken;

pub(crate) const OFF: &str = "Internet access is off. Turn it on in Settings.";

static ACCESS: Access = Access(RwLock::new(None));

struct Access(RwLock<Option<CancellationToken>>);

pub(crate) fn set(enabled: bool) {
    ACCESS.set(enabled);
}

pub(crate) fn permit() -> Result<CancellationToken> {
    ACCESS.permit()
}

pub(crate) fn check(permit: &CancellationToken) -> Result<()> {
    ensure!(!permit.is_cancelled(), OFF);
    Ok(())
}

impl Access {
    fn set(&self, enabled: bool) {
        let mut state = self.0.write().expect("Internet access state");
        if enabled {
            state.get_or_insert_with(CancellationToken::new);
        } else if let Some(permit) = state.take() {
            permit.cancel();
        }
    }

    fn permit(&self) -> Result<CancellationToken> {
        self.0
            .read()
            .expect("Internet access state")
            .clone()
            .context(OFF)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_revokes_active_work_and_reenabling_does_not_revive_it() {
        let access = Access(RwLock::new(None));
        assert!(access.permit().is_err());
        access.set(true);
        let old = access.permit().unwrap();
        access.set(true);
        assert!(!old.is_cancelled());
        access.set(false);
        assert!(old.is_cancelled());
        assert!(access.permit().is_err());
        access.set(true);
        assert!(!access.permit().unwrap().is_cancelled());
        assert!(old.is_cancelled());
    }
}
