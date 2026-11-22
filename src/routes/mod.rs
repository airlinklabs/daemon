pub mod core;
pub mod file_system;
pub mod instances;
pub mod minecraft;
pub mod radar;
pub mod sftp;

use axum::Router;

use crate::state::SharedState;

pub fn api_router() -> Router<SharedState> {
    Router::new()
        .merge(core::router())
        .merge(instances::router())
        .merge(file_system::router())
        .merge(minecraft::router())
        .merge(radar::router())
        .merge(sftp::router())
}
