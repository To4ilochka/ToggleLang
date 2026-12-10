use crate::core::error::{AppError, AppResult};
use crate::core::model::{AppState, LayoutProfile};
use crate::core::ports::{InputBackend, StateRepository};

/// Atomic transaction plan for applying a layout visibility change to the OS and durable storage.
///
/// Shared by both synchronous CLI operations and the asynchronous GUI apply worker so that
/// ordering, switch-away protection, and rollback semantics are guaranteed identical everywhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyPlan {
    pub prev_profiles: Vec<LayoutProfile>,
    pub prev_active_tips: Vec<String>,
    /// Active profile prior to this plan (restored on rollback if `switch_away_before` ran).
    pub prev_active_profile: Option<LayoutProfile>,
    pub new_active_tips: Vec<String>,
    pub switch_away_before: Option<LayoutProfile>,
    /// Profile to activate after `apply_enabled_order` succeeds (either a newly enabled layout
    /// or the preserved/fallback active layout).
    pub activate_after: Option<LayoutProfile>,
    /// `true` when this plan intentionally changes the active input profile (enabling a hidden
    /// profile or switching away from a newly disabled active profile).
    pub switched_active: bool,
    pub new_state: AppState,
}

impl ApplyPlan {
    /// Coalesces an earlier queued plan with a newer superseding plan from a burst of rapid toggles.
    ///
    /// Preserves the original rollback baseline (`first.prev_*`), keeps `switch_away_before`
    /// valid against the pre-burst OS active set, and guarantees `activate_after` is present in
    /// the final `new_active_tips`.
    pub fn coalesce(first: Self, newer: Self) -> Self {
        let switch_away_before = newer
            .switch_away_before
            .filter(|p| contains_tip(&first.prev_active_tips, &p.tip_id))
            .or(first.switch_away_before);
        let activate_after = newer
            .activate_after
            .filter(|p| contains_tip(&newer.new_active_tips, &p.tip_id))
            .or_else(|| {
                first
                    .activate_after
                    .filter(|p| contains_tip(&newer.new_active_tips, &p.tip_id))
            });
        let switched_active =
            (first.switched_active || newer.switched_active) && activate_after.is_some();
        Self {
            prev_profiles: first.prev_profiles,
            prev_active_tips: first.prev_active_tips,
            prev_active_profile: first.prev_active_profile,
            new_active_tips: newer.new_active_tips,
            switch_away_before,
            activate_after,
            switched_active,
            new_state: newer.new_state,
        }
    }

    /// Executes the transaction against `backend` and `repo`, rolling back the OS active set
    /// (and previous active profile if switched away) when OS apply or persistence fails.
    pub fn execute<B: InputBackend, S: StateRepository>(
        &self,
        backend: &B,
        repo: &S,
    ) -> AppResult<()> {
        if let Some(ref next_active) = self.switch_away_before {
            let _ = backend.activate_profile(next_active);
        }

        if let Err(err) = backend.apply_enabled_order(&self.new_active_tips) {
            self.rollback_os(backend);
            return Err(AppError::ApplyFailedRolledBack(err.to_string()));
        }

        if let Err(err) = repo.save(&self.new_state) {
            self.rollback_os(backend);
            return Err(AppError::ApplyFailedRolledBack(err.to_string()));
        }

        if let Some(ref target_active) = self.activate_after {
            let _ = backend.activate_profile(target_active);
        }

        Ok(())
    }

    fn rollback_os<B: InputBackend>(&self, backend: &B) {
        let _ = backend.apply_enabled_order(&self.prev_active_tips);
        if self.switch_away_before.is_some()
            && let Some(ref prev_active) = self.prev_active_profile
        {
            let _ = backend.activate_profile(prev_active);
        }
    }
}

fn contains_tip(tips: &[String], tip_id: &str) -> bool {
    tips.iter().any(|t| t.eq_ignore_ascii_case(tip_id))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::core::model::ProfileKind;

    fn make_profile(tip: &str, enabled: bool) -> LayoutProfile {
        LayoutProfile {
            tip_id: tip.into(),
            kind: ProfileKind::KeyboardLayout,
            langid: 0x0409,
            clsid: None,
            guid_profile: None,
            bcp47: "en-US".into(),
            short_badge: "ENG".into(),
            language_name: "English".into(),
            layout_name: "US".into(),
            enabled,
        }
    }

    struct StubBackend {
        applied: RefCell<Vec<Vec<String>>>,
        activated: RefCell<Vec<String>>,
        fail_first_apply: RefCell<bool>,
    }

    impl StubBackend {
        fn new(fail_first_apply: bool) -> Self {
            Self {
                applied: RefCell::new(Vec::new()),
                activated: RefCell::new(Vec::new()),
                fail_first_apply: RefCell::new(fail_first_apply),
            }
        }
    }

    impl InputBackend for StubBackend {
        fn list_enabled(&self) -> AppResult<Vec<LayoutProfile>> {
            Ok(Vec::new())
        }

        fn apply_enabled_order(&self, tip_ids: &[String]) -> AppResult<()> {
            self.applied.borrow_mut().push(tip_ids.to_vec());
            if *self.fail_first_apply.borrow() {
                *self.fail_first_apply.borrow_mut() = false;
                return Err(AppError::Backend("apply failed".into()));
            }
            Ok(())
        }

        fn active_tip_id(&self, _candidates: &[LayoutProfile]) -> Option<String> {
            None
        }

        fn activate_profile(&self, profile: &LayoutProfile) -> AppResult<()> {
            self.activated.borrow_mut().push(profile.tip_id.clone());
            Ok(())
        }
    }

    struct FailingRepo;

    impl StateRepository for FailingRepo {
        fn load(&self) -> AppResult<Option<AppState>> {
            Ok(None)
        }

        fn save(&self, _state: &AppState) -> AppResult<()> {
            Err(AppError::Storage("disk full".into()))
        }

        fn state_location(&self) -> String {
            "<failing>".into()
        }

        fn recovery_location(&self) -> Option<String> {
            None
        }
    }

    #[test]
    fn coalesce_preserves_initial_rollback_baseline_and_switch_away() {
        let en = make_profile("0409:00000409", true);
        let ru = make_profile("0419:00000419", true);
        let uk = make_profile("0422:00020422", true);

        let first = ApplyPlan {
            prev_profiles: vec![en.clone(), ru.clone(), uk.clone()],
            prev_active_tips: vec![en.tip_id.clone(), ru.tip_id.clone(), uk.tip_id.clone()],
            prev_active_profile: Some(ru.clone()),
            new_active_tips: vec![en.tip_id.clone(), uk.tip_id.clone()],
            switch_away_before: Some(en.clone()),
            activate_after: Some(en.clone()),
            switched_active: true,
            new_state: AppState::default(),
        };
        let second = ApplyPlan {
            prev_profiles: vec![en.clone(), make_profile("0419:00000419", false), uk.clone()],
            prev_active_tips: vec![en.tip_id.clone(), uk.tip_id.clone()],
            prev_active_profile: Some(en.clone()),
            new_active_tips: vec![en.tip_id.clone()],
            switch_away_before: None,
            activate_after: Some(en.clone()),
            switched_active: false,
            new_state: AppState {
                version: 1,
                ..AppState::default()
            },
        };

        let merged = ApplyPlan::coalesce(first, second);
        assert_eq!(merged.prev_active_tips.len(), 3);
        assert_eq!(
            merged
                .prev_active_profile
                .as_ref()
                .map(|p| p.tip_id.as_str()),
            Some("0419:00000419")
        );
        assert_eq!(merged.new_active_tips, vec!["0409:00000409"]);
        assert!(merged.switched_active);
        assert_eq!(
            merged
                .switch_away_before
                .as_ref()
                .map(|p| p.tip_id.as_str()),
            Some("0409:00000409")
        );
        assert_eq!(
            merged.activate_after.as_ref().map(|p| p.tip_id.as_str()),
            Some("0409:00000409")
        );
    }

    #[test]
    fn coalesce_enables_latest_and_never_activates_disabled_profile() {
        let en = make_profile("0409:00000409", true);
        let ru = make_profile("0419:00000419", true);
        let uk = make_profile("0422:00020422", true);

        // Rapid burst: enable RU, then enable UK -> final target is UK.
        let enable_ru = ApplyPlan {
            prev_profiles: vec![
                en.clone(),
                make_profile("0419:00000419", false),
                make_profile("0422:00020422", false),
            ],
            prev_active_tips: vec![en.tip_id.clone()],
            prev_active_profile: Some(en.clone()),
            new_active_tips: vec![en.tip_id.clone(), ru.tip_id.clone()],
            switch_away_before: None,
            activate_after: Some(ru.clone()),
            switched_active: true,
            new_state: AppState::default(),
        };
        let enable_uk = ApplyPlan {
            prev_profiles: vec![en.clone(), ru.clone(), make_profile("0422:00020422", false)],
            prev_active_tips: vec![en.tip_id.clone(), ru.tip_id.clone()],
            prev_active_profile: Some(ru.clone()),
            new_active_tips: vec![en.tip_id.clone(), ru.tip_id.clone(), uk.tip_id.clone()],
            switch_away_before: None,
            activate_after: Some(uk.clone()),
            switched_active: true,
            new_state: AppState::default(),
        };
        let merged = ApplyPlan::coalesce(enable_ru.clone(), enable_uk);
        assert!(merged.switched_active);
        assert_eq!(
            merged.activate_after.as_ref().map(|p| p.tip_id.as_str()),
            Some("0422:00020422")
        );

        // Rapid burst: enable RU, then disable RU again -> never activates disabled RU,
        // and switch_away_before stays valid against the initial baseline [EN].
        let disable_ru = ApplyPlan {
            prev_profiles: vec![en.clone(), ru.clone()],
            prev_active_tips: vec![en.tip_id.clone(), ru.tip_id.clone()],
            prev_active_profile: Some(ru.clone()),
            new_active_tips: vec![en.tip_id.clone()],
            switch_away_before: Some(en.clone()),
            activate_after: Some(en.clone()),
            switched_active: true,
            new_state: AppState::default(),
        };
        let reverted = ApplyPlan::coalesce(enable_ru, disable_ru);
        assert_eq!(reverted.new_active_tips, vec!["0409:00000409"]);
        assert!(reverted.switched_active);
        assert_eq!(
            reverted.activate_after.as_ref().map(|p| p.tip_id.as_str()),
            Some("0409:00000409")
        );
        assert_eq!(
            reverted
                .switch_away_before
                .as_ref()
                .map(|p| p.tip_id.as_str()),
            Some("0409:00000409")
        );
    }

    #[test]
    fn coalesce_drops_switch_away_missing_from_initial_baseline() {
        let en = make_profile("0409:00000409", true);
        let ru = make_profile("0419:00000419", true);

        let first = ApplyPlan {
            prev_profiles: vec![en.clone(), make_profile("0419:00000419", false)],
            prev_active_tips: vec![en.tip_id.clone()],
            prev_active_profile: Some(en.clone()),
            new_active_tips: vec![en.tip_id.clone(), ru.tip_id.clone()],
            switch_away_before: None,
            activate_after: Some(ru.clone()),
            switched_active: true,
            new_state: AppState::default(),
        };
        let second = ApplyPlan {
            prev_profiles: vec![en.clone(), ru.clone()],
            prev_active_tips: vec![en.tip_id.clone(), ru.tip_id.clone()],
            prev_active_profile: Some(ru.clone()),
            new_active_tips: vec![ru.tip_id.clone()],
            // RU was not enabled in `first.prev_active_tips`, so switching to it before apply is invalid.
            switch_away_before: Some(ru.clone()),
            activate_after: Some(ru),
            switched_active: true,
            new_state: AppState::default(),
        };

        let merged = ApplyPlan::coalesce(first, second);
        assert!(merged.switch_away_before.is_none());
        assert_eq!(
            merged.activate_after.as_ref().map(|p| p.tip_id.as_str()),
            Some("0419:00000419")
        );
    }

    #[test]
    fn rolls_back_os_state_and_previous_active_profile_when_save_fails() {
        let backend = StubBackend::new(false);
        let en = make_profile("0409:00000409", true);
        let ru = make_profile("0419:00000419", true);
        let plan = ApplyPlan {
            prev_profiles: vec![en.clone(), ru.clone()],
            prev_active_tips: vec!["0409:00000409".into(), "0419:00000419".into()],
            prev_active_profile: Some(ru),
            new_active_tips: vec!["0409:00000409".into()],
            switch_away_before: Some(en.clone()),
            activate_after: Some(en),
            switched_active: true,
            new_state: AppState::default(),
        };

        let err = plan.execute(&backend, &FailingRepo).unwrap_err();
        assert!(matches!(err, AppError::ApplyFailedRolledBack(_)));
        assert_eq!(
            *backend.applied.borrow(),
            vec![
                vec!["0409:00000409".to_string()],
                vec!["0409:00000409".to_string(), "0419:00000419".to_string()],
            ]
        );
        assert_eq!(
            *backend.activated.borrow(),
            vec!["0409:00000409".to_string(), "0419:00000419".to_string()]
        );
    }

    #[test]
    fn rolls_back_previous_active_profile_when_backend_apply_fails() {
        use crate::core::manager::test_support::InMemoryRepo;

        let backend = StubBackend::new(true);
        let en = make_profile("0409:00000409", true);
        let ru = make_profile("0419:00000419", true);
        let plan = ApplyPlan {
            prev_profiles: vec![en.clone(), ru.clone()],
            prev_active_tips: vec!["0409:00000409".into(), "0419:00000419".into()],
            prev_active_profile: Some(ru),
            new_active_tips: vec!["0409:00000409".into()],
            switch_away_before: Some(en.clone()),
            activate_after: Some(en),
            switched_active: true,
            new_state: AppState::default(),
        };

        let err = plan.execute(&backend, &InMemoryRepo::empty()).unwrap_err();
        assert!(matches!(err, AppError::ApplyFailedRolledBack(_)));
        assert_eq!(
            *backend.activated.borrow(),
            vec!["0409:00000409".to_string(), "0419:00000419".to_string()]
        );
    }
}
