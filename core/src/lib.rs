//! shows-core — the pure, safe engine for the shows desktop and the phone:
//! ordering, round logic, scanning, the round/advance engine, the SQLite
//! NAS database and round-robin runner, and the phone's trip rounds and the
//! inbox its marks come home through. No Windows GUI, no platform-only
//! dependency (the phone builds it for Android) and no `unsafe`; this is where
//! "never silently lose state" is enforced by the compiler rather than by
//! discipline.
#![forbid(unsafe_code)]

pub mod away;
pub mod calls;
pub mod copier;
pub mod direct;
pub mod downloads;
pub mod engine;
pub mod follow;
pub mod home;
pub mod inbox;
pub mod leader;
pub mod leaves;
pub mod nas;
pub mod ordering;
pub mod pending;
pub mod playlist;
pub mod remote_token;
pub mod replica;
pub mod runner;
pub mod scan;
pub mod service;
pub mod sign_in;
pub mod trip;
