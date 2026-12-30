use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::config::{ControlRef, HardwareDef, HardwareOutput, OutputKind, SoftwareDef, Source};
use crate::midi::MidiOutputHandle;
use crate::pipewire::PwObject;

use super::App;

mod eval;

#[cfg(test)]
use eval::evaluate_source_with_context;
use eval::{
    CustomCache, EvalContext, build_led_ring_sysex, build_scribble_sysex,
    evaluate_source_with_cache, interpret_feedback, ring_value, visual_value,
};

pub(super) const MCU_SYSEX_HEADER: &[u8] = &[0xF0, 0x00, 0x00, 0x66, 0x14];
pub(super) const MCU_SCRIBBLE_STRIP_CMD: u8 = 0x12;
pub(super) const MCU_LED_RING_CMD: u8 = 0x20;
pub(super) const SYSEX_TERMINATOR: u8 = 0xF7;

#[derive(Clone)]
pub(super) struct JobBase {
    pub(super) device: String,
    pub(super) hardware_id: String,
    pub(super) layer_name: String,
    pub(super) bank_offset: u8,
    /// The most recent raw MIDI values (0–127) for each input label of this control.
    /// Used by `Source::HardwareInput { input_label }`.
    pub(super) raw_midi_values: Arc<std::collections::HashMap<String, u8>>,
}

impl JobBase {
    fn context<'a>(&'a self, env: &'a EvalEnv) -> EvalContext<'a> {
        EvalContext {
            pw_objects: env.pw_objects.as_slice(),
            layer_name: &self.layer_name,
            bank_offset: self.bank_offset,
            raw_midi_values: self.raw_midi_values.as_ref(),
            pw_link_edges: env.pw_link_edges.as_slice(),
            published_at: env.published_at,
        }
    }
}

pub(super) struct FeedbackJob {
    pub(super) base: JobBase,
    pub(super) output_label: String,
    pub(super) output: HardwareOutput,
    pub(super) source: Source,
    pub(super) line2_source: Option<Source>,
}

pub(super) struct VisualJob {
    pub(super) base: JobBase,
    pub(super) source: Source,
}

#[derive(Debug, Clone)]
pub(super) struct VisualResultOut {
    pub(super) seq: u64,
    pub(super) device: String,
    pub(super) hardware_id: String,
    pub(super) value: f64,
}

#[derive(Clone)]
pub(super) struct EvalEnv {
    pub(super) pw_objects: Arc<Vec<PwObject>>,
    pub(super) pw_link_edges: Arc<Vec<(String, String)>>,
    pub(super) published_at: std::time::SystemTime,
}

pub(super) struct FeedbackEval {
    pub(super) seq: u64,
    pub(super) env: EvalEnv,
    pub(super) jobs: Vec<FeedbackJob>,
}

pub(super) struct VisualEval {
    pub(super) seq: u64,
    pub(super) env: EvalEnv,
    pub(super) jobs: Vec<VisualJob>,
}

/// Generic latest-snapshot-wins slot for pure (non-shell) evaluation lanes.
pub(super) struct LatestLane<T> {
    state: Mutex<LaneState<T>>,
    cv: Condvar,
}

struct LaneState<T> {
    pending: Option<T>,
    shutdown: bool,
}

impl<T> LatestLane<T> {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(LaneState {
                pending: None,
                shutdown: false,
            }),
            cv: Condvar::new(),
        })
    }

    pub(super) fn send(&self, value: T) {
        let mut s = self.state.lock().unwrap();
        if s.shutdown {
            return;
        }
        s.pending = Some(value);
        self.cv.notify_one();
    }

    pub(super) fn clear(&self) {
        self.state.lock().unwrap().pending = None;
    }

    pub(super) fn recv(&self) -> Option<T> {
        let mut s = self.state.lock().unwrap();
        loop {
            if s.shutdown {
                return None;
            }
            if let Some(value) = s.pending.take() {
                return Some(value);
            }
            s = self.cv.wait(s).unwrap();
        }
    }

    pub(super) fn shutdown(&self) {
        let mut s = self.state.lock().unwrap();
        s.shutdown = true;
        s.pending = None;
        self.cv.notify_one();
    }

    #[cfg(test)]
    pub(super) fn has_pending(&self) -> bool {
        self.state.lock().unwrap().pending.is_some()
    }
}

struct CustomRequest {
    feedback: Option<FeedbackEval>,
    visuals: Option<VisualEval>,
}

struct CustomBusState {
    feedback: Option<FeedbackEval>,
    visuals: Option<VisualEval>,
    shutdown: bool,
}

/// Two-slot latest-snapshot-wins bus for jobs containing `Source::Custom`.
/// Both producer streams coexist without overwriting each other, and pure
/// lanes never block behind shell commands.
pub(super) struct CustomBus {
    state: Mutex<CustomBusState>,
    cv: Condvar,
}

impl CustomBus {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(CustomBusState {
                feedback: None,
                visuals: None,
                shutdown: false,
            }),
            cv: Condvar::new(),
        })
    }

    pub(super) fn send_feedback(&self, eval: FeedbackEval) {
        let mut s = self.state.lock().unwrap();
        if s.shutdown {
            return;
        }
        s.feedback = Some(eval);
        self.cv.notify_one();
    }

    pub(super) fn send_visuals(&self, eval: VisualEval) {
        let mut s = self.state.lock().unwrap();
        if s.shutdown {
            return;
        }
        s.visuals = Some(eval);
        self.cv.notify_one();
    }

    pub(super) fn clear_feedback(&self) {
        self.state.lock().unwrap().feedback = None;
    }

    pub(super) fn clear_visuals(&self) {
        self.state.lock().unwrap().visuals = None;
    }

    pub(super) fn is_shutdown(&self) -> bool {
        self.state.lock().unwrap().shutdown
    }

    fn recv(&self) -> Option<CustomRequest> {
        let mut s = self.state.lock().unwrap();
        loop {
            if s.shutdown {
                return None;
            }
            let feedback = s.feedback.take();
            let visuals = s.visuals.take();
            if feedback.is_some() || visuals.is_some() {
                return Some(CustomRequest { feedback, visuals });
            }
            s = self.cv.wait(s).unwrap();
        }
    }

    pub(super) fn shutdown(&self) {
        let mut s = self.state.lock().unwrap();
        s.shutdown = true;
        s.feedback = None;
        s.visuals = None;
        self.cv.notify_one();
    }

    #[cfg(test)]
    pub(super) fn has_pending_feedback(&self) -> bool {
        self.state.lock().unwrap().feedback.is_some()
    }

    #[cfg(test)]
    pub(super) fn has_pending_visuals(&self) -> bool {
        self.state.lock().unwrap().visuals.is_some()
    }
}

#[derive(Debug, Clone)]
pub(super) enum FeedbackOutput {
    Feedback(Vec<FeedbackResultOut>),
    Visuals(Vec<VisualResultOut>),
}

#[derive(Debug, Clone)]
pub(super) struct FeedbackResultOut {
    pub(super) seq: u64,
    pub(super) device: String,
    pub(super) hardware_id: String,
    pub(super) output_label: String,
    pub(super) output: HardwareOutput,
    pub(super) result: FeedbackResult,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum FeedbackResult {
    Led(bool),
    LedRing(f64),
    Scribble(String, String),
}

fn same_destination(a: &HardwareOutput, b: &HardwareOutput) -> bool {
    a.kind == b.kind && a.channel == b.channel && a.number == b.number
}

/// Whether an incoming worker result still corresponds to a live feedback job
/// for the same physical output destination. Guards against in-flight worker
/// results resurrecting outputs that were cleared after the job was submitted.
pub(super) fn is_current_feedback_result(
    driven: &HashMap<ControlRef, HardwareOutput>,
    key: &ControlRef,
    output: &HardwareOutput,
) -> bool {
    driven
        .get(key)
        .is_some_and(|current| same_destination(current, output))
}

/// Monotonic evaluation ordering guard: rejects results from an older pass
/// once a newer pass has already produced a result for the same control.
/// Returns `true` and records `seq` when the result may be applied.
pub(super) fn accept_seq<K: std::hash::Hash + Eq>(
    seen: &mut HashMap<K, u64>,
    key: K,
    seq: u64,
) -> bool {
    match seen.get(&key) {
        Some(&prev) if seq < prev => false,
        _ => {
            seen.insert(key, seq);
            true
        }
    }
}

pub(super) fn should_write_feedback(
    last_sent: &HashMap<ControlRef, (HardwareOutput, FeedbackResult)>,
    key: &ControlRef,
    output: &HardwareOutput,
    result: &FeedbackResult,
) -> bool {
    match last_sent.get(key) {
        Some((prev_out, prev_res)) => !same_destination(prev_out, output) || prev_res != result,
        None => true,
    }
}

/// Returns previously driven outputs that are no longer desired or whose
/// destination changed, so callers can write a neutral value to them.
pub(super) fn stale_feedback_clears(
    previous_driven: &HashMap<ControlRef, HardwareOutput>,
    desired: &HashMap<ControlRef, HardwareOutput>,
) -> Vec<(ControlRef, HardwareOutput)> {
    let mut clears: Vec<(ControlRef, HardwareOutput)> = previous_driven
        .iter()
        .filter(|(key, prev_out)| match desired.get(*key) {
            Some(next_out) => !same_destination(prev_out, next_out),
            None => true,
        })
        .map(|(k, o)| (k.clone(), o.clone()))
        .collect();
    clears.sort_by(|a, b| {
        (&a.0.device, &a.0.hardware, &a.0.label).cmp(&(&b.0.device, &b.0.hardware, &b.0.label))
    });
    clears
}

pub(super) fn apply_feedback_to_handle(
    handle: &mut MidiOutputHandle,
    output: &HardwareOutput,
    result: &FeedbackResult,
) -> bool {
    match (result, output.kind) {
        (FeedbackResult::Led(on), OutputKind::Led) => {
            let vel: u8 = if *on { 127 } else { 0 };
            handle.send_note(output.channel, output.number, vel)
        }
        (FeedbackResult::LedRing(value), OutputKind::LedRing) => {
            handle.send_sysex(&build_led_ring_sysex(*value, output.channel))
        }
        (FeedbackResult::LedRing(value), OutputKind::LedRingCc) => {
            handle.send_cc(output.channel, output.number, ring_value(*value))
        }
        (FeedbackResult::Scribble(l1, l2), OutputKind::Scribble) => {
            handle.send_sysex(&build_scribble_sysex(l1, l2, output.channel))
        }
        _ => {
            log::warn!(
                "Feedback mismatch: result {:?} for output kind {:?}",
                result,
                output.kind
            );
            false
        }
    }
}

pub(super) fn neutral_feedback_result(kind: OutputKind) -> FeedbackResult {
    match kind {
        OutputKind::Led => FeedbackResult::Led(false),
        OutputKind::LedRing | OutputKind::LedRingCc => FeedbackResult::LedRing(0.0),
        OutputKind::Scribble => FeedbackResult::Scribble(String::new(), String::new()),
    }
}

fn run_feedback_jobs(eval: &FeedbackEval, cache: &mut CustomCache) -> Vec<FeedbackResultOut> {
    let mut results = Vec::with_capacity(eval.jobs.len());
    for job in &eval.jobs {
        let context = job.base.context(&eval.env);
        let line1 = evaluate_source_with_cache(&job.source, &context, cache);
        let line2 = job
            .line2_source
            .as_ref()
            .map(|s| evaluate_source_with_cache(s, &context, cache))
            .unwrap_or_default();
        let result = interpret_feedback(job.output.kind, &line1, &line2);
        results.push(FeedbackResultOut {
            seq: eval.seq,
            device: job.base.device.clone(),
            hardware_id: job.base.hardware_id.clone(),
            output_label: job.output_label.clone(),
            output: job.output.clone(),
            result,
        });
    }
    results
}

fn run_visual_jobs(eval: &VisualEval, cache: &mut CustomCache) -> Vec<VisualResultOut> {
    let mut results = Vec::with_capacity(eval.jobs.len());
    for job in &eval.jobs {
        let context = job.base.context(&eval.env);
        let text = evaluate_source_with_cache(&job.source, &context, cache);
        results.push(VisualResultOut {
            seq: eval.seq,
            device: job.base.device.clone(),
            hardware_id: job.base.hardware_id.clone(),
            value: visual_value(&text),
        });
    }
    results
}

/// Fast pure-feedback lane worker: only in-memory sources, returns results
/// immediately so hardware LEDs are never delayed behind shell commands.
pub(super) fn pure_feedback_worker(
    lane: Arc<LatestLane<FeedbackEval>>,
    out_tx: std::sync::mpsc::Sender<FeedbackOutput>,
) {
    let mut scratch = CustomCache::default();
    while let Some(eval) = lane.recv() {
        let results = run_guarded(|| run_feedback_jobs(&eval, &mut scratch)).unwrap_or_default();
        if !results.is_empty() {
            let _ = out_tx.send(FeedbackOutput::Feedback(results));
        }
    }
}

/// Fast pure-visual lane worker: faceplate visuals only, never blocked by
/// hardware feedback or custom shell jobs.
pub(super) fn pure_visual_worker(
    lane: Arc<LatestLane<VisualEval>>,
    out_tx: std::sync::mpsc::Sender<FeedbackOutput>,
) {
    let mut scratch = CustomCache::default();
    while let Some(eval) = lane.recv() {
        let results = run_guarded(|| run_visual_jobs(&eval, &mut scratch)).unwrap_or_default();
        if !results.is_empty() {
            let _ = out_tx.send(FeedbackOutput::Visuals(results));
        }
    }
}

/// Custom shell lane worker: runs jobs containing `Source::Custom` with a
/// shared TTL cache (deduplicating identical commands and avoiding shell
/// re-spawns while cached). Results merge into app state independently.
pub(super) fn custom_worker(bus: Arc<CustomBus>, out_tx: std::sync::mpsc::Sender<FeedbackOutput>) {
    let mut cache = CustomCache::default();
    while let Some(request) = bus.recv() {
        if let Some(eval) = request.feedback {
            let results = run_guarded(|| run_feedback_jobs(&eval, &mut cache)).unwrap_or_default();
            if !results.is_empty() {
                let _ = out_tx.send(FeedbackOutput::Feedback(results));
            }
        }
        if bus.is_shutdown() {
            break;
        }
        if let Some(eval) = request.visuals {
            let results = run_guarded(|| run_visual_jobs(&eval, &mut cache)).unwrap_or_default();
            if !results.is_empty() {
                let _ = out_tx.send(FeedbackOutput::Visuals(results));
            }
        }
    }
}

/// Run a single evaluation pass, logging (but not propagating) any panic so a
/// failing pass cannot kill a worker thread or drop concurrent batches.
fn run_guarded<T>(action: impl FnOnce() -> T) -> Option<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(action)) {
        Ok(v) => Some(v),
        Err(_) => {
            log::error!("feedback worker recovered from a panic");
            None
        }
    }
}

pub(super) fn find_pw_object<'a>(objects: &'a [PwObject], target: &str) -> Option<&'a PwObject> {
    PwObject::find(objects, target)
}

pub(super) fn node_matches(node: &str, target: &str) -> bool {
    node == target
}

fn resolve_node_name(pw_objects: &[PwObject], target: &str) -> String {
    if let Some(obj) = find_pw_object(pw_objects, target) {
        return obj.name.clone();
    }
    target.to_string()
}

pub(super) fn route_is_active_with_edges(
    edges: &[(String, String)],
    pw_objects: &[PwObject],
    stream: &str,
    sink: &str,
) -> bool {
    let stream_name = resolve_node_name(pw_objects, stream);
    let sink_name = resolve_node_name(pw_objects, sink);
    edges
        .iter()
        .any(|(from, to)| node_matches(from, &stream_name) && node_matches(to, &sink_name))
}

impl App {
    fn for_each_active_software(
        &self,
        mut visit: impl FnMut(&JobBase, &HardwareDef, &SoftwareDef),
    ) {
        for dev_name in self.config.device_names() {
            let Some(device) = self.config.devices.get(dev_name) else {
                continue;
            };
            let Some(layer) = self.active_layer(device, dev_name) else {
                continue;
            };

            for hw in &device.hardware {
                let Some(software) = layer.software(&hw.id) else {
                    continue;
                };
                let raw_midi_values: HashMap<String, u8> = hw
                    .inputs
                    .iter()
                    .filter_map(|input| {
                        self.last_input_value
                            .get(&ControlRef::new(dev_name, &hw.id, &input.label))
                            .map(|v| (input.label.clone(), *v))
                    })
                    .collect();
                let base = JobBase {
                    device: dev_name.to_string(),
                    hardware_id: hw.id.clone(),
                    layer_name: layer.name.clone(),
                    bank_offset: layer.bank_offset,
                    raw_midi_values: Arc::new(raw_midi_values),
                };
                visit(&base, hw, software);
            }
        }
    }

    fn eval_snapshot(&self) -> EvalEnv {
        EvalEnv {
            pw_objects: Arc::clone(&self.pw_objects),
            pw_link_edges: Arc::clone(&self.pw_edges),
            published_at: std::time::SystemTime::now(),
        }
    }

    fn next_eval_seq(&mut self) -> u64 {
        self.eval_seq = self.eval_seq.wrapping_add(1);
        self.eval_seq
    }

    pub(super) fn send_feedback(&mut self) {
        let seq = self.next_eval_seq();
        let env = self.eval_snapshot();
        let mut jobs: Vec<FeedbackJob> = Vec::new();
        let mut positions: HashMap<ControlRef, usize> = HashMap::new();

        self.for_each_active_software(|base, hw, software| {
            for fe in &software.feedback_entries {
                let Some(output) = hw.outputs.iter().find(|o| o.label == fe.output) else {
                    continue;
                };
                let key = ControlRef::new(&base.device, &hw.id, &output.label);
                let job = FeedbackJob {
                    base: base.clone(),
                    output_label: fe.output.clone(),
                    output: output.clone(),
                    source: fe.source.clone(),
                    line2_source: fe.line2_source.clone(),
                };
                // At most one job per physical output: last entry wins in config
                // order, and pure/custom lanes can never race for the same output.
                if let Some(&idx) = positions.get(&key) {
                    jobs[idx] = job;
                } else {
                    positions.insert(key, jobs.len());
                    jobs.push(job);
                }
            }
        });
        let desired: HashMap<ControlRef, HardwareOutput> = jobs
            .iter()
            .map(|j| {
                (
                    ControlRef::new(&j.base.device, &j.base.hardware_id, &j.output_label),
                    j.output.clone(),
                )
            })
            .collect();

        for (key, prev_out) in stale_feedback_clears(&self.driven_feedback_outputs, &desired) {
            if let Some(handle) = self.output_handles.get_mut(&key.device) {
                apply_feedback_to_handle(
                    handle,
                    &prev_out,
                    &neutral_feedback_result(prev_out.kind),
                );
            }
            self.last_feedback_sent.remove(&key);
        }
        self.driven_feedback_outputs = desired;

        let (custom_jobs, pure_jobs): (Vec<FeedbackJob>, Vec<FeedbackJob>) =
            jobs.into_iter().partition(|j| {
                j.source.has_custom() || j.line2_source.as_ref().is_some_and(Source::has_custom)
            });

        if pure_jobs.is_empty() {
            self.pure_feedback_lane.clear();
        } else {
            self.pure_feedback_lane.send(FeedbackEval {
                seq,
                env: env.clone(),
                jobs: pure_jobs,
            });
        }

        if custom_jobs.is_empty() {
            self.custom_bus.clear_feedback();
        } else {
            self.custom_bus.send_feedback(FeedbackEval {
                seq,
                env,
                jobs: custom_jobs,
            });
        }
    }

    pub(super) fn send_visual_evaluation(&mut self) {
        // `visual_values` is only consumed by the on-screen faceplate canvas.
        // While the window is closed to tray, skip visual work completely so
        // custom visual shell scripts never run for an unseen window.
        if self.window_id.is_none() {
            self.pure_visual_lane.clear();
            self.custom_bus.clear_visuals();
            return;
        }

        let seq = self.next_eval_seq();
        let env = self.eval_snapshot();
        let mut jobs: Vec<VisualJob> = Vec::new();
        let mut live_controls: HashSet<(String, String)> = HashSet::new();

        self.for_each_active_software(|base, hw, software| {
            if let Some(source) = &software.visual_source {
                live_controls.insert((base.device.clone(), hw.id.clone()));
                jobs.push(VisualJob {
                    base: base.clone(),
                    source: source.clone(),
                });
            }
        });

        self.visual_values
            .retain(|key, _| live_controls.contains(key));

        let (custom_jobs, pure_jobs): (Vec<VisualJob>, Vec<VisualJob>) =
            jobs.into_iter().partition(|j| j.source.has_custom());

        if pure_jobs.is_empty() {
            self.pure_visual_lane.clear();
        } else {
            self.pure_visual_lane.send(VisualEval {
                seq,
                env: env.clone(),
                jobs: pure_jobs,
            });
        }

        if custom_jobs.is_empty() {
            self.custom_bus.clear_visuals();
        } else {
            self.custom_bus.send_visuals(VisualEval {
                seq,
                env,
                jobs: custom_jobs,
            });
        }
    }

    /// Periodic re-evaluation is needed ONLY while active jobs contain a
    /// time-dependent `Blink` or a cache-refreshed `Custom` source.
    pub(super) fn refresh_timer_interval(&self) -> Option<Duration> {
        let mut has_blink = false;
        let mut has_custom = false;
        let window_open = self.window_id.is_some();

        // Allocation-free scan: `subscription()` calls this on every message.
        for dev_name in self.config.device_names() {
            let Some(device) = self.config.devices.get(dev_name) else {
                continue;
            };
            let Some(layer) = self.active_layer(device, dev_name) else {
                continue;
            };
            for icon in &layer.icons {
                let software = &icon.software;
                for fe in &software.feedback_entries {
                    has_blink |= fe.source.has_blink()
                        || fe.line2_source.as_ref().is_some_and(Source::has_blink);
                    has_custom |= fe.source.has_custom()
                        || fe.line2_source.as_ref().is_some_and(Source::has_custom);
                }
                if window_open && let Some(vs) = &software.visual_source {
                    has_blink |= vs.has_blink();
                    has_custom |= vs.has_custom();
                }
            }
        }

        if has_blink {
            Some(Duration::from_millis(50))
        } else if has_custom {
            Some(Duration::from_millis(100))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CmpOp, Comparison, OutputKind, Source};
    use crate::pipewire::{PwObject, PwObjectType};
    use std::collections::HashMap;

    use super::eval::*;

    fn evaluate_source(
        source: &Source,
        pw_objects: &[PwObject],
        layer_name: &str,
        bank_offset: u8,
        raw_midi_values: &HashMap<String, u8>,
        pw_link_edges: &[(String, String)],
        published_at: std::time::SystemTime,
    ) -> String {
        let context = EvalContext {
            pw_objects,
            layer_name,
            bank_offset,
            raw_midi_values,
            pw_link_edges,
            published_at,
        };
        evaluate_source_with_context(source, &context)
    }

    fn evaluate_comparison(
        comparison: &Comparison,
        pw_objects: &[PwObject],
        layer_name: &str,
        bank_offset: u8,
        raw_midi_values: &HashMap<String, u8>,
        pw_link_edges: &[(String, String)],
        published_at: std::time::SystemTime,
    ) -> bool {
        let context = EvalContext {
            pw_objects,
            layer_name,
            bank_offset,
            raw_midi_values,
            pw_link_edges,
            published_at,
        };
        evaluate_comparison_with_context(comparison, &context)
    }

    #[test]
    fn test_evaluate_source_muted() {
        let objects = vec![PwObject {
            id: 42,
            object_type: PwObjectType::Sink,
            name: "test_sink".into(),
            description: "Test".into(),
            volume: Some(0.5),
            muted: true,
        }];
        let result = evaluate_source(
            &Source::Muted {
                target: "test_sink".into(),
            },
            &objects,
            "A",
            0,
            &HashMap::new(),
            &[],
            std::time::SystemTime::UNIX_EPOCH,
        );
        assert_eq!(result, "true");

        let result2 = evaluate_source(
            &Source::Muted {
                target: "nonexistent".into(),
            },
            &objects,
            "A",
            0,
            &HashMap::new(),
            &[],
            std::time::SystemTime::UNIX_EPOCH,
        );
        assert_eq!(result2, "false");
    }

    #[test]
    fn test_evaluate_source_volume() {
        let objects = vec![PwObject {
            id: 1,
            object_type: PwObjectType::Sink,
            name: "sink".into(),
            description: "Test".into(),
            volume: Some(0.75),
            muted: false,
        }];
        let result = evaluate_source(
            &Source::Volume {
                target: "sink".into(),
            },
            &objects,
            "A",
            0,
            &HashMap::new(),
            &[],
            std::time::SystemTime::UNIX_EPOCH,
        );
        assert_eq!(result, "0.7500");
    }

    #[test]
    fn test_evaluate_source_blink_clamps_zero_interval() {
        let source = Source::Blink {
            a: Box::new(Source::Direct {
                value: "true".into(),
            }),
            b: Box::new(Source::Direct {
                value: "false".into(),
            }),
            interval_ms: 0,
        };
        let result = evaluate_source(
            &source,
            &[],
            "A",
            0,
            &HashMap::new(),
            &[],
            std::time::SystemTime::UNIX_EPOCH,
        );
        assert_eq!(result, "true");
    }

    #[test]
    fn test_evaluate_comparison_numeric() {
        assert!(evaluate_comparison(
            &Comparison {
                left: Box::new(Source::Direct {
                    value: "0.75".into()
                }),
                op: CmpOp::Gt,
                right: Box::new(Source::Direct {
                    value: "0.5".into()
                }),
            },
            &[],
            "A",
            0,
            &HashMap::new(),
            &[],
            std::time::SystemTime::UNIX_EPOCH
        ));
        assert!(!evaluate_comparison(
            &Comparison {
                left: Box::new(Source::Direct {
                    value: "0.75".into()
                }),
                op: CmpOp::Lt,
                right: Box::new(Source::Direct {
                    value: "0.5".into()
                }),
            },
            &[],
            "A",
            0,
            &HashMap::new(),
            &[],
            std::time::SystemTime::UNIX_EPOCH
        ));
    }

    #[test]
    fn test_evaluate_comparison_eq_tolerance() {
        assert!(evaluate_comparison(
            &Comparison {
                left: Box::new(Source::Direct {
                    value: "0.5004".into()
                }),
                op: CmpOp::Eq,
                right: Box::new(Source::Direct {
                    value: "0.5".into()
                }),
            },
            &[],
            "A",
            0,
            &HashMap::new(),
            &[],
            std::time::SystemTime::UNIX_EPOCH
        ));
        assert!(!evaluate_comparison(
            &Comparison {
                left: Box::new(Source::Direct {
                    value: "0.51".into()
                }),
                op: CmpOp::Eq,
                right: Box::new(Source::Direct {
                    value: "0.5".into()
                }),
            },
            &[],
            "A",
            0,
            &HashMap::new(),
            &[],
            std::time::SystemTime::UNIX_EPOCH
        ));
    }

    #[test]
    fn test_evaluate_comparison_string_fallback() {
        assert!(evaluate_comparison(
            &Comparison {
                left: Box::new(Source::Direct {
                    value: "apple".into()
                }),
                op: CmpOp::Lt,
                right: Box::new(Source::Direct {
                    value: "banana".into()
                }),
            },
            &[],
            "A",
            0,
            &HashMap::new(),
            &[],
            std::time::SystemTime::UNIX_EPOCH
        ));
        assert!(evaluate_comparison(
            &Comparison {
                left: Box::new(Source::Direct {
                    value: "hello".into()
                }),
                op: CmpOp::Eq,
                right: Box::new(Source::Direct {
                    value: "hello".into()
                }),
            },
            &[],
            "A",
            0,
            &HashMap::new(),
            &[],
            std::time::SystemTime::UNIX_EPOCH
        ));
    }

    /// #feature PW-OBJ — unknown targets and missing IDs do not match.
    #[test]
    fn test_find_pw_object_macro_no_match() {
        let objects = vec![PwObject {
            id: 99,
            object_type: PwObjectType::Sink,
            name: "random_sink".into(),
            description: "Random".into(),
            volume: Some(0.5),
            muted: false,
        }];
        assert!(find_pw_object(&objects, "nonexistent").is_none());
        assert!(find_pw_object(&objects, "99").is_some());
    }

    /// #feature PW-OBJ — lookup matches only exact names or numeric IDs.
    #[test]
    fn test_find_pw_object_by_name() {
        let objects = vec![PwObject {
            id: 44,
            object_type: PwObjectType::Sink,
            name: "my-sink".into(),
            description: "My Sink".into(),
            volume: None,
            muted: false,
        }];
        assert_eq!(find_pw_object(&objects, "my-sink").map(|o| o.id), Some(44));
        assert!(find_pw_object(&objects, "my").is_none());
        assert!(find_pw_object(&objects, "media-sink").is_none());
    }

    /// #feature FACE-VIS — visual values clamp and map booleans.
    #[test]
    fn test_visual_value() {
        assert_eq!(visual_value("true"), 1.0);
        assert_eq!(visual_value("1"), 1.0);
        assert_eq!(visual_value("false"), 0.0);
        assert_eq!(visual_value("0"), 0.0);
        assert_eq!(visual_value("0.4400"), 0.44);
        assert_eq!(visual_value("1.5000"), 1.0);
        assert_eq!(visual_value("-1.0"), 0.0);
        assert_eq!(visual_value("nonsense"), 0.0);
    }

    /// #feature FB-RING — normalized ring values map to 0..=127 and clamp.
    #[test]
    fn test_ring_value() {
        assert_eq!(ring_value(0.0), 0);
        assert_eq!(ring_value(1.0), 127);
        assert_eq!(ring_value(0.5), 64);
        assert_eq!(ring_value(0.69), 88);
        assert_eq!(ring_value(-1.0), 0);
        assert_eq!(ring_value(2.0), 127);
    }

    #[test]
    fn test_interpret_feedback() {
        assert!(matches!(
            interpret_feedback(OutputKind::Led, "true", ""),
            FeedbackResult::Led(true)
        ));
        assert!(matches!(
            interpret_feedback(OutputKind::Led, "1", ""),
            FeedbackResult::Led(true)
        ));
        assert!(matches!(
            interpret_feedback(OutputKind::Led, "false", ""),
            FeedbackResult::Led(false)
        ));
        assert!(matches!(
            interpret_feedback(OutputKind::LedRing, "0.5", ""),
            FeedbackResult::LedRing(v) if (v - 0.5).abs() < 1e-9
        ));
        assert!(matches!(
            interpret_feedback(OutputKind::LedRing, "not-a-number", ""),
            FeedbackResult::LedRing(v) if v == 0.0
        ));
        assert!(matches!(
            interpret_feedback(OutputKind::LedRing, "2.0", ""),
            FeedbackResult::LedRing(v) if v == 1.0
        ));
        assert!(matches!(
            interpret_feedback(OutputKind::LedRingCc, "0.25", ""),
            FeedbackResult::LedRing(v) if (v - 0.25).abs() < 1e-9
        ));
        assert!(matches!(
            interpret_feedback(OutputKind::Scribble, "l1", "l2"),
            FeedbackResult::Scribble(a, b) if a == "l1" && b == "l2"
        ));
    }

    /// #feature MCU-SCRIB — scribble strips send two padded 7-byte lines.
    #[test]
    fn test_build_scribble_sysex() {
        let data = build_scribble_sysex("T1", "abc", 3);
        assert_eq!(&data[..5], MCU_SYSEX_HEADER);
        assert_eq!(data[5], MCU_SCRIBBLE_STRIP_CMD);
        assert_eq!(data[6], 0x03);
        assert_eq!(&data[7..14], b"T1     ");
        assert_eq!(&data[14..21], b"abc    ");
        assert_eq!(*data.last().unwrap(), SYSEX_TERMINATOR);
        assert_eq!(data.len(), 22);

        let data2 = build_scribble_sysex("\u{00e9}\u{00e9}", "x", 0);
        assert_eq!(&data2[7..14], b"       ");
        assert_eq!(&data2[14..21], b"x      ");
    }

    /// #feature MCU-RING — LED rings use single-mode SysEx with a 3-bit index.
    #[test]
    fn test_build_led_ring_sysex() {
        let data = build_led_ring_sysex(0.5, 7);
        assert_eq!(&data[..5], MCU_SYSEX_HEADER);
        assert_eq!(data[5], MCU_LED_RING_CMD);
        assert_eq!(data[6], 0x07);
        assert_eq!(data[7], 0x00, "Single mode");
        assert_eq!(data[8], 64);
        assert_eq!(*data.last().unwrap(), SYSEX_TERMINATOR);
        assert_eq!(data.len(), 10);

        // The ring index is masked to 3 bits.
        assert_eq!(build_led_ring_sysex(1.0, 9)[6], 1);
    }

    #[test]
    fn test_evaluate_source_layer_active() {
        let result = evaluate_source(
            &Source::LayerActive { layer: "A".into() },
            &[],
            "A",
            0,
            &HashMap::new(),
            &[],
            std::time::SystemTime::UNIX_EPOCH,
        );
        assert_eq!(result, "true");
        let result = evaluate_source(
            &Source::LayerActive { layer: "B".into() },
            &[],
            "A",
            0,
            &HashMap::new(),
            &[],
            std::time::SystemTime::UNIX_EPOCH,
        );
        assert_eq!(result, "false");
    }

    #[test]
    fn test_evaluate_source_bank() {
        let result = evaluate_source(
            &Source::Bank,
            &[],
            "A",
            8,
            &HashMap::new(),
            &[],
            std::time::SystemTime::UNIX_EPOCH,
        );
        assert_eq!(result, "8");
    }

    /// #feature FB-RING — RingRange maps the inner source into min..=max.
    #[test]
    fn test_evaluate_source_ring_range_extrapolates() {
        let in_range = Source::RingRange {
            source: Box::new(Source::Direct {
                value: "0.5".into(),
            }),
            min: 10,
            max: 20,
        };
        let result = evaluate_source(
            &in_range,
            &[],
            "A",
            0,
            &HashMap::new(),
            &[],
            std::time::SystemTime::UNIX_EPOCH,
        );
        assert_eq!(result, "0.1181");

        let above = Source::RingRange {
            source: Box::new(Source::Direct {
                value: "2.0".into(),
            }),
            min: 0,
            max: 127,
        };
        let result = evaluate_source(
            &above,
            &[],
            "A",
            0,
            &HashMap::new(),
            &[],
            std::time::SystemTime::UNIX_EPOCH,
        );
        assert_eq!(result, "2.0000");
    }

    #[test]
    fn test_evaluate_source_hardware_input() {
        let mut raw_midi_values = HashMap::new();
        raw_midi_values.insert("turn".to_string(), 64);
        let result = evaluate_source(
            &Source::HardwareInput {
                input_label: "turn".into(),
            },
            &[],
            "A",
            0,
            &raw_midi_values,
            &[],
            std::time::SystemTime::UNIX_EPOCH,
        );
        assert_eq!(result, "0.5039");
    }

    #[test]
    fn test_feedback_source_if_then_else() {
        let source = Source::If {
            condition: Comparison {
                left: Box::new(Source::LayerActive { layer: "A".into() }),
                op: CmpOp::Eq,
                right: Box::new(Source::Direct {
                    value: "true".into(),
                }),
            },
            then_source: Box::new(Source::Direct {
                value: "true".to_string(),
            }),
            else_source: Box::new(Source::Direct {
                value: "false".to_string(),
            }),
        };
        let line1 = evaluate_source(
            &source,
            &[],
            "A",
            0,
            &HashMap::new(),
            &[],
            std::time::SystemTime::UNIX_EPOCH,
        );
        assert_eq!(line1, "true");
        let line1_b = evaluate_source(
            &source,
            &[],
            "B",
            0,
            &HashMap::new(),
            &[],
            std::time::SystemTime::UNIX_EPOCH,
        );
        assert_eq!(line1_b, "false");
        assert!(matches!(
            interpret_feedback(OutputKind::Led, &line1, ""),
            FeedbackResult::Led(true)
        ));
        assert!(matches!(
            interpret_feedback(OutputKind::Led, &line1_b, ""),
            FeedbackResult::Led(false)
        ));
    }

    #[test]
    fn test_node_matches() {
        assert!(node_matches("alsa_output.usb-sink", "alsa_output.usb-sink"));
        assert!(!node_matches("alsa_output.usb-sink:extra", "sink"));
        assert!(!node_matches("alsa_output.usb-sink", "alsa_output"));
        assert!(!node_matches("firefox", "spotify"));
    }

    /// #feature FB-RING — routing feedback matches exact node names (or IDs
    /// resolved to names), never partial substrings.
    #[test]
    fn test_route_is_active_with_edges() {
        let objects = vec![
            PwObject {
                id: 1,
                object_type: PwObjectType::Stream,
                name: "firefox".into(),
                description: "Firefox".into(),
                volume: None,
                muted: false,
            },
            PwObject {
                id: 2,
                object_type: PwObjectType::Sink,
                name: "alsa_output.hdmi".into(),
                description: "HDMI".into(),
                volume: Some(0.5),
                muted: false,
            },
        ];
        let edges = vec![("firefox".to_string(), "alsa_output.hdmi".to_string())];

        assert!(route_is_active_with_edges(
            edges.as_slice(),
            objects.as_slice(),
            "firefox",
            "alsa_output.hdmi"
        ));
        assert!(!route_is_active_with_edges(
            edges.as_slice(),
            objects.as_slice(),
            "firefox",
            "other_sink"
        ));
        assert!(!route_is_active_with_edges(
            &[],
            objects.as_slice(),
            "firefox",
            "alsa_output.hdmi"
        ));

        // Numeric IDs resolve to object names before matching edges.
        assert!(route_is_active_with_edges(
            edges.as_slice(),
            objects.as_slice(),
            "1",
            "2"
        ));

        // Partial node names in edges must not match full node names.
        let partial_edges = vec![("fire".to_string(), "alsa_output.hdmi".to_string())];
        assert!(!route_is_active_with_edges(
            partial_edges.as_slice(),
            objects.as_slice(),
            "firefox",
            "alsa_output.hdmi"
        ));
    }

    /// #feature FB-RING — neutral feedback resets each output kind.
    #[test]
    fn test_neutral_feedback_result() {
        assert_eq!(
            neutral_feedback_result(OutputKind::Led),
            FeedbackResult::Led(false)
        );
        assert_eq!(
            neutral_feedback_result(OutputKind::LedRing),
            FeedbackResult::LedRing(0.0)
        );
        assert_eq!(
            neutral_feedback_result(OutputKind::LedRingCc),
            FeedbackResult::LedRing(0.0)
        );
        assert_eq!(
            neutral_feedback_result(OutputKind::Scribble),
            FeedbackResult::Scribble(String::new(), String::new())
        );
    }

    fn env() -> EvalEnv {
        EvalEnv {
            pw_objects: Arc::new(Vec::new()),
            pw_link_edges: Arc::new(Vec::new()),
            published_at: std::time::SystemTime::now(),
        }
    }

    fn feedback_eval(jobs: Vec<FeedbackJob>) -> FeedbackEval {
        FeedbackEval {
            seq: 0,
            env: env(),
            jobs,
        }
    }

    fn visual_eval(jobs: Vec<VisualJob>) -> VisualEval {
        VisualEval {
            seq: 0,
            env: env(),
            jobs,
        }
    }

    #[test]
    fn accept_seq_rejects_out_of_order_results_per_key() {
        let mut seen = HashMap::new();
        assert!(accept_seq(&mut seen, "k", 10));
        assert!(!accept_seq(&mut seen, "k", 9));
        assert!(accept_seq(&mut seen, "k", 10));
        assert!(accept_seq(&mut seen, "k", 11));
    }

    #[test]
    fn duplicate_feedback_entries_for_same_output_dedup_last_wins() {
        let mut cfg = crate::app::sample_config();
        {
            let sw = cfg.devices.get_mut("TestCtrl:Port").unwrap().layers[0].software_mut("h0");
            sw.feedback_entries.push(crate::config::FeedbackEntry {
                output: "out0".into(),
                source: Source::Custom {
                    cmd: "echo false".into(),
                    interval_ms: None,
                    shell: None,
                },
                line2_source: None,
            });
            sw.feedback_entries.push(crate::config::FeedbackEntry {
                output: "out0".into(),
                source: Source::Direct {
                    value: "true".into(),
                },
                line2_source: None,
            });
        }
        let (mut app, _ctx) = crate::app::make_test_app(cfg);
        app.send_feedback();
        assert_eq!(app.driven_feedback_outputs.len(), 1);
        assert!(
            app.pure_feedback_lane.has_pending(),
            "last (pure) entry wins job slot"
        );
        assert!(
            !app.custom_bus.has_pending_feedback(),
            "first (custom) entry dropped by dedup"
        );
    }

    #[test]
    fn latest_lane_is_latest_wins_and_shutdown_wakes_receiver() {
        let lane = LatestLane::new();
        lane.send(1u32);
        lane.send(2u32);
        assert_eq!(
            lane.recv(),
            Some(2),
            "newer submission replaces pending one"
        );

        let waiting_lane = Arc::clone(&lane);
        let receiver = std::thread::spawn(move || waiting_lane.recv().is_none());
        std::thread::sleep(Duration::from_millis(10));
        lane.shutdown();
        assert!(receiver.join().expect("receiver should exit"));
    }

    #[test]
    fn custom_bus_drains_feedback_and_visual_slots_together_and_clears_visuals() {
        let bus = CustomBus::new();
        bus.send_feedback(feedback_eval(Vec::new()));
        bus.send_visuals(visual_eval(Vec::new()));
        bus.clear_visuals();
        let req = bus.recv().expect("custom bus has feedback pending");
        assert!(req.feedback.is_some());
        assert!(req.visuals.is_none(), "cleared visual slot not delivered");
        bus.shutdown();
    }

    fn job_base() -> JobBase {
        JobBase {
            device: "dev".into(),
            hardware_id: "hw".into(),
            layer_name: "layer".into(),
            bank_offset: 0,
            raw_midi_values: Arc::new(HashMap::new()),
        }
    }

    fn fb_job(source: Source) -> FeedbackJob {
        FeedbackJob {
            base: job_base(),
            output_label: "out".into(),
            output: HardwareOutput {
                label: "out".into(),
                kind: OutputKind::Led,
                channel: 0,
                number: 0,
            },
            source,
            line2_source: None,
        }
    }

    /// Pure feedback lanes keep producing results immediately even while a
    /// custom shell job blocks the custom lane on a slow command.
    #[test]
    // #feature FB-RING
    fn pure_feedback_lane_not_blocked_by_slow_custom_shell() {
        let custom_bus = CustomBus::new();
        let (custom_tx, custom_rx) = std::sync::mpsc::channel();
        let cb = Arc::clone(&custom_bus);
        let _custom_handle = std::thread::spawn(move || custom_worker(cb, custom_tx));

        let custom_job = fb_job(Source::Custom {
            cmd: "sleep 0.6; echo false".into(),
            interval_ms: Some(1000),
            shell: None,
        });
        custom_bus.send_feedback(feedback_eval(vec![custom_job]));

        std::thread::sleep(Duration::from_millis(50));

        let pure_lane = LatestLane::new();
        let (pure_tx, pure_rx) = std::sync::mpsc::channel();
        let pl = Arc::clone(&pure_lane);
        let _pure_handle = std::thread::spawn(move || pure_feedback_worker(pl, pure_tx));
        pure_lane.send(feedback_eval(vec![fb_job(Source::Direct {
            value: "true".into(),
        })]));

        let got = pure_rx
            .recv_timeout(Duration::from_millis(250))
            .expect("pure lane must respond immediately");
        match got {
            FeedbackOutput::Feedback(results) => {
                assert_eq!(results.len(), 1);
                assert_eq!(results[0].result, FeedbackResult::Led(true));
            }
            other => panic!("expected feedback batch, got {other:?}"),
        }

        custom_bus.shutdown();
        pure_lane.shutdown();
        let _ = custom_rx.try_recv();
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    fn out(channel: u8, number: u8) -> HardwareOutput {
        HardwareOutput {
            label: "o0".into(),
            kind: OutputKind::Led,
            channel,
            number,
        }
    }

    #[test]
    // #feature FB-RING
    fn cache_distinguishes_value_from_physical_output_destination() {
        let key = ControlRef::new("dev", "h0", "o0");
        let mut cache = HashMap::new();
        let res = FeedbackResult::Led(true);
        assert!(should_write_feedback(&cache, &key, &out(0, 84), &res));
        cache.insert(key.clone(), (out(0, 84), res.clone()));
        assert!(!should_write_feedback(&cache, &key, &out(0, 84), &res));
        // Changing note number (or channel) with the same value must NOT be suppressed.
        assert!(should_write_feedback(&cache, &key, &out(0, 85), &res));
        assert!(should_write_feedback(&cache, &key, &out(1, 84), &res));
    }

    #[test]
    // #feature FB-RING
    fn stale_clears_finds_removed_and_retargeted_outputs() {
        let key = ControlRef::new("dev", "h0", "o0");
        let gone_key = ControlRef::new("dev", "h0", "gone");
        let mut prev = HashMap::new();
        prev.insert(key.clone(), out(0, 84));
        prev.insert(gone_key.clone(), out(0, 90));

        let mut desired = HashMap::new();
        desired.insert(key.clone(), out(0, 85)); // retargeted from note 84 -> 85

        let clears = stale_feedback_clears(&prev, &desired);
        assert_eq!(clears.len(), 2);
        let cleared_notes: Vec<u8> = clears.iter().map(|(_, o)| o.number).collect();
        assert!(cleared_notes.contains(&84));
        assert!(cleared_notes.contains(&90));

        // Unchanged destination is not cleared.
        let mut desired_same = HashMap::new();
        desired_same.insert(key.clone(), out(0, 84));
        assert!(stale_feedback_clears(&prev_same(&key), &desired_same).is_empty());
    }

    #[test]
    // #feature FB-RING
    fn in_flight_results_for_removed_or_retargeted_outputs_are_ignored() {
        let key = ControlRef::new("dev", "h0", "o0");
        // Simulate removal: desired driven set no longer contains key.
        let driven_after_removal = HashMap::new();
        assert!(!is_current_feedback_result(
            &driven_after_removal,
            &key,
            &out(0, 84)
        ));

        // Simulate destination change 84 -> 85: late result for old note 84 rejected.
        let driven_after_retarget = HashMap::from([(key.clone(), out(0, 85))]);
        assert!(!is_current_feedback_result(
            &driven_after_retarget,
            &key,
            &out(0, 84)
        ));
        assert!(is_current_feedback_result(
            &driven_after_retarget,
            &key,
            &out(0, 85)
        ));
    }

    fn prev_same(key: &ControlRef) -> HashMap<ControlRef, HardwareOutput> {
        HashMap::from([(key.clone(), out(0, 84))])
    }
}
