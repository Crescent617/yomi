//! TLS smoke check for Android (Termux).
//!
//! Exercises the same HTTP client construction the kernel uses
//! (`kernel::utils::http::http_client_builder`): on Android it carries the
//! webpki-roots rustls fallback, since `rustls-platform-verifier` requires a
//! JVM that Termux does not have. Run on a device:
//!
//! ```sh
//! cargo run --example android_tls_check --target aarch64-linux-android
//! ```
//!
//! Prints `TLS OK <status>` and exits 0 when a request through the client
//! succeeds; anything else exits 1.

#[tokio::main]
async fn main() {
    let url = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "https://www.gstatic.com/generate_204".to_string());
    let client = kernel::utils::http::http_client_builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .expect("build client");
    match client.get(&url).send().await {
        Ok(resp) => {
            println!("TLS OK {}", resp.status());
        }
        Err(e) => {
            eprintln!("TLS FAIL {url}: {e:#}");
            std::process::exit(1);
        }
    }
}
