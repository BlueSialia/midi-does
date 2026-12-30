use std::collections::{HashMap, HashSet};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use iced::keyboard;
use iced::{Element, Subscription, Task, Theme};

use crate::actions::{EncoderMode, VolumeMode};
use crate::config::{Config, ControlRef, DeviceConfig, HardwareDef, HardwareOutput, LayerDef};
use crate::midi::{MidiEvent, MidiManager, MidiOutputHandle};
use crate::pipewire::{PwCommand, PwEvent, PwObject};
use crate::tray::{self, TrayMessage};
use crate::ui;

mod bridge;
mod dispatch;
mod feedback;
mod state;
mod ui_handlers;

use feedback::{
    CustomBus, FeedbackEval, FeedbackOutput, FeedbackResult, LatestLane, VisualEval, custom_worker,
    pure_feedback_worker, pure_visual_worker,
};

const WINDOW_ICON: &[u8] = include_bytes!("../assets/midi-does-256.png");

/// Shared window settings for both the initial window and tray reopens.
pub fn window_settings() -> iced::window::Settings {
    iced::window::Settings {
        size: iced::Size::new(900.0, 600.0),
        resizable: true,
        exit_on_close_request: false,
        icon: iced::window::icon::from_file_data(WINDOW_ICON, None).ok(),
        platform_specific: iced::window::settings::PlatformSpecific {
            application_id: "midi-does".into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// How long a volume set by the app is protected from stale PipeWire refresh values.
const VOLUME_FIGHT_WINDOW: Duration = Duration::from_millis(500);
/// Debounce before persisting a dirty config, measured from the last edit.
const CONFIG_SAVE_DEBOUNCE: Duration = Duration::from_secs(5);
/// Backoff between retries after a failed config save.
const CONFIG_SAVE_RETRY_BACKOFF: Duration = Duration::from_secs(5);
/// Maximum time unsaved edits may accumulate while editing continuously.
const CONFIG_SAVE_PERIOD: Duration = Duration::from_secs(300);

fn user_shell() -> String {
    std::env::var("SHELL").unwrap_or_else(|_| "sh".to_string())
}

/// Resolve an optional per-source/per-action shell override to a concrete
/// binary path/name. Empty or whitespace-only strings fall back to `user_shell`.
pub(crate) fn resolve_shell(shell: Option<&str>) -> String {
    shell
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(user_shell)
}

pub struct App {
    pub config: Config,
    pub midi_manager: MidiManager,
    pub tray_available: bool,
    /// True when an existing config file failed to load; blocks overwrites.
    pub config_load_failed: bool,
    /// Optional override for where `save_config` persists (used by tests to
    /// never touch the user's real config file).
    config_save_path: Option<std::path::PathBuf>,
    pub output_handles: HashMap<String, MidiOutputHandle>,
    pub system_theme: Theme,
    /// The main window id, captured on open so the tray can show/hide it.
    window_id: Option<iced::window::Id>,

    /// Selected device by its port name (the key in Config.devices).
    pub selected_device_name: Option<String>,
    pub selected_layer: Option<String>,
    /// Active layer per device (device name → layer name), used for MIDI event
    /// dispatch, bank actions, and feedback. Distinct from `selected_layer`,
    /// which is what the UI shows for the selected device.
    pub active_layers: HashMap<String, String>,
    pub show_add_dialog: bool,
    pub add_dialog_state: ui::add_dialog::AddDeviceDialog,
    pub new_layer_name: String,

    /// Index of the icon being edited within the device's shared hardware
    /// list (device-level icons are shared across all layers).
    pub editing_icon_idx: Option<usize>,
    /// Hardware input index currently being targeted by MIDI learn.
    /// `(device name, hardware id, input index)`: the device is recorded so
    /// learn writes to the device being edited even if the selection changes.
    pub learn_target: Option<(String, String, usize)>,

    pub connected_devices: HashSet<String>,
    pub pw_objects: Arc<Vec<PwObject>>,
    pub pw_connected: bool,
    pub status_message: String,
    pub midi_monitor: Vec<String>,

    /// Faceplate visual value per icon (keyed by (device, hardware id)),
    /// evaluated from each icon's `visual_source` on the feedback worker.
    pub visual_values: HashMap<(String, String), f64>,

    /// The last raw MIDI value received per hardware input, keyed by ControlRef.
    /// Used to populate `raw_midi_values` when building feedback/visual jobs.
    last_input_value: HashMap<ControlRef, u8>,

    /// Whether config has unsaved changes.
    dirty: bool,
    /// Timestamp of the last config edit, used to debounce saves.
    last_edit: Instant,
    /// Timestamp of the last save, used to bound how long continuous edits go unsaved.
    last_periodic_save: Instant,
    /// Next instant at which a failed save may be retried.
    save_retry_after: Option<Instant>,
    /// Deadline until which a second Quit confirms discarding unsaved changes.
    quit_confirm_deadline: Option<Instant>,
    /// Set once the MIDI event channel is observed disconnected, to avoid logging on every tick.
    midi_rx_disconnected: bool,
    /// Same, for the PipeWire event channel.
    pw_rx_disconnected: bool,
    /// Last feedback output and value successfully written per control, used
    /// to skip redundant writes without suppressing destination changes.
    last_feedback_sent: HashMap<ControlRef, (HardwareOutput, FeedbackResult)>,
    /// Outputs driven by the most recently submitted feedback job set.
    driven_feedback_outputs: HashMap<ControlRef, HardwareOutput>,
    eval_seq: u64,
    last_feedback_seq: HashMap<ControlRef, u64>,
    last_visual_seq: HashMap<(String, String), u64>,
    /// Timestamp of last volume set per target ID.
    last_volume_set: HashMap<String, Instant>,
    /// Last volume value set per target ID, used as the basis for
    /// subsequent relative encoder changes during the fight window.
    last_set_volume: HashMap<String, f64>,
    /// Last mute target state set within the fight window.
    last_mute_set: HashMap<String, (bool, Instant)>,
    /// Last route connect state set within the fight window per (stream, sink).
    last_route_set: HashMap<(String, String), (bool, Instant)>,
    /// Independent latest-snapshot-wins evaluation lanes so pure feedback
    /// and pure visuals never block behind custom shell commands.
    pure_feedback_lane: Arc<LatestLane<FeedbackEval>>,
    pure_visual_lane: Arc<LatestLane<VisualEval>>,
    custom_bus: Arc<CustomBus>,
    worker_threads: Vec<std::thread::JoinHandle<()>>,
    /// Sender for native PipeWire commands (volume/mute/routing).
    pw_cmd_tx: mpsc::Sender<PwCommand>,
    pw_thread: Option<std::thread::JoinHandle<()>>,
    /// Most recent routing edges from the PipeWire snapshot.
    pw_edges: Arc<Vec<(String, String)>>,
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = self.pw_cmd_tx.send(PwCommand::Shutdown);
        self.custom_bus.shutdown();
        self.pure_feedback_lane.shutdown();
        self.pure_visual_lane.shutdown();
        for thread in self.worker_threads.drain(..) {
            let _ = thread.join();
        }
        if let Some(thread) = self.pw_thread.take() {
            let _ = thread.join();
        }
    }
}

struct VolumeParams {
    min: f64,
    max: f64,
    mode: VolumeMode,
    encoder: EncoderMode,
    step: f64,
    raw: u8,
}

/// Compute the target volume for a raw MIDI value. Relative mode returns
/// `None` when the current volume is unknown, so callers skip the command
/// rather than snapping the volume toward zero.
fn apply_volume(p: &VolumeParams, current: Option<f64>) -> Option<f64> {
    if !p.min.is_finite()
        || !p.max.is_finite()
        || !p.step.is_finite()
        || p.min < 0.0
        || p.max > 2.0
        || p.min > p.max
        || p.step < 0.0
    {
        return None;
    }
    match p.mode {
        VolumeMode::Absolute => {
            let range = p.max - p.min;
            Some((p.min + (p.raw.min(127) as f64 / 127.0) * range).clamp(p.min, p.max))
        }
        VolumeMode::Relative => {
            let delta = encoder_delta(p.raw, p.encoder) as f64 * p.step;
            let current = current?;
            Some((current + delta).clamp(p.min, p.max))
        }
    }
}

/// Public carrier keeping private worker output types off the exported enum.
#[derive(Debug, Clone)]
pub struct WorkerBatch(FeedbackOutput);

#[derive(Debug, Clone)]
pub enum AppMessage {
    Ui(ui::Message),
    WindowOpened(iced::window::Id),
    WindowClosed(iced::window::Id),
    CloseRequested(iced::window::Id),
    MidiEvent(MidiEvent),
    MidiChannelClosed,
    PwEvent(PwEvent),
    PwChannelClosed,
    WorkerBatch(WorkerBatch),
    TrayMessage(TrayMessage),
    TrayChannelClosed,
    HotplugPoll,
    AutosaveTick,
    RefreshEvalTick,
}

impl App {
    pub fn new() -> (Self, Task<AppMessage>) {
        let mut config_load_failed = false;
        let mut initial_status = "Starting...".to_string();
        let config = match Config::load() {
            Ok(c) => c,
            Err(e) => {
                log::error!("Failed to load config: {e}");
                config_load_failed = true;
                initial_status =
                    format!("Config load failed: {e} — saving disabled to protect file");
                Config::default()
            }
        };

        let (mut midi_manager, midi_rx) = MidiManager::new().unwrap_or_else(|e| {
            log::error!("Failed to init MIDI: {e}");
            (MidiManager::dead(), mpsc::channel().1)
        });

        let (pw_event_tx, pw_rx) = mpsc::channel();
        let (pw_cmd_tx, pw_cmd_rx) = mpsc::channel();
        let pw_thread = Some(crate::pipewire::spawn(pw_event_tx, pw_cmd_rx));

        let pure_feedback_lane = LatestLane::new();
        let pure_visual_lane = LatestLane::new();
        let custom_bus = CustomBus::new();
        let (feedback_result_tx, feedback_rx) = mpsc::channel();

        let worker_threads = vec![
            {
                let lane = Arc::clone(&pure_feedback_lane);
                let tx = feedback_result_tx.clone();
                std::thread::spawn(move || pure_feedback_worker(lane, tx))
            },
            {
                let lane = Arc::clone(&pure_visual_lane);
                let tx = feedback_result_tx.clone();
                std::thread::spawn(move || pure_visual_worker(lane, tx))
            },
            {
                let bus = Arc::clone(&custom_bus);
                std::thread::spawn(move || custom_worker(bus, feedback_result_tx))
            },
        ];

        let mut active_layers = HashMap::new();
        let mut output_handles = HashMap::new();
        for name in config.device_names() {
            let device = config.devices.get(name).unwrap();
            if let Some(first) = device.layers.first() {
                active_layers.insert(name.clone(), first.name.clone());
            }
            match midi_manager.connect(&device.port_name) {
                Ok(()) => {}
                Err(e) => log::warn!("Failed to connect to {name}: {e}"),
            }
            match midi_manager.connect_output(&device.port_name) {
                Ok(h) => {
                    output_handles.insert(name.clone(), h);
                }
                Err(e) => log::debug!("No output for {name}: {e}"),
            }
        }

        let (tray_rx, tray_available) = tray::spawn("midi-does".into());
        bridge::init_bridges(midi_rx, pw_rx, feedback_rx, tray_rx);
        let (initial_window_id, open_task) = iced::window::open(window_settings());

        (
            App {
                config,
                midi_manager,
                tray_available,
                config_load_failed,
                config_save_path: None,
                output_handles,
                system_theme: detect_system_theme(),
                window_id: Some(initial_window_id),
                selected_device_name: None,
                selected_layer: None,
                active_layers,
                show_add_dialog: false,
                add_dialog_state: ui::add_dialog::AddDeviceDialog::default(),
                new_layer_name: String::new(),
                editing_icon_idx: None,
                learn_target: None,
                connected_devices: HashSet::new(),
                pw_objects: Arc::new(Vec::new()),
                pw_connected: false,
                status_message: initial_status,
                midi_monitor: Vec::new(),
                visual_values: HashMap::new(),
                last_input_value: HashMap::new(),
                dirty: false,
                last_edit: Instant::now(),
                last_periodic_save: Instant::now(),
                save_retry_after: None,
                quit_confirm_deadline: None,
                midi_rx_disconnected: false,
                pw_rx_disconnected: false,
                last_feedback_sent: HashMap::new(),
                driven_feedback_outputs: HashMap::new(),
                eval_seq: 0,
                last_feedback_seq: HashMap::new(),
                last_visual_seq: HashMap::new(),
                last_volume_set: HashMap::new(),
                last_set_volume: HashMap::new(),
                last_mute_set: HashMap::new(),
                last_route_set: HashMap::new(),
                pure_feedback_lane,
                pure_visual_lane,
                custom_bus,
                worker_threads,
                pw_cmd_tx,
                pw_thread,
                pw_edges: Arc::new(Vec::new()),
            },
            open_task.map(AppMessage::WindowOpened),
        )
    }

    pub fn title(&self) -> String {
        "midi-does".into()
    }

    pub fn theme(&self) -> Theme {
        self.system_theme.clone()
    }

    pub fn update(&mut self, message: AppMessage) -> Task<AppMessage> {
        match message {
            AppMessage::Ui(msg) => self.handle_ui_message(msg),
            AppMessage::WindowOpened(id) => {
                // Ignore a stale open-task result if window was already closed
                // to tray or superseded by a newer window before task resolved.
                if self.window_id != Some(id) {
                    return Task::none();
                }
                self.send_visual_evaluation();
                Task::none()
            }
            AppMessage::WindowClosed(id) => {
                if self.window_id == Some(id) {
                    self.window_id = None;
                    self.pure_visual_lane.clear();
                    self.custom_bus.clear_visuals();
                }
                Task::none()
            }
            AppMessage::CloseRequested(id) => {
                // Ignore stale close requests for an old, already-closed window
                // so they cannot clear a newer reopened window's id.
                if self.window_id != Some(id) {
                    return Task::none();
                }
                if self.tray_available {
                    // Close the native window to tray: removes it from Iced's
                    // window manager so hidden windows never rebuild or redraw.
                    self.window_id = None;
                    self.pure_visual_lane.clear();
                    self.custom_bus.clear_visuals();
                    iced::window::close(id)
                } else {
                    self.request_quit()
                }
            }
            AppMessage::MidiEvent(event) => {
                self.handle_midi_event(event);
                Task::none()
            }
            AppMessage::MidiChannelClosed => {
                if !self.midi_rx_disconnected {
                    self.midi_rx_disconnected = true;
                    log::warn!("MIDI event channel disconnected");
                }
                Task::none()
            }
            AppMessage::PwEvent(event) => {
                self.handle_pw_event(event);
                Task::none()
            }
            AppMessage::PwChannelClosed => {
                if !self.pw_rx_disconnected {
                    self.pw_rx_disconnected = true;
                    log::warn!("PipeWire event channel disconnected");
                }
                Task::none()
            }
            AppMessage::WorkerBatch(batch) => {
                self.handle_feedback_output(batch.0);
                Task::none()
            }
            AppMessage::TrayMessage(msg) => self.handle_tray_message(msg),
            AppMessage::TrayChannelClosed => {
                if self.tray_available {
                    self.tray_available = false;
                    log::warn!("Tray channel disconnected; window close will now exit");
                }
                Task::none()
            }
            AppMessage::HotplugPoll => {
                self.poll_hotplug();
                Task::none()
            }
            AppMessage::AutosaveTick => {
                let debounce_elapsed = self.last_edit.elapsed() > CONFIG_SAVE_DEBOUNCE;
                let periodic_elapsed = self.last_periodic_save.elapsed() > CONFIG_SAVE_PERIOD;
                let retry_ready = self.save_retry_after.is_none_or(|t| Instant::now() >= t);
                if self.dirty
                    && !self.config_load_failed
                    && retry_ready
                    && (debounce_elapsed || periodic_elapsed)
                {
                    self.save_config();
                }
                Task::none()
            }
            AppMessage::RefreshEvalTick => {
                self.send_feedback();
                self.send_visual_evaluation();
                Task::none()
            }
        }
    }

    pub fn view(&self) -> Element<'_, AppMessage> {
        ui::view(self)
    }

    pub fn subscription(&self) -> Subscription<AppMessage> {
        let mut subs = vec![
            Subscription::run(bridge::midi_stream).map(|o| match o {
                Some(e) => AppMessage::MidiEvent(e),
                None => AppMessage::MidiChannelClosed,
            }),
            Subscription::run(bridge::pw_stream).map(|o| match o {
                Some(e) => AppMessage::PwEvent(e),
                None => AppMessage::PwChannelClosed,
            }),
            Subscription::run(bridge::worker_stream).map(|o| match o {
                Some(w) => AppMessage::WorkerBatch(WorkerBatch(w)),
                None => AppMessage::Ui(ui::Message::Nop),
            }),
            iced::time::every(Duration::from_secs(3)).map(|_| AppMessage::HotplugPoll),
            iced::window::close_requests().map(AppMessage::CloseRequested),
            iced::window::close_events().map(AppMessage::WindowClosed),
            iced::keyboard::listen().filter_map(|event| match event {
                keyboard::Event::KeyPressed { key, modifiers, .. } => {
                    Some(AppMessage::Ui(ui::Message::KeyPress(key, modifiers)))
                }
                _ => None,
            }),
        ];

        if self.tray_available {
            subs.push(Subscription::run(bridge::tray_stream).map(|o| match o {
                Some(m) => AppMessage::TrayMessage(m),
                None => AppMessage::TrayChannelClosed,
            }));
        }

        // Sparse on-demand timers only — no periodic 33 ms tick exists.
        if self.dirty {
            subs.push(
                iced::time::every(Duration::from_millis(500)).map(|_| AppMessage::AutosaveTick),
            );
        }
        if let Some(interval) = self.refresh_timer_interval() {
            subs.push(iced::time::every(interval).map(|_| AppMessage::RefreshEvalTick));
        }

        Subscription::batch(subs)
    }
}

pub(crate) fn encoder_delta(raw: u8, mode: EncoderMode) -> i8 {
    // MIDI data bytes are 7-bit; mask defensively against malformed input.
    let raw = raw & 0x7F;
    match mode {
        EncoderMode::SignMagnitude => {
            let sign = (raw & 0x40) != 0;
            let mag = (raw & 0x3F) as i8;
            if sign { -mag } else { mag }
        }
        EncoderMode::TwosComplement => {
            if raw < 64 {
                raw as i8
            } else {
                -((128 - raw) as i8)
            }
        }
        EncoderMode::BinaryOffset => (raw as i8) - 64,
    }
}

fn detect_system_theme() -> Theme {
    match dark_light::detect() {
        Ok(dark_light::Mode::Dark) => Theme::Dark,
        Ok(_) => Theme::Light,
        Err(_) => Theme::Dark,
    }
}

fn next_free_id(prefix: &str, is_taken: impl Fn(&str) -> bool) -> String {
    (0..)
        .map(|i| format!("{prefix}{i}"))
        .find(|id| !is_taken(id))
        .expect("id space exhausted")
}

fn take_at<T>(list: &mut Vec<T>, idx: usize) -> Option<T> {
    (idx < list.len()).then(|| list.remove(idx))
}

fn next_hardware_id(device: &DeviceConfig) -> String {
    next_free_id("hw", |id| device.hardware.iter().any(|h| h.id == id))
}

fn next_input_label(hw: &HardwareDef) -> String {
    next_free_id("in", |label| hw.inputs.iter().any(|i| i.label == label))
}

fn next_output_label(hw: &HardwareDef) -> String {
    next_free_id("out", |label| hw.outputs.iter().any(|o| o.label == label))
}

fn valid_layer_rename(layers: &[LayerDef], old: &str, new: &str) -> bool {
    if new.trim().is_empty() {
        return false;
    }
    if old == new {
        return true;
    }
    !layers.iter().any(|l| l.name == new)
}

#[cfg(test)]
pub(in crate::app) struct TestAppContext {
    _tempdir: tempfile::TempDir,
    _midi_tx: mpsc::Sender<MidiEvent>,
    _pw_event_tx: mpsc::Sender<PwEvent>,
    _tray_tx: mpsc::Sender<TrayMessage>,
    pw_cmd_rx: mpsc::Receiver<PwCommand>,
}

/// Build an `App` with all real background threads/hardware disconnected,
/// backed only by in-memory channels so behavior tests never touch ALSA,
/// PipeWire, D-Bus, or the user's real config file.
#[cfg(test)]
pub(in crate::app) fn sample_config() -> Config {
    use crate::config::{HardwareInput, IconType, InputKind, LayerIcon, OutputKind, SoftwareDef};

    let port = "TestCtrl:Port".to_string();
    let make_layer = |name: &str, bank: u8| LayerDef {
        name: name.to_string(),
        bank_offset: bank,
        icons: vec![LayerIcon {
            hardware: "h0".into(),
            software: SoftwareDef {
                label: format!("L-{name}"),
                signal_entries: Vec::new(),
                feedback_entries: Vec::new(),
                visual_source: None,
            },
        }],
    };

    let mut devices = HashMap::new();
    devices.insert(
        port.clone(),
        DeviceConfig {
            port_name: port.clone(),
            grid_columns: 4,
            grid_rows: 4,
            hardware: vec![HardwareDef {
                id: "h0".into(),
                hw_type: IconType::Knob,
                col: 0,
                row: 0,
                col_span: 1,
                row_span: 1,
                inputs: vec![
                    HardwareInput {
                        label: "in0".into(),
                        kind: InputKind::Cc,
                        channel: 0,
                        number: 7,
                    },
                    HardwareInput {
                        label: "in1".into(),
                        kind: InputKind::Cc,
                        channel: 0,
                        number: 8,
                    },
                ],
                outputs: vec![
                    HardwareOutput {
                        label: "out0".into(),
                        kind: OutputKind::Led,
                        channel: 0,
                        number: 84,
                    },
                    HardwareOutput {
                        label: "ring0".into(),
                        kind: OutputKind::LedRingCc,
                        channel: 0,
                        number: 48,
                    },
                ],
            }],
            layers: vec![make_layer("A", 8), make_layer("B", 32)],
        },
    );

    Config {
        devices,
        device_order: vec![port],
    }
}

#[cfg(test)]
pub(in crate::app) fn make_test_app(config: Config) -> (App, TestAppContext) {
    let (midi_tx, _midi_rx) = mpsc::channel();
    let (pw_event_tx, _pw_rx) = mpsc::channel();
    let (tray_tx, _tray_rx) = mpsc::channel();
    let (pw_cmd_tx, pw_cmd_rx) = mpsc::channel();

    let pure_feedback_lane = LatestLane::new();
    let pure_visual_lane = LatestLane::new();
    let custom_bus = CustomBus::new();

    let mut active_layers = HashMap::new();
    for name in config.device_names() {
        if let Some(device) = config.devices.get(name)
            && let Some(first) = device.layers.first()
        {
            active_layers.insert(name.clone(), first.name.clone());
        }
    }

    let tempdir = tempfile::tempdir().expect("create test config tempdir");
    let config_save_path = tempdir.path().join("config.toml");

    let app = App {
        config,
        midi_manager: MidiManager::dead(),
        tray_available: true,
        config_load_failed: false,
        config_save_path: Some(config_save_path),
        output_handles: HashMap::new(),
        system_theme: Theme::Dark,
        window_id: None,
        selected_device_name: None,
        selected_layer: None,
        active_layers,
        show_add_dialog: false,
        add_dialog_state: ui::add_dialog::AddDeviceDialog::default(),
        new_layer_name: String::new(),
        editing_icon_idx: None,
        learn_target: None,
        connected_devices: HashSet::new(),
        pw_objects: Arc::new(Vec::new()),
        pw_connected: false,
        status_message: String::new(),
        midi_monitor: Vec::new(),
        visual_values: HashMap::new(),
        last_input_value: HashMap::new(),
        dirty: false,
        last_edit: Instant::now(),
        last_periodic_save: Instant::now(),
        save_retry_after: None,
        quit_confirm_deadline: None,
        midi_rx_disconnected: false,
        pw_rx_disconnected: false,
        last_feedback_sent: HashMap::new(),
        driven_feedback_outputs: HashMap::new(),
        eval_seq: 0,
        last_feedback_seq: HashMap::new(),
        last_visual_seq: HashMap::new(),
        last_volume_set: HashMap::new(),
        last_set_volume: HashMap::new(),
        last_mute_set: HashMap::new(),
        last_route_set: HashMap::new(),
        pure_feedback_lane,
        pure_visual_lane,
        custom_bus,
        worker_threads: Vec::new(),
        pw_cmd_tx,
        pw_thread: None,
        pw_edges: Arc::new(Vec::new()),
    };

    (
        app,
        TestAppContext {
            _tempdir: tempdir,
            _midi_tx: midi_tx,
            _pw_event_tx: pw_event_tx,
            _tray_tx: tray_tx,
            pw_cmd_rx,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{InputKind, OutputKind, Source};

    /// #feature ACT-ENC — encoder_delta SignMagnitude
    #[test]
    fn test_encoder_delta_sign_magnitude() {
        assert_eq!(encoder_delta(0x41, EncoderMode::SignMagnitude), -1);
        assert_eq!(encoder_delta(0x01, EncoderMode::SignMagnitude), 1);
        assert_eq!(encoder_delta(0x00, EncoderMode::SignMagnitude), 0);
        assert_eq!(encoder_delta(0x7F, EncoderMode::SignMagnitude), -63);
        assert_eq!(encoder_delta(0x3F, EncoderMode::SignMagnitude), 63);
    }

    /// #feature ACT-ENC — encoder_delta TwosComplement
    #[test]
    fn test_encoder_delta_twos_complement() {
        assert_eq!(encoder_delta(0, EncoderMode::TwosComplement), 0);
        assert_eq!(encoder_delta(1, EncoderMode::TwosComplement), 1);
        assert_eq!(encoder_delta(63, EncoderMode::TwosComplement), 63);
        assert_eq!(encoder_delta(64, EncoderMode::TwosComplement), -64);
        assert_eq!(encoder_delta(127, EncoderMode::TwosComplement), -1);
        assert_eq!(encoder_delta(65, EncoderMode::TwosComplement), -63);
    }

    /// #feature ACT-ENC — encoder_delta BinaryOffset
    #[test]
    fn test_encoder_delta_binary_offset() {
        assert_eq!(encoder_delta(64, EncoderMode::BinaryOffset), 0);
        assert_eq!(encoder_delta(65, EncoderMode::BinaryOffset), 1);
        assert_eq!(encoder_delta(127, EncoderMode::BinaryOffset), 63);
        assert_eq!(encoder_delta(63, EncoderMode::BinaryOffset), -1);
        assert_eq!(encoder_delta(0, EncoderMode::BinaryOffset), -64);
    }

    /// #feature ACT-VOL — relative mode with an unknown current volume is a
    /// no-op instead of snapping toward zero.
    #[test]
    fn test_apply_volume_relative_unknown_is_none() {
        let p = VolumeParams {
            min: 0.0,
            max: 1.0,
            mode: VolumeMode::Relative,
            encoder: EncoderMode::SignMagnitude,
            step: 0.01,
            raw: 0x01,
        };
        assert_eq!(apply_volume(&p, None), None);
    }

    /// #feature ACT-VOL — relative mode applies a delta to the known current
    /// volume and clamps to the configured range.
    #[test]
    fn test_apply_volume_relative_uses_current() {
        let p = VolumeParams {
            min: 0.0,
            max: 1.0,
            mode: VolumeMode::Relative,
            encoder: EncoderMode::SignMagnitude,
            step: 0.01,
            raw: 0x01,
        };
        let vol = apply_volume(&p, Some(0.5)).expect("known current yields a volume");
        assert!((vol - 0.51).abs() < 1e-9);
    }

    /// #feature ACT-VOL — absolute mode maps the raw value into the range.
    #[test]
    fn test_apply_volume_absolute() {
        let p = VolumeParams {
            min: 0.0,
            max: 1.0,
            mode: VolumeMode::Absolute,
            encoder: EncoderMode::SignMagnitude,
            step: 0.01,
            raw: 64,
        };
        let vol = apply_volume(&p, None).expect("absolute always yields a volume");
        assert!((vol - 64.0 / 127.0).abs() < 1e-9);
    }

    #[test]
    fn test_apply_volume_rejects_invalid_range() {
        let p = VolumeParams {
            min: 1.0,
            max: 0.5,
            mode: VolumeMode::Relative,
            encoder: EncoderMode::SignMagnitude,
            step: 0.01,
            raw: 1,
        };
        assert_eq!(apply_volume(&p, Some(0.75)), None);
    }

    #[test]
    fn test_apply_volume_supports_amplification() {
        let p = VolumeParams {
            min: 0.0,
            max: 2.0,
            mode: VolumeMode::Absolute,
            encoder: EncoderMode::SignMagnitude,
            step: 0.01,
            raw: 127,
        };
        assert_eq!(apply_volume(&p, None), Some(2.0));
    }

    #[test]
    fn test_next_hardware_id() {
        let device = DeviceConfig {
            port_name: "test".into(),
            grid_columns: 8,
            grid_rows: 4,
            hardware: vec![
                HardwareDef {
                    id: "hw0".into(),
                    hw_type: crate::config::IconType::Button,
                    col: 0,
                    row: 0,
                    col_span: 1,
                    row_span: 1,
                    inputs: Vec::new(),
                    outputs: Vec::new(),
                },
                HardwareDef {
                    id: "hw2".into(),
                    hw_type: crate::config::IconType::Button,
                    col: 0,
                    row: 0,
                    col_span: 1,
                    row_span: 1,
                    inputs: Vec::new(),
                    outputs: Vec::new(),
                },
            ],
            layers: Vec::new(),
        };
        assert_eq!(next_hardware_id(&device), "hw1");

        let empty = DeviceConfig {
            port_name: "test".into(),
            grid_columns: 8,
            grid_rows: 4,
            hardware: Vec::new(),
            layers: Vec::new(),
        };
        assert_eq!(next_hardware_id(&empty), "hw0");
    }

    #[test]
    fn test_next_input_output_label() {
        let hw = HardwareDef {
            id: "hw0".into(),
            hw_type: crate::config::IconType::Button,
            col: 0,
            row: 0,
            col_span: 1,
            row_span: 1,
            inputs: vec![
                crate::config::HardwareInput {
                    label: "in0".into(),
                    kind: InputKind::Cc,
                    channel: 0,
                    number: 0,
                },
                crate::config::HardwareInput {
                    label: "volume".into(),
                    kind: InputKind::Cc,
                    channel: 0,
                    number: 1,
                },
            ],
            outputs: vec![crate::config::HardwareOutput {
                label: "out0".into(),
                kind: OutputKind::Led,
                channel: 0,
                number: 0,
            }],
        };
        assert_eq!(next_input_label(&hw), "in1");
        assert_eq!(next_output_label(&hw), "out1");
    }

    #[test]
    fn resolve_shell_handles_override_and_blank_fallback() {
        assert_eq!(resolve_shell(Some("  /bin/sh  ")), "/bin/sh");
        assert_eq!(resolve_shell(Some("bash")), "bash");
        assert_eq!(resolve_shell(None), user_shell());
        assert_eq!(resolve_shell(Some("   ")), user_shell());
        assert_eq!(resolve_shell(Some("")), user_shell());
    }

    #[test]
    fn test_valid_layer_rename() {
        let layers = vec![
            LayerDef {
                name: "A".into(),
                bank_offset: 0,
                icons: Vec::new(),
            },
            LayerDef {
                name: "B".into(),
                bank_offset: 0,
                icons: Vec::new(),
            },
        ];
        assert!(valid_layer_rename(&layers, "A", "C"));
        assert!(valid_layer_rename(&layers, "A", "A"));
        assert!(!valid_layer_rename(&layers, "A", "B"));
        assert!(!valid_layer_rename(&layers, "A", ""));
        assert!(!valid_layer_rename(&layers, "A", "  "));
    }

    /// #feature UI-MINIMIZE
    #[test]
    fn close_to_tray_removes_window_id_and_reopen_recreates_window() {
        let (mut app, _ctx) = make_test_app(sample_config());
        let id = iced::window::Id::unique();
        app.window_id = Some(id);
        app.tray_available = true;

        let _ = app.update(AppMessage::CloseRequested(id));
        assert!(
            app.window_id.is_none(),
            "close to tray clears native window id"
        );

        let _ = app.handle_tray_message(TrayMessage::ShowWindow);
        let reopened = app.window_id.expect("tray ShowWindow reopens a window");
        assert!(reopened != id, "reopen creates a fresh window id");

        // A second ShowWindow while open focuses existing window rather than opening another.
        let _ = app.handle_tray_message(TrayMessage::ShowWindow);
        assert_eq!(app.window_id, Some(reopened));
    }

    #[test]
    // #feature FACE-VIS, #feature FB-RING
    fn hidden_window_skips_visual_evaluation_while_feedback_still_runs() {
        let mut cfg = sample_config();
        {
            let sw = cfg.devices.get_mut("TestCtrl:Port").unwrap().layers[0].software_mut("h0");
            sw.feedback_entries.push(crate::config::FeedbackEntry {
                output: "out0".into(),
                source: Source::Direct {
                    value: "true".into(),
                },
                line2_source: None,
            });
            sw.visual_source = Some(Source::Custom {
                cmd: "echo false".into(),
                interval_ms: None,
                shell: None,
            });
        }
        let (mut app, _ctx) = make_test_app(cfg);
        assert!(app.window_id.is_none());

        app.send_feedback();
        assert!(
            app.pure_feedback_lane.has_pending(),
            "pure feedback jobs still queued while hidden"
        );
        assert!(!app.custom_bus.has_pending_feedback());
        app.send_visual_evaluation();
        assert!(
            !app.custom_bus.has_pending_visuals(),
            "custom visual NOT evaluated while hidden"
        );
        assert!(
            !app.pure_visual_lane.has_pending(),
            "pure visual NOT evaluated while hidden"
        );

        // Opening the window (tray ShowWindow) immediately schedules visual evaluation.
        let _ = app.handle_tray_message(TrayMessage::ShowWindow);
        assert!(app.window_id.is_some());
        assert!(
            app.custom_bus.has_pending_visuals(),
            "custom visual queued once window opens"
        );
    }

    #[test]
    fn refresh_timer_only_runs_when_active_sources_need_it() {
        let (mut app, _ctx) = make_test_app(sample_config());
        assert_eq!(
            app.refresh_timer_interval(),
            None,
            "idle pure app needs no refresh timer"
        );

        // Purely visual Custom source does not force timer while hidden in tray.
        app.config.devices.get_mut("TestCtrl:Port").unwrap().layers[0]
            .software_mut("h0")
            .visual_source = Some(Source::Custom {
            cmd: "echo 1".into(),
            interval_ms: None,
            shell: None,
        });
        assert_eq!(app.refresh_timer_interval(), None);
        app.window_id = Some(iced::window::Id::unique());
        assert_eq!(
            app.refresh_timer_interval(),
            Some(Duration::from_millis(100))
        );

        // Blink anywhere in active feedback overrides with faster interval.
        app.window_id = None;
        app.config.devices.get_mut("TestCtrl:Port").unwrap().layers[0]
            .software_mut("h0")
            .feedback_entries
            .push(crate::config::FeedbackEntry {
                output: "out0".into(),
                source: Source::Blink {
                    a: Box::new(Source::Direct {
                        value: "true".into(),
                    }),
                    b: Box::new(Source::Direct {
                        value: "false".into(),
                    }),
                    interval_ms: 500,
                },
                line2_source: None,
            });
        assert_eq!(
            app.refresh_timer_interval(),
            Some(Duration::from_millis(50))
        );
    }

    #[test]
    fn stale_window_events_do_not_clobber_current_window_state() {
        let (mut app, _ctx) = make_test_app(sample_config());
        let old_id = iced::window::Id::unique();
        app.window_id = None; // closed to tray before open task resolves
        let _ = app.update(AppMessage::WindowOpened(old_id));
        assert!(
            app.window_id.is_none(),
            "late WindowOpened after close must not resurrect window_id"
        );

        let new_id = iced::window::Id::unique();
        app.window_id = Some(new_id); // reopened
        let _ = app.update(AppMessage::CloseRequested(old_id));
        assert_eq!(
            app.window_id,
            Some(new_id),
            "stale CloseRequested must not close newer window"
        );
        let _ = app.update(AppMessage::WindowClosed(old_id));
        assert_eq!(
            app.window_id,
            Some(new_id),
            "stale WindowClosed must not clear newer window"
        );
    }

    #[test]
    // #feature UI-MINIMIZE
    fn close_without_tray_quits_instead_of_hiding_unreachable_window() {
        let (mut app, _ctx) = make_test_app(sample_config());
        let id = iced::window::Id::unique();
        app.window_id = Some(id);
        app.tray_available = false;
        let _ = app.update(AppMessage::CloseRequested(id));
        assert_eq!(
            app.window_id,
            Some(id),
            "close without tray exits app instead of hiding"
        );
    }
}
