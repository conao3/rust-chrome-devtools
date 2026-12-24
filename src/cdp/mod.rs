//! A dependency-free Chrome DevTools Protocol client and the page operations built on it.

mod dialog;
mod files;
mod input;
mod page;
mod script;
mod ws;

pub(crate) use dialog::*;
pub(crate) use files::*;
pub(crate) use input::*;
pub(crate) use page::*;
pub(crate) use script::*;
pub(crate) use ws::*;
