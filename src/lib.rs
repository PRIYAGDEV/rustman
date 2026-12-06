//! Tongs — a native Rust HTTP client.
//!
//! The crate is a library plus a thin binary so the individual pieces (storage,
//! interpolation, import, highlighting) can be unit-tested without a display.

pub mod curl;
pub mod graphql;
pub mod highlight;
pub mod http;
pub mod interp;
pub mod mocks;
pub mod model;
pub mod oauth;
pub mod openapi;
pub mod postman;
pub mod runner;
pub mod scripts;
pub mod store;
pub mod ws;
