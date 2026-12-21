//! CoreAudio pieces behind lowering output and hearing the browser: the
//! default output's channel volumes, a private aggregate device over a
//! process tap, and the "System Audio Recording" consent taps need.
//!
//! Adapted from Hex (https://github.com/anomalyco/hex), MIT License,
//! Copyright (c) 2026 Christopher Langton.
use std::ffi::{c_void, CStr};
use std::mem::{offset_of, size_of};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use anyhow::{anyhow, Result};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool};
use objc2_core_audio::{
    kAudioAggregateDeviceIsPrivateKey, kAudioAggregateDeviceNameKey,
    kAudioAggregateDeviceTapAutoStartKey, kAudioAggregateDeviceTapListKey,
    kAudioAggregateDeviceUIDKey, kAudioHardwarePropertyDefaultOutputDevice,
    kAudioObjectPropertyElementMain, kAudioObjectPropertyName, kAudioObjectPropertyScopeGlobal,
    kAudioObjectPropertyScopeOutput, kAudioObjectSystemObject, kAudioSubTapDriftCompensationKey,
    kAudioSubTapUIDKey, AudioHardwareCreateAggregateDevice, AudioObjectGetPropertyData,
    AudioObjectGetPropertyDataSize, AudioObjectID, AudioObjectIsPropertySettable,
    AudioObjectPropertyAddress, AudioObjectSetPropertyData,
};
use objc2_core_audio_types::{AudioBuffer, AudioBufferList};
use objc2_core_foundation::{CFDictionary, CFRetained, CFString};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString};

use super::output_ducking::Volume;

pub(crate) fn read_property<T: Copy + Default>(
    object: u32,
    mut address: AudioObjectPropertyAddress,
) -> Option<T> {
    let mut size = size_of::<T>() as u32;
    let mut value = T::default();
    // SAFETY: All pointers reference initialized, correctly sized stack values.
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&mut address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut value).cast::<c_void>(),
        )
    };
    (status == 0 && size as usize == size_of::<T>()).then_some(value)
}

pub(crate) fn default_output_device() -> Option<u32> {
    let address = AudioObjectPropertyAddress {
        mSelector: kAudioHardwarePropertyDefaultOutputDevice,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    read_property::<u32>(kAudioObjectSystemObject as u32, address).filter(|&device| device != 0)
}

pub(crate) fn device_name(device: u32) -> Option<String> {
    let mut address = AudioObjectPropertyAddress {
        mSelector: kAudioObjectPropertyName,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut raw: *const CFString = std::ptr::null();
    let mut size = size_of::<*const CFString>() as u32;
    // SAFETY: CoreAudio writes one retained CFStringRef into `raw`.
    let status = unsafe {
        AudioObjectGetPropertyData(
            device,
            NonNull::from(&mut address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut raw).cast::<c_void>(),
        )
    };
    if status != 0 || size as usize != size_of::<*const CFString>() {
        return None;
    }
    // SAFETY: The property returns a +1 reference we now own.
    let name = unsafe { CFRetained::from_raw(NonNull::new(raw.cast_mut())?) };
    Some(name.to_string())
}

/// The output's channel volumes as `DuckOutput` would lower them.
pub(crate) fn output_volumes(device: u32) -> Option<Vec<f32>> {
    DuckOutput::for_device(device)?.read()
}

fn address(selector: [u8; 4], element: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: u32::from_be_bytes(selector),
        mScope: kAudioObjectPropertyScopeOutput,
        mElement: element,
    }
}

/// The default output's channel volumes, or its master volume when channels
/// cannot be set separately.
pub(crate) struct DuckOutput {
    device: u32,
    elements: Vec<u32>,
}

impl DuckOutput {
    /// None when the output has no volume Handy can lower and restore (HDMI,
    /// AirPlay, some USB interfaces).
    pub(crate) fn current() -> Option<Self> {
        Self::for_device(default_output_device()?)
    }

    fn for_device(device: u32) -> Option<Self> {
        let mut property = address(*b"slay", 0); // stream configuration
        let mut bytes = 0;
        // SAFETY: The property address and size point to initialized stack values.
        if unsafe {
            AudioObjectGetPropertyDataSize(
                device,
                NonNull::from(&mut property),
                0,
                std::ptr::null(),
                NonNull::from(&mut bytes),
            )
        } != 0
            || !(size_of::<AudioBufferList>() as u32..=65536).contains(&bytes)
        {
            return None;
        }
        // u64 storage gives AudioBufferList and its pointer fields their required alignment.
        let mut storage = vec![0u64; (bytes as usize).div_ceil(8)];
        // SAFETY: Storage is aligned and has at least the size reported by CoreAudio.
        if unsafe {
            AudioObjectGetPropertyData(
                device,
                NonNull::from(&mut property),
                0,
                std::ptr::null(),
                NonNull::from(&mut bytes),
                NonNull::new(storage.as_mut_ptr())?.cast(),
            )
        } != 0
        {
            return None;
        }
        if bytes as usize > storage.len() * size_of::<u64>()
            || (bytes as usize) < size_of::<AudioBufferList>()
        {
            return None;
        }
        // SAFETY: The successful property read initialized the header within storage.
        let count =
            unsafe { (*(storage.as_ptr().cast::<AudioBufferList>())).mNumberBuffers } as usize;
        let offset = offset_of!(AudioBufferList, mBuffers);
        if offset + count.checked_mul(size_of::<AudioBuffer>())? > bytes as usize {
            return None;
        }
        // SAFETY: The bounds above cover every buffer, and offset preserves alignment.
        let buffers = unsafe {
            std::slice::from_raw_parts(
                storage
                    .as_ptr()
                    .cast::<u8>()
                    .add(offset)
                    .cast::<AudioBuffer>(),
                count,
            )
        };
        let channels = buffers
            .iter()
            .try_fold(0u32, |sum, b| sum.checked_add(b.mNumberChannels))?;
        if channels > 256 {
            return None;
        }
        let separate = Self {
            device,
            elements: (1..=channels).collect(),
        };
        if channels > 0 && separate.writable() && separate.read().is_some() {
            return Some(separate);
        }
        // A master write must not destroy a readable balance we cannot restore individually.
        if separate
            .elements
            .iter()
            .any(|&element| read_property::<f32>(device, address(*b"volm", element)).is_some())
        {
            return None;
        }
        let master = Self {
            device,
            elements: vec![0],
        };
        (master.writable() && master.read().is_some()).then_some(master)
    }

    fn writable(&self) -> bool {
        self.elements.iter().all(|&element| {
            let mut property = address(*b"volm", element);
            let mut settable: u8 = 0;
            // SAFETY: Both output pointers refer to initialized, correctly typed values.
            unsafe {
                AudioObjectIsPropertySettable(
                    self.device,
                    NonNull::from(&mut property),
                    NonNull::from(&mut settable),
                ) == 0
                    && settable != 0
            }
        })
    }
}

impl Volume for DuckOutput {
    fn read(&self) -> Option<Vec<f32>> {
        self.elements
            .iter()
            .map(|&element| {
                read_property::<f32>(self.device, address(*b"volm", element))
                    .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
            })
            .collect()
    }

    fn write(&mut self, values: &[f32]) -> bool {
        let mut success = true;
        for (&element, &value) in self.elements.iter().zip(values) {
            let mut property = address(*b"volm", element);
            let mut value = value;
            // SAFETY: The scalar and property are initialized and correctly sized.
            success &= unsafe {
                AudioObjectSetPropertyData(
                    self.device,
                    NonNull::from(&mut property),
                    0,
                    std::ptr::null(),
                    size_of::<f32>() as u32,
                    NonNull::from(&mut value).cast(),
                ) == 0
            };
        }
        success
    }
}

fn object<T: objc2::Message>(value: Retained<T>) -> Retained<AnyObject> {
    // SAFETY: Every Objective-C object is an `AnyObject`.
    unsafe { Retained::cast_unchecked(value) }
}

/// A private aggregate device that reads one process tap. `uid` must differ
/// for each concurrent tap of this process.
pub(crate) fn create_tap_aggregate(
    tap_uid: &NSString,
    name: &str,
    uid: &str,
) -> Result<AudioObjectID> {
    fn key(name: &CStr) -> Retained<NSString> {
        NSString::from_str(name.to_str().unwrap_or_default())
    }
    let sub_tap: Retained<NSDictionary<NSString, AnyObject>> = NSDictionary::from_retained_objects(
        &[
            &*key(kAudioSubTapUIDKey),
            &*key(kAudioSubTapDriftCompensationKey),
        ],
        &[
            object(NSString::from_str(&tap_uid.to_string())),
            object(NSNumber::new_bool(true)),
        ],
    );
    let taps = NSArray::from_retained_slice(&[sub_tap]);
    let description: Retained<NSDictionary<NSString, AnyObject>> =
        NSDictionary::from_retained_objects(
            &[
                &*key(kAudioAggregateDeviceNameKey),
                &*key(kAudioAggregateDeviceUIDKey),
                &*key(kAudioAggregateDeviceIsPrivateKey),
                &*key(kAudioAggregateDeviceTapAutoStartKey),
                &*key(kAudioAggregateDeviceTapListKey),
            ],
            &[
                object(NSString::from_str(name)),
                object(NSString::from_str(uid)),
                object(NSNumber::new_bool(true)),
                object(NSNumber::new_bool(true)),
                object(taps),
            ],
        );
    let mut aggregate: AudioObjectID = 0;
    // SAFETY: NSDictionary is toll-free bridged to CFDictionary.
    let dictionary: &CFDictionary =
        unsafe { &*(Retained::as_ptr(&description) as *const CFDictionary) };
    check(
        unsafe { AudioHardwareCreateAggregateDevice(dictionary, NonNull::from(&mut aggregate)) },
        "could not create the browser level device",
    )?;
    Ok(aggregate)
}

pub(crate) fn check(status: i32, context: &str) -> Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(anyhow!("{context} (OSStatus {status})"))
    }
}

/// macOS "System Audio Recording" consent (TCC `kTCCServiceAudioCapture`),
/// which process taps need. Without it, a tap opens the macOS dialog, and a
/// dialog must never open while you dictate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SystemAudioAuthorization {
    Granted,
    Denied,
    NotDetermined,
    /// The private TCC query is unavailable.
    Unknown,
}

impl SystemAudioAuthorization {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Granted => "granted",
            Self::Denied => "denied",
            Self::NotDetermined => "not_determined",
            Self::Unknown => "unknown",
        }
    }
}

type TccPreflight = unsafe extern "C" fn(*const c_void, *const c_void) -> i32;
type TccRequest = unsafe extern "C" fn(*const c_void, *const c_void, *mut c_void);

struct Tcc {
    preflight: TccPreflight,
    request: TccRequest,
}

fn tcc() -> Option<&'static Tcc> {
    static TCC: OnceLock<Option<Tcc>> = OnceLock::new();
    TCC.get_or_init(|| {
        // SAFETY: dlopen/dlsym of a system framework; symbols are checked.
        unsafe {
            let handle = libc::dlopen(
                c"/System/Library/PrivateFrameworks/TCC.framework/Versions/A/TCC".as_ptr(),
                libc::RTLD_NOW,
            );
            if handle.is_null() {
                return None;
            }
            let preflight = libc::dlsym(handle, c"TCCAccessPreflight".as_ptr());
            let request = libc::dlsym(handle, c"TCCAccessRequest".as_ptr());
            if preflight.is_null() || request.is_null() {
                return None;
            }
            Some(Tcc {
                preflight: std::mem::transmute::<*mut c_void, TccPreflight>(preflight),
                request: std::mem::transmute::<*mut c_void, TccRequest>(request),
            })
        }
    })
    .as_ref()
}

fn audio_capture_service() -> CFRetained<CFString> {
    CFString::from_static_str("kTCCServiceAudioCapture")
}

pub(crate) fn system_audio_authorization() -> SystemAudioAuthorization {
    let Some(tcc) = tcc() else {
        return SystemAudioAuthorization::Unknown;
    };
    let service = audio_capture_service();
    // SAFETY: A CFString service name and no options.
    let result =
        unsafe { (tcc.preflight)((&*service as *const CFString).cast(), std::ptr::null()) };
    match result {
        0 => SystemAudioAuthorization::Granted,
        1 => SystemAudioAuthorization::Denied,
        _ => SystemAudioAuthorization::NotDetermined,
    }
}

static SYSTEM_AUDIO_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Shows the macOS System Audio Recording prompt when consent is undecided.
/// Only ever called from a click in settings. Returns whether a prompt was
/// requested.
pub(crate) fn request_system_audio_access() -> bool {
    if system_audio_authorization() != SystemAudioAuthorization::NotDetermined
        || SYSTEM_AUDIO_REQUESTED.swap(true, Ordering::Relaxed)
    {
        return false;
    }
    let Some(tcc) = tcc() else {
        return false;
    };
    let service = audio_capture_service();
    let completion = RcBlock::new(|granted: Bool| {
        log::info!(
            "System Audio Recording consent answered: granted={}",
            granted.as_bool()
        );
    });
    // SAFETY: TCC copies the completion block before returning.
    unsafe {
        (tcc.request)(
            (&*service as *const CFString).cast(),
            std::ptr::null(),
            RcBlock::as_ptr(&completion).cast(),
        );
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read-only: prints the default output and its volumes.
    #[test]
    #[ignore = "reads this Mac's live output device"]
    fn live_reads_the_default_output() {
        let device = default_output_device().expect("an output device");
        eprintln!(
            "output {:?}: volumes {:?}, lowerable {}",
            device_name(device),
            output_volumes(device),
            DuckOutput::current().is_some()
        );
        eprintln!("system audio: {:?}", system_audio_authorization());
    }
}
