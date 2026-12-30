use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iced::Task;
use log::error;

use crate::config::{
    ControlRef, DeviceConfig, HardwareDef, HardwareInput, HardwareOutput, InputKind, LayerDef,
    OutputKind, SoftwareDef, Source,
};

fn rename_hardware_input_in_sources(software: &mut SoftwareDef, old: &str, new: &str) {
    let mut rename = |node: &mut Source| {
        if let Source::HardwareInput { input_label } = node
            && input_label == old
        {
            *input_label = new.to_string();
        }
    };
    for fe in &mut software.feedback_entries {
        fe.source.visit_mut(&mut rename);
        if let Some(s2) = &mut fe.line2_source {
            s2.visit_mut(&mut rename);
        }
    }
    if let Some(vs) = &mut software.visual_source {
        vs.visit_mut(&mut rename);
    }
}
use crate::pipewire::PwEvent;
use crate::tray::TrayMessage;

use super::feedback::{
    FeedbackOutput, accept_seq, apply_feedback_to_handle, is_current_feedback_result,
    should_write_feedback,
};
use super::{App, AppMessage, next_input_label, next_output_label, take_at};

impl App {
    pub(super) fn mark_dirty(&mut self) {
        self.dirty = true;
        self.last_edit = Instant::now();
    }

    pub(super) fn save_config(&mut self) -> bool {
        if self.config_load_failed {
            self.status_message =
                "Config failed to load earlier; saving disabled to avoid overwriting config.toml"
                    .into();
            return false;
        }
        let result = match &self.config_save_path {
            Some(path) => self.config.save_to(path),
            None => self.config.save(),
        };
        match result {
            Ok(()) => {
                self.dirty = false;
                self.last_edit = Instant::now();
                self.last_periodic_save = Instant::now();
                self.save_retry_after = None;
                true
            }
            Err(e) => {
                error!("config.save failed: {e}");
                self.status_message = format!("Failed to save config: {e}");
                self.save_retry_after = Some(Instant::now() + super::CONFIG_SAVE_RETRY_BACKOFF);
                false
            }
        }
    }

    pub(super) fn request_quit(&mut self) -> Task<AppMessage> {
        if self.try_quit() {
            iced::exit()
        } else {
            Task::none()
        }
    }

    /// Returns `true` when the app should exit now. Dirty config is saved
    /// first; if saving is impossible or fails, a second confirmation within
    /// 10 s explicitly discards the unsaved session edits. Even then,
    /// `save_config` is never called after a load failure, so the original
    /// unreadable file on disk is never overwritten.
    pub(super) fn try_quit(&mut self) -> bool {
        if !self.dirty {
            return true;
        }
        if !self.config_load_failed && self.save_config() {
            self.quit_confirm_deadline = None;
            return true;
        }
        let now = Instant::now();
        if self
            .quit_confirm_deadline
            .is_some_and(|deadline| now < deadline)
        {
            return true;
        }
        self.quit_confirm_deadline = Some(now + Duration::from_secs(10));
        self.status_message = if self.config_load_failed {
            "Original config file is protected from overwrite. Press Quit/Ctrl+Q again within 10 s to discard unsaved session changes and quit.".into()
        } else {
            "Could not save config changes. Press Quit/Ctrl+Q again within 10 s to discard unsaved changes and quit."
                .into()
        };
        false
    }

    pub(super) fn handle_feedback_output(&mut self, output: FeedbackOutput) {
        match output {
            FeedbackOutput::Feedback(results) => {
                for out in results {
                    let key = ControlRef::new(&out.device, &out.hardware_id, &out.output_label);
                    if !accept_seq(&mut self.last_feedback_seq, key.clone(), out.seq) {
                        continue;
                    }
                    // Drop late results from an evaluation submitted before
                    // a feedback entry or output destination was removed or
                    // changed, so stale values cannot resurrect cleared LEDs.
                    if !is_current_feedback_result(&self.driven_feedback_outputs, &key, &out.output)
                    {
                        continue;
                    }
                    if !should_write_feedback(
                        &self.last_feedback_sent,
                        &key,
                        &out.output,
                        &out.result,
                    ) {
                        continue;
                    }
                    if let Some(handle) = self.output_handles.get_mut(&key.device)
                        && apply_feedback_to_handle(handle, &out.output, &out.result)
                    {
                        self.last_feedback_sent
                            .insert(key, (out.output, out.result));
                    }
                }
            }
            FeedbackOutput::Visuals(results) => {
                if self.window_id.is_none() {
                    return;
                }
                for out in results {
                    let key = (out.device.clone(), out.hardware_id.clone());
                    if accept_seq(&mut self.last_visual_seq, key.clone(), out.seq) {
                        self.visual_values
                            .insert((out.device, out.hardware_id), out.value);
                    }
                }
            }
        }
    }

    pub(super) fn handle_tray_message(&mut self, msg: TrayMessage) -> Task<AppMessage> {
        match msg {
            TrayMessage::ShowWindow => {
                if let Some(id) = self.window_id {
                    iced::window::set_mode(id, iced::window::Mode::Windowed)
                        .chain(iced::window::gain_focus(id))
                } else {
                    let (id, open) = iced::window::open(super::window_settings());
                    self.window_id = Some(id);
                    self.send_visual_evaluation();
                    open.map(AppMessage::WindowOpened)
                }
            }
            TrayMessage::Quit => self.request_quit(),
        }
    }

    pub(super) fn poll_hotplug(&mut self) {
        if !self.midi_manager.ensure_initialized() {
            return;
        }

        let available: HashSet<String> = self
            .midi_manager
            .available_ports()
            .into_iter()
            .map(|p| p.name)
            .collect();

        for name in self.config.device_names().to_vec() {
            if let Some(device) = self.config.devices.get(&name)
                && !available.contains(&device.port_name)
            {
                let port = device.port_name.clone();
                self.connected_devices.remove(&port);
                self.midi_manager.disconnect(&port);
                self.output_handles.remove(&name);
                self.clear_feedback_state(&name);
                self.last_input_value.retain(|k, _| k.device != name);
            }
        }

        for name in self.config.device_names().to_vec() {
            let port = match self.config.devices.get(&name).map(|d| d.port_name.clone()) {
                Some(p) => p,
                None => continue,
            };
            if !available.contains(&port) {
                continue;
            }
            if !self.midi_manager.is_input_connected(&port) {
                match self.midi_manager.connect(&port) {
                    Ok(()) => {
                        self.connected_devices.insert(port.clone());
                    }
                    Err(e) => log::debug!("Hotplug input retry failed for {port}: {e}"),
                }
            }
            // Output handles reconnect independently of input availability.
            if !self.output_handles.contains_key(&name) {
                match self.midi_manager.connect_output(&port) {
                    Ok(h) => {
                        self.output_handles.insert(name.clone(), h);
                        self.clear_feedback_state(&name);
                        self.send_feedback();
                    }
                    Err(e) => log::debug!("Hotplug output retry failed for {port}: {e}"),
                }
            }
        }
    }

    pub(crate) fn selected_device(&self) -> Option<&DeviceConfig> {
        self.selected_device_name
            .as_ref()
            .and_then(|name| self.config.devices.get(name))
    }

    pub(super) fn selected_device_mut(&mut self) -> Option<&mut DeviceConfig> {
        let name = self.selected_device_name.clone()?;
        self.config.devices.get_mut(&name)
    }

    pub(super) fn hardware(&self, hw_id: &str) -> Option<&HardwareDef> {
        self.selected_device()?
            .hardware
            .iter()
            .find(|h| h.id == hw_id)
    }

    pub(super) fn hardware_mut(&mut self, hw_id: &str) -> Option<&mut HardwareDef> {
        self.selected_device_mut()?
            .hardware
            .iter_mut()
            .find(|h| h.id == hw_id)
    }

    /// The layer of `device` currently active for `device_name`, falling back
    /// to the first layer when the recorded active layer no longer exists.
    pub(super) fn active_layer<'a>(
        &'a self,
        device: &'a DeviceConfig,
        device_name: &str,
    ) -> Option<&'a LayerDef> {
        self.active_layers
            .get(device_name)
            .and_then(|name| device.layers.iter().find(|l| &l.name == name))
            .or_else(|| device.layers.first())
    }

    /// The active layer of `device_name` for mutation. Unlike `active_layer`,
    /// this does not fall back to the first layer: bank actions only operate on
    /// an explicitly active layer.
    pub(super) fn active_layer_mut(&mut self, device_name: &str) -> Option<&mut LayerDef> {
        let name = self.active_layers.get(device_name)?.clone();
        let device = self.config.devices.get_mut(device_name)?;
        let idx = device.layers.iter().position(|l| l.name == name)?;
        device.layers.get_mut(idx)
    }

    fn clear_selected_control_state<T>(
        &mut self,
        map: impl FnOnce(&mut Self) -> &mut HashMap<ControlRef, T>,
        hw_id: &str,
        label: &str,
    ) {
        let Some(device) = self.selected_device_name.clone() else {
            return;
        };
        let target = ControlRef::new(&device, hw_id, label);
        map(self).retain(|key, _| key != &target);
    }

    pub(super) fn clear_feedback_state(&mut self, device: &str) {
        self.last_feedback_sent
            .retain(|key, _| key.device != device);
        self.driven_feedback_outputs
            .retain(|key, _| key.device != device);
    }

    /// Send neutral values to feedback outputs we previously drove on a device
    /// or hardware icon before removing them, and forget their cached state.
    pub(super) fn clear_driven_feedback_for(&mut self, device: &str, hardware: Option<&str>) {
        let to_clear: Vec<(ControlRef, HardwareOutput)> = self
            .driven_feedback_outputs
            .iter()
            .filter(|(k, _)| k.device == device && hardware.is_none_or(|hw| k.hardware == hw))
            .map(|(k, o)| (k.clone(), o.clone()))
            .collect();
        for (key, out) in to_clear {
            if let Some(handle) = self.output_handles.get_mut(&key.device) {
                apply_feedback_to_handle(
                    handle,
                    &out,
                    &super::feedback::neutral_feedback_result(out.kind),
                );
            }
            self.driven_feedback_outputs.remove(&key);
            self.last_feedback_sent.remove(&key);
        }
        self.last_feedback_sent
            .retain(|k, _| k.device != device || hardware.is_some_and(|hw| k.hardware != hw));
    }

    pub(super) fn hardware_input_mut(
        &mut self,
        hw_id: &str,
        idx: usize,
    ) -> Option<&mut HardwareInput> {
        self.hardware_mut(hw_id).and_then(|h| h.inputs.get_mut(idx))
    }

    pub(super) fn hardware_output_mut(
        &mut self,
        hw_id: &str,
        idx: usize,
    ) -> Option<&mut HardwareOutput> {
        self.hardware_mut(hw_id)
            .and_then(|h| h.outputs.get_mut(idx))
    }

    fn for_each_icon_mut(&mut self, hw_id: &str, mut f: impl FnMut(&mut SoftwareDef)) {
        if let Some(device) = self.selected_device_mut() {
            for layer in &mut device.layers {
                for icon in &mut layer.icons {
                    if icon.hardware == hw_id {
                        f(&mut icon.software);
                    }
                }
            }
        }
    }

    fn mutate_hardware_endpoint<R>(
        &mut self,
        hw_id: &str,
        f: impl FnOnce(&mut HardwareDef) -> R,
    ) -> Option<R> {
        self.hardware_mut(hw_id).map(f)
    }

    pub(super) fn add_hardware_input(&mut self, hw_id: &str) {
        let added = self
            .mutate_hardware_endpoint(hw_id, |hw| {
                let label = next_input_label(hw);
                hw.inputs.push(HardwareInput {
                    label,
                    kind: InputKind::Cc,
                    channel: 0,
                    number: 0,
                });
            })
            .is_some();
        if added {
            self.mark_dirty();
        }
    }

    pub(super) fn add_hardware_output(&mut self, hw_id: &str) {
        let added = self
            .mutate_hardware_endpoint(hw_id, |hw| {
                let label = next_output_label(hw);
                hw.outputs.push(HardwareOutput {
                    label,
                    kind: OutputKind::Led,
                    channel: 0,
                    number: 0,
                });
            })
            .is_some();
        if added {
            self.mark_dirty();
        }
    }

    pub(super) fn remove_hardware_input(&mut self, hw_id: &str, idx: usize) {
        let removed = self
            .mutate_hardware_endpoint(hw_id, |hw| take_at(&mut hw.inputs, idx).map(|i| i.label))
            .flatten();
        if let Some(removed) = removed {
            self.for_each_icon_mut(hw_id, |software| {
                software.signal_entries.retain(|se| se.input != removed);
            });
            self.clear_selected_control_state(|s| &mut s.last_input_value, hw_id, &removed);
            self.mark_dirty();
            self.send_feedback();
            self.send_visual_evaluation();
        }
    }

    pub(super) fn remove_hardware_output(&mut self, hw_id: &str, idx: usize) {
        let removed = self
            .mutate_hardware_endpoint(hw_id, |hw| take_at(&mut hw.outputs, idx).map(|o| o.label))
            .flatten();
        if let Some(removed) = removed {
            self.for_each_icon_mut(hw_id, |software| {
                software.feedback_entries.retain(|fe| fe.output != removed);
            });
            self.mark_dirty();
            self.send_feedback();
        }
    }

    pub(super) fn rename_hardware_input(&mut self, hw_id: &str, idx: usize, label: String) {
        let Some(hw) = self.hardware(hw_id) else {
            return;
        };
        let Some(input) = hw.inputs.get(idx) else {
            return;
        };
        let old = input.label.clone();
        if old == label {
            return;
        }
        if label.is_empty()
            || hw
                .inputs
                .iter()
                .enumerate()
                .any(|(i, inp)| i != idx && inp.label == label)
        {
            self.status_message = format!("Input label '{label}' is empty or already in use");
            return;
        }
        self.mutate_hardware_endpoint(hw_id, |hw| {
            if let Some(input) = hw.inputs.get_mut(idx) {
                input.label = label.clone();
            }
        });
        self.for_each_icon_mut(hw_id, |software| {
            for se in &mut software.signal_entries {
                if se.input == old {
                    se.input = label.clone();
                }
            }
            rename_hardware_input_in_sources(software, &old, &label);
        });
        self.clear_selected_control_state(|s| &mut s.last_input_value, hw_id, &old);
        self.mark_dirty();
        self.send_feedback();
        self.send_visual_evaluation();
    }

    pub(super) fn rename_hardware_output(&mut self, hw_id: &str, idx: usize, label: String) {
        let Some(hw) = self.hardware(hw_id) else {
            return;
        };
        let Some(output) = hw.outputs.get(idx) else {
            return;
        };
        let old = output.label.clone();
        if old == label {
            return;
        }
        if label.is_empty()
            || hw
                .outputs
                .iter()
                .enumerate()
                .any(|(i, out)| i != idx && out.label == label)
        {
            self.status_message = format!("Output label '{label}' is empty or already in use");
            return;
        }
        self.mutate_hardware_endpoint(hw_id, |hw| {
            if let Some(output) = hw.outputs.get_mut(idx) {
                output.label = label.clone();
            }
        });
        self.for_each_icon_mut(hw_id, |software| {
            for fe in &mut software.feedback_entries {
                if fe.output == old {
                    fe.output = label.clone();
                }
            }
        });
        self.mark_dirty();
        self.send_feedback();
    }
}

impl App {
    pub(super) fn handle_pw_event(&mut self, event: PwEvent) {
        match event {
            PwEvent::ObjectsUpdated { objects, edges } => {
                self.pw_objects = Arc::new(objects);
                self.pw_edges = Arc::new(edges);
                self.send_feedback();
                self.send_visual_evaluation();
            }
            PwEvent::Connected => {
                self.pw_connected = true;
            }
            PwEvent::Disconnected => {
                self.pw_connected = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{make_test_app, sample_config};

    #[test]
    // #feature CFG-SAVE
    fn save_failure_sets_backoff_and_load_failure_refuses_to_write() {
        let (mut app, _ctx) = make_test_app(sample_config());
        let good_path = app.config_save_path.clone().unwrap();
        app.mark_dirty();

        // Point config_save_path at a child of a regular file so writing fails.
        let bad_dir = good_path.parent().unwrap().join("not-a-dir");
        std::fs::write(&bad_dir, b"plain file").unwrap();
        app.config_save_path = Some(bad_dir.join("config.toml"));

        assert!(!app.save_config());
        assert!(app.dirty, "failed save must keep config dirty");
        assert!(
            app.save_retry_after.is_some(),
            "failed save must schedule backoff"
        );

        // First quit attempt while dirty and failing to save asks for confirmation.
        assert!(!app.try_quit());
        assert!(app.dirty);
        assert!(app.quit_confirm_deadline.is_some());
        assert!(app.status_message.contains("again within 10 s"));
        // Second confirmation within window exits (discards unsaved session edits).
        assert!(app.try_quit());

        // Expired confirmation window asks again instead of discarding silently.
        app.quit_confirm_deadline = Some(Instant::now() - Duration::from_millis(1));
        assert!(!app.try_quit());

        app.quit_confirm_deadline = None;
        app.config_load_failed = true;
        app.config_save_path = Some(good_path.clone());
        assert!(!app.save_config());
        assert!(
            !good_path.exists(),
            "refused save must not create config file"
        );
        // Load-failure state never traps the user in an unquittable app, and
        // discard-quit never touches the protected original file.
        assert!(!app.try_quit());
        assert!(app.try_quit());
        assert!(
            !good_path.exists(),
            "discard-quit after load failure must not overwrite file"
        );

        app.config_load_failed = false;
        assert!(app.save_config());
        assert!(!app.dirty);
        assert!(app.save_retry_after.is_none());
        assert!(good_path.exists());
    }

    #[test]
    // #feature MIDI-PORTS
    fn remove_device_cleans_runtime_and_input_tracking_state() {
        let (mut app, _ctx) = make_test_app(sample_config());
        app.selected_device_name = Some("TestCtrl:Port".into());
        app.selected_layer = Some("A".into());
        app.connected_devices.insert("TestCtrl:Port".into());
        app.learn_target = Some(("TestCtrl:Port".into(), "h0".into(), 0));
        app.last_input_value
            .insert(ControlRef::new("TestCtrl:Port", "h0", "in0"), 64);

        let _ = app.handle_ui_message(crate::ui::Message::RemoveDevice(0));

        assert!(app.config.devices.is_empty());
        assert!(app.config.device_names().is_empty());
        assert!(!app.connected_devices.contains("TestCtrl:Port"));
        assert!(app.learn_target.is_none());
        assert!(app.last_input_value.is_empty());
        assert!(!app.active_layers.contains_key("TestCtrl:Port"));
        assert!(app.dirty);
    }
}

#[cfg(test)]
mod worker_channel_tests {
    use super::*;
    use crate::app::{make_test_app, sample_config};

    #[test]
    fn undelivered_feedback_without_output_handle_is_not_cached() {
        let (mut app, _ctx) = make_test_app(sample_config());
        let out = HardwareOutput {
            label: "out0".into(),
            kind: OutputKind::Led,
            channel: 0,
            number: 84,
        };
        app.driven_feedback_outputs
            .insert(ControlRef::new("TestCtrl:Port", "h0", "out0"), out.clone());
        app.handle_feedback_output(FeedbackOutput::Feedback(vec![
            super::super::feedback::FeedbackResultOut {
                seq: 1,
                device: "TestCtrl:Port".into(),
                hardware_id: "h0".into(),
                output_label: "out0".into(),
                output: out,
                result: super::super::feedback::FeedbackResult::Led(true),
            },
        ]));
        assert!(
            app.last_feedback_sent.is_empty(),
            "result must not be marked sent when no output handle exists"
        );
    }

    #[test]
    fn stale_sequence_feedback_batch_is_dropped_before_touching_outputs() {
        let (mut app, _ctx) = make_test_app(sample_config());
        let key = ControlRef::new("TestCtrl:Port", "h0", "out0");
        let make_out = |seq: u64| {
            FeedbackOutput::Feedback(vec![super::super::feedback::FeedbackResultOut {
                seq,
                device: "TestCtrl:Port".into(),
                hardware_id: "h0".into(),
                output_label: "out0".into(),
                output: HardwareOutput {
                    label: "out0".into(),
                    kind: OutputKind::Led,
                    channel: 0,
                    number: 84,
                },
                result: super::super::feedback::FeedbackResult::Led(true),
            }])
        };
        app.handle_feedback_output(make_out(5));
        assert_eq!(app.last_feedback_seq.get(&key), Some(&5));
        app.handle_feedback_output(make_out(3));
        assert_eq!(
            app.last_feedback_seq.get(&key),
            Some(&5),
            "older seq batch must be ignored"
        );
    }

    #[test]
    fn tray_channel_disconnect_disables_hide_to_tray_availability() {
        let (mut app, _ctx) = make_test_app(sample_config());
        assert!(app.tray_available);
        let _ = app.update(AppMessage::TrayChannelClosed);
        assert!(!app.tray_available);
    }
}
