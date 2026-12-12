//! Octo: a Subsonic proxy that adds Soulseek, YouTube and Last.fm to a Navidrome library.

#![cfg_attr(test, deny(unused_must_use))]

pub mod app;
pub mod controllers;
pub mod host;
pub mod http;
pub mod logging;
pub mod middleware;
pub mod runtime;
pub mod services;
pub mod workers;

#[cfg(test)]
mod deploy_files_tests;
#[cfg(test)]
mod source_pins_tests;

pub use host::run;
