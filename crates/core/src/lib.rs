//! core: pure domain models and shared primitives (zero IO).
//! Layering (user-approved 2026-11-27): dependency edges only point downward.
//! Persistence lives in `store`, machine facts in `probe`, business views in
//! `report`, service lifecycle in `service`, server IO in `scheduler`.

pub mod adopt;
pub mod agent;
pub mod b64;
pub mod container;
pub mod attach;
pub mod config;
pub mod cred;
pub mod dispatcher;
pub mod executor;
pub mod gate;
pub mod context;
pub mod hostexec;
pub mod iroh_proto;
pub mod job;
pub mod jobstatus;
pub mod launch;
pub mod loadgate;
pub mod machine;
pub mod paths;
pub mod planner;
pub mod presence;
pub mod queue;
pub mod reviewer;
pub mod route;
pub mod schedule;
pub mod seatstream;
pub mod singleinstance;
pub mod targets;
pub mod topology;
pub mod verdict;
pub mod workdir;
