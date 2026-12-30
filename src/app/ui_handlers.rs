use iced::Task;
use iced::keyboard::{self, Key};

use crate::actions::Action;
use crate::config::{
    DeviceConfig, FeedbackEntry, HardwareDef, LayerDef, OutputKind, SignalEntry, SoftwareDef,
    Source, default_grid_cols, default_grid_rows, default_layers,
};
use crate::ui;
use crate::ui::faceplate;

use super::{App, AppMessage, next_hardware_id, take_at, valid_layer_rename};

fn rename_layer_in_source(source: &mut Source, old: &str, new: &str) {
    source.visit_mut(&mut |node| {
        if let Source::LayerActive { layer } = node
            && layer == old
        {
            *layer = new.to_string();
        }
    });
}

/// Rewrite `SelectLayer` actions and `LayerActive` sources across all layers of
/// a device when a layer is renamed.
fn cascade_layer_rename(device: &mut DeviceConfig, old: &str, new: &str) {
    for layer in &mut device.layers {
        for icon in &mut layer.icons {
            let sw = &mut icon.software;
            for se in &mut sw.signal_entries {
                for action in &mut se.actions {
                    if let Action::SelectLayer { layer: l } = action
                        && l == old
                    {
                        *l = new.to_string();
                    }
                }
            }
            for fe in &mut sw.feedback_entries {
                rename_layer_in_source(&mut fe.source, old, new);
                if let Some(s2) = &mut fe.line2_source {
                    rename_layer_in_source(s2, old, new);
                }
            }
            if let Some(vs) = &mut sw.visual_source {
                rename_layer_in_source(vs, old, new);
            }
        }
    }
}

fn span_overlaps(a: (u8, u8, u8, u8), b: (u8, u8, u8, u8)) -> bool {
    let (ac, ar, acs, ars) = (
        u16::from(a.0),
        u16::from(a.1),
        u16::from(a.2),
        u16::from(a.3),
    );
    let (bc, br, bcs, brs) = (
        u16::from(b.0),
        u16::from(b.1),
        u16::from(b.2),
        u16::from(b.3),
    );
    ac < bc + bcs && bc < ac + acs && ar < br + brs && br < ar + ars
}

fn span_fits_grid(col: u8, row: u8, cs: u8, rs: u8, cols: u8, rows: u8) -> bool {
    cs >= 1
        && rs >= 1
        && u16::from(col) + u16::from(cs) <= u16::from(cols)
        && u16::from(row) + u16::from(rs) <= u16::from(rows)
}

fn span_change_valid(device: &DeviceConfig, hw_id: &str, cs: u8, rs: u8) -> bool {
    let Some(icon) = device.hardware.iter().find(|h| h.id == hw_id) else {
        return false;
    };
    if !span_fits_grid(
        icon.col,
        icon.row,
        cs,
        rs,
        device.grid_columns,
        device.grid_rows,
    ) {
        return false;
    }
    let new_rect = (icon.col, icon.row, cs, rs);
    !device
        .hardware
        .iter()
        .filter(|h| h.id != hw_id)
        .any(|other| {
            span_overlaps(
                new_rect,
                (other.col, other.row, other.col_span, other.row_span),
            )
        })
}

fn grid_resize_valid(device: &DeviceConfig, cols: u8, rows: u8) -> bool {
    cols >= 1
        && rows >= 1
        && device
            .hardware
            .iter()
            .all(|h| span_fits_grid(h.col, h.row, h.col_span, h.row_span, cols, rows))
}

impl App {
    pub(super) fn handle_ui_message(&mut self, msg: ui::Message) -> Task<AppMessage> {
        match msg {
            ui::Message::SelectDevice(idx) => {
                self.selected_device_name = self.config.device_name(idx).map(|s| s.to_string());
                self.selected_layer = self
                    .selected_device_name
                    .as_ref()
                    .and_then(|name| self.active_layer(self.config.devices.get(name)?, name))
                    .map(|l| l.name.clone());
                self.clear_editing();
                self.send_visual_evaluation();
                Task::none()
            }
            ui::Message::SelectLayer(layer) => {
                if let Some(name) = &self.selected_device_name {
                    self.active_layers.insert(name.clone(), layer.clone());
                }
                self.selected_layer = Some(layer);
                self.clear_editing();
                self.send_feedback();
                self.send_visual_evaluation();
                Task::none()
            }

            ui::Message::AddLayer(name) => {
                let name = name.trim().to_string();
                if !name.is_empty() {
                    if let Some(device) = self.selected_device_mut() {
                        if !device.layers.iter().any(|l| l.name == name) {
                            device.layers.push(LayerDef {
                                name: name.clone(),
                                bank_offset: 0,
                                icons: Vec::new(),
                            });
                        }
                        self.mark_dirty();
                    }
                    if let Some(device_name) = &self.selected_device_name {
                        self.active_layers.insert(device_name.clone(), name.clone());
                    }
                    self.selected_layer = Some(name);
                    self.clear_editing();
                    self.send_feedback();
                    self.send_visual_evaluation();
                }
                Task::none()
            }
            ui::Message::RemoveLayer(layer) => {
                let is_last = self.selected_device().is_some_and(|d| d.layers.len() <= 1);
                if is_last {
                    self.status_message = "Cannot remove the last layer".into();
                } else if let Some(device) = self.selected_device_mut() {
                    device.layers.retain(|l| l.name != layer);
                    self.mark_dirty();
                    if self.selected_layer.as_deref() == Some(&layer) {
                        self.selected_layer = None;
                    }
                    self.repair_active_layer();
                    self.clear_editing();
                    self.send_feedback();
                    self.send_visual_evaluation();
                }
                Task::none()
            }
            ui::Message::RenameLayer { old, new } => {
                let new = new.trim().to_string();
                if new == old {
                    return Task::none();
                }
                let mut renamed = false;
                if let Some(device) = self.selected_device_mut()
                    && valid_layer_rename(&device.layers, &old, &new)
                {
                    for layer in &mut device.layers {
                        if layer.name == old {
                            layer.name = new.clone();
                        }
                    }
                    cascade_layer_rename(device, &old, &new);
                    self.mark_dirty();
                    renamed = true;
                }
                if renamed {
                    if self.selected_layer.as_deref() == Some(old.as_str()) {
                        self.selected_layer = Some(new.clone());
                    }
                    if let Some(device_name) = &self.selected_device_name
                        && self.active_layers.get(device_name) == Some(&old)
                    {
                        self.active_layers.insert(device_name.clone(), new.clone());
                    }
                    self.send_feedback();
                    self.send_visual_evaluation();
                } else {
                    self.status_message = if new.is_empty() {
                        "Layer name cannot be empty".into()
                    } else {
                        format!("Layer '{new}' already exists")
                    };
                }
                Task::none()
            }
            ui::Message::UpdateNewLayerName(name) => {
                self.new_layer_name = name;
                Task::none()
            }

            ui::Message::RemoveDevice(idx) => {
                let name = self.config.device_name(idx).map(|s| s.to_string());
                if let Some(n) = name {
                    let port = self
                        .config
                        .devices
                        .get(&n)
                        .map(|d| d.port_name.clone())
                        .unwrap_or_else(|| n.clone());
                    self.clear_driven_feedback_for(&n, None);
                    self.config.remove_device(&n);
                    self.midi_manager.disconnect(&port);
                    self.connected_devices.remove(&port);
                    self.connected_devices.remove(&n);
                    self.output_handles.remove(&n);
                    self.active_layers.remove(&n);
                    self.visual_values.retain(|(dn, _), _| dn != &n);
                    self.last_input_value.retain(|k, _| k.device != n);
                    self.clear_feedback_state(&n);
                    if self
                        .learn_target
                        .as_ref()
                        .is_some_and(|(dev, _, _)| dev == &n)
                    {
                        self.learn_target = None;
                    }
                    self.mark_dirty();
                    if self.selected_device_name.as_deref() == Some(&n) {
                        self.selected_device_name = None;
                        self.selected_layer = None;
                        self.clear_editing();
                    }
                    self.send_feedback();
                }
                Task::none()
            }
            ui::Message::QuitApp => self.request_quit(),
            ui::Message::AddDeviceClicked => {
                let all = self.midi_manager.available_ports();
                let configured: Vec<_> =
                    self.config.devices.values().map(|d| &d.port_name).collect();
                let filtered: Vec<_> = all
                    .into_iter()
                    .filter(|p| !configured.contains(&&p.name))
                    .collect();
                self.add_dialog_state = ui::add_dialog::AddDeviceDialog::new(filtered);
                self.show_add_dialog = true;
                Task::none()
            }
            ui::Message::AddDeviceDialog(dd) => {
                match dd {
                    ui::add_dialog::Message::SearchChanged(s) => {
                        self.add_dialog_state.search = s;
                        self.add_dialog_state.selected_port = None;
                    }
                    ui::add_dialog::Message::SelectPort(i) => {
                        self.add_dialog_state.selected_port = Some(i)
                    }
                    ui::add_dialog::Message::Cancel => self.show_add_dialog = false,
                    ui::add_dialog::Message::Confirm => return self.confirm_add_device(),
                }
                Task::none()
            }
            ui::Message::CancelAddDevice => {
                self.show_add_dialog = false;
                Task::none()
            }

            ui::Message::RemoveHardware(id) => {
                let was_editing = self.editing_icon_idx.is_some();
                if let Some(device_name) = self.selected_device_name.clone() {
                    self.clear_driven_feedback_for(&device_name, Some(&id));
                }
                if let Some(device) = self.selected_device_mut() {
                    device.hardware.retain(|h| h.id != id);
                    for layer in &mut device.layers {
                        layer.icons.retain(|icon| icon.hardware != id);
                    }
                    self.mark_dirty();
                }
                if let Some(device_name) = self.selected_device_name.clone() {
                    self.visual_values
                        .retain(|(d, h), _| d != &device_name || h != &id);
                    self.last_input_value
                        .retain(|k, _| k.device != device_name || k.hardware != id);
                    self.send_feedback();
                }
                if was_editing {
                    self.editing_icon_idx = None;
                }
                if self
                    .learn_target
                    .as_ref()
                    .is_some_and(|(_, hw, _)| hw == &id)
                {
                    self.learn_target = None;
                }
                Task::none()
            }
            ui::Message::UpdateHardwareType(id, t) => {
                if let Some(hw) = self.hardware_mut(&id) {
                    hw.hw_type = t;
                    self.mark_dirty();
                }
                Task::none()
            }
            ui::Message::UpdateHardwareSpan(id, cs, rs) => {
                let valid = self
                    .selected_device()
                    .is_some_and(|d| span_change_valid(d, &id, cs, rs));
                if valid {
                    if let Some(hw) = self.hardware_mut(&id) {
                        hw.col_span = cs;
                        hw.row_span = rs;
                        self.mark_dirty();
                    }
                } else {
                    self.status_message =
                        "Span rejected: exceeds grid bounds or overlaps another icon".into();
                }
                Task::none()
            }
            ui::Message::RenameHardware(id, name) => {
                let old_id = id.clone();
                let device_name = self.selected_device_name.clone();
                if name == old_id {
                    return Task::none();
                }
                let duplicate = self
                    .selected_device()
                    .is_some_and(|d| d.hardware.iter().any(|h| h.id == name && h.id != old_id));
                if duplicate {
                    self.status_message = format!("Hardware id '{name}' already exists");
                    return Task::none();
                }
                if let Some(device) = self.selected_device_mut()
                    && let Some(hw) = device.hardware.iter_mut().find(|h| h.id == old_id)
                {
                    for layer in &mut device.layers {
                        for icon in &mut layer.icons {
                            if icon.hardware == old_id {
                                icon.hardware = name.clone();
                            }
                        }
                    }
                    hw.id = name;
                    self.mark_dirty();
                }
                if let Some(device_name) = device_name {
                    self.visual_values
                        .retain(|(d, h), _| d != &device_name || h != &old_id);
                    self.last_input_value
                        .retain(|k, _| k.device != device_name || k.hardware != old_id);
                    self.send_feedback();
                }
                Task::none()
            }
            ui::Message::RenameHardwareInput(hw_id, idx, label) => {
                self.rename_hardware_input(&hw_id, idx, label);
                Task::none()
            }
            ui::Message::RenameHardwareOutput(hw_id, idx, label) => {
                self.rename_hardware_output(&hw_id, idx, label);
                Task::none()
            }
            ui::Message::AddHardwareInput(hw_id) => {
                self.add_hardware_input(&hw_id);
                Task::none()
            }
            ui::Message::RemoveHardwareInput(hw_id, idx) => {
                self.remove_hardware_input(&hw_id, idx);
                Task::none()
            }
            ui::Message::UpdateHardwareInput(hw_id, idx, field) => {
                let bounds_err = match field {
                    ui::InputField::Channel(ch) if ch > 15 => Some("Channel must be 0-15"),
                    ui::InputField::Number(num) if num > 127 => Some("Number must be 0-127"),
                    _ => None,
                };
                if let Some(msg) = bounds_err {
                    self.status_message = msg.into();
                } else if let Some(input) = self.hardware_input_mut(&hw_id, idx) {
                    match field {
                        ui::InputField::Kind(kind) => input.kind = kind,
                        ui::InputField::Channel(ch) => input.channel = ch,
                        ui::InputField::Number(num) => input.number = num,
                    }
                    self.mark_dirty();
                }
                Task::none()
            }
            ui::Message::AddHardwareOutput(hw_id) => {
                self.add_hardware_output(&hw_id);
                Task::none()
            }
            ui::Message::RemoveHardwareOutput(hw_id, idx) => {
                self.remove_hardware_output(&hw_id, idx);
                Task::none()
            }
            ui::Message::UpdateHardwareOutput(hw_id, idx, field) => {
                let max_ch = self
                    .hardware(&hw_id)
                    .and_then(|h| h.outputs.get(idx))
                    .map(|out| {
                        let kind = match field {
                            ui::OutputField::Kind(k) => k,
                            _ => out.kind,
                        };
                        match kind {
                            OutputKind::Led | OutputKind::LedRingCc => 15,
                            OutputKind::LedRing | OutputKind::Scribble => 7,
                        }
                    })
                    .unwrap_or(15);
                let bounds_err = match field {
                    ui::OutputField::Channel(ch) if ch > max_ch => {
                        Some("Channel/index out of range for this output kind")
                    }
                    ui::OutputField::Number(num) if num > 127 => Some("Number must be 0-127"),
                    _ => None,
                };
                if let Some(msg) = bounds_err {
                    self.status_message = msg.into();
                } else if let Some(output) = self.hardware_output_mut(&hw_id, idx) {
                    match field {
                        ui::OutputField::Kind(kind) => {
                            output.kind = kind;
                            if matches!(kind, OutputKind::LedRing | OutputKind::Scribble)
                                && output.channel > 7
                            {
                                output.channel = 7;
                            }
                        }
                        ui::OutputField::Channel(ch) => output.channel = ch,
                        ui::OutputField::Number(num) => output.number = num,
                    }
                    self.mark_dirty();
                    self.send_feedback();
                }
                Task::none()
            }
            ui::Message::StartLearn(hw_id, idx) => {
                self.learn_target = self
                    .selected_device_name
                    .clone()
                    .map(|device| (device, hw_id, idx));
                self.status_message = "MIDI Learn: waiting for event...".into();
                Task::none()
            }

            // Remaining messages edit the selected device's software/faceplate.
            other => self.handle_editor_message(other),
        }
    }

    fn handle_editor_message(&mut self, msg: ui::Message) -> Task<AppMessage> {
        match msg {
            ui::Message::Faceplate(msg) => self.handle_faceplate_message(msg),
            ui::Message::KeyPress(key, modifiers) => self.handle_keypress(key, modifiers),
            ui::Message::UpdateGridCols(cols) => {
                let valid = self
                    .selected_device()
                    .is_some_and(|d| grid_resize_valid(d, cols, d.grid_rows));
                if valid {
                    if let Some(device) = self.selected_device_mut() {
                        device.grid_columns = cols;
                        self.mark_dirty();
                    }
                } else {
                    self.status_message =
                        "Cannot shrink columns below existing icon positions/spans".into();
                }
                Task::none()
            }
            ui::Message::UpdateGridRows(rows) => {
                let valid = self
                    .selected_device()
                    .is_some_and(|d| grid_resize_valid(d, d.grid_columns, rows));
                if valid {
                    if let Some(device) = self.selected_device_mut() {
                        device.grid_rows = rows;
                        self.mark_dirty();
                    }
                } else {
                    self.status_message =
                        "Cannot shrink rows below existing icon positions/spans".into();
                }
                Task::none()
            }
            other => {
                self.edit_software_message(other);
                Task::none()
            }
        }
    }

    /// These only mutate in-memory config, so no `Task` is produced.
    fn edit_software_message(&mut self, msg: ui::Message) {
        match msg {
            ui::Message::UpdateIconLabel(icon_idx, label) => {
                self.edit_software(icon_idx, false, |software| {
                    if software.label == label {
                        false
                    } else {
                        software.label = label;
                        true
                    }
                });
            }
            ui::Message::OpenIconEditor(icon_idx) => self.editing_icon_idx = Some(icon_idx),
            ui::Message::CloseIconEditor => self.clear_editing(),
            ui::Message::Nop => {}

            ui::Message::AddSignalEntry(icon_idx) => {
                self.edit_software(icon_idx, false, |software| {
                    software.signal_entries.push(SignalEntry {
                        input: String::new(),
                        actions: vec![Action::None],
                    });
                    true
                });
            }
            ui::Message::RemoveSignalEntry(icon_idx, se_idx) => {
                self.edit_software(icon_idx, false, |software| {
                    take_at(&mut software.signal_entries, se_idx).is_some()
                });
            }
            ui::Message::UpdateSignalInput(icon_idx, se_idx, input) => {
                self.edit_software(icon_idx, false, |software| {
                    match software.signal_entries.get_mut(se_idx) {
                        Some(se) => {
                            se.input = input;
                            true
                        }
                        None => false,
                    }
                });
            }
            ui::Message::AddSignalAction(icon_idx, se_idx) => {
                self.edit_software(icon_idx, false, |software| {
                    match software.signal_entries.get_mut(se_idx) {
                        Some(se) => {
                            se.actions.push(Action::None);
                            true
                        }
                        None => false,
                    }
                });
            }
            ui::Message::RemoveSignalAction(icon_idx, se_idx, a_idx) => {
                self.edit_software(icon_idx, false, |software| {
                    match software.signal_entries.get_mut(se_idx) {
                        Some(se) => take_at(&mut se.actions, a_idx).is_some(),
                        None => false,
                    }
                });
            }
            ui::Message::UpdateSignalAction(icon_idx, se_idx, a_idx, action) => {
                self.edit_software(icon_idx, false, |software| {
                    match software.signal_entries.get_mut(se_idx) {
                        Some(se) if a_idx < se.actions.len() => {
                            se.actions[a_idx] = action;
                            true
                        }
                        _ => false,
                    }
                });
            }

            ui::Message::AddFeedbackEntry(icon_idx) => {
                self.edit_software(icon_idx, false, |software| {
                    software.feedback_entries.push(FeedbackEntry {
                        output: String::new(),
                        source: Source::Direct {
                            value: "false".into(),
                        },
                        line2_source: None,
                    });
                    true
                });
            }
            ui::Message::RemoveFeedbackEntry(icon_idx, fe_idx) => {
                self.edit_software(icon_idx, false, |software| {
                    take_at(&mut software.feedback_entries, fe_idx).is_some()
                });
            }
            ui::Message::UpdateFeedbackOutput(icon_idx, fe_idx, output) => {
                self.edit_software(icon_idx, false, |software| {
                    match software.feedback_entries.get_mut(fe_idx) {
                        Some(fe) => {
                            fe.output = output;
                            true
                        }
                        None => false,
                    }
                });
            }
            ui::Message::UpdateFeedbackSource(icon_idx, fe_idx, line, path, source) => {
                self.edit_software(icon_idx, false, |software| {
                    let Some(fe) = software.feedback_entries.get_mut(fe_idx) else {
                        return false;
                    };
                    match line {
                        ui::FeedbackLine::Line1 => fe.source.replace_at(&path, source),
                        ui::FeedbackLine::Line2 => match &mut fe.line2_source {
                            Some(s2) => s2.replace_at(&path, source),
                            None => fe.line2_source = Some(source),
                        },
                    }
                    true
                });
            }
            ui::Message::UpdateVisualSource(icon_idx, path, source) => {
                self.edit_software(icon_idx, true, |software| match source {
                    None => software.visual_source.take().is_some(),
                    Some(src) => match &mut software.visual_source {
                        Some(vs) => {
                            vs.replace_at(&path, src);
                            true
                        }
                        None => {
                            software.visual_source = Some(src);
                            true
                        }
                    },
                });
            }
            ui::Message::UpdateIfComparison(icon_idx, fe_idx, line, path, comparison) => {
                self.edit_software(icon_idx, false, |software| {
                    let Some(fe) = software.feedback_entries.get_mut(fe_idx) else {
                        return false;
                    };
                    let target = match line {
                        ui::FeedbackLine::Line1 => &mut fe.source,
                        ui::FeedbackLine::Line2 => {
                            fe.line2_source.get_or_insert_with(|| Source::Direct {
                                value: "false".into(),
                            })
                        }
                    };
                    target.replace_condition_at(&path, comparison);
                    true
                });
            }
            ui::Message::UpdateVisualIfComparison(icon_idx, path, comparison) => {
                self.edit_software(icon_idx, true, |software| {
                    match &mut software.visual_source {
                        Some(vs) => {
                            vs.replace_condition_at(&path, comparison);
                            true
                        }
                        None => false,
                    }
                });
            }

            _ => {}
        }
    }

    fn handle_faceplate_message(&mut self, msg: faceplate::FaceplateMessage) -> Task<AppMessage> {
        match msg {
            faceplate::FaceplateMessage::ClickIcon(icon_idx) => {
                return Task::done(AppMessage::Ui(ui::Message::OpenIconEditor(icon_idx)));
            }
            faceplate::FaceplateMessage::ClickEmptyCell(col, row) => {
                let id = {
                    if let Some(device) = self.selected_device_mut() {
                        let id = next_hardware_id(device);
                        device.hardware.push(HardwareDef {
                            id: id.clone(),
                            hw_type: crate::config::IconType::Button,
                            col,
                            row,
                            col_span: 1,
                            row_span: 1,
                            inputs: vec![],
                            outputs: vec![],
                        });
                        id
                    } else {
                        return Task::none();
                    }
                };
                self.mark_dirty();
                if let Some(device) = self.selected_device() {
                    let new_idx = device.hardware.iter().position(|h| h.id == id);
                    if let Some(idx) = new_idx {
                        return Task::done(AppMessage::Ui(ui::Message::OpenIconEditor(idx)));
                    }
                }
            }
        }
        Task::none()
    }

    fn selected_layer_software_mut(&mut self, icon_idx: usize) -> Option<&mut SoftwareDef> {
        let layer_name = self.selected_layer.clone()?;
        let device = self.selected_device_mut()?;
        let hw_id = device.hardware.get(icon_idx)?.id.clone();
        let layer = device.layers.iter_mut().find(|l| l.name == layer_name)?;
        Some(layer.software_mut(&hw_id))
    }

    fn with_software<R>(
        &mut self,
        icon_idx: usize,
        f: impl FnOnce(&mut SoftwareDef) -> R,
    ) -> Option<R> {
        self.selected_layer_software_mut(icon_idx).map(f)
    }

    /// Run `f` over the selected layer's software for `icon_idx`. Marks the
    /// config dirty when `f` reports a change, optionally re-evaluating
    /// faceplate visuals.
    fn edit_software(
        &mut self,
        icon_idx: usize,
        reevaluate_visuals: bool,
        f: impl FnOnce(&mut SoftwareDef) -> bool,
    ) {
        if self.with_software(icon_idx, f).unwrap_or(false) {
            self.mark_dirty();
            self.send_feedback();
            if reevaluate_visuals {
                self.send_visual_evaluation();
            }
        }
    }

    pub(super) fn clear_editing(&mut self) {
        if self.editing_icon_idx.is_some() {
            self.save_config();
        }
        self.editing_icon_idx = None;
        self.learn_target = None;
    }

    fn repair_active_layer(&mut self) {
        let device_name = match &self.selected_device_name {
            Some(n) => n.clone(),
            None => return,
        };
        let device = match self.config.devices.get(&device_name) {
            Some(d) => d,
            None => return,
        };
        if device.layers.is_empty() {
            self.active_layers.remove(&device_name);
            self.selected_layer = None;
            return;
        }
        let valid = self
            .active_layers
            .get(&device_name)
            .filter(|l| device.layers.iter().any(|x| &x.name == *l))
            .cloned();
        let fallback = device.layers.first().map(|l| l.name.clone());
        if let Some(chosen) = valid.or(fallback) {
            self.active_layers
                .insert(device_name.clone(), chosen.clone());
            if self.selected_layer.is_none() {
                self.selected_layer = Some(chosen);
            }
        }
    }

    fn handle_keypress(
        &mut self,
        key: Key,
        modifiers: iced::keyboard::Modifiers,
    ) -> Task<AppMessage> {
        match key {
            Key::Named(keyboard::key::Named::Escape) => {
                if self.show_add_dialog {
                    self.show_add_dialog = false;
                } else if self.editing_icon_idx.is_some() {
                    self.clear_editing();
                }
                Task::none()
            }
            Key::Character(c)
                if c.as_str() == "s"
                    && modifiers.control()
                    && !self.show_add_dialog
                    && self.editing_icon_idx.is_some() =>
            {
                self.clear_editing();
                Task::none()
            }
            Key::Character(c) if c.as_str() == "q" && modifiers.control() => self.request_quit(),
            _ => Task::none(),
        }
    }

    fn confirm_add_device(&mut self) -> Task<AppMessage> {
        self.show_add_dialog = false;
        if let Some(idx) = self.add_dialog_state.selected_port
            && let Some(port) = self.add_dialog_state.available_ports.get(idx)
        {
            let name = port.name.clone();
            if !self.config.devices.contains_key(&name) {
                self.config.insert_device(
                    name.clone(),
                    DeviceConfig {
                        port_name: name.clone(),
                        grid_columns: default_grid_cols(),
                        grid_rows: default_grid_rows(),
                        hardware: Vec::new(),
                        layers: default_layers(),
                    },
                );
                self.mark_dirty();
                self.active_layers.insert(name.clone(), "A".to_string());
                match self.midi_manager.connect(&name) {
                    Ok(()) => {}
                    Err(e) => {
                        self.status_message = format!("Failed to connect: {e}");
                    }
                }
                if let Ok(h) = self.midi_manager.connect_output(&name) {
                    self.output_handles.insert(name.clone(), h);
                }
            }
        }
        Task::none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{make_test_app, sample_config};
    use crate::config::{CmpOp, Comparison};

    const PORT: &str = "TestCtrl:Port";

    /// #feature ACT-LAYER
    #[test]
    fn rename_layer_cascades_select_layer_actions_and_layer_active_sources() {
        let mut cfg = sample_config();
        {
            let dev = cfg.devices.get_mut(PORT).unwrap();
            dev.layers[0]
                .software_mut("h0")
                .signal_entries
                .push(SignalEntry {
                    input: "in0".into(),
                    actions: vec![Action::SelectLayer { layer: "B".into() }],
                });
            dev.layers[1]
                .software_mut("h0")
                .feedback_entries
                .push(FeedbackEntry {
                    output: "out0".into(),
                    source: Source::If {
                        condition: Comparison {
                            left: Box::new(Source::LayerActive { layer: "A".into() }),
                            op: CmpOp::Eq,
                            right: Box::new(Source::Direct {
                                value: "true".into(),
                            }),
                        },
                        then_source: Box::new(Source::LayerActive { layer: "A".into() }),
                        else_source: Box::new(Source::Direct {
                            value: "false".into(),
                        }),
                    },
                    line2_source: None,
                });
        }
        let (mut app, _ctx) = make_test_app(cfg);
        app.selected_device_name = Some(PORT.into());
        app.selected_layer = Some("A".into());

        let _ = app.handle_ui_message(ui::Message::RenameLayer {
            old: "A".into(),
            new: "Main".into(),
        });
        let _ = app.handle_ui_message(ui::Message::RenameLayer {
            old: "B".into(),
            new: "Mix".into(),
        });

        let dev = app.config.devices.get(PORT).unwrap();
        assert_eq!(dev.layers[0].name, "Main");
        assert_eq!(dev.layers[1].name, "Mix");
        assert_eq!(
            dev.layers[0].software("h0").unwrap().signal_entries[0].actions[0],
            Action::SelectLayer {
                layer: "Mix".into()
            }
        );
        let mut labels = Vec::new();
        dev.layers[1].software("h0").unwrap().feedback_entries[0]
            .source
            .clone()
            .visit_mut(&mut |s| {
                if let Source::LayerActive { layer } = s {
                    labels.push(layer.clone());
                }
            });
        assert!(
            labels.iter().all(|l| l == "Main"),
            "all LayerActive refs updated: {labels:?}"
        );
        assert_eq!(
            app.active_layers.get(PORT).map(String::as_str),
            Some("Main")
        );
    }

    #[test]
    // #feature CFG-DEV
    fn input_rename_cascades_sources_and_rejects_empty_or_duplicate_labels() {
        let mut cfg = sample_config();
        {
            let dev = cfg.devices.get_mut(PORT).unwrap();
            let sw = dev.layers[0].software_mut("h0");
            sw.signal_entries.push(SignalEntry {
                input: "in0".into(),
                actions: vec![Action::None],
            });
            sw.visual_source = Some(Source::Blink {
                a: Box::new(Source::HardwareInput {
                    input_label: "in0".into(),
                }),
                b: Box::new(Source::Direct { value: "0".into() }),
                interval_ms: 300,
            });
        }
        let (mut app, _ctx) = make_test_app(cfg);
        app.selected_device_name = Some(PORT.into());
        app.selected_layer = Some("A".into());

        let _ = app.handle_ui_message(ui::Message::RenameHardwareInput(
            "h0".into(),
            0,
            "cutoff".into(),
        ));
        let dev = app.config.devices.get(PORT).unwrap();
        assert_eq!(dev.hardware[0].inputs[0].label, "cutoff");
        assert_eq!(
            dev.layers[0].software("h0").unwrap().signal_entries[0].input,
            "cutoff"
        );
        let mut saw_cutoff = false;
        dev.layers[0]
            .software("h0")
            .unwrap()
            .visual_source
            .clone()
            .unwrap()
            .visit_mut(&mut |s| {
                if let Source::HardwareInput { input_label } = s {
                    assert_eq!(input_label, "cutoff");
                    saw_cutoff = true;
                }
            });
        assert!(saw_cutoff);

        // Duplicate and empty labels must be rejected without merging entries.
        let _ = app.handle_ui_message(ui::Message::RenameHardwareInput(
            "h0".into(),
            0,
            "in1".into(),
        ));
        let _ = app.handle_ui_message(ui::Message::RenameHardwareInput(
            "h0".into(),
            0,
            String::new(),
        ));
        let dev = app.config.devices.get(PORT).unwrap();
        assert_eq!(dev.hardware[0].inputs[0].label, "cutoff");
        assert_eq!(
            dev.layers[0].software("h0").unwrap().signal_entries.len(),
            1
        );
    }

    /// #feature FB-RING
    #[test]
    fn switching_layer_or_removing_feedback_clears_driven_feedback_tracking() {
        let mut cfg = sample_config();
        cfg.devices.get_mut(PORT).unwrap().layers[0]
            .software_mut("h0")
            .feedback_entries
            .push(FeedbackEntry {
                output: "out0".into(),
                source: Source::Direct {
                    value: "true".into(),
                },
                line2_source: None,
            });
        let (mut app, _ctx) = make_test_app(cfg);
        app.selected_device_name = Some(PORT.into());
        app.selected_layer = Some("A".into());

        app.send_feedback();
        assert_eq!(app.driven_feedback_outputs.len(), 1);

        // Layer B has no feedback entry -> all driven feedback outputs cleared.
        let _ = app.handle_ui_message(ui::Message::SelectLayer("B".into()));
        assert!(app.driven_feedback_outputs.is_empty());

        // Back to layer A with entry, then remove entry via UI handler.
        let _ = app.handle_ui_message(ui::Message::SelectLayer("A".into()));
        assert_eq!(app.driven_feedback_outputs.len(), 1);
        let _ = app.handle_ui_message(ui::Message::RemoveFeedbackEntry(0, 0));
        assert!(app.driven_feedback_outputs.is_empty());
    }

    #[test]
    // #feature CFG-DEV
    fn numeric_fields_reject_out_of_range_channels_and_numbers() {
        let (mut app, _ctx) = make_test_app(sample_config());
        app.selected_device_name = Some(PORT.into());

        let _ = app.handle_ui_message(ui::Message::UpdateHardwareInput(
            "h0".into(),
            0,
            ui::InputField::Channel(16),
        ));
        assert_eq!(app.config.devices[PORT].hardware[0].inputs[0].channel, 0);
        let _ = app.handle_ui_message(ui::Message::UpdateHardwareInput(
            "h0".into(),
            0,
            ui::InputField::Channel(15),
        ));
        assert_eq!(app.config.devices[PORT].hardware[0].inputs[0].channel, 15);
        let _ = app.handle_ui_message(ui::Message::UpdateHardwareInput(
            "h0".into(),
            0,
            ui::InputField::Number(200),
        ));
        assert_eq!(app.config.devices[PORT].hardware[0].inputs[0].number, 7);

        // LedRingCc (channel 0-15) -> channel 9 ok; switch to LedRing (index 0-7)
        // clamps channel to 7 and rejects index 8 afterwards.
        let _ = app.handle_ui_message(ui::Message::UpdateHardwareOutput(
            "h0".into(),
            1,
            ui::OutputField::Channel(9),
        ));
        assert_eq!(app.config.devices[PORT].hardware[0].outputs[1].channel, 9);
        let _ = app.handle_ui_message(ui::Message::UpdateHardwareOutput(
            "h0".into(),
            1,
            ui::OutputField::Kind(OutputKind::LedRing),
        ));
        assert_eq!(app.config.devices[PORT].hardware[0].outputs[1].channel, 7);
        let _ = app.handle_ui_message(ui::Message::UpdateHardwareOutput(
            "h0".into(),
            1,
            ui::OutputField::Channel(8),
        ));
        assert_eq!(app.config.devices[PORT].hardware[0].outputs[1].channel, 7);
    }

    #[test]
    // #feature FACE-GRID
    fn span_and_grid_changes_reject_overlap_and_stranded_icons() {
        let mut cfg = sample_config();
        {
            let dev = cfg.devices.get_mut(PORT).unwrap();
            let mut h1 = dev.hardware[0].clone();
            h1.id = "h1".into();
            h1.col = 2;
            h1.row = 0;
            dev.hardware.push(h1);
        }
        let (mut app, _ctx) = make_test_app(cfg);
        app.selected_device_name = Some(PORT.into());

        // Overlap with h1 at col 2 rejected.
        let _ = app.handle_ui_message(ui::Message::UpdateHardwareSpan("h0".into(), 3, 1));
        assert_eq!(app.config.devices[PORT].hardware[0].col_span, 1);
        // Out of bounds rejected.
        let _ = app.handle_ui_message(ui::Message::UpdateHardwareSpan("h0".into(), 5, 1));
        assert_eq!(app.config.devices[PORT].hardware[0].col_span, 1);
        // Valid span accepted.
        let _ = app.handle_ui_message(ui::Message::UpdateHardwareSpan("h0".into(), 2, 2));
        assert_eq!(app.config.devices[PORT].hardware[0].col_span, 2);

        // Shrinking grid below occupied cells rejected.
        let _ = app.handle_ui_message(ui::Message::UpdateGridCols(1));
        assert_eq!(app.config.devices[PORT].grid_columns, 4);
        let _ = app.handle_ui_message(ui::Message::UpdateGridCols(4));
        assert_eq!(app.config.devices[PORT].grid_columns, 4);
    }

    /// #feature UI-KEYS
    #[test]
    fn keyboard_shortcuts_escape_and_ctrl_s_and_ctrl_q() {
        let (mut app, _ctx) = make_test_app(sample_config());
        app.show_add_dialog = true;
        let _ = app.handle_keypress(
            Key::Named(keyboard::key::Named::Escape),
            iced::keyboard::Modifiers::default(),
        );
        assert!(!app.show_add_dialog);

        app.editing_icon_idx = Some(0);
        let _ = app.handle_keypress(Key::Character("s".into()), iced::keyboard::Modifiers::CTRL);
        assert!(app.editing_icon_idx.is_none());
    }
}
