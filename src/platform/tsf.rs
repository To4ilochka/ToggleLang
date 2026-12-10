use windows::Win32::Foundation::{HWND, RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows::Win32::System::LibraryLoader::GetProcAddress;
use windows::Win32::UI::Input::KeyboardAndMouse::{ActivateKeyboardLayout, HKL, KLF_SETFORPROCESS};
use windows::Win32::UI::TextServices::{
    CLSID_TF_InputProcessorProfiles, CLSID_TF_ThreadMgr, GUID_TFCAT_TIP_KEYBOARD, ITfContext,
    ITfDocumentMgr, ITfInputProcessorProfileMgr, ITfInputProcessorProfiles, ITfThreadMgr,
    TF_INPUTPROCESSORPROFILE, TF_IPPMF_DONTCARECURRENTINPUTLANGUAGE, TF_IPPMF_FORPROCESS,
    TF_IPPMF_FORSESSION, TF_POPF_ALL, TF_PROFILETYPE_INPUTPROCESSOR, TF_PROFILETYPE_KEYBOARDLAYOUT,
};
use windows::core::{BSTR, GUID, Interface, PCSTR};

use crate::core::error::{AppError, AppResult};
use crate::platform::win_util::LibraryGuard;

type TfInvalidAssemblyListCacheIfExistFn = unsafe extern "system" fn();

/// RAII STA COM apartment guard. Must always be dropped AFTER all COM interface wrappers.
pub struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    pub fn init_sta() -> AppResult<Self> {
        // SAFETY: Standard per-thread COM initialization.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(AppError::Backend(format!(
                "CoInitializeEx failed: 0x{:08X}",
                hr.0 as u32
            )))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Paired 1-to-1 with `CoInitializeEx` returning `S_OK` or `S_FALSE`.
            unsafe { CoUninitialize() };
        }
    }
}

#[derive(Debug, Clone)]
pub struct ActiveInputProfile {
    pub profile_type: u32,
    pub langid: u16,
    pub clsid: GUID,
    pub guid_profile: GUID,
    pub hkl: isize,
}

/// Optional `msctf.dll` cache-invalidation hook so newly re-enabled layouts/TIPs become
/// visible to `ITfInputProcessorProfileMgr` immediately without waiting for message-pump lag.
struct MsctfCacheHook {
    _library: LibraryGuard,
    invalidate_fn: TfInvalidAssemblyListCacheIfExistFn,
}

impl MsctfCacheHook {
    fn try_load() -> Option<Self> {
        let library = LibraryGuard::load_system32("msctf.dll").ok()?;
        // SAFETY: `TF_InvalidAssemblyListCacheIfExist` is a parameterless `extern "system"` export of `msctf.dll`.
        let proc = unsafe {
            GetProcAddress(
                library.raw(),
                PCSTR(c"TF_InvalidAssemblyListCacheIfExist".as_ptr().cast::<u8>()),
            )
        }?;
        // SAFETY: Function pointer matches `unsafe extern "system" fn()`.
        let invalidate_fn = unsafe { std::mem::transmute_copy(&proc) };
        Some(Self {
            _library: library,
            invalidate_fn,
        })
    }

    fn invalidate(&self) {
        // SAFETY: Flushes the calling process/thread TSF assembly cache in `msctf.dll` if initialized.
        unsafe {
            (self.invalidate_fn)();
        }
    }
}

pub struct TsfManager {
    profiles: ITfInputProcessorProfiles,
    profile_mgr: ITfInputProcessorProfileMgr,
    cache_hook: Option<MsctfCacheHook>,
    // Invariant: MUST remain the last field so Rust drops COM interfaces BEFORE `CoUninitialize()`.
    _com: ComGuard,
}

impl TsfManager {
    pub fn new() -> AppResult<Self> {
        let com = ComGuard::init_sta()?;
        // SAFETY: COM apartment is initialized on the current thread.
        let profiles: ITfInputProcessorProfiles = unsafe {
            CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)
        }
        .map_err(|e| {
            AppError::Backend(format!(
                "CoCreateInstance(CLSID_TF_InputProcessorProfiles) failed: {e}"
            ))
        })?;

        let profile_mgr: ITfInputProcessorProfileMgr = profiles.cast().map_err(|e| {
            AppError::Backend(format!(
                "QueryInterface(ITfInputProcessorProfileMgr) failed: {e}"
            ))
        })?;

        let cache_hook = MsctfCacheHook::try_load();

        Ok(Self {
            profiles,
            profile_mgr,
            cache_hook,
            _com: com,
        })
    }

    /// Flushes `msctf.dll`'s cached assembly list so profiles newly installed by
    /// `InstallLayoutOrTip(ILOT_CLEANINSTALL)` are recognized at `t = 0 ms`.
    pub fn invalidate_assembly_cache(&self) {
        if let Some(ref hook) = self.cache_hook {
            hook.invalidate();
        }
    }

    pub fn get_active_profile(&self) -> AppResult<ActiveInputProfile> {
        let mut profile = TF_INPUTPROCESSORPROFILE::default();
        // SAFETY: `profile` is valid writable memory; COM apartment is active.
        unsafe {
            self.profile_mgr
                .GetActiveProfile(&GUID_TFCAT_TIP_KEYBOARD, &mut profile)
        }
        .map_err(|e| AppError::Backend(format!("GetActiveProfile failed: {e}")))?;

        Ok(ActiveInputProfile {
            profile_type: profile.dwProfileType,
            langid: profile.langid,
            clsid: profile.clsid,
            guid_profile: profile.guidProfile,
            hkl: profile.hkl.0 as isize,
        })
    }

    pub fn enumerate_tsf_profiles(&self) -> AppResult<Vec<TF_INPUTPROCESSORPROFILE>> {
        // SAFETY: Enumerates all registered TSF keyboard/TIP profiles (`langid = 0`).
        let enumerator = unsafe { self.profile_mgr.EnumProfiles(0) }
            .map_err(|e| AppError::Backend(format!("EnumProfiles failed: {e}")))?;

        let mut out = Vec::new();
        loop {
            let mut batch = [TF_INPUTPROCESSORPROFILE::default(); 16];
            let mut fetched = 0u32;
            // SAFETY: `batch` is valid writable slice of 16 structs; `fetched <= 16`.
            let hr = unsafe { enumerator.Next(&mut batch, &mut fetched) };
            if fetched > 0 {
                out.extend_from_slice(&batch[..fetched as usize]);
            }
            if hr.is_err() || fetched == 0 {
                break;
            }
        }
        Ok(out)
    }

    /// Activates a Win32 keyboard layout across both `win32k` (`ActivateKeyboardLayout` with
    /// `KLF_SETFORPROCESS`) and TSF (`ITfInputProcessorProfileMgr::ActivateProfile`).
    ///
    /// Activating the `HKL` first refreshes `msctf.dll`'s in-memory `CAssemblyList` immediately
    /// after `InstallLayoutOrTip` (preventing `E_FAIL`) and emits `HSHELL_LANGUAGE` when called
    /// on the foreground UI thread.
    pub fn activate_keyboard_layout(&self, langid: u16, hkl: isize) -> AppResult<()> {
        if hkl == 0 {
            return Err(AppError::Backend(
                "Cannot activate keyboard layout with null HKL".into(),
            ));
        }

        self.invalidate_assembly_cache();

        // SAFETY: `hkl` is a live session `HKL` resolved from `GetKeyboardLayoutList` or TSF.
        unsafe {
            let _ = ActivateKeyboardLayout(HKL(hkl as *mut core::ffi::c_void), KLF_SETFORPROCESS);
            let _ = self.profiles.ChangeCurrentLanguage(langid);
        }

        let zero = GUID::zeroed();
        let flags =
            TF_IPPMF_FORPROCESS | TF_IPPMF_FORSESSION | TF_IPPMF_DONTCARECURRENTINPUTLANGUAGE;
        // SAFETY: `GUID::zeroed()` and non-null `HKL` strictly satisfy `TF_PROFILETYPE_KEYBOARDLAYOUT`.
        unsafe {
            self.profile_mgr.ActivateProfile(
                TF_PROFILETYPE_KEYBOARDLAYOUT,
                langid,
                &zero,
                &zero,
                HKL(hkl as *mut core::ffi::c_void),
                flags,
            )
        }
        .map_err(|e| AppError::Backend(format!("ActivateProfile(KeyboardLayout) failed: {e}")))
    }

    /// Activates a TSF Input Processor (IME) for the session.
    ///
    /// Note: Per Microsoft's `ITfInputProcessorProfileMgr::ActivateProfile` contract, `hkl` MUST
    /// be `NULL` when `dwProfileType == TF_PROFILETYPE_INPUTPROCESSOR`; any underlying language
    /// `HKL` is pre-activated via `ActivateKeyboardLayout` first.
    pub fn activate_input_processor(
        &self,
        langid: u16,
        clsid: &GUID,
        guid_profile: &GUID,
        substitute_hkl: Option<isize>,
    ) -> AppResult<()> {
        self.invalidate_assembly_cache();

        if let Some(hkl_val) = substitute_hkl.filter(|&v| v != 0) {
            // SAFETY: Pre-aligns the thread/process keyboard language HKL for the target IME language.
            unsafe {
                let _ = ActivateKeyboardLayout(
                    HKL(hkl_val as *mut core::ffi::c_void),
                    KLF_SETFORPROCESS,
                );
            }
        }

        // SAFETY: Valid COM call on an initialized STA apartment.
        unsafe {
            let _ = self.profiles.ChangeCurrentLanguage(langid);
        }

        let flags =
            TF_IPPMF_FORPROCESS | TF_IPPMF_FORSESSION | TF_IPPMF_DONTCARECURRENTINPUTLANGUAGE;
        // SAFETY: `HKL::default()` (NULL) strictly satisfies `TF_PROFILETYPE_INPUTPROCESSOR`.
        unsafe {
            self.profile_mgr.ActivateProfile(
                TF_PROFILETYPE_INPUTPROCESSOR,
                langid,
                clsid,
                guid_profile,
                HKL::default(),
                flags,
            )
        }
        .map_err(|e| AppError::Backend(format!("ActivateProfile(InputProcessor) failed: {e}")))
    }

    pub fn get_tip_description(
        &self,
        clsid: &GUID,
        langid: u16,
        guid_profile: &GUID,
    ) -> Option<String> {
        // SAFETY: `GetLanguageProfileDescription` returns an owned `BSTR` wrapped safely by `windows-core`.
        let bstr = unsafe {
            self.profiles
                .GetLanguageProfileDescription(clsid, langid, guid_profile)
        }
        .ok()?;
        bstr_to_non_empty_string(&bstr)
    }
}

/// RAII TSF `ITfThreadMgr` + `ITfDocumentMgr` focus binding for the GUI flyout window.
///
/// Registers the flyout UI thread as a first-class TSF client with `ctfmon.exe` (`InputSwitch.dll`)
/// so profile switches performed while the flyout is open immediately update the Windows 11
/// taskbar language indicator.
pub struct TsfThreadFocusGuard {
    hwnd: HWND,
    _context: ITfContext,
    doc_mgr: ITfDocumentMgr,
    transient_doc: ITfDocumentMgr,
    thread_mgr: ITfThreadMgr,
    // Invariant: MUST drop last so all COM interfaces release before `CoUninitialize()`.
    _com: ComGuard,
}

impl TsfThreadFocusGuard {
    pub fn bind(hwnd: HWND) -> Option<Self> {
        if hwnd.0.is_null() {
            return None;
        }
        let com = ComGuard::init_sta().ok()?;
        // SAFETY: STA COM apartment is initialized on the calling GUI thread.
        unsafe {
            let thread_mgr: ITfThreadMgr =
                CoCreateInstance(&CLSID_TF_ThreadMgr, None, CLSCTX_INPROC_SERVER).ok()?;
            let client_id = thread_mgr.Activate().ok()?;
            let doc_mgr = thread_mgr.CreateDocumentMgr().ok()?;
            let Ok(transient_doc) = thread_mgr.CreateDocumentMgr() else {
                let _ = thread_mgr.Deactivate();
                return None;
            };

            let mut context: Option<ITfContext> = None;
            let mut edit_cookie = 0u32;
            if doc_mgr
                .CreateContext(client_id, 0, None, &mut context, &mut edit_cookie)
                .is_err()
            {
                let _ = thread_mgr.Deactivate();
                return None;
            }
            let Some(context) = context else {
                let _ = thread_mgr.Deactivate();
                return None;
            };
            if doc_mgr.Push(&context).is_err() {
                let _ = thread_mgr.Deactivate();
                return None;
            }

            let _ = thread_mgr.AssociateFocus(hwnd, Some(&doc_mgr));

            Some(Self {
                hwnd,
                _context: context,
                doc_mgr,
                transient_doc,
                thread_mgr,
                _com: com,
            })
        }
    }

    /// Explicitly assigns TSF document focus to the flyout window on the GUI thread.
    pub fn focus(&self) {
        // SAFETY: `doc_mgr` belongs to `thread_mgr` on the owning STA GUI thread.
        unsafe {
            let _ = self.thread_mgr.SetFocus(&self.doc_mgr);
        }
    }

    /// Transitions TSF document focus across two owned `ITfDocumentMgr`s so `msctf.dll` emits a
    /// non-short-circuited `OnSetFocus` update to `ctfmon.exe` (`InputSwitch.dll`) after
    /// asynchronous profile-table reloads complete.
    pub fn pulse_focus(&self) {
        // SAFETY: Both `transient_doc` and `doc_mgr` belong to `thread_mgr` on this STA thread.
        unsafe {
            let _ = self.thread_mgr.SetFocus(&self.transient_doc);
            let _ = self.thread_mgr.SetFocus(&self.doc_mgr);
        }
    }
}

impl Drop for TsfThreadFocusGuard {
    fn drop(&mut self) {
        // SAFETY: Unassociating window focus, popping context stack, and deactivating `ITfThreadMgr`
        // in reverse acquisition order before COM interface fields and `_com` drop.
        unsafe {
            let _ = self.thread_mgr.AssociateFocus(self.hwnd, None);
            let _ = self.doc_mgr.Pop(TF_POPF_ALL);
            let _ = self.thread_mgr.Deactivate();
        }
    }
}

fn bstr_to_non_empty_string(bstr: &BSTR) -> Option<String> {
    (!bstr.is_empty()).then(|| String::from_utf16_lossy(bstr))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_bstr_to_non_empty_string() {
        assert_eq!(bstr_to_non_empty_string(&BSTR::new()), None);
        assert_eq!(
            bstr_to_non_empty_string(&BSTR::from("Microsoft IME (日本語)")).as_deref(),
            Some("Microsoft IME (日本語)")
        );
        // Unpaired surrogate decodes lossily instead of dropping the description.
        let invalid = BSTR::from_wide(&[0x0041, 0xD800, 0x0042]);
        assert_eq!(
            bstr_to_non_empty_string(&invalid).as_deref(),
            Some("A\u{FFFD}B")
        );
    }
}
