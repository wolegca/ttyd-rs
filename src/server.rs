/// Server module - HTTP and WebSocket server implementation
pub mod api;
mod client_ip;
pub mod files;
pub mod http;
pub mod status;
pub mod websocket;

pub use http::start_server;
