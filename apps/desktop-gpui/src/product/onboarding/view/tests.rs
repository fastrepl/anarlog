use std::sync::{Mutex, mpsc};

use desktop_runtime::{Profile, Result};
use futures::future::BoxFuture;
use gpui::{Role, px, size};

use super::*;
use crate::{
    product::{
        local::PERMISSION_ALLOWED,
        services::{Panel, Row},
    },
    ui::a11y::TestA11yWindow,
};

struct Permissions {
    grants: Mutex<HashSet<Permission>>,
    settings: mpsc::Sender<Arc<str>>,
}

impl ProductServices for Permissions {
    fn load(&self, surface: Surface, request: Request) -> BoxFuture<'static, Result<Panel>> {
        assert_eq!(surface, Surface::Permissions);
        let grants = self.grants.lock().unwrap();
        let rows = [
            Permission::Microphone,
            Permission::SystemAudio,
            Permission::Accessibility,
        ]
        .map(|permission| Row {
            id: permission.id().into(),
            title: permission.id().into(),
            detail: if grants.contains(&permission) {
                PERMISSION_ALLOWED
            } else {
                "Denied in System Settings"
            }
            .into(),
        });
        Box::pin(async move {
            Ok(Panel {
                scope: request.scope,
                status: "".into(),
                rows: rows.into(),
                fields: Arc::from([]),
                operations: Arc::from([]),
                permissions_ready: false,
            })
        })
    }

    fn perform(
        &self,
        surface: Surface,
        _: Request,
        mutation: Mutation,
    ) -> BoxFuture<'static, Result<Outcome>> {
        assert_eq!(surface, Surface::Permissions);
        let target = mutation.operation.target_id.unwrap();
        match mutation.operation.action {
            Action::RequestPermission => {
                assert_eq!(&*target, "accessibility");
                Box::pin(async { Err(ServiceError::Failed("Not trusted".into())) })
            }
            Action::OpenPermissionSettings => {
                self.settings.send(target).unwrap();
                Box::pin(async { Ok(Outcome::Refresh) })
            }
            action => panic!("unexpected permission action: {action:?}"),
        }
    }
}

#[test]
fn untrusted_accessibility_opens_settings_and_advances_when_granted() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, ready) = RuntimeHandle::start(Profile {
        database: directory.path().join("library.sqlite"),
    })
    .unwrap();
    futures::executor::block_on(ready.receive()).unwrap();
    let (settings, opened) = mpsc::channel();
    let services = Arc::new(Permissions {
        grants: Mutex::new(HashSet::from([Permission::SystemAudio])),
        settings,
    });
    let window = TestA11yWindow::open(
        size(px(910.), px(600.)),
        |cx| {
            cx.set_global(crate::i18n::LocaleState::default());
            cx.set_global(OnboardingPreview::default());
        },
        {
            let services = services.clone();
            let runtime = runtime.clone();
            move |window, cx| OnboardingView::new(services, None, runtime, window, cx)
        },
    );
    window.update_view(|view, _, cx| {
        view.steps = steps(true);
        view.current = Step::Permissions;
        view.live = true;
        view.refresh_permissions(cx);
    });
    let grant = |permission| {
        services.grants.lock().unwrap().insert(permission);
        window.platform.dispatcher.advance_clock(PERMISSION_POLL);
        window.platform.dispatcher.run_until_parked();
    };
    let press = |name| window.press(window.draw_tree().find(Role::Button, name).id);
    let skip = "Continue without Accessibility";
    assert!(window.draw_tree().try_find(Role::Button, skip).is_none());
    press("Open Microphone in System Settings");
    assert_eq!(&*opened.try_recv().unwrap(), "microphone");
    grant(Permission::Microphone);
    window.draw_tree().find(Role::Button, skip);
    let accessibility = "Allow Accessibility to read meeting controls and visible chat (optional)";
    press(accessibility);
    assert_eq!(&*opened.try_recv().unwrap(), "accessibility");
    press(accessibility);
    assert_eq!(&*opened.try_recv().unwrap(), "accessibility");
    grant(Permission::Accessibility);
    window.draw_tree().find(Role::Heading, "Create account");

    futures::executor::block_on(runtime.shutdown()).unwrap();
}
