//! Per-process render endpoint routing through the undocumented `IAudioPolicyConfig`.
//!
//! Windows exposes this policy through the `Windows.Media.Internal.AudioPolicyConfig`
//! activation factory. The interface has no published header. Its vtable layout
//! is reconstructed from EarTrumpet and checked against SoundSwitch's native
//! slot indices. A missing or extra slot before the routing methods can make
//! a call dispatch to a neighbouring function at runtime.
//!
//! The caller gates this module behind the `app-routing` Cargo feature and
//! reports routing unavailable if the factory cannot be obtained. `AppRouter`
//! owns a COM interface pointer and stays on the audio core thread for its
//! entire lifetime.

// `#[interface]` accepts only doc attributes on its declarations. Keep the
// Windows names here so the slot order can be checked against the references.
#![allow(non_snake_case)]

use std::ffi::c_void;
use std::fmt;
use std::marker::PhantomData;

use tracing::{debug, warn};
use windows::Win32::Foundation::{E_INVALIDARG, E_UNEXPECTED};
use windows::Win32::Media::Audio::{eConsole, eMultimedia, eRender, EDataFlow, ERole};
use windows::Win32::System::WinRT::{
    RoGetActivationFactory, RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED,
};
// The macro refers to the parent vtable type unqualified.
use windows_core::{
    interface, Error as ComError, IUnknown, IUnknown_Vtbl, Ref, GUID, HRESULT, HSTRING,
};

const AUDIO_POLICY_CONFIG_CLASS: &str = "Windows.Media.Internal.AudioPolicyConfig";
const DEVICE_INTERFACE_PREFIX: &str = r"\\?\SWD#MMDEVAPI#";
const RENDER_INTERFACE_SUFFIX: &str = "#{e6327cad-dcec-4949-ae8a-991e976a79d2}";
/// The roles a write covers, in the order EarTrumpet writes them.
const WRITE_ROLES: [ERole; 2] = [eMultimedia, eConsole];
/// The roles a read tries, console first.
const READ_ROLES: [ERole; 2] = [eConsole, eMultimedia];

/// The three WinRT base slots after `IUnknown`.
///
/// The pinned `#[interface]` macro needs its own parent implementation trait
/// and vtable constructor. This private declaration supplies those for
/// `IInspectable` using its standard ABI. None of these methods is called here.
#[interface("af86e2e0-b12d-4c6a-9c5a-d7aa65101e90")]
// SAFETY: these three slots have the order and signatures of the standard
// `IInspectable` vtable following `IUnknown`.
unsafe trait IInspectable: IUnknown {
    fn GetIids(&self, count: *mut u32, iids: *mut *mut GUID) -> HRESULT;
    fn GetRuntimeClassName(&self, class_name: *mut HSTRING) -> HRESULT;
    fn GetTrustLevel(&self, trust_level: *mut i32) -> HRESULT;
}

// Both supported IIDs have the same layout. Declare the methods once so a
// slot cannot be added to one variant and omitted from the other.
macro_rules! audio_policy_interface {
    ($name:ident, $iid:literal) => {
        /// The undocumented interface used to persist per-process endpoints.
        ///
        /// EarTrumpet gives the method order for both IIDs. SoundSwitch indexes
        /// the three routing methods at the same absolute slots.
        ///
        /// | Slot | Method |
        /// |------|--------|
        /// | 0-2  | `IUnknown` (`QueryInterface`, `AddRef`, `Release`) |
        /// | 3    | `GetIids` |
        /// | 4    | `GetRuntimeClassName` |
        /// | 5    | `GetTrustLevel` |
        /// | 6    | `add_CtxVolumeChange` |
        /// | 7    | `remove_CtxVolumeChanged` |
        /// | 8    | `add_RingerVibrateStateChanged` |
        /// | 9    | `remove_RingerVibrateStateChange` |
        /// | 10   | `SetVolumeGroupGainForId` |
        /// | 11   | `GetVolumeGroupGainForId` |
        /// | 12   | `GetActiveVolumeGroupForEndpointId` |
        /// | 13   | `GetVolumeGroupsForEndpoint` |
        /// | 14   | `GetCurrentVolumeContext` |
        /// | 15   | `SetVolumeGroupMuteForId` |
        /// | 16   | `GetVolumeGroupMuteForId` |
        /// | 17   | `SetRingerVibrateState` |
        /// | 18   | `GetRingerVibrateState` |
        /// | 19   | `SetPreferredChatApplication` |
        /// | 20   | `ResetPreferredChatApplication` |
        /// | 21   | `GetPreferredChatApplication` |
        /// | 22   | `GetCurrentChatApplications` |
        /// | 23   | `add_ChatContextChanged` |
        /// | 24   | `remove_ChatContextChanged` |
        /// | 25   | `SetPersistedDefaultAudioEndpoint` |
        /// | 26   | `GetPersistedDefaultAudioEndpoint` |
        /// | 27   | `ClearAllPersistedApplicationDefaultEndpoints` |
        ///
        /// Slots 6-24 are placeholders with unknown signatures. Resonance
        /// calls slots 25 and 26. Slot 27 clears every application's override.
        #[interface($iid)]
        // SAFETY: the table asserts the native order for this IID. The 19
        // placeholders are never invoked. Dispatch through slots 25 and 26
        // relies on the asserted order and the HSTRING and enum ABIs below.
        unsafe trait $name: IInspectable {
            fn add_CtxVolumeChange(&self) -> HRESULT;
            fn remove_CtxVolumeChanged(&self) -> HRESULT;
            fn add_RingerVibrateStateChanged(&self) -> HRESULT;
            fn remove_RingerVibrateStateChange(&self) -> HRESULT;
            fn SetVolumeGroupGainForId(&self) -> HRESULT;
            fn GetVolumeGroupGainForId(&self) -> HRESULT;
            fn GetActiveVolumeGroupForEndpointId(&self) -> HRESULT;
            fn GetVolumeGroupsForEndpoint(&self) -> HRESULT;
            fn GetCurrentVolumeContext(&self) -> HRESULT;
            fn SetVolumeGroupMuteForId(&self) -> HRESULT;
            fn GetVolumeGroupMuteForId(&self) -> HRESULT;
            fn SetRingerVibrateState(&self) -> HRESULT;
            fn GetRingerVibrateState(&self) -> HRESULT;
            fn SetPreferredChatApplication(&self) -> HRESULT;
            fn ResetPreferredChatApplication(&self) -> HRESULT;
            fn GetPreferredChatApplication(&self) -> HRESULT;
            fn GetCurrentChatApplications(&self) -> HRESULT;
            fn add_ChatContextChanged(&self) -> HRESULT;
            fn remove_ChatContextChanged(&self) -> HRESULT;

            /// Slot 25. `Ref` borrows the by-value HSTRING handle for the call.
            /// The wrapper converts the native HRESULT to `Result<()>`.
            fn SetPersistedDefaultAudioEndpoint(
                &self,
                process_id: u32,
                flow: EDataFlow,
                role: ERole,
                device_id: Ref<'_, HSTRING>,
            ) -> windows_core::Result<()>;
            /// Slot 26. The caller owns the returned HSTRING.
            fn GetPersistedDefaultAudioEndpoint(
                &self,
                process_id: u32,
                flow: EDataFlow,
                role: ERole,
                device_id: *mut HSTRING,
            ) -> windows_core::Result<()>;
            /// Slot 27. Never called by the per-process clear operation.
            fn ClearAllPersistedApplicationDefaultEndpoints(&self) -> HRESULT;
        }
    };
}

audio_policy_interface!(IAudioPolicyConfig, "ab3d4648-e242-459f-b02f-541c70306324");
audio_policy_interface!(
    IAudioPolicyConfigDownlevel,
    "2a59116d-6c4f-45e0-a74f-707e3fef9258"
);

// Check the generated slot counts. These checks cannot verify the native order.
const _: () = {
    let pointer = size_of::<*const c_void>();
    assert!(size_of::<IInspectable_Vtbl>() == 6 * pointer);
    assert!(size_of::<IAudioPolicyConfig_Vtbl>() == 28 * pointer);
    assert!(size_of::<IAudioPolicyConfigDownlevel_Vtbl>() == 28 * pointer);
};

enum Policy {
    Modern(IAudioPolicyConfig),
    Downlevel(IAudioPolicyConfigDownlevel),
}

/// The Windows audio policy factory could not be obtained on this thread.
#[derive(Debug)]
pub struct RoutingUnavailable;

impl fmt::Display for RoutingUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("routing unavailable")
    }
}

impl std::error::Error for RoutingUnavailable {}

/// Balances WinRT initialisation on the thread that performed it.
struct WinRtGuard(PhantomData<*mut ()>);

impl Drop for WinRtGuard {
    fn drop(&mut self) {
        // SAFETY: the guard exists only after successful `RoInitialize`, and
        // its marker keeps it on the same thread. The policy field drops first.
        unsafe { RoUninitialize() };
    }
}

/// Owner of the per-process audio policy factory. Its COM pointer makes it
/// neither `Send` nor `Sync`.
pub struct AppRouter {
    policy: Policy,
    _winrt: WinRtGuard,
}

impl AppRouter {
    /// Probe for the factory on the audio core's MTA thread, trying the Windows
    /// 10 21H2 and Windows 11 IID first, then the older IID. Activation confirms
    /// the class and IID are available. Real calls are needed to verify the ABI.
    pub fn new() -> Result<Self, RoutingUnavailable> {
        // SAFETY: requests the audio core's existing apartment model. Every
        // success, including S_FALSE, is paired with the guard's uninitialise.
        unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.map_err(|error| {
            warn!(%error, "WinRT initialisation failed for per-app routing");
            RoutingUnavailable
        })?;
        let winrt = WinRtGuard(PhantomData);

        let class_name = HSTRING::from(AUDIO_POLICY_CONFIG_CLASS);
        // SAFETY: WinRT is initialised on this thread and `class_name` lives
        // through both calls. Each typed call requests its own IID and returns
        // an owned COM pointer that is released before `winrt` is dropped.
        let policy = unsafe {
            RoGetActivationFactory::<IAudioPolicyConfig>(&class_name)
                .map(Policy::Modern)
                .or_else(|modern| {
                    RoGetActivationFactory::<IAudioPolicyConfigDownlevel>(&class_name)
                        .map(Policy::Downlevel)
                        .map_err(|downlevel| {
                            warn!(%modern, %downlevel, "audio policy activation failed for both IIDs");
                            RoutingUnavailable
                        })
                })?
        };
        Ok(Self {
            policy,
            _winrt: winrt,
        })
    }

    /// Persist the render endpoint for the process's multimedia and console roles.
    pub fn set_process_endpoint(&self, pid: u32, endpoint_id: &str) -> windows::core::Result<()> {
        if endpoint_id.is_empty() {
            return Err(ComError::new(E_INVALIDARG, "expected a render endpoint ID"));
        }
        self.write_endpoint(pid, &HSTRING::from(device_interface_path(endpoint_id)))
    }

    /// Clear the process's console and multimedia render overrides.
    pub fn clear_process_endpoint(&self, pid: u32) -> windows::core::Result<()> {
        self.write_endpoint(pid, &HSTRING::new())
    }

    /// Read the persisted render override, preferring console if both roles
    /// have a value. Two empty HSTRINGs yield `None`. Windows errors propagate.
    pub fn process_endpoint(&self, pid: u32) -> windows::core::Result<Option<String>> {
        for role in READ_ROLES {
            let mut device_id = HSTRING::new();
            // SAFETY: the factory stays on its owning thread. The out pointer
            // refers to an empty HSTRING on the stack. When Windows writes an
            // owned handle into it, Rust drops that handle when it goes out of
            // scope. Both IIDs put the getter in slot 26.
            unsafe {
                match &self.policy {
                    Policy::Modern(policy) => {
                        policy.GetPersistedDefaultAudioEndpoint(pid, eRender, role, &mut device_id)
                    }
                    Policy::Downlevel(policy) => {
                        policy.GetPersistedDefaultAudioEndpoint(pid, eRender, role, &mut device_id)
                    }
                }
            }?;
            if !device_id.is_empty() {
                let path = String::try_from(&device_id).map_err(|_| {
                    ComError::new(E_UNEXPECTED, "render endpoint path is not valid UTF-16")
                })?;
                let endpoint_id =
                    endpoint_id_from_device_interface_path(&path).ok_or_else(|| {
                        ComError::new(E_UNEXPECTED, "unexpected render endpoint path")
                    })?;
                return Ok(Some(endpoint_id.to_owned()));
            }
        }
        Ok(None)
    }

    /// Attempt both roles even after a failure and return the first error.
    fn write_endpoint(&self, pid: u32, device_id: &HSTRING) -> windows::core::Result<()> {
        let mut first_error = None;
        for role in WRITE_ROLES {
            // SAFETY: the factory stays on its owning thread. `device_id`
            // remains alive throughout the call and `Ref` passes its handle
            // by value without transferring ownership. `EDataFlow` and
            // `ERole` are transparent i32 wrappers. The setter is slot 25.
            let result = unsafe {
                match &self.policy {
                    Policy::Modern(policy) => policy.SetPersistedDefaultAudioEndpoint(
                        pid,
                        eRender,
                        role,
                        Ref::from(device_id),
                    ),
                    Policy::Downlevel(policy) => policy.SetPersistedDefaultAudioEndpoint(
                        pid,
                        eRender,
                        role,
                        Ref::from(device_id),
                    ),
                }
            };
            match result {
                Ok(()) => debug!(?role, "per-process render endpoint policy written"),
                Err(error) => {
                    warn!(?role, %error, "SetPersistedDefaultAudioEndpoint failed for this role");
                    first_error.get_or_insert(error);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

/// Wrap a plain MMDevice endpoint ID as the WinRT render device-interface path.
fn device_interface_path(endpoint_id: &str) -> String {
    format!("{DEVICE_INTERFACE_PREFIX}{endpoint_id}{RENDER_INTERFACE_SUFFIX}")
}

/// Recover a nonempty MMDevice endpoint ID from a render device-interface path.
fn endpoint_id_from_device_interface_path(path: &str) -> Option<&str> {
    let endpoint_id = path
        .strip_prefix(DEVICE_INTERFACE_PREFIX)?
        .strip_suffix(RENDER_INTERFACE_SUFFIX)?;
    (!endpoint_id.is_empty()).then_some(endpoint_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENDPOINT_ID: &str = "{0.0.0.00000000}.{11111111-2222-3333-4444-555555555555}";
    const DEVICE_PATH: &str = r"\\?\SWD#MMDEVAPI#{0.0.0.00000000}.{11111111-2222-3333-4444-555555555555}#{e6327cad-dcec-4949-ae8a-991e976a79d2}";

    #[test]
    fn device_interface_path_wraps_the_plain_id() {
        assert_eq!(device_interface_path(ENDPOINT_ID), DEVICE_PATH);
    }

    #[test]
    fn device_interface_path_round_trips_the_plain_id() {
        let path = device_interface_path(ENDPOINT_ID);
        assert_eq!(
            endpoint_id_from_device_interface_path(&path),
            Some(ENDPOINT_ID)
        );
    }

    #[test]
    fn inverse_requires_a_nonempty_id_and_both_render_path_markers() {
        for path in [
            "",
            &device_interface_path(""),
            &format!("{DEVICE_INTERFACE_PREFIX}{ENDPOINT_ID}"),
            &format!("{ENDPOINT_ID}{RENDER_INTERFACE_SUFFIX}"),
        ] {
            assert_eq!(endpoint_id_from_device_interface_path(path), None);
        }
    }

    /// A capture device's path carries another interface class and is never
    /// taken for a render endpoint; matching is exact, so a differently cased
    /// prefix is refused rather than guessed at.
    #[test]
    fn inverse_refuses_capture_paths_and_altered_markers() {
        let capture = format!(
            "{DEVICE_INTERFACE_PREFIX}{ENDPOINT_ID}#{{2eef81be-33fa-4800-9670-1cd474972c3f}}"
        );
        assert_eq!(endpoint_id_from_device_interface_path(&capture), None);
        let lower = DEVICE_PATH.replace("MMDEVAPI", "mmdevapi");
        assert_eq!(endpoint_id_from_device_interface_path(&lower), None);
    }

    #[test]
    fn writes_cover_both_render_roles_and_reads_try_console_first() {
        assert_eq!(WRITE_ROLES, [eMultimedia, eConsole]);
        assert_eq!(READ_ROLES, [eConsole, eMultimedia]);
    }
}
