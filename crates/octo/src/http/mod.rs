//! The HTTP surface: error mapping, route registration, static files and the assembled
//! pipeline.

pub mod admin_root;
pub mod body_budget;
pub mod catch_all;
pub mod error;
pub mod pipeline;
pub mod player_root;
pub mod rest_body;
pub mod routes;
pub mod static_files;
