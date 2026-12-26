use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeviceId(pub String);

impl DeviceId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for DeviceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AudioDirection {
    Input,
    Output,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TransportType {
    BuiltIn,
    Usb,
    Bluetooth,
    Hdmi,
    Pci,
    Virtual,
    Unknown,
}

pub(crate) fn name_suggests_speaker(name: &str) -> bool {
    const SPEAKER_MARKERS: &[&str] = &[
        "speaker",
        "soundbar",
        "sound bar",
        "soundlink",
        "boombox",
        "homepod",
        "sonos",
        "megaboom",
        "wonderboom",
        "jbl flip",
        "jbl charge",
        "jbl clip",
        "jbl go",
        "jbl xtreme",
    ];

    let name_lower = name.to_lowercase();
    SPEAKER_MARKERS
        .iter()
        .any(|marker| name_lower.contains(marker))
}

pub(crate) fn name_identifies_speaker(name: &str) -> bool {
    const SPEAKER_MODELS: &[&str] = &["edifier r1280dbs"];
    const SPEAKER_WORDS: &[&str] = &["speaker", "soundbar", "sound bar"];
    const NOT_SPEAKER_WORDS: &[&str] = &[
        "headphone",
        "headset",
        "earphone",
        "earbud",
        "airpod",
        "speaker's",
        "speaker\u{2019}s",
    ];

    let name = name.trim().to_lowercase();
    SPEAKER_MODELS.contains(&name.as_str())
        || (SPEAKER_WORDS.iter().any(|word| name.contains(word))
            && !NOT_SPEAKER_WORDS.iter().any(|word| name.contains(word)))
}

pub(crate) fn bluetooth_output_is_headphone(name: &str, advertises_headphones: bool) -> bool {
    !name_identifies_speaker(name) && (advertises_headphones || !name_suggests_speaker(name))
}

pub(crate) fn name_suggests_non_microphone(name: &str) -> bool {
    const NON_MIC_MARKERS: &[&str] = &[
        "line in",
        "line-in",
        "stereo mix",
        "wave out mix",
        "what u hear",
        "loopback",
        "monitor of",
        "s/pdif",
        "spdif",
    ];

    let name_lower = name.to_lowercase();
    !name_lower.contains("mic")
        && NON_MIC_MARKERS
            .iter()
            .any(|marker| name_lower.contains(marker))
}

pub(crate) fn name_suggests_microphone(name: &str) -> bool {
    name.to_lowercase().contains("mic")
}

pub(crate) fn name_suggests_hands_free(name: &str) -> bool {
    let name_lower = name.to_lowercase();
    name_lower.contains("hands-free")
        || name_lower.contains("handsfree")
        || name_lower.contains("hands free")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioDevice {
    pub id: DeviceId,
    pub name: String,
    pub direction: AudioDirection,
    pub transport_type: TransportType,
    pub is_default: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_muted: Option<bool>,
}

impl AudioDevice {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        direction: AudioDirection,
        transport_type: TransportType,
    ) -> Self {
        Self {
            id: DeviceId::new(id),
            name: name.into(),
            direction,
            transport_type,
            is_default: false,
            volume: None,
            is_muted: None,
        }
    }

    pub fn with_default(mut self, is_default: bool) -> Self {
        self.is_default = is_default;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::{
        bluetooth_output_is_headphone, name_suggests_hands_free, name_suggests_microphone,
        name_suggests_non_microphone, name_suggests_speaker,
    };

    #[test]
    fn loopbacks_and_jacks_are_not_microphones() {
        for name in [
            "Stereo Mix (Realtek(R) Audio)",
            "Line In (Realtek(R) Audio)",
            "What U Hear (Sound Blaster)",
            "Monitor of Built-in Audio Analog Stereo",
            "Digital Audio (S/PDIF) (Realtek(R) Audio)",
        ] {
            assert!(name_suggests_non_microphone(name), "{name}");
        }
        for name in [
            "Microphone Array (Realtek(R) Audio)",
            "MacBook Pro Microphone",
            "External Microphone",
            "Microphone (USB Digital Audio)",
            "Microphone (USB PnP Audio Device)",
            "Blue Yeti",
        ] {
            assert!(!name_suggests_non_microphone(name), "{name}");
        }
    }

    #[test]
    fn microphone_names_are_recognized() {
        assert!(name_suggests_microphone("MacBook Pro Microphone"));
        assert!(name_suggests_microphone("Mic Array (Intel SST)"));
        assert!(!name_suggests_microphone("Built-in Input"));
        assert!(!name_suggests_microphone("Blue Yeti"));
    }

    #[test]
    fn bluetooth_speakers_are_recognized_by_name() {
        for name in [
            "Bose SoundLink Flex",
            "JBL Flip 6",
            "Sonos Roam",
            "HomePod mini",
            "Living Room Speaker",
        ] {
            assert!(name_suggests_speaker(name), "{name}");
        }
    }

    #[test]
    fn bluetooth_headphones_without_keywords_are_not_speakers() {
        for name in ["WH-1000XM5", "Bose QC45", "AirPods Pro", "Jabra Elite 85t"] {
            assert!(!name_suggests_speaker(name), "{name}");
        }
    }

    #[test]
    fn identified_bluetooth_speakers_ignore_an_advertised_headphone_type() {
        for advertises_headphones in [true, false] {
            for name in [
                "EDIFIER R1280DBs",
                "Edifier R1280DBS",
                "Living Room Speaker",
            ] {
                assert!(
                    !bluetooth_output_is_headphone(name, advertises_headphones),
                    "{name}"
                );
            }
            for name in [
                "EDIFIER W820NB",
                "EDIFIER R1280DBs Headphones",
                "AirPods Pro",
                "WH-1000XM5",
                "Bluetooth Audio",
            ] {
                assert!(
                    bluetooth_output_is_headphone(name, advertises_headphones),
                    "{name}"
                );
            }
        }
        for name in [
            "Sonos Ace",
            "Bose SoundLink Around-Ear",
            "Speaker's AirPods",
            "Speaker\u{2019}s WH-1000XM5",
        ] {
            assert!(bluetooth_output_is_headphone(name, true), "{name}");
        }
    }

    #[test]
    fn hands_free_capture_names_are_recognized() {
        for name in [
            "AirPods Hands-Free",
            "AirPods Handsfree",
            "WH-1000XM5 Hands Free",
            "Headset (Jabra Elite 85t Hands-Free AG Audio)",
        ] {
            assert!(name_suggests_hands_free(name), "{name}");
        }
        for name in [
            "AirPods",
            "AirPods Pro",
            "WH-1000XM5",
            "MacBook Pro Microphone",
        ] {
            assert!(!name_suggests_hands_free(name), "{name}");
        }
    }
}
