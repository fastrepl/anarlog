use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_FRAME_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ExtensionMessage {
    MeetingStart { url: String },
    MeetingPause,
    MeetingResume,
    MeetingStop,
    MeetingDetach,
    MeetingCues { events: Vec<serde_json::Value> },
    MeetingChat { outcome: String },
    MeetingCamera { outcome: String },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ExtensionEvent {
    Started {
        pausable: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        notice: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        camera: Option<String>,
    },
    Paused,
    Resumed,
    Ended,
    Detached,
    Error {
        message: String,
    },
    Refused {
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename = "hello")]
pub struct Hello {
    pub protocol: u32,
    pub secret: String,
    pub origin: String,
    pub browser_pid: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HelloReply {
    Welcome { protocol: u32 },
    Refused { message: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EndpointRecord {
    pub protocol: u32,
    pub app: String,
    pub pid: u32,
    pub socket: String,
    pub secret: String,
    pub allowed_origins: Vec<String>,
}

pub fn encode_frame(value: &impl Serialize) -> serde_json::Result<Vec<u8>> {
    let body = serde_json::to_vec(value)?;
    let mut frame = Vec::with_capacity(body.len() + 4);
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_wire_shapes_the_extension_and_host_use() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("fixtures/wire.json")).unwrap();
        for message in fixture["extension_messages"].as_array().unwrap() {
            serde_json::from_value::<ExtensionMessage>(message.clone())
                .unwrap_or_else(|error| panic!("{message}: {error}"));
        }
        assert!(
            serde_json::from_value::<ExtensionMessage>(serde_json::json!({"type": "save_link"}))
                .is_err()
        );
        let events = [
            ExtensionEvent::Started {
                pausable: false,
                notice: Some("Anarlog is taking notes.".into()),
                camera: None,
            },
            ExtensionEvent::Paused,
            ExtensionEvent::Detached,
            ExtensionEvent::Refused {
                message: "x".into(),
            },
        ];
        assert_eq!(
            serde_json::to_value(events).unwrap(),
            fixture["extension_events"]
        );
        let hello: Hello = serde_json::from_value(fixture["hello"].clone()).unwrap();
        assert_eq!(serde_json::to_value(&hello).unwrap(), fixture["hello"]);
        let record: EndpointRecord =
            serde_json::from_value(fixture["endpoint_record"].clone()).unwrap();
        assert_eq!(record.protocol, PROTOCOL_VERSION);
        assert_eq!(
            serde_json::to_value(HelloReply::Welcome { protocol: 1 }).unwrap(),
            fixture["welcome"]
        );
    }
}
