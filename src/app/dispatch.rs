use std::process::{Command as ShellCommand, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use log::error;

use crate::actions::{Action, VolumeTarget};
use crate::config::{ControlRef, InputKind};
use crate::midi::MidiEvent;
use crate::pipewire::{PwCommand, PwObject, PwObjectType};

use super::feedback::route_is_active_with_edges;
use super::{App, VOLUME_FIGHT_WINDOW, VolumeParams, apply_volume, resolve_shell};

const MAX_CONCURRENT_COMMANDS: usize = 32;
static ACTIVE_COMMANDS: AtomicUsize = AtomicUsize::new(0);

fn spawn_action_command(command: &str, shell: Option<&str>) -> Result<(), String> {
    let mut cmd = ShellCommand::new(resolve_shell(shell));
    cmd.arg("-c").arg(command).stdin(Stdio::null());
    spawn_reaped(&mut cmd)
}

fn spawn_reaped(command: &mut std::process::Command) -> Result<(), String> {
    if ACTIVE_COMMANDS
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
            if c < MAX_CONCURRENT_COMMANDS {
                Some(c + 1)
            } else {
                None
            }
        })
        .is_err()
    {
        return Err(format!(
            "RunCommand skipped: at most {MAX_CONCURRENT_COMMANDS} commands may run concurrently"
        ));
    }
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            ACTIVE_COMMANDS.fetch_sub(1, Ordering::Relaxed);
            return Err(format!("RunCommand failed to spawn: {e}"));
        }
    };
    // One waiter thread per child: a long-lived command never head-of-line
    // blocks reaping shorter commands behind it.
    if let Err(e) = std::thread::Builder::new().spawn(move || {
        let _ = child.wait();
        ACTIVE_COMMANDS.fetch_sub(1, Ordering::Relaxed);
    }) {
        error!("Failed to spawn command waiter thread: {e}");
        ACTIVE_COMMANDS.fetch_sub(1, Ordering::Relaxed);
    }
    Ok(())
}

/// Substitute `$RAW_VALUE`, `${RAW_VALUE}`, `$NORM_VALUE`, `${NORM_VALUE}`, and
/// `$BANK_OFFSET` without rewriting longer variable names like `$RAW_VALUE2`.
fn substitute_command_vars(command: &str, raw_value: u8, bank_offset: u8) -> String {
    let chars: Vec<char> = command.chars().collect();
    let mut out = String::with_capacity(command.len() + 8);
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '$' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        if chars.get(i + 1) == Some(&'{') {
            if let Some(close_rel) = chars[i + 2..].iter().position(|&c| c == '}') {
                let close = i + 2 + close_rel;
                let name: String = chars[i + 2..close].iter().collect();
                if let Some(rep) = replacement_for_var(&name, raw_value, bank_offset) {
                    out.push_str(&rep);
                    i = close + 1;
                    continue;
                }
                out.extend(&chars[i..=close]);
                i = close + 1;
                continue;
            }
            out.push('$');
            i += 1;
            continue;
        }
        let mut end = i + 1;
        while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_') {
            end += 1;
        }
        let name: String = chars[i + 1..end].iter().collect();
        if let Some(rep) = replacement_for_var(&name, raw_value, bank_offset) {
            out.push_str(&rep);
        } else {
            out.extend(&chars[i..end]);
        }
        i = end;
    }
    out
}

fn replacement_for_var(name: &str, raw_value: u8, bank_offset: u8) -> Option<String> {
    match name {
        "RAW_VALUE" => Some(raw_value.to_string()),
        "NORM_VALUE" => Some(format!("{:.4}", raw_value as f64 / 127.0)),
        "BANK_OFFSET" => Some(bank_offset.to_string()),
        _ => None,
    }
}

fn matches_volume_target(object_type: PwObjectType, target_kind: VolumeTarget) -> bool {
    match target_kind {
        VolumeTarget::Endpoint => matches!(object_type, PwObjectType::Sink | PwObjectType::Source),
        VolumeTarget::Stream => object_type == PwObjectType::Stream,
    }
}

/// Resolve a PipeWire target by exact node name (or numeric id string) filtered
/// to the configured target kind. Substring matching is intentionally avoided
/// so volume/mute commands never land on a similarly named object.
fn resolve_target_filtered<'a>(
    objects: &'a [PwObject],
    target: &str,
    matches_kind: impl Fn(PwObjectType) -> bool,
) -> Option<&'a PwObject> {
    if target.is_empty() {
        return None;
    }
    objects
        .iter()
        .find(|o| matches_kind(o.object_type) && o.name == target)
        .or_else(|| {
            objects
                .iter()
                .find(|o| matches_kind(o.object_type) && o.id.to_string() == target)
        })
}

impl App {
    fn push_monitor(&mut self, line: String) {
        self.midi_monitor.push(line);
        if self.midi_monitor.len() > 50 {
            self.midi_monitor.remove(0);
        }
    }

    pub(super) fn handle_midi_event(&mut self, event: MidiEvent) {
        if !matches!(&event, MidiEvent::SysEx { .. }) {
            self.push_monitor(format!("{event:?}"));
        }

        match &event {
            MidiEvent::Connected { port_name } => {
                self.connected_devices.insert(port_name.clone());
                self.status_message = format!("Connected: {port_name}");
            }
            MidiEvent::Cc {
                port_name,
                channel,
                controller,
                value,
            } => {
                if self.learn_target.is_some() && self.learn_event_on_target_device(port_name) {
                    let (device, hw_id, input_idx) = self.learn_target.clone().unwrap();
                    self.apply_learn(
                        &device,
                        &hw_id,
                        input_idx,
                        InputKind::Cc,
                        *channel,
                        *controller,
                    );
                    return;
                }
                self.dispatch_hardware_event(
                    port_name,
                    InputKind::Cc,
                    *channel,
                    *controller,
                    *value,
                );
            }
            MidiEvent::NoteOn {
                port_name,
                channel,
                note,
                velocity,
            } => {
                if self.learn_target.is_some() && self.learn_event_on_target_device(port_name) {
                    let (device, hw_id, input_idx) = self.learn_target.clone().unwrap();
                    self.apply_learn(&device, &hw_id, input_idx, InputKind::Note, *channel, *note);
                    return;
                }
                self.dispatch_hardware_event(
                    port_name,
                    InputKind::Note,
                    *channel,
                    *note,
                    *velocity,
                );
            }
            MidiEvent::PitchBend {
                port_name,
                channel,
                value,
            } => {
                let scaled = (*value >> 7) as u8;
                if self.learn_target.is_some() && self.learn_event_on_target_device(port_name) {
                    let (device, hw_id, input_idx) = self.learn_target.clone().unwrap();
                    self.apply_learn(
                        &device,
                        &hw_id,
                        input_idx,
                        InputKind::PitchBend,
                        *channel,
                        0,
                    );
                    return;
                }
                self.dispatch_hardware_event(port_name, InputKind::PitchBend, *channel, 0, scaled);
            }
            MidiEvent::SysEx { port_name, data } => {
                const MAX_HEX_BYTES: usize = 128;
                let mut hex = data
                    .iter()
                    .take(MAX_HEX_BYTES)
                    .map(|b| format!("{b:02X}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                if data.len() > MAX_HEX_BYTES {
                    hex.push_str(" ...");
                }
                self.push_monitor(format!("SX: {port_name}  {hex}"));
            }
        }
    }

    fn learn_event_on_target_device(&self, event_port: &str) -> bool {
        let Some((target_device, _, _)) = &self.learn_target else {
            return false;
        };
        target_device == event_port
            || self
                .config
                .devices
                .get(target_device)
                .is_some_and(|d| d.port_name == event_port)
    }

    fn apply_learn(
        &mut self,
        device_name: &str,
        hw_id: &str,
        input_idx: usize,
        kind: InputKind,
        ch: u8,
        num: u8,
    ) {
        if let Some(device) = self.config.devices.get_mut(device_name)
            && let Some(hw) = device.hardware.iter_mut().find(|h| h.id == hw_id)
            && let Some(input) = hw.inputs.get_mut(input_idx)
        {
            input.kind = kind;
            input.channel = ch;
            input.number = if kind == InputKind::PitchBend { 0 } else { num };
            let captured = format!("MIDI Learn: captured {} ch{} #{}", hw.id, ch, num);
            self.mark_dirty();
            self.status_message = captured;
        }
        self.learn_target = None;
    }

    fn dispatch_hardware_event(
        &mut self,
        port_name: &str,
        kind: InputKind,
        ch: u8,
        num: u8,
        raw: u8,
    ) {
        let device = match self.config.devices.get(port_name) {
            Some(d) => d,
            None => return,
        };

        let matching_hw_id = device.hardware.iter().find_map(|hw| {
            hw.inputs
                .iter()
                .find(|input| {
                    input.kind == kind
                        && input.channel == ch
                        && (kind == InputKind::PitchBend || input.number == num)
                })
                .map(|input| (hw.id.clone(), input.label.clone()))
        });

        let (hw_id, input_label) = match matching_hw_id {
            Some(v) => v,
            None => return,
        };

        let layer = match self.active_layer(device, port_name) {
            Some(l) => l,
            None => return,
        };

        let software = match layer.software(&hw_id) {
            Some(s) => s,
            None => return,
        };

        let actions_to_execute: Vec<Action> = software
            .signal_entries
            .iter()
            .filter(|se| se.input == input_label)
            .flat_map(|se| se.actions.clone())
            .collect();

        // Actions run sequentially so `SelectLayer` takes effect at its position
        // in the list (actions before it still operate on the originating layer).
        for action in &actions_to_execute {
            self.execute_action(action, raw, port_name);
        }

        self.last_input_value
            .insert(ControlRef::new(port_name, &hw_id, &input_label), raw);
        self.send_feedback();
        self.send_visual_evaluation();
    }
}

impl App {
    fn execute_action(&mut self, action: &Action, raw_value: u8, device_name: &str) {
        match action {
            Action::None => {}
            Action::SetVolume {
                target,
                target_kind,
                min,
                max,
                mode,
                encoder,
                step,
            } => self.execute_volume_action(
                target,
                *target_kind,
                VolumeParams {
                    min: *min,
                    max: *max,
                    mode: *mode,
                    encoder: *encoder,
                    step: *step,
                    raw: raw_value,
                },
            ),
            Action::ToggleMute { target } => {
                let obj = resolve_target_filtered(self.pw_objects.as_slice(), target, |t| {
                    matches!(t, PwObjectType::Sink | PwObjectType::Source)
                });
                let canonical_target = obj.map_or_else(|| target.clone(), |o| o.name.clone());
                let cached_muted = obj.is_some_and(|o| o.muted);
                let effective = self
                    .last_mute_set
                    .get(&canonical_target)
                    .filter(|(_, t)| t.elapsed() < VOLUME_FIGHT_WINDOW)
                    .map(|(m, _)| *m)
                    .unwrap_or(cached_muted);
                let next = !effective;
                if self
                    .pw_cmd_tx
                    .send(PwCommand::Mute {
                        target: canonical_target.clone(),
                        muted: next,
                    })
                    .is_ok()
                {
                    self.last_mute_set
                        .insert(canonical_target, (next, Instant::now()));
                }
            }
            Action::RouteStream { stream_id, sink_id } => {
                let cached_active = route_is_active_with_edges(
                    self.pw_edges.as_slice(),
                    self.pw_objects.as_slice(),
                    stream_id,
                    sink_id,
                );
                let key = (stream_id.clone(), sink_id.clone());
                let effective_active = self
                    .last_route_set
                    .get(&key)
                    .filter(|(_, t)| t.elapsed() < VOLUME_FIGHT_WINDOW)
                    .map(|(v, _)| *v)
                    .unwrap_or(cached_active);
                if self
                    .pw_cmd_tx
                    .send(PwCommand::Route {
                        stream: stream_id.clone(),
                        sink: sink_id.clone(),
                        connect: !effective_active,
                    })
                    .is_ok()
                {
                    self.last_route_set
                        .insert(key, (!effective_active, Instant::now()));
                }
            }
            Action::SelectLayer { layer } => {
                let exists = self
                    .config
                    .devices
                    .get(device_name)
                    .is_some_and(|d| d.layers.iter().any(|l| &l.name == layer));
                if exists {
                    self.active_layers
                        .insert(device_name.to_string(), layer.clone());
                    if self.selected_device_name.as_deref() == Some(device_name) {
                        self.selected_layer = Some(layer.clone());
                    }
                    self.clear_editing();
                }
            }
            Action::RunCommand { command, shell } => {
                let bank = self
                    .config
                    .devices
                    .get(device_name)
                    .and_then(|d| self.active_layer(d, device_name))
                    .map(|l| l.bank_offset)
                    .unwrap_or(0);
                let cmd = command
                    .replace("$RAW_VALUE", &raw_value.to_string())
                    .replace("$NORM_VALUE", &format!("{:.4}", raw_value as f64 / 127.0))
                    .replace("$BANK_OFFSET", &bank.to_string());
                if let Err(e) = ShellCommand::new(user_shell()).arg("-c").arg(&cmd).spawn() {
                    error!("RunCommand failed: {e}");
                }
            }
            Action::MidiSendNote {
                channel,
                note,
                velocity,
            } => {
                if let Some(handle) = self.output_handles.get_mut(device_name) {
                    handle.send_note(*channel, *note, *velocity);
                }
            }
            Action::MidiSendCc {
                channel,
                controller,
                value,
            } => {
                if let Some(handle) = self.output_handles.get_mut(device_name) {
                    handle.send_cc(*channel, *controller, *value);
                }
            }
            Action::SetBankOffset { offset } => {
                if let Some(layer) = self.active_layer_mut(device_name) {
                    layer.bank_offset = *offset;
                    self.mark_dirty();
                }
            }
            Action::BankIncrement => self.adjust_bank(device_name, 8),
            Action::BankDecrement => self.adjust_bank(device_name, -8),
        }
    }

    fn adjust_bank(&mut self, device_name: &str, delta: i8) {
        let Some(layer) = self.active_layer_mut(device_name) else {
            return;
        };
        let new = if delta > 0 {
            layer.bank_offset.saturating_add(delta as u8)
        } else {
            layer.bank_offset.saturating_sub(delta.unsigned_abs())
        };
        layer.bank_offset = new;
        self.mark_dirty();
    }

    fn execute_volume_action(&mut self, id: &str, params: VolumeParams) {
        // Relative mode needs a known starting volume; when it is unknown
        // (streams/filter nodes, or before the first Props event) do nothing
        // instead of snapping the volume toward zero.
        let Some(vol) = apply_volume(&params, self.lookup_volume(id)) else {
            return;
        };
        let _ = self.pw_cmd_tx.send(PwCommand::Volume {
            target: id.to_string(),
            volume: vol,
        });
        self.last_volume_set.insert(id.to_string(), Instant::now());
        self.last_set_volume.insert(id.to_string(), vol);
    }

    fn lookup_volume(&self, id: &str) -> Option<f64> {
        let obj = find_pw_object(self.pw_objects.as_slice(), id)?;
        // During the fight window, use the last-set volume so relative
        // encoder changes have a known starting point.
        if let Some(last) = self.last_volume_set.get(id)
            && last.elapsed() < VOLUME_FIGHT_WINDOW
        {
            return self.last_set_volume.get(id).copied();
        }
        obj.volume
    }
}
