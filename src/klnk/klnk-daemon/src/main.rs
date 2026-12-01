// virthub/src/klnk/klnk-daemon/src/main.rs

//! KLNK daemon binary: thin wrapper around the library entry point.

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    klnk_daemon::run_daemon().await
}
