//! Library reads use their own authenticated connection. Save sync keeps
//! ownership of pairing, discovery, revocation and encrypted framing.
#[cfg(any(not(windows), test))]
mod client;
pub(crate) mod protocol;
#[cfg(any(not(windows), test))]
pub(crate) use client::Client;

#[cfg(windows)]
pub(crate) mod host;
#[cfg(windows)]
mod publisher;

#[cfg(windows)]
mod compatibility;
