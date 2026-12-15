#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatOutcome {
    Sent,
    AlreadySent,
    AlreadyAttempted,
    Unconfirmed,
    NotInCall,
    ChatUnavailable,
    DraftInProgress,
    NotSent,
    Cancelled,
}

impl ChatOutcome {
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "sent" => Self::Sent,
            "already_sent" => Self::AlreadySent,
            "already_attempted" => Self::AlreadyAttempted,
            "unconfirmed" => Self::Unconfirmed,
            "not_in_call" => Self::NotInCall,
            "chat_unavailable" => Self::ChatUnavailable,
            "draft_in_progress" => Self::DraftInProgress,
            "not_sent" => Self::NotSent,
            "cancelled" => Self::Cancelled,
            _ => return None,
        })
    }

    pub fn may_have_sent(self) -> bool {
        self.kind() == NoticeKind::Sent || self.kind() == NoticeKind::Unconfirmed
    }

    pub fn kind(self) -> NoticeKind {
        match self {
            Self::Sent | Self::AlreadySent => NoticeKind::Sent,
            Self::AlreadyAttempted | Self::Unconfirmed => NoticeKind::Unconfirmed,
            Self::NotInCall | Self::ChatUnavailable | Self::DraftInProgress | Self::NotSent => {
                NoticeKind::NotSent
            }
            Self::Cancelled => NoticeKind::CancelledBeforeDispatch,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Sent,
    NotSent,
    CancelledBeforeDispatch,
    Unconfirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CameraOutcome {
    Switched,
    AlreadyUsing,
    AlreadyTried,
    CameraMissing,
    PickerUnavailable,
    Unconfirmed,
    NotInCall,
    Cancelled,
}

impl CameraOutcome {
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "switched" => Self::Switched,
            "already_using" => Self::AlreadyUsing,
            "already_tried" => Self::AlreadyTried,
            "camera_missing" => Self::CameraMissing,
            "picker_unavailable" => Self::PickerUnavailable,
            "unconfirmed" => Self::Unconfirmed,
            "not_in_call" => Self::NotInCall,
            "cancelled" => Self::Cancelled,
            _ => return None,
        })
    }

    pub fn untouched(self) -> bool {
        matches!(self, Self::NotInCall | Self::Cancelled)
    }
}
