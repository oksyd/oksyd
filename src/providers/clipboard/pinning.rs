use super::{ClipboardHistory, Entries, policy_retention, unix_timestamp};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UnpinRisk {
    RemoveSelf,
    Displace { id: u64, delete_copy: bool },
    RemoveSaved,
}

impl ClipboardHistory {
    pub fn toggle_pin(&self, id: u64) -> Option<bool> {
        let mut entries = self.write();
        let index = entries.items.iter().position(|item| item.id == id)?;
        Some(entries.toggle_pin(index, unix_timestamp()))
    }

    /// Recheck the exact loss under the write lock. A stale confirmation
    /// cannot pin an item again, or authorize removing a different item.
    pub(crate) fn try_toggle_pin(
        &self,
        id: u64,
        confirmed: Option<UnpinRisk>,
    ) -> Result<Option<bool>, UnpinRisk> {
        let mut entries = self.write();
        let Some(index) = entries.items.iter().position(|item| item.id == id) else {
            return Ok(None);
        };
        if confirmed.is_some() && !entries.items[index].pinned {
            return Ok(None);
        }
        let now = unix_timestamp();
        if let Some(risk) = entries.unpin_risk(index, now)
            && Some(risk) != confirmed
        {
            return Err(risk);
        }
        Ok(Some(entries.toggle_pin(index, now)))
    }
}

impl Entries {
    fn unpin_risk(&self, index: usize, now: u64) -> Option<UnpinRisk> {
        let target = &self.items[index];
        if !target.pinned {
            return None;
        }
        let mut unpinned = target.clone();
        unpinned.pinned = false;
        let delete_copy = target.can_save(self.policy) && !unpinned.can_save(self.policy);

        // Both passes use the same instant so an unrelated item already
        // due to expire never appears as a casualty of this unpin.
        let mut before = policy_retention(self.policy, now);
        let mut after = policy_retention(self.policy, now);
        for item in &self.items {
            let selected = item.id == target.id;
            let retained = after(if selected { &unpinned } else { item });
            if before(item) && !retained {
                return Some(if selected {
                    UnpinRisk::RemoveSelf
                } else {
                    UnpinRisk::Displace {
                        id: item.id,
                        delete_copy,
                    }
                });
            }
        }
        delete_copy.then_some(UnpinRisk::RemoveSaved)
    }

    fn toggle_pin(&mut self, index: usize, now: u64) -> bool {
        let item = &mut self.items[index];
        item.pinned.toggle();
        if self.policy.persistent && self.policy.pinned_only {
            item.archive_allowed = item.pinned;
        }
        let pinned = item.pinned;
        let fingerprint = item.fingerprint;
        self.prune(now);
        self.edited(fingerprint, Some(pinned));
        pinned
    }
}

#[cfg(test)]
mod tests {
    use super::{ClipboardHistory, UnpinRisk};
    use crate::providers::clipboard::{ClipboardPolicy, tests::capture_text};

    fn pinned_history() -> (ClipboardHistory, u64) {
        let history = ClipboardHistory::default();
        let policy = ClipboardPolicy::default().with_limit(0).unwrap();
        history.configure(true, policy);
        capture_text(&history, "Pinned note");
        let id = history.summaries()[0].id;
        assert_eq!(history.try_toggle_pin(id, None), Ok(Some(true)));
        (history, id)
    }

    fn full_history() -> (ClipboardHistory, u64) {
        let (history, id) = pinned_history();
        for n in 1..=20 {
            capture_text(&history, &format!("Note {n}"));
        }
        (history, id)
    }

    fn pinned_policy() -> ClipboardPolicy {
        let mut policy = ClipboardPolicy::default().with_retention(4).unwrap();
        policy.persistent = true;
        policy.pinned_only = true;
        policy
    }

    #[test]
    fn unpinning_an_old_pin_at_the_limit_would_remove_it() {
        let (history, id) = full_history();
        assert_eq!(history.try_toggle_pin(id, None), Err(UnpinRisk::RemoveSelf));
        assert!(history.summaries().last().unwrap().pinned);
        assert_eq!(
            history.try_toggle_pin(id, Some(UnpinRisk::RemoveSelf)),
            Ok(Some(false))
        );
        assert!(history.text(id).is_none());
    }

    #[test]
    fn confirmation_is_bound_to_the_exact_item_displaced() {
        let (history, id) = full_history();
        capture_text(&history, "Pinned note");
        let first = history.summaries().last().unwrap().id;
        let stale = UnpinRisk::Displace {
            id: first,
            delete_copy: false,
        };
        assert_eq!(history.try_toggle_pin(id, None), Err(stale));
        assert!(history.text(first).is_some());
        capture_text(&history, "Another note");
        let next = history.summaries().last().unwrap().id;
        assert_ne!(next, first);
        let updated = UnpinRisk::Displace {
            id: next,
            delete_copy: false,
        };
        assert_eq!(history.try_toggle_pin(id, Some(stale)), Err(updated));
        assert!(history.text(next).is_some());
        assert_eq!(history.try_toggle_pin(id, Some(updated)), Ok(Some(false)));
        assert!(history.text(next).is_none());
        assert!(history.text(id).is_some());
    }

    #[test]
    fn unpinning_can_displace_another_item_and_delete_a_saved_copy() {
        let (history, id) = full_history();
        capture_text(&history, "Pinned note");
        let displaced = history.summaries().last().unwrap().id;
        let before = history.try_toggle_pin(id, None).unwrap_err();
        history.configure_with_consent(true, pinned_policy().with_limit(0).unwrap(), true);
        let risk = UnpinRisk::Displace {
            id: displaced,
            delete_copy: true,
        };
        assert_eq!(history.try_toggle_pin(id, Some(before)), Err(risk));
        assert!(history.summaries()[0].pinned && history.text(displaced).is_some());
        assert_eq!(history.try_toggle_pin(id, Some(risk)), Ok(Some(false)));
        assert!(history.text(displaced).is_none());
        assert!(!history.summaries()[0].can_save);
    }

    #[test]
    fn expired_pin_takes_priority_over_the_pending_encrypted_copy() {
        let (history, id) = pinned_history();
        history.configure_with_consent(true, pinned_policy(), true);
        assert_eq!(history.retention_seconds(), 3_600);
        let saved = UnpinRisk::RemoveSaved;
        assert_eq!(history.try_toggle_pin(id, None), Err(saved));
        assert!(history.summaries()[0].can_save);
        history.write().items[0].captured_at -= 3_600;
        assert_eq!(
            history.try_toggle_pin(id, Some(saved)),
            Err(UnpinRisk::RemoveSelf)
        );
        assert!(history.summaries()[0].pinned);
    }

    #[test]
    fn only_consented_pins_lose_a_saved_copy_and_confirmation_never_repins() {
        for include in [false, true] {
            let (history, id) = pinned_history();
            history.configure_with_consent(true, pinned_policy(), include);
            let confirmed = Some(UnpinRisk::RemoveSaved);
            if include {
                assert_eq!(
                    history.try_toggle_pin(id, None),
                    Err(UnpinRisk::RemoveSaved)
                );
            }
            assert_eq!(
                history.try_toggle_pin(id, include.then_some(UnpinRisk::RemoveSaved)),
                Ok(Some(false))
            );
            assert!(!history.summaries()[0].can_save);
            assert_eq!(history.try_toggle_pin(id, confirmed), Ok(None));
            assert!(history.remove(id));
            assert_eq!(history.try_toggle_pin(id, confirmed), Ok(None));
        }
    }

    #[test]
    fn confirmation_still_unpins_if_unrelated_expiry_frees_a_slot() {
        let (history, id) = full_history();
        capture_text(&history, "Pinned note");
        let risk = history.try_toggle_pin(id, None).unwrap_err();
        history.write().items[1].captured_at = 0;
        assert_eq!(history.try_toggle_pin(id, Some(risk)), Ok(Some(false)));
        assert_eq!(history.summaries().len(), 20);
    }
}
