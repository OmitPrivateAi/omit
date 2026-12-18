//! Omit gateway: redeems on-chain orders for blind-signed credit tokens and serves
//! OpenAI-compatible chat completions paid with those tokens.

pub mod config;
pub mod db;
pub mod engine;
pub mod server;
