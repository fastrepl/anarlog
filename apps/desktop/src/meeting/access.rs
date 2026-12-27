use std::{
    collections::BTreeSet,
    sync::{Mutex, PoisonError},
};

use desktop_runtime::SessionId;
use serde_json::Value;

static OPEN: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

pub fn open(session: &str) {
    OPEN.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(session.to_owned());
}

pub fn close(session: &str) {
    OPEN.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(session);
}

pub fn param() -> Value {
    let open = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
    Value::String(serde_json::to_string(&*open).unwrap_or_else(|_| "[]".into()))
}

pub fn including(session: &SessionId) -> Value {
    let mut open = OPEN.lock().unwrap_or_else(PoisonError::into_inner).clone();
    open.insert(session.0.to_string());
    Value::String(serde_json::json!(open).to_string())
}
