//! COM CLSID and TSF Profile/Category registration (`DllRegisterServer` / `DllUnregisterServer`),
//! and the zh-CN default input method hand-over (`activate` / `restore-default`).

use std::ffi::c_void;
use std::ptr::null_mut;

use ime_ipc::pipe::to_wide_null;
use windows::Win32::Foundation::{E_FAIL, S_OK};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyValueW, RegDeleteTreeW, RegGetValueW,
    RegSetValueExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_WRITE, REG_DWORD,
    REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
};
use windows::Win32::UI::Input::KeyboardAndMouse::HKL;
use windows::Win32::UI::TextServices::{
    CLSID_TF_CategoryMgr, CLSID_TF_InputProcessorProfiles, CLSID_TF_ThreadMgr,
    GUID_TFCAT_DISPLAYATTRIBUTEPROVIDER, GUID_TFCAT_TIPCAP_COMLESS,
    GUID_TFCAT_TIPCAP_IMMERSIVESUPPORT, GUID_TFCAT_TIPCAP_INPUTMODECOMPARTMENT,
    GUID_TFCAT_TIPCAP_SECUREMODE, GUID_TFCAT_TIPCAP_SYSTRAYSUPPORT,
    GUID_TFCAT_TIPCAP_UIELEMENTENABLED, GUID_TFCAT_TIP_KEYBOARD, ITfCategoryMgr,
    ITfInputProcessorProfileMgr, ITfInputProcessorProfiles, ITfThreadMgr,
    TF_INPUTPROCESSORPROFILE, TF_IPPMF_DONTCARECURRENTINPUTLANGUAGE, TF_IPPMF_ENABLEPROFILE,
    TF_IPPMF_FORSESSION, TF_IPP_FLAG_ENABLED, TF_PROFILETYPE_INPUTPROCESSOR,
    TF_PROFILETYPE_KEYBOARDLAYOUT,
};
use windows_core::{Error, GUID, HRESULT, Interface, PCWSTR};

use crate::debug_log::{refresh_enabled, tsf_log};
use crate::globals::dll_module_path;
use crate::guids::{
    active_guids, guid_to_braced_string, guids_for_generation, CLSID_PYN_TIP, LANGID_ZH_CN,
    TIP_DISPLAY_NAME,
};

const CATEGORIES: [&GUID; 7] = [
    &GUID_TFCAT_TIP_KEYBOARD,
    &GUID_TFCAT_TIPCAP_IMMERSIVESUPPORT,
    &GUID_TFCAT_TIPCAP_SYSTRAYSUPPORT,
    &GUID_TFCAT_TIPCAP_SECUREMODE,
    &GUID_TFCAT_TIPCAP_COMLESS,
    &GUID_TFCAT_TIPCAP_INPUTMODECOMPARTMENT,
    &GUID_TFCAT_DISPLAYATTRIBUTEPROVIDER,
];

/// Registered by earlier versions and removed on (re-)registration. UIELEMENTENABLED promises
/// `ITfUIElement` support (applications drawing the candidate list themselves, e.g. full-screen
/// games), which Pyn does not implement: such applications then showed no candidates at all.
const RETIRED_CATEGORIES: [&GUID; 1] = [&GUID_TFCAT_TIPCAP_UIELEMENTENABLED];

/// Where `activate` remembers the zh-CN default it replaces (contract with the installer).
const SETUP_KEY: &str = r"Software\Pyn\Setup";
const PREV_CLSID: &str = "PrevDefaultClsid";
const PREV_PROFILE: &str = "PrevDefaultProfile";
const PREV_HKL: &str = "PrevDefaultHkl";
/// Per-user zh-CN default input method (what `SetDefaultLanguageProfile` writes); the
/// trailing GUID is `GUID_TFCAT_TIP_KEYBOARD`.
const ZH_CN_DEFAULT_KEY: &str =
    r"Software\Microsoft\CTF\Assemblies\0x00000804\{34745C63-B2F0-4784-8B67-5E12C8701A31}";

fn set_reg_sz(hkey: HKEY, name: Option<&str>, value: &str) -> windows_core::Result<()> {
    let w_name = name.map(to_wide_null);
    let w_val = to_wide_null(value);
    let bytes = unsafe {
        std::slice::from_raw_parts(w_val.as_ptr() as *const u8, w_val.len() * 2)
    };
    let name_ptr = w_name
        .as_ref()
        .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr()));
    let err = unsafe { RegSetValueExW(hkey, name_ptr, None, REG_SZ, Some(bytes)) };
    if err.is_err() {
        Err(Error::from(err))
    } else {
        Ok(())
    }
}

fn write_clsid_registry(clsid: &GUID, dll_path: &str) -> windows_core::Result<()> {
    let clsid_str = guid_to_braced_string(clsid);
    let subkey = format!("SOFTWARE\\Classes\\CLSID\\{clsid_str}");
    let w_sub = to_wide_null(&subkey);
    let mut hkey = HKEY::default();
    let err = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(w_sub.as_ptr()),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
    };
    if err.is_err() {
        return Err(Error::from(err));
    }
    let res = set_reg_sz(hkey, None, TIP_DISPLAY_NAME);
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    res?;

    let inproc_key = format!("{subkey}\\InprocServer32");
    let w_inproc = to_wide_null(&inproc_key);
    let mut h_inproc = HKEY::default();
    let err2 = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(w_inproc.as_ptr()),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut h_inproc,
            None,
        )
    };
    if err2.is_err() {
        return Err(Error::from(err2));
    }
    let res1 = set_reg_sz(h_inproc, None, dll_path);
    let res2 = set_reg_sz(h_inproc, Some("ThreadingModel"), "Apartment");
    unsafe {
        let _ = RegCloseKey(h_inproc);
    }
    res1.and(res2)
}

fn delete_clsid_registry(clsid: &GUID) {
    let clsid_str = guid_to_braced_string(clsid);
    let subkey = format!("SOFTWARE\\Classes\\CLSID\\{clsid_str}");
    let w_sub = to_wide_null(&subkey);
    unsafe {
        let _ = RegDeleteTreeW(HKEY_LOCAL_MACHINE, PCWSTR(w_sub.as_ptr()));
    }
}

struct ComScope {
    should_uninit: bool,
}

impl ComScope {
    fn enter() -> windows_core::Result<Self> {
        let hr: HRESULT = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else {
            // RPC_E_CHANGED_MODE (0x80010106) means caller already initialized MTA.
            Ok(Self {
                should_uninit: false,
            })
        }
    }
}

impl Drop for ComScope {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

fn res_hr_u32<T>(res: &windows_core::Result<T>) -> u32 {
    match res {
        Ok(_) => 0,
        Err(e) => e.code().0 as u32,
    }
}

pub fn register_server() -> windows_core::Result<()> {
    refresh_enabled();
    let g = active_guids();
    let clsid_str = guid_to_braced_string(&g.clsid);
    let dll_path = dll_module_path().ok_or_else(|| Error::from(E_FAIL))?;
    let dll_str = dll_path.to_string_lossy();
    let clsid_res = write_clsid_registry(&g.clsid, &dll_str);
    if let Err(e) = &clsid_res {
        tsf_log!(
            "register",
            "register_server clsid={} write_clsid hr=0x{:08x}",
            clsid_str,
            e.code().0 as u32
        );
    }
    clsid_res?;

    let _com = ComScope::enter()?;

    let profile_mgr: ITfInputProcessorProfileMgr =
        unsafe { CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)? };

    let desc_w: Vec<u16> = TIP_DISPLAY_NAME.encode_utf16().collect();
    let icon_w: Vec<u16> = dll_str.encode_utf16().collect();
    // Note: RegisterProfile expects TF_RP_* flags (0 = persistent HKLM LanguageProfile).
    // Passing TF_IPP_CAPS_UIELEMENTENABLED (0x4) collides with TF_RP_LOCALPROCESS and suppresses HKLM persistence.
    let reg_prof_res = unsafe {
        profile_mgr.RegisterProfile(
            &g.clsid,
            LANGID_ZH_CN,
            &g.profile,
            &desc_w,
            &icon_w,
            0,
            HKL(null_mut()),
            0,
            true,
            0,
        )
    };
    let reg_prof_hr = res_hr_u32(&reg_prof_res);
    if reg_prof_res.is_err() {
        tsf_log!(
            "register",
            "register_server clsid={} RegisterProfile hr=0x{:08x}",
            clsid_str,
            reg_prof_hr
        );
    }
    reg_prof_res?;

    let cat_mgr: ITfCategoryMgr =
        unsafe { CoCreateInstance(&CLSID_TF_CategoryMgr, None, CLSCTX_INPROC_SERVER)? };
    for &cat in &CATEGORIES {
        let r = unsafe { cat_mgr.RegisterCategory(&g.clsid, cat, &g.clsid) };
        if let Err(e) = r {
            let hr = e.code().0 as u32;
            tsf_log!(
                "register",
                "register_server clsid={} RegisterCategory({}) hr=0x{:08x}",
                clsid_str,
                guid_to_braced_string(cat),
                hr
            );
            return Err(e);
        }
    }
    for &cat in &RETIRED_CATEGORIES {
        let _ = unsafe { cat_mgr.UnregisterCategory(&g.clsid, cat, &g.clsid) };
    }
    tsf_log!(
        "register",
        "register_server clsid={} profile_hr=0x{:08x} cats_hr=0x00000000",
        clsid_str,
        reg_prof_hr
    );
    Ok(())
}

pub fn activate_profile_for_session() -> windows_core::Result<()> {
    refresh_enabled();
    let g = active_guids();
    let clsid_str = guid_to_braced_string(&g.clsid);
    let _com = ComScope::enter()?;

    let tm_activated: Option<ITfThreadMgr> = unsafe {
        match CoCreateInstance::<_, ITfThreadMgr>(&CLSID_TF_ThreadMgr, None, CLSCTX_INPROC_SERVER) {
            Ok(tm) => {
                let act_res = tm.Activate();
                tsf_log!(
                    "activate",
                    "tm.Activate clsid={} hr=0x{:08x}",
                    clsid_str,
                    res_hr_u32(&act_res)
                );
                if act_res.is_ok() {
                    Some(tm)
                } else {
                    None
                }
            }
            Err(e) => {
                tsf_log!(
                    "activate",
                    "CoCreateInstance(ThreadMgr) clsid={} hr=0x{:08x}",
                    clsid_str,
                    e.code().0 as u32
                );
                None
            }
        }
    };

    let profile_mgr: ITfInputProcessorProfileMgr =
        unsafe { CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)? };

    match profile_mgr.cast::<ITfInputProcessorProfiles>() {
        Ok(profiles) => {
            let enable_res = unsafe {
                profiles.EnableLanguageProfile(&g.clsid, LANGID_ZH_CN, &g.profile, true)
            };
            tsf_log!(
                "activate",
                "EnableLanguageProfile clsid={} hr=0x{:08x}",
                clsid_str,
                res_hr_u32(&enable_res)
            );
            remember_previous_default(&profiles);
            let default_res = unsafe {
                profiles.SetDefaultLanguageProfile(LANGID_ZH_CN, &g.clsid, &g.profile)
            };
            tsf_log!(
                "activate",
                "SetDefaultLanguageProfile clsid={} hr=0x{:08x}",
                clsid_str,
                res_hr_u32(&default_res)
            );
        }
        Err(e) => {
            tsf_log!(
                "activate",
                "cast(ITfInputProcessorProfiles) clsid={} hr=0x{:08x}",
                clsid_str,
                e.code().0 as u32
            );
        }
    }

    let flag_attempts = [
        TF_IPPMF_FORSESSION | TF_IPPMF_ENABLEPROFILE | TF_IPPMF_DONTCARECURRENTINPUTLANGUAGE,
        TF_IPPMF_FORSESSION | TF_IPPMF_ENABLEPROFILE,
        TF_IPPMF_FORSESSION | TF_IPPMF_DONTCARECURRENTINPUTLANGUAGE,
        TF_IPPMF_FORSESSION,
    ];
    let mut res = Ok(());
    for flags in flag_attempts {
        res = unsafe {
            profile_mgr.ActivateProfile(
                TF_PROFILETYPE_INPUTPROCESSOR,
                LANGID_ZH_CN,
                &g.clsid,
                &g.profile,
                HKL(null_mut()),
                flags,
            )
        };
        tsf_log!(
            "activate",
            "ActivateProfile clsid={} flags=0x{:08x} hr=0x{:08x}",
            clsid_str,
            flags,
            res_hr_u32(&res)
        );
        if res.is_ok() {
            break;
        }
    }

    if let Some(tm) = tm_activated {
        unsafe {
            let _ = tm.Deactivate();
        }
    }
    res
}

pub fn unregister_server() -> windows_core::Result<()> {
    refresh_enabled();
    let g = active_guids();
    let clsid_str = guid_to_braced_string(&g.clsid);
    let _com = ComScope::enter()?;
    // Unregistered without `restore-default` (a plain `regsvr32 /u`): still hand the zh-CN
    // default back while it is this TIP.
    let restored = restore_previous_default_inner(Some(&g.clsid));
    tsf_log!(
        "register",
        "unregister_server clsid={} restore-default {}",
        clsid_str,
        describe_restore(&restored)
    );
    let mut cat_err = 0u32;
    if let Ok(cat_mgr) =
        unsafe { CoCreateInstance::<_, ITfCategoryMgr>(&CLSID_TF_CategoryMgr, None, CLSCTX_INPROC_SERVER) }
    {
        for &cat in CATEGORIES.iter().chain(RETIRED_CATEGORIES.iter()) {
            unsafe {
                let r = cat_mgr.UnregisterCategory(&g.clsid, cat, &g.clsid);
                if let Err(e) = r {
                    cat_err = e.code().0 as u32;
                }
            }
        }
    }
    let mut prof_hr = 0u32;
    if let Ok(profile_mgr) = unsafe {
        CoCreateInstance::<_, ITfInputProcessorProfileMgr>(
            &CLSID_TF_InputProcessorProfiles,
            None,
            CLSCTX_INPROC_SERVER,
        )
    } {
        let r = unsafe { profile_mgr.UnregisterProfile(&g.clsid, LANGID_ZH_CN, &g.profile, 0) };
        prof_hr = res_hr_u32(&r);
    }
    delete_clsid_registry(&g.clsid);
    tsf_log!(
        "register",
        "unregister_server clsid={} profile_hr=0x{:08x} last_cat_hr=0x{:08x}",
        clsid_str,
        prof_hr,
        cat_err
    );
    Ok(())
}

/// A zh-CN default input method: a text service (`clsid` + `profile`) or, with a null
/// `clsid`, the keyboard layout `hkl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DefaultInput {
    clsid: GUID,
    profile: GUID,
    hkl: u32,
}

/// The CLSID of Pyn of any generation (`guids_for_generation`).
fn is_pyn_clsid(clsid: &GUID) -> bool {
    let generation = (clsid.to_u128() & 0xFFFF) as u16;
    *clsid == CLSID_PYN_TIP
        || (generation != 0 && guids_for_generation(generation).clsid == *clsid)
}

/// `{xxxxxxxx-...}` or the bare form.
fn parse_guid(text: &str) -> Option<GUID> {
    let bare = text.trim().trim_start_matches('{').trim_end_matches('}');
    GUID::try_from(bare).ok()
}

/// Keyboard layout handles are sign-extended 32-bit values.
fn hkl_from_dword(value: u32) -> HKL {
    HKL(value as i32 as isize as *mut c_void)
}

/// The current per-user zh-CN default input method.
fn current_default(profiles: &ITfInputProcessorProfiles) -> Option<DefaultInput> {
    let zero = GUID::zeroed();
    let reg_clsid = read_reg_sz(HKEY_CURRENT_USER, ZH_CN_DEFAULT_KEY, "Default")
        .and_then(|s| parse_guid(&s));
    let reg_profile = read_reg_sz(HKEY_CURRENT_USER, ZH_CN_DEFAULT_KEY, "Profile")
        .and_then(|s| parse_guid(&s));
    let reg_hkl = read_reg_dword(HKEY_CURRENT_USER, ZH_CN_DEFAULT_KEY, "KeyboardLayout");
    let mut clsid = zero;
    let mut profile = zero;
    let api = unsafe {
        profiles.GetDefaultLanguageProfile(
            LANGID_ZH_CN,
            &GUID_TFCAT_TIP_KEYBOARD,
            &mut clsid,
            &mut profile,
        )
    };
    if api.is_ok() && clsid != zero {
        let hkl = if reg_clsid == Some(clsid) {
            reg_hkl.unwrap_or(0)
        } else {
            0
        };
        return Some(DefaultInput {
            clsid,
            profile,
            hkl,
        });
    }
    match (reg_clsid, reg_profile, reg_hkl) {
        (Some(c), Some(p), hkl) if c != zero => Some(DefaultInput {
            clsid: c,
            profile: p,
            hkl: hkl.unwrap_or(0),
        }),
        // A keyboard layout is the default.
        (_, _, Some(hkl)) if hkl != 0 => Some(DefaultInput {
            clsid: zero,
            profile: zero,
            hkl,
        }),
        _ => None,
    }
}

/// Before Pyn becomes the zh-CN default (`activate`), remembers the default it replaces so
/// uninstalling can hand it back. An earlier record stays when Pyn already is the default
/// (activated again).
fn remember_previous_default(profiles: &ITfInputProcessorProfiles) {
    let Some(prev) = current_default(profiles) else {
        tsf_log!("activate", "remember previous default: none found");
        return;
    };
    if is_pyn_clsid(&prev.clsid) {
        tsf_log!("activate", "remember previous default: Pyn already is the default");
        return;
    }
    let res = save_previous_default(&prev);
    tsf_log!(
        "activate",
        "remember previous default clsid={} profile={} hkl=0x{:08x} hr=0x{:08x}",
        guid_to_braced_string(&prev.clsid),
        guid_to_braced_string(&prev.profile),
        prev.hkl,
        res_hr_u32(&res)
    );
}

/// `DllInstall(FALSE, "restore-default")` (uninstall, install rollback): makes the input method
/// that was the zh-CN default before Pyn the default again, while Pyn still is the default and
/// that input method is still installed. Always S_OK, so uninstalling goes on.
pub fn restore_previous_default() -> HRESULT {
    refresh_enabled();
    let restored = restore_previous_default_inner(None);
    tsf_log!("register", "restore-default {}", describe_restore(&restored));
    S_OK
}

fn describe_restore(res: &windows_core::Result<&'static str>) -> String {
    match res {
        Ok(what) => (*what).to_owned(),
        Err(e) => format!("failed hr=0x{:08x}", e.code().0 as u32),
    }
}

/// `only`: hand back only while this TIP (not any Pyn generation) is the default.
fn restore_previous_default_inner(only: Option<&GUID>) -> windows_core::Result<&'static str> {
    let Some(saved) = load_previous_default() else {
        return Ok("nothing saved");
    };
    let _com = ComScope::enter()?;
    let profile_mgr: ITfInputProcessorProfileMgr =
        unsafe { CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)? };
    let profiles: ITfInputProcessorProfiles = profile_mgr.cast()?;
    let pyn_is_default = current_default(&profiles).is_some_and(|cur| match only {
        Some(clsid) => cur.clsid == *clsid,
        None => is_pyn_clsid(&cur.clsid),
    });
    if !pyn_is_default {
        if only.is_none() {
            // The user chose another default since: that one stays.
            forget_previous_default();
        }
        return Ok("Pyn is not the default, nothing changed");
    }
    let zero = GUID::zeroed();
    let outcome = if saved.clsid != zero {
        if profile_enabled(
            &profile_mgr,
            TF_PROFILETYPE_INPUTPROCESSOR,
            &saved.clsid,
            &saved.profile,
            HKL(null_mut()),
        ) {
            unsafe {
                profiles.SetDefaultLanguageProfile(LANGID_ZH_CN, &saved.clsid, &saved.profile)?
            };
            "previous input method restored"
        } else {
            "previous input method is no longer installed"
        }
    } else if profile_enabled(
        &profile_mgr,
        TF_PROFILETYPE_KEYBOARDLAYOUT,
        &zero,
        &zero,
        hkl_from_dword(saved.hkl),
    ) {
        write_default_layout(saved.hkl)?;
        "previous keyboard layout restored"
    } else {
        "previous keyboard layout is no longer installed"
    };
    forget_previous_default();
    Ok(outcome)
}

/// The profile exists for zh-CN and is enabled (in the user's input method list).
fn profile_enabled(
    mgr: &ITfInputProcessorProfileMgr,
    kind: u32,
    clsid: &GUID,
    profile: &GUID,
    hkl: HKL,
) -> bool {
    let mut info = TF_INPUTPROCESSORPROFILE::default();
    let found = unsafe { mgr.GetProfile(kind, LANGID_ZH_CN, clsid, profile, hkl, &mut info) };
    found.is_ok() && (info.dwFlags & TF_IPP_FLAG_ENABLED) != 0
}

/// Makes keyboard layout `hkl` the zh-CN default the way `SetDefaultLanguageProfile` records
/// a default (there is no profile API for layouts).
fn write_default_layout(hkl: u32) -> windows_core::Result<()> {
    let key = create_key(HKEY_CURRENT_USER, ZH_CN_DEFAULT_KEY)?;
    let null = guid_to_braced_string(&GUID::zeroed());
    let res = set_reg_sz(key, Some("Default"), &null)
        .and_then(|()| set_reg_sz(key, Some("Profile"), &null))
        .and_then(|()| set_reg_dword(key, "KeyboardLayout", hkl));
    unsafe {
        let _ = RegCloseKey(key);
    }
    res
}

fn save_previous_default(prev: &DefaultInput) -> windows_core::Result<()> {
    let key = create_key(HKEY_CURRENT_USER, SETUP_KEY)?;
    let res = set_reg_sz(key, Some(PREV_CLSID), &guid_to_braced_string(&prev.clsid))
        .and_then(|()| set_reg_sz(key, Some(PREV_PROFILE), &guid_to_braced_string(&prev.profile)))
        .and_then(|()| set_reg_dword(key, PREV_HKL, prev.hkl));
    unsafe {
        let _ = RegCloseKey(key);
    }
    res
}

fn load_previous_default() -> Option<DefaultInput> {
    let clsid = parse_guid(&read_reg_sz(HKEY_CURRENT_USER, SETUP_KEY, PREV_CLSID)?)?;
    let profile = read_reg_sz(HKEY_CURRENT_USER, SETUP_KEY, PREV_PROFILE)
        .and_then(|s| parse_guid(&s))
        .unwrap_or(GUID::zeroed());
    let hkl = read_reg_dword(HKEY_CURRENT_USER, SETUP_KEY, PREV_HKL).unwrap_or(0);
    (clsid != GUID::zeroed() || hkl != 0).then_some(DefaultInput {
        clsid,
        profile,
        hkl,
    })
}

fn forget_previous_default() {
    let w_sub = to_wide_null(SETUP_KEY);
    for name in [PREV_CLSID, PREV_PROFILE, PREV_HKL] {
        let w_name = to_wide_null(name);
        unsafe {
            let _ = RegDeleteKeyValueW(
                HKEY_CURRENT_USER,
                PCWSTR(w_sub.as_ptr()),
                PCWSTR(w_name.as_ptr()),
            );
        }
    }
}

fn create_key(root: HKEY, subkey: &str) -> windows_core::Result<HKEY> {
    let w_sub = to_wide_null(subkey);
    let mut hkey = HKEY::default();
    let err = unsafe {
        RegCreateKeyExW(
            root,
            PCWSTR(w_sub.as_ptr()),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
    };
    if err.is_err() {
        return Err(Error::from(err));
    }
    Ok(hkey)
}

fn set_reg_dword(hkey: HKEY, name: &str, value: u32) -> windows_core::Result<()> {
    let w_name = to_wide_null(name);
    let bytes = value.to_le_bytes();
    let err = unsafe { RegSetValueExW(hkey, PCWSTR(w_name.as_ptr()), None, REG_DWORD, Some(&bytes)) };
    if err.is_err() {
        Err(Error::from(err))
    } else {
        Ok(())
    }
}

fn read_reg_sz(root: HKEY, subkey: &str, name: &str) -> Option<String> {
    let w_sub = to_wide_null(subkey);
    let w_name = to_wide_null(name);
    let mut buf = [0u16; 128];
    let mut cb = (buf.len() * 2) as u32;
    let err = unsafe {
        RegGetValueW(
            root,
            PCWSTR(w_sub.as_ptr()),
            PCWSTR(w_name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut cb as *mut u32),
        )
    };
    if err.is_err() {
        return None;
    }
    let len = (cb as usize / 2).min(buf.len());
    let text = String::from_utf16_lossy(&buf[..len]);
    Some(text.trim_end_matches('\0').to_owned())
}

fn read_reg_dword(root: HKEY, subkey: &str, name: &str) -> Option<u32> {
    let w_sub = to_wide_null(subkey);
    let w_name = to_wide_null(name);
    let mut value = 0u32;
    let mut cb = 4u32;
    let err = unsafe {
        RegGetValueW(
            root,
            PCWSTR(w_sub.as_ptr()),
            PCWSTR(w_name.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut cb as *mut u32),
        )
    };
    (!err.is_err()).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pyn_clsids_of_every_generation_are_recognised() {
        assert!(is_pyn_clsid(&CLSID_PYN_TIP));
        assert!(is_pyn_clsid(&guids_for_generation(1).clsid));
        assert!(is_pyn_clsid(&guids_for_generation(0xffff).clsid));
        assert!(!is_pyn_clsid(&guids_for_generation(7).profile));
        assert!(!is_pyn_clsid(&GUID::zeroed()));
        // Microsoft Pinyin.
        let ms_pinyin = GUID::from_u128(0x81d4e9c9_1d3b_41bc_9e6c_4b40bf79e35e);
        assert!(!is_pyn_clsid(&ms_pinyin));
        assert_eq!(
            parse_guid(" {81D4E9C9-1D3B-41BC-9E6C-4B40BF79E35E} "),
            Some(ms_pinyin)
        );
        let g = guids_for_generation(3).profile;
        assert_eq!(parse_guid(&guid_to_braced_string(&g)), Some(g));
        assert_eq!(parse_guid("not a guid"), None);
    }

    #[test]
    fn keyboard_layout_handles_are_sign_extended() {
        assert_eq!(hkl_from_dword(0x0804_0804).0 as usize, 0x0804_0804);
        assert_eq!(hkl_from_dword(0xF0C0_0409).0 as isize, 0xF0C0_0409u32 as i32 as isize);
    }

    #[test]
    fn retired_categories_are_not_registered() {
        for retired in RETIRED_CATEGORIES {
            assert!(!CATEGORIES.contains(&retired));
        }
    }
}
