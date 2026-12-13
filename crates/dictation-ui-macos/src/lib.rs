use serde::Deserialize;
use swift_rs::{Bool, Float, Int, SRString, swift};

swift!(fn _capture_dictation_target() -> SRString);
swift!(fn _insert_dictation_text(target: &SRString, text: &SRString) -> SRString);
swift!(fn _dictation_target_focused(target: &SRString) -> Bool);
swift!(fn _dictation_target_read(target: &SRString, window: Int) -> SRString);
swift!(fn _dictation_target_select(target: &SRString, start: Int, length: Int) -> Bool);
swift!(fn _dictation_target_write(target: &SRString, text: &SRString) -> Int);
swift!(fn _dictation_target_paste(target: &SRString, text: &SRString) -> Int);
swift!(fn _dictation_paste_state(id: Int) -> Int);
swift!(fn _dictation_paste_revoke(id: Int) -> Int);
swift!(fn _dictation_paste_finish(id: Int) -> Bool);
swift!(fn _dictation_target_facts(target: &SRString) -> SRString);
swift!(fn _dictation_target_window_text(target: &SRString, max: Int) -> SRString);
swift!(fn _dictation_target_release(target: &SRString) -> Bool);
swift!(fn _dictation_output_level() -> SRString);
swift!(fn _dictation_set_output_level(device: &SRString, volume: Float) -> Bool);

pub fn capture_target() -> Result<String, String> {
    let value = unsafe { _capture_dictation_target() }.to_string();
    value.strip_prefix("ok:").map(str::to_owned).ok_or(value)
}

pub fn insert_text(target: &str, text: &str) -> Result<(), String> {
    let value = unsafe { _insert_dictation_text(&SRString::from(target), &SRString::from(text)) }
        .to_string();
    if value.is_empty() { Ok(()) } else { Err(value) }
}

/// A captured field around its selection. Offsets and lengths are UTF-16 units.
#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct FieldText {
    pub length: usize,
    pub start: usize,
    pub before: String,
    pub selected: String,
    pub after: String,
}
