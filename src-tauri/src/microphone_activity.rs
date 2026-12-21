//! Which applications hold the microphone or play sound right now, and which
//! of them are call apps and browsers. Applications are keyed by macOS bundle
//! identifiers.
//!
//! Adapted from Hex (https://github.com/anomalyco/hex), MIT License,
//! Copyright (c) 2026 Christopher Langton.

use serde::Serialize;

#[cfg(target_os = "macos")]
pub(crate) use macos::{active_microphone_applications, browser_process_objects, BrowserProcesses};

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ActiveApplication {
    pub pid: i32,
    pub bundle_id: String,
    pub name: String,
}

impl ActiveApplication {
    pub fn is_browser(&self) -> bool {
        is_browser_id(self.canonical_bundle_id())
    }

    /// A call or meeting app (browsers excluded: a browser may host a call,
    /// but it plays music too).
    pub fn is_call_app(&self) -> bool {
        matches!(
            self.canonical_bundle_id(),
            Some(
                "us.zoom.xos"
                    | "com.microsoft.teams2"
                    | "com.tinyspeck.slackmacgap"
                    | "com.apple.FaceTime"
            )
        )
    }

    pub fn canonical_bundle_id(&self) -> Option<&'static str> {
        canonical_bundle_id_for(&self.bundle_id, Some(&self.name))
    }

    fn kind(&self) -> &'static str {
        if self.is_call_app() {
            "call"
        } else if self.is_browser() {
            "browser"
        } else {
            "other"
        }
    }

    fn dedup_key(&self) -> &str {
        self.canonical_bundle_id().unwrap_or(&self.bundle_id)
    }
}

/// One entry per application: a call app's helpers and windows hold the
/// microphone as one.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn deduplicated(mut applications: Vec<ActiveApplication>) -> Vec<ActiveApplication> {
    applications.sort_by(|left, right| left.dedup_key().cmp(right.dedup_key()));
    applications.dedup_by(|left, right| left.dedup_key() == right.dedup_key());
    applications
}

fn is_browser_id(canonical_bundle_id: Option<&str>) -> bool {
    matches!(
        canonical_bundle_id,
        Some(
            "com.google.Chrome"
                | "com.brave.Browser"
                | "com.apple.Safari"
                | "org.mozilla.firefox"
                | "com.microsoft.edgemac"
        )
    )
}

/// One of the browsers Handy knows, or one of their audio helpers.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn browser_bundle(bundle_id: &str, name: Option<&str>) -> bool {
    is_browser_id(canonical_bundle_id_for(bundle_id, name))
}

fn canonical_bundle_id_for(bundle_id: &str, name: Option<&str>) -> Option<&'static str> {
    let bundle = bundle_id.to_ascii_lowercase();
    if bundle == "com.apple.webkit.gpu" {
        return name
            .is_some_and(|name| name.to_ascii_lowercase().starts_with("safari"))
            .then_some("com.apple.Safari");
    }
    [
        ("us.zoom.xos", "us.zoom.xos"),
        ("us.zoom.cpthost", "us.zoom.xos"),
        ("us.zoom.caphost", "us.zoom.xos"),
        ("us.zoom.aomhost", "us.zoom.xos"),
        ("us.zoom.zoomcefhelper", "us.zoom.xos"),
        ("us.zoom.zccimeetinghost", "us.zoom.xos"),
        ("us.zoom.zoomphone", "us.zoom.xos"),
        ("us.zoom.zoomhybridconf", "us.zoom.xos"),
        ("com.microsoft.teams2", "com.microsoft.teams2"),
        ("com.microsoft.teams", "com.microsoft.teams2"),
        ("com.tinyspeck.slackmacgap", "com.tinyspeck.slackmacgap"),
        ("com.apple.facetime", "com.apple.FaceTime"),
        ("com.google.chrome", "com.google.Chrome"),
        ("com.brave.browser", "com.brave.Browser"),
        ("com.apple.safari", "com.apple.Safari"),
        ("org.mozilla.firefox", "org.mozilla.firefox"),
        ("org.mozilla.plugincontainer", "org.mozilla.firefox"),
        ("com.microsoft.edgemac", "com.microsoft.edgemac"),
    ]
    .iter()
    .find_map(|(prefix, canonical)| {
        bundle
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
            .then_some(*canonical)
    })
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn canonical_application_name(canonical_bundle_id: &str) -> Option<&'static str> {
    match canonical_bundle_id {
        "us.zoom.xos" => Some("zoom.us"),
        "com.microsoft.teams2" => Some("Microsoft Teams"),
        "com.tinyspeck.slackmacgap" => Some("Slack"),
        "com.apple.FaceTime" => Some("FaceTime"),
        "com.google.Chrome" => Some("Google Chrome"),
        "com.brave.Browser" => Some("Brave Browser"),
        "com.apple.Safari" => Some("Safari"),
        "org.mozilla.firefox" => Some("Firefox"),
        "com.microsoft.edgemac" => Some("Microsoft Edge"),
        _ => None,
    }
}

/* ---------- `handy --microphone-apps` ------------------------------------ */

#[derive(Serialize)]
struct ReportApp {
    pid: i32,
    bundle_id: String,
    name: String,
    /// "call", "browser" or "other".
    kind: &'static str,
}

impl From<ActiveApplication> for ReportApp {
    fn from(app: ActiveApplication) -> Self {
        Self {
            kind: app.kind(),
            pid: app.pid,
            bundle_id: app.bundle_id,
            name: app.name,
        }
    }
}

#[derive(Serialize)]
struct OutputDevice {
    name: Option<String>,
    /// Channel volumes, 0..1.
    volume: Option<Vec<f32>>,
}

#[derive(Serialize)]
struct Report {
    /// Apps capturing from a microphone right now (Handy excluded).
    microphone_apps: Vec<ReportApp>,
    /// Apps with an open audio output right now (Handy excluded). An open
    /// output is not always audible: browsers keep theirs open a few seconds
    /// after a pause.
    output_apps: Vec<ReportApp>,
    output_device: Option<OutputDevice>,
    /// True when a call app holds the microphone: a test recording would mute
    /// or lower that call.
    call_in_progress: bool,
}

/// `handy --microphone-apps [--json]`: who holds the microphone and plays
/// sound right now, for a check before a test recording. Reads only; never
/// opens the microphone. Returns the process exit code.
pub fn print_report(json: bool) -> i32 {
    #[cfg(target_os = "macos")]
    let gathered = macos::active_microphone_applications().and_then(|mic| {
        macos::active_output_applications().map(|out| (mic, out, macos::output_device()))
    });
    #[cfg(not(target_os = "macos"))]
    let gathered: anyhow::Result<(
        Vec<ActiveApplication>,
        Vec<ActiveApplication>,
        Option<OutputDevice>,
    )> = Err(anyhow::anyhow!(
        "--microphone-apps is only available on macOS"
    ));

    let (mic, out, output_device) = match gathered {
        Ok(gathered) => gathered,
        Err(error) => {
            eprintln!("error: {error}");
            return 1;
        }
    };
    let call_in_progress = mic.iter().any(ActiveApplication::is_call_app);
    let report = Report {
        microphone_apps: mic.into_iter().map(ReportApp::from).collect(),
        output_apps: out.into_iter().map(ReportApp::from).collect(),
        output_device,
        call_in_progress,
    };
    if json {
        match serde_json::to_string_pretty(&report) {
            Ok(s) => println!("{s}"),
            Err(error) => {
                eprintln!("error: {error}");
                return 1;
            }
        }
        return 0;
    }
    let list = |apps: &[ReportApp]| {
        if apps.is_empty() {
            "none".to_string()
        } else {
            apps.iter()
                .map(|app| format!("{} [{}]", app.name, app.kind))
                .collect::<Vec<_>>()
                .join(", ")
        }
    };
    println!("Microphone: {}", list(&report.microphone_apps));
    println!("Playing:    {}", list(&report.output_apps));
    if let Some(device) = &report.output_device {
        println!(
            "Output:     {} (volume {})",
            device.name.as_deref().unwrap_or("unknown"),
            device
                .volume
                .as_ref()
                .map(|v| v
                    .iter()
                    .map(|c| format!("{c:.2}"))
                    .collect::<Vec<_>>()
                    .join("/"))
                .unwrap_or_else(|| "unknown".into())
        );
    }
    if report.call_in_progress {
        println!("A call app holds the microphone.");
    }
    0
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::ptr::NonNull;

    use anyhow::{anyhow, Result};
    use objc2_app_kit::NSRunningApplication;
    use objc2_core_audio::{
        kAudioHardwarePropertyProcessObjectList, kAudioObjectPropertyElementMain,
        kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject, kAudioProcessPropertyBundleID,
        kAudioProcessPropertyIsRunningInput, kAudioProcessPropertyIsRunningOutput,
        kAudioProcessPropertyPID, AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize,
        AudioObjectID, AudioObjectPropertyAddress, AudioObjectPropertySelector,
    };
    use objc2_core_foundation::{CFRetained, CFString};
    use objc2_foundation::NSString;

    use super::{
        browser_bundle, canonical_application_name, canonical_bundle_id_for, deduplicated,
        ActiveApplication, OutputDevice,
    };

    /// Which browser processes to hear.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum BrowserProcesses {
        /// Only those with open output; unknown counts as open.
        Playing,
        All,
    }

    impl BrowserProcesses {
        fn includes(self, running_output: Option<bool>) -> bool {
            match self {
                Self::Playing => running_output.unwrap_or(true),
                Self::All => true,
            }
        }
    }

    /// The Core Audio process objects of the running browsers, Handy excluded.
    pub(crate) fn browser_process_objects(which: BrowserProcesses) -> Result<Vec<AudioObjectID>> {
        objc2::rc::autoreleasepool(|_| {
            let own_pid = std::process::id() as i32;
            let process_objects = property_vec::<AudioObjectID>(
                kAudioObjectSystemObject as AudioObjectID,
                kAudioHardwarePropertyProcessObjectList,
            )?;
            Ok(process_objects
                .into_iter()
                .filter(|&process_object| {
                    let Ok(pid) = property_value::<i32>(process_object, kAudioProcessPropertyPID)
                    else {
                        return false;
                    };
                    let Some(bundle_id) =
                        property_cf_string(process_object, kAudioProcessPropertyBundleID)
                    else {
                        return false;
                    };
                    // Safari plays through a WebKit process told apart only by its name.
                    let name = if bundle_id.eq_ignore_ascii_case("com.apple.WebKit.GPU") {
                        running_application_info(pid).and_then(|(_, name)| name)
                    } else {
                        None
                    };
                    pid != own_pid
                        && browser_bundle(&bundle_id, name.as_deref())
                        && which.includes(
                            property_value::<u32>(
                                process_object,
                                kAudioProcessPropertyIsRunningOutput,
                            )
                            .ok()
                            .map(|running| running != 0),
                        )
                })
                .collect())
        })
    }

    fn is_helper_bundle_id(bundle_id: &str) -> bool {
        let lower = bundle_id.to_ascii_lowercase();
        lower.ends_with(".helper")
            || lower.contains(".helper.")
            || matches!(
                lower.as_str(),
                "com.apple.webkit.gpu"
                    | "us.zoom.cpthost"
                    | "us.zoom.caphost"
                    | "us.zoom.aomhost"
                    | "us.zoom.zoomcefhelper"
                    | "us.zoom.zccimeetinghost"
                    | "org.mozilla.plugincontainer"
            )
    }

    fn display_name(bundle_id: &str, localized_name: Option<String>) -> String {
        if !is_helper_bundle_id(bundle_id) {
            if let Some(name) = localized_name.as_ref().filter(|name| !name.is_empty()) {
                return name.clone();
            }
        }
        if let Some(name) = canonical_bundle_id_for(bundle_id, localized_name.as_deref())
            .and_then(canonical_application_name)
        {
            return name.to_string();
        }
        localized_name
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| bundle_id.to_string())
    }

    pub(super) fn resolve_application_with(
        pid: i32,
        audio_bundle_id: Option<String>,
        mut lookup_running_app: impl FnMut(i32) -> Option<(String, Option<String>)>,
        mut lookup_parent_pid: impl FnMut(i32) -> Option<i32>,
        mut lookup_running_by_bundle: impl FnMut(&str) -> Option<(i32, String)>,
    ) -> Option<ActiveApplication> {
        let direct = lookup_running_app(pid);
        if let Some((bundle_id, name)) = &direct {
            if !is_helper_bundle_id(bundle_id) {
                return Some(ActiveApplication {
                    pid,
                    name: display_name(bundle_id, name.clone()),
                    bundle_id: bundle_id.clone(),
                });
            }
        }

        // Chromium and Electron run microphone input in a sandboxed utility
        // process (`audio.mojom.AudioService`) that does not register with
        // LaunchServices, so `NSRunningApplication(processIdentifier:)` returns
        // nil for the helper PID while its parent process is the host app.
        let mut current_pid = pid;
        for _ in 0..4 {
            let Some(parent) = lookup_parent_pid(current_pid) else {
                break;
            };
            if let Some((parent_bundle, parent_name)) = lookup_running_app(parent) {
                let matches_audio_bundle = audio_bundle_id.as_deref().is_none_or(|audio_bundle| {
                    is_helper_bundle_id(audio_bundle)
                        || audio_bundle.eq_ignore_ascii_case(&parent_bundle)
                        || (canonical_bundle_id_for(audio_bundle, None).is_some()
                            && canonical_bundle_id_for(audio_bundle, None)
                                == canonical_bundle_id_for(&parent_bundle, parent_name.as_deref()))
                });
                if !is_helper_bundle_id(&parent_bundle) && matches_audio_bundle {
                    return Some(ActiveApplication {
                        pid: parent,
                        name: display_name(&parent_bundle, parent_name),
                        bundle_id: parent_bundle,
                    });
                }
            }
            current_pid = parent;
        }

        if audio_bundle_id.as_deref() == Some("com.apple.avconferenced") {
            let (facetime_pid, facetime_name) = lookup_running_by_bundle("com.apple.FaceTime")?;
            return Some(ActiveApplication {
                pid: facetime_pid,
                bundle_id: "com.apple.FaceTime".into(),
                name: facetime_name,
            });
        }

        let (bundle_id, localized_name) = match (direct, audio_bundle_id) {
            (Some((bundle_id, name)), _) => (bundle_id, name),
            (None, Some(bundle_id)) => (bundle_id, None),
            (None, None) => return None,
        };

        if is_helper_bundle_id(&bundle_id) {
            if let Some(canonical) = canonical_bundle_id_for(&bundle_id, localized_name.as_deref())
            {
                if let Some((host_pid, host_name)) = lookup_running_by_bundle(canonical) {
                    return Some(ActiveApplication {
                        pid: host_pid,
                        bundle_id: canonical.into(),
                        name: host_name,
                    });
                }
            }
        }

        Some(ActiveApplication {
            pid,
            name: display_name(&bundle_id, localized_name),
            bundle_id,
        })
    }

    fn running_application_info(pid: i32) -> Option<(String, Option<String>)> {
        let application = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
        let bundle_id = application.bundleIdentifier()?.to_string();
        if bundle_id.is_empty() {
            return None;
        }
        let name = application.localizedName().map(|name| name.to_string());
        Some((bundle_id, name))
    }

    fn running_application_by_bundle_id(bundle_id: &str) -> Option<(i32, String)> {
        let candidates = NSRunningApplication::runningApplicationsWithBundleIdentifier(
            &NSString::from_str(bundle_id),
        );
        let application = candidates.firstObject()?;
        let pid = application.processIdentifier();
        let name = application
            .localizedName()
            .map(|name| name.to_string())
            .filter(|name| !name.is_empty())
            .or_else(|| canonical_application_name(bundle_id).map(str::to_string))
            .unwrap_or_else(|| bundle_id.to_string());
        Some((pid, name))
    }

    fn parent_pid(pid: i32) -> Option<i32> {
        if pid <= 1 {
            return None;
        }
        // SAFETY: proc_pidinfo writes at most `size` bytes into `info`.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&raw mut info).cast::<c_void>(),
                size,
            )
        };
        if written != size {
            return None;
        }
        let ppid = i32::try_from(info.pbi_ppid).ok()?;
        (ppid > 1 && ppid != pid).then_some(ppid)
    }

    /// Apps capturing from a microphone right now. AppKit returns these
    /// lookups autoreleased, so each call drains its own pool.
    pub(crate) fn active_microphone_applications() -> Result<Vec<ActiveApplication>> {
        objc2::rc::autoreleasepool(|_| inspect_applications(kAudioProcessPropertyIsRunningInput))
    }

    /// Apps with an open audio output right now.
    pub(super) fn active_output_applications() -> Result<Vec<ActiveApplication>> {
        objc2::rc::autoreleasepool(|_| inspect_applications(kAudioProcessPropertyIsRunningOutput))
    }

    fn inspect_applications(
        running: AudioObjectPropertySelector,
    ) -> Result<Vec<ActiveApplication>> {
        let own_pid = std::process::id() as i32;
        let process_objects = property_vec::<AudioObjectID>(
            kAudioObjectSystemObject as AudioObjectID,
            kAudioHardwarePropertyProcessObjectList,
        )?;
        let mut applications = Vec::new();
        for process_object in process_objects {
            match property_value::<u32>(process_object, running) {
                Ok(0) | Err(_) => continue,
                Ok(_) => {}
            }
            let Ok(pid) = property_value::<i32>(process_object, kAudioProcessPropertyPID) else {
                continue;
            };
            if pid == own_pid {
                continue;
            }
            let audio_bundle_id = property_cf_string(process_object, kAudioProcessPropertyBundleID);
            if let Some(application) = resolve_application_with(
                pid,
                audio_bundle_id,
                running_application_info,
                parent_pid,
                running_application_by_bundle_id,
            ) {
                if application.pid != own_pid {
                    applications.push(application);
                }
            }
        }
        Ok(deduplicated(applications))
    }

    pub(super) fn output_device() -> Option<OutputDevice> {
        let device = crate::dictation_environment::coreaudio::default_output_device()?;
        Some(OutputDevice {
            name: crate::dictation_environment::coreaudio::device_name(device),
            volume: crate::dictation_environment::coreaudio::output_volumes(device),
        })
    }

    fn property_address(selector: AudioObjectPropertySelector) -> AudioObjectPropertyAddress {
        AudioObjectPropertyAddress {
            mSelector: selector,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        }
    }

    fn property_value<T: Copy + Default>(
        object: AudioObjectID,
        selector: AudioObjectPropertySelector,
    ) -> Result<T> {
        let mut value = T::default();
        let mut size = size_of::<T>() as u32;
        let mut address = property_address(selector);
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
        if status == 0 && size as usize == size_of::<T>() {
            Ok(value)
        } else {
            Err(anyhow!(
                "CoreAudio property {selector:#x} failed with status {status} and size {size}"
            ))
        }
    }

    fn property_vec<T: Copy + Default>(
        object: AudioObjectID,
        selector: AudioObjectPropertySelector,
    ) -> Result<Vec<T>> {
        let mut address = property_address(selector);
        let mut size = 0;
        // SAFETY: The address and size point to initialized stack values.
        let status = unsafe {
            AudioObjectGetPropertyDataSize(
                object,
                NonNull::from(&mut address),
                0,
                std::ptr::null(),
                NonNull::from(&mut size),
            )
        };
        if status != 0 {
            return Err(anyhow!(
                "CoreAudio property size {selector:#x} failed with status {status}"
            ));
        }
        if !(size as usize).is_multiple_of(size_of::<T>()) {
            return Err(anyhow!(
                "CoreAudio property {selector:#x} had invalid size {size}"
            ));
        }
        let mut values = vec![T::default(); size as usize / size_of::<T>()];
        if values.is_empty() {
            return Ok(values);
        }
        // SAFETY: `values` holds at least `size` bytes.
        let status = unsafe {
            AudioObjectGetPropertyData(
                object,
                NonNull::from(&mut address),
                0,
                std::ptr::null(),
                NonNull::from(&mut size),
                NonNull::new(values.as_mut_ptr().cast::<c_void>())
                    .ok_or_else(|| anyhow!("CoreAudio returned a null output buffer"))?,
            )
        };
        if status == 0 {
            values.truncate(size as usize / size_of::<T>());
            Ok(values)
        } else {
            Err(anyhow!(
                "CoreAudio property {selector:#x} failed with status {status}"
            ))
        }
    }

    fn property_cf_string(
        object: AudioObjectID,
        selector: AudioObjectPropertySelector,
    ) -> Option<String> {
        let mut raw: *const CFString = std::ptr::null();
        let mut size = size_of::<*const CFString>() as u32;
        let mut address = property_address(selector);
        // SAFETY: CoreAudio writes one retained CFStringRef into `raw`.
        let status = unsafe {
            AudioObjectGetPropertyData(
                object,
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
        let ptr = NonNull::new(raw.cast_mut())?;
        // SAFETY: The property returns a +1 reference we now own.
        let cf_string = unsafe { CFRetained::from_raw(ptr) };
        let value = cf_string.to_string();
        (!value.is_empty()).then_some(value)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn resolves_unregistered_chromium_and_electron_audio_helpers_to_their_host_apps() {
            // Brave's sandboxed audio helper is not registered in
            // `NSRunningApplication` and is a child of the main browser process.
            let brave = resolve_application_with(
                2352,
                Some("com.brave.Browser.helper".into()),
                |pid| match pid {
                    1592 => Some(("com.brave.Browser".into(), Some("Brave Browser".into()))),
                    _ => None,
                },
                |pid| (pid == 2352).then_some(1592),
                |_| None,
            )
            .unwrap();
            assert_eq!(
                brave,
                ActiveApplication {
                    pid: 1592,
                    bundle_id: "com.brave.Browser".into(),
                    name: "Brave Browser".into(),
                }
            );
            assert!(brave.is_browser());
            assert!(!brave.is_call_app());

            let slack = resolve_application_with(
                31807,
                Some("com.tinyspeck.slackmacgap.helper".into()),
                |pid| match pid {
                    31782 => Some(("com.tinyspeck.slackmacgap".into(), Some("Slack".into()))),
                    _ => None,
                },
                |pid| (pid == 31807).then_some(31782),
                |_| None,
            )
            .unwrap();
            assert_eq!(slack.pid, 31782);
            assert_eq!(slack.name, "Slack");
            assert!(slack.is_call_app());
            assert!(!slack.is_browser());
        }

        #[test]
        fn resolves_helper_bundle_ids_when_parent_lookup_is_unavailable() {
            let chrome = resolve_application_with(
                4100,
                Some("com.google.Chrome.helper".into()),
                |_| None,
                |_| None,
                |bundle| (bundle == "com.google.Chrome").then_some((4000, "Google Chrome".into())),
            )
            .unwrap();
            assert_eq!(chrome.pid, 4000);
            assert_eq!(chrome.bundle_id, "com.google.Chrome");

            let zoom = resolve_application_with(
                9010,
                Some("us.zoom.CptHost".into()),
                |_| Some(("us.zoom.CptHost".into(), Some("CptHost".into()))),
                |_| None,
                |bundle| (bundle == "us.zoom.xos").then_some((9000, "zoom.us".into())),
            )
            .unwrap();
            assert_eq!(zoom.pid, 9000);
            assert_eq!(zoom.canonical_bundle_id(), Some("us.zoom.xos"));
            assert!(zoom.is_call_app());
        }

        #[test]
        fn attributes_safari_webkit_gpu_and_facetime_avconferenced_only_when_active() {
            let safari = resolve_application_with(
                7100,
                Some("com.apple.WebKit.GPU".into()),
                |_| {
                    Some((
                        "com.apple.WebKit.GPU".into(),
                        Some("Safari Graphics and Media".into()),
                    ))
                },
                |_| None,
                |bundle| (bundle == "com.apple.Safari").then_some((7000, "Safari".into())),
            )
            .unwrap();
            assert_eq!(safari.canonical_bundle_id(), Some("com.apple.Safari"));
            assert!(safari.is_browser());

            let mail = resolve_application_with(
                7200,
                Some("com.apple.WebKit.GPU".into()),
                |_| {
                    Some((
                        "com.apple.WebKit.GPU".into(),
                        Some("Mail Graphics and Media".into()),
                    ))
                },
                |_| None,
                |_| Some((7000, "Safari".into())),
            )
            .unwrap();
            assert_eq!(mail.canonical_bundle_id(), None);

            let facetime = resolve_application_with(
                8100,
                Some("com.apple.avconferenced".into()),
                |_| None,
                |_| None,
                |bundle| (bundle == "com.apple.FaceTime").then_some((8000, "FaceTime".into())),
            )
            .unwrap();
            assert_eq!(facetime.canonical_bundle_id(), Some("com.apple.FaceTime"));
            assert!(facetime.is_call_app());

            assert!(resolve_application_with(
                8100,
                Some("com.apple.avconferenced".into()),
                |_| None,
                |_| None,
                |_| None,
            )
            .is_none());
        }

        #[test]
        fn a_pause_taps_only_browsers_with_open_output() {
            assert!(BrowserProcesses::Playing.includes(Some(true)));
            assert!(!BrowserProcesses::Playing.includes(Some(false)));
            assert!(BrowserProcesses::Playing.includes(None));
            assert!(BrowserProcesses::All.includes(Some(false)));
        }

        /// Read-only: lists the apps on this Mac without touching anything.
        #[test]
        #[ignore = "reads this Mac's live audio processes"]
        fn live_lists_microphone_and_output_apps() {
            eprintln!("mic: {:?}", active_microphone_applications().unwrap());
            eprintln!("out: {:?}", active_output_applications().unwrap());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_bundles_include_helpers() {
        assert!(browser_bundle("com.brave.Browser.helper", None));
        assert!(browser_bundle("com.google.Chrome.helper", None));
        assert!(browser_bundle(
            "com.apple.WebKit.GPU",
            Some("Safari Graphics and Media")
        ));
        assert!(!browser_bundle(
            "com.apple.WebKit.GPU",
            Some("Mail Graphics and Media")
        ));
        assert!(!browser_bundle("com.spotify.client", None));
        assert!(!browser_bundle("com.pais.handy", None));
    }

    #[test]
    fn canonical_bundle_matching_covers_supported_apps_and_variants() {
        for (bundle_id, name, expected, browser, call) in [
            ("us.zoom.xos", "zoom.us", Some("us.zoom.xos"), false, true),
            (
                "us.zoom.CptHost",
                "CptHost",
                Some("us.zoom.xos"),
                false,
                true,
            ),
            (
                "com.microsoft.teams2.helper",
                "Microsoft Teams Helper",
                Some("com.microsoft.teams2"),
                false,
                true,
            ),
            (
                "com.tinyspeck.slackmacgap.helper",
                "Slack Helper",
                Some("com.tinyspeck.slackmacgap"),
                false,
                true,
            ),
            (
                "com.brave.Browser.beta",
                "Brave Browser Beta",
                Some("com.brave.Browser"),
                true,
                false,
            ),
            (
                "com.google.Chrome.canary",
                "Google Chrome Canary",
                Some("com.google.Chrome"),
                true,
                false,
            ),
            (
                "org.mozilla.plugincontainer",
                "plugin-container",
                Some("org.mozilla.firefox"),
                true,
                false,
            ),
            ("com.pais.handy", "Handy", None, false, false),
            ("com.spotify.client", "Spotify", None, false, false),
        ] {
            let app = ActiveApplication {
                pid: 100,
                bundle_id: bundle_id.into(),
                name: name.into(),
            };
            assert_eq!(app.canonical_bundle_id(), expected, "bundle {bundle_id}");
            assert_eq!(app.is_browser(), browser, "browser {bundle_id}");
            assert_eq!(app.is_call_app(), call, "call {bundle_id}");
        }
    }
}
