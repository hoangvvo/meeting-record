//! System-audio and microphone capture with meeting detection for macOS,
//! Windows, and Linux.
//!
//! ```no_run
//! use meeting_record::{meetings, Error, MeetingEvent, Platform};
//!
//! # fn main() -> Result<(), Error> {
//! let watcher = meetings::watch(|event, meeting| {
//!     if event == MeetingEvent::Started && meeting.should_record {
//!         // `platform` is a stable identifier, not a label: match on it.
//!         match meeting.platform {
//!             Platform::Zoom | Platform::Teams => { /* ... */ }
//!             _ => {}
//!         }
//!     }
//! })?;
//! # Ok(())
//! # }
//! ```
//!
//! Capture and watching are process-wide singletons. Both return a guard that
//! stops them on drop.

mod mixed_audio;
mod mixer;
mod sys;

pub use mixed_audio::{MixedAudio, MixedAudioChunk, MixedAudioOptions};

use std::{
    cell::UnsafeCell,
    collections::VecDeque,
    error::Error as StdError,
    ffi::{c_char, c_int, c_void, CStr},
    fmt::{Display, Formatter, Result as FmtResult},
    mem,
    panic::{self, AssertUnwindSafe},
    ptr, slice,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Condvar, Mutex, OnceLock, Weak,
    },
    thread,
    time::Duration,
};

use sys::{AudioCallback as RawAudioCallback, Meeting as RawMeeting, Process as RawProcess};

/// Failure from a permission, detection, or capture operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The current OS version does not support the requested operation.
    UnsupportedOs,
    /// Required system-audio or microphone access has not been granted.
    Permission(String),
    /// A process-wide recording or watcher is already active.
    AlreadyRunning,
    /// Capture options, the target process, or an audio device are unavailable or invalid.
    Capture(String),
    /// Native initialization or another internal operation failed.
    Internal(String),
    /// Capture startup or a permission wait was cancelled.
    Cancelled,
}

impl Display for Error {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        match self {
            Error::UnsupportedOs => f.write_str("unsupported OS version"),
            Error::Permission(message) => write!(f, "permission not granted: {message}"),
            Error::AlreadyRunning => f.write_str("already running"),
            Error::Capture(message) => write!(f, "capture failed: {message}"),
            Error::Internal(message) => write!(f, "internal error: {message}"),
            Error::Cancelled => f.write_str("operation cancelled"),
        }
    }
}

impl StdError for Error {}

fn last_error() -> String {
    unsafe {
        let ptr = sys::mrec_last_error();
        if ptr.is_null() {
            String::new()
        } else {
            CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    }
}

fn check(status: i32) -> Result<(), Error> {
    match status {
        sys::MREC_OK => Ok(()),
        sys::MREC_ERR_UNSUPPORTED_OS => Err(Error::UnsupportedOs),
        sys::MREC_ERR_PERMISSION => Err(Error::Permission(error_detail(status))),
        sys::MREC_ERR_ALREADY_RUNNING => Err(Error::AlreadyRunning),
        sys::MREC_ERR_NOT_RUNNING
        | sys::MREC_ERR_NO_PROCESSES
        | sys::MREC_ERR_TAP_FAILED
        | sys::MREC_ERR_DEVICE_FAILED
        | sys::MREC_ERR_IOPROC_FAILED => Err(Error::Capture(error_detail(status))),
        _ => Err(Error::Internal(error_detail(status))),
    }
}

fn error_detail(status: i32) -> String {
    let detail = last_error();
    if detail.is_empty() || detail == "no error" {
        default_error_message(status).to_owned()
    } else {
        detail
    }
}

fn default_error_message(status: i32) -> &'static str {
    match status {
        sys::MREC_ERR_UNSUPPORTED_OS => "unsupported OS version",
        sys::MREC_ERR_PERMISSION => "permission not granted",
        sys::MREC_ERR_ALREADY_RUNNING => "already running",
        sys::MREC_ERR_NOT_RUNNING => "not running",
        sys::MREC_ERR_NO_PROCESSES => "no process to capture",
        sys::MREC_ERR_TAP_FAILED => "audio tap failed",
        sys::MREC_ERR_DEVICE_FAILED => "audio device failed",
        sys::MREC_ERR_IOPROC_FAILED => "audio callback failed",
        _ => "meeting-record failed",
    }
}

fn c_string(bytes: &[c_char]) -> String {
    unsafe {
        CStr::from_ptr(bytes.as_ptr())
            .to_string_lossy()
            .into_owned()
    }
}

/// Shared cancellation for capture and permission waits. Cancellation is permanent.
#[derive(Clone, Default)]
pub struct CancellationToken {
    inner: Arc<CancellationState>,
}

#[derive(Default)]
struct CancellationState {
    data: Mutex<CancellationData>,
    wake: Condvar,
}

#[derive(Default)]
struct CancellationData {
    cancelled: bool,
    capture: Weak<CaptureControl>,
}

impl std::fmt::Debug for CancellationToken {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter
            .debug_struct("CancellationToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl CancellationToken {
    /// Create an uncancelled token. Clones share its cancellation state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancel waiting operations and stop the associated recording.
    /// Repeated calls are harmless.
    pub fn cancel(&self) {
        let capture = {
            let mut data = self
                .inner
                .data
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            data.cancelled = true;
            self.inner.wake.notify_all();
            mem::take(&mut data.capture).upgrade()
        };
        if let Some(capture) = capture {
            capture.stop();
        }
    }

    /// Whether cancellation has been requested through this token or a clone.
    pub fn is_cancelled(&self) -> bool {
        self.inner
            .data
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .cancelled
    }

    fn check(&self) -> Result<(), Error> {
        if self.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    fn register(&self, capture: &Arc<CaptureControl>) -> Result<(), Error> {
        let mut data = self
            .inner
            .data
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if data.cancelled {
            return Err(Error::Cancelled);
        }
        data.capture = Arc::downgrade(capture);
        Ok(())
    }

    fn wait(&self, timeout: Duration) -> Result<(), Error> {
        let data = self
            .inner
            .data
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (data, _) = self
            .inner
            .wake
            .wait_timeout_while(data, timeout, |data| !data.cancelled)
            .unwrap_or_else(|error| error.into_inner());
        if data.cancelled {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    SystemAudio,
    Microphone,
    Accessibility,
}

/// Windows has no prompts: system audio and accessibility are always granted,
/// and the microphone follows its privacy settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionStatus {
    Unknown,
    Granted,
    Denied,
}

impl From<i32> for PermissionStatus {
    fn from(value: i32) -> Self {
        match value {
            1 => PermissionStatus::Granted,
            2 => PermissionStatus::Denied,
            _ => PermissionStatus::Unknown,
        }
    }
}

pub mod permissions {
    use std::{
        thread,
        time::{Duration, Instant},
    };

    use super::{sys, CancellationToken, Error, Permission, PermissionStatus};

    /// Check the current permission without prompting.
    pub fn status(permission: Permission) -> PermissionStatus {
        match permission {
            Permission::SystemAudio => unsafe { sys::mrec_audio_permission_status() }.into(),
            Permission::Microphone => unsafe { sys::mrec_microphone_permission_status() }.into(),
            Permission::Accessibility => {
                unsafe { sys::mrec_accessibility_permission_status() }.into()
            }
        }
    }

    /// Show the system prompt for a permission.
    ///
    /// Audio requests return immediately; poll [`status`] for the answer.
    /// Accessibility opens System Settings and takes effect after an app
    /// relaunch.
    ///
    /// # Errors
    /// Returns a platform or permission error if the OS request cannot be started.
    pub fn request(permission: Permission) -> Result<(), Error> {
        let status = match permission {
            Permission::SystemAudio => unsafe { sys::mrec_request_audio_permission() },
            Permission::Microphone => unsafe { sys::mrec_request_microphone_permission() },
            Permission::Accessibility => unsafe { sys::mrec_request_accessibility_permission() },
        };
        super::check(status)
    }

    /// Request and wait for the answer, returning the current status on timeout.
    /// Accessibility returns immediately; its grant requires an app relaunch.
    ///
    /// # Errors
    /// Returns [`Error::Cancelled`] if cancelled, or an error from [`request`].
    pub fn request_and_wait(
        permission: Permission,
        timeout: Duration,
        cancellation: Option<&CancellationToken>,
    ) -> Result<PermissionStatus, Error> {
        if let Some(token) = cancellation {
            token.check()?;
        }
        let current = status(permission);
        if current == PermissionStatus::Granted {
            return Ok(current);
        }
        request(permission)?;
        if permission == Permission::Accessibility {
            return Ok(status(permission));
        }
        let start = Instant::now();
        while start.elapsed() < timeout {
            let delay = Duration::from_millis(500).min(timeout.saturating_sub(start.elapsed()));
            if let Some(token) = cancellation {
                token.wait(delay)?;
            } else {
                thread::sleep(delay);
            }
            let current = status(permission);
            if current != PermissionStatus::Unknown {
                return Ok(current);
            }
        }
        if let Some(token) = cancellation {
            token.check()?;
        }
        Ok(status(permission))
    }
}

#[derive(Debug, Clone)]
pub struct AudioProcess {
    pub pid: u32,
    pub name: String,
    pub bundle_id: String,
    pub is_playing_audio: bool,
    pub is_using_mic: bool,
}

impl From<&RawProcess> for AudioProcess {
    fn from(raw: &RawProcess) -> Self {
        Self {
            pid: raw.pid,
            name: c_string(&raw.name),
            bundle_id: c_string(&raw.bundle_id),
            is_playing_audio: raw.is_running_output != 0,
            is_using_mic: raw.is_running_input != 0,
        }
    }
}

/// Every live process doing audio IO.
fn list_audio_processes() -> Result<Vec<AudioProcess>, Error> {
    collect_processes(sys::mrec_list_audio_processes)
}

/// Applications doing audio IO, with helper processes folded into their app.
fn list_audio_apps() -> Result<Vec<AudioProcess>, Error> {
    collect_processes(sys::mrec_list_audio_apps)
}

fn collect_processes(
    list: unsafe extern "C" fn(*mut RawProcess, usize, *mut usize) -> std::os::raw::c_int,
) -> Result<Vec<AudioProcess>, Error> {
    let mut buffer = vec![
        RawProcess {
            pid: 0,
            is_running_output: 0,
            is_running_input: 0,
            bundle_id: [0; 256],
            name: [0; 256],
        };
        256
    ];
    let mut count = 0usize;
    loop {
        let status = unsafe { list(buffer.as_mut_ptr(), buffer.len(), &mut count) };
        if status == sys::MREC_ERR_BUFFER_TOO_SMALL {
            buffer.resize(buffer.len() * 2, unsafe { mem::zeroed::<RawProcess>() });
            continue;
        }
        check(status)?;
        return Ok(buffer.iter().take(count).map(AudioProcess::from).collect());
    }
}

/// Conferencing platform with a stable [`Platform::as_str`] identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Platform {
    Unknown,
    Zoom,
    Teams,
    Meet,
    Webex,
    Slack,
    Discord,
    /// A browser tab on a call URL we recognise but cannot attribute further.
    Browser,
    GoTo,
    Dialpad,
    WhatsApp,
    Aircall,
    RingCentral,
    EightByEight,
    VooV,
    Tuple,
    Gather,
    Lark,
    Roam,
    ClickUp,
    Telemost,
    Telegram,
    Signal,
    Viber,
    Line,
    WeChat,
    Zalo,
    Jitsi,
    Element,
    Mattermost,
    NextcloudTalk,
    Jami,
    TencentMeeting,
    WeCom,
}

impl From<i32> for Platform {
    fn from(value: i32) -> Self {
        match value {
            1 => Platform::Zoom,
            2 => Platform::Teams,
            3 => Platform::Meet,
            4 => Platform::Webex,
            5 => Platform::Slack,
            6 => Platform::Discord,
            7 => Platform::Browser,
            8 => Platform::GoTo,
            9 => Platform::Dialpad,
            10 => Platform::WhatsApp,
            11 => Platform::Aircall,
            12 => Platform::RingCentral,
            13 => Platform::EightByEight,
            14 => Platform::VooV,
            15 => Platform::Tuple,
            16 => Platform::Gather,
            17 => Platform::Lark,
            18 => Platform::Roam,
            19 => Platform::ClickUp,
            20 => Platform::Telemost,
            21 => Platform::Telegram,
            22 => Platform::Signal,
            23 => Platform::Viber,
            24 => Platform::Line,
            25 => Platform::WeChat,
            26 => Platform::Zalo,
            27 => Platform::Jitsi,
            28 => Platform::Element,
            29 => Platform::Mattermost,
            30 => Platform::NextcloudTalk,
            31 => Platform::Jami,
            32 => Platform::TencentMeeting,
            33 => Platform::WeCom,
            _ => Platform::Unknown,
        }
    }
}

impl Platform {
    /// Stable platform identifier, suitable for storage and API responses.
    pub const fn as_str(self) -> &'static str {
        match self {
            Platform::Unknown => "unknown",
            Platform::Zoom => "zoom",
            Platform::Teams => "teams",
            Platform::Meet => "meet",
            Platform::Webex => "webex",
            Platform::Slack => "slack",
            Platform::Discord => "discord",
            Platform::Browser => "browser",
            Platform::GoTo => "goto",
            Platform::Dialpad => "dialpad",
            Platform::WhatsApp => "whatsapp",
            Platform::Aircall => "aircall",
            Platform::RingCentral => "ringcentral",
            Platform::EightByEight => "8x8",
            Platform::VooV => "voov",
            Platform::Tuple => "tuple",
            Platform::Gather => "gather",
            Platform::Lark => "lark",
            Platform::Roam => "roam",
            Platform::ClickUp => "clickup",
            Platform::Telemost => "telemost",
            Platform::Telegram => "telegram",
            Platform::Signal => "signal",
            Platform::Viber => "viber",
            Platform::Line => "line",
            Platform::WeChat => "wechat",
            Platform::Zalo => "zalo",
            Platform::Jitsi => "jitsi",
            Platform::Element => "element",
            Platform::Mattermost => "mattermost",
            Platform::NextcloudTalk => "nextcloud-talk",
            Platform::Jami => "jami",
            Platform::TencentMeeting => "tencent-meeting",
            Platform::WeCom => "wecom",
        }
    }
}

#[cfg(test)]
mod platform_tests {
    use super::{Meeting, Platform, RawMeeting};
    use std::{ffi::CStr, os::raw::c_char};

    extern "C" {
        fn mrec_platform_id(platform: i32) -> *const c_char;
    }

    #[test]
    fn platforms_match_native_abi_and_ids() {
        let platforms = [
            (Platform::Unknown, "unknown"),
            (Platform::Zoom, "zoom"),
            (Platform::Teams, "teams"),
            (Platform::Meet, "meet"),
            (Platform::Webex, "webex"),
            (Platform::Slack, "slack"),
            (Platform::Discord, "discord"),
            (Platform::Browser, "browser"),
            (Platform::GoTo, "goto"),
            (Platform::Dialpad, "dialpad"),
            (Platform::WhatsApp, "whatsapp"),
            (Platform::Aircall, "aircall"),
            (Platform::RingCentral, "ringcentral"),
            (Platform::EightByEight, "8x8"),
            (Platform::VooV, "voov"),
            (Platform::Tuple, "tuple"),
            (Platform::Gather, "gather"),
            (Platform::Lark, "lark"),
            (Platform::Roam, "roam"),
            (Platform::ClickUp, "clickup"),
            (Platform::Telemost, "telemost"),
            (Platform::Telegram, "telegram"),
            (Platform::Signal, "signal"),
            (Platform::Viber, "viber"),
            (Platform::Line, "line"),
            (Platform::WeChat, "wechat"),
            (Platform::Zalo, "zalo"),
            (Platform::Jitsi, "jitsi"),
            (Platform::Element, "element"),
            (Platform::Mattermost, "mattermost"),
            (Platform::NextcloudTalk, "nextcloud-talk"),
            (Platform::Jami, "jami"),
            (Platform::TencentMeeting, "tencent-meeting"),
            (Platform::WeCom, "wecom"),
        ];
        for (raw, (platform, id)) in platforms.into_iter().enumerate() {
            assert_eq!(Platform::from(raw as i32), platform);
            assert_eq!(platform.as_str(), id);
            let native_id = unsafe { CStr::from_ptr(mrec_platform_id(raw as i32)) };
            assert_eq!(native_id.to_str().unwrap(), id);
            let mut meeting: RawMeeting = unsafe { std::mem::zeroed() };
            meeting.platform = raw as i32;
            assert_eq!(Meeting::from(&meeting).platform, platform);
        }
        assert_eq!(Platform::from(-1), Platform::Unknown);
        assert_eq!(Platform::from(i32::MAX), Platform::Unknown);
    }
}

#[derive(Debug, Clone)]
pub struct Meeting {
    pub platform: Platform,
    /// The user-visible application. Use this with [`CaptureTarget::Process`].
    pub pid: u32,
    pub app_name: String,
    /// Window or tab title. Requires the accessibility permission on macOS;
    /// empty otherwise.
    pub title: String,
    /// The active tab's address for browser meetings. Requires the
    /// accessibility permission on macOS; empty otherwise, or when the call
    /// is in a background tab.
    pub url: String,
    pub is_using_mic: bool,
    pub is_playing_audio: bool,
    pub confidence: i32,
    /// Prefer this to comparing `confidence`; the weights may change.
    pub should_record: bool,
}

impl From<&RawMeeting> for Meeting {
    fn from(raw: &RawMeeting) -> Self {
        Self {
            platform: raw.platform.into(),
            pid: raw.pid,
            app_name: c_string(&raw.app_name),
            title: c_string(&raw.title),
            url: c_string(&raw.url),
            is_using_mic: raw.is_using_mic != 0,
            is_playing_audio: raw.is_playing_audio != 0,
            confidence: raw.confidence,
            should_record: raw.should_record != 0,
        }
    }
}

/// Point-in-time scan, highest confidence first.
fn scan_meetings() -> Result<Vec<Meeting>, Error> {
    let mut buffer = vec![unsafe { mem::zeroed::<RawMeeting>() }; 16];
    let mut count = 0usize;
    loop {
        let status = unsafe { sys::mrec_scan(buffer.as_mut_ptr(), buffer.len(), &mut count) };
        if status == sys::MREC_ERR_BUFFER_TOO_SMALL {
            buffer.resize(buffer.len() * 2, unsafe { mem::zeroed::<RawMeeting>() });
            continue;
        }
        check(status)?;
        return Ok(buffer.iter().take(count).map(Meeting::from).collect());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeetingEvent {
    Started,
    Updated,
    /// The meeting is no longer detected. Only platform and pid are meaningful
    /// in its payload; other fields may be stale. Does not stop capture.
    Ended,
}

impl From<i32> for MeetingEvent {
    fn from(value: i32) -> Self {
        match value {
            0 => MeetingEvent::Started,
            2 => MeetingEvent::Ended,
            _ => MeetingEvent::Updated,
        }
    }
}

type MeetingHandler = Box<dyn FnMut(MeetingEvent, &Meeting) + Send + 'static>;

// The watcher is a process-wide singleton, so the handler lives here rather
// than in the C API's `void*`.
struct MeetingHandlerSlot {
    handler: Option<MeetingHandler>,
    generation: u64,
}

static MEETING_HANDLER: Mutex<MeetingHandlerSlot> = Mutex::new(MeetingHandlerSlot {
    handler: None,
    generation: 0,
});

unsafe extern "C" fn meeting_trampoline(
    meeting: *const RawMeeting,
    event: c_int,
    _user_data: *mut c_void,
) {
    if meeting.is_null() {
        return;
    }
    let event = event.into();
    let parsed = Meeting::from(&*meeting);

    let (handler, generation) = match MEETING_HANDLER.lock() {
        Ok(mut slot) => (slot.handler.take(), slot.generation),
        Err(_) => return,
    };
    let Some(mut handler) = handler else { return };

    // A panic must not cross the FFI boundary. Invoke without holding the slot
    // lock so a handler can drop its own watcher without deadlocking.
    let result = panic::catch_unwind(AssertUnwindSafe(|| handler(event, &parsed)));
    if result.is_ok() {
        if let Ok(mut slot) = MEETING_HANDLER.lock() {
            if slot.generation == generation && slot.handler.is_none() {
                slot.handler = Some(handler);
            }
        }
    }
}

/// Stops watching when dropped.
#[must_use = "watching stops when this guard is dropped"]
pub struct Watcher {
    _private: (),
}

impl Drop for Watcher {
    fn drop(&mut self) {
        unsafe { sys::mrec_watch_stop() };
        if let Ok(mut slot) = MEETING_HANDLER.lock() {
            slot.generation = slot.generation.wrapping_add(1);
            slot.handler = None;
        }
    }
}

/// Watch for meetings starting, changing and ending.
///
/// The handler runs on an internal serial queue, so it may allocate and block.
fn watch_meetings<F>(handler: F) -> Result<Watcher, Error>
where
    F: FnMut(MeetingEvent, &Meeting) + Send + 'static,
{
    let mut slot = MEETING_HANDLER
        .lock()
        .map_err(|error| Error::Internal(error.to_string()))?;
    if slot.handler.is_some() || unsafe { sys::mrec_is_watching() } != 0 {
        return Err(Error::AlreadyRunning);
    }
    slot.generation = slot.generation.wrapping_add(1);
    slot.handler = Some(Box::new(handler));

    let status = unsafe { sys::mrec_watch_start(Some(meeting_trampoline), ptr::null_mut()) };
    if status != sys::MREC_OK {
        slot.generation = slot.generation.wrapping_add(1);
        slot.handler = None;
        return check(status).map(|_| unreachable!());
    }
    drop(slot);
    Ok(Watcher { _private: () })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureTarget {
    /// A detected meeting's app pid, or any audio-producing process pid.
    Process { pid: u32 },
    /// All application output.
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicrophoneSource {
    /// Follow the OS default input device.
    Default,
    /// Prefer the captured app's microphone, then the default (communications
    /// default on Windows). Ambiguous app inputs use the default on macOS.
    Auto,
}

/// Optional microphone effects for input rates from 8 to 192 kHz. All default off.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MicrophoneProcessing {
    /// Cancel echo using the captured system track as the playback reference.
    pub echo_cancellation: bool,
    /// Suppress background noise in the microphone track.
    pub noise_suppression: bool,
    /// Adjust microphone gain automatically.
    pub auto_gain_control: bool,
}

impl MicrophoneProcessing {
    fn flags(self) -> i32 {
        (if self.echo_cancellation { 0x100 } else { 0 })
            | (if self.noise_suppression { 0x200 } else { 0 })
            | (if self.auto_gain_control { 0x400 } else { 0 })
    }
}

#[derive(Debug, Clone)]
pub struct CaptureOptions {
    /// Windows: permit whole-output capture for known process-loopback
    /// incompatibilities. With System, explicitly capture all outputs.
    /// Defaults to true. Includes other apps/recorder playback; output volume
    /// and mute may affect samples. Other platforms retain their normal path.
    pub allow_system_audio_fallback: bool,
    /// Mono mixdown for system audio only. The microphone keeps its format. Defaults to true.
    pub mono: bool,
    /// Optional microphone track. Defaults to none. Unavailable devices recover
    /// while system capture continues.
    pub microphone: Option<MicrophoneSource>,
    /// Microphone effects, all off by default. Requires a microphone source.
    pub microphone_processing: MicrophoneProcessing,
    /// Start the system audio track muted. Defaults to false.
    pub system_audio_muted: bool,
    /// Start the microphone track muted. Defaults to false.
    pub microphone_muted: bool,
    /// Additional timestamp-aligned mono s16le output.
    pub mix: Option<MixedAudioOptions>,
    /// Cancellation stops capture, including a pending start.
    pub cancellation: Option<CancellationToken>,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            mono: true,
            allow_system_audio_fallback: true,
            microphone: None,
            microphone_processing: MicrophoneProcessing::default(),
            system_audio_muted: false,
            microphone_muted: false,
            mix: None,
            cancellation: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureState {
    /// Audio frames are available from the tracks.
    Recording,
    /// Incoming frames are discarded. No silence is synthesized.
    Paused,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Track {
    SystemAudio,
    Microphone,
}

/// Details present only when the backend selects a fallback capture path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureFallback {
    /// A known source cannot be captured reliably with process isolation.
    ProcessCaptureIncompatible {
        /// Native catalog identity that triggered fallback, if known.
        app_id: Option<String>,
    },
}

/// Actual capture scope and capabilities, reported by the native backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureInfo {
    /// Target requested by the caller, including the PID for a process target.
    pub requested_target: CaptureTarget,
    /// Target actually recorded; system-wide only when fallback is permitted or requested.
    pub actual_target: CaptureTarget,
    /// Present when a permitted alternative capture path was selected.
    pub fallback: Option<CaptureFallback>,
    /// Output-device volume/mute may affect samples. Not a mute-state detector.
    pub volume_dependent: bool,
    /// Whether recorder playback and its child processes are included.
    pub includes_recorder_audio: bool,
}

impl CaptureInfo {
    fn from_raw(info: &sys::CaptureInfo, target: CaptureTarget) -> Self {
        let app = c_string(&info.app_id);
        Self {
            requested_target: target,
            actual_target: if info.actual_scope == 1 {
                CaptureTarget::System
            } else {
                target
            },
            fallback: if info.reason == 1 {
                Some(CaptureFallback::ProcessCaptureIncompatible {
                    app_id: if app.is_empty() { None } else { Some(app) },
                })
            } else {
                None
            },
            volume_dependent: info.volume_dependent != 0,
            includes_recorder_audio: info.includes_recorder != 0,
        }
    }
}

/// Reason for source loss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum InterruptionReason {
    /// Unplugged, disabled, or none left.
    DeviceRemoved,
    /// The device in use changed and did not reopen.
    DeviceChanged,
    FormatChanged,
    /// Every captured app exited.
    AppExited,
    /// The audio service restarted.
    ServiceReset,
    Unknown,
}

impl From<i32> for InterruptionReason {
    fn from(value: i32) -> Self {
        match value {
            sys::MREC_TRACK_REASON_DEVICE_REMOVED => InterruptionReason::DeviceRemoved,
            sys::MREC_TRACK_REASON_DEVICE_CHANGED => InterruptionReason::DeviceChanged,
            sys::MREC_TRACK_REASON_FORMAT_CHANGED => InterruptionReason::FormatChanged,
            sys::MREC_TRACK_REASON_APP_EXITED => InterruptionReason::AppExited,
            sys::MREC_TRACK_REASON_SERVICE_RESET => InterruptionReason::ServiceReset,
            _ => InterruptionReason::Unknown,
        }
    }
}

/// Source availability changes independently of recording pause and stop.
/// Lost devices are retried; exited apps require selecting a new process target.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TrackEvent {
    /// Initial native capture path, or a later change, without source loss.
    CaptureChanged(CaptureInfo),
    /// No source is available; `Degraded` or `Resumed` reports recovery.
    Interrupted {
        track: Track,
        reason: InterruptionReason,
        message: String,
    },
    Resumed {
        track: Track,
    },
    /// Some sources are unavailable; the others continue delivering audio.
    Degraded {
        track: Track,
        reason: InterruptionReason,
        message: String,
    },
    /// The microphone moved to another device.
    DeviceChanged {
        device_name: String,
    },
}

/// What the system-audio track's events have said so far.
#[derive(Default)]
struct SystemAudioStatus {
    availability: Arc<AtomicUsize>,
    /// Set by the capture-changed event native start publishes before returning.
    capture_info: OnceLock<Arc<Mutex<CaptureInfo>>>,
}

/// What the microphone track's events have said so far.
#[derive(Default)]
struct MicrophoneStatus {
    availability: Arc<AtomicUsize>,
    device_name: Arc<Mutex<Option<String>>>,
}

/// Track events in arrival order, until capture stops.
#[derive(Default)]
struct EventQueue {
    events: Mutex<VecDeque<TrackEvent>>,
    ready: Condvar,
    closed: AtomicBool,
}

impl EventQueue {
    fn push(&self, event: TrackEvent) {
        self.events
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push_back(event);
        self.ready.notify_all();
    }

    fn close(&self) {
        let _events = self
            .events
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.closed.store(true, Ordering::Release);
        self.ready.notify_all();
    }

    fn recv(&self) -> Option<TrackEvent> {
        let mut events = self
            .events
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        loop {
            if let Some(event) = events.pop_front() {
                return Some(event);
            }
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            events = self
                .ready
                .wait(events)
                .unwrap_or_else(|error| error.into_inner());
        }
    }

    fn try_recv(&self) -> Option<TrackEvent> {
        self.events
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pop_front()
    }
}

struct EventContext {
    target: CaptureTarget,
    queue: Arc<EventQueue>,
    system_audio: Arc<SystemAudioStatus>,
    microphone: Arc<MicrophoneStatus>,
}

unsafe extern "C" fn track_event_trampoline(event: *const sys::TrackEvent, user_data: *mut c_void) {
    if event.is_null() || user_data.is_null() {
        return;
    }
    let context = &*(user_data as *const EventContext);
    let event = &*event;
    let (track, availability) = match event.track {
        sys::MREC_TRACK_SYSTEM_AUDIO => (Track::SystemAudio, &context.system_audio.availability),
        sys::MREC_TRACK_MICROPHONE => (Track::Microphone, &context.microphone.availability),
        _ => return,
    };
    let event = match event.kind {
        sys::MREC_TRACK_CAPTURE_CHANGED => {
            if track != Track::SystemAudio {
                return;
            }
            let info = CaptureInfo::from_raw(&event.capture_info, context.target);
            *context
                .system_audio
                .capture_info
                .get_or_init(|| Arc::new(Mutex::new(info.clone())))
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = info.clone();
            TrackEvent::CaptureChanged(info)
        }
        sys::MREC_TRACK_INTERRUPTED => {
            availability.store(2, Ordering::Release);
            TrackEvent::Interrupted {
                track,
                reason: event.reason.into(),
                message: c_string(&event.message),
            }
        }
        sys::MREC_TRACK_RESUMED => {
            availability.store(0, Ordering::Release);
            TrackEvent::Resumed { track }
        }
        sys::MREC_TRACK_DEGRADED => {
            availability.store(1, Ordering::Release);
            TrackEvent::Degraded {
                track,
                reason: event.reason.into(),
                message: c_string(&event.message),
            }
        }
        sys::MREC_TRACK_DEVICE_CHANGED => {
            if track != Track::Microphone {
                return;
            }
            let device_name = c_string(&event.device_name);
            *context
                .microphone
                .device_name
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(device_name.clone());
            TrackEvent::DeviceChanged { device_name }
        }
        _ => return,
    };
    context.queue.push(event);
}

#[derive(Debug)]
pub struct AudioChunk {
    /// Interleaved float32 PCM.
    pub frames: Vec<f32>,
    /// First frame's monotonic timestamp in nanoseconds, shared across tracks.
    pub host_time_ns: u64,
    /// Number of frames per channel in this packet.
    pub frame_count: u32,
    pub channels: u32,
    /// This packet's rate in Hz; it may change after device recovery.
    pub sample_rate: f64,
    /// Interleaved samples discarded since the previous delivered chunk.
    pub dropped_samples: usize,
}

const TRACK_CAPACITY: usize = 1 << 20;
const TRACK_PACKET_CAPACITY: usize = 1 << 12;
// Low bits hold the phase; upper bits identify segments across pause/resume.
const STATE_RECORDING: usize = 0;
const STATE_PAUSED: usize = 1;
const STATE_STOPPED: usize = 2;
const STATE_MASK: usize = 3;

#[derive(Clone, Copy, Default)]
struct PacketMeta {
    sample_start: usize,
    sample_count: usize,
    frame_count: u32,
    channels: u32,
    sample_rate: f64,
    host_time_ns: u64,
    dropped_before: usize,
    segment: usize,
}

struct QueuedChunk {
    audio: AudioChunk,
    segment: usize,
}

struct TrackQueue {
    buffer: Box<[UnsafeCell<f32>]>,
    mask: usize,
    packets: Box<[UnsafeCell<PacketMeta>]>,
    packet_mask: usize,
    head: AtomicUsize,
    tail: AtomicUsize,
    packet_head: AtomicUsize,
    packet_tail: AtomicUsize,
    dropped: AtomicUsize,
    dropped_since_read: AtomicUsize,
    writing: AtomicBool,
    closed: AtomicBool,
    read_lock: Mutex<()>,
    wake_lock: Mutex<()>,
    wake: Condvar,
}

// SAFETY: producers are serialized by `writing`, consumers by `read_lock`, and
// published regions are transferred with the atomic head and tail positions.
unsafe impl Sync for TrackQueue {}

impl TrackQueue {
    fn new() -> Self {
        let buffer = (0..TRACK_CAPACITY)
            .map(|_| UnsafeCell::new(0.0))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            buffer,
            mask: TRACK_CAPACITY - 1,
            packets: (0..TRACK_PACKET_CAPACITY)
                .map(|_| UnsafeCell::new(PacketMeta::default()))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            packet_mask: TRACK_PACKET_CAPACITY - 1,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            packet_head: AtomicUsize::new(0),
            packet_tail: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
            dropped_since_read: AtomicUsize::new(0),
            writing: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            read_lock: Mutex::new(()),
            wake_lock: Mutex::new(()),
            wake: Condvar::new(),
        }
    }

    fn write(
        &self,
        frames: impl ExactSizeIterator<Item = f32>,
        mut packet: PacketMeta,
        state: &AtomicUsize,
    ) {
        let sample_count = frames.len();
        if self
            .writing
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            self.dropped.fetch_add(sample_count, Ordering::Relaxed);
            self.dropped_since_read
                .fetch_add(sample_count, Ordering::Relaxed);
            return;
        }

        if self.closed.load(Ordering::Acquire)
            || state.load(Ordering::Acquire) != packet.segment << 2
        {
            self.writing.store(false, Ordering::Release);
            return;
        }

        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        let used = head.wrapping_sub(tail);
        let packet_head = self.packet_head.load(Ordering::Relaxed);
        let packet_tail = self.packet_tail.load(Ordering::Acquire);
        if sample_count != 0
            && sample_count <= TRACK_CAPACITY.saturating_sub(used)
            && packet_head.wrapping_sub(packet_tail) < TRACK_PACKET_CAPACITY
        {
            for (offset, sample) in frames.enumerate() {
                unsafe { *self.buffer[(head + offset) & self.mask].get() = sample };
            }
            packet.sample_start = head;
            packet.sample_count = sample_count;
            packet.dropped_before = self.dropped_since_read.swap(0, Ordering::Relaxed);
            unsafe {
                *self.packets[packet_head & self.packet_mask].get() = packet;
            }
            self.head
                .store(head.wrapping_add(sample_count), Ordering::Release);
            self.packet_head
                .store(packet_head.wrapping_add(1), Ordering::Release);
            self.wake.notify_one();
        } else {
            self.dropped.fetch_add(sample_count, Ordering::Relaxed);
            self.dropped_since_read
                .fetch_add(sample_count, Ordering::Relaxed);
        }
        self.writing.store(false, Ordering::Release);
    }

    fn try_recv(&self) -> Option<QueuedChunk> {
        let _read = self
            .read_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let packet_tail = self.packet_tail.load(Ordering::Relaxed);
        let packet_head = self.packet_head.load(Ordering::Acquire);
        if packet_tail == packet_head {
            return None;
        }
        let first = unsafe { *self.packets[packet_tail & self.packet_mask].get() };
        let mut next_packet = packet_tail;
        let mut sample_count = 0usize;
        let mut frame_count = 0u32;
        while next_packet != packet_head {
            let packet = unsafe { *self.packets[next_packet & self.packet_mask].get() };
            if packet.channels != first.channels
                || packet.sample_rate != first.sample_rate
                || packet.segment != first.segment
                || (next_packet != packet_tail
                    && (packet.dropped_before != 0
                        || !Self::packets_are_contiguous(&first, frame_count, &packet)))
            {
                break;
            }
            sample_count += packet.sample_count;
            frame_count = frame_count.saturating_add(packet.frame_count);
            next_packet = next_packet.wrapping_add(1);
        }
        let mut frames = Vec::with_capacity(sample_count);
        for offset in 0..sample_count {
            frames.push(unsafe { *self.buffer[(first.sample_start + offset) & self.mask].get() });
        }
        self.tail.store(
            first.sample_start.wrapping_add(sample_count),
            Ordering::Release,
        );
        self.packet_tail.store(next_packet, Ordering::Release);
        Some(QueuedChunk {
            audio: AudioChunk {
                frames,
                host_time_ns: first.host_time_ns,
                frame_count,
                channels: first.channels,
                sample_rate: first.sample_rate,
                dropped_samples: first.dropped_before,
            },
            segment: first.segment,
        })
    }

    fn recv(&self) -> Option<AudioChunk> {
        loop {
            // Closure precedes the final read so EOF includes the last publication.
            let closed = self.closed.load(Ordering::Acquire);
            if let Some(packet) = self.try_recv() {
                return Some(packet.audio);
            }
            if closed {
                return None;
            }
            let guard = self
                .wake_lock
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let _ = self
                .wake
                .wait_timeout(guard, Duration::from_millis(100))
                .unwrap_or_else(|error| error.into_inner());
        }
    }

    fn barrier(&self) {
        self.wait_for_writer();
        self.writing.store(false, Ordering::Release);
    }

    fn wait_for_writer(&self) {
        while self
            .writing
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            thread::yield_now();
        }
    }

    fn clear(&self) {
        self.wait_for_writer();
        let _read = self
            .read_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.tail
            .store(self.head.load(Ordering::Acquire), Ordering::Release);
        self.packet_tail
            .store(self.packet_head.load(Ordering::Acquire), Ordering::Release);
        self.dropped_since_read.store(0, Ordering::Relaxed);
        self.writing.store(false, Ordering::Release);
    }

    fn packets_are_contiguous(
        first: &PacketMeta,
        preceding_frames: u32,
        next: &PacketMeta,
    ) -> bool {
        if first.host_time_ns == 0 || next.host_time_ns == 0 || first.sample_rate <= 0.0 {
            return true;
        }
        let elapsed =
            (f64::from(preceding_frames) * 1_000_000_000.0 / first.sample_rate).round() as u64;
        let expected = first.host_time_ns.saturating_add(elapsed);
        expected.abs_diff(next.host_time_ns) <= 2_000_000
    }

    fn close(&self) {
        self.wait_for_writer();
        self.closed.store(true, Ordering::Release);
        self.writing.store(false, Ordering::Release);
        self.wake.notify_all();
    }
}

/// Availability of a track's sources, independent of pause and stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackAvailability {
    Live,
    Degraded,
    Interrupted,
}

/// One interleaved float32 PCM track; `Source` adds what only that track reports.
pub struct AudioTrack<Source> {
    sample_rate: f64,
    channels: u32,
    queue: Arc<TrackQueue>,
    availability: Arc<AtomicUsize>,
    muted: Arc<AtomicBool>,
    source: Source,
}

/// What only the system-audio track reports.
pub struct SystemAudio {
    capture_info: Arc<Mutex<CaptureInfo>>,
}

/// What only the microphone track reports.
pub struct Microphone {
    device_name: Arc<Mutex<Option<String>>>,
}

pub type SystemAudioTrack = AudioTrack<SystemAudio>;
pub type MicrophoneTrack = AudioTrack<Microphone>;

impl<Source> AudioTrack<Source> {
    /// Whether newly captured packets will contain silence.
    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Acquire)
    }

    /// Emits silent PCM while muted, preserving packet timing and format.
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
    }

    /// Initial negotiated rate, or zero while the microphone is unavailable.
    /// A recovered device may change it; each
    /// [`AudioChunk::sample_rate`] is authoritative.
    pub fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    /// Initial channel count. A recovered device may change it; each
    /// [`AudioChunk::channels`] is authoritative.
    pub fn channels(&self) -> u32 {
        self.channels
    }

    /// Number of interleaved samples discarded because the bounded queue could
    /// not accept them.
    pub fn dropped_samples(&self) -> usize {
        self.queue.dropped.load(Ordering::Relaxed)
    }

    /// Wait for the next chunk, or return `None` after capture stops and the
    /// queued audio has been drained. Read on a worker thread while controlling
    /// the session elsewhere.
    pub fn recv(&self) -> Option<AudioChunk> {
        self.queue.recv()
    }

    /// True when none of this track's sources are available.
    pub fn is_interrupted(&self) -> bool {
        self.availability() == TrackAvailability::Interrupted
    }

    /// Current source availability, independent of pause and stop.
    pub fn availability(&self) -> TrackAvailability {
        match self.availability.load(Ordering::Acquire) {
            1 => TrackAvailability::Degraded,
            2 => TrackAvailability::Interrupted,
            _ => TrackAvailability::Live,
        }
    }
}

impl AudioTrack<SystemAudio> {
    /// Actual playback capture scope/capabilities; [`TrackEvent::CaptureChanged`]
    /// announces changes. Retains its last value after stop.
    pub fn capture_info(&self) -> CaptureInfo {
        self.source
            .capture_info
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

impl AudioTrack<Microphone> {
    /// The device in use; `None` while no microphone is available.
    pub fn device_name(&self) -> Option<String> {
        self.source
            .device_name
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

struct TrackCallbackContext {
    queue: Arc<TrackQueue>,
    mix_queue: Option<Arc<TrackQueue>>,
    state: Arc<AtomicUsize>,
    muted: Arc<AtomicBool>,
}

struct CaptureCallbackContexts {
    system_audio: Box<TrackCallbackContext>,
    microphone: Option<Box<TrackCallbackContext>>,
    events: Box<EventContext>,
}

static CAPTURE_CONTEXTS: Mutex<Option<CaptureCallbackContexts>> = Mutex::new(None);

unsafe extern "C" fn audio_trampoline(
    frames: *const f32,
    frame_count: u32,
    channels: u32,
    sample_rate: f64,
    host_time_ns: u64,
    user_data: *mut c_void,
) {
    if frames.is_null() || frame_count == 0 || user_data.is_null() {
        return;
    }
    let context = &*(user_data as *const TrackCallbackContext);
    let state = context.state.load(Ordering::Acquire);
    if state & STATE_MASK != STATE_RECORDING {
        return;
    }
    let len = frame_count as usize * channels.max(1) as usize;
    let muted = context.muted.load(Ordering::Acquire);
    let samples = slice::from_raw_parts(frames, len)
        .iter()
        .map(|&sample| if muted { 0.0 } else { sample });
    let packet = PacketMeta {
        frame_count,
        channels,
        sample_rate,
        host_time_ns,
        segment: state >> 2,
        ..PacketMeta::default()
    };
    context.queue.write(samples.clone(), packet, &context.state);
    if let Some(queue) = &context.mix_queue {
        queue.write(samples, packet, &context.state);
    }
}

struct CaptureControl {
    state: Arc<AtomicUsize>,
    queues: Vec<Arc<TrackQueue>>,
    raw_queues: Vec<Arc<TrackQueue>>,
    events: Arc<EventQueue>,
    lifecycle: Mutex<()>,
}

impl CaptureControl {
    fn phase(&self) -> usize {
        self.state.load(Ordering::Acquire) & STATE_MASK
    }

    fn pause(&self) {
        let _guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.phase() != STATE_RECORDING {
            return;
        }
        self.state.fetch_or(STATE_PAUSED, Ordering::AcqRel);
        for queue in &self.queues {
            queue.barrier();
        }
        for queue in &self.raw_queues {
            queue.clear();
        }
    }

    fn resume(&self) {
        let _guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let state = self.state.load(Ordering::Acquire);
        if state & STATE_MASK != STATE_PAUSED {
            return;
        }
        for queue in &self.raw_queues {
            queue.clear();
        }
        self.state
            .store((state & !STATE_MASK).wrapping_add(4), Ordering::Release);
    }

    fn stop(&self) {
        self.stop_with(|| {
            unsafe { sys::mrec_stop() };
        });
    }

    fn stop_with(&self, stop_native: impl FnOnce()) {
        let _guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let state = self.state.load(Ordering::Acquire);
        if state & STATE_MASK == STATE_STOPPED {
            return;
        }
        // Accept final callbacks until native teardown finishes.
        stop_native();
        self.state
            .store((state & !STATE_MASK) | STATE_STOPPED, Ordering::Release);
        for queue in &self.queues {
            queue.close();
        }
        self.events.close();
        *CAPTURE_CONTEXTS
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }
}

/// Owns the audio tracks and their shared recording lifecycle.
#[must_use = "capture stops when this session is dropped"]
pub struct CaptureSession {
    system_audio: SystemAudioTrack,
    microphone: Option<MicrophoneTrack>,
    mixed_audio: Option<MixedAudio>,
    control: Arc<CaptureControl>,
}

impl CaptureSession {
    /// The system-audio track.
    pub fn system_audio(&self) -> &SystemAudioTrack {
        &self.system_audio
    }
    /// The microphone track, if requested in [`CaptureOptions`].
    pub fn microphone(&self) -> Option<&MicrophoneTrack> {
        self.microphone.as_ref()
    }
    /// The mono s16le mixed output, if configured in [`CaptureOptions`].
    pub fn mixed_audio(&self) -> Option<&MixedAudio> {
        self.mixed_audio.as_ref()
    }

    /// Current recording state, independent of individual source availability.
    pub fn state(&self) -> CaptureState {
        match self.control.phase() {
            STATE_PAUSED => CaptureState::Paused,
            STATE_STOPPED => CaptureState::Stopped,
            _ => CaptureState::Recording,
        }
    }

    /// Waits for the next source change, or returns `None` once capture stops.
    pub fn recv_event(&self) -> Option<TrackEvent> {
        self.control.events.recv()
    }

    /// The next source change, if one is waiting.
    pub fn try_recv_event(&self) -> Option<TrackEvent> {
        self.control.events.try_recv()
    }

    /// Discard incoming frames until resume; paused time is omitted.
    pub fn pause(&self) {
        self.control.pause();
    }
    /// Resume all tracks after a pause.
    pub fn resume(&self) {
        self.control.resume();
    }

    /// Stop capture. Tracks retain their queued tail until drained.
    pub fn stop(&self) {
        self.control.stop();
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        self.stop();
    }
}

fn start_capture(target: CaptureTarget, options: CaptureOptions) -> Result<CaptureSession, Error> {
    if let Some(token) = &options.cancellation {
        token.check()?;
    }
    if options.mix.is_some_and(|mix| mix.sample_rate == 0) {
        return Err(Error::Capture(
            "mix sample rate must be non-zero".to_owned(),
        ));
    }
    let processing = options.microphone_processing.flags();
    if processing != 0 && options.microphone.is_none() {
        return Err(Error::Capture(
            "microphone processing requires a microphone source".to_owned(),
        ));
    }
    if unsafe { sys::mrec_is_running() } != 0 {
        return Err(Error::AlreadyRunning);
    }
    let (pids, system_wide) = match target {
        CaptureTarget::Process { pid: 0 } => {
            return Err(Error::Capture("process pid must be non-zero".to_owned()))
        }
        CaptureTarget::Process { pid } => (vec![pid], false),
        CaptureTarget::System => (Vec::new(), true),
    };
    let state = Arc::new(AtomicUsize::new(STATE_RECORDING));
    let system_queue = Arc::new(TrackQueue::new());
    let microphone_queue = options.microphone.map(|_| Arc::new(TrackQueue::new()));
    let system_muted = Arc::new(AtomicBool::new(options.system_audio_muted));
    let microphone_muted = Arc::new(AtomicBool::new(options.microphone_muted));
    let events = Arc::new(EventQueue::default());
    let system_status = Arc::new(SystemAudioStatus::default());
    let microphone_status = Arc::new(MicrophoneStatus::default());
    let system_mix_queue = options.mix.map(|_| Arc::new(TrackQueue::new()));
    let microphone_mix_queue = options
        .mix
        .and(options.microphone)
        .map(|_| Arc::new(TrackQueue::new()));
    let raw_queues: Vec<_> = std::iter::once(Arc::clone(&system_queue))
        .chain(microphone_queue.iter().cloned())
        .collect();
    let mix_queues: Vec<_> = system_mix_queue
        .iter()
        .cloned()
        .chain(microphone_mix_queue.iter().cloned())
        .collect();
    let mut contexts = CaptureCallbackContexts {
        system_audio: Box::new(TrackCallbackContext {
            queue: Arc::clone(&system_queue),
            mix_queue: system_mix_queue,
            state: Arc::clone(&state),
            muted: Arc::clone(&system_muted),
        }),
        microphone: microphone_queue.as_ref().map(|queue| {
            Box::new(TrackCallbackContext {
                queue: Arc::clone(queue),
                mix_queue: microphone_mix_queue,
                state: Arc::clone(&state),
                muted: Arc::clone(&microphone_muted),
            })
        }),
        events: Box::new(EventContext {
            target,
            queue: Arc::clone(&events),
            system_audio: Arc::clone(&system_status),
            microphone: Arc::clone(&microphone_status),
        }),
    };
    let system_context = (&mut *contexts.system_audio) as *mut TrackCallbackContext as *mut c_void;
    let microphone_context = contexts
        .microphone
        .as_mut()
        .map(|context| (&mut **context) as *mut TrackCallbackContext as *mut c_void)
        .unwrap_or(ptr::null_mut());
    let event_context = (&mut *contexts.events) as *mut EventContext as *mut c_void;
    let mut context_slot = CAPTURE_CONTEXTS
        .lock()
        .map_err(|error| Error::Internal(error.to_string()))?;
    if context_slot.is_some() {
        return Err(Error::AlreadyRunning);
    }
    *context_slot = Some(contexts);
    drop(context_slot);
    let control = Arc::new(CaptureControl {
        state: Arc::clone(&state),
        queues: raw_queues
            .iter()
            .cloned()
            .chain(mix_queues.iter().cloned())
            .collect(),
        raw_queues,
        events,
        lifecycle: Mutex::new(()),
    });
    let result = (|| {
        let status = unsafe {
            sys::mrec_start_tracks_raw(
                if pids.is_empty() {
                    ptr::null()
                } else {
                    pids.as_ptr()
                },
                pids.len(),
                (system_wide as i32)
                    | if options.allow_system_audio_fallback {
                        2
                    } else {
                        0
                    },
                options.mono as i32,
                0,
                processing
                    | match options.microphone {
                        Some(MicrophoneSource::Default) => 1,
                        Some(MicrophoneSource::Auto) => 2,
                        None => 0,
                    },
                Some(audio_trampoline),
                system_context,
                options
                    .microphone
                    .map(|_| audio_trampoline as RawAudioCallback),
                microphone_context,
                Some(track_event_trampoline),
                event_context,
            )
        };
        if let Some(token) = &options.cancellation {
            token.check()?;
        }
        check(status)?;
        let mut system_sample_rate = 0.0;
        let mut system_channels = 0;
        check(unsafe { sys::mrec_current_format(&mut system_sample_rate, &mut system_channels) })?;
        let microphone = if let Some(queue) = microphone_queue {
            let mut sample_rate = 0.0;
            let mut channels = 0;
            check(unsafe { sys::mrec_current_microphone_format(&mut sample_rate, &mut channels) })?;
            let mut name = [0 as c_char; 256];
            if unsafe { sys::mrec_current_microphone_name(name.as_mut_ptr(), name.len()) }
                == sys::MREC_OK
            {
                *microphone_status
                    .device_name
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = Some(c_string(&name));
            }
            Some(AudioTrack {
                sample_rate,
                channels,
                queue,
                availability: Arc::clone(&microphone_status.availability),
                muted: microphone_muted,
                source: Microphone {
                    device_name: Arc::clone(&microphone_status.device_name),
                },
            })
        } else {
            None
        };
        let mixed_audio = options
            .mix
            .map(|mix| MixedAudio::new(mix.sample_rate, mix_queues, state))
            .transpose()?;
        let capture_info =
            system_status.capture_info.get().cloned().ok_or_else(|| {
                Error::Internal("capture started without capture info".to_owned())
            })?;
        if let Some(token) = &options.cancellation {
            token.register(&control)?;
        }
        Ok(CaptureSession {
            system_audio: AudioTrack {
                sample_rate: system_sample_rate,
                channels: system_channels,
                queue: system_queue,
                availability: Arc::clone(&system_status.availability),
                muted: system_muted,
                source: SystemAudio { capture_info },
            },
            microphone,
            mixed_audio,
            control: Arc::clone(&control),
        })
    })();
    if result.is_err() {
        control.stop();
    }
    result
}

fn capture_running() -> bool {
    (unsafe { sys::mrec_is_running() != 0 })
        || CAPTURE_CONTEXTS
            .lock()
            .map(|contexts| contexts.is_some())
            .unwrap_or(true)
}

fn meetings_watching() -> bool {
    unsafe { sys::mrec_is_watching() != 0 }
}

pub mod meetings {
    use super::{AudioProcess, Error, Meeting, MeetingEvent, Watcher};

    /// Every live process doing audio IO.
    ///
    /// # Errors
    /// Returns a platform or audio-service error if enumeration fails.
    pub fn audio_processes() -> Result<Vec<AudioProcess>, Error> {
        super::list_audio_processes()
    }

    /// Applications doing audio IO, grouped by owning PID, including helpers.
    /// Pass `pid` to capture the app; no meeting scan or Accessibility grant is needed.
    ///
    /// # Errors
    /// Returns a platform or audio-service error if enumeration fails.
    pub fn audio_apps() -> Result<Vec<AudioProcess>, Error> {
        super::list_audio_apps()
    }

    /// Point-in-time scan, highest confidence first.
    /// Use [`Meeting::should_record`] to select calls.
    ///
    /// # Errors
    /// Returns a platform or audio-service error if scanning fails.
    pub fn scan() -> Result<Vec<Meeting>, Error> {
        super::scan_meetings()
    }

    /// Watch for meetings starting, changing and ending.
    ///
    /// The handler runs on an internal serial queue, so it may allocate and
    /// block.
    ///
    /// # Errors
    /// Returns [`Error::AlreadyRunning`] if a watcher is active, or a platform
    /// or initialization error if the watcher cannot start.
    pub fn watch<F>(handler: F) -> Result<Watcher, Error>
    where
        F: FnMut(MeetingEvent, &Meeting) + Send + 'static,
    {
        super::watch_meetings(handler)
    }

    /// Whether the process-wide meeting watcher is active.
    pub fn watching() -> bool {
        super::meetings_watching()
    }
}

pub mod capture {
    use super::{CaptureOptions, CaptureSession, CaptureTarget, Error};

    /// Start capturing one process target or the system mix.
    ///
    /// Native initialization may block for six seconds. Cancellation during
    /// initialization is returned after that attempt has been cleaned up.
    ///
    /// # Errors
    /// Returns [`Error::AlreadyRunning`] if another recording is active,
    /// [`Error::Permission`] if access is denied, [`Error::Capture`] for invalid
    /// options or unavailable system audio, or [`Error::Cancelled`] if startup
    /// is cancelled. Platform and initialization failures return
    /// [`Error::UnsupportedOs`] or [`Error::Internal`].
    pub fn start(target: CaptureTarget, options: CaptureOptions) -> Result<CaptureSession, Error> {
        super::start_capture(target, options)
    }

    /// Whether capture is active, including while paused or a source is interrupted.
    pub fn running() -> bool {
        super::capture_running()
    }
}

#[cfg(test)]
mod capture_tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::{PacketMeta, TrackQueue, STATE_PAUSED, STATE_RECORDING};

    fn write(
        queue: &TrackQueue,
        frames: &[f32],
        frame_count: u32,
        channels: u32,
        sample_rate: f64,
        host_time_ns: u64,
        state: &AtomicUsize,
    ) {
        queue.write(
            frames.iter().copied(),
            PacketMeta {
                frame_count,
                channels,
                sample_rate,
                host_time_ns,
                segment: state.load(std::sync::atomic::Ordering::Acquire) >> 2,
                ..PacketMeta::default()
            },
            state,
        );
    }

    struct CaptureHarness {
        session: super::CaptureSession,
        system_audio: super::TrackCallbackContext,
        microphone: super::TrackCallbackContext,
        events: super::EventContext,
    }

    impl CaptureHarness {
        fn new(system_channels: u32) -> Self {
            use std::sync::{Arc, Mutex};
            let state = Arc::new(AtomicUsize::new(STATE_RECORDING));
            let system_queue = Arc::new(TrackQueue::new());
            let microphone_queue = Arc::new(TrackQueue::new());
            let system_muted = Arc::new(AtomicBool::new(false));
            let microphone_muted = Arc::new(AtomicBool::new(false));
            let system_status = Arc::new(super::SystemAudioStatus::default());
            let microphone_status = Arc::new(super::MicrophoneStatus::default());
            *microphone_status.device_name.lock().unwrap() = Some("Initial microphone".into());
            let target = super::CaptureTarget::Process { pid: 123 };
            let capture_info = Arc::clone(system_status.capture_info.get_or_init(|| {
                Arc::new(Mutex::new(super::CaptureInfo {
                    requested_target: target,
                    actual_target: target,
                    fallback: None,
                    volume_dependent: false,
                    includes_recorder_audio: false,
                }))
            }));
            let events = Arc::new(super::EventQueue::default());
            Self {
                session: super::CaptureSession {
                    system_audio: super::AudioTrack {
                        sample_rate: 48_000.0,
                        channels: system_channels,
                        queue: Arc::clone(&system_queue),
                        availability: Arc::clone(&system_status.availability),
                        muted: Arc::clone(&system_muted),
                        source: super::SystemAudio { capture_info },
                    },
                    microphone: Some(super::AudioTrack {
                        sample_rate: 44_100.0,
                        channels: 2,
                        queue: Arc::clone(&microphone_queue),
                        availability: Arc::clone(&microphone_status.availability),
                        muted: Arc::clone(&microphone_muted),
                        source: super::Microphone {
                            device_name: Arc::clone(&microphone_status.device_name),
                        },
                    }),
                    mixed_audio: None,
                    control: Arc::new(super::CaptureControl {
                        state: Arc::clone(&state),
                        queues: vec![Arc::clone(&system_queue), Arc::clone(&microphone_queue)],
                        raw_queues: vec![Arc::clone(&system_queue), Arc::clone(&microphone_queue)],
                        events: Arc::clone(&events),
                        lifecycle: Mutex::new(()),
                    }),
                },
                system_audio: super::TrackCallbackContext {
                    queue: system_queue,
                    mix_queue: None,
                    state: Arc::clone(&state),
                    muted: system_muted,
                },
                microphone: super::TrackCallbackContext {
                    queue: microphone_queue,
                    mix_queue: None,
                    state,
                    muted: microphone_muted,
                },
                events: super::EventContext {
                    target,
                    queue: events,
                    system_audio: system_status,
                    microphone: microphone_status,
                },
            }
        }

        fn audio(&self, track: super::Track, samples: &[f32], channels: u32, rate: f64, time: u64) {
            let context = match track {
                super::Track::SystemAudio => &self.system_audio,
                super::Track::Microphone => &self.microphone,
            };
            unsafe {
                super::audio_trampoline(
                    samples.as_ptr(),
                    (samples.len() / channels as usize) as u32,
                    channels,
                    rate,
                    time,
                    (context as *const super::TrackCallbackContext)
                        .cast_mut()
                        .cast(),
                );
            }
        }

        fn event(&self, track: super::Track, kind: i32, reason: i32, device: &str, message: &str) {
            let mut event = super::sys::TrackEvent {
                track: match track {
                    super::Track::SystemAudio => super::sys::MREC_TRACK_SYSTEM_AUDIO,
                    super::Track::Microphone => super::sys::MREC_TRACK_MICROPHONE,
                },
                kind,
                reason,
                host_time_ns: 1_000_000_000,
                device_name: [0; 256],
                message: [0; 512],
                capture_info: unsafe { std::mem::zeroed() },
            };
            for (out, byte) in event.device_name.iter_mut().zip(device.bytes()) {
                *out = byte as _;
            }
            for (out, byte) in event.message.iter_mut().zip(message.bytes()) {
                *out = byte as _;
            }
            unsafe {
                super::track_event_trampoline(
                    &event,
                    (&self.events as *const super::EventContext)
                        .cast_mut()
                        .cast(),
                );
            }
        }

        fn stop(&self) {
            self.session.control.stop_with(|| {});
        }
    }

    #[test]
    fn track_events_keep_order_and_update_public_status_before_delivery() {
        use super::{
            sys::*, CaptureState, InterruptionReason::*, Track, TrackAvailability, TrackEvent,
        };
        let capture = CaptureHarness::new(1);
        let session = &capture.session;
        let system = session.system_audio();
        let microphone = session.microphone().unwrap();
        capture.event(
            Track::SystemAudio,
            MREC_TRACK_DEGRADED,
            MREC_TRACK_REASON_SERVICE_RESET,
            "",
            "one lost",
        );
        assert_eq!(system.availability(), TrackAvailability::Degraded);
        assert!(!system.is_interrupted());
        capture.event(
            Track::SystemAudio,
            MREC_TRACK_INTERRUPTED,
            MREC_TRACK_REASON_FORMAT_CHANGED,
            "",
            "all lost",
        );
        assert!(system.is_interrupted());
        capture.event(
            Track::Microphone,
            MREC_TRACK_INTERRUPTED,
            MREC_TRACK_REASON_DEVICE_CHANGED,
            "",
            "input changed",
        );
        assert!(microphone.is_interrupted());
        capture.event(
            Track::Microphone,
            MREC_TRACK_DEVICE_CHANGED,
            0,
            "Replacement microphone",
            "",
        );
        assert_eq!(
            microphone.device_name().as_deref(),
            Some("Replacement microphone")
        );
        assert!(microphone.is_interrupted());
        capture.event(Track::Microphone, MREC_TRACK_RESUMED, 0, "", "");
        assert_eq!(microphone.availability(), TrackAvailability::Live);
        capture.event(
            Track::SystemAudio,
            MREC_TRACK_DEGRADED,
            MREC_TRACK_REASON_SERVICE_RESET,
            "",
            "one recovered",
        );
        capture.event(Track::SystemAudio, MREC_TRACK_RESUMED, 0, "", "");
        assert_eq!(system.availability(), TrackAvailability::Live);
        assert_eq!(session.state(), CaptureState::Recording);
        let expected = [
            TrackEvent::Degraded {
                track: Track::SystemAudio,
                reason: ServiceReset,
                message: "one lost".into(),
            },
            TrackEvent::Interrupted {
                track: Track::SystemAudio,
                reason: FormatChanged,
                message: "all lost".into(),
            },
            TrackEvent::Interrupted {
                track: Track::Microphone,
                reason: DeviceChanged,
                message: "input changed".into(),
            },
            TrackEvent::DeviceChanged {
                device_name: "Replacement microphone".into(),
            },
            TrackEvent::Resumed {
                track: Track::Microphone,
            },
            TrackEvent::Degraded {
                track: Track::SystemAudio,
                reason: ServiceReset,
                message: "one recovered".into(),
            },
            TrackEvent::Resumed {
                track: Track::SystemAudio,
            },
        ];
        capture.stop();
        for event in expected {
            assert_eq!(session.recv_event(), Some(event));
        }
        assert_eq!(session.recv_event(), None);
    }

    #[test]
    fn app_exit_keeps_the_microphone_and_session_available() {
        use super::{
            sys::*, CaptureState, InterruptionReason, Track, TrackAvailability, TrackEvent,
        };
        use std::sync::atomic::Ordering;
        let capture = CaptureHarness::new(1);
        capture.event(
            Track::SystemAudio,
            MREC_TRACK_INTERRUPTED,
            MREC_TRACK_REASON_APP_EXITED,
            "",
            "target exited",
        );
        let session = &capture.session;
        assert_eq!(session.state(), CaptureState::Recording);
        assert!(session.system_audio().is_interrupted());
        assert_eq!(
            session.microphone().unwrap().availability(),
            TrackAvailability::Live
        );
        assert!(!session.system_audio().queue.closed.load(Ordering::Acquire));
        capture.audio(
            Track::Microphone,
            &[0.25, -0.25, 0.5, -0.5],
            2,
            44_100.0,
            42,
        );
        capture.stop();
        let packet = session.microphone().unwrap().recv().unwrap();
        assert_eq!(packet.frames, [0.25, -0.25, 0.5, -0.5]);
        assert_eq!(
            (packet.frame_count, packet.channels, packet.sample_rate),
            (2, 2, 44_100.0)
        );
        assert_eq!(packet.host_time_ns, 42);
        assert_eq!(
            session.recv_event(),
            Some(TrackEvent::Interrupted {
                track: Track::SystemAudio,
                reason: InterruptionReason::AppExited,
                message: "target exited".into(),
            })
        );
        assert!(session.system_audio().recv().is_none());
        assert!(session.microphone().unwrap().recv().is_none());
        assert!(session.system_audio().is_interrupted());
    }

    #[test]
    fn independent_tracks_keep_per_packet_formats_and_shared_timestamps() {
        use super::Track;
        for channels in [1, 2] {
            let capture = CaptureHarness::new(channels);
            let system_samples = vec![0.25; 2 * channels as usize];
            capture.audio(
                Track::SystemAudio,
                &system_samples,
                channels,
                48_000.0,
                1_000_000_000,
            );
            capture.audio(
                Track::Microphone,
                &[0.5, -0.5, 0.75, -0.75],
                2,
                44_100.0,
                1_000_000_000,
            );
            capture.audio(
                Track::SystemAudio,
                &[0.125, -0.125],
                2,
                32_000.0,
                2_000_000_000,
            );
            capture.stop();
            let system = capture.session.system_audio();
            let first = system.recv().unwrap();
            assert_eq!(first.frames, system_samples);
            assert_eq!(
                (first.frame_count, first.channels, first.sample_rate),
                (2, channels, 48_000.0)
            );
            let recovered = system.recv().unwrap();
            assert_eq!(recovered.frames, [0.125, -0.125]);
            assert_eq!(
                (
                    recovered.frame_count,
                    recovered.channels,
                    recovered.sample_rate
                ),
                (1, 2, 32_000.0)
            );
            assert_eq!(recovered.host_time_ns, 2_000_000_000);
            assert_eq!(
                (system.channels(), system.sample_rate()),
                (channels, 48_000.0)
            );
            let microphone = capture.session.microphone().unwrap().recv().unwrap();
            assert_eq!(
                (
                    microphone.frame_count,
                    microphone.channels,
                    microphone.sample_rate
                ),
                (2, 2, 44_100.0)
            );
            assert_eq!(microphone.host_time_ns, first.host_time_ns);
            assert_eq!(microphone.dropped_samples, 0);
        }
    }

    #[test]
    fn silent_packets_keep_both_tracks_live_and_preserve_metadata() {
        use super::{CaptureState, Track, TrackAvailability};
        let capture = CaptureHarness::new(1);
        for track in [Track::SystemAudio, Track::Microphone] {
            capture.audio(track, &[0.0, 0.0], 1, 48_000.0, 1_120_000_000);
        }
        for track in [
            &capture.session.system_audio().queue,
            &capture.session.microphone().unwrap().queue,
        ] {
            let packet = track.recv().unwrap();
            assert_eq!(packet.frames, [0.0, 0.0]);
            assert_eq!(packet.frame_count, 2);
            assert_eq!(packet.channels, 1);
            assert_eq!(packet.sample_rate, 48_000.0);
            assert_eq!(packet.host_time_ns, 1_120_000_000);
            assert_eq!(packet.dropped_samples, 0);
        }
        assert_eq!(
            capture.session.system_audio().availability(),
            TrackAvailability::Live
        );
        assert_eq!(
            capture.session.microphone().unwrap().availability(),
            TrackAvailability::Live
        );
        assert_eq!(capture.session.state(), CaptureState::Recording);
        assert!(capture.session.try_recv_event().is_none());
        capture.stop();
    }

    #[test]
    fn pause_excludes_both_raw_tracks_but_keeps_source_events() {
        use super::{sys::*, CaptureState, Track};
        let capture = CaptureHarness::new(1);
        for track in [Track::SystemAudio, Track::Microphone] {
            capture.audio(track, &[0.25], 1, 48_000.0, 1_000_000_000);
        }
        capture.session.pause();
        capture.session.pause();
        assert_eq!(capture.session.state(), CaptureState::Paused);
        for track in [Track::SystemAudio, Track::Microphone] {
            capture.audio(track, &[1.0], 1, 48_000.0, 2_000_000_000);
        }
        capture.event(
            Track::SystemAudio,
            MREC_TRACK_INTERRUPTED,
            MREC_TRACK_REASON_DEVICE_REMOVED,
            "",
            "device lost",
        );
        assert!(capture.session.system_audio().is_interrupted());
        assert!(capture.session.try_recv_event().is_some());
        capture.session.resume();
        capture.session.resume();
        for track in [Track::SystemAudio, Track::Microphone] {
            capture.audio(track, &[0.5], 1, 48_000.0, 60_000_000_000);
        }
        capture.stop();
        for track in [
            &capture.session.system_audio().queue,
            &capture.session.microphone().unwrap().queue,
        ] {
            let packet = track.recv().unwrap();
            assert_eq!(packet.frames, [0.5]);
            assert_eq!(packet.host_time_ns, 60_000_000_000);
            assert_eq!(packet.dropped_samples, 0);
            assert!(track.recv().is_none());
        }
    }

    #[test]
    fn stop_drains_both_tracks_and_final_events_exactly_once() {
        use super::{sys::*, CaptureState, Track};
        use std::sync::atomic::Ordering;
        let capture = CaptureHarness::new(1);
        for track in [Track::SystemAudio, Track::Microphone] {
            capture.audio(track, &[0.25], 1, 48_000.0, 1_000_000_000);
        }
        let native_stops = AtomicUsize::new(0);
        capture.session.control.stop_with(|| {
            native_stops.fetch_add(1, Ordering::Relaxed);
            for track in [Track::SystemAudio, Track::Microphone] {
                capture.audio(track, &[0.5], 1, 48_000.0, 2_000_000_000);
            }
            capture.event(
                Track::SystemAudio,
                MREC_TRACK_INTERRUPTED,
                MREC_TRACK_REASON_APP_EXITED,
                "",
                "target exited",
            );
        });
        capture.session.control.stop_with(|| {
            native_stops.fetch_add(1, Ordering::Relaxed);
        });
        capture.session.pause();
        capture.session.resume();
        assert_eq!(native_stops.load(Ordering::Relaxed), 1);
        assert_eq!(capture.session.state(), CaptureState::Stopped);
        for track in [
            &capture.session.system_audio().queue,
            &capture.session.microphone().unwrap().queue,
        ] {
            assert_eq!(track.recv().unwrap().frames, [0.25]);
            assert_eq!(track.recv().unwrap().frames, [0.5]);
            assert!(track.recv().is_none());
        }
        assert!(capture.session.recv_event().is_some());
        assert!(capture.session.recv_event().is_none());
    }

    #[test]
    fn unknown_events_do_not_change_track_status_or_enter_the_queue() {
        use super::{sys::*, InterruptionReason, Track, TrackAvailability, TrackEvent};
        let capture = CaptureHarness::new(1);
        capture.event(Track::Microphone, 99, 0, "unused", "unused");
        let invalid_track = super::sys::TrackEvent {
            track: 99,
            kind: MREC_TRACK_INTERRUPTED,
            reason: MREC_TRACK_REASON_DEVICE_REMOVED,
            host_time_ns: 0,
            device_name: [0; 256],
            message: [0; 512],
            capture_info: unsafe { std::mem::zeroed() },
        };
        unsafe {
            super::track_event_trampoline(
                &invalid_track,
                (&capture.events as *const super::EventContext)
                    .cast_mut()
                    .cast(),
            );
        }
        assert_eq!(
            capture.session.system_audio().availability(),
            TrackAvailability::Live
        );
        assert_eq!(
            capture.session.microphone().unwrap().availability(),
            TrackAvailability::Live
        );
        assert_eq!(
            capture
                .session
                .microphone()
                .unwrap()
                .device_name()
                .as_deref(),
            Some("Initial microphone")
        );
        assert!(capture.session.try_recv_event().is_none());
        capture.event(
            Track::Microphone,
            MREC_TRACK_INTERRUPTED,
            99,
            "",
            "unknown reason",
        );
        assert_eq!(
            capture.session.try_recv_event(),
            Some(TrackEvent::Interrupted {
                track: Track::Microphone,
                reason: InterruptionReason::Unknown,
                message: "unknown reason".into(),
            })
        );
        capture.stop();
    }

    #[test]
    fn track_queue_drains_final_packets_while_producer_closes() {
        use std::{sync::Arc, thread};

        for _ in 0..32 {
            let queue = Arc::new(TrackQueue::new());
            let producer = Arc::clone(&queue);
            let writer = thread::spawn(move || {
                let state = AtomicUsize::new(STATE_RECORDING);
                for index in 0..128 {
                    write(&producer, &[0.25], 1, 1, 48_000.0, index * 20_833, &state);
                    thread::yield_now();
                }
                producer.close();
                write(&producer, &[1.0], 1, 1, 48_000.0, 3_000_000, &state);
            });
            let mut frames = Vec::new();
            while let Some(chunk) = queue.recv() {
                frames.extend(chunk.frames);
            }
            writer.join().unwrap();
            assert_eq!(frames, vec![0.25; 128]);
            assert!(queue.recv().is_none());
        }
    }

    #[test]
    fn track_queue_never_coalesces_across_format_changes() {
        let queue = TrackQueue::new();
        let state = AtomicUsize::new(STATE_RECORDING);
        write(&queue, &[1.0], 1, 1, 48_000.0, 1, &state);
        write(&queue, &[2.0, 3.0], 1, 2, 44_100.0, 2, &state);

        let first = queue.recv().unwrap();
        assert_eq!(first.frames, [1.0]);
        assert_eq!(first.sample_rate, 48_000.0);
        assert_eq!(first.channels, 1);

        let second = queue.recv().unwrap();
        assert_eq!(second.frames, [2.0, 3.0]);
        assert_eq!(second.frame_count, 1);
        assert_eq!(second.sample_rate, 44_100.0);
        assert_eq!(second.channels, 2);
        queue.close();
    }

    #[test]
    fn track_queue_never_coalesces_across_timestamp_gaps() {
        let queue = TrackQueue::new();
        let state = AtomicUsize::new(STATE_RECORDING);
        write(&queue, &[1.0], 1, 1, 48_000.0, 1_000_000, &state);
        write(&queue, &[2.0], 1, 1, 48_000.0, 20_000_000, &state);

        assert_eq!(queue.recv().unwrap().frames, [1.0]);
        assert_eq!(queue.recv().unwrap().frames, [2.0]);
        queue.close();
    }

    #[test]
    fn track_queue_reports_a_drop_on_the_first_packet_after_the_gap() {
        let queue = TrackQueue::new();
        let state = AtomicUsize::new(STATE_RECORDING);
        write(&queue, &[1.0], 1, 1, 48_000.0, 1_000_000, &state);
        let oversized = vec![0.0; super::TRACK_CAPACITY + 1];
        write(
            &queue,
            &oversized,
            oversized.len() as u32,
            1,
            48_000.0,
            2_000_000,
            &state,
        );
        write(&queue, &[2.0], 1, 1, 48_000.0, 3_000_000, &state);

        let before_gap = queue.recv().unwrap();
        assert_eq!(before_gap.frames, [1.0]);
        assert_eq!(before_gap.dropped_samples, 0);
        let after_gap = queue.recv().unwrap();
        assert_eq!(after_gap.frames, [2.0]);
        assert_eq!(after_gap.dropped_samples, oversized.len());
        assert_eq!(
            queue.dropped.load(std::sync::atomic::Ordering::Relaxed),
            oversized.len()
        );
        queue.close();
    }

    #[test]
    fn packets_keep_pause_boundaries_and_reject_stale_callbacks() {
        let queue = TrackQueue::new();
        let state = AtomicUsize::new(STATE_RECORDING);
        write(&queue, &[2.0], 1, 1, 48_000.0, 0, &state);
        queue.clear();
        write(&queue, &[0.25], 1, 1, 48_000.0, 1, &state);
        state.store(STATE_PAUSED, std::sync::atomic::Ordering::Release);
        write(&queue, &[1.0], 1, 1, 48_000.0, 2, &state);
        state.store(4, std::sync::atomic::Ordering::Release);
        write(&queue, &[0.5], 1, 1, 48_000.0, 3, &state);
        queue.write(
            [1.0].into_iter(),
            PacketMeta {
                frame_count: 1,
                channels: 1,
                sample_rate: 48_000.0,
                host_time_ns: 4,
                segment: 0,
                ..PacketMeta::default()
            },
            &state,
        );
        queue.close();
        let first = queue.try_recv().unwrap();
        let second = queue.try_recv().unwrap();
        assert_eq!((first.segment, first.audio.frames), (0, vec![0.25]));
        assert_eq!((second.segment, second.audio.frames), (1, vec![0.5]));
        assert!(queue.try_recv().is_none());
    }

    #[test]
    fn native_callback_sends_the_same_samples_to_track_and_mix() {
        use super::{audio_trampoline, TrackCallbackContext};
        use std::sync::Arc;
        let state = Arc::new(AtomicUsize::new(STATE_RECORDING));
        let raw = Arc::new(TrackQueue::new());
        let mixed = Arc::new(TrackQueue::new());
        let context = TrackCallbackContext {
            queue: Arc::clone(&raw),
            mix_queue: Some(Arc::clone(&mixed)),
            state,
            muted: Arc::new(AtomicBool::new(false)),
        };
        let samples = [0.25, -0.5];
        for (muted, expected) in [(false, samples), (true, [0.0, 0.0])] {
            context.muted.store(muted, Ordering::Release);
            unsafe {
                audio_trampoline(
                    samples.as_ptr(),
                    2,
                    1,
                    48_000.0,
                    42,
                    (&context as *const TrackCallbackContext).cast_mut().cast(),
                );
            }
            for queue in [&raw, &mixed] {
                let packet = queue.try_recv().unwrap().audio;
                assert_eq!(packet.frames, expected);
                assert_eq!(packet.host_time_ns, 42);
                assert!(queue.try_recv().is_none());
            }
        }
    }

    #[test]
    fn stopping_retains_native_flush_callbacks_but_paused_capture_does_not() {
        use super::{audio_trampoline, CaptureControl, EventQueue, TrackCallbackContext};
        use std::sync::{Arc, Mutex};
        for phase in [STATE_RECORDING, STATE_PAUSED] {
            let state = Arc::new(AtomicUsize::new(phase));
            let queue = Arc::new(TrackQueue::new());
            let mixed = Arc::new(TrackQueue::new());
            let context = TrackCallbackContext {
                queue: queue.clone(),
                mix_queue: Some(mixed.clone()),
                state: state.clone(),
                muted: Arc::new(AtomicBool::new(false)),
            };
            let control = CaptureControl {
                state,
                queues: vec![queue.clone(), mixed.clone()],
                raw_queues: vec![queue.clone()],
                events: Arc::new(EventQueue::default()),
                lifecycle: Mutex::new(()),
            };
            control.stop_with(|| unsafe {
                audio_trampoline(
                    [0.25f32, -0.5].as_ptr(),
                    2,
                    1,
                    48000.0,
                    42,
                    (&context as *const TrackCallbackContext).cast_mut().cast(),
                );
            });
            for output in [queue, mixed] {
                let packet = output.recv();
                if phase == STATE_RECORDING {
                    assert_eq!(packet.unwrap().frames, [0.25, -0.5]);
                } else {
                    assert!(packet.is_none());
                }
                assert!(output.recv().is_none());
            }
        }
    }

    #[test]
    fn track_events_update_availability_and_skip_unknown_types() {
        use super::{
            sys, track_event_trampoline, EventContext, EventQueue, InterruptionReason,
            MicrophoneStatus, SystemAudioStatus, Track, TrackEvent,
        };
        use std::{
            mem,
            sync::{atomic::Ordering, Arc},
        };
        let context = EventContext {
            target: super::CaptureTarget::System,
            queue: Arc::new(EventQueue::default()),
            system_audio: Arc::new(SystemAudioStatus::default()),
            microphone: Arc::new(MicrophoneStatus::default()),
        };
        let publish = |kind| {
            let mut event: sys::TrackEvent = unsafe { mem::zeroed() };
            event.kind = kind;
            event.reason = sys::MREC_TRACK_REASON_DEVICE_REMOVED;
            unsafe {
                track_event_trampoline(&event, (&context as *const EventContext).cast_mut().cast())
            };
        };
        let availability = || context.system_audio.availability.load(Ordering::Acquire);

        publish(sys::MREC_TRACK_DEGRADED);
        // A newer native event type leaves the track as it was.
        publish(99);
        assert_eq!(availability(), 1);
        assert!(matches!(
            context.queue.try_recv(),
            Some(TrackEvent::Degraded {
                track: Track::SystemAudio,
                reason: InterruptionReason::DeviceRemoved,
                ..
            })
        ));
        assert!(context.queue.try_recv().is_none());

        publish(sys::MREC_TRACK_RESUMED);
        assert_eq!(availability(), 0);
        assert!(matches!(
            context.queue.try_recv(),
            Some(TrackEvent::Resumed {
                track: Track::SystemAudio
            })
        ));
    }

    #[test]
    fn capture_path_events_update_state_without_changing_source_availability() {
        let capture = CaptureHarness::new(1);
        let mut event: super::sys::TrackEvent = unsafe { std::mem::zeroed() };
        event.kind = super::sys::MREC_TRACK_CAPTURE_CHANGED;
        event.capture_info.actual_scope = 1;
        event.capture_info.reason = 1;
        event.capture_info.volume_dependent = 1;
        event.capture_info.includes_recorder = 1;
        for (out, byte) in event
            .capture_info
            .app_id
            .iter_mut()
            .zip(b"com.microsoft.teams2")
        {
            *out = *byte as _;
        }
        unsafe {
            super::track_event_trampoline(
                &event,
                (&capture.events as *const super::EventContext)
                    .cast_mut()
                    .cast(),
            );
        }
        let info = capture.session.system_audio().capture_info();
        assert_eq!(info.actual_target, super::CaptureTarget::System);
        assert_eq!(
            info.requested_target,
            super::CaptureTarget::Process { pid: 123 }
        );
        assert!(matches!(info.fallback.as_ref(),
            Some(super::CaptureFallback::ProcessCaptureIncompatible { app_id })
            if app_id.as_deref() == Some("com.microsoft.teams2")));
        assert!(info.volume_dependent && info.includes_recorder_audio);
        assert_eq!(
            capture.session.try_recv_event(),
            Some(super::TrackEvent::CaptureChanged(info))
        );
        assert_eq!(
            capture.session.system_audio().availability(),
            super::TrackAvailability::Live
        );
    }

    #[test]
    fn cancelled_requests_do_not_start_native_work() {
        use super::{
            capture, permissions, CancellationToken, CaptureOptions, CaptureTarget, Error,
            Permission,
        };
        use std::time::Duration;
        let token = CancellationToken::new();
        token.cancel();
        assert!(matches!(
            capture::start(
                CaptureTarget::System,
                CaptureOptions {
                    cancellation: Some(token.clone()),
                    ..CaptureOptions::default()
                }
            ),
            Err(Error::Cancelled)
        ));
        assert_eq!(
            permissions::request_and_wait(
                Permission::Microphone,
                Duration::from_secs(10),
                Some(&token)
            ),
            Err(Error::Cancelled)
        );
    }

    #[test]
    fn zero_mix_rate_is_rejected_before_capture_starts() {
        use super::{capture, CaptureOptions, CaptureTarget, Error, MixedAudioOptions};
        assert!(matches!(
            capture::start(
                CaptureTarget::System,
                CaptureOptions {
                    mix: Some(MixedAudioOptions { sample_rate: 0 }),
                    ..CaptureOptions::default()
                }
            ),
            Err(Error::Capture(_))
        ));
    }

    #[test]
    fn microphone_effects_are_independent_and_require_a_microphone() {
        use super::{capture, CaptureOptions, CaptureTarget, Error, MicrophoneProcessing};
        for mask in 0..8 {
            let settings = MicrophoneProcessing {
                echo_cancellation: mask & 1 != 0,
                noise_suppression: mask & 2 != 0,
                auto_gain_control: mask & 4 != 0,
            };
            assert_eq!(settings.flags(), mask << 8);
        }
        assert!(matches!(
            capture::start(
                CaptureTarget::System,
                CaptureOptions {
                    microphone_processing: MicrophoneProcessing {
                        echo_cancellation: true,
                        ..Default::default()
                    },
                    ..Default::default()
                }
            ),
            Err(Error::Capture(_))
        ));
    }

    #[test]
    fn cancellation_wakes_permission_wait_without_polling_delay() {
        use super::{CancellationToken, Error};
        use std::{sync::mpsc, thread, time::Duration};
        let token = CancellationToken::new();
        let waiting = token.clone();
        let (send, recv) = mpsc::channel();
        let worker = thread::spawn(move || {
            send.send(waiting.wait(Duration::from_secs(60))).unwrap();
        });
        token.cancel();
        assert_eq!(
            recv.recv_timeout(Duration::from_secs(1)).unwrap(),
            Err(Error::Cancelled)
        );
        worker.join().unwrap();
    }

    #[test]
    fn cancellation_stops_registered_capture_and_preserves_tail() {
        use super::{CancellationToken, CaptureState, Track};
        use std::sync::atomic::Ordering;
        let capture = CaptureHarness::new(1);
        for track in [Track::SystemAudio, Track::Microphone] {
            capture.audio(track, &[0.25], 1, 48_000.0, 42);
        }
        let token = CancellationToken::new();
        token.register(&capture.session.control).unwrap();
        token.cancel();
        token.cancel();
        assert_eq!(capture.session.state(), CaptureState::Stopped);
        for track in [
            &capture.session.system_audio().queue,
            &capture.session.microphone().unwrap().queue,
        ] {
            assert!(track.closed.load(Ordering::Acquire));
            assert_eq!(track.recv().unwrap().frames, [0.25]);
            assert!(track.recv().is_none());
        }
        capture.stop();
    }
}
