pub mod config;
pub mod cozy;
pub mod daemon;
pub mod ignore;
pub mod plugin;
#[allow(clippy::result_large_err)] // tonic's generated API returns tonic::Status.
pub mod proto {
    tonic::include_proto!("aapis.bit.v1");
}
