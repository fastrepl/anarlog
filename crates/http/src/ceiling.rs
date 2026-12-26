use std::{
    net::SocketAddr,
    sync::{
        PoisonError, RwLock,
        atomic::{AtomicBool, Ordering},
    },
};

pub const REFUSED: &str = "This computer's policy keeps Anarlog on this device, so it can't connect to other apps or services.";

static DEVICE_ONLY: AtomicBool = AtomicBool::new(false);
static OWN_SERVERS: RwLock<Vec<SocketAddr>> = RwLock::new(Vec::new());

pub fn restrict_to_this_device() {
    DEVICE_ONLY.store(true, Ordering::SeqCst);
}

pub fn is_device_only() -> bool {
    DEVICE_ONLY.load(Ordering::SeqCst)
}

#[must_use = "the server is refused again once this is dropped"]
#[derive(Debug)]
pub struct OwnServer(SocketAddr);

pub fn own_server(address: SocketAddr) -> OwnServer {
    OWN_SERVERS
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .push(address);
    OwnServer(address)
}

impl Drop for OwnServer {
    fn drop(&mut self) {
        let mut servers = OWN_SERVERS.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(index) = servers.iter().position(|address| *address == self.0) {
            servers.swap_remove(index);
        }
    }
}

pub fn permits(host: &str, port: Option<u16>) -> bool {
    if !is_device_only() {
        return true;
    }
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let (Ok(ip), Some(port)) = (host.parse(), port) else {
        return false;
    };
    OWN_SERVERS
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .contains(&SocketAddr::new(ip, port))
}
