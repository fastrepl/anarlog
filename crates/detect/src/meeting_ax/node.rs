use super::{AxNode, MeetingPlatform};

pub(super) fn node_text(
    role: &Option<String>,
    title: &Option<String>,
    value: &Option<String>,
    description: &Option<String>,
    placeholder: &Option<String>,
) -> String {
    [role, title, value, description, placeholder]
        .into_iter()
        .filter_map(|v| v.as_deref())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub(super) fn searchable_node_text(
    role: &Option<String>,
    title: &Option<String>,
    value: &Option<String>,
    description: &Option<String>,
    placeholder: &Option<String>,
    settable_value: bool,
) -> String {
    let hidden_value = None;
    node_text(
        role,
        title,
        if settable_value || is_text_input_role(role) {
            &hidden_value
        } else {
            value
        },
        description,
        placeholder,
    )
}

pub(super) fn is_text_input_role(role: &Option<String>) -> bool {
    matches!(
        role.as_deref(),
        Some("AXTextArea") | Some("AXTextField") | Some("AXSecureTextField")
    )
}

pub(super) fn node_needs_bounds(
    role: &Option<String>,
    settable_value: bool,
    title: Option<&str>,
) -> bool {
    settable_value
        || matches!(
            role.as_deref(),
            Some("AXButton")
                | Some("AXMenuItem")
                | Some("AXPopUpButton")
                | Some("AXTextArea")
                | Some("AXTextField")
                | Some("AXSecureTextField")
                | Some("AXComboBox")
        )
        || (role.as_deref() == Some("AXStaticText")
            && title.is_some_and(|title| {
                title
                    .trim()
                    .to_ascii_lowercase()
                    .starts_with("write a message to ")
            }))
}

pub(super) fn node_labels(node: &AxNode) -> impl Iterator<Item = &str> {
    [
        node.title.as_deref(),
        node.placeholder.as_deref(),
        node.description.as_deref(),
        (!node.settable_value && !is_text_input_role(&node.role))
            .then_some(node.value.as_deref())
            .flatten(),
    ]
    .into_iter()
    .flatten()
}

pub(super) fn node_has_positive_bounds(node: &AxNode) -> bool {
    node.bounds
        .as_ref()
        .is_some_and(|bounds| bounds.width > 0.0 && bounds.height > 0.0)
}

pub(super) fn is_platform_meeting_control(platform: &MeetingPlatform, node: &AxNode) -> bool {
    if !matches!(
        node.role.as_deref(),
        Some("AXButton") | Some("AXMenuItem") | Some("AXPopUpButton")
    ) || node.enabled == Some(false)
    {
        return false;
    }

    node_labels(node).any(|label| {
        let label = label.trim().to_ascii_lowercase();
        match platform {
            MeetingPlatform::GoogleMeet => matches!(
                label.as_str(),
                "leave call"
                    | "turn on microphone"
                    | "turn off microphone"
                    | "turn on camera"
                    | "turn off camera"
                    | "present now"
            ),
            MeetingPlatform::MicrosoftTeams => matches!(
                label.as_str(),
                "hang up"
                    | "mute microphone"
                    | "unmute microphone"
                    | "turn camera on"
                    | "turn camera off"
            ),
            MeetingPlatform::Zoom => matches!(
                label.as_str(),
                "leave meeting" | "end meeting" | "mute my audio" | "unmute my audio"
            ),
            MeetingPlatform::Slack => label == "leave huddle",
            MeetingPlatform::Discord => label == "disconnect",
            MeetingPlatform::Webex => matches!(
                label.as_str(),
                "leave meeting"
                    | "end meeting"
                    | "leave meeting or end meeting for everyone"
                    | "mute me"
                    | "unmute me"
            ),
            MeetingPlatform::Unknown => false,
        }
    })
}

pub(super) fn is_platform_active_call_control(platform: &MeetingPlatform, node: &AxNode) -> bool {
    if !matches!(
        node.role.as_deref(),
        Some("AXButton") | Some("AXMenuItem") | Some("AXPopUpButton")
    ) || node.enabled == Some(false)
        || !node_has_positive_bounds(node)
    {
        return false;
    }

    node_labels(node).any(|label| {
        let label = label.trim().to_ascii_lowercase();
        match platform {
            MeetingPlatform::GoogleMeet => label == "leave call",
            MeetingPlatform::MicrosoftTeams => label == "hang up",
            MeetingPlatform::Zoom => {
                matches!(label.as_str(), "leave" | "leave meeting" | "end meeting")
            }
            MeetingPlatform::Slack => matches!(label.as_str(), "leave huddle" | "end huddle"),
            MeetingPlatform::Webex => matches!(
                label.as_str(),
                "leave meeting" | "end meeting" | "leave meeting or end meeting for everyone"
            ),
            MeetingPlatform::Discord | MeetingPlatform::Unknown => false,
        }
    })
}

pub(super) fn nodes_show_remote_screen_share(platform: &MeetingPlatform, nodes: &[AxNode]) -> bool {
    nodes.iter().any(|node| {
        node_labels(node).any(label_indicates_remote_screen_share)
            || match platform {
                MeetingPlatform::MicrosoftTeams => {
                    is_teams_remote_share_stage(node)
                        || is_remote_share_control(node, &["take control"])
                }
                MeetingPlatform::Zoom => {
                    is_remote_share_control(node, &["request control", "request remote control"])
                }
                _ => false,
            }
    })
}

// The new Teams labels the share stage "Content shared by <name>", without a "<name> is
// presenting" label anywhere in the window. The stage is an element of its own; the same words
// in a chat message or caption are text.
fn is_teams_remote_share_stage(node: &AxNode) -> bool {
    !matches!(
        node.role.as_deref(),
        Some("AXStaticText") | Some("AXTextArea") | Some("AXTextField") | Some("AXLink")
    ) && node_labels(node).any(|label| {
        label
            .trim()
            .to_lowercase()
            .strip_prefix("content shared by ")
            .is_some_and(|sharer| !matches!(sharer.trim(), "" | "you" | "me"))
    })
}

// Teams offers "Take control" (the presenter's own toolbar shows "Give control" instead) and
// Zoom "Request remote control" only while someone else's screen is on the stage.
fn is_remote_share_control(node: &AxNode, labels: &[&str]) -> bool {
    matches!(
        node.role.as_deref(),
        Some("AXButton") | Some("AXMenuItem") | Some("AXPopUpButton")
    ) && node.enabled != Some(false)
        && node_labels(node).any(|label| labels.contains(&label.trim().to_lowercase().as_str()))
}

// Someone else's share is what the meeting window shows; our own share only
// shows a "you are presenting" placeholder, so it is not worth capturing.
pub(super) fn label_indicates_remote_screen_share(label: &str) -> bool {
    let label = label.trim().to_lowercase().replace('\u{2019}', "'");
    let label = label.strip_suffix(", selected").unwrap_or(&label);
    if label.is_empty() || label.len() > 160 {
        return false;
    }
    if ["you are ", "you're ", "stop ", "share ", "present "]
        .iter()
        .any(|prefix| label.starts_with(prefix))
        && !label.starts_with("you are viewing")
        && !label.starts_with("you're viewing")
    {
        return false;
    }

    label.contains(" is presenting")
        || label.contains(" is sharing")
        || label.contains(" is screen sharing")
        || label.ends_with("(presentation)")
        || (label.contains("viewing") && label.contains("'s screen"))
        || label.ends_with("'s screen")
}

pub(super) fn teams_has_active_call_evidence(nodes: &[AxNode]) -> bool {
    let has_leave = nodes.iter().any(|node| {
        matches!(node.role.as_deref(), Some("AXButton") | Some("AXMenuItem"))
            && node.enabled != Some(false)
            && node_has_positive_bounds(node)
            && node_labels(node).any(|label| label.trim().eq_ignore_ascii_case("leave"))
    });
    let has_meeting_surface = nodes.iter().any(|node| {
        node_labels(node).any(|label| {
            matches!(
                label.trim().to_ascii_lowercase().as_str(),
                "meeting controls" | "calling controls" | "meeting chat"
            )
        })
    });

    has_leave && has_meeting_surface
}
