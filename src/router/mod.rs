//! The per-profile daemon's router: it binds clients to sessions and sends their requests to
//! chrome-devtools-mcp or to the daemon-native CDP tools.

mod client;
mod control;
mod diagnostics;
mod jsonrpc;
mod native;
mod peer;
mod rewrite;
mod route;
mod runtime;
mod session;
mod settings;
mod tabs;
mod upload;

pub(crate) use client::*;
pub(crate) use control::*;
pub(crate) use diagnostics::*;
pub(crate) use jsonrpc::*;
pub(crate) use native::*;
pub(crate) use peer::*;
pub(crate) use rewrite::*;
use route::*;
pub(crate) use runtime::*;
pub(crate) use session::*;
pub(crate) use settings::*;
pub(crate) use tabs::*;
pub(crate) use upload::*;

use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;

#[derive(Debug)]
pub(crate) enum DaemonError {
    Client(String),
    Fatal(String),
}

pub(crate) type SharedSessions = Arc<(Mutex<SessionRegistry>, Condvar)>;
