use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PwObject {
    pub id: u32,
    pub object_type: PwObjectType,
    pub name: String,
    pub description: String,
    /// Stores the normalized volume when PipeWire reports it.
    /// `None` represents an unknown volume.
    #[serde(default)]
    pub volume: Option<f64>,
    pub muted: bool,
}

impl PwObject {
    /// Finds an object by exact name first, then by numeric ID string.
    ///
    /// Exact-name matching takes precedence so a node literally named
    /// `"42"` wins over the node with id `42`. Substring matching is
    /// deliberately not supported: it can silently resolve a target to the
    /// wrong node (e.g. `"alsa_output.hdmi"` matching
    /// `"output.media-sink_alsa_output.hdmi"`).
    pub fn find<'a>(objects: &'a [Self], target: &str) -> Option<&'a Self> {
        if target.is_empty() {
            return None;
        }
        objects
            .iter()
            .find(|o| o.name == target)
            .or_else(|| objects.iter().find(|o| o.id.to_string() == target))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PwObjectType {
    Sink,
    Source,
    Stream,
    Unknown,
    /// Filter sentinel matching sinks or sources (audio endpoints), used only
    /// by object pickers, never assigned to a `PwObject`.
    SinkOrSource,
    /// Filter sentinel matching playback streams or sources, used only by
    /// object pickers, never assigned to a `PwObject`. Sources are included so
    /// routing can wire a hardware input into a sink (e.g. a virtual mic).
    StreamOrSource,
}

#[derive(Debug, Clone)]
pub enum PwCommand {
    Shutdown,
    Volume {
        /// Node name or numeric id string.
        target: String,
        /// Normalized volume (0.0..1.0 and above).
        volume: f64,
    },
    Mute {
        target: String,
        muted: bool,
    },
    Route {
        /// Stream node name or id.
        stream: String,
        /// Sink node name or id.
        sink: String,
        /// `true` to link, `false` to unlink.
        connect: bool,
    },
}

#[derive(Debug, Clone)]
pub enum PwEvent {
    /// Snapshot of the current audio graph: objects plus resolved routing
    /// edges `(output_node_name, input_node_name)`.
    ObjectsUpdated {
        objects: Vec<PwObject>,
        edges: Vec<(String, String)>,
    },
    Connected,
    Disconnected,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(id: u32, name: &str) -> PwObject {
        PwObject {
            id,
            object_type: PwObjectType::Sink,
            name: name.into(),
            description: name.into(),
            volume: None,
            muted: false,
        }
    }

    /// #feature PW-VOL — exact name and numeric id both resolve.
    #[test]
    fn test_find_exact_name_and_numeric_id() {
        let objects = vec![obj(1, "alsa_output.hdmi"), obj(2, "alsa_input.usb")];
        assert_eq!(
            PwObject::find(&objects, "alsa_output.hdmi").map(|o| o.id),
            Some(1)
        );
        assert_eq!(PwObject::find(&objects, "2").map(|o| o.id), Some(2));
    }

    /// #feature PW-VOL — substring must not match, or controlling a target
    /// could silently hit the wrong node.
    #[test]
    fn test_find_substring_returns_none() {
        let objects = vec![obj(1, "output.media-sink_alsa_output.hdmi")];
        assert_eq!(PwObject::find(&objects, "alsa_output.hdmi"), None);
        assert_eq!(PwObject::find(&objects, "hdmi"), None);
        assert_eq!(PwObject::find(&objects, "missing"), None);
    }

    /// #feature PW-VOL — empty target never matches.
    #[test]
    fn test_find_empty_returns_none() {
        let objects = vec![obj(1, "sink")];
        assert_eq!(PwObject::find(&objects, ""), None);
    }

    /// #feature PW-VOL — a node literally named like a numeric id wins over
    /// the node carrying that id, so exact names are checked first.
    #[test]
    fn test_find_exact_name_beats_numeric_id() {
        let objects = vec![obj(42, "forty-two"), obj(99, "42")];
        assert_eq!(PwObject::find(&objects, "42").map(|o| o.id), Some(99));
        assert_eq!(
            PwObject::find(&objects, "forty-two").map(|o| o.id),
            Some(42)
        );
    }

    /// #feature PW-VOL — duplicate-ish names that merely extend an exact
    /// name do not shadow it (and do not match a shorter target).
    #[test]
    fn test_find_duplicate_substring_names_stay_exact() {
        let objects = vec![
            obj(1, "output.media-sink_alsa_output.hdmi"),
            obj(2, "alsa_output.hdmi"),
        ];
        assert_eq!(
            PwObject::find(&objects, "alsa_output.hdmi").map(|o| o.id),
            Some(2)
        );
        assert_eq!(
            PwObject::find(&objects, "output.media-sink_alsa_output.hdmi").map(|o| o.id),
            Some(1)
        );
        assert_eq!(
            PwObject::find(&objects, "media-sink_alsa_output.hdmi"),
            None
        );
    }
}
