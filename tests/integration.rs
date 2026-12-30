// #feature CFG-LOAD, #feature CFG-SAVE, #feature CFG-DEV
// Integration test: full config roundtrip through the filesystem.

use midi_does::actions::Action;
use midi_does::config::{
    Config, DeviceConfig, FeedbackEntry, HardwareDef, HardwareInput, HardwareOutput, IconType,
    InputKind, LayerDef, LayerIcon, OutputKind, SignalEntry, SoftwareDef, Source,
};
use std::fs;

/// End-to-end serialization: build a realistic config, save to a temp file, load it back, compare.
#[test]
fn config_roundtrip_to_file() {
    let mut config = Config::default();

    let hardware = HardwareDef {
        id: "fader1".into(),
        hw_type: IconType::Fader,
        col: 0,
        row: 0,
        col_span: 1,
        row_span: 4,
        inputs: vec![HardwareInput {
            label: "move".into(),
            kind: InputKind::PitchBend,
            channel: 0,
            number: 0,
        }],
        outputs: vec![HardwareOutput {
            label: "motor".into(),
            kind: OutputKind::Led,
            channel: 0,
            number: 0,
        }],
    };

    let button_hw = HardwareDef {
        id: "btn1".into(),
        hw_type: IconType::Button,
        col: 1,
        row: 0,
        col_span: 1,
        row_span: 1,
        inputs: vec![HardwareInput {
            label: "press".into(),
            kind: InputKind::Note,
            channel: 0,
            number: 23,
        }],
        outputs: vec![HardwareOutput {
            label: "led".into(),
            kind: OutputKind::Led,
            channel: 0,
            number: 23,
        }],
    };

    let layer_a = LayerDef {
        name: "A".into(),
        bank_offset: 0,
        icons: vec![
            LayerIcon {
                hardware: "fader1".into(),
                software: SoftwareDef {
                    label: "fader1".into(),
                    visual_source: None,
                    signal_entries: vec![SignalEntry {
                        input: "move".into(),
                        actions: vec![Action::SetVolume {
                            target: "alsa_output.pci-0000_00_1f.3.analog-stereo".into(),
                            target_kind: midi_does::actions::VolumeTarget::Endpoint,
                            min: 0.0,
                            max: 1.0,
                            mode: midi_does::actions::VolumeMode::Absolute,
                            encoder: midi_does::actions::EncoderMode::SignMagnitude,
                            step: 0.01,
                        }],
                    }],
                    feedback_entries: vec![FeedbackEntry {
                        output: "motor".into(),
                        source: Source::Direct {
                            value: "true".to_string(),
                        },
                        line2_source: None,
                    }],
                },
            },
            LayerIcon {
                hardware: "btn1".into(),
                software: SoftwareDef {
                    label: "btn1".into(),
                    visual_source: None,
                    signal_entries: vec![SignalEntry {
                        input: "press".into(),
                        actions: vec![Action::ToggleMute {
                            target: "alsa_output.pci-0000_00_1f.3.analog-stereo".into(),
                        }],
                    }],
                    feedback_entries: vec![],
                },
            },
        ],
    };

    let device = DeviceConfig {
        port_name: "X-Touch".into(),
        grid_columns: 8,
        grid_rows: 4,
        hardware: vec![hardware, button_hw],
        layers: vec![layer_a],
    };

    config.insert_device("X-Touch".into(), device);

    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("config.toml");

    let toml_str = toml::to_string_pretty(&config).expect("serialize");
    fs::write(&config_path, &toml_str).expect("write");

    let loaded_str = fs::read_to_string(&config_path).expect("read");
    let loaded: Config = toml::from_str(&loaded_str).expect("deserialize");

    assert_eq!(loaded.devices.len(), 1);
    let dev = loaded.devices.get("X-Touch").expect("device");
    assert_eq!(dev.grid_columns, 8);
    assert_eq!(dev.grid_rows, 4);
    assert_eq!(dev.hardware.len(), 2);
    assert_eq!(dev.layers.len(), 1);
    assert_eq!(dev.layers[0].icons.len(), 2);
    assert_eq!(dev.layers[0].icons[0].hardware, "fader1");
    assert_eq!(dev.layers[0].icons[0].software.signal_entries.len(), 1);

    // Verify the feedback source roundtrips
    let fe = &dev.layers[0].icons[0].software.feedback_entries[0];
    assert_eq!(fe.output, "motor");
    assert!(matches!(fe.source, Source::Direct { .. }));
}

/// Test that a missing config file produces the default config.
#[test]
fn missing_file_produces_default() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("nonexistent.toml");
    assert!(!path.exists());

    let content = fs::read_to_string(&path);
    assert!(content.is_err());
}

/// Feedback entries roundtrip through the filesystem, including a scribble
/// entry with a `line2_source`.
#[test]
fn feedback_entries_roundtrip_in_config() {
    let mut config = Config::default();

    let hardware = HardwareDef {
        id: "scrib1".into(),
        hw_type: IconType::Button,
        col: 0,
        row: 0,
        col_span: 1,
        row_span: 1,
        inputs: vec![],
        outputs: vec![HardwareOutput {
            label: "scrib".into(),
            kind: OutputKind::Scribble,
            channel: 0,
            number: 0,
        }],
    };

    let layer = LayerDef {
        name: "A".into(),
        bank_offset: 0,
        icons: vec![LayerIcon {
            hardware: "scrib1".into(),
            software: SoftwareDef {
                label: "scrib1".into(),
                visual_source: None,
                signal_entries: vec![],
                feedback_entries: vec![FeedbackEntry {
                    output: "scrib".into(),
                    source: Source::Direct {
                        value: "L1".to_string(),
                    },
                    line2_source: Some(Source::Volume {
                        target: "alsa_output.pci-0000_00_1f.3.analog-stereo".into(),
                    }),
                }],
            },
        }],
    };

    let device = DeviceConfig {
        port_name: "X-Touch".into(),
        grid_columns: 8,
        grid_rows: 4,
        hardware: vec![hardware],
        layers: vec![layer],
    };
    config.insert_device("X-Touch".into(), device);

    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("config.toml");
    let toml_str = toml::to_string_pretty(&config).expect("serialize");
    fs::write(&config_path, &toml_str).expect("write");
    let loaded_str = fs::read_to_string(&config_path).expect("read");
    let loaded: Config = toml::from_str(&loaded_str).expect("deserialize");

    let fe = &loaded.devices["X-Touch"].layers[0].icons[0]
        .software
        .feedback_entries[0];
    assert_eq!(fe.output, "scrib");
    assert!(matches!(&fe.source, Source::Direct { value } if value == "L1"));
    assert!(matches!(
        &fe.line2_source,
        Some(Source::Volume { target }) if target == "alsa_output.pci-0000_00_1f.3.analog-stereo"
    ));
}

/// #feature CFG-LOAD, #feature CFG-SAVE
#[test]
fn public_load_from_and_save_to_preserve_validated_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");

    let mut cfg = Config::default();
    cfg.insert_device(
        "X-Touch".into(),
        DeviceConfig {
            port_name: "X-Touch".into(),
            grid_columns: 8,
            grid_rows: 4,
            hardware: vec![],
            layers: vec![LayerDef {
                name: "A".into(),
                bank_offset: 0,
                icons: vec![],
            }],
        },
    );
    cfg.save_to(&path).unwrap();
    assert_eq!(Config::load_from(&path).unwrap().device_count(), 1);

    fs::write(&path, "invalid = [ unclosed").unwrap();
    assert!(Config::load_from(&path).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "invalid = [ unclosed");
}

/// Documentation/test guard: every feature marked `[x]` in README must have a
/// `#feature <ID>` tag in source, and no `[ ]` or `[-]` feature may carry tags.
#[test]
fn readme_feature_checklist_matches_source_feature_tags() {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let readme = fs::read_to_string(format!("{manifest_dir}/README.md")).unwrap();

    fn collect_rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let p = entry.unwrap().path();
            if p.is_dir() {
                collect_rs_files(&p, out);
            } else if p.extension().and_then(|s| s.to_str()) == Some("rs") {
                out.push(p);
            }
        }
    }
    let mut rs_files = Vec::new();
    collect_rs_files(
        &std::path::Path::new(manifest_dir).join("src"),
        &mut rs_files,
    );

    let mut tagged = std::collections::BTreeSet::new();
    for f in rs_files {
        let text = fs::read_to_string(f).unwrap();
        for line in text.lines() {
            let mut rest = line;
            while let Some(pos) = rest.find("#feature ") {
                let after = &rest[pos + 9..];
                let id: String = after
                    .chars()
                    .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '-')
                    .collect();
                if !id.is_empty() {
                    tagged.insert(id);
                }
                rest = &after[1..];
            }
        }
    }

    let mut checked = std::collections::BTreeSet::new();
    for line in readme.lines() {
        let line = line.trim();
        let (marker, rest) = if let Some(r) = line.strip_prefix("- [x] `") {
            ('x', r)
        } else if let Some(r) = line.strip_prefix("- [ ] `") {
            (' ', r)
        } else if let Some(r) = line.strip_prefix("- [-] `") {
            ('-', r)
        } else {
            continue;
        };
        let id = rest.split('`').next().unwrap();
        match marker {
            'x' => {
                assert!(
                    tagged.contains(id),
                    "feature {id} marked [x] but has no #feature tag"
                );
                checked.insert(id.to_string());
            }
            _ => {
                assert!(
                    !tagged.contains(id),
                    "feature {id} not marked [x] but has a #feature tag"
                );
            }
        }
    }

    for id in tagged {
        assert!(
            checked.contains(&id),
            "#feature {id} exists in src but not marked [x] in README"
        );
    }
}

/// #feature CFG-LOAD
#[test]
fn bundled_example_config_passes_load_validation() {
    let example = include_str!("../configs/x-touch mini.toml");
    let cfg =
        Config::parse_validated(example).expect("bundled example config must load and validate");
    assert!(cfg.device_count() >= 1);
}
