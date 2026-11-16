// Auto-detect meetings and start/stop recording without user input.
//
// Signals watched (Zoom and Google Meet only):
//   1. Zoom desktop app in a meeting — its CptHost helper process runs only
//      during a meeting; the window title is a fallback.
//   2. Browser tab URLs — Google Meet meeting codes, Zoom join/web-client links.
//
// State machine (see `DetectorState::poll`):
//   - We only auto-stop a recording we auto-started; a manually started
//     recording is never touched.
//   - If the user stops our recording mid-meeting, we don't restart it until
//     that meeting has ended.
//
// Settings come from `meeting_detection_config.json` in the app data dir
// (re-read every poll, so edits apply without a restart).

use std::collections::HashSet;
use std::time::Duration;

use serde::Deserialize;
use tauri::{AppHandle, Manager, Runtime};
use tokio::process::Command;

use crate::tray;

const POLL_INTERVAL: Duration = Duration::from_secs(10);

/// osascript can hang on an unresponsive browser or a pending Automation
/// permission prompt; give up on that poll rather than stalling the watcher.
const OSASCRIPT_TIMEOUT: Duration = Duration::from_secs(8);

/// Starting a recording is asynchronous (page navigation, model load). Allow
/// this many polls for it to begin before treating the start as failed.
const START_GRACE_POLLS: u32 = 6;

const CONFIG_FILE: &str = "meeting_detection_config.json";

/// Zoom helper process that exists only while a meeting is in progress.
const ZOOM_IN_MEETING_PROCESS: &str = "CptHost";
const ZOOM_PROCESS: &str = "zoom.us";

/// Fallback: substring in Zoom's window title that means we're in a meeting
/// (active meeting shows "Zoom Meeting", idle shows "Zoom" / "Zoom Workplace").
const ZOOM_IN_MEETING_TITLE_SUBSTRING: &str = "Meeting";

const MEET_HOST_PREFIX: &str = "meet.google.com/";

/// Substrings that mark a browser tab URL as a Zoom meeting.
const ZOOM_URL_PATTERNS: &[&str] = &[
    "zoom.us/j/",  // Zoom join links
    "zoom.us/wc/", // Zoom web-client meeting (also matches app.zoom.us/wc/)
];

/// Browsers we can query for open tabs via AppleScript (process name == app name).
const BROWSERS: &[&str] = &[
    "Google Chrome",
    "Google Chrome Canary",
    "Brave Browser",
    "Microsoft Edge",
    "Safari",
    "Arc",
    "Wavebox",
    "Vivaldi",
    "Orion",
    "SigmaOS",
];

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
struct DetectorConfig {
    enabled: bool,
    auto_record_start_enabled: bool,
    auto_record_end_enabled: bool,
    /// How long the meeting signal must be gone before we stop our recording.
    auto_record_end_delay_seconds: u64,
}

impl Default for DetectorConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_record_start_enabled: true,
            auto_record_end_enabled: true,
            auto_record_end_delay_seconds: 60,
        }
    }
}

impl DetectorConfig {
    /// Missing or unreadable config falls back to the defaults.
    fn load<R: Runtime>(app: &AppHandle<R>) -> Self {
        app.path()
            .app_data_dir()
            .ok()
            .and_then(|dir| std::fs::read_to_string(dir.join(CONFIG_FILE)).ok())
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    /// Consecutive polls without a meeting signal before the meeting counts as
    /// over. A single poll can miss a live meeting (slow osascript, a reloaded
    /// tab), so the default is several polls; never less than one.
    fn misses_before_stop(&self) -> u32 {
        let polls = self
            .auto_record_end_delay_seconds
            .div_ceil(POLL_INTERVAL.as_secs());
        polls.clamp(1, u32::MAX as u64) as u32
    }
}

#[derive(Debug, PartialEq)]
enum Action {
    None,
    Start,
    Stop,
}

#[derive(Debug, Default)]
struct DetectorState {
    /// We started the current (or still-starting) recording.
    auto_started: bool,
    /// We asked for a recording and haven't seen it begin yet.
    start_pending: bool,
    pending_polls: u32,
    /// Consecutive polls with no meeting signal.
    missed_polls: u32,
    /// Don't auto-start again until the current meeting has ended.
    suppressed: bool,
}

impl DetectorState {
    fn poll(&mut self, meeting_active: bool, recording: bool, config: &DetectorConfig) -> Action {
        if meeting_active {
            self.missed_polls = 0;
        } else {
            self.missed_polls = self.missed_polls.saturating_add(1);
        }
        let meeting_over = self.missed_polls >= config.misses_before_stop();
        if meeting_over {
            self.suppressed = false;
        }

        match (recording, self.auto_started) {
            // Our recording is running → stop once the meeting is really over.
            (true, true) => {
                self.start_pending = false;
                if meeting_over && config.auto_record_end_enabled {
                    self.auto_started = false;
                    return Action::Stop;
                }
                Action::None
            }

            // We own a recording that isn't running.
            (false, true) => {
                if self.start_pending && self.pending_polls < START_GRACE_POLLS {
                    self.pending_polls += 1;
                    return Action::None;
                }
                if self.start_pending {
                    log::warn!("[auto-detect] recording did not start → not retrying for this meeting");
                } else {
                    log::info!("[auto-detect] recording stopped manually → not restarting for this meeting");
                }
                self.auto_started = false;
                self.start_pending = false;
                self.suppressed = !meeting_over;
                Action::None
            }

            (false, false) => {
                if meeting_active && !self.suppressed && config.auto_record_start_enabled {
                    self.auto_started = true;
                    self.start_pending = true;
                    self.pending_polls = 0;
                    return Action::Start;
                }
                Action::None
            }

            // Manually started recording → never touched.
            (true, false) => Action::None,
        }
    }
}

/// True for `abc-defg-hij`, the shape of a Google Meet meeting code.
fn is_meet_code(segment: &str) -> bool {
    let mut parts = segment.split('-');
    let shape_ok = [3, 4, 3].iter().all(|&len| {
        parts
            .next()
            .is_some_and(|p| p.len() == len && p.bytes().all(|b| b.is_ascii_lowercase()))
    });
    shape_ok && parts.next().is_none()
}

/// True if a browser tab URL is a meeting rather than, say, the Meet landing page.
fn is_meeting_url(url: &str) -> bool {
    let without_scheme = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);

    if let Some(path) = without_scheme.strip_prefix(MEET_HOST_PREFIX) {
        let first_segment = path.split(['/', '?', '#']).next().unwrap_or("");
        return is_meet_code(first_segment);
    }

    ZOOM_URL_PATTERNS.iter().any(|pat| url.contains(pat))
}

async fn running_process_names() -> HashSet<String> {
    tokio::task::spawn_blocking(|| {
        use sysinfo::System;
        let mut sys = System::new();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        sys.processes()
            .values()
            .map(|p| p.name().to_string_lossy().into_owned())
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// Run an AppleScript, returning stdout on success. `None` on failure or timeout.
async fn run_osascript(script: &str) -> Option<String> {
    let mut command = Command::new("osascript");
    command.arg("-e").arg(script).kill_on_drop(true);

    match tokio::time::timeout(OSASCRIPT_TIMEOUT, command.output()).await {
        Ok(Ok(output)) if output.status.success() => {
            Some(String::from_utf8_lossy(&output.stdout).into_owned())
        }
        Ok(_) => None,
        Err(_) => {
            log::warn!("[auto-detect] osascript timed out after {:?}", OSASCRIPT_TIMEOUT);
            None
        }
    }
}

/// Ask System Events whether any Zoom window title marks an active meeting.
/// Needs Accessibility permission; without it this is simply `false`.
async fn zoom_window_indicates_meeting() -> bool {
    let script = format!(
        r#"tell application "System Events"
            try
                tell process "{ZOOM_PROCESS}"
                    repeat with t in (name of every window)
                        if t contains "{ZOOM_IN_MEETING_TITLE_SUBSTRING}" then return "yes"
                    end repeat
                end tell
            end try
            return "no"
        end tell"#
    );
    run_osascript(&script)
        .await
        .is_some_and(|out| out.trim() == "yes")
}

async fn zoom_in_meeting(processes: &HashSet<String>) -> bool {
    if processes.contains(ZOOM_IN_MEETING_PROCESS) {
        return true;
    }
    processes.contains(ZOOM_PROCESS) && zoom_window_indicates_meeting().await
}

async fn get_tab_urls(browser: &str) -> Vec<String> {
    // One URL per line: URLs can contain ", ", AppleScript's default list separator.
    let script = format!(
        r#"tell application "{browser}"
            set urlList to {{}}
            try
                repeat with w in windows
                    repeat with t in tabs of w
                        try
                            set end of urlList to URL of t
                        end try
                    end repeat
                end repeat
            end try
            set AppleScript's text item delimiters to linefeed
            return urlList as text
        end tell"#
    );

    run_osascript(&script)
        .await
        .map(|out| {
            out.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

async fn matching_meeting_url(processes: &HashSet<String>) -> Option<String> {
    for browser in BROWSERS.iter().filter(|b| processes.contains(**b)) {
        if let Some(url) = get_tab_urls(browser)
            .await
            .into_iter()
            .find(|url| is_meeting_url(url))
        {
            return Some(url);
        }
    }
    None
}

/// Why we think a meeting is in progress, or `None` if there is no signal.
async fn detect_meeting() -> Option<String> {
    let processes = running_process_names().await;
    if zoom_in_meeting(&processes).await {
        return Some("Zoom (in meeting)".into());
    }
    matching_meeting_url(&processes)
        .await
        .map(|url| format!("url={}", url.chars().take(80).collect::<String>()))
}

/// Spawn the background watcher. Runs for the lifetime of the app.
pub fn spawn<R: Runtime>(app: AppHandle<R>) {
    tauri::async_runtime::spawn(async move {
        log::info!("[auto-detect] meeting watcher started (interval={:?})", POLL_INTERVAL);
        let mut state = DetectorState::default();

        loop {
            tokio::time::sleep(POLL_INTERVAL).await;

            let config = DetectorConfig::load(&app);
            if !config.enabled {
                state = DetectorState::default();
                continue;
            }

            let signal = detect_meeting().await;
            let recording = crate::is_recording().await;

            match state.poll(signal.is_some(), recording, &config) {
                Action::Start => {
                    log::info!(
                        "[auto-detect] meeting detected ({}) → auto-starting recording",
                        signal.as_deref().unwrap_or("unknown")
                    );
                    tray::start_recording_handler(&app);
                }
                Action::Stop => {
                    log::info!(
                        "[auto-detect] no meeting for {} polls → stopping our auto-recording",
                        state.missed_polls
                    );
                    tray::stop_recording_handler(&app);
                }
                Action::None => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> DetectorConfig {
        DetectorConfig::default()
    }

    /// Meeting seen, recording requested and running.
    fn recording_state() -> DetectorState {
        let mut state = DetectorState::default();
        assert_eq!(state.poll(true, false, &cfg()), Action::Start);
        assert_eq!(state.poll(true, true, &cfg()), Action::None);
        state
    }

    #[test]
    fn slow_start_is_not_treated_as_manual_stop() {
        let mut state = DetectorState::default();
        assert_eq!(state.poll(true, false, &cfg()), Action::Start);
        // Recording takes several polls to begin.
        for _ in 0..START_GRACE_POLLS {
            assert_eq!(state.poll(true, false, &cfg()), Action::None);
        }
        assert_eq!(state.poll(true, true, &cfg()), Action::None);
        assert!(state.auto_started && !state.suppressed);

        // ...and it is still auto-stopped when the meeting ends.
        for _ in 0..5 {
            assert_eq!(state.poll(false, true, &cfg()), Action::None);
        }
        assert_eq!(state.poll(false, true, &cfg()), Action::Stop);
    }

    #[test]
    fn failed_start_is_not_retried_during_the_same_meeting() {
        let mut state = DetectorState::default();
        assert_eq!(state.poll(true, false, &cfg()), Action::Start);
        for _ in 0..=START_GRACE_POLLS + 3 {
            assert_eq!(state.poll(true, false, &cfg()), Action::None);
        }
        assert!(state.suppressed);
    }

    #[test]
    fn brief_signal_loss_does_not_stop_recording() {
        let mut state = recording_state();
        for _ in 0..5 {
            assert_eq!(state.poll(false, true, &cfg()), Action::None);
        }
        assert_eq!(state.poll(true, true, &cfg()), Action::None);
        for _ in 0..5 {
            assert_eq!(state.poll(false, true, &cfg()), Action::None);
        }
    }

    #[test]
    fn manual_stop_survives_a_missed_poll() {
        let mut state = recording_state();
        // User stops; the same poll and the next one also miss the meeting.
        assert_eq!(state.poll(false, false, &cfg()), Action::None);
        assert_eq!(state.poll(false, false, &cfg()), Action::None);
        assert_eq!(state.poll(true, false, &cfg()), Action::None);
        assert!(state.suppressed);
    }

    #[test]
    fn auto_start_resumes_for_the_next_meeting() {
        let mut state = recording_state();
        assert_eq!(state.poll(true, false, &cfg()), Action::None); // manual stop
        for _ in 0..6 {
            assert_eq!(state.poll(false, false, &cfg()), Action::None);
        }
        assert_eq!(state.poll(true, false, &cfg()), Action::Start);
    }

    #[test]
    fn manual_recording_is_never_stopped() {
        let mut state = DetectorState::default();
        for _ in 0..20 {
            assert_eq!(state.poll(false, true, &cfg()), Action::None);
        }
        assert_eq!(state.poll(true, true, &cfg()), Action::None);
    }

    #[test]
    fn config_switches_and_delay_are_honoured() {
        let no_start = DetectorConfig { auto_record_start_enabled: false, ..cfg() };
        assert_eq!(DetectorState::default().poll(true, false, &no_start), Action::None);

        let no_end = DetectorConfig { auto_record_end_enabled: false, ..cfg() };
        let mut state = recording_state();
        for _ in 0..20 {
            assert_eq!(state.poll(false, true, &no_end), Action::None);
        }

        let long = DetectorConfig { auto_record_end_delay_seconds: 600, ..cfg() };
        assert_eq!(long.misses_before_stop(), 60);
        assert_eq!(cfg().misses_before_stop(), 6);
        let zero = DetectorConfig { auto_record_end_delay_seconds: 0, ..cfg() };
        assert_eq!(zero.misses_before_stop(), 1);
    }

    #[test]
    fn config_parses_partial_json_with_defaults() {
        let parsed: DetectorConfig =
            serde_json::from_str(r#"{"enabled": false, "ignored_apps": ["x"]}"#).unwrap();
        assert_eq!(parsed, DetectorConfig { enabled: false, ..cfg() });
    }

    #[test]
    fn meeting_urls() {
        for url in [
            "https://meet.google.com/abc-defg-hij",
            "https://meet.google.com/abc-defg-hij?authuser=0",
            "https://us02web.zoom.us/j/123456789?pwd=x",
            "https://app.zoom.us/wc/123456789/join",
        ] {
            assert!(is_meeting_url(url), "{url}");
        }
        for url in [
            "https://meet.google.com/",
            "https://meet.google.com/landing",
            "https://meet.google.com/new",
            "https://meet.google.com/abc-defg-hijk",
            "https://www.google.com/url?q=https://meet.google.com/abc-defg-hij",
            "https://zoom.us/pricing",
        ] {
            assert!(!is_meeting_url(url), "{url}");
        }
    }
}
