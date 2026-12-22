use std::borrow::Cow;

use gpui::{AssetSource, SharedString};

pub struct Assets;

const ICONS: &[(&str, &[u8])] = &[
    (
        "ArrowLeft02Icon",
        include_bytes!("icons/ArrowLeft02Icon.svg"),
    ),
    (
        "ArrowRight02Icon",
        include_bytes!("icons/ArrowRight02Icon.svg"),
    ),
    (
        "SidebarLeftIcon",
        include_bytes!("icons/SidebarLeftIcon.svg"),
    ),
    (
        "SidebarRightIcon",
        include_bytes!("icons/SidebarRightIcon.svg"),
    ),
    ("PinIcon", include_bytes!("icons/PinIcon.svg")),
    ("UsersIcon", include_bytes!("icons/UsersIcon.svg")),
    ("Folder01Icon", include_bytes!("icons/Folder01Icon.svg")),
    ("FolderAddIcon", include_bytes!("icons/FolderAddIcon.svg")),
    ("Calendar03Icon", include_bytes!("icons/Calendar03Icon.svg")),
    ("ZapIcon", include_bytes!("icons/ZapIcon.svg")),
    ("FileTextIcon", include_bytes!("icons/FileTextIcon.svg")),
    ("CheckIcon", include_bytes!("icons/CheckIcon.svg")),
    (
        "ArrowRight01Icon",
        include_bytes!("icons/ArrowRight01Icon.svg"),
    ),
    ("ArrowUp02Icon", include_bytes!("icons/ArrowUp02Icon.svg")),
    (
        "ArrowUp02IconBold",
        include_bytes!("icons/ArrowUp02IconBold.svg"),
    ),
    (
        "ArrowDown02Icon",
        include_bytes!("icons/ArrowDown02Icon.svg"),
    ),
    ("Sun01Icon", include_bytes!("icons/Sun01Icon.svg")),
    ("RefreshIcon", include_bytes!("icons/RefreshIcon.svg")),
    (
        "ArrowLeft01Icon",
        include_bytes!("icons/ArrowLeft01Icon.svg"),
    ),
    ("PlusIcon", include_bytes!("icons/PlusIcon.svg")),
    (
        "MoreHorizontalIcon",
        include_bytes!("icons/MoreHorizontalIcon.svg"),
    ),
    (
        "CalendarOffIcon",
        include_bytes!("icons/CalendarOffIcon.svg"),
    ),
    ("MapPinIcon", include_bytes!("icons/MapPinIcon.svg")),
    ("Video01Icon", include_bytes!("icons/Video01Icon.svg")),
    ("GoogleCalendar", include_bytes!("icons/GoogleCalendar.svg")),
    ("OutlookIcon", include_bytes!("icons/OutlookIcon.svg")),
    ("RepeatIcon", include_bytes!("icons/RepeatIcon.svg")),
    ("PencilIcon", include_bytes!("icons/PencilIcon.svg")),
    (
        "ArrowTurnBackwardIcon",
        include_bytes!("icons/ArrowTurnBackwardIcon.svg"),
    ),
    ("Home03Icon", include_bytes!("icons/Home03Icon.svg")),
    ("Tag01Icon", include_bytes!("icons/Tag01Icon.svg")),
    ("Unlink02Icon", include_bytes!("icons/Unlink02Icon.svg")),
    ("WindowMinimize", include_bytes!("icons/WindowMinimize.svg")),
    ("WindowMaximize", include_bytes!("icons/WindowMaximize.svg")),
    ("WindowRestore", include_bytes!("icons/WindowRestore.svg")),
    ("WindowClose", include_bytes!("icons/WindowClose.svg")),
    ("StarIconFilled", include_bytes!("icons/StarIconFilled.svg")),
];

const IMAGES: &[(&str, &[u8])] = &[(
    "AppleCalendar.png",
    include_bytes!("icons/AppleCalendar.png"),
)];

macro_rules! meeting_platforms {
    ($($file:literal),* $(,)?) => {
        const MEETING_PLATFORMS: &[(&str, &[u8])] = &[
            $((
                $file,
                include_bytes!(concat!("../../packaging/resources/notification-icons/", $file)),
            ),)*
            ("webex.svg", include_bytes!("icons/WebexMark.svg")),
        ];
    };
}

meeting_platforms!(
    "daily.png",
    "discord.png",
    "google-meet.svg",
    "gotomeeting.png",
    "jitsi.png",
    "kakaotalk.png",
    "line.png",
    "messenger.png",
    "microsoft-teams.svg",
    "signal.png",
    "slack.svg",
    "telegram.png",
    "whatsapp.png",
    "whereby.png",
    "x-calls.svg",
    "zoom.svg",
);

pub fn meeting_platform(file: &str) -> Option<SharedString> {
    MEETING_PLATFORMS
        .iter()
        .any(|(name, _)| *name == file)
        .then(|| format!("workspace/meeting-platforms/{file}").into())
}

impl AssetSource for Assets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        if let Some(name) = path
            .strip_prefix("workspace/")
            .and_then(|p| p.strip_suffix(".svg"))
            && let Some((_, bytes)) = ICONS.iter().find(|(key, _)| *key == name)
        {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        if let Some(name) = path.strip_prefix("workspace/")
            && let Some((_, bytes)) = IMAGES.iter().find(|(key, _)| *key == name)
        {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        if let Some(name) = path.strip_prefix("workspace/meeting-platforms/")
            && let Some((_, bytes)) = MEETING_PLATFORMS.iter().find(|(key, _)| *key == name)
        {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        if let Some(bytes) = super::catalog_icons::load(path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        if let Some(bytes) = super::contacts::assets::load(path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        if let Some(bytes) = super::automations::assets::load(path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        if let Some(bytes) = crate::chat::assets::load(path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        if let Some(bytes) = crate::editor::icons::load(path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        if let Some(bytes) = crate::meeting::icons::load(path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        crate::ui::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> anyhow::Result<Vec<SharedString>> {
        let mut paths = crate::ui::assets::Assets.list(path)?;
        paths.extend(
            ICONS
                .iter()
                .map(|(name, _)| format!("workspace/{name}.svg").into()),
        );
        paths.extend(
            IMAGES
                .iter()
                .map(|(name, _)| format!("workspace/{name}").into()),
        );
        paths.extend(
            MEETING_PLATFORMS
                .iter()
                .map(|(name, _)| format!("workspace/meeting-platforms/{name}").into()),
        );
        paths.extend(
            crate::chat::assets::ICONS
                .iter()
                .map(|(name, _)| format!("chat/{name}.svg").into()),
        );
        paths.extend(crate::editor::icons::paths().map(Into::into));
        paths.extend(crate::meeting::icons::paths().map(Into::into));
        paths.extend(super::catalog_icons::paths().map(Into::into));
        paths.extend(
            super::contacts::assets::ICONS
                .iter()
                .map(|(name, _)| format!("contacts/{name}.svg").into()),
        );
        Ok(paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_source_icons_and_existing_assets_are_resolvable() {
        for path in Assets.list("").unwrap() {
            let bytes = Assets.load(path.as_ref()).unwrap().unwrap();
            if path.ends_with(".png") {
                assert!(bytes.starts_with(b"\x89PNG"));
            } else {
                assert!(std::str::from_utf8(&bytes).unwrap().contains("<svg"));
            }
        }
        assert!(Assets.load("workspace/missing.svg").unwrap().is_none());
    }
}
