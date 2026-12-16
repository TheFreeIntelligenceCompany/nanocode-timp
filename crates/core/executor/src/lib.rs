#![cfg(not(target_family = "wasm"))]

mod blocking;
pub mod coop;
#[cfg(target_os = "linux")]
pub mod dns;
pub mod fs;
mod join_set;
pub mod net;
pub mod process;
mod queue;
mod reactor;
mod remote;
mod runtime;
pub mod signal;
#[doc(hidden)]
pub mod sim;
mod sys;
mod task;
mod time;

pub use join_set::JoinSet;
pub use net::{Source, TcpListener, TcpStream, ToSocketAddrs, lookup_host};
#[cfg(unix)]
pub use net::{UnixDatagram, UnixListener, UnixStream};
pub use reactor::{Direction, Ready};
pub use remote::{Boxed, spawn_with};
pub use runtime::{
    Builder, EnterGuard, Handle, Runtime, TryCurrentError, block_on_io, spawn, spawn_blocking,
};
pub use sys::AsRaw;
pub use task::{AbortHandle, Id, JoinError, JoinHandle, id, try_id, yield_now};
pub use time::{Elapsed, Sleep, sleep, sleep_until, timeout, timeout_at};
