use std::{sync::Arc, time::Duration};

use desktop_runtime::{CancellationToken, Result, ServiceError};
use futures::future::BoxFuture;
use gpui::{App, AsyncApp, Global};
use serde_json::Value;

pub const SETUP_ERROR: &str = "Could not start the integration setup. Try again.";
pub const PRO_REQUIRED: &str = "This requires Anarlog Pro";
pub const POLL: Duration = Duration::from_secs(2);
pub const TIMEOUT: Duration = Duration::from_secs(5 * 60);

pub fn is_pro_required(error: &ServiceError) -> bool {
    matches!(error, ServiceError::Failed(message) if message.as_ref() == PRO_REQUIRED)
}

pub fn setup_error_message(error: &ServiceError, cx: &App) -> String {
    setup_error_for(error, crate::i18n::current_locale(cx))
}

pub fn setup_error_for(error: &ServiceError, locale: &str) -> String {
    setup_error_resolved_for(error, locale).0
}

pub fn setup_error_resolved(error: &ServiceError, cx: &App) -> (String, &'static str) {
    setup_error_resolved_for(error, crate::i18n::current_locale(cx))
}

fn setup_error_resolved_for(error: &ServiceError, locale: &str) -> (String, &'static str) {
    match error {
        ServiceError::Failed(message) if is_actionable_setup_error(message.trim()) => {
            crate::i18n::message_resolved_for(locale, message.trim())
        }
        _ => {
            let text = crate::i18n::t_resolved_for(locale, SETUP_ERROR);
            (text.text.to_owned(), text.locale)
        }
    }
}

fn is_actionable_setup_error(message: &str) -> bool {
    !message.is_empty()
        && !matches!(
            message,
            SETUP_ERROR
                | "Invalid web route"
                | "Invalid API route"
                | "Invalid auth route"
                | "Invalid authorization credential"
                | "Invalid refreshed session"
                | "Invalid identifier"
                | "Malformed cloud response"
                | "Integration handoff is missing"
                | "Could not initialize cloud transport"
                | "Cloud response interrupted"
                | "Cloud response exceeds size limit"
                | "Cloud service rejected the request; local data was retained"
                | "Connector request failed"
                | "Internal server error"
        )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Connection {
    pub integration_id: String,
    pub connection_id: String,
    pub status: Option<String>,
}

impl Connection {
    pub fn from_value(value: &Value) -> Option<Self> {
        Some(Self {
            integration_id: value["integration_id"].as_str()?.to_owned(),
            connection_id: value["connection_id"].as_str()?.to_owned(),
            status: value["status"].as_str().map(str::to_owned),
        })
    }

    pub fn ready(&self) -> bool {
        self.status.as_deref() != Some("reconnect_required")
    }
}

pub fn find<'a>(connections: &'a [Connection], integration: &str) -> Option<&'a Connection> {
    let mut matches = connections
        .iter()
        .filter(|connection| connection.integration_id == integration);
    let first = matches.clone().next();
    matches.find(|connection| connection.ready()).or(first)
}

pub type SignedIn = (u64, Option<Arc<str>>);

pub trait Integrations: Send + Sync {
    fn signed_in(&self) -> SignedIn;
    fn connections(&self) -> BoxFuture<'static, Result<Vec<Connection>>>;
    fn open(
        &self,
        integration: &'static str,
        action: &'static str,
        connection: Option<String>,
        return_to: &'static str,
    ) -> BoxFuture<'static, Result<()>>;
    fn post(&self, path: String, body: Value) -> BoxFuture<'static, Result<Value>>;
    fn disconnect(
        &self,
        integration: &'static str,
        connection: String,
    ) -> BoxFuture<'static, Result<()>>;
    fn photo(&self, url: String) -> BoxFuture<'static, Result<Vec<u8>>>;
}

#[derive(Clone)]
pub struct Installed(pub Arc<dyn Integrations>);

impl Global for Installed {}

pub fn installed(cx: &App) -> Option<Arc<dyn Integrations>> {
    if let Some(installed) = cx.try_global::<Installed>() {
        return Some(installed.0.clone());
    }
    cx.try_global::<super::sharing::SharingCloud>()
        .map(|cloud| Arc::new(cloud.0.clone()) as Arc<dyn Integrations>)
}

pub async fn wait_for_connection(
    service: Arc<dyn Integrations>,
    name: &str,
    integration: &str,
    cancel: CancellationToken,
    cx: &mut AsyncApp,
) -> Result<Connection> {
    let deadline = std::time::Instant::now() + TIMEOUT;
    loop {
        if cancel.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        let connections = service
            .connections()
            .await
            .map_err(|_| failure("Failed to load integrations"))?;
        if let Some(connection) = connections
            .into_iter()
            .find(|item| item.integration_id == integration && item.ready())
        {
            return Ok(connection);
        }
        if std::time::Instant::now() >= deadline {
            return Err(failure(crate::i18n::source_message(
                crate::i18n::INTEGRATION_SIGN_IN_TIMED_OUT,
                &[("name", name)],
            )));
        }
        cx.background_executor().timer(POLL).await;
    }
}

pub fn failure(message: impl Into<Arc<str>>) -> ServiceError {
    ServiceError::Failed(message.into())
}

pub mod fake {
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use super::*;

    pub type Opened = (String, String, Option<String>, String);

    #[derive(Default)]
    pub struct FakeIntegrations {
        pub connections: Mutex<Vec<Connection>>,
        pub opened: Mutex<Vec<Opened>>,
        pub posts: Mutex<Vec<(String, Value)>>,
        pub responses: Mutex<Vec<(String, Result<Value>)>>,
        pub on_connect: Mutex<Vec<Connection>>,
        pub open_error: Mutex<Option<ServiceError>>,
        pub disconnect_error: Mutex<Option<ServiceError>>,
        pub connections_error: Mutex<Option<ServiceError>>,
        pub connection_checks: AtomicUsize,
        pub signed_in: Mutex<SignedIn>,
        pub signs_in_during_check: AtomicBool,
        pub photos: Mutex<Vec<(String, Vec<u8>)>>,
    }

    impl FakeIntegrations {
        pub fn connection(integration: &str, id: &str, status: Option<&str>) -> Connection {
            Connection {
                integration_id: integration.into(),
                connection_id: id.into(),
                status: status.map(Into::into),
            }
        }
    }

    impl Integrations for FakeIntegrations {
        fn signed_in(&self) -> SignedIn {
            self.signed_in.lock().unwrap().clone()
        }

        fn connections(&self) -> BoxFuture<'static, Result<Vec<Connection>>> {
            self.connection_checks.fetch_add(1, Ordering::SeqCst);
            if self.signs_in_during_check.load(Ordering::SeqCst) {
                self.signed_in.lock().unwrap().0 += 1;
            }
            let connections = match self.connections_error.lock().unwrap().clone() {
                Some(error) => Err(error),
                None => Ok(self.connections.lock().unwrap().clone()),
            };
            Box::pin(async move { connections })
        }

        fn open(
            &self,
            integration: &'static str,
            action: &'static str,
            connection: Option<String>,
            return_to: &'static str,
        ) -> BoxFuture<'static, Result<()>> {
            self.opened.lock().unwrap().push((
                integration.into(),
                action.into(),
                connection.clone(),
                return_to.into(),
            ));
            if let Some(error) = self.open_error.lock().unwrap().clone() {
                return Box::pin(async move { Err(error) });
            }
            let mut connections = self.connections.lock().unwrap();
            match action {
                "disconnect" => {
                    connections.retain(|item| Some(&item.connection_id) != connection.as_ref())
                }
                _ => connections.extend(self.on_connect.lock().unwrap().drain(..)),
            }
            Box::pin(async { Ok(()) })
        }

        fn post(&self, path: String, body: Value) -> BoxFuture<'static, Result<Value>> {
            self.posts.lock().unwrap().push((path.clone(), body));
            let mut responses = self.responses.lock().unwrap();
            let response = responses
                .iter()
                .position(|(key, _)| *key == path)
                .map(|index| responses.remove(index).1)
                .unwrap_or_else(|| Err(failure("no response")));
            Box::pin(async move { response })
        }

        fn disconnect(
            &self,
            integration: &'static str,
            connection: String,
        ) -> BoxFuture<'static, Result<()>> {
            let result = match self.disconnect_error.lock().unwrap().clone() {
                Some(error) => Err(error),
                None => {
                    self.connections.lock().unwrap().retain(|item| {
                        item.integration_id != integration || item.connection_id != connection
                    });
                    Ok(())
                }
            };
            Box::pin(async move { result })
        }

        fn photo(&self, url: String) -> BoxFuture<'static, Result<Vec<u8>>> {
            let photo = self
                .photos
                .lock()
                .unwrap()
                .iter()
                .find(|(known, _)| *known == url)
                .map(|(_, bytes)| bytes.clone())
                .ok_or_else(|| failure("no photo"));
            Box::pin(async move { photo })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_error_preserves_actionable_reasons_and_falls_back_for_opaque_failures() {
        for message in [
            "Your session has expired. Sign in again",
            "Sign in to continue",
            PRO_REQUIRED,
            "Cloud request failed; retry when online",
            "connection not found or not owned by user",
        ] {
            assert_eq!(setup_error_for(&failure(message), "en"), message);
        }

        for opaque in [
            failure(""),
            failure("   "),
            failure("Malformed cloud response"),
            failure("Integration handoff is missing"),
            failure("Cloud service rejected the request; local data was retained"),
            ServiceError::Busy,
            ServiceError::Closed,
            ServiceError::Conflict,
        ] {
            assert_eq!(setup_error_for(&opaque, "en"), SETUP_ERROR);
        }
    }
}
