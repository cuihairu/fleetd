//! store: persistence layer. The ledger is the source of truth for seats,
//! dispatches, events and jobs. Also hosts the IO half of dispatching
//! (`dispatch_io`) so fleetd_core::dispatcher stays a pure decision function.

pub mod dispatch_io;
pub mod iroh;
pub mod kb;
pub mod ledger;
pub mod loadsample;
pub mod notify;
pub mod oplog;
pub mod queue;
pub mod queue_snapshot;
pub mod resources;
pub mod seatqueue;
pub mod toolenv;
pub mod watch;
