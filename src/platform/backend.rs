use std::cell::Cell;
use std::thread;
use std::time::Duration;

use windows::Win32::UI::TextServices::{
    TF_INPUTPROCESSORPROFILE, TF_IPP_FLAG_ENABLED, TF_PROFILETYPE_INPUTPROCESSOR,
    TF_PROFILETYPE_KEYBOARDLAYOUT,
};
use windows::core::GUID;

/// Bounded retry for TSF activation right after `InstallLayoutOrTip(ILOT_CLEANINSTALL)`:
/// zero delay on the happy path, tolerates brief `ctfmon.exe` propagation lag for third-party IMEs.
const ACTIVATE_RETRY_ATTEMPTS: usize = 6;
const ACTIVATE_RETRY_DELAY: Duration = Duration::from_millis(15);

use crate::core::error::{AppError, AppResult};
use crate::core::model::{LayoutProfile, ProfileKind};
use crate::core::ports::InputBackend;
use crate::platform::active_input::{foreground_hkl, live_keyboard_layout_list};
use crate::platform::input_api::{InputDll, RawEnabledProfile};
use crate::platform::locale::{
    resolve_expected_hkl_hi, resolve_keyboard_layout_name, resolve_language_names,
};
use crate::platform::registry::{UserProfileSnapshot, read_user_profile_snapshot};
use crate::platform::tsf::{ActiveInputProfile, TsfManager};
use crate::platform::win_util::{format_guid, parse_guid};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TsfActivationTarget {
    KeyboardLayout {
        langid: u16,
        hkl: isize,
    },
    InputProcessor {
        langid: u16,
        clsid: GUID,
        guid_profile: GUID,
        substitute_hkl: Option<isize>,
    },
}

/// Concrete Windows 11 `InputBackend` adapter combining `input.dll`, TSF COM, Registry, and Locale APIs.
pub struct WindowsInputBackend {
    activated_locally: Cell<bool>,
    // Invariant: Drop TSF COM interfaces before unloading `input.dll`.
    tsf: TsfManager,
    input: InputDll,
}

impl WindowsInputBackend {
    pub fn new() -> AppResult<Self> {
        let input = InputDll::load()?;
        let tsf = TsfManager::new()?;
        Ok(Self {
            activated_locally: Cell::new(false),
            tsf,
            input,
        })
    }

    pub fn raw_enabled(&self) -> AppResult<Vec<RawEnabledProfile>> {
        self.input.enum_enabled()
    }

    pub fn active_tsf_profile(&self) -> AppResult<ActiveInputProfile> {
        self.tsf.get_active_profile()
    }

    /// Resolves the live runtime `HKL` for a profile (used for `WM_INPUTLANGCHANGEREQUEST`).
    ///
    /// Queries `GetKeyboardLayoutList` first for keyboard layouts because it reflects layouts
    /// newly installed by `InstallLayoutOrTip(ILOT_CLEANINSTALL)` at `t = 0 ms`; for IMEs,
    /// resolves the substitute or language `HKL`.
    pub fn find_live_hkl(&self, profile: &LayoutProfile) -> Option<isize> {
        let hkls = live_keyboard_layout_list();
        if profile.kind == ProfileKind::KeyboardLayout
            && let Some(hkl) = select_hkl_from_list(profile, &hkls, resolve_expected_hkl_hi)
        {
            return Some(hkl);
        }

        self.tsf.invalidate_assembly_cache();
        if let Ok(tsf_profiles) = self.tsf.enumerate_tsf_profiles()
            && let Some(tsf_p) =
                select_tsf_profile(profile, &tsf_profiles, resolve_expected_hkl_hi, false)
        {
            let hkl = non_zero_hkl(tsf_p.hkl.0 as isize)
                .or_else(|| non_zero_hkl(tsf_p.hklSubstitute.0 as isize));
            if hkl.is_some() {
                return hkl;
            }
        }

        if profile.kind == ProfileKind::InputProcessor {
            return select_langid_hkl_from_list(profile.langid, &hkls);
        }
        None
    }

    /// Maps an arbitrary foreground window `HKL` to the matching enabled profile index.
    pub fn match_hkl_to_index(&self, hkl: isize, candidates: &[LayoutProfile]) -> Option<usize> {
        match_hkl_to_profile_index(hkl, candidates, resolve_expected_hkl_hi)
    }

    fn enrich_profile(
        &self,
        raw: &RawEnabledProfile,
        user_profile: &UserProfileSnapshot,
    ) -> LayoutProfile {
        let tip_upper = raw.tip_id.to_ascii_uppercase();
        let bcp47_hint = user_profile
            .tip_to_bcp47
            .get(&tip_upper)
            .map(String::as_str);
        let lang_names = resolve_language_names(raw.langid, bcp47_hint);

        let (kind, layout_name, clsid, guid_profile) = if raw.is_keyboard_layout() {
            let name = raw
                .klid_hex()
                .and_then(|klid| resolve_keyboard_layout_name(&klid))
                .unwrap_or_else(|| raw.tip_id.clone());
            (ProfileKind::KeyboardLayout, name, None, None)
        } else {
            let name = self
                .tsf
                .get_tip_description(&raw.clsid, raw.langid, &raw.guid_profile)
                .unwrap_or_else(|| "Input Method Editor".into());
            (
                ProfileKind::InputProcessor,
                name,
                Some(format_guid(&raw.clsid)),
                Some(format_guid(&raw.guid_profile)),
            )
        };

        LayoutProfile {
            tip_id: tip_upper,
            kind,
            langid: raw.langid,
            clsid,
            guid_profile,
            bcp47: lang_names.bcp47,
            short_badge: lang_names.short_badge,
            language_name: lang_names.display_name,
            layout_name,
            enabled: true,
        }
    }

    fn resolve_activation_target(
        &self,
        profile: &LayoutProfile,
        require_enabled_tsf: bool,
    ) -> AppResult<Option<TsfActivationTarget>> {
        self.tsf.invalidate_assembly_cache();
        let hkls = live_keyboard_layout_list();

        match profile.kind {
            ProfileKind::KeyboardLayout => {
                if let Some(hkl) = select_hkl_from_list(profile, &hkls, resolve_expected_hkl_hi) {
                    return Ok(Some(TsfActivationTarget::KeyboardLayout {
                        langid: profile.langid,
                        hkl,
                    }));
                }
                let tsf_profiles = self.tsf.enumerate_tsf_profiles()?;
                Ok(
                    Self::find_matching_tsf_profile(profile, &tsf_profiles, require_enabled_tsf)
                        .and_then(|p| {
                            non_zero_hkl(p.hkl.0 as isize).map(|hkl| {
                                TsfActivationTarget::KeyboardLayout {
                                    langid: p.langid,
                                    hkl,
                                }
                            })
                        }),
                )
            }
            ProfileKind::InputProcessor => {
                let lang_hkl = select_langid_hkl_from_list(profile.langid, &hkls);
                let tsf_profiles = self.tsf.enumerate_tsf_profiles()?;
                if let Some(p) =
                    Self::find_matching_tsf_profile(profile, &tsf_profiles, require_enabled_tsf)
                {
                    let substitute_hkl = non_zero_hkl(p.hklSubstitute.0 as isize)
                        .or_else(|| non_zero_hkl(p.hkl.0 as isize))
                        .or(lang_hkl);
                    return Ok(Some(TsfActivationTarget::InputProcessor {
                        langid: p.langid,
                        clsid: p.clsid,
                        guid_profile: p.guidProfile,
                        substitute_hkl,
                    }));
                }
                // Fallback: IME CLSID + GUID are stored directly on `LayoutProfile`, allowing
                // immediate `ActivateProfile` even before `EnumProfiles` refreshes.
                if let (Some(clsid), Some(guid_profile)) = (
                    profile.clsid.as_deref().and_then(parse_guid),
                    profile.guid_profile.as_deref().and_then(parse_guid),
                ) {
                    return Ok(Some(TsfActivationTarget::InputProcessor {
                        langid: profile.langid,
                        clsid,
                        guid_profile,
                        substitute_hkl: lang_hkl,
                    }));
                }
                Ok(None)
            }
        }
    }

    fn find_matching_tsf_profile(
        profile: &LayoutProfile,
        tsf_profiles: &[TF_INPUTPROCESSORPROFILE],
        require_enabled: bool,
    ) -> Option<TF_INPUTPROCESSORPROFILE> {
        select_tsf_profile(
            profile,
            tsf_profiles,
            resolve_expected_hkl_hi,
            require_enabled,
        )
    }
}

impl InputBackend for WindowsInputBackend {
    fn list_enabled(&self) -> AppResult<Vec<LayoutProfile>> {
        let live_raw = self.input.enum_enabled()?;
        let user_profile = read_user_profile_snapshot().unwrap_or_default();
        Ok(live_raw
            .iter()
            .map(|raw| self.enrich_profile(raw, &user_profile))
            .collect())
    }

    fn apply_enabled_order(&self, tip_ids: &[String]) -> AppResult<()> {
        let res = self.input.apply_enabled_list(tip_ids);
        self.tsf.invalidate_assembly_cache();
        res
    }

    fn active_tip_id(&self, candidates: &[LayoutProfile]) -> Option<String> {
        let tsf_active = self.tsf.get_active_profile().ok();
        let fg_hkl = (!self.activated_locally.get())
            .then(foreground_hkl)
            .flatten();
        resolve_active_tip_from_sources(
            fg_hkl,
            tsf_active.as_ref(),
            candidates,
            resolve_expected_hkl_hi,
        )
    }

    fn activate_profile(&self, profile: &LayoutProfile) -> AppResult<()> {
        let mut last_err = None;
        for attempt in 0..ACTIVATE_RETRY_ATTEMPTS {
            let is_last = attempt + 1 == ACTIVATE_RETRY_ATTEMPTS;
            let target = self.resolve_activation_target(profile, !is_last)?;

            if let Some(resolved) = target {
                let outcome = match resolved {
                    TsfActivationTarget::KeyboardLayout { langid, hkl } => {
                        self.tsf.activate_keyboard_layout(langid, hkl)
                    }
                    TsfActivationTarget::InputProcessor {
                        langid,
                        clsid,
                        guid_profile,
                        substitute_hkl,
                    } => self.tsf.activate_input_processor(
                        langid,
                        &clsid,
                        &guid_profile,
                        substitute_hkl,
                    ),
                };

                match outcome {
                    Ok(()) => {
                        self.activated_locally.set(true);
                        return Ok(());
                    }
                    Err(err) => last_err = Some(err),
                }
            }

            if !is_last {
                thread::sleep(ACTIVATE_RETRY_DELAY);
            }
        }

        Err(last_err.unwrap_or_else(|| {
            AppError::Backend(format!(
                "Could not find live TSF profile handle for '{}'",
                profile.tip_id
            ))
        }))
    }
}

fn non_zero_hkl(hkl: isize) -> Option<isize> {
    (hkl != 0).then_some(hkl)
}

/// Resolves the first loaded `HKL` sharing `langid` (used to pre-align the underlying keyboard
/// language before activating a TSF Input Processor / IME).
fn select_langid_hkl_from_list(langid: u16, hkls: &[isize]) -> Option<isize> {
    hkls.iter()
        .copied()
        .find(|&hkl| hkl != 0 && (hkl as usize & 0xFFFF) as u16 == langid)
}

/// Pure HKL lookup from `GetKeyboardLayoutList` handles: exact `(langid, hkl_hi)` match first,
/// falling back to the first matching `langid`.
fn select_hkl_from_list<F>(
    profile: &LayoutProfile,
    hkls: &[isize],
    resolve_hkl_hi: F,
) -> Option<isize>
where
    F: Fn(&str) -> Option<u16>,
{
    if profile.kind != ProfileKind::KeyboardLayout {
        return None;
    }

    let expected_hi = profile.klid_hex().and_then(|klid| resolve_hkl_hi(&klid));
    if let Some(hi) = expected_hi
        && let Some(&found) = hkls.iter().find(|&&hkl| {
            hkl != 0 && (hkl as usize & 0xFFFF) as u16 == profile.langid && hkl_high_word(hkl) == hi
        })
    {
        return Some(found);
    }

    select_langid_hkl_from_list(profile.langid, hkls)
}

/// Pure active-TIP resolution combining live foreground `HKL` (authoritative for per-window focus
/// before in-process mutations) with TSF `GetActiveProfile` (authoritative for IME GUIDs and
/// immediate post-activation reads).
fn resolve_active_tip_from_sources<F>(
    fg_hkl: Option<isize>,
    tsf_active: Option<&ActiveInputProfile>,
    candidates: &[LayoutProfile],
    resolve_hkl_hi: F,
) -> Option<String>
where
    F: Fn(&str) -> Option<u16>,
{
    if let Some(hkl) = fg_hkl.filter(|&h| h != 0) {
        let fg_langid = (hkl as usize & 0xFFFF) as u16;
        if let Some(active) = tsf_active
            && active.profile_type == TF_PROFILETYPE_INPUTPROCESSOR
            && active.langid == fg_langid
            && let Some(tip) = select_active_tip_id(active, candidates, &resolve_hkl_hi)
        {
            return Some(tip);
        }
        if let Some(idx) = match_hkl_to_profile_index(hkl, candidates, &resolve_hkl_hi) {
            return Some(candidates[idx].tip_id.clone());
        }
    }

    tsf_active.and_then(|active| select_active_tip_id(active, candidates, resolve_hkl_hi))
}

/// Pure TSF profile selection preferring enabled profiles (and non-zero HKLs for keyboard layouts).
fn select_tsf_profile<F>(
    profile: &LayoutProfile,
    tsf_profiles: &[TF_INPUTPROCESSORPROFILE],
    resolve_hkl_hi: F,
    require_enabled: bool,
) -> Option<TF_INPUTPROCESSORPROFILE>
where
    F: Fn(&str) -> Option<u16>,
{
    let find_with_filter = |only_enabled: bool| -> Option<TF_INPUTPROCESSORPROFILE> {
        let is_eligible =
            |p: &TF_INPUTPROCESSORPROFILE| !only_enabled || (p.dwFlags & TF_IPP_FLAG_ENABLED) != 0;

        match profile.kind {
            ProfileKind::KeyboardLayout => {
                let expected_hi = profile.klid_hex().and_then(|klid| resolve_hkl_hi(&klid));

                if let Some(hi) = expected_hi
                    && let Some(found) = tsf_profiles.iter().find(|p| {
                        is_eligible(p)
                            && p.dwProfileType == TF_PROFILETYPE_KEYBOARDLAYOUT
                            && p.langid == profile.langid
                            && !p.hkl.0.is_null()
                            && hkl_high_word(p.hkl.0 as isize) == hi
                    })
                {
                    return Some(*found);
                }

                tsf_profiles
                    .iter()
                    .find(|p| {
                        is_eligible(p)
                            && p.dwProfileType == TF_PROFILETYPE_KEYBOARDLAYOUT
                            && p.langid == profile.langid
                            && !p.hkl.0.is_null()
                    })
                    .copied()
            }
            ProfileKind::InputProcessor => {
                let clsid = parsed_guid_or_zero(profile.clsid.as_deref());
                let guid = parsed_guid_or_zero(profile.guid_profile.as_deref());
                tsf_profiles
                    .iter()
                    .find(|p| {
                        is_eligible(p)
                            && p.dwProfileType == TF_PROFILETYPE_INPUTPROCESSOR
                            && p.langid == profile.langid
                            && p.clsid == clsid
                            && p.guidProfile == guid
                    })
                    .copied()
            }
        }
    };

    if require_enabled {
        find_with_filter(true)
    } else {
        find_with_filter(true).or_else(|| find_with_filter(false))
    }
}

/// Pure HKL-to-profile index matching (shared by foreground polling & unit tests).
fn match_hkl_to_profile_index<F>(
    hkl: isize,
    candidates: &[LayoutProfile],
    resolve_hkl_hi: F,
) -> Option<usize>
where
    F: Fn(&str) -> Option<u16>,
{
    let langid = (hkl as usize & 0xFFFF) as u16;
    let active_hi = hkl_high_word(hkl);

    find_exact_keyboard_match(langid, active_hi, candidates, &resolve_hkl_hi).or_else(|| {
        // Fallback: first enabled profile with matching LANGID (covers IMEs and single-layout langs).
        candidates
            .iter()
            .position(|p| p.enabled && p.langid == langid)
    })
}

/// Pure TSF active-profile resolution using exact HKL/CLSID+GUID match with LANGID+type fallback.
fn select_active_tip_id<F>(
    active: &ActiveInputProfile,
    candidates: &[LayoutProfile],
    resolve_hkl_hi: F,
) -> Option<String>
where
    F: Fn(&str) -> Option<u16>,
{
    let exact_idx = match active.profile_type {
        TF_PROFILETYPE_KEYBOARDLAYOUT => find_exact_keyboard_match(
            active.langid,
            hkl_high_word(active.hkl),
            candidates,
            &resolve_hkl_hi,
        ),
        TF_PROFILETYPE_INPUTPROCESSOR => candidates.iter().position(|p| {
            p.enabled
                && p.langid == active.langid
                && p.kind == ProfileKind::InputProcessor
                && active.clsid == parsed_guid_or_zero(p.clsid.as_deref())
                && active.guid_profile == parsed_guid_or_zero(p.guid_profile.as_deref())
        }),
        _ => None,
    };

    if let Some(idx) = exact_idx {
        return Some(candidates[idx].tip_id.clone());
    }

    // Fallback pass: first enabled profile sharing the same language ID & type.
    candidates
        .iter()
        .find(|p| {
            p.enabled
                && p.langid == active.langid
                && matches!(
                    (p.kind, active.profile_type),
                    (ProfileKind::KeyboardLayout, TF_PROFILETYPE_KEYBOARDLAYOUT)
                        | (ProfileKind::InputProcessor, TF_PROFILETYPE_INPUTPROCESSOR)
                )
        })
        .map(|p| p.tip_id.clone())
}

fn find_exact_keyboard_match<F>(
    langid: u16,
    active_hi: u16,
    candidates: &[LayoutProfile],
    resolve_hkl_hi: &F,
) -> Option<usize>
where
    F: Fn(&str) -> Option<u16>,
{
    candidates.iter().position(|p| {
        p.enabled
            && p.langid == langid
            && p.kind == ProfileKind::KeyboardLayout
            && p.klid_hex()
                .and_then(|klid| resolve_hkl_hi(&klid))
                .is_some_and(|expected_hi| active_hi == expected_hi)
    })
}

fn hkl_high_word(hkl: isize) -> u16 {
    (((hkl as usize) >> 16) & 0xFFFF) as u16
}

fn parsed_guid_or_zero(raw: Option<&str>) -> GUID {
    raw.and_then(parse_guid).unwrap_or_else(GUID::zeroed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kbd(tip: &str, langid: u16, enabled: bool) -> LayoutProfile {
        LayoutProfile {
            tip_id: tip.into(),
            kind: ProfileKind::KeyboardLayout,
            langid,
            clsid: None,
            guid_profile: None,
            bcp47: "uk".into(),
            short_badge: "УКР".into(),
            language_name: "Ukrainian".into(),
            layout_name: "Layout".into(),
            enabled,
        }
    }

    #[test]
    fn distinguishes_multiple_layouts_under_same_langid_via_hkl_hi() {
        let candidates = vec![
            kbd("0422:00000422", 0x0422, true), // standard Ukrainian -> hi 0x0422
            kbd("0422:00020422", 0x0422, true), // Ukrainian Enhanced -> hi 0xF0A8
        ];
        let resolver = |klid: &str| match klid {
            "00000422" => Some(0x0422),
            "00020422" => Some(0xF0A8),
            _ => None,
        };

        let hkl_enhanced = ((0xF0A8usize << 16) | 0x0422) as isize;
        assert_eq!(
            match_hkl_to_profile_index(hkl_enhanced, &candidates, resolver),
            Some(1)
        );

        let active = ActiveInputProfile {
            profile_type: TF_PROFILETYPE_KEYBOARDLAYOUT,
            langid: 0x0422,
            clsid: GUID::zeroed(),
            guid_profile: GUID::zeroed(),
            hkl: hkl_enhanced,
        };
        assert_eq!(
            select_active_tip_id(&active, &candidates, resolver).as_deref(),
            Some("0422:00020422")
        );
    }

    #[test]
    fn skips_disabled_candidates_when_matching_hkl() {
        let candidates = vec![
            kbd("0422:00020422", 0x0422, false),
            kbd("0422:00000422", 0x0422, true),
        ];
        let resolver = |klid: &str| match klid {
            "00000422" => Some(0x0422),
            "00020422" => Some(0xF0A8),
            _ => None,
        };
        let hkl_enhanced = ((0xF0A8usize << 16) | 0x0422) as isize;
        // Falls back to the enabled Ukrainian profile rather than matching the disabled one.
        assert_eq!(
            match_hkl_to_profile_index(hkl_enhanced, &candidates, resolver),
            Some(1)
        );
    }

    #[test]
    fn select_tsf_profile_prefers_enabled_with_live_hkl() {
        use windows::Win32::UI::Input::KeyboardAndMouse::HKL;

        let target = kbd("0422:00020422", 0x0422, true);
        let resolver = |klid: &str| match klid {
            "00020422" => Some(0xF0A8),
            _ => None,
        };
        let hkl_enhanced = ((0xF0A8usize << 16) | 0x0422) as isize;
        let disabled_entry = TF_INPUTPROCESSORPROFILE {
            dwProfileType: TF_PROFILETYPE_KEYBOARDLAYOUT,
            langid: 0x0422,
            hkl: HKL(hkl_enhanced as *mut core::ffi::c_void),
            dwFlags: 0,
            ..Default::default()
        };
        let enabled_entry = TF_INPUTPROCESSORPROFILE {
            dwFlags: TF_IPP_FLAG_ENABLED,
            ..disabled_entry
        };

        // Strict mode skips disabled entries so retry logic waits for ctfmon propagation.
        assert!(select_tsf_profile(&target, &[disabled_entry], resolver, true).is_none());
        // Relaxed fallback still finds the entry if Windows omits TF_IPP_FLAG_ENABLED.
        assert!(select_tsf_profile(&target, &[disabled_entry], resolver, false).is_some());
        // When both exist, enabled entry is chosen.
        let picked =
            select_tsf_profile(&target, &[disabled_entry, enabled_entry], resolver, false).unwrap();
        assert_eq!(picked.dwFlags & TF_IPP_FLAG_ENABLED, TF_IPP_FLAG_ENABLED);
    }

    #[test]
    fn select_hkl_from_list_distinguishes_substitute_layouts_and_sign_extended_handles() {
        let uk_std = kbd("0422:00000422", 0x0422, true);
        let uk_enh = kbd("0422:00020422", 0x0422, true);
        let resolver = |klid: &str| match klid {
            "00000422" => Some(0x0422),
            "00020422" => Some(0xF0A8),
            _ => None,
        };
        // Simulate 64-bit sign-extended HKL as returned by Win64 GetKeyboardLayoutList.
        let hkl_std = 0x0422_0422isize;
        let hkl_enh = (0xFFFF_FFFF_F0A8_0422u64) as isize;
        let hkls = [0x0409_0409isize, hkl_std, hkl_enh];

        assert_eq!(
            select_hkl_from_list(&uk_std, &hkls, resolver),
            Some(hkl_std)
        );
        assert_eq!(
            select_hkl_from_list(&uk_enh, &hkls, resolver),
            Some(hkl_enh)
        );
        assert_eq!(
            select_langid_hkl_from_list(0x0409, &hkls),
            Some(0x0409_0409)
        );
    }

    #[test]
    fn resolve_active_tip_prefers_foreground_hkl_and_preserves_ime_guids() {
        let clsid = "{03B5835F-F03C-411B-9CE2-AA23E1171E36}";
        let guid_a = "{A76C93D9-5523-4E90-AAFA-4DB112F9AC76}";
        let guid_b = "{B76C93D9-5523-4E90-AAFA-4DB112F9AC76}";
        let candidates = vec![
            kbd("0409:00000409", 0x0409, true),
            kbd("0419:00000419", 0x0419, true),
            LayoutProfile {
                tip_id: format!("0411:{clsid}{guid_a}"),
                kind: ProfileKind::InputProcessor,
                langid: 0x0411,
                clsid: Some(clsid.into()),
                guid_profile: Some(guid_a.into()),
                bcp47: "ja-JP".into(),
                short_badge: "日".into(),
                language_name: "Japanese".into(),
                layout_name: "IME A".into(),
                enabled: true,
            },
            LayoutProfile {
                tip_id: format!("0411:{clsid}{guid_b}"),
                kind: ProfileKind::InputProcessor,
                langid: 0x0411,
                clsid: Some(clsid.into()),
                guid_profile: Some(guid_b.into()),
                bcp47: "ja-JP".into(),
                short_badge: "日".into(),
                language_name: "Japanese".into(),
                layout_name: "IME B".into(),
                enabled: true,
            },
        ];
        let resolver = |klid: &str| match klid {
            "00000409" => Some(0x0409),
            "00000419" => Some(0x0419),
            _ => None,
        };

        // Foreground window is in Russian (0x0419) even if local CLI thread TSF started on English (0x0409).
        let tsf_en = ActiveInputProfile {
            profile_type: TF_PROFILETYPE_KEYBOARDLAYOUT,
            langid: 0x0409,
            clsid: GUID::zeroed(),
            guid_profile: GUID::zeroed(),
            hkl: 0x0409_0409,
        };
        assert_eq!(
            resolve_active_tip_from_sources(
                Some(0x0419_0419),
                Some(&tsf_en),
                &candidates,
                resolver,
            )
            .as_deref(),
            Some("0419:00000419")
        );

        // When foreground LANGID is Japanese (0x0411) and TSF identifies IME B specifically, IME B wins.
        let tsf_ime_b = ActiveInputProfile {
            profile_type: TF_PROFILETYPE_INPUTPROCESSOR,
            langid: 0x0411,
            clsid: parse_guid(clsid).unwrap(),
            guid_profile: parse_guid(guid_b).unwrap(),
            hkl: 0,
        };
        assert_eq!(
            resolve_active_tip_from_sources(
                Some(0x0411_0411),
                Some(&tsf_ime_b),
                &candidates,
                resolver,
            )
            .as_deref(),
            Some(candidates[3].tip_id.as_str())
        );
    }
}
